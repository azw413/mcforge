//! Neutral types for the binary-container layer.
//!
//! These are the format-agnostic shapes the rest of the crate sees. The
//! parser in [`super::reader`] lifts Mach-O / ELF specifics into them.

#[derive(Debug, Copy, Clone, Eq, PartialEq, Hash, Ord, PartialOrd)]
/// Index of a [`Section`] in [`Container::sections`].
pub struct SectionId(pub usize);

#[derive(Debug, Copy, Clone, Eq, PartialEq, Hash, Ord, PartialOrd)]
/// Index of a [`Symbol`] in [`Container::symbols`].
pub struct SymbolId(pub usize);

#[derive(Debug, Copy, Clone, Eq, PartialEq, Hash, Ord, PartialOrd)]
/// Index of a [`Relocation`] in [`Container::relocations`].
pub struct RelocationId(pub usize);

/// Container format detected at parse time.
#[derive(Debug, Copy, Clone, Eq, PartialEq, Hash)]
#[non_exhaustive]
pub enum BinaryFormat {
    /// Mach-O (Apple platforms).
    Macho,
    /// ELF (Linux, Android, BSDs).
    Elf,
    /// Portable Executable / COFF (Windows `.obj`, `.exe`, `.dll`).
    Pe,
}

/// Architecture exposed by the container's header.
#[derive(Debug, Copy, Clone, Eq, PartialEq, Hash)]
#[non_exhaustive]
pub enum Architecture {
    /// 64-bit ARM (AArch64 / A64).
    Aarch64,
    /// 32-bit ARM (ARMv7 family). Code may be ARM-mode (A32),
    /// Thumb-mode (T32), or a mix; the per-instruction mode
    /// is determined at decode time (low bit of symbol
    /// address = 1 means Thumb; interworking branches like
    /// `bx`/`blx` switch modes at runtime).
    Arm,
    /// 64-bit x86 (AMD64 / x86-64). Decoded in 64-bit mode by
    /// the `isa::x86` layer.
    X86_64,
    /// 32-bit x86 (i386 / IA-32). Decoded in 32-bit mode by
    /// the `isa::x86` layer.
    X86,
    /// Some other architecture — the container parses but
    /// the ISA layer can't decode the text sections.
    Other,
}

/// Coarse section role. Specific format-level kinds get collapsed into the
/// nearest neutral category so callers can ask "is this code?" without
/// knowing about `__TEXT,__text` vs. `.text`.
#[derive(Debug, Copy, Clone, Eq, PartialEq, Hash)]
#[non_exhaustive]
pub enum SectionKind {
    /// Executable code.
    Text,
    /// Mutable initialized data.
    Data,
    /// Immutable initialized data (read-only constants, string literals).
    Rodata,
    /// Zero-initialized, no on-disk bytes.
    Bss,
    /// Debug info section (`.debug_*` / `__DWARF,__debug_*`).
    Debug,
    /// Anything else — symbol tables, link-edit metadata, …
    Other,
}

#[derive(Debug, Clone, Eq, PartialEq)]
/// A section: its name, load address, bytes and kind.
pub struct Section {
    /// This section's index in [`Container::sections`].
    pub id: SectionId,
    /// Section name (e.g. `.text`; for Mach-O, the section name without its
    /// segment, e.g. `__text`).
    pub name: String,
    /// Virtual address at which this section is intended to load. Often
    /// zero in unlinked object files.
    pub address: u64,
    /// Size in memory, in bytes (can exceed `bytes.len()` for zero-filled
    /// sections).
    pub size: u64,
    /// On-disk bytes. Empty for `Bss`.
    pub bytes: Vec<u8>,
    /// What the section holds.
    pub kind: SectionKind,
    /// Required alignment in bytes. `0` or `1` mean "no specific alignment."
    /// For ELF this is `sh_addralign`; for Mach-O it's the section alignment
    /// recorded in the section header.
    pub align: u64,
    /// Format-specific flags. ELF: raw `sh_flags`. Mach-O: raw section flags
    /// word. `None` means "writer picks defaults from `kind`."
    pub flags: Option<SectionFlags>,
    /// Raw ELF `sh_type` to preserve through round-trip when `kind` is
    /// [`SectionKind::Other`] and we can't pick a stock kind. Ignored on
    /// non-ELF formats.
    pub raw_sh_type: Option<u32>,
}

