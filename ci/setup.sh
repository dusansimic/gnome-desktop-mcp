#!/usr/bin/env bash
# Installs the Fedora packages for a CI job: `build` or `desktop` (build + desktop).
set -euo pipefail

case "${1:-}" in
    build) lists=(packages-build.txt) ;;
    desktop) lists=(packages-build.txt packages-desktop.txt) ;;
    *)
        echo "usage: $0 build|desktop" >&2
        exit 2
        ;;
esac

cd "$(dirname "$0")"
mapfile -t packages < <(grep -hvE '^[[:space:]]*(#|$)' "${lists[@]}")

sudo=()
[ "$(id -u)" -eq 0 ] || sudo=(sudo)

"${sudo[@]}" dnf -y install --setopt=install_weak_deps=False "${packages[@]}"
