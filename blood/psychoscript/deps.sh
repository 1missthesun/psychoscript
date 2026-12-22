#!/usr/bin/env bash
# Stages pkg/regex into the workspace until anomalyco/blood publishes a public release tag for `Dep { name: "regex", source: .Blood }`.
# Run from the workspace containing psychoscript/; pkg/regex is generated.
set -euo pipefail
pin=fa3b06aaa70883de78210261f31c79247f118a2d
repo=${BLOOD_REPO:-../blood-private}
if ! git -C "$repo" cat-file -e "$pin^{commit}" 2>/dev/null; then
    repo=${XDG_CACHE_HOME:-$HOME/.cache}/psychoscript/blood-private.git
    [[ -d $repo ]] || git init -q --bare "$repo"
    git -C "$repo" cat-file -e "$pin^{commit}" 2>/dev/null ||
        git -C "$repo" fetch -q --depth=1 https://github.com/anomalyco/blood-private.git "$pin"
fi

mkdir -p pkg
stage=$(mktemp -d pkg/.regex.XXXXXXXX)
trap 'rm -rf "$stage"' EXIT
git -C "$repo" archive "$pin" pkg/regex | tar xf - -C "$stage"
rm -rf pkg/regex
mv "$stage/pkg/regex" pkg/regex
