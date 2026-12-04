#!/usr/bin/env bash
# Deterministic Valgrind/Callgrind instruction-count (Ir) gate comparing a base git ref
# against a head ref or local checkout across the 9 standard psychoscript-bench programs.
#
# Usage (from rust/ or repo root):
#   bash rust/scripts/callgrind-gate.sh [options]
#
# Options:
#   --base <ref|DIR>      Base git ref or directory (default: origin/dev)
#   --head <ref|DIR>      Head git ref or directory (default: .)
#   --extra <slugs>       Comma-separated extra bench slugs (e.g. plain-fill,typed-fill)
#   --max-pct <float>     Max allowed Ir increase % on standard programs (default: 0.1)
#   --iterations <N>      Bench iterations per run after warm-up (default: 1)
#   -h, --help            Show this help message
#
# Environment:
#   VALGRIND_BIN          Path to valgrind executable (default: valgrind on PATH)
#   VALGRIND_LIB          Optional VALGRIND_LIB passed through env -i to valgrind
set -euo pipefail

BASE="origin/dev"
HEAD="."
MAX_PCT="0.1"
ITERATIONS="1"
EXTRA_RAW=()

STD_SLUGS=(
  numeric-loop
  closure-recursion
  array-callbacks
  promise-fan-out
  tool-fan-out
  json-round-trip
  generator-iteration
  string-building
  map-set-ops
)

usage() {
  sed -n '2,18p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
}

