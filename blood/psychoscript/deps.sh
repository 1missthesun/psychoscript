#!/usr/bin/env bash
# Stages pkg/regex (and its test_deps sibling pkg/verify) from the public anomalyco/blood release.
# Run from the workspace containing psychoscript/; pkg/{regex,verify} are generated.
set -euo pipefail
tag=v0.0.23
pin=f3fc22cb0beab5bef698feaf274a7d472deb61af
repo=${BLOOD_REPO:-../blood}
if ! git -C "$repo" cat-file -e "$pin^{commit}" 2>/dev/null; then
    cache_root=${XDG_CACHE_HOME:-${HOME:-${LOCALAPPDATA:-.}}/.cache}
    repo=$cache_root/psychoscript/blood.git
    [[ -d $repo ]] || git init -q --bare "$repo"
    if ! git -C "$repo" cat-file -e "$pin^{commit}" 2>/dev/null; then
        git -C "$repo" fetch -q --depth=1 https://github.com/anomalyco/blood.git "refs/tags/$tag:refs/tags/$tag"
        got=$(git -C "$repo" rev-parse "$tag^{commit}")
        if [[ $got != "$pin" ]]; then
            echo "error: anomalyco/blood tag $tag resolved to $got, expected $pin" >&2
            exit 1
        fi
    fi
fi

mkdir -p pkg
stage=$(mktemp -d pkg/.regex.XXXXXXXX)
trap 'rm -rf "$stage"' EXIT
git -C "$repo" archive "$pin" pkg/regex pkg/verify | tar xf - -C "$stage"
rm -rf pkg/regex pkg/verify
mv "$stage/pkg/regex" pkg/regex
mv "$stage/pkg/verify" pkg/verify