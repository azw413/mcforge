# Appended code sections for PE in `mcforge` — design spec

Status: design agreed 2026-12-08. Phases 0 (test rig), 1 (writer: add a
section), 2 (editor wiring, x64), 3 (unwind data, x64) and 4 (new
functions calling imports, x64) and 5 (jump tables and scrubbing, x64)
done 2026-12-08; Phase 6 not started. This brings PE
(`.exe` / `.dll`) up to what ELF and Mach-O already support: moving
existing functions out of `.text` into a new executable section, and
creating new functions there.

## Decisions

| Question | Decision |
|---|---|
| Architectures | x86, x64 and ARM64, **x64 first**. x86 and ARM64 follow once x64 is solid (Phase 6). |
| Placement | A **new executable section** after the last section. Growing `.text` into its own padding is a later, optional mode. |
| Authenticode signatures | **Always stripped.** Any edit invalidates the signature; the output must be re-signed out of band. |
| Work to support | **Move** existing functions from `.text` into the new section (with a trampoline at the original entry), and **create** new functions there. |
| Order of work | **Test rig first** (Phase 0), so that every later phase is checked by actually loading and running the output. |

## Why

The current PE support only edits in place. The writer
(`src/container/pe_writer.rs`) copies the original file and overwrites
edited sections at their original offsets; it rejects anything that makes
a section longer. In the editor, PE returns `AppendUnsupportedKind`
from `pending_append_vaddr`, so `add_function`, `add_data` and the x86
relocate-and-trampoline flow have nowhere to put new code.

Moving functions into a new section is the core of what the tool does on
the other formats, and the x86 relocate-and-trampoline flow already exists
(`add_function_from_plan` + `prepare_text_patch` + `add_trampoline`,
exercised on ELF by `tests/x86_run.rs`). PE needs three things: somewhere
to put the code, a writer that can add it, and correct handling of the
PE features that ELF and Mach-O deal with differently.

## What makes PE hard

The new section itself is simple. These are what turn "it loads" into
"it keeps working":

1. **Base relocations (`.reloc`).** When Windows loads an image somewhere
   other than its preferred base (ASLR does this by default), it adds the
   difference to every location listed in the base-relocation table.
   - If a trampoline's `jmp` overwrites bytes that are listed, Windows will
     "fix up" the `jmp` at load time and corrupt it.
   - Absolute addresses in moved or new code, and pointers in appended
     data, need new entries, or they point at the wrong place after
     rebasing.
   - These bugs only show up when the image is actually rebased, so the
     test rig must force rebasing (see Phase 0).
   - Today's in-place PE edits never adjust base relocations either, so an
     in-place edit of relocated bytes is probably already broken. Phase 0
     should include a test for this.
2. **Unwind tables (`.pdata`).** On x64 and ARM64, Windows finds a
   function's unwind information through the exception directory. Code
   with no entry is assumed to be a leaf function (no calls, no stack
   frame). If an exception or stack walk passes through a moved non-leaf
   function that has no entry, unwinding goes wrong and the process is
   terminated. Moved functions therefore need entries in a rebuilt
   exception table.
3. **Exception-handler data that names code addresses.** Some handler
   data refers to code by position:
   - GCC/MinGW (`__gxx_personality_seh0`): the language-specific data gives
     landing pads as offsets from the function start, so it stays valid
     if the moved function keeps the same internal layout.
   - MSVC (`__C_specific_handler` scope tables, `__CxxFrameHandler3/4`
     IP-to-state maps): these contain absolute RVAs of code ranges, so they
     must be copied and rewritten for the new location.
4. **Indirect jumps inside a moved function.** Switch statements compile
   to jump tables whose entries point at blocks in the *original*
   function. A moved function that keeps using the old table jumps back
   into the old code, which is wrong if the old code has been scrubbed.
   - GCC: entries are offsets relative to the table (in `.rdata`).
   - MSVC: entries are RVAs, often placed in `.text` right after the
     function.
5. **Header layout.** Every section needs a 40-byte entry in the section
   table, and the table has to fit before the first section's raw data.
   File offsets and memory addresses (RVAs) are separate, so a section can
   move in the file without moving in memory.
