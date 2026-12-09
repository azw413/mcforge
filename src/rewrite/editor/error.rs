//! The editor error type.

use super::*;

/// Errors surfaced by the [`TextEditor`] convenience layer.
#[derive(Debug, Clone, Eq, PartialEq)]
pub enum TextEditorError {
    /// No section with the given name exists in the container.
    SectionNotFound(String),
    /// The named section isn't a text-kind section (its bytes can't
    /// be disassembled).
    SectionNotText {
        /// The section.
        name: String,
    },
    /// No symbol with the given name. Returned by
    /// [`BinaryState::symbol_by_name`].
    SymbolNotFound(String),
    /// Disassembling the section's bytes failed. The section may
    /// be malformed, or it may contain non-instruction data the
    /// linear-sweep disassembler doesn't recognise.
    Disassemble(DisassembleError),
    /// ARMv7 sweep error (Thumb or ARM mode). Held as a string
    /// because the per-ISA error types aren't currently `Eq`
    /// and have shapes that don't make sense to embed in the
    /// editor's error enum verbatim.
    DisassembleArmv7(String),
    /// x86 sweep/disassembly error. Held as a string (the iced-backed
    /// error type isn't embedded in the editor enum verbatim).
    DisassembleX86(String),
    /// x86 encode/assemble error (from `BlockEncoder` / `Encoder`).
    X86Encode(String),
    /// No instruction at the requested address in the lifted section.
    AddressNotFound(u64),
    /// An edit operation failed — see [`EditError`] for cases.
    Edit(EditError),
    /// Layout failed — see [`LayoutError`] for cases.
    Layout(LayoutError),
    /// Emit failed — see [`EmitError`] for cases.
    Emit(EmitError),
    /// An instruction encoder error surfaced at edit time (e.g.,
    /// when [`LiftedTextSection::replace_instruction_at`] re-encodes a template
    /// before installing it).
    Encode(EncodeError),
    /// Final ELF/Mach-O serialization failed. Reported via
    /// [`BinaryEditor::commit_to_bytes`] only — [`BinaryEditor::commit`] returns
    /// before serialization.
    ContainerWrite(ContainerWriteError),
    /// `add_function` was called with an empty instruction list.
    EmptyFunction(String),
    /// `add_function` was called against an input whose
    /// [`ContainerKind`](crate::container::ContainerKind) doesn't
    /// support appending segments (i.e. anything other than
    /// `SharedObject` / `Executable`).
    AppendUnsupportedKind(crate::container::ContainerKind),
    /// `add_function` was called against an ELF input whose
    /// [`ElfImage`](crate::container::ElfImage) hasn't been
    /// populated. This indicates a reader bug; production paths
    /// always populate it for ET_DYN/ET_EXEC inputs.
    AppendMissingElfImage,
    /// [`BinaryState::set_appended_section_names`] was given a name
    /// that can't be written into the output.
    InvalidAppendedName(String),
    /// An operation this editor doesn't support on PE yet (see
    /// `PeAppendedSection.md` for what's planned).
    PeUnsupported(String),
    /// Appended code on PE x64 contains a call but has no exception-table
    /// (`.pdata`) entry: it wasn't copied from a function whose unwind
    /// information could be shared (e.g. it was built from scratch). If an
    /// exception unwound through it, the process would terminate.
    PeAppendNeedsUnwindInfo {
        /// The appended function.
        name: String,
    },
    /// A function can't be moved safely; `reason` says why.
    CannotRelocateFunction {
        /// The function's entry address.
        address: u64,
        /// Why it can't be moved.
        reason: String,
    },
    /// An appended function's body emitted one or more relocations
    /// that the appended-segment writer can't yet apply. Defined and
    /// PLT-stubbed references are *folded* to a resolved displacement at
    /// emit time (see `emit::symbol_needs_relocation`), so a leftover
    /// relocation means a reference to an undefined symbol with no
    /// existing PLT stub — e.g. a newly synthesised call to an external
    /// not already imported. Emitting the matching dynamic relocation
    /// (new PLT/GOT/`.rela` entries in the appended segment) is future
    /// work; surfacing this beats silently dropping the relocation and
    /// shipping a binary that jumps to the wrong address.
    AppendNeedsUnsupportedRelocation {
        /// The appended function.
        name: String,
        /// How many references it couldn't place.
        count: usize,
    },
    /// `add_initialiser` was called against a library that has
    /// no `.init_array` section, or whose `.init_array` is
    /// empty. Stage-A `add_initialiser` only supports the
    /// "hijack an existing entry" case; building `.init_array`
    /// from scratch (the synthesise case) is future work.
    NoExistingInitArray,
    /// `add_initialiser` couldn't find the matching
    /// `R_AARCH64_RELATIVE` entry in `.rela.dyn` for the
    /// `.init_array` slot it wants to hijack. Indicates either
    /// a malformed input (the slot lacks a relocation, so
    /// `load_bias` wouldn't be applied) or an unusual relocation
    /// scheme this implementation doesn't yet handle.
    NoMatchingRelaDynEntry {
        /// Address of the `.init_array` slot.
        init_array_vaddr: u64,
    },
    /// `add_initialiser(Append)` needs to insert new
    /// `.dynamic` tags (DT_INIT_ARRAY / DT_INIT_ARRAYSZ etc.)
    /// but the input's `.dynamic` doesn't have enough trailing
    /// DT_NULL slots to absorb them in place. Growing
    /// `.dynamic` itself is future work.
    DynamicTooFull {
        /// Unused `DT_NULL` slots needed.
        needed: usize,
    },
    /// `add_initialiser(Append)` requires the input to have a
    /// `.rela.dyn` section to extend with the new relative
    /// reloc. Synthesising `.rela.dyn` from scratch is future
    /// work.
    NoExistingRelaDyn,
    /// The caller set [`BinaryState::prohibit_new_segments`]
    /// (typically because they're targeting iOS / App Store,
    /// which rejects dylibs / executables with multiple R-X
    /// segments) and the requested operation would require
    /// adding an `__APPENDED`-style segment. The `reason`
    /// field names the specific call that triggered the
    /// rejection so callers can identify which add_*
    /// invocation crossed the line.
    WouldCreateNewSegment {
        /// Which operation needed it.
        reason: String,
    },
    /// `commit_chained_fixups` was called against an input
    /// that doesn't have an `LC_DYLD_CHAINED_FIXUPS` load
    /// command, so there's nowhere to land the blob.
    NoChainedFixupsCommand,
    /// `commit_chained_fixups` was called with a blob that
    /// doesn't fit in the existing `LC_DYLD_CHAINED_FIXUPS`
    /// data range. Growing the range requires moving every
    /// later `__LINKEDIT` chunk plus a resign; deferred to a
    /// future grow path.
    ChainedFixupsBlobTooLarge {
        /// Size of the new blob.
        new_size: u64,
        /// Room available at the existing load command's data range.
        capacity: u64,
    },
    /// `remove_library_dependency` was called with a name that
    /// isn't present in the input's dependency list (no
    /// `DT_NEEDED` tag on ELF / no `LC_LOAD_DYLIB` on Mach-O
    /// resolves to it). The caller should check the existing
    /// dependency list first if the name is dynamic.
    LibraryDependencyNotFound(String),
    /// An input `.dynsym` / `.dynamic` section had a byte length
    /// that isn't a whole number of entries — the binary is
    /// malformed. Surfaced instead of panicking so a hostile input
    /// is a caught error.
    MalformedDynamicData(crate::container::dynsym_extension::DynParseError),
    /// [`BinaryState::reserve_text_region`] was asked for space on a
    /// format that doesn't support the reserve/carve API yet (only
    /// Mach-O is wired up in this increment).
    ReserveUnsupportedFormat(crate::container::BinaryFormat),
    /// A text-space reservation was requested but one already exists.
    /// The current increment supports a single reserved region at a
    /// time; release or commit before reserving again.
    TextRegionAlreadyReserved,
    /// A `RegionId` was passed that doesn't match the active
    /// reservation (stale handle, or none reserved).
    NoSuchRegion,
    /// The free-space policy ([`Exhaustion::Fail`](crate::rewrite::space::Exhaustion::Fail)) couldn't satisfy
    /// the reservation: `needed` bytes requested, `available` was the
    /// largest contiguous free run found.
    InsufficientTextSpace {
        /// Bytes requested.
        needed: u64,
        /// Largest free run available.
        available: u64,
    },
    /// The reservation needs more room than free space offers and the
    /// policy is [`Exhaustion::Grow`](crate::rewrite::space::Exhaustion::Grow) — extending `__TEXT` by `deficit`
    /// bytes (shifting `__DATA*`/`__LINKEDIT`) is required. The growth
    /// path is not implemented in this increment.
    WouldRequireTextGrowth {
        /// Bytes `__TEXT` would have to grow by.
        deficit: u64,
    },
    /// A placement/carve exceeded its region's capacity: `requested`
    /// bytes, `available` remained.
    RegionFull {
        /// Bytes requested.
        requested: u64,
        /// Bytes left in the region.
        available: u64,
    },
    /// `reserve_text_region` requires load-command / front edits
    /// (`add_library_dependency`, exported-symbol appends) to be
    /// resolved first, because they can move `__text` and invalidate a
    /// handed-out region base. Reserve before those, or after they've
    /// been committed.
    ReserveNeedsFrontEditsFirst,
    /// A caller-supplied alignment was zero.
    InvalidAlignment,
    /// The operation doesn't support the container's architecture, or was
    /// given instructions for a different instruction set than the
    /// container's (e.g. AArch64 instructions for an x86-64 binary).
    UnsupportedArchitecture {
        /// The editor method that refused.
        operation: &'static str,
        /// The container's architecture.
        architecture: Architecture,
    },
}

