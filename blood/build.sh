#!/usr/bin/env bash
set -euo pipefail

# Build the pure-Blood PsychoScript runtime shared library, C11 header, and native CLI.
#
# Outputs (in blood/bin/):
#   libpsychoscript_blood.{dylib,so}  C11 shared library (22 ps_* entry points)
#   psychoscript_blood.h              Generated C11 header
#   psychoscript-blood                Native Blood CLI (--eval, --file, --bench)
#
# Pass --smoke to also compile and run examples/c_smoke.c against the built library.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$SCRIPT_DIR"

RUN_SMOKE=0
for arg in "$@"; do
    case "$arg" in
        --smoke) RUN_SMOKE=1 ;;
        -h|--help)
            echo "Usage: $0 [--smoke]"
            echo "  --smoke   Also compile and run examples/c_smoke.c against bin/libpsychoscript_blood"
            exit 0
            ;;
        *)
            echo "Unknown argument: $arg" >&2
            exit 1
            ;;
    esac
done

if ! command -v blood >/dev/null 2>&1; then
    echo "error: 'blood' compiler not found in PATH" >&2
    exit 1
fi

mkdir -p bin

OS="$(uname -s)"
case "$OS" in
    Darwin)
        LIB_EXT="dylib"
        ;;
    Linux)
        LIB_EXT="so"
        ;;
    *)
        echo "error: unsupported OS '$OS' (expected Darwin or Linux)" >&2
        exit 1
        ;;
esac

LIB_OUT="bin/libpsychoscript_blood.${LIB_EXT}"
HEADER_OUT="bin/psychoscript_blood.h"
CLI_OUT="bin/psychoscript-blood"

BLOOD_REPO=${BLOOD_REPO:-../../blood-private} ./psychoscript/deps.sh

echo "==> blood load ."
blood load .

echo "==> blood build ps.main --cdylib -> ${LIB_OUT} (+ ${HEADER_OUT})"
blood build ps.main --cdylib --emit-header "$HEADER_OUT" -o "$LIB_OUT"

echo "==> blood build ps.main -> ${CLI_OUT}"
blood build ps.main -o "$CLI_OUT"

if [ "$OS" = "Darwin" ]; then
    echo "==> codesign (macOS ad-hoc)"
    codesign --force -s - "$LIB_OUT" "$CLI_OUT"
fi

if [ "$RUN_SMOKE" -eq 1 ]; then
    CC="${CC:-cc}"
    SMOKE_OUT="bin/c_smoke"
    if [ "$OS" = "Darwin" ]; then
        RPATH_FLAG="-Wl,-rpath,@loader_path"
    else
        RPATH_FLAG="-Wl,-rpath,\$ORIGIN"
    fi
    echo "==> building and running ${SMOKE_OUT}"
    "$CC" -std=c11 -Wall -Wextra -Werror -pthread -Ibin \
        examples/c_smoke.c "$LIB_OUT" "$RPATH_FLAG" -o "$SMOKE_OUT"
    if [ "$OS" = "Darwin" ]; then
        codesign --force -s - "$SMOKE_OUT"
    fi
    "$SMOKE_OUT"
fi

echo "==> done:"
ls -lh "$LIB_OUT" "$HEADER_OUT" "$CLI_OUT"