6. **File-offset references.** A few things refer to positions in the file
   rather than in memory: the certificate table (security directory, whose
   "VirtualAddress" is really a file offset), the debug directory's
   `PointerToRawData`, and any overlay (extra data after the last
   section, used by installers and self-extractors).
7. **Checksum.** The optional header's `CheckSum` must be correct for
   drivers and for images loaded at boot. The algorithm is cheap, so it is
   always recomputed.
8. **Control Flow Guard.** If the image enables CFG, every *indirect* call
   target must be listed in a table in the load configuration. Direct
   jumps and calls are unaffected, so trampolines are fine. New code that
   is reached through a function pointer (callbacks, vtable entries,
   exports) must be added to the table, or Windows kills the process.

## Moving a function: the invariants

The safe way to move a function, and the checks that refuse unsafe cases:

- **Keep the internal layout identical.** Layout uses branch relaxation:
  every branch starts at its source size, and only one whose target is out
  of reach grows to rel32. Branches inside the moved function keep their
  displacement and stay short, and RIP-relative operands and `rel32` calls
  change value but not size, so the copy's layout normally matches the
  original exactly. Then existing unwind data and GCC exception data stay
  valid, and the moved function can share the original `UNWIND_INFO`. If
  an offset the unwind data depends on did change (e.g. a short branch
  leaving the function had to grow), refuse to move the function rather
  than emit wrong unwind data.
- **Trampoline:** a 5-byte `jmp rel32` at the original entry. Refuse
  functions shorter than 5 bytes. Remove any base-relocation entries that
  overlap the trampoline.
- **References to the old entry** (calls, function pointers, vtables,
  exports, CFG table) keep working, because they land on the trampoline.
- **Leave the original body in place by default.** Code that jumps into
  the middle of the old function (GCC hot/cold `.cold` fragments, shared
  tails) still finds valid code. Scrubbing the original (filling it with
  `int3`) is opt-in, and it is refused if anything is found that branches
  into the middle of the function.
- **Jump tables:** in the first version, refuse to move a function that
  contains an indirect `jmp reg`. Cloning and rewriting the table comes
  later (Phase 5).
- **Base relocations inside the moved range:** add matching entries at the
  new location. Keep the old entries unless the original is scrubbed.
- **Imports:** a moved function calls imports through `call [rip+slot]`,
  which is RIP-relative, so `BlockEncoder` re-targets it automatically.
  Only new functions built from scratch need emit support for import
  calls (Phase 4).

## Proposed API

### Container layer (implemented in Phase 1)

`PeImage` (`src/container/pe_image.rs`) gained `headers:
Option<PeHeaders>`, parsed by `PeHeaders::parse` (`None` for malformed
headers; such images can still be written back with in-place edits).
`PeHeaders` holds the alignments, `SizeOfHeaders`, `SizeOfImage`,
`PointerToSymbolTable`, the data directories, the file offsets of the
structures the writer patches, and every raw section header
(`PeSectionHeader`, including sections with no file data such as
`.bss`). Helpers: `end_of_section_data()` (where the overlay starts) and
`next_section_rva()`.

Added in later phases:

```rust
// Phase 3: entries of the exception directory, x64 / ARM64.
pub struct PeRuntimeFunction {
    pub begin: u32,       // RVA
    pub end: u32,         // RVA (x64); derived from packed data on ARM64
    pub unwind_info: u32, // RVA of UNWIND_INFO
}
```

`AppendedSectionNames` gained `pe_code`: the appended code section's name,
at most 8 bytes (PE images have no long-name table), random by default as
`.<7 letters>`.

`pe_writer` (`src/container/pe_writer.rs`) is now a public low-level
module, like `macho_symtab` and `dynsym_extension`:

```rust
pub struct PeAppendedSection {
    pub name: String,         // ≤ 8 bytes
    pub bytes: Vec<u8>,       // laid out for appended_section_rva()
    pub characteristics: u32, // e.g. CODE_SECTION_CHARACTERISTICS
}

pub struct PeAppendOutput {
    pub bytes: Vec<u8>,
    pub rva: u32,
    pub file_offset: u64,
    pub signature_stripped: bool,
    pub headers_grew_by: u32,
}

/// Where the new section will go, so code can be laid out first.
pub fn appended_section_rva(image: &PeImage) -> Result<u32, ContainerWriteError>;

/// In-place edits from the container's sections, plus the new section.
pub fn write_with_appended_section(
    container: &Container,
    section: &PeAppendedSection,
) -> Result<PeAppendOutput, ContainerWriteError>;

/// The PE checksum (matches GNU ld's).
pub fn checksum(bytes: &[u8], checksum_offset: usize) -> u32;
```

