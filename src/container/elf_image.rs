//! Format-specific data captured from ET_DYN / ET_EXEC ELF inputs that
//! the neutral [`Container`](super::Container) model deliberately
//! discards.
//!
//! The linked-image contract is "read a `.so` or executable, round-trip it,
//! and keep the dynamic linker loading and running it." A real ET_DYN carries
//! program headers,
//! a `.dynamic` tag list, `.gnu.version_d/r/sym` blobs, GNU hash
//! tables, build-ID notes, an `.interp` string, an `.eh_frame_hdr`
//! binary-search table, and per-section ordering — none of which the
//! linker-style neutral `Container` types model. We could lift each
//! of them into the neutral model, but that bloats the types every
//! analysis layer above this sees, and most are linker-policy artifacts
//! the rewriter wants to preserve verbatim, not reason about.
//!
//! Instead, [`ElfImage`] captures the lot as a side-companion. It's
//! populated for ET_DYN / ET_EXEC inputs by the reader, and consumed
//! by the ELF writer, which drives `object::write::elf::Writer` through a
//! reserve/write pipeline against this captured shape.
//!
//! ## Mutability
//!
//! `ElfImage` is the writer's linked-image source of truth. Identity
//! round-trips reproduce it closely; append and relocation commit paths may
//! update it when layout changes (for example when a PT_LOAD is appended or
//! `.dynamic` is relocated into that segment).
//!
//! ## Why the shape varies per field
//!
//! Some fields lift into typed structs (`ProgramHeader`, `DynamicEntry`)
//! because the writer emits each entry one at a time and needs to
//! understand the values. Others stay as raw byte blobs (`gnu_hash`,
//! `eh_frame_hdr`, `gnu_version*`) because:
//!
//!   1. We don't need to interpret them at write time — the writer
//!      copies them through verbatim while the contents they
//!      reference (text addresses, FDE offsets) haven't moved.
//!   2. The ELF spec for these structures is intricate; modelling
//!      them as Rust types this stage doesn't need is busywork that
//!      compounds the bug surface.
//!
//! Additional fields can be lifted to typed form as rewrite operations need
//! to edit their structure — most notably `.eh_frame_hdr`, whose FDE table
//! references `.eh_frame` PC ranges that shift when text moves.

use crate::container::{RelocationKind, SectionId, SymbolId};
use std::collections::HashMap;

