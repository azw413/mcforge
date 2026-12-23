# ARMv7 ELF32 runtime smoke test

Minimal end-to-end harness for the editor's ARMv7 ELF32 code
paths. Mirrors the structure of `tests/elf_runtime/` but at a
smaller scope: no-op round-trip smoke tests and constructor-carrier
execution tests.

## What it covers

Builds a tiny ARMv7 `hello` binary under
`linux/arm/v7` Docker, runs it (unmodified) under qemu-user to
record the baseline output, then loads it through the editor,
commits to bytes, runs the rewritten binary, and asserts the
output is byte-identical.

Catches the "rewriter produces an ELF that no longer loads"
class of bug — the kind unit tests can't see because they
don't actually execute the rewritten binary.

The constructor test builds ARM and Thumb shared libraries at `-O0`
(so Clang does not fold the constructors into initial data), injects
First/Last/Append initialisers, and checks the exact event sequence under
qemu-arm. First covers every ARM/Thumb wrapper/original mode combination;
Last and Append cover same-mode chaining. The host also calls an exported
function after `dlopen` to verify the rewritten library remains usable.
Generated host/library binaries and `scratch/` are gitignored.

Structural Android NDK fixture tests live separately in
`tests/armv7_initialisers.rs` and run in the ordinary `cargo test` suite;
they do not claim Android execution.

## What it does NOT cover

- `add_library_dependency` / `remove_library_dependency` runtime
  behaviour. Those are exercised at the unit-test level
  against `tests/libtool-checker.so` (see
  `src/tests/editor.rs`). A full runtime suite mirroring
  `tests/elf_runtime/`'s ~20 tests is future work.
- ARM-mode (A32) lift/commit. The default Thumb-2 codegen in
  this fixture exercises only the Thumb path.

## Setup

```sh
tests/arm_elf32_runtime/setup.sh
```

Installs QEMU armhf binfmt handlers if needed (no-op on macOS
and arm64 hosts) and builds the `mcforge-armv7-runtime` image.

## Running

```sh
cargo test --test arm_elf32_runtime -- --ignored --nocapture
```

All tests are `#[ignore]`d; they require Docker + the image
built by `setup.sh`.