Phase 2 added `PeAppendedSection::base_relocs` (entries for the new
section) and automatic removal of stale entries; Phase 3 adds
exception-table entries.

### Editor

The existing primitives work for PE x64 (Phase 2):
`add_function_from_plan::<X86Isa>`, `add_function_generic`, `add_data`,
`prepare_text_patch`, `add_trampoline`. On top of them (Phase 3), a helper
that applies the invariants above in one call:

```rust
impl BinaryEditor {
    /// Move the x86-64 function at `entry` into the appended code region
    /// and patch a trampoline over its original entry. Returns the copy's
    /// symbol. Refuses, before changing anything, when an invariant in
    /// "Moving a function" can't be met.
    pub fn relocate_function(
        &mut self,
        entry: u64,
        options: RelocateOptions, // { scrub_original: bool }
    ) -> Result<SymbolId, TextEditorError>;
}

// TextEditorError::CannotRelocateFunction { address: u64, reason: String }
```

It lives on `BinaryEditor`, not `BinaryState`, because it patches the
lifted text section. It isn't PE-specific: on ELF it takes the extent from
a sized symbol.

## Writer algorithm

1. **Header room.** Check that the section table plus one more 40-byte
   entry fits below both `SizeOfHeaders` and the first section's raw data.
   If it doesn't, grow the headers by one `FileAlignment` unit and move
   every section's raw data later in the file. Memory addresses don't
   change, because the headers end before the first section's RVA.
   Refuse in the rare case where they wouldn't.
   - Linkers sometimes put the bound-import directory in the header
     padding right after the section table. If it's in the way it is
     dropped: it only speeds up loading.
2. **Placement.**
   - In memory: `rva = align_up(end of last section, SectionAlignment)`.
   - In the file: after the last section's raw data, aligned to
     `FileAlignment`, and **before the overlay**, which moves to after the
     new section. MinGW images keep a COFF symbol table in the overlay, so
     `PointerToSymbolTable` moves with it.
3. **Signature.** Drop the certificate table and zero the security
   directory entry.
4. **Base relocations** (Phase 2). Rebuild the whole table (original entries minus
   removals plus additions, grouped into 4 KiB blocks). Place it in the new
   section's tail, or in a second read-only appended section, and point
   data directory 5 at it.
5. **Exception table, x64** (Phase 3). Rebuild it (original entries plus
   additions, sorted by start address; appended code sorts last) and point
   data directory 3 at the copy.
6. **Update headers:** `NumberOfSections`, `SizeOfImage`, `SizeOfCode`,
   `SizeOfHeaders` (if grown), and every file offset into moved data:
   section `PointerToRawData` / `PointerToRelocations` /
   `PointerToLinenumbers`, `PointerToSymbolTable`, and debug-directory
   `PointerToRawData`.
7. **Checksum.** Recompute `CheckSum` last.

In-place edits (`pe_writer::write`) also strip the signature and recompute
the checksum whenever the output differs from the input; an unedited image
is still written back byte-identical.

## Phases

### Phase 0 — test rig (first) — done

The goal is a harness that loads and runs PE output, as the ELF and Mach-O
harnesses do, before any writer work starts.

- **Runner.** A Docker image (`tests/pe_runtime/Dockerfile`, tag
  `mcforge-pe-runtime`) based on Debian `amd64`, with `mingw-w64`
  (`gcc`/`g++`), Wine (`wine` + `wine64`) and `osslsigncode`. The harness
  runs fixtures with `wine` inside the container.
  - On Linux x86_64 (and CI) this runs natively.
  - On Apple Silicon the `amd64` container runs under emulation.
    *Verified 2026-12-08:* Wine works under Docker Desktop's default
    QEMU emulation (Rosetta off) on an M4 Pro. Each `host.exe` run takes
    about 2.5 s; the four Phase 0 tests take about 45 s in parallel.
    Rosetta emulation should be faster but isn't required.
  - Optional fast local path (not built yet): native Wine (`brew install
    --cask wine-stable`, needs Rosetta 2) plus the native MinGW already
    installed here (`x86_64-w64-mingw32-gcc` 12.2, binutils 2.40). Select
    with `MCFORGE_PE_RUNNER=docker|native`, defaulting to `docker`.