impl From<crate::rewrite::space::ReserveError> for TextEditorError {
    fn from(e: crate::rewrite::space::ReserveError) -> Self {
        use crate::rewrite::space::ReserveError;
        match e {
            ReserveError::ZeroAlign => TextEditorError::InvalidAlignment,
            ReserveError::InsufficientFreeSpace {
                needed,
                largest_available,
            } => TextEditorError::InsufficientTextSpace {
                needed,
                available: largest_available,
            },
            ReserveError::GrowthRequired { deficit } => {
                TextEditorError::WouldRequireTextGrowth { deficit }
            }
        }
    }
}

impl From<crate::rewrite::space::CarveError> for TextEditorError {
    fn from(e: crate::rewrite::space::CarveError) -> Self {
        use crate::rewrite::space::CarveError;
        match e {
            CarveError::ZeroAlign => TextEditorError::InvalidAlignment,
            CarveError::RegionFull { requested, available } => {
                TextEditorError::RegionFull { requested, available }
            }
            CarveError::Overflow => TextEditorError::RegionFull {
                requested: u64::MAX,
                available: 0,
            },
        }
    }
}

impl From<crate::container::dynsym_extension::DynParseError> for TextEditorError {
    fn from(e: crate::container::dynsym_extension::DynParseError) -> Self {
        TextEditorError::MalformedDynamicData(e)
    }
}