/// Companion data captured for ET_DYN / ET_EXEC inputs. Populated
/// by the container reader; consumed by the ELF
/// writer.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct ElfImage {
    /// Program headers in source order. Writers reproduce this list and may
    /// insert or modify entries when layout changes (for example an appended
    /// PT_LOAD or a retargeted PT_DYNAMIC).
    pub program_headers: Vec<ProgramHeader>,

    /// Parsed `.dynamic` tag list, in source order. We model each
    /// entry as `(tag, value)` because the writer emits them via
    /// `object::write::elf::Writer::write_dynamic_string` /
    /// `write_dynamic` which want the same shape. When the section
    /// header table is absent this is recovered directly from the
    /// `PT_DYNAMIC` program header instead.
    pub dynamic: Vec<DynamicEntry>,

    /// File-backed virtual-address ranges named by `.dynamic` tags
    /// (`.dynsym`, `.dynstr`, relocation tables, initialiser arrays,
    /// and similar). Unlike section headers, these remain available
    /// in linked ELFs whose section table has been stripped. Ranges
    /// whose exact size cannot be determined are omitted.
    pub dynamic_ranges: Vec<ElfDynamicRange>,

    /// Dynamic relocations recovered directly from `DT_REL` /
    /// `DT_RELA` / `DT_JMPREL` when no section headers exist to
    /// anchor them in the neutral section-indexed relocation model.
    /// Empty for normal sectioned inputs, whose relocations are
    /// lifted into [`crate::container::Container::relocations`].
    pub recovered_dynamic_relocations: Vec<RecoveredDynamicRelocation>,

    /// Index of `.dynamic` in the section list, if present. Cached here so
    /// writers and commit finalizers do not need to re-scan sections.
    pub dynamic_section: Option<SectionId>,

    /// Raw `.gnu.hash` bytes, if present. Identity writes can copy these
    /// because bucket/chain/bloom contents reference dynsym indices, not
    /// addresses; export-changing commits regenerate the table instead.
    pub gnu_hash: Option<RawSectionBytes>,

    /// Raw SysV `.hash` bytes, if present. Older ELFs use this; we
    /// pass it through structurally.
    pub sysv_hash: Option<RawSectionBytes>,

    /// Raw `.gnu.version` (versym) bytes — one entry per dynsym.
    pub gnu_versym: Option<RawSectionBytes>,

    /// Raw `.gnu.version_d` (verdef) bytes.
    pub gnu_verdef: Option<RawSectionBytes>,

    /// Raw `.gnu.version_r` (verneed) bytes.
    pub gnu_verneed: Option<RawSectionBytes>,

    /// Raw `.eh_frame_hdr` bytes, if present. Identity writes can copy this
    /// because it references `.eh_frame` FDE offsets relative to itself;
    /// rewrites that move FDEs must regenerate the binary-search table.
    pub eh_frame_hdr: Option<RawSectionBytes>,

    /// `.interp` string (the dynamic linker path). Stored without a
    /// trailing NUL — emit re-adds one.
    pub interp: Option<String>,

    /// Build-ID note bytes, if present. The full
    /// `.note.gnu.build-id` section gets reproduced via this plus
    /// the section ordering.
    pub build_id: Option<Vec<u8>>,

    /// Other ELF notes (`.note.stapsdt`, `.note.ABI-tag`, etc.) the
    /// reader didn't recognise specifically. Stored as raw section
    /// bytes keyed by section id so the writer can reproduce them
    /// without lifting their structure.
    pub other_notes: Vec<RawNoteSection>,

    /// `.dynsym` raw bytes. The neutral `Container.symbols` lifts
    /// `.symtab` (or `.dynsym` when no `.symtab` is present); for
    /// ET_DYN inputs both tables exist and the reader hands the
    /// neutral list `.dynsym` content. Writers regenerate `.dynsym` from
    /// `Container.symbols` when it changes, but we keep the raw bytes
    /// here as a fallback / verification source for the equivalence
    /// checker.
    pub dynsym: Option<RawSectionBytes>,

    /// `.dynstr` raw bytes — the string table backing `.dynsym`,
    /// `.dynamic` (DT_NEEDED, DT_SONAME), and `.gnu.version*`. The
    /// writer will rebuild this from the symbol/dynamic name set;
    /// raw bytes are kept for verification.
    pub dynstr: Option<RawSectionBytes>,

    /// Section ordering vector — the indices the input's section
    /// header table had, in original order. The writer emits in this
    /// order so section indices in `sh_link` / `sh_info` references
    /// (especially from `.dynamic`) stay valid.
    pub section_order: Vec<SectionId>,

    /// Per-section captured ELF section header bytes the neutral
    /// model doesn't carry yet: source `sh_offset` (file offset),
    /// `sh_link`, `sh_info`, `sh_entsize`. The writer needs all of
    /// these to reproduce the input layout faithfully — `sh_offset`
    /// so program-header `p_offset` values still point at the right
    /// bytes; `sh_link` / `sh_info` so the dynamic linker can walk
    /// `.dynsym → .dynstr` and similar references.
    pub section_layout: Vec<SectionLayout>,

    /// File header e_entry. Captured here because the neutral types
    /// don't model it; ET_EXEC round-trip depends on preserving it.
    pub e_entry: u64,

    /// Map from extern dynsym entry → its `.plt` stub virtual
    /// address. Lets the rewriter call into existing PLT stubs
    /// from new (appended) code: emit folds
    /// `Target::Symbol(extern_id)` to a `bl <stub>` instead of
    /// emitting an unresolved relocation.
    ///
    /// Populated for ET_DYN / ET_EXEC inputs whose `.rela.plt`
    /// the reader could parse; empty otherwise.
    pub plt_stubs: HashMap<SymbolId, u64>,

    /// Mapping from program-header index to the list of section ids
    /// that segment contains, derived from PT_LOAD `p_offset` /
    /// `p_filesz` ranges. Commit placement needs this to decide where to
    /// append text when the rewrite outgrows its source extent.
    pub segment_sections: Vec<Vec<SectionId>>,
}