- **Fixtures.** Built from source by `build.sh` and never committed, like
  `tests/elf_runtime`. They mirror the ELF/Mach-O `lib_demo` so the
  expected output strings carry over:
  - `libgreet.dll`: `greet_double`, `greet_offset`, a function-pointer
    table, a function with a `switch` (jump table), and a C++ function
    that throws through a frame of a function we move.
  - `host.exe`: calls the DLL and prints results. Modes: `single`,
    `ctor`, `throw`, `rebase`.
  - A signed copy of the DLL (`osslsigncode` with a throwaway
    self-signed certificate) for testing signature stripping.
- **Forcing a rebase.** In `rebase` mode, `host.exe` reserves the DLL's
  preferred base address with `VirtualAlloc(MEM_RESERVE)` before calling
  `LoadLibrary`, so the loader *must* apply base relocations. The host
  prints the address it got and the test asserts it was not the preferred
  base. Every runtime test runs in both normal and `rebase` mode.
- **Isolation.** Each test builds and runs in its own directory (the lesson
  from the Mach-O test race fixed on 2026-12-08).
- **First tests**, all against the *current* code:
  1. The fixture builds, and runs normally and rebased.
  2. `Container::to_bytes()` with no edits gives byte-identical output that
     runs.
  3. An in-place `.text` edit (`greet_double` from `n*2` to `n*4`) runs, in
     both modes. This is the first time the existing PE writer is checked
     against a real loader.
  4. An in-place edit over bytes covered by a base relocation, rebased.
     Expected to **fail** today; this confirms the base-relocation hazard.
     *Confirmed:* the rebased run dies with an illegal instruction.
- **Structural checks** (not built yet). After each rewrite, dump the headers with
  `x86_64-w64-mingw32-objdump -p` (already in the image) so failures are
  easy to diagnose.
