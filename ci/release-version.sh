#!/usr/bin/env bash
# Checks that TAG is a release tag of this project and matches the version in Cargo.toml and
# Cargo.lock. Prints version=, tag= and prerelease= lines, ready for $GITHUB_OUTPUT.
# Without TAG it takes the version from Cargo.toml (test run of the release workflow).
# Usage: ci/release-version.sh [TAG]
set -euo pipefail

fail() {
    # GitHub shows ::error:: lines on the summary page of the run.
    if [ -n "${GITHUB_ACTIONS:-}" ]; then echo "::error::$*" >&2; else echo "error: $*" >&2; fi
    exit 1
}

cd "$(dirname "$0")/.."
name=gnome-desktop-mcp
# The [package] table is the first in Cargo.toml, so its version is the first one.
manifest=$(sed -n '/^version = "/{s/^version = "\(.*\)"$/\1/p;q}' Cargo.toml)
lock=$(grep -A 1 -x "name = \"$name\"" Cargo.lock | sed -n 's/^version = "\(.*\)"$/\1/p')
tag=${1:-v$manifest}

num='(0|[1-9][0-9]*)'
pattern="^v$num\\.$num\\.$num(-(alpha|beta|rc)\\.[1-9][0-9]*)?\$"
[[ $tag =~ $pattern ]] ||
    fail "'$tag' is not vX.Y.Z or vX.Y.Z-(alpha|beta|rc).N with N from 1"
[ "${tag#v}" = "$manifest" ] || fail "tag $tag, but Cargo.toml has version $manifest"
[ "$lock" = "$manifest" ] ||
    fail "Cargo.lock has version $lock, Cargo.toml has $manifest; run: cargo update --workspace"

case "$tag" in *-*) prerelease=true ;; *) prerelease=false ;; esac
printf 'version=%s\ntag=%s\nprerelease=%s\n' "$manifest" "$tag" "$prerelease"