/// Format-specific flag bits attached to a section. Currently only ELF.
#[derive(Debug, Copy, Clone, Eq, PartialEq, Hash)]
#[non_exhaustive]
pub enum SectionFlags {
    /// ELF section flags.
    Elf {
        /// Raw `sh_flags`.
        sh_flags: u64,
    },
}

impl Section {
    /// Convenience: tuple ready to feed into `aarch64::disassemble_bytes`.
    /// Returns `None` for non-text sections.
    pub fn for_disassembly(&self) -> Option<(u64, &[u8])> {
        if matches!(self.kind, SectionKind::Text) {
            Some((self.address, &self.bytes))
        } else {
            None
        }
    }
}

#[derive(Debug, Copy, Clone, Eq, PartialEq, Hash)]
/// What a [`Symbol`] names.
#[non_exhaustive]
pub enum SymbolKind {
    /// Code.
    Function,
    /// Data.
    Object,
    /// A section.
    Section,
    /// A source file.
    File,
    /// Anything else.
    Unknown,
}

#[derive(Debug, Copy, Clone, Eq, PartialEq, Hash)]
/// A [`Symbol`]'s linkage.
#[non_exhaustive]
pub enum SymbolBinding {
    /// Visible only within this file.
    Local,
    /// Visible to other files.
    Global,
    /// Global, but may be overridden by a strong definition.
    Weak,
    /// Anything else.
    Unknown,
}

#[derive(Debug, Clone, Eq, PartialEq)]
/// A symbol: a name for an address (or an import).
pub struct Symbol {
    /// This symbol's index in [`Container::symbols`].
    pub id: SymbolId,
    /// Symbol name, as stored (Mach-O names carry their leading `_`).
    pub name: String,
    /// Address (virtual address in linked images). `0` for imports.
    pub address: u64,
    /// Size in bytes, when the format records it (`0` otherwise).
    pub size: u64,
    /// What the symbol names.
    pub kind: SymbolKind,
    /// Its linkage.
    pub binding: SymbolBinding,
    /// Section the symbol is defined in. `None` for absolute, undefined,
    /// or section-less symbols.
    pub section: Option<SectionId>,
    /// True for imports — symbols referenced but not defined in this
    /// container.
    pub is_undefined: bool,
    /// Format-specific symbol flag bits. ELF: raw `st_info` and `st_other`
    /// (visibility, ifunc/TLS markers). `None` means "writer picks defaults
    /// from `kind`/`binding`."
    pub flags: Option<SymbolExtraFlags>,
}

/// Format-specific extra flag bits attached to a symbol. ELF carries
/// `st_info` (binding+type) and `st_other` (visibility); we expose both
/// raw so visibility (HIDDEN, PROTECTED, INTERNAL) and exotic types
/// (STT_GNU_IFUNC, STT_TLS) round-trip.
#[derive(Debug, Copy, Clone, Eq, PartialEq, Hash)]
#[non_exhaustive]
pub enum SymbolExtraFlags {
    /// ELF symbol flags.
    Elf {
        /// Raw `st_info` (binding and type).
        st_info: u8,
        /// Raw `st_other` (visibility).
        st_other: u8,
    },
}