die() {
  echo "error: $*" >&2
  exit 1
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --base)
      [ "$#" -ge 2 ] || die "--base requires an argument"
      BASE=$2
      shift 2
      ;;
    --base=*)
      BASE=${1#*=}
      shift
      ;;
    --head)
      [ "$#" -ge 2 ] || die "--head requires an argument"
      HEAD=$2
      shift 2
      ;;
    --head=*)
      HEAD=${1#*=}
      shift
      ;;
    --extra)
      [ "$#" -ge 2 ] || die "--extra requires an argument"
      EXTRA_RAW+=("$2")
      shift 2
      ;;
    --extra=*)
      EXTRA_RAW+=("${1#*=}")
      shift
      ;;
    --max-pct)
      [ "$#" -ge 2 ] || die "--max-pct requires an argument"
      MAX_PCT=$2
      shift 2
      ;;
    --max-pct=*)
      MAX_PCT=${1#*=}
      shift
      ;;
    --iterations)
      [ "$#" -ge 2 ] || die "--iterations requires an argument"
      ITERATIONS=$2
      shift 2
      ;;
    --iterations=*)
      ITERATIONS=${1#*=}
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "error: unknown argument: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

[[ "$MAX_PCT" =~ ^[0-9]+([.][0-9]+)?$ ]] || die "--max-pct must be a non-negative number (got: $MAX_PCT)"
[[ "$ITERATIONS" =~ ^[0-9]+$ ]] || die "--iterations must be a non-negative integer (got: $ITERATIONS)"

# Platform and tool checks.
OS=$(uname -s)
[ "$OS" = "Linux" ] || die "callgrind-gate.sh requires Linux with valgrind (detected: $OS)"

if [ -n "${VALGRIND_BIN:-}" ]; then
  [ -x "$VALGRIND_BIN" ] || die "VALGRIND_BIN is not executable: $VALGRIND_BIN"
else
  VALGRIND_BIN=$(command -v valgrind 2>/dev/null || true)
  [ -n "$VALGRIND_BIN" ] || die "valgrind not found on PATH (install valgrind or set VALGRIND_BIN / VALGRIND_LIB)"
fi

if [ -n "${VALGRIND_LIB:-}" ] && [ ! -d "$VALGRIND_LIB" ]; then
  die "VALGRIND_LIB directory does not exist: $VALGRIND_LIB"
fi

command -v git >/dev/null 2>&1 || die "git not found on PATH"
command -v cargo >/dev/null 2>&1 || die "cargo not found on PATH"
command -v awk >/dev/null 2>&1 || die "awk not found on PATH"

START_SECONDS=$SECONDS
SCRIPT_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
REPO_ROOT=$(git -C "$SCRIPT_DIR" rev-parse --show-toplevel 2>/dev/null) || die "must be inside a git repository"

# Parse optional --extra slugs (deduplicated against standard slugs).
EXTRA_SLUGS=()
is_in_list() {
  local needle=$1
  shift
  local item
  for item in "$@"; do
    [ "$item" = "$needle" ] && return 0
  done
  return 1
}

if [ "${#EXTRA_RAW[@]}" -gt 0 ]; then
  for raw in "${EXTRA_RAW[@]}"; do
    IFS=',' read -r -a parts <<<"$raw"
    for part in "${parts[@]}"; do
      # Trim leading/trailing whitespace.
      slug=${part#"${part%%[![:space:]]*}"}
      slug=${slug%"${slug##*[![:space:]]}"}
      [ -z "$slug" ] && continue
      if is_in_list "$slug" "${STD_SLUGS[@]}"; then
        continue
      fi
      if [ "${#EXTRA_SLUGS[@]}" -gt 0 ] && is_in_list "$slug" "${EXTRA_SLUGS[@]}"; then
        continue
      fi
      EXTRA_SLUGS+=("$slug")
    done
  done
fi

ALL_SLUGS=("${STD_SLUGS[@]}")
if [ "${#EXTRA_SLUGS[@]}" -gt 0 ]; then
  ALL_SLUGS+=("${EXTRA_SLUGS[@]}")
fi

# Temp workspace and guaranteed cleanup.
TMP=$(mktemp -d "${TMPDIR:-/tmp}/callgrind-gate.XXXXXX")
WORKTREES=()
ACTIVE_PIDS=()

cleanup() {
  local rc=$?
  trap - EXIT
  if [ "${#ACTIVE_PIDS[@]}" -gt 0 ]; then
    kill "${ACTIVE_PIDS[@]}" 2>/dev/null || true
    wait "${ACTIVE_PIDS[@]}" 2>/dev/null || true
  fi
  if [ "${#WORKTREES[@]}" -gt 0 ]; then
    local wt
    for wt in "${WORKTREES[@]}"; do
      git -C "$REPO_ROOT" worktree remove --force "$wt" >/dev/null 2>&1 || true
    done
    git -C "$REPO_ROOT" worktree prune >/dev/null 2>&1 || true
  fi
  if [ -n "${TMP:-}" ] && [ -d "$TMP" ]; then
    rm -rf "$TMP"
  fi
  exit "$rc"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

resolve_rust_dir() {
  local dir=$1
  local abs
  abs=$(cd "$dir" && pwd)
  if [ -f "$abs/Cargo.toml" ] && [ -f "$abs/bench/Cargo.toml" ]; then
    printf '%s\n' "$abs"
    return 0
  fi
  if [ -f "$abs/rust/Cargo.toml" ] && [ -f "$abs/rust/bench/Cargo.toml" ]; then
    printf '%s\n' "$abs/rust"
    return 0
  fi
  local top
  top=$(git -C "$abs" rev-parse --show-toplevel 2>/dev/null || true)
  if [ -n "$top" ] && [ -f "$top/rust/Cargo.toml" ] && [ -f "$top/rust/bench/Cargo.toml" ]; then
    printf '%s\n' "$top/rust"
    return 0
  fi
  die "could not locate rust/ workspace under directory: $dir"
}

describe_dir() {
  local dir=$1
  local sha
  sha=$(git -C "$dir" rev-parse --short HEAD 2>/dev/null || true)
  if [ -n "$sha" ]; then
    if ! git -C "$dir" diff --quiet --ignore-submodules HEAD -- 2>/dev/null; then
      printf '%s+dirty' "$sha"
    else
      printf '%s' "$sha"
    fi
  fi
}

prepare_side() {
  local side=$1 spec=$2 out_var=$3 label_var=$4
  if [ -d "$spec" ]; then
    local resolved desc
    resolved=$(resolve_rust_dir "$spec")
    desc=$(describe_dir "$resolved")
    printf -v "$out_var" '%s' "$resolved"
    printf -v "$label_var" '%s' "${spec}${desc:+@$desc}"
    return 0
  fi
  local sha short_sha
  sha=$(git -C "$REPO_ROOT" rev-parse --verify --quiet "${spec}^{commit}" 2>/dev/null) ||
    die "cannot resolve --$side ref '$spec' (if remote, try 'git fetch origin dev')"
  short_sha=$(git -C "$REPO_ROOT" rev-parse --short "$sha")
  local wt="$TMP/wt-$side"
  git -C "$REPO_ROOT" worktree add --quiet --detach "$wt" "$sha"
  WORKTREES+=("$wt")
  [ -f "$wt/rust/Cargo.toml" ] || die "worktree for --$side ($spec) does not contain rust/Cargo.toml"
  printf -v "$out_var" '%s' "$wt/rust"
  printf -v "$label_var" '%s' "${spec}@${short_sha}"
}

BASE_RUST_DIR=""
HEAD_RUST_DIR=""
BASE_LABEL=""
HEAD_LABEL=""
prepare_side base "$BASE" BASE_RUST_DIR BASE_LABEL
prepare_side head "$HEAD" HEAD_RUST_DIR HEAD_LABEL

# Resolve one shared --cases directory per slug (never relying on binary CARGO_MANIFEST_DIR).
STD_CASES_DIR="$HEAD_RUST_DIR/conformance/cases"
TYPED_CASES_DIR="$HEAD_RUST_DIR/bench/typed"
[ -d "$STD_CASES_DIR" ] || die "shared cases directory not found: $STD_CASES_DIR"

declare -A SLUG_CASES_DIR=()
for slug in "${ALL_SLUGS[@]}"; do
  if [ -f "$STD_CASES_DIR/bench-$slug.js" ]; then
    SLUG_CASES_DIR[$slug]=$STD_CASES_DIR
  elif [ -f "$TYPED_CASES_DIR/bench-$slug.js" ]; then
    SLUG_CASES_DIR[$slug]=$TYPED_CASES_DIR
  else
    die "benchmark case 'bench-$slug.js' not found in $STD_CASES_DIR or $TYPED_CASES_DIR"
  fi
done

# Build both release binaries identically with isolated temporary target dirs.
echo "Building psychoscript-bench (base=$BASE_LABEL, head=$HEAD_LABEL)..." >&2

build_side() {
  local side=$1 rust_dir=$2 log=$3
  (
    cd "$rust_dir"
    CARGO_TARGET_DIR="$TMP/target-$side" \
      cargo build --release --locked -p psychoscript-bench --bin psychoscript-bench
  ) >"$log" 2>&1
}

build_side base "$BASE_RUST_DIR" "$TMP/build-base.log" &
PID_BUILD_BASE=$!
build_side head "$HEAD_RUST_DIR" "$TMP/build-head.log" &
PID_BUILD_HEAD=$!
ACTIVE_PIDS=("$PID_BUILD_BASE" "$PID_BUILD_HEAD")

BUILD_OK=1
if ! wait "$PID_BUILD_BASE"; then
  echo "error: base build failed ($BASE):" >&2
  cat "$TMP/build-base.log" >&2
  BUILD_OK=0
fi
if ! wait "$PID_BUILD_HEAD"; then
  echo "error: head build failed ($HEAD):" >&2
  cat "$TMP/build-head.log" >&2
  BUILD_OK=0
fi
ACTIVE_PIDS=()
[ "$BUILD_OK" -eq 1 ] || exit 1

# Copy binaries to exact equal-length paths to eliminate argv[0] / stack layout noise.
mkdir -p "$TMP/bin" "$TMP/out"
BASE_BIN="$TMP/bin/bench-base"
HEAD_BIN="$TMP/bin/bench-head"
cp "$TMP/target-base/release/psychoscript-bench" "$BASE_BIN"
cp "$TMP/target-head/release/psychoscript-bench" "$HEAD_BIN"
chmod +x "$BASE_BIN" "$HEAD_BIN"
[ "${#BASE_BIN}" -eq "${#HEAD_BIN}" ] || die "internal error: binary paths differ in length"

# Run all benchmarks in parallel under env -i with callgrind.
echo "Running ${#ALL_SLUGS[@]} callgrind benchmarks in parallel (iterations=$ITERATIONS)..." >&2

run_callgrind() {
  local bin=$1 cases_dir=$2 slug=$3 out=$4 err=$5
  local -a env_cmd=(env -i)
  if [ -n "${VALGRIND_LIB:-}" ]; then
    env_cmd+=("VALGRIND_LIB=$VALGRIND_LIB")
  fi
  (
    cd "$TMP"
    "${env_cmd[@]}" "$VALGRIND_BIN" \
      --tool=callgrind \
      --callgrind-out-file=/dev/null \
      "$bin" --cases "$cases_dir" --filter "$slug" --iterations "$ITERATIONS" \
      >"$out" 2>"$err"
  )
}

declare -A PID_BASE=()
declare -A PID_HEAD=()
ACTIVE_PIDS=()

for slug in "${ALL_SLUGS[@]}"; do
  cases_dir=${SLUG_CASES_DIR[$slug]}
  run_callgrind "$BASE_BIN" "$cases_dir" "$slug" "$TMP/out/base-$slug.out" "$TMP/out/base-$slug.err" &
  PID_BASE[$slug]=$!
  ACTIVE_PIDS+=("${PID_BASE[$slug]}")

  run_callgrind "$HEAD_BIN" "$cases_dir" "$slug" "$TMP/out/head-$slug.out" "$TMP/out/head-$slug.err" &
  PID_HEAD[$slug]=$!
  ACTIVE_PIDS+=("${PID_HEAD[$slug]}")
done

RUN_OK=1
for slug in "${ALL_SLUGS[@]}"; do
  if ! wait "${PID_BASE[$slug]}"; then
    echo "error: base callgrind run failed for '$slug':" >&2
    cat "$TMP/out/base-$slug.err" >&2
    cat "$TMP/out/base-$slug.out" >&2
    RUN_OK=0
  fi
  if ! wait "${PID_HEAD[$slug]}"; then
    echo "error: head callgrind run failed for '$slug':" >&2
    cat "$TMP/out/head-$slug.err" >&2
    cat "$TMP/out/head-$slug.out" >&2
    RUN_OK=0
  fi
done
ACTIVE_PIDS=()
[ "$RUN_OK" -eq 1 ] || exit 1

extract_ir() {
  local err=$1 out=$2 side=$3 slug=$4
  if [ "$ITERATIONS" -gt 0 ] && [ ! -s "$out" ]; then
    die "$side benchmark '$slug' produced no output (unknown bench filter?)"
  fi
  local ir
  ir=$(awk '/I[[:space:]]+refs:/ { gsub(/,/, "", $NF); print $NF; found=1 } END { if (!found) exit 1 }' "$err") || {
    echo "error: could not parse callgrind 'I refs:' for $side '$slug':" >&2
    cat "$err" >&2
    exit 1
  }
  [[ "$ir" =~ ^[0-9]+$ ]] && [ "$ir" -gt 0 ] || die "invalid Ir value '$ir' for $side '$slug'"
  printf '%s\n' "$ir"
}

# Format Markdown table and evaluate gate.
printf '| Program | base Ir | head Ir | Delta | %% | Status |\n'
printf '| --- | ---: | ---: | ---: | ---: | --- |\n'

FAILED=()
for slug in "${ALL_SLUGS[@]}"; do
  base_ir=$(extract_ir "$TMP/out/base-$slug.err" "$TMP/out/base-$slug.out" base "$slug")
  head_ir=$(extract_ir "$TMP/out/head-$slug.err" "$TMP/out/head-$slug.out" head "$slug")

  is_std=0
  if is_in_list "$slug" "${STD_SLUGS[@]}"; then
    is_std=1
  fi

  row=$(awk -v slug="$slug" -v b="$base_ir" -v h="$head_ir" -v max_pct="$MAX_PCT" -v is_std="$is_std" '
    function comma(n,    s, neg, out, i, len) {
      neg = (n < 0)
      if (neg) n = -n
      s = sprintf("%.0f", n)
      len = length(s)
      out = ""
      for (i = 1; i <= len; i++) {
        if (i > 1 && (len - i + 1) % 3 == 0) out = out ","
        out = out substr(s, i, 1)
      }
      return neg ? "-" out : out
    }
    BEGIN {
      delta = h - b
      pct = (delta * 100.0) / b
      if (delta > 0) {
        delta_s = "+" comma(delta)
        pct_s = sprintf("+%.3f%%", pct)
      } else if (delta < 0) {
        delta_s = comma(delta)
        pct_s = sprintf("%.3f%%", pct)
      } else {
        delta_s = "0"
        pct_s = "0.000%"
      }
      regressed = (delta * 100.0 > b * max_pct)
      if (is_std) {
        status = regressed ? "FAIL" : "PASS"
      } else {
        status = "EXTRA"
      }
      printf "| %s | %s | %s | %s | %s | %s |\t%d\t%s\n",
        slug, comma(b), comma(h), delta_s, pct_s, status, (is_std && regressed ? 1 : 0), pct_s
    }
  ')

  IFS=$'\t' read -r line failed_flag pct_s <<<"$row"
  printf '%s\n' "$line"
  if [ "$failed_flag" -eq 1 ]; then
    FAILED+=("$slug ($pct_s)")
  fi
done

ELAPSED=$((SECONDS - START_SECONDS))
if [ "${#FAILED[@]}" -gt 0 ]; then
  echo "FAIL: callgrind Ir exceeded +$MAX_PCT% on: ${FAILED[*]} (wall: ${ELAPSED}s)" >&2
  exit 1
fi

echo "PASS: all ${#STD_SLUGS[@]} standard programs <= +$MAX_PCT% (base=$BASE_LABEL, head=$HEAD_LABEL, wall: ${ELAPSED}s)" >&2
