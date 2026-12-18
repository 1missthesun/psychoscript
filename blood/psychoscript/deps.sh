#!/usr/bin/env bash
# Blood 0.0.2 resolves Git dependencies at the repository root, not a subpackage.
# Run from the workspace containing psychoscript/; pkg/regex is generated.
set -euo pipefail
pin=8fa77ba34a6cc500cb5905f9ccae40c7bd6123f9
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