/// What kind of fix-up a relocation applies. Currently only the AArch64
/// shapes the rewriter wants to see are mapped explicitly; everything else
/// falls through to [`RelocationKind::Other`].
///
/// The lo-12 page-offset family is split by *companion instruction* —
/// the `add`-form and the various `ldr`/`str`-form relocations all
/// patch the same bit positions but the linker scales the value
/// differently per form (the LDST variants right-shift by
/// log2(access_width)). Collapsing them all to one enum variant breaks
/// round-trip when emit picks `R_AARCH64_ADD_ABS_LO12_NC` for what was
/// originally `R_AARCH64_LDST32_ABS_LO12_NC` — caught by the ELF
/// runtime harness when the loaded address ended up wrong by orders of
/// magnitude.
#[derive(Debug, Copy, Clone, Eq, PartialEq, Hash)]
#[non_exhaustive]
pub enum RelocationKind {
    /// 26-bit PC-relative branch (`b`, `bl`).
    Branch26,
    /// 19-bit PC-relative conditional branch (`b.cond`, `cbz`, `cbnz`).
    Branch19,
    /// 14-bit PC-relative test-branch (`tbz`, `tbnz`).
    Branch14,
    /// 21-bit PC-relative ADRP page reference.
    AdrpPage21,
    /// 12-bit page offset for the `add` form companion to `adrp`
    /// (`R_AARCH64_ADD_ABS_LO12_NC`). Linker writes the raw 12-bit value
    /// into bits 21:10.
    AddPageOffset12,
    /// 12-bit page offset for an `ldr`/`str` companion to `adrp`. The
    /// access width is tracked because the linker right-shifts the
    /// patched value by log2(width_bytes) before placing it.
    LoadStorePageOffset12 {
        /// Width of the load/store in bytes (1, 2, 4, 8 or 16).
        access_width_bytes: u8,
    },
    /// Absolute pointer (data references, GOT entries).
    Absolute,

    // --- ARMv7 (32-bit ARM) relocation kinds ---
    /// `R_ARM_CALL` — branch with link, mode-aware (BL or BLX).
    ArmCall,
    /// `R_ARM_JUMP24` — A32 branch (24-bit imm × 4).
    ArmJump24,
    /// `R_ARM_PC24` — legacy 24-bit PC-relative branch (B/BL pre-ARMv5).
    ArmPc24,
    /// `R_ARM_RELATIVE` — base-relative pointer adjustment (data fix-up).
    ArmRelative,
    /// `R_ARM_GLOB_DAT` — GOT entry pointing at a global symbol.
    ArmGlobData,
    /// `R_ARM_JUMP_SLOT` — PLT GOT slot for an extern function.
    ArmJumpSlot,
    /// `R_ARM_ABS32` — absolute 32-bit pointer (data references).
    ArmAbs32,
    /// `R_ARM_MOVW_ABS_NC` — low 16 bits of an absolute address loaded by `movw`.
    ArmMovwAbsNc,
    /// `R_ARM_MOVT_ABS` — high 16 bits loaded by `movt`.
    ArmMovtAbs,
    /// `R_ARM_THM_CALL` — Thumb-2 BL/BLX branch.
    ThumbCall,
    /// `R_ARM_THM_JUMP24` — Thumb-2 32-bit branch.
    ThumbJump24,
    /// `R_ARM_THM_JUMP19` — Thumb-2 conditional branch (`B<cond>.W`).
    ThumbJump19,
    /// `R_ARM_THM_MOVW_ABS_NC` — Thumb-2 movw of absolute low-16.
    ThumbMovwAbsNc,
    /// `R_ARM_THM_MOVT_ABS` — Thumb-2 movt of absolute high-16.
    ThumbMovtAbs,

