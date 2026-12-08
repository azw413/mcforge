# PE runtime harness

Loads and runs rewritten PE (`.exe` / `.dll`) output, the way
`tests/elf_runtime` and `tests/macho_runtime` do for ELF and Mach-O. This is
Phase 0 of [`PeAppendedSection.md`](../../PeAppendedSection.md).

## How it works

- The `mcforge-pe-runtime` Docker image (amd64) holds MinGW-w64 (to build
  fixtures), Wine (to run them) and `osslsigncode` (to sign one).
- The fixture is built once per test run (`build.sh`, in
  `target/tmp/pe_runtime/_shared_build/`). Each test copies the built files
  into its own directory under `target/tmp/pe_runtime/<test>/`, rewrites the
  DLL, and runs `host.exe` under Wine. Per-test directories keep parallel
  tests from overwriting each other's files; building once keeps parallel
  C++ compiles under emulation from exhausting Docker's memory.
- `host.exe` loads `libgreet.dll` with `LoadLibrary`. Given `rebase` as its
  first argument it first reserves the DLL's preferred base
  (`0x180000000`), so the loader must relocate the DLL and apply its base
  relocations. Most tests run both ways: base-relocation bugs only show up
  when the image is actually rebased.

See the comments in `fixtures/lib_demo/host.c` for the modes and their
expected output.

## Setup (one-time)

```sh
tests/pe_runtime/setup.sh
```

On Apple Silicon the image runs under emulation. Turning on Docker
Desktop's "Use Rosetta for x86_64/amd64 emulation" makes it much faster.

## Running

```sh
cargo test --test pe_runtime -- --ignored --nocapture
```

Set `MCFORGE_PE_RUNTIME_IMAGE` to use a different image tag.

## Caveat

Wine's loader is more forgiving than Windows' (for example it doesn't
check the PE checksum). Passing here is necessary but not sufficient; real
Windows CI runners are planned as the final check.
