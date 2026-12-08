#!/bin/sh
# One-shot setup for the PE runtime harness: checks Docker and builds the
# `mcforge-pe-runtime` image (MinGW-w64 + Wine + osslsigncode, amd64).
#
# On Apple Silicon the amd64 image runs under emulation. Docker Desktop's
# "Use Rosetta for x86_64/amd64 emulation" setting makes it much faster
# than the default QEMU emulation, but either works.
#
# Usage:
#     tests/pe_runtime/setup.sh
#     MCFORGE_PE_RUNTIME_IMAGE=my/tag tests/pe_runtime/setup.sh

set -eu

IMAGE_TAG="${MCFORGE_PE_RUNTIME_IMAGE:-mcforge-pe-runtime}"
HARNESS_DIR="$(cd "$(dirname "$0")" && pwd)"

if ! command -v docker >/dev/null 2>&1; then
    echo "error: docker not found on PATH." >&2
    exit 1
fi
if ! docker version >/dev/null 2>&1; then
    echo "error: docker is installed but the daemon isn't reachable." >&2
    echo "  Start Docker Desktop, or check \`systemctl status docker\`." >&2
    exit 1
fi

echo "Building image $IMAGE_TAG from $HARNESS_DIR ..."
docker build --platform linux/amd64 -t "$IMAGE_TAG" "$HARNESS_DIR"

echo
echo "Done. Run the harness with:"
echo "  cargo test --test pe_runtime -- --ignored --nocapture"