    // --- x86 / x86_64 relocation kinds ---
    /// 32-bit PC-relative reference (`R_X86_64_PC32`,
    /// `IMAGE_REL_AMD64_REL32` / `IMAGE_REL_I386_REL32`,
    /// `X86_64_RELOC_BRANCH` / `X86_64_RELOC_SIGNED`). Used by
    /// `call`/`jmp rel32` and RIP-relative data references.
    X86Pc32,
    /// 32-bit PC-relative reference to a symbol's PLT entry
    /// (`R_X86_64_PLT32`). Treated like `X86Pc32` for direct
    /// calls when the PLT is collapsed.
    X86Plt32,
    /// 32-bit PC-relative GOT reference (`R_X86_64_GOTPCREL` /
    /// `R_X86_64_REX_GOTPCRELX`, `X86_64_RELOC_GOT` /
    /// `X86_64_RELOC_GOT_LOAD`).
    X86GotPcRel,
    /// 32-bit absolute pointer (`R_X86_64_32` / `R_X86_64_32S`,
    /// `IMAGE_REL_I386_DIR32`, `X86_64_RELOC_UNSIGNED` width 4).
    X86Abs32,
    /// 64-bit absolute pointer (`R_X86_64_64`,
    /// `IMAGE_REL_AMD64_ADDR64`, `X86_64_RELOC_UNSIGNED` width 8).
    X86Abs64,

    /// Format-specific kind not yet mapped. Carries the raw type code so
    /// callers can still distinguish them.
    Other(u32),
}

#[derive(Debug, Clone, Eq, PartialEq)]
/// A relocation: a fix-up the linker applies at `offset` in `section`.
pub struct Relocation {
    /// This relocation's index in [`Container::relocations`].
    pub id: RelocationId,
    /// Section the fix-up is applied in.
    pub section: SectionId,
    /// Byte offset within `section.bytes` where the fix-up applies.
    pub offset: u64,
    /// The kind of fix-up.
    pub kind: RelocationKind,
    /// Width of the encoded fix-up in bits, as reported by the format.
    pub size: u8,
    /// Constant added to the target's address.
    pub addend: i64,
    /// Target symbol, or `None` if the relocation is section-relative.
    pub symbol: Option<SymbolId>,
}

/// A function as seen by the container layer. Either derived from a
/// `Function`-kind symbol or lifted from DWARF debug info — `provenance`
/// records which.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct Function {
    /// Function name.
    pub name: String,
    /// Entry address.
    pub address: u64,
    /// Size in bytes (`0` if unknown).
    pub size: u64,
    /// Section containing it.
    pub section: SectionId,
    /// Where this entry came from.
    pub provenance: FunctionProvenance,
}

#[derive(Debug, Copy, Clone, Eq, PartialEq, Hash)]
/// Where a [`Function`] entry came from.
#[non_exhaustive]
pub enum FunctionProvenance {
    /// Came from a function-kind symbol in the symbol table.
    Symbol,
    /// Came from a `DW_TAG_subprogram` in DWARF debug info. Used when
    /// symbols are stripped (common for release Mach-O).
    Dwarf,
}

/// DWARF-derived debug info attached to the container.
#[derive(Debug, Clone, Eq, PartialEq, Default)]
pub struct DwarfInfo {
    /// One entry per `DW_TAG_subprogram` with an address.
    pub functions: Vec<DwarfFunction>,
}

/// A function as described by DWARF (`DW_TAG_subprogram`).
///
/// Only the fields we currently consume are lifted. `source_file` and
/// `source_line` are populated when the corresponding DIE attributes are
/// present and the line program resolves cleanly; otherwise they're `None`.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct DwarfFunction {
    /// Function name.
    pub name: String,
    /// Entry address (`DW_AT_low_pc`).
    pub address: u64,
    /// Size in bytes.
    pub size: u64,
    /// Declaring source file (`DW_AT_decl_file`), when it resolves.
    pub source_file: Option<String>,
    /// Declaring line (`DW_AT_decl_line`).
    pub source_line: Option<u32>,
}