impl std::fmt::Display for TextEditorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SectionNotFound(name) => write!(f, "no section named {name:?}"),
            Self::SectionNotText { name } => {
                write!(f, "section {name:?} is not text-kind; cannot disassemble")
            }
            Self::SymbolNotFound(name) => write!(f, "no symbol named {name:?}"),
            Self::InvalidAppendedName(msg) => write!(f, "invalid appended name: {msg}"),
            Self::PeUnsupported(what) => write!(f, "not supported on PE yet: {what}"),
            Self::PeAppendNeedsUnwindInfo { name } => write!(
                f,
                "appended function {name:?} contains a call but has no unwind \
                 information (only code moved from a function with shareable \
                 unwind data gets it)"
            ),
            Self::CannotRelocateFunction { address, reason } => {
                write!(f, "can't move the function at {address:#x}: {reason}")
            }
            Self::Disassemble(err) => write!(f, "disassembly failed: {err:?}"),
            Self::DisassembleArmv7(msg) => write!(f, "armv7 disassembly failed: {msg}"),
            Self::DisassembleX86(msg) => write!(f, "x86 disassembly failed: {msg}"),
            Self::X86Encode(msg) => write!(f, "x86 encode failed: {msg}"),
            Self::AddressNotFound(addr) => {
                write!(f, "no instruction at address {addr:#x} in lifted section")
            }
            Self::Edit(err) => write!(f, "edit failed: {err:?}"),
            Self::Layout(err) => write!(f, "layout failed: {err:?}"),
            Self::Emit(err) => write!(f, "emit failed: {err:?}"),
            Self::Encode(err) => write!(f, "encode failed: {err:?}"),
            Self::ContainerWrite(err) => write!(f, "container serialization failed: {err}"),
            Self::EmptyFunction(name) => write!(
                f,
                "add_function({name:?}) requires at least one instruction",
            ),
            Self::AppendUnsupportedKind(kind) => write!(
                f,
                "add_function requires ET_DYN/ET_EXEC; container kind is {kind:?}",
            ),
            Self::AppendMissingElfImage => write!(
                f,
                "add_function requires container.elf_image to be populated; \
                 the reader should have populated it for this input",
            ),
            Self::AppendNeedsUnsupportedRelocation { name, count } => write!(
                f,
                "appended function {name:?} emitted {count} relocation(s) the \
                 appended-segment writer can't apply (a reference to an \
                 undefined symbol with no PLT stub); synthesising dynamic \
                 relocations for the appended segment is not yet supported",
            ),
            Self::NoExistingInitArray => write!(
                f,
                "add_initialiser requires the input to have a non-empty \
                 .init_array; synthesising .init_array from scratch is \
                 not yet supported",
            ),
            Self::NoMatchingRelaDynEntry { init_array_vaddr } => write!(
                f,
                "add_initialiser: no R_AARCH64_RELATIVE entry in .rela.dyn \
                 targets the .init_array slot at vaddr 0x{init_array_vaddr:x}",
            ),
            Self::DynamicTooFull { needed } => write!(
                f,
                "add_initialiser(Append) needs {needed} unused DT_NULL slots \
                 in .dynamic but the input doesn't have enough; growing \
                 .dynamic is not yet supported",
            ),
            Self::NoExistingRelaDyn => write!(
                f,
                "add_initialiser(Append) requires the input to have a \
                 .rela.dyn section; synthesising .rela.dyn from scratch \
                 is not yet supported",
            ),
            Self::WouldCreateNewSegment { reason } => write!(
                f,
                "operation would create a new segment but \
                 prohibit_new_segments() is set: {reason}",
            ),
            Self::LibraryDependencyNotFound(name) => write!(
                f,
                "remove_library_dependency: no DT_NEEDED / LC_LOAD_DYLIB \
                 entry matches {name:?}",
            ),
            Self::NoChainedFixupsCommand => write!(
                f,
                "commit_chained_fixups: input has no LC_DYLD_CHAINED_FIXUPS \
                 load command — nothing to overwrite",
            ),
            Self::MalformedDynamicData(err) => {
                write!(f, "malformed dynamic linking data in input: {err}")
            }
            Self::ReserveUnsupportedFormat(fmt) => write!(
                f,
                "reserve_text_region is only implemented for Mach-O; \
                 container format is {fmt:?}",
            ),
            Self::TextRegionAlreadyReserved => write!(
                f,
                "a text-space region is already reserved; this increment \
                 supports one region at a time",
            ),
            Self::NoSuchRegion => write!(f, "no such reserved text region (stale handle?)"),
            Self::InsufficientTextSpace { needed, available } => write!(
                f,
                "reserve_text_region: need {needed} contiguous free bytes in \
                 __TEXT but the largest free run is {available}; allow a grow \
                 or reduce the request",
            ),
            Self::WouldRequireTextGrowth { deficit } => write!(
                f,
                "reserve_text_region: satisfying this needs __TEXT grown by \
                 {deficit} more bytes (shifting __DATA*/__LINKEDIT); the grow \
                 path is not yet implemented",
            ),
            Self::RegionFull { requested, available } => write!(
                f,
                "carve/placement of {requested} bytes exceeds the region's \
                 remaining {available} bytes",
            ),
            Self::ReserveNeedsFrontEditsFirst => write!(
                f,
                "reserve_text_region must run before load-command/front edits \
                 (add_library_dependency, exported appends) that can move __text",
            ),
            Self::InvalidAlignment => write!(f, "alignment must be non-zero"),
            Self::UnsupportedArchitecture { operation, architecture } => write!(
                f,
                "{operation} doesn't support this instruction set on a {architecture:?} binary",
            ),
            Self::ChainedFixupsBlobTooLarge { new_size, capacity } => write!(
                f,
                "commit_chained_fixups: new blob is {new_size} bytes but the \
                 existing LC_DYLD_CHAINED_FIXUPS reserves only {capacity}; \
                 growing the range requires a __LINKEDIT shift which this \
                 path doesn't yet support",
            ),
        }
    }
}

