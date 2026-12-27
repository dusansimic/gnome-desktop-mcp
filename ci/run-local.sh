#!/usr/bin/env bash
# Runs what GitHub Actions runs, in the same Fedora image, with podman or docker.
set -euo pipefail

image=${GDM_CI_IMAGE:-registry.fedoraproject.org/fedora:44}
repo=$(cd "$(dirname "$0")/.." && pwd)

if command -v podman >/dev/null; then
    engine=podman
elif command -v docker >/dev/null; then
    engine=docker
else
    echo "neither podman nor docker is installed" >&2
    exit 1
fi

# Leave two cores free so the machine stays usable.
cpus=$(($(nproc) - 2))
[ "$cpus" -ge 1 ] || cpus=1

# The repository is read-only inside; build output goes to named volumes.
exec "$engine" run --rm \
    --cpus="$cpus" \
    --shm-size=1g \
    -v "$repo:/work:ro,z" \
    -v gnome-desktop-mcp-target:/target \
    -v gnome-desktop-mcp-cargo:/root/.cargo \
    -e CARGO_TARGET_DIR=/target \
    -e CARGO_TERM_COLOR=always \
    -w /work \
    "$image" \
    bash -euo pipefail -c '
        step() { printf "\n==== %s\n" "$*"; "$@"; }
        step ci/setup.sh desktop
        step just lint
        step just test-unit
        step ci/with-services.sh just test-integration
        step ci/with-services.sh just test-e2e
    '