/// What kind of binary this container holds.
///
/// The writer's behaviour depends on this: relocatable objects are
/// regenerated through the `object` crate's builder; linked images (shared
/// objects and executables) go through layout-preserving format writers.
#[derive(Debug, Copy, Clone, Eq, PartialEq, Hash)]
#[non_exhaustive]
pub enum ContainerKind {
    /// Relocatable object (ELF ET_REL, Mach-O MH_OBJECT). The writer
    /// regenerates section layout, symbol/string tables, and
    /// relocations from the neutral model and feeds them through
    /// `object::write::Object`.
    Relocatable,
    /// Shared library: ELF `ET_DYN` (including PIE executables), Mach-O
    /// `MH_DYLIB`, or a PE `.dll`.
    SharedObject,
    /// Executable: ELF `ET_EXEC`, Mach-O `MH_EXECUTE`, or a PE `.exe`.
    Executable,
    /// Core dump or anything else we recognise structurally but don't
    /// classify further.
    Other,
}

/// Parsed binary container.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct Container {
    /// File format.
    pub format: BinaryFormat,
    /// Target architecture.
    pub architecture: Architecture,
    /// Whether this is a relocatable object, a shared library, an
    /// executable, or something else; decides which writer
    /// [`Container::to_bytes`] uses.
    pub kind: ContainerKind,
    /// Sections, indexed by [`SectionId`].
    pub sections: Vec<Section>,
    /// Symbols (including imports), indexed by [`SymbolId`].
    pub symbols: Vec<Symbol>,
    /// Relocations (relocatable objects; empty for most linked images),
    /// indexed by [`RelocationId`].
    pub relocations: Vec<Relocation>,
    /// File-level header flags. ELF: `os_abi`, `abi_version`, `e_flags`
    /// (carries AArch64 BTI/PAC/variant-PCS feature flags). `None` for
    /// formats that don't expose anything we round-trip yet (Mach-O).
    pub file_flags: Option<FileFlags>,
    /// Format-specific data captured for ET_DYN / ET_EXEC ELF inputs
    /// that the neutral types deliberately don't model. Populated by
    /// the reader for [`ContainerKind::SharedObject`] /
    /// [`ContainerKind::Executable`] inputs; consumed by the ELF
    /// writer so dynamic-linker-relevant metadata (program
    /// headers, `.dynamic`, GNU hash, version sections, build-ID,
    /// `.eh_frame_hdr`, `.interp`) survives round-trip. `None` for
    /// ET_REL inputs and for non-ELF formats.
    pub elf_image: Option<crate::container::elf_image::ElfImage>,
    /// Format-specific data captured for ET_DYN-shaped Mach-O
    /// inputs (MH_DYLIB / MH_EXECUTE). Populated by the reader
    /// for [`ContainerKind::SharedObject`] /
    /// [`ContainerKind::Executable`] Mach-O inputs; consumed by
    /// the Mach-O writer for round-trip output. `None` for
    /// MH_OBJECT inputs and for non-Mach-O formats.
    pub macho_image: Option<crate::container::macho_image::MachOImage>,
    /// Format-specific data captured for linked PE inputs (`.exe` /
    /// `.dll`). Populated by the reader for
    /// [`ContainerKind::Executable`] / [`ContainerKind::SharedObject`]
    /// PE inputs; consumed by the PE writer for layout-preserving
    /// round-trip + in-place section edits. `None` for COFF (`.obj`)
    /// inputs and for non-PE formats.
    pub pe_image: Option<crate::container::pe_image::PeImage>,
    /// DWARF debug info, populated when the container has `.debug_info` /
    /// `__debug_info` sections that parse cleanly. `None` when no DWARF is
    /// present or parsing failed (best-effort — DWARF is metadata, not
    /// load-bearing).
    pub dwarf: Option<DwarfInfo>,
}

/// File-header flag bits. Currently only ELF.
#[derive(Debug, Copy, Clone, Eq, PartialEq, Hash)]
#[non_exhaustive]
pub enum FileFlags {
    /// ELF header flags.
    Elf {
        /// `e_ident[EI_OSABI]`.
        os_abi: u8,
        /// `e_ident[EI_ABIVERSION]`.
        abi_version: u8,
        /// `e_flags` (carries AArch64 BTI/PAC and variant-PCS markers).
        e_flags: u32,
    },
}

