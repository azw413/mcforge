# mcforge

`mcforge` is a Rust library for reading, analysing and **rewriting compiled
binaries**. It takes an unmodified shared library or executable, lets you
change its code and data or graft new code onto it, and writes back a file
that the platform's loader still accepts.

It covers three binary formats (ELF, Mach-O, PE/COFF) and three instruction
sets (AArch64, ARMv7 ARM + Thumb, x86 / x86_64). AArch64 on ELF and Mach-O
gets the deepest support. Rewritten output is checked by running it: under
QEMU for Linux, natively under `dyld` on Apple Silicon.

## At a glance

**Formats**

| | Read | Write unchanged | Edit code in place | Append new code / data |
|---|---|---|---|---|
| ELF relocatable (`.o`) | ✓ | ✓ | ✓ | — |
| ELF shared object / executable (32- and 64-bit) | ✓ | ✓ | ✓ | ✓ new `PT_LOAD` segments |
| Mach-O object (`.o`) | ✓ | ✓ | ✓ | — |
| Mach-O dylib / executable (64-bit) | ✓ | ✓ (re-signed ad hoc) | ✓ | ✓ inside `__TEXT`, or a new segment |
| COFF object (`.obj`) | ✓ | ✓ | ✓ | — |
| PE executable / DLL (`.exe`, `.dll`) | ✓ | ✓ byte-identical | ✓ | ✓ a new section (x64) |

**Instruction sets**

