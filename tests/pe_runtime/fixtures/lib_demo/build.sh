#!/bin/sh
# Build the PE runtime fixtures inside the mcforge-pe-runtime image.
#
#   libgreet.dll         x64 DLL, preferred base 0x180000000, ASLR-capable
#                        (--dynamicbase), so it carries base relocations.
#                        libgcc/libstdc++ are linked statically so the DLL
#                        needs nothing beyond system DLLs under Wine.
#   libgreet_signed.dll  the same DLL Authenticode-signed with a
#                        throwaway self-signed certificate, for testing
#                        signature stripping.
#   host.exe             loads libgreet.dll at runtime; see host.c.
set -eu

cd "$(dirname "$0")"

CC=x86_64-w64-mingw32-gcc
CXX=x86_64-w64-mingw32-g++

$CC -O0 -g -c libgreet.c -o libgreet.o
$CXX -O0 -g -c greet_eh.cpp -o greet_eh.o
$CXX -shared -o libgreet.dll libgreet.o greet_eh.o \
    -static-libgcc -static-libstdc++ \
    -Wl,--image-base,0x180000000 \
    -Wl,--dynamicbase \
    -Wl,--high-entropy-va

$CC -O0 -g -o host.exe host.c

# Throwaway code-signing certificate; regenerated each build.
openssl req -x509 -newkey rsa:2048 -nodes -days 1 \
    -subj "/CN=mcforge test signer" \
    -keyout signer.key -out signer.crt >/dev/null 2>&1
osslsigncode sign -certs signer.crt -key signer.key \
    -in libgreet.dll -out libgreet_signed.dll >/dev/null
rm -f signer.key signer.crt libgreet.o greet_eh.o