impl Container {
    /// Whether the container uses a 64-bit class/pointer width.
    /// ELF and PE follow the architecture (AArch64/x86-64 → 64-bit;
    /// ARMv7/i386 → 32-bit). Mach-O containers are always 64-bit in
    /// this crate (no MH_MAGIC support).
    pub fn is_64(&self) -> bool {
        match self.format {
            BinaryFormat::Macho => true,
            BinaryFormat::Elf | BinaryFormat::Pe => {
                matches!(
                    self.architecture,
                    Architecture::Aarch64 | Architecture::X86_64
                )
            }
        }
    }

    /// The section with this id.
    pub fn section(&self, id: SectionId) -> &Section {
        &self.sections[id.0]
    }

    /// The symbol with this id.
    pub fn symbol(&self, id: SymbolId) -> &Symbol {
        &self.symbols[id.0]
    }

    /// The relocation with this id.
    pub fn relocation(&self, id: RelocationId) -> &Relocation {
        &self.relocations[id.0]
    }

    /// Sections that hold code ([`SectionKind::Text`]).
    pub fn text_sections(&self) -> impl Iterator<Item = &Section> {
        self.sections
            .iter()
            .filter(|section| matches!(section.kind, SectionKind::Text))
    }

    /// Relocations applied within `section`.
    pub fn relocations_for(&self, section: SectionId) -> impl Iterator<Item = &Relocation> {
        self.relocations
            .iter()
            .filter(move |relocation| relocation.section == section)
    }

    /// Symbols defined within this container (not undefined imports).
    pub fn defined_symbols(&self) -> impl Iterator<Item = &Symbol> {
        self.symbols.iter().filter(|symbol| !symbol.is_undefined)
    }

    /// Function-kind symbol whose address matches `address`, if any.
    pub fn function_symbol_at(&self, address: u64) -> Option<&Symbol> {
        self.symbols.iter().find(|symbol| {
            symbol.kind == SymbolKind::Function && symbol.address == address && !symbol.is_undefined
        })
    }

    /// Any defined symbol whose address matches `address`, regardless of
    /// kind. Useful for resolving rewrite-IR targets where we don't yet
    /// know whether the address points at code or data.
    pub fn symbol_at_address(&self, address: u64) -> Option<&Symbol> {
        self.symbols
            .iter()
            .find(|symbol| !symbol.is_undefined && symbol.address == address)
    }

    /// Final address of a defined symbol, if any. Returns `None` for
    /// undefined externs (which still have an `id` but no address until
    /// the linker resolves them).
    pub fn address_of_symbol(&self, id: SymbolId) -> Option<u64> {
        let symbol = self.symbols.get(id.0)?;
        if symbol.is_undefined {
            None
        } else {
            Some(symbol.address)
        }
    }

    /// Callable address of a symbol — its defined address when
    /// the symbol has one, else its PLT stub address when one is
    /// recorded in `elf_image.plt_stubs` (or the corresponding
    /// `__stubs` entry on Mach-O). Lets the rewriter call extern
    /// functions like `puts` from new code: the call lands on the
    /// existing stub which then routes to the runtime linker's
    /// resolved address.
    ///
    /// Returns `None` for symbols that are neither defined nor
    /// stub-bound (a true unresolved extern).
    pub fn callable_address_of_symbol(&self, id: SymbolId) -> Option<u64> {
        if let Some(addr) = self.address_of_symbol(id) {
            return Some(addr);
        }
        if let Some(image) = self.elf_image.as_ref() {
            if let Some(&addr) = image.plt_stubs.get(&id) {
                return Some(addr);
            }
        }
        if let Some(image) = self.macho_image.as_ref() {
            if let Some(&addr) = image.stubs.get(&id) {
                return Some(addr);
            }
        }
        None
    }