| | Decode | Encode | CFG | Symbolic rewrite |
|---|---|---|---|---|
| AArch64 | ✓ imported opcode table | ✓ typed templates | ✓ | ✓ full: macros, branch widening, appended functions |
| ARMv7 ARM + Thumb | ✓ tables imported from GNU binutils | ✓ | ✓ | ✓ including appended functions |
| x86 / x86_64 | ✓ via [`iced-x86`](https://crates.io/crates/iced-x86) | ✓ | ✓ | Partial: functions relocated with an entry trampoline (see Limitations) |

## What you can do

### Inspect

- Parse any supported file into one format-neutral `Container`: sections,
  symbols, relocations, and functions taken from symbols, with DWARF filling
  the gaps when a binary is stripped. Relocations from every format are
  mapped onto one neutral enum.
- Disassemble by linear sweep, or by recursive descent from entry points,
  which treats unreachable bytes as data and copes with real shipped
  binaries. Build a control-flow graph whose classifier works for every
  architecture.
- Read Objective-C metadata with `read_objc_metadata`: classes, categories,
  protocols, methods, ivars and properties. Pointers are resolved through
  chained fixups.
- Read Swift metadata with `read_swift_metadata`: classes, structs, enums,
  fields, protocols and conformances from the `__swift5_*` sections.
- Use the low-level Mach-O parsers and serialisers directly: chained fixups
  (`LC_DYLD_CHAINED_FIXUPS`), export trie, `LC_DYLD_INFO` rebases,
  `__unwind_info`, and `nlist` symbol tables.

### Rewrite existing code

- Lift a text section into an editable IR whose branch and address operands
  are **symbolic** (`Target::Symbol` / `Target::Block`), not raw
  displacements.
- Edit it: replace, insert or remove instructions, redirect branches and
  address computations, then lay it out again and emit it.
  - Conditional branches that end up out of range are widened
    (`b.cond` → inverted `b.cond` over a `b`).
  - An out-of-range `ADR` is widened to `ADRP` + `ADD`.
  - `ADRP` + `ADD` and `ADRP` + `LDR`/`STR` pairs are fused into macros
    that move as a unit.
- Edit data sections as pointer + bytes items, for example to swap a vtable
  slot.
- x86: move a function into an appended segment or a gap in existing
  code, and patch a `jmp` trampoline over its original entry
  (`BinaryEditor::relocate_function`, or `lift` with `LiftMode::PatchOnly` +
  `add_trampoline`). Switch jump tables are cloned for the copy, and the
  original body can be scrubbed (`RelocateOptions::scrub_original`). The rest of `.text` is written out unchanged, so its
  RIP-relative references stay valid. In the moved copy, RIP-relative
  operands are re-encoded for their new address. Branches are relaxed:
  each keeps its short form unless its target is out of reach, so a
  function moved as a whole keeps its layout.

### Extend a binary

All through the `BinaryEditor` API:

- **`add_function`**: append a new function. It can call existing PLT-bound
  imports directly, and through a single imported `dlsym` it can reach any
  symbol the loader can see, e.g. `dlsym(RTLD_DEFAULT, "printf")`.
- **`add_function_exported`**: append a function and export it, so callers
  can find it with `dlopen` + `dlsym`.
  - ELF: rebuilds `.dynsym`, `.dynstr` and `.gnu.version`, and regenerates
    `.gnu.hash`.
  - Mach-O: rebuilds the export trie and `LC_SYMTAB`.
- **`add_x86_function(name, locals, body)`** (x86-64): a new function in a
  standard frame, with generated unwind info on PE so it can call other
  code. Build bodies with the `rewrite::x86` helpers, e.g.
  `call_through(binary.pe_import_slot("GetProcAddress")?)`,
  `lea_rip(Gpr::Rcx, address)`, `jmp`/`call`/`jcc` to a `Target`, and
  `bytes(&[...])` for any other position-independent machine code.
- **`add_data`** / **`add_writable_data`**: append read-only data, or
  runtime-writable data in its own R+W segment (ELF only).
- **`add_initialiser(name, body, position)`**: run code at load time.
  - `First` / `Last` take over an existing `.init_array` slot (or Mach-O
    `__init_offsets` slot) and chain on to the original constructor, so it
    still runs.
  - `Append` (ELF) adds a new slot.
  - AArch64 ELF uses `.rela.dyn`; ARMv7 ELF32 accepts ARM and Thumb bodies,
    rebuilds `.rel.dyn` with 4-byte constructor slots, and preserves Thumb
    mode when chaining through the original constructor.
- **`add_library_dependency`** / **`remove_library_dependency`**: add or
  drop a `DT_NEEDED` entry (ELF) or an `LC_LOAD_DYLIB` command (Mach-O).
  When the ELF `.dynamic` section has no spare slots, it is moved into the
  appended segment automatically. This handles Android NDK output.
- **Choose where new code goes**:
  - `reserve_text_region` + `add_function_in` / `add_data_in` /
    `add_raw_code_in` carve space out of a reserved region.
  - `place_plan_in_holes` / `place_plan_scattered` fill gaps in existing
    code.
  - Mach-O: `reserve_text_grow` grows `__TEXT` and shifts everything after
    it consistently, including chained fixups, the export trie,
    `__unwind_info`, `LC_DYLD_INFO` rebases, symbol table values and
    `__init_offsets`.

### Write the result

`commit_to_bytes` chooses the right writer: an in-place edit when
everything fits, or an appended segment when it doesn't. Mach-O output is
re-signed ad hoc by writing a temporary file and executing `codesign` (so
the tool must be available when signing is enabled); use
`commit_to_bytes_unsigned` for a side-effect-free byte stream to sign
yourself.

## Mach-O placement and the App Store

By default, new code and data for a Mach-O file go into free space inside
the existing `__TEXT` segment, or into a grown `__TEXT`. The App Store
rejects binaries with extra executable segments, and this keeps them out.

Exporting a new symbol or adding a library dependency still needs a new
segment. Call `editor.binary.prohibit_new_segments()` to make any operation
that would need one fail immediately with
`EditError::WouldCreateNewSegment`, rather than producing a file that
loads but fails App Store review.

## Names of appended segments and sections

The loader ignores the names of the segments and sections that a commit
adds, but anyone inspecting the output can see them. By default each editor
uses fixed, transparent names (`AppendedSectionNames::deterministic()`), so
rewriting the same input with the same operations produces reproducible
bytes.

For non-constant names shaped like ordinary toolchain output, opt into
`AppendedSectionNames::random()` explicitly. To choose exact names yourself,
for example to blend in or to satisfy a downstream layout convention:

```rust
use mcforge::rewrite::AppendedSectionNames;

editor.binary.set_appended_section_names(AppendedSectionNames {
    code: ".text.hot".into(),
    writable: ".data.rel.local".into(),
    macho_segment: "__TEXT_EXEC".into(), // at most 16 bytes
    macho_section: "__text".into(),      // at most 16 bytes
    pe_code: ".text2".into(),            // at most 8 bytes
})?;

// The names this editor will use, whether deterministic, random, or set:
let names = editor.binary.appended_section_names();
```

## Architecture

The crate has four modules in a directed dependency graph. `container` and
`mc` are independent lower layers; `isa` depends on both, and `rewrite`
depends on all three:

```text
rewrite     layout, emit, BinaryEditor                       src/rewrite
   |
isa         per-architecture decode / encode / symbolic IR   src/isa/{aarch64,armv7,x86}
   |------------+----------------
mc          neutral instruction views, control flow + CFG    src/mc
container   format-neutral binaries + format writers         src/container
```

The important direction is dependency inversion at the ISA boundary: `mc`
owns architecture-neutral traits and analysis algorithms, while each ISA
implements those traits. Symbolic machine-instruction IR is owned by `isa`
because it is typed directly by ISA-associated operand and mnemonic types;
`rewrite::ir` re-exports it for the rewrite pipeline. ISA production code
therefore does not import the rewrite layer.

- **Container**: `Container::from_bytes` parses with the
  [`object`](https://crates.io/crates/object) crate (plus
  [`gimli`](https://crates.io/crates/gimli) for DWARF) into neutral types.
  Linked inputs also keep a format "image" (`ElfImage`, `MachOImage`,
  `PeImage`) that records what the neutral model leaves out: program
  headers, `.dynamic`, load commands, PLT stub addresses and file
  placement. `Container::to_bytes` uses the image to reproduce the input's
  layout faithfully.
- **ISA**: AArch64 and ARMv7 are driven by imported opcode tables decoded
  into typed operands. x86 uses `iced-x86` internally; neither decoding,
  inspection nor building code needs iced types (an unstable
  `isa::x86::iced` escape hatch exposes them). Every ISA implements
  the neutral `mc` instruction traits and owns the typed symbolic machine IR
  consumed by rewriting.
- **mc**: owns the architecture-neutral decoded-instruction facade,
  classifies control flow (`Fall`, `Jump`, `ConditionalJump`, `Call`,
  `Return`, indirect forms, `Trap`), and builds basic blocks and the
  `ControlFlowGraph` generically over those traits.
- **rewrite**: the lower-level pipeline below, wrapped by `BinaryEditor`.

```text
bytes → disassemble → CFG → RewritePlan::lift → edits
      → lay_out (iterates until no branch is out of range) → emit
      → commit_to_container → Container::to_bytes
```

Everything in the rewrite layer is exported from `mcforge::rewrite`;
`mcforge::rewrite::{aarch64, arm, thumb, x86}` name the generic types for one
instruction set (`aarch64::RewriteInstruction`) and hold its instruction
builders. Error enums, and enums that grow as formats and instruction sets
gain coverage, are `#[non_exhaustive]`, so match them with a `_` arm.

## Quick tour

### Decode

```rust
use mcforge::isa::aarch64::{self, DecodedOperand};

let insn = aarch64::decode_instruction(0x1000, 0x9400_0010)?; // bl #0x40
println!("{} {}", insn.format_mnemonic(), insn.format_operands());
if let Some(DecodedOperand::BranchTarget(target)) = insn.operands.first() {
    assert_eq!(*target, 0x1040);
}
```

### Open a binary and list its functions

```rust
use mcforge::container::Container;
use mcforge::isa::aarch64;

let bytes = std::fs::read("libgreet.so")?;
let container = Container::from_bytes(&bytes)?;

for section in container.text_sections() {
    let (base, code) = section.for_disassembly().unwrap();
    let instructions = aarch64::disassemble_bytes(base, code)?;
    println!("{}: {} instructions at {base:#x}", section.name, instructions.len());
}
for function in container.functions() {
    println!("fn {} @ {:#x} ({} bytes)", function.name, function.address, function.size);
}
```

### Append a function and redirect an existing one to it

```rust
use mcforge::container::Container;
use mcforge::isa::aarch64::{Aarch64Isa, Register};
use mcforge::rewrite::{aarch64, BinaryEditor, Target};

let bytes = std::fs::read("libgreet.so")?;
let container = Container::from_bytes(&bytes)?;
let mut editor = BinaryEditor::for_section(&container, ".text")?;

// `binary` holds whole-binary operations; `text` is the lifted section.
// `split_mut` hands out both at once.
let (binary, text) = editor.split_mut::<Aarch64Isa>()?;

let message = binary.add_data("hello_msg", b"hello from new code\0", 1)?;
let puts = binary.symbol_by_name("puts")?; // an import of the library
// Build the body from instruction words, with helpers for anything
// that refers to a symbol.
let body = [
    aarch64::words(&[
        0xa9bf7bfd, // stp x29, x30, [sp, #-16]!
        0x910003fd, // mov x29, sp
    ])?,
    aarch64::load_address(Register::x(0), Target::Symbol(message))?.to_vec(),
    vec![aarch64::bl(Target::Symbol(puts))],
    aarch64::words(&[
        0xa8c17bfd, // ldp x29, x30, [sp], #16
        0xd65f03c0, // ret
    ])?,
]
.concat();
let hook = binary.add_function("hello_hook", body)?;

// Make greet_double's first instruction a tail call to the new function.
let entry = binary.function_address("greet_double")?;
text.replace_instruction_at(entry, aarch64::b(Target::Symbol(hook)))?;

std::fs::write("libgreet.rewritten.so", editor.commit_to_bytes()?)?;
```

The same code works on a Mach-O dylib: use `__text` and underscore-prefixed
symbol names such as `_greet_double`.

## Examples

Run any of them with `cargo run --example NAME -- ARGS`.

| Example | What it shows |
|---|---|
| `dump` | Inspect an ELF or Mach-O file (including fat binaries): headers, sections, symbols, functions, DWARF, relocations, symbol-resolved disassembly; `--cfg NAME` draws a function's CFG |
| `relocs_probe` | Summarise the byte spans an `.so`'s dynamic relocations patch at load time, which a rewriter must not overwrite |
| `text_edit_so` | In-place `.text` edit of an `.so` (`greet_double` changed from `n*2` to `n*4`) |
| `decorate_so` | Append a function and tail-call into it from an existing one |
| `decorate_so_with_log` | Appended code that finds `puts` through `dlsym` and logs before returning |
| `call_printf_via_dlsym` | Call `printf`, which the library doesn't import, through a single `dlsym` import |
| `add_initialiser` | Run appended code at load time by taking over an `.init_array` slot |
| `export_function` | Export an appended function and resolve it through `dlopen` / `dlsym` |
| `cna_repro` | Regression check: `add_library_dependency` on a real Android NDK `.so` |

The `.so` examples use the ELF runtime fixture; see
`tests/elf_runtime/README.md` to build it.

## Testing

```sh
cargo test                     # ~600 unit tests plus the integration tests
                               # that don't need extra tooling
```

The harnesses below need extra tooling, so (apart from x86) they are
`#[ignore]`d. Each one rewrites a fixture, then **loads and runs** the
output and checks what it prints.

| Harness | Needs | Run |
|---|---|---|
| Mach-O (`tests/macho_runtime`) | macOS on Apple Silicon, `clang`, `codesign` | `cargo test --test macho_runtime -- --ignored` |
| ELF AArch64 (`tests/elf_runtime`) | Docker; QEMU binfmt on x86 hosts. One-off setup: `tests/elf_runtime/setup.sh` | `cargo test --test elf_runtime -- --ignored` |
| PE x64 (`tests/pe_runtime`) | Docker; one-off setup: `tests/pe_runtime/setup.sh`. Runs MinGW-built fixtures under Wine, normally and force-rebased | `cargo test --test pe_runtime -- --ignored` |
| ELF ARMv7 (`tests/arm_elf32_runtime`) | Docker; one-off setup: `tests/arm_elf32_runtime/setup.sh` | `cargo test --test arm_elf32_runtime -- --ignored` |
| x86 (`tests/x86_run`) | `x86_64-linux-gnu-gcc`, a cross `ld`, `qemu-x86_64`. Not ignored: these tests run with `cargo test` and skip themselves when the tools are missing | `cargo test --test x86_run` |
| Disassembler vs `otool` | macOS `otool` | `cargo test --test otool_compare -- --ignored` |
| Disassembler vs `objdump` | `arm-linux-gnueabihf-objdump` | `cargo test --test objdump_compare -- --ignored` |

Environment variables:
- Runtime image tags: `MCFORGE_RUNTIME_IMAGE`, `MCFORGE_ARMV7_RUNTIME_IMAGE`,
  `MCFORGE_PE_RUNTIME_IMAGE`.
- `otool` comparison: `MCFORGE_COMPARE_BINARY` (the binary to compare) and
  `MCFORGE_COMPARE_STRICT=1`.
- `objdump` comparison: `MCFORGE_ARMV7_COMPARE_STRICT=1`.

## Limitations

- **Existing functions can't grow in place.** An edit that makes a function
  longer than its original size isn't supported. Instead, put the code in a
  new function with `add_function` and tail-call into it.
- **No new imports.** No new PLT/GOT entries are created for symbols the
  input doesn't already import. Use a `dlsym` import to reach them at
  runtime.
- **Exports are unversioned.** `add_function_exported` doesn't emit
  `.gnu.version_d` definitions.
- **`.eh_frame_hdr` is copied unchanged.** New code has no unwind entries.
- **`PT_PHDR` is dropped, not rewritten,** when an ELF segment is appended.
  The glibc and bionic loaders tolerate this.
- **Writable appended data is ELF-only.** Mach-O appended data is read-only.
- **x86 can't re-assemble a whole section.** Lifting and re-emitting all of
  `.text` breaks the RIP-relative and data references of real binaries.
  Only per-function relocation plus a trampoline is supported.
- **PE support is partial.** On x64, `BinaryEditor::relocate_function`
  moves functions, including C++ functions with try/catch and switch jump
  tables, into a new section behind trampolines, keeping base relocations
  and exception-table entries correct. It can scrub the original body.
  It refuses functions with MSVC exception handlers or unrecognised
  indirect jumps. New functions (`add_x86_function`) can call existing code and
  imports, and get generated unwind info. Exports, new imports,
  initialisers and writable data aren't supported yet. x86 and ARM64 PE
  come later. Progress: see `PeAppendedSection.md`.
- **No branch islands.** `b` / `bl` targets beyond ±128 MiB aren't reached.
  `Target::Constant` (literal pools) isn't resolved by layout.
- **Indirect branches aren't followed.** There is no jump-table or vtable
  analysis, so recursive descent can't follow indirect targets.
- **DWARF coverage is narrow.** Only `DW_TAG_subprogram`, with its
  declaration file and line, is lifted.
- **Swift metadata coverage is partial.** `__swift5_capture`,
  `__swift5_mpenum`, `__swift5_assocty` and generic instantiation patterns
  aren't read.

## Licence

mcforge is free software under the [GNU General Public License v3.0 only](LICENSE)
(`GPL-3.0-only`, as declared on crates.io). Anything you distribute that links
mcforge must therefore also be distributed under GPLv3.

If that doesn't suit your use, a **commercial licence** is available that
exempts the licensee from the GPLv3 obligations. Its terms are in
[LICENSE-commercial](LICENSE-commercial); to obtain one, contact the repository
owner through [GitHub](https://github.com/azw413).