- **Later:** Wine's loader is more forgiving than Windows' (for example it
  doesn't check the checksum). Add a GitHub Actions `windows-latest` job
  (x64), and a `windows-11-arm` job for ARM64, as the final word once the
  writer is in place.

### Phase 1 — writer: add a section (structural) — done

- The reader parses `PeHeaders` (alignments, header sizes, data
  directories, every raw section header, the symbol-table pointer).
- `pe_writer::write_with_appended_section`: header room (including growing
  the headers and dropping a bound-import directory in the way),
  placement before the overlay with file-offset fix-ups, signature
  stripping, header updates and the checksum.
- `AppendedSectionNames::pe_code` (random, at most 8 bytes, checked by
  `validate()`).
- Unit tests (`src/tests/pe.rs`) on PE32+ images built in memory with
  `object::write::pe::Writer`: with header room, without (headers grow),
  an overlay, a signature, in-place edits of a signed image, checksum
  validity, bad input.
- Runtime tests (`tests/pe_runtime.rs`), normally and rebased:
  - `greet_double` patched to jump into code in an appended section
    (`n * 5`); the MinGW COFF symbol table survives the overlay move.
  - Appending to the signed DLL strips the signature and still loads.
  - Appending sections until the headers have to grow still loads.
  - The checksum algorithm reproduces GNU ld's for the fixture DLL and
    EXE.
- Changed from the plan: capturing the exception table moved to Phase 3,
  where it's first used; raw section headers live in `PeHeaders` instead
  of extending `PeSectionFile`.

### Phase 2 — editor wiring, x64 — done

- `BinaryEditor` appends to PE: `pick_append_vaddr` returns the new
  section's address, and the commit path (`commit_pe_append`) writes one
  executable section named `AppendedSectionNames::pe_code`.
  `add_function_from_plan`, `add_function_generic`, `add_data`,
  `prepare_text_patch` and `add_trampoline` work on PE x64. Exports,
  library dependencies, initialisers and writable data return
  `TextEditorError::PeUnsupported`.
- **Base relocations** (`pe_writer`, both the in-place and append paths):
  an original entry whose bytes were edited is dropped unless the edit
  left a pointer into the image there; entries for appended code are
  added; the table is rewritten in place when it fits, otherwise at the
  end of the new section. The editor maps each moved instruction's source
  relocations onto its copy.
- **Guard until Phase 3:** appended code containing a `call` is refused
  with `TextEditorError::PeAppendNeedsUnwindInfo` when the image has an
  exception table (new `Isa::is_call` hook).
- **Prerequisite bug fixed (all formats):** when the generic plan path
  moved x86 code, RIP-relative memory operands were copied verbatim and
  pointed at the wrong data. A new `Isa::relocate_unmodified` hook lets x86
  re-encode them for the new address.
- Unit tests: base-relocation rules on a synthetic PE (dropped, kept for a
  redirected pointer, untouched by unrelated edits, added and moved into
  the new section); a moved RIP-relative operand still targets its data.
- Runtime tests, normally and rebased:
  - `greet_double`, `greet_offset` (RIP-relative global) and
    `greet_base_addr` (`movabs` with a base relocation) moved behind
    trampolines; every host mode still gives the baseline output.
  - A new hook function in the appended section reached from
    `greet_double`.
  - The in-place hazard test is reversed: the rebased run now prints
    `baseaddr=7`.
  - Moving `greet_eh_middle` (which calls) is refused.
  - Mutation checks: with relocation mapping disabled the rebased run
    crashes; with the RIP-relative fix disabled the host crashes.
- Not yet: absolute pointers inside `add_data` blobs get no base
  relocations (there's no API to declare them); a moved function with a
  jump table still dispatches into the original body, which is left in
  place, so it works but isn't refused as Phase 5 intends.

### Phase 3 — unwind and exception data, x64 — done

- The reader captures x64 exception-table entries
  (`PeImage::runtime_functions`) and parses `UNWIND_INFO`
  (`PeImage::unwind_info`: version, prologue size, handler, chained).
- `PeAppendedSection::runtime_functions`: the writer adds them to a
  rebuilt, sorted copy of the table at the end of the new section and
  re-points the exception directory.
- When appended code was copied from a function with an exception-table
  entry, the editor gives the copy an entry **sharing the original
  `UNWIND_INFO`**, provided the offsets the unwind data refers to are
  unchanged: the prologue for plain version-1 info; the whole function
  for version 2 and for GCC's exception handlers
  (`__gxx_personality_seh0`, `__gcc_personality_seh0`,
  `_GCC_specific_handler`), whose data locates call sites and landing
  pads by offset.
- Appended code that calls and has no such entry is refused:
  `CannotRelocateFunction` with the reason when sharing failed,
  `PeAppendNeedsUnwindInfo` when there was nothing to share (code built
  from scratch).
- `BinaryEditor::relocate_function(entry)`: moves a whole function (extent
  from its exception-table entry, or a sized symbol) behind a trampoline
  in one call. Refuses, before changing anything: unknown or too-short
  extents, bytes that don't decode to the end, indirect jumps (jump
  tables), and a different text section already being edited.
- Runtime tests: `greet_eh`, `greet_eh_middle` and `greet_walk_middle`
  moved. A C++ exception passes through the moved `greet_eh_middle` and is
  caught in the moved `greet_eh` (whose try/catch data is shared). A stack
  walk through the moved `greet_walk_middle` finds its caller at exactly
  the right frame. All normally and rebased. Refusals checked for
  `greet_switch` (indirect jump) and a from-scratch function that calls.
- **Testing lesson:** Wine delivered the C++ exception, and a loose stack
  walk listed the caller, even with the copy's entry removed: its unwinder
  treats unknown code as a leaf, mis-steps, then resynchronises from stale
  stack contents. Only the exact-frame stack walk (`walk` mode) fails
  without the entry, so that is the regression check.
- Changed from the plan: `relocate_function` took no options until Phase 5
  added `RelocateOptions`.
- **Not supported yet:**
  - MSVC handlers (`__C_specific_handler`, `__CxxFrameHandler3/4`,
    `__GSHandlerCheck*`), whose data holds absolute code addresses, and
    chained unwind info. Both are refused. An MSVC-built fixture (Windows
    CI) is needed to test them.
  - A function with exception-handler data and a short branch that
    *leaves* it: that branch grows to rel32, shifting offsets, so it's
    refused. Branches inside the function are fine (see below).

**Follow-up: branch relaxation (done 2026-12-08).** Functions with
try/catch *and* short branches (e.g. `greet_eh`) were refused at first,
because layout re-emitted every x86 branch as rel32. Layout now relaxes:
branches start at their source size and grow only when out of reach,
cascading as growth pushes others out of range. Emit encodes at the
reserved size (`Isa::encode_sized`), copies a branch verbatim when its
displacement is unchanged, and checks every op emits exactly its reserved
size (`EmitError::SizeMismatch`). New ISA hooks: `pcrel_range_for_size`,
`long_form_size`, `encode_sized`. Mutation checks: with relaxation off,
`greet_eh` is refused again; with the copy's exception-table entry dropped,
the moved `greet_eh` can no longer catch.

### Phase 4 — new functions that call imports — done

New functions that call other code need unwind information as well as a
way to reach imports, so this phase does both.

- **Synthesized x86 instructions** (`isa::x86::synth`): a new
  `X86Operand::Synthesized(iced_x86::Instruction)` carries any complete
  instruction whose RIP-relative memory operand or branch target is an
  absolute address. It's encoded at its final address, so it is
  position-independent. Before this, only branches could be synthesized.
  Helpers: `synthesized(instr)`, `call_through(slot)` / `jmp_through(slot)`
  (`call/jmp qword [rip+slot]`), `lea_rip(reg, address)`.
- **Imports:** `BinaryState::pe_import_slot(name)` gives an import's IAT
  slot; call through it with `call_through`. Like the PLT on ELF, a
  single imported `GetProcAddress` (+ `GetModuleHandleW`) reaches any
  function at runtime.
- **Framed functions with generated unwind info:**
  `BinaryState::add_x86_function(name, locals, body)` wraps `body` in
  `sub rsp, N` / `add rsp, N; ret` (`X86Frame`: 32-byte shadow space plus
  `locals` at `[rsp+32]`, `rsp` 16-byte aligned at calls). On PE x64 it
  appends a matching `UNWIND_INFO` (`UWOP_ALLOC_SMALL`/`_LARGE`) as data,
  plus an exception-table entry, so the function may call. The body falls
  through to the epilogue (no `ret` of its own).
- Fixed on the way: `encode_sized` sent any 2-byte op down the rel8 branch
  path, so a synthesized `neg ecx` failed to encode.
- Runtime tests, normally and rebased:
  - `strlen` called through its IAT slot on a string in appended data
    (`greet_double` → 13).
  - `GetModuleHandleW` + `GetProcAddress` reach `labs`, which the DLL
    doesn't import, using a local to keep the argument across calls
    (`greet_double(21)` → `labs(-21)` = 21).
  - A framed hook replacing `greet_walk_middle`: the exact-frame stack walk
    goes through the hook's generated unwind info.
- Mutation checks: without the hook's exception-table entry, or with its
  allocation size off by 8, the walk fails.
- **Testing lesson:** at first the walk passed even with the wrong
  allocation size. The hook's `call` was its last instruction, so the
  return address was the epilogue, and an x64 unwinder at `add rsp, N;
  ret` simulates that code and ignores the unwind codes. A `nop` after the
  call makes the test check the codes.
- Not yet: absolute pointers in `add_data` blobs (no API to declare base
  relocations for them); internal labels in `add_x86_function` bodies
  (one block, so branches go to absolute addresses only); saving
  callee-saved registers in the frame (would need `UWOP_PUSH_NONVOL`).
  Locals cover the common need.

### Phase 5 — jump tables and scrubbing — done

- **Recognition** (`isa::x86::jump_table::find_jump_tables`): each
  `jmp reg` must be a recognised table dispatch, or the move is refused.
  - Table-relative (GCC/Clang/MinGW): `lea rT, [rip+table]`, a 32-bit
    entry load, `add`, `jmp`. Entries are `int32` offsets from the table.
    At `-O0` GCC loads the table address twice; both `lea`s are
    references.
  - Image-relative (MSVC): `lea rB, [rip+__ImageBase]`, a load from
    `[rB + idx*4 + table_rva]`, `add`, `jmp`. Entries are RVAs.
  - Entry count from the bounds check: `cmp x, imm` + `ja` (imm + 1) or
    `jae` (imm).

  `jmp [rip+slot]` (a tail call through a pointer slot) is allowed;
  other memory-indirect jumps are refused.
- **Cloning** (`relocate_function`): every entry must land on an
  instruction boundary inside the function. The function is appended
  unchanged first. Its table references are fixed-size encodings, so its
  layout doesn't depend on where the clone goes, and every refusal happens
  before anything is reserved. Then each table is cloned after it, with
  entries for the copy's blocks, and each reference in the copy is
  re-encoded, at the same length, to point at the clone. Not yet on Mach-O
  (its fallback re-emits appended code from the plan, which would drop
  that patch).
- **Scrubbing** (`RelocateOptions { scrub_original }`): the original body
  after the trampoline is filled with `int3`. Refused if anything else
  refers into it: an export, a base-relocated pointer, or a direct branch
  from any other function (found by decoding every exception-table range,
  or every sized function symbol on ELF). Other functions' jump tables
  aren't checked. Stale base relocations in the scrubbed range are dropped
  by the writer's usual rule.
- Unit tests: the recognizer on the fixture's real GCC `-O0` code, an
  optimised GCC shape (`movsxd`, `jae`), an MSVC image-relative table, and
  unrecognised jumps (function-pointer jump, missing bounds check).
- Runtime tests, normally and rebased: every movable fixture function
  moved *and scrubbed*, including `greet_switch` (jump table) and
  `greet_tail_user`; every host mode still correct, so nothing runs the
  originals. `greet_tail_owner`, whose body another function jumps into,
  is moved but scrubbing it is refused. Mutation check: without
  retargeting the copy's table references, the switch dispatches into the
  scrubbed original and crashes.
- **Harness fix:** with 16 tests each compiling the C++ fixture at once
  under emulation, Docker's VM ran out of memory and killed compilers
  (intermittent "fixture build failed"). The fixture is now built once per
  run and copied into each test's directory.
- Not yet: absolute 64-bit pointer tables (non-PIC; not used by MSVC or
  GCC x64 PE), tables whose bounds check is out of the dispatch's sight,
  and jump tables on Mach-O.

### Phase 6 — x86 and ARM64

- **x86 (PE32):** no exception table (32-bit SEH lives on the stack, which
  needs nothing here), but far more absolute addresses, so base relocations
  matter more. MinGW `i686` fixtures under Wine's 32-bit support.
- **ARM64:** reuse the AArch64 rewrite path; a trampoline is a `b`, or an
  `adrp`/`add`/`br` sequence for long distances. Exception-table entries
  use a packed format. Fixtures from `llvm-mingw` (`aarch64-w64-mingw32`).
  Whether Wine on ARM64 Linux runs ARM64 PE well enough is still **to
  verify**; a Windows on ARM CI runner is the fallback.

### Later

- Growing `.text` into its own padding, so no new section header is
  needed (a PE source in `space.rs`, so `reserve_text_region` works).
- Load-time code: take over `AddressOfEntryPoint` with a wrapper that
  calls the original, or add a TLS callback.
- Exports (rebuild the export directory), new imports (rebuild the import
  directory, which needs a writable section for the IAT), writable
  appended data, and CFG table updates for new indirect-call targets.

## Testing summary

| Layer | Where | Needs |
|---|---|---|
| Writer structure | `src/tests/pe.rs`, PEs built in memory with `object::write::pe::Writer` | nothing |
| Load and run, x64 | `tests/pe_runtime.rs`, MinGW fixtures under Wine, normal and forced-rebase | Docker (Rosetta on Apple Silicon), or native Wine |
| Real Windows | GitHub Actions `windows-latest` / `windows-11-arm` | CI |

## Open questions

1. Is an MSVC-built fixture needed early (Phase 3), or is MinGW coverage
   enough until there is a Windows CI job?
2. Should signature stripping be reported to the caller (for example a
   flag on the result), so tooling knows the output needs re-signing?
3. ARM64: confirm whether Wine on ARM64 Linux is a usable runner, or
   whether Windows on ARM CI is required.