    /// The address of the symbol this binary exports as `name`, the way the
    /// platform's loader would find it (`dlsym`, `GetProcAddress`), or `None`
    /// if it doesn't export one.
    ///
    /// - PE: the export table, by name. A forwarded export (one that names
    ///   another DLL's function) has no address here, so it's `None`.
    /// - ELF: a defined global or weak symbol with default or protected
    ///   visibility (hidden and internal symbols aren't exported).
    /// - Mach-O: a defined global or weak symbol. Mach-O symbol names carry
    ///   the C underscore: `export_address("_greet")`.
    pub fn export_address(&self, name: &str) -> Option<u64> {
        if let Some(image) = self.pe_image.as_ref() {
            return image
                .exports
                .iter()
                .find(|e| e.name.as_deref() == Some(name) && e.forward.is_none())
                .map(|e| e.address);
        }
        self.symbols
            .iter()
            .find(|s| {
                s.name == name
                    && !s.is_undefined
                    && matches!(s.binding, SymbolBinding::Global | SymbolBinding::Weak)
                    && match s.flags {
                        // STV_DEFAULT (0) or STV_PROTECTED (3).
                        Some(SymbolExtraFlags::Elf { st_other, .. }) => {
                            matches!(st_other & 3, 0 | 3)
                        }
                        _ => true,
                    }
            })
            .map(|s| s.address)
    }

    /// Merged view of all known functions: symbol-kind functions plus any
    /// `DW_TAG_subprogram` from DWARF that doesn't already appear in the
    /// symbol table at the same address.
    ///
    /// Symbol-derived entries take precedence — when a function appears in
    /// both, we keep the symbol entry (it carries linkage info DWARF
    /// doesn't). DWARF entries fill in the rest, including stripped
    /// binaries where `defined_symbols()` is empty.
    pub fn functions(&self) -> Vec<Function> {
        let mut functions: Vec<Function> = self
            .defined_symbols()
            .filter(|symbol| symbol.kind == SymbolKind::Function)
            .filter_map(|symbol| {
                Some(Function {
                    name: symbol.name.clone(),
                    address: symbol.address,
                    size: symbol.size,
                    section: symbol.section?,
                    provenance: FunctionProvenance::Symbol,
                })
            })
            .collect();

        if let Some(dwarf) = &self.dwarf {
            for entry in &dwarf.functions {
                if functions.iter().any(|f| f.address == entry.address) {
                    continue;
                }
                let Some(section) = self.section_for_address(entry.address) else {
                    // No matching loaded section — skip; we'd have nothing
                    // useful to point at for `Function::section`.
                    continue;
                };
                functions.push(Function {
                    name: entry.name.clone(),
                    address: entry.address,
                    size: entry.size,
                    section,
                    provenance: FunctionProvenance::Dwarf,
                });
            }
        }

        functions
    }

    /// Find the section whose address range contains `address`. Returns
    /// `None` for addresses that don't fall inside any loaded section.
    pub fn section_for_address(&self, address: u64) -> Option<SectionId> {
        self.sections
            .iter()
            .find(|section| {
                section.size > 0
                    && address >= section.address
                    && address < section.address + section.size
            })
            .map(|section| section.id)
    }
}

#[derive(Debug, Clone, Eq, PartialEq)]
/// Why [`Container::from_bytes`] failed.
#[non_exhaustive]
pub enum ContainerError {
    /// Format isn't Mach-O or ELF (or wasn't recognised at all).
    UnsupportedFormat,
    /// File parsed, but the container architecture isn't one we have an
    /// ISA layer for. The container itself is still inspectable.
    UnsupportedArchitecture(String),
    /// Underlying parse error from the `object` crate.
    Parse(String),
}

impl std::fmt::Display for ContainerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ContainerError::UnsupportedFormat => write!(f, "unsupported binary format"),
            ContainerError::UnsupportedArchitecture(name) => {
                write!(f, "unsupported architecture: {name}")
            }
            ContainerError::Parse(reason) => write!(f, "container parse error: {reason}"),
        }
    }
}

impl std::error::Error for ContainerError {}