/// One program header. Mirrors the relevant ELF fields — we don't
/// model the `Elf64_Phdr` struct directly because the writer's
/// reserve/write API takes named arguments anyway.
#[derive(Debug, Copy, Clone, Eq, PartialEq, Hash)]
pub struct ProgramHeader {
    /// `p_type` (`PT_LOAD`, `PT_DYNAMIC`, ...).
    pub p_type: u32,
    /// `p_flags` (`PF_R` / `PF_W` / `PF_X`).
    pub p_flags: u32,
    /// `p_offset`: file offset of the segment.
    pub p_offset: u64,
    /// `p_vaddr`: virtual address.
    pub p_vaddr: u64,
    /// `p_paddr`: physical address (usually equal to `p_vaddr`).
    pub p_paddr: u64,
    /// `p_filesz`: bytes in the file.
    pub p_filesz: u64,
    /// `p_memsz`: bytes in memory (at least `p_filesz`).
    pub p_memsz: u64,
    /// `p_align`.
    pub p_align: u64,
}

impl ProgramHeader {
    /// Whether this is a loadable segment.
    pub fn is_load(&self) -> bool {
        self.p_type == object::elf::PT_LOAD
    }

    /// Translate a virtual address and byte length into a file offset
    /// within this segment. The entire range must be file-backed;
    /// zero-filled `p_memsz - p_filesz` bytes deliberately do not
    /// resolve to file offsets. All arithmetic is checked because
    /// program headers are untrusted input.
    pub fn file_offset_for_vaddr(&self, vaddr: u64, len: u64) -> Option<u64> {
        if !self.is_load() {
            return None;
        }
        let delta = vaddr.checked_sub(self.p_vaddr)?;
        if delta.checked_add(len)? > self.p_filesz {
            return None;
        }
        self.p_offset.checked_add(delta)
    }

    /// Read a file-backed virtual-address range from the original ELF
    /// bytes through this segment.
    pub fn file_slice<'a>(&self, bytes: &'a [u8], vaddr: u64, len: u64) -> Option<&'a [u8]> {
        let file_offset = self.file_offset_for_vaddr(vaddr, len)?;
        let start = usize::try_from(file_offset).ok()?;
        let len = usize::try_from(len).ok()?;
        let end = start.checked_add(len)?;
        bytes.get(start..end)
    }

    /// Read from `vaddr` through the end of this segment's file-backed
    /// bytes. This is useful for structures such as `.gnu.hash` whose
    /// total length is implicit rather than carried by a dynamic tag.
    pub fn file_remainder<'a>(&self, bytes: &'a [u8], vaddr: u64) -> Option<&'a [u8]> {
        if !self.is_load() {
            return None;
        }
        let delta = vaddr.checked_sub(self.p_vaddr)?;
        if delta > self.p_filesz {
            return None;
        }
        self.file_slice(bytes, vaddr, self.p_filesz - delta)
    }
}

