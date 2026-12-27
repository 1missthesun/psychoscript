#!/usr/bin/env bash
set -euo pipefail

# Build the pure-Blood PsychoScript runtime shared library, C11 header, and native CLI.
#
# Outputs (in blood/bin/):
#   libpsychoscript_blood.{dylib,so}  C11 shared library on macOS/Linux (34 public ps_* entry points)
#   psychoscript_blood.{dll,lib}      C11 shared library + import library on Windows
#   psychoscript_blood.h              Generated C11 header
#   psychoscript-blood[.exe]          Native Blood CLI (--eval, --file, --bench)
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
IS_WINDOWS=0
IMPLIB_OUT=""
case "$OS" in
    Darwin)
        LIB_OUT="bin/libpsychoscript_blood.dylib"
        CLI_OUT="bin/psychoscript-blood"
        ;;
    Linux)
        LIB_OUT="bin/libpsychoscript_blood.so"
        CLI_OUT="bin/psychoscript-blood"
        ;;
    MINGW*|MSYS*|CYGWIN*)
        IS_WINDOWS=1
        LIB_OUT="bin/psychoscript_blood.dll"
        IMPLIB_OUT="bin/psychoscript_blood.lib"
        CLI_OUT="bin/psychoscript-blood.exe"
        ;;
    *)
        echo "error: unsupported OS '$OS' (expected Darwin, Linux, or Windows)" >&2
        exit 1
        ;;
esac

HEADER_OUT="bin/psychoscript_blood.h"

BLOOD_REPO=${BLOOD_REPO:-../../blood} ./psychoscript/deps.sh

echo "==> blood load --stage-only ."
blood load --stage-only .

echo "==> blood build ps.ffi.entry --cdylib -> ${LIB_OUT} (+ ${HEADER_OUT})"
blood build ps.ffi.entry --cdylib --emit-header "$HEADER_OUT" -o "$LIB_OUT"

echo "==> blood build ps_cli.main -> ${CLI_OUT}"
blood build ps_cli.main -o "$CLI_OUT"

if [ "$RUN_SMOKE" -eq 1 ]; then
    if [ "$IS_WINDOWS" -eq 1 ]; then
        CC="${CC:-${BLOOD_CC:-clang}}"
        SMOKE_OUT="bin/c_smoke.exe"
        echo "==> building and running ${SMOKE_OUT}"
        "$CC" -std=c11 -Wall -Wextra -Werror -fms-runtime-lib=dll -fuse-ld=lld -Ibin \
            examples/c_smoke.c "$IMPLIB_OUT" \
            -Wl,/NODEFAULTLIB:libcmt -Wl,/STACK:8388608 -lmsvcrt -lucrt -lvcruntime \
            -o "$SMOKE_OUT"
        "$SMOKE_OUT"
    else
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
fi

echo "==> done:"
if [ -n "$IMPLIB_OUT" ]; then
    ls -lh "$LIB_OUT" "$IMPLIB_OUT" "$HEADER_OUT" "$CLI_OUT"
else
    ls -lh "$LIB_OUT" "$HEADER_OUT" "$CLI_OUT"
fi