impl From<ContainerWriteError> for TextEditorError {
    fn from(err: ContainerWriteError) -> Self {
        Self::ContainerWrite(err)
    }
}

impl std::error::Error for TextEditorError {}

impl From<DisassembleError> for TextEditorError {
    fn from(err: DisassembleError) -> Self {
        Self::Disassemble(err)
    }
}

impl From<EditError> for TextEditorError {
    fn from(err: EditError) -> Self {
        Self::Edit(err)
    }
}

impl From<LayoutError> for TextEditorError {
    fn from(err: LayoutError) -> Self {
        Self::Layout(err)
    }
}

impl From<EmitError> for TextEditorError {
    fn from(err: EmitError) -> Self {
        Self::Emit(err)
    }
}

impl From<EncodeError> for TextEditorError {
    fn from(err: EncodeError) -> Self {
        Self::Encode(err)
    }
}

pub(super) fn thumb_disassemble_error_to_text_editor(
    err: crate::isa::armv7::sweep::ThumbDisassembleError,
) -> TextEditorError {
    TextEditorError::DisassembleArmv7(format!("{err}"))
}

pub(super) fn arm_disassemble_error_to_text_editor(
    err: crate::isa::armv7::arm::sweep::ArmDisassembleError,
) -> TextEditorError {
    TextEditorError::DisassembleArmv7(format!("{err}"))
}