/// Which dynamic table a file-backed range describes.
#[derive(Debug, Copy, Clone, Eq, PartialEq, Hash)]
#[non_exhaustive]
pub enum ElfDynamicRangeKind {
    /// The `.dynamic` tag array itself.
    Dynamic,
    /// The dynamic symbol table (`.dynsym`).
    DynSym,
    /// The dynamic string table (`.dynstr`).
    DynStr,
    /// The SysV symbol hash table (`.hash`).
    SysVHash,
    /// The GNU symbol hash table (`.gnu.hash`).
    GnuHash,
    /// The `DT_RELA` relocation table.
    RelaDyn,
    /// The `DT_REL` relocation table.
    RelDyn,
    /// The PLT relocation table named by `DT_JMPREL`.
    PltRelocations,
    /// The `DT_INIT_ARRAY` function-pointer array.
    InitArray,
    /// The `DT_FINI_ARRAY` function-pointer array.
    FiniArray,
    /// The `DT_PREINIT_ARRAY` function-pointer array.
    PreinitArray,
    /// The `DT_VERSYM` version-index array.
    Versym,
}

/// A file-backed virtual-address range recovered from `.dynamic`.
/// This is structural evidence independent of the ELF section table.
#[derive(Debug, Copy, Clone, Eq, PartialEq, Hash)]
pub struct ElfDynamicRange {
    /// What the range contains.
    pub kind: ElfDynamicRangeKind,
    /// Virtual address of the first byte.
    pub vaddr: u64,
    /// Byte length.
    pub size: u64,
    /// Corresponding offset in the original file.
    pub file_offset: u64,
}

/// Which recovered relocation table contained an entry.
#[derive(Debug, Copy, Clone, Eq, PartialEq, Hash)]
pub enum ElfDynamicRelocationTable {
    /// `DT_REL` / `DT_RELA` dynamic relocations.
    Dynamic,
    /// `DT_JMPREL` PLT relocations.
    Plt,
}

/// A dynamic relocation recovered without relying on section headers.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct RecoveredDynamicRelocation {
    /// Whether this entry came from the dynamic or PLT relocation table.
    pub table: ElfDynamicRelocationTable,
    /// Virtual address the loader patches (`r_offset`).
    pub address: u64,
    /// File offset corresponding to [`Self::address`], when that address is
    /// file-backed. `None` for zero-filled memory such as `.bss`.
    pub file_offset: Option<u64>,
    /// Best-effort neutral relocation kind. Unmapped architecture-specific
    /// kinds remain `RelocationKind::Other(raw_type)`.
    pub kind: RelocationKind,
    /// Raw ELF relocation type (`R_*`).
    pub raw_type: u32,
    /// Explicit addend for RELA entries. REL entries store their addend in
    /// the patched memory instead, so this is `None` for them.
    pub addend: Option<i64>,
    /// Neutral symbol referenced by the relocation, when the dynamic-symbol
    /// index was recovered successfully.
    pub symbol: Option<SymbolId>,
}

/// One entry from the `.dynamic` tag table.
#[derive(Debug, Copy, Clone, Eq, PartialEq, Hash)]
pub struct DynamicEntry {
    /// `d_tag` — DT_NEEDED, DT_SONAME, DT_HASH, DT_GNU_HASH, etc.
    /// We keep the raw u64 because the reader saw it that way; the
    /// writer dispatches on common tags and passes the rest through.
    pub tag: u64,
    /// `d_val` / `d_ptr`. For string-valued tags (DT_NEEDED,
    /// DT_SONAME, DT_RUNPATH) this is an offset into `.dynstr`; the
    /// writer must re-resolve against the rebuilt string table.
    /// For pointer tags (DT_HASH, DT_STRTAB, DT_SYMTAB, etc.) this
    /// is a virtual address. Identity writes carry it through verbatim;
    /// commit paths update pointer tags when the structures they name move.
    pub value: u64,
}

/// Raw section bytes captured at read time, plus the section id they
/// came from so the writer can place them back in the right slot.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct RawSectionBytes {
    /// The section.
    pub section: SectionId,
    /// Its bytes.
    pub bytes: Vec<u8>,
}

/// One unrecognised `.note.*` section the reader passes through.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct RawNoteSection {
    /// The section.
    pub section: SectionId,
    /// Its name.
    pub name: String,
    /// Its bytes.
    pub bytes: Vec<u8>,
}

