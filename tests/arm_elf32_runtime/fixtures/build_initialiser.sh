#!/bin/sh
# Build Linux ARMv7 constructor-chain fixtures for the ignored qemu tests.
set -eu

cd "$(dirname "$0")"
for mode in arm thumb; do
    # -O1 can fold these static constructors into initial data at compile
    # time. Keep real .init_array entries for the loader-execution test.
    clang --target=arm-linux-gnueabihf \
        -fuse-ld=lld \
        -O0 "-m$mode" \
        -fPIC -shared \
        -Wl,--build-id=none \
        -o "libinitialiser-$mode.so" \
        initialiser_lib.c
done

clang --target=arm-linux-gnueabihf \
    -fuse-ld=lld \
    -O1 -marm \
    -o initialiser-host \
    initialiser_host.c \
    -ldl
