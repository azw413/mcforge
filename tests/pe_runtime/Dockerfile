# x64 Windows test environment for the PE runtime harness
# (see PeAppendedSection.md, Phase 0).
#
# MinGW-w64 builds the fixtures (a DLL + host EXE) and Wine runs them.
# osslsigncode + openssl produce a signed copy of the DLL so signature
# stripping can be tested. The image is amd64 because Wine runs x64 PE
# natively only on an x86-64 host; on Apple Silicon Docker emulates it.
#
# Build:
#   tests/pe_runtime/setup.sh

FROM --platform=linux/amd64 debian:bookworm-slim

ENV DEBIAN_FRONTEND=noninteractive

RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        gcc-mingw-w64-x86-64 \
        g++-mingw-w64-x86-64 \
        binutils-mingw-w64-x86-64 \
        wine \
        wine64 \
        osslsigncode \
        openssl \
        ca-certificates \
    && rm -rf /var/lib/apt/lists/*

# Wine keeps its state in a prefix; create it once at build time so the
# first test doesn't pay for it (and doesn't print first-run noise).
# WINEDEBUG=-all silences Wine's diagnostic chatter on stderr.
ENV WINEPREFIX=/opt/wineprefix \
    WINEDEBUG=-all \
    WINEDLLOVERRIDES="mscoree,mshtml="
RUN wine wineboot --init && wineserver -w

WORKDIR /work