/// Per-section ELF header fields the neutral [`crate::container::Section`]
/// model doesn't carry. Indexed positionally with the section list:
/// `image.section_layout[i]` describes `container.sections[i]`.
#[derive(Debug, Copy, Clone, Eq, PartialEq, Hash)]
pub struct SectionLayout {
    /// Source `sh_offset`. Identity writes place each section at this
    /// offset in the output via `Writer::reserve_until` so program
    /// header `p_offset` values still point at the right bytes.
    pub sh_offset: u64,
    /// Source `sh_size` — the section's original extent in the
    /// source file. The neutral [`crate::container::Section::size`]
    /// updates whenever a rewrite shrinks or grows the section's
    /// content; this field preserves the original so the writer
    /// can detect length-changing edits and react.
    pub sh_size: u64,
    /// Source `sh_link` (raw section index from the input). The
    /// writer preserves section ordering 1:1, so this index is also
    /// valid in the output. `0` means "no link" (the null section).
    pub sh_link: u32,
    /// Source `sh_info` — semantic depends on `sh_type` (number of
    /// local symbols in `.symtab`, related section index for
    /// `.rela.*`, verneed count for `.gnu.version_r`, etc.).
    pub sh_info: u32,
    /// Source `sh_entsize` — entry size for table-shaped sections
    /// (`.dynsym`, `.dynamic`, `.rela.*`).
    pub sh_entsize: u64,
}

impl ElfImage {
    /// Empty image. Useful for tests; production code populates via
    /// the reader.
    pub fn new() -> Self {
        Self {
            program_headers: Vec::new(),
            dynamic: Vec::new(),
            dynamic_ranges: Vec::new(),
            recovered_dynamic_relocations: Vec::new(),
            dynamic_section: None,
            gnu_hash: None,
            sysv_hash: None,
            gnu_versym: None,
            gnu_verdef: None,
            gnu_verneed: None,
            eh_frame_hdr: None,
            interp: None,
            build_id: None,
            other_notes: Vec::new(),
            dynsym: None,
            dynstr: None,
            section_order: Vec::new(),
            segment_sections: Vec::new(),
            section_layout: Vec::new(),
            e_entry: 0,
            plt_stubs: HashMap::new(),
        }
    }
}

impl ElfImage {
    /// Translate a file-backed virtual-address range through the first
    /// containing `PT_LOAD` segment. The entire range must lie within
    /// `p_filesz`; zero-filled memory returns `None`.
    pub fn file_offset_for_vaddr(&self, vaddr: u64, len: u64) -> Option<u64> {
        self.program_headers
            .iter()
            .find_map(|header| header.file_offset_for_vaddr(vaddr, len))
    }

    /// Read a file-backed virtual-address range from the original ELF
    /// bytes through the first containing `PT_LOAD` segment.
    pub fn file_slice<'a>(&self, bytes: &'a [u8], vaddr: u64, len: u64) -> Option<&'a [u8]> {
        self.program_headers
            .iter()
            .find_map(|header| header.file_slice(bytes, vaddr, len))
    }

    /// Read from `vaddr` through the end of the file-backed portion of
    /// its containing `PT_LOAD` segment.
    pub fn file_remainder<'a>(&self, bytes: &'a [u8], vaddr: u64) -> Option<&'a [u8]> {
        self.program_headers
            .iter()
            .find_map(|header| header.file_remainder(bytes, vaddr))
    }

    /// First value for a `.dynamic` tag, if present. Tags such as
    /// `DT_NEEDED` can legitimately repeat; callers needing all of
    /// them should iterate [`Self::dynamic`] directly.
    pub fn dynamic_value(&self, tag: u32) -> Option<u64> {
        self.dynamic
            .iter()
            .find(|entry| entry.tag == u64::from(tag))
            .map(|entry| entry.value)
    }
}

impl Default for ElfImage {
    fn default() -> Self {
        Self::new()
    }
}
