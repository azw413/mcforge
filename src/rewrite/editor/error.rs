//! The editor error type.

use super::*;

/// The error type of [`BinaryEditor`] and [`BinaryState`].
///
/// Errors from the layers below (decoding, plan edits, layout, emit,
/// encoding, writing the container) are kept as their own types, and are
/// also reported by [`std::error::Error::source`].
#[derive(Debug, Clone, Eq, PartialEq)]
#[non_exhaustive]
pub enum EditError {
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
    /// Disassembling an AArch64 section failed. The section may be
    /// malformed, or it may contain data the linear-sweep disassembler
    /// doesn't recognise (see [`LiftOptions::tolerant`]).
    DisassembleAarch64(DisassembleError),
    /// Disassembling an ARMv7 Thumb section failed.
    DisassembleThumb(crate::isa::armv7::sweep::ThumbDisassembleError),
    /// Disassembling an ARMv7 ARM-mode section failed.
    DisassembleArm(crate::isa::armv7::arm::sweep::ArmDisassembleError),
    /// Disassembling an x86 section failed.
    DisassembleX86(x86::DisassembleError),
    /// Encoding x86 code failed.
    EncodeX86(x86::EncodeError),
    /// No instruction at the requested address in the lifted section.
    AddressNotFound(u64),
    /// An edit of the lifted plan failed — see [`PlanError`].
    Plan(PlanError),
    /// Layout failed — see [`LayoutError`] for cases.
    Layout(LayoutError),
    /// Emit failed — see [`EmitError`] for cases.
    Emit(EmitError),
    /// Encoding AArch64 code failed (e.g. when
    /// [`LiftedTextSection::replace_instruction_at`] re-encodes a template
    /// before installing it).
    EncodeAarch64(EncodeError),
    /// Building an AArch64 instruction failed; see
    /// [`aarch64::BuildError`](crate::rewrite::aarch64::BuildError).
    BuildAarch64(crate::rewrite::aarch64::BuildError),
    /// Building an x86 instruction failed.
    BuildX86(crate::rewrite::x86::BuildError),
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
    /// A Mach-O editing operation requires linked-image metadata in
    /// [`Container::macho_image`](crate::container::Container::macho_image).
    /// This indicates a reader bug or a hand-built container lacking the
    /// captured load-command/layout data.
    AppendMissingMachoImage,
    /// A PE editing operation requires linked-image metadata in
    /// [`Container::pe_image`](crate::container::Container::pe_image).
    /// COFF objects parse with `format == Pe` but intentionally do not
    /// carry this data.
    AppendMissingPeImage,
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
    /// Executable padding was requested for ARMv7 code whose A32/Thumb
    /// mode could not be proven. Emitting a guess could put invalid
    /// instructions in a fall-through path.
    ArmPaddingModeUnknown(String),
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
    /// `add_initialiser` with `First` or `Last` was called against a
    /// library that has no `.init_array` section, or whose `.init_array`
    /// is empty. Use `InitialiserPosition::Append` to synthesise or extend
    /// one instead of hijacking an existing slot.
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
    /// `add_initialiser(Append)` requires the input to have a
    /// `.rela.dyn` section to extend with the new relative
    /// reloc. Synthesising `.rela.dyn` from scratch is future
    /// work.
    NoExistingRelaDyn,
    /// `add_initialiser` couldn't find the matching `R_ARM_RELATIVE`
    /// entry in `.rel.dyn` for the ELF32 `.init_array` slot it wants
    /// to hijack.
    NoMatchingRelDynEntry {
        /// Address of the `.init_array` slot.
        init_array_vaddr: u64,
    },
    /// `add_initialiser(Append)` requires an ELF32 input to have a
    /// `.rel.dyn` section to extend with the new relative relocation.
    NoExistingRelDyn,
    /// Constructor injection is not implemented for this binary format.
    InitialiserUnsupportedFormat(crate::container::BinaryFormat),
    /// Constructor metadata has an invalid size or inconsistent counts.
    MalformedInitialiserSection(&'static str),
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
    /// The operation can type-check a custom instruction-set backend but
    /// cannot retain or re-emit its plan because this editor implementation
    /// only has type-erased storage for the instruction sets built into
    /// mcforge.
    UnsupportedInstructionSet {
        /// The editor method that refused.
        operation: &'static str,
        /// Rust type name of the instruction-set backend.
        instruction_set: &'static str,
    },
    /// An x86 text patch ([`X86LiftedTextSection::add_patch`] or
    /// [`X86LiftedTextSection::add_trampoline`]) doesn't lie inside the
    /// section.
    PatchOutsideSection {
        /// Address of the patch.
        address: u64,
        /// Its length in bytes.
        len: usize,
    },
    /// An x86 text patch overlaps one already recorded.
    PatchOverlap {
        /// Address of the new patch.
        address: u64,
        /// Its length in bytes.
        len: usize,
        /// Address of the existing patch.
        existing_address: u64,
        /// Its length in bytes.
        existing_len: usize,
    },
    /// [`BinaryState::add_x86_function`] was asked for more locals than a
    /// frame can hold.
    FrameTooLarge {
        /// The requested bytes of locals.
        locals: u32,
    },
    /// An appended PE function landed further than 4 GiB from the image
    /// base, so it has no 32-bit RVA.
    AddressOutsidePeImage(u64),
    /// No text section has been lifted (see [`BinaryEditor::lift`]).
    NoTextLifted,
    /// [`BinaryEditor::commit`] was used while whole-binary output state was
    /// pending. The neutral `Container` cannot represent appended segments or
    /// writer-level byte overrides, so returning one would silently drop work;
    /// use [`BinaryEditor::commit_to_bytes`] instead.
    CommitWouldLoseWholeBinaryState,
    /// The lifted section is a different instruction set from the one
    /// asked for (e.g. [`BinaryEditor::text_mut`] for AArch64 on a Thumb
    /// section).
    LiftedIsaMismatch {
        /// The instruction set asked for.
        requested: &'static str,
        /// The instruction set that was lifted.
        lifted: &'static str,
    },
    /// The operation isn't supported on Mach-O yet.
    MachoUnsupported(String),
    /// An address that should be in the appended code isn't (an internal
    /// inconsistency: please report it).
    NotAppended(u64),
}

impl From<crate::rewrite::space::ReserveError> for EditError {
    fn from(e: crate::rewrite::space::ReserveError) -> Self {
        use crate::rewrite::space::ReserveError;
        match e {
            ReserveError::ZeroAlign => EditError::InvalidAlignment,
            ReserveError::InsufficientFreeSpace {
                needed,
                largest_available,
            } => EditError::InsufficientTextSpace {
                needed,
                available: largest_available,
            },
            ReserveError::GrowthRequired { deficit } => {
                EditError::WouldRequireTextGrowth { deficit }
            }
        }
    }
}

impl From<crate::rewrite::space::CarveError> for EditError {
    fn from(e: crate::rewrite::space::CarveError) -> Self {
        use crate::rewrite::space::CarveError;
        match e {
            CarveError::ZeroAlign => EditError::InvalidAlignment,
            CarveError::RegionFull {
                requested,
                available,
            } => EditError::RegionFull {
                requested,
                available,
            },
            CarveError::Overflow => EditError::RegionFull {
                requested: u64::MAX,
                available: 0,
            },
        }
    }
}

impl From<crate::container::dynsym_extension::DynParseError> for EditError {
    fn from(e: crate::container::dynsym_extension::DynParseError) -> Self {
        EditError::MalformedDynamicData(e)
    }
}

impl std::fmt::Display for EditError {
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
            Self::ArmPaddingModeUnknown(context) => write!(
                f,
                "cannot prove A32/Thumb mode for executable padding in {context}; \
                 provide mapping symbols or use a single-mode append"
            ),
            Self::CannotRelocateFunction { address, reason } => {
                write!(f, "can't move the function at {address:#x}: {reason}")
            }
            Self::DisassembleAarch64(err) => write!(f, "AArch64 disassembly failed: {err}"),
            Self::DisassembleThumb(err) => write!(f, "Thumb disassembly failed: {err}"),
            Self::DisassembleArm(err) => write!(f, "ARM disassembly failed: {err}"),
            Self::DisassembleX86(err) => write!(f, "x86 disassembly failed: {err}"),
            Self::EncodeX86(err) => write!(f, "{err}"),
            Self::AddressNotFound(addr) => {
                write!(f, "no instruction at address {addr:#x} in lifted section")
            }
            Self::Plan(err) => write!(f, "edit failed: {err}"),
            Self::Layout(err) => write!(f, "layout failed: {err}"),
            Self::Emit(err) => write!(f, "emit failed: {err}"),
            Self::EncodeAarch64(err) => write!(f, "AArch64 encode failed: {err}"),
            Self::BuildAarch64(err) => write!(f, "building an AArch64 instruction failed: {err}"),
            Self::BuildX86(err) => write!(f, "building an x86 instruction failed: {err}"),
            Self::PatchOutsideSection { address, len } => {
                write!(
                    f,
                    "patch at {address:#x} ({len} bytes) isn't inside the section"
                )
            }
            Self::PatchOverlap {
                address,
                len,
                existing_address,
                existing_len,
            } => write!(
                f,
                "patch at {address:#x} ({len} bytes) overlaps the patch at \
                 {existing_address:#x} ({existing_len} bytes)",
            ),
            Self::FrameTooLarge { locals } => {
                write!(f, "{locals} bytes of locals is too large a frame")
            }
            Self::AddressOutsidePeImage(address) => {
                write!(f, "{address:#x} is more than 4 GiB from the PE image base")
            }
            Self::NoTextLifted => write!(f, "no text section has been lifted"),
            Self::CommitWouldLoseWholeBinaryState => write!(
                f,
                "commit() would drop pending whole-binary state; use commit_to_bytes()",
            ),
            Self::LiftedIsaMismatch { requested, lifted } => {
                write!(
                    f,
                    "asked for the {requested} section, but the lifted section is {lifted}"
                )
            }
            Self::MachoUnsupported(what) => write!(f, "not supported on Mach-O yet: {what}"),
            Self::NotAppended(address) => {
                write!(
                    f,
                    "{address:#x} isn't in the appended code (internal error)"
                )
            }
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
            Self::AppendMissingMachoImage => write!(
                f,
                "operation requires container.macho_image to be populated; \
                 linked Mach-O images carry it but relocatable objects do not",
            ),
            Self::AppendMissingPeImage => write!(
                f,
                "operation requires container.pe_image to be populated; \
                 linked PE images carry it but COFF objects do not",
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
                "add_initialiser(First/Last) requires the input to have a \
                 non-empty .init_array; use InitialiserPosition::Append to \
                 synthesise or extend one",
            ),
            Self::NoMatchingRelaDynEntry { init_array_vaddr } => write!(
                f,
                "add_initialiser: no R_AARCH64_RELATIVE entry in .rela.dyn \
                 targets the .init_array slot at vaddr 0x{init_array_vaddr:x}",
            ),
            Self::NoExistingRelaDyn => write!(
                f,
                "add_initialiser(Append) requires the input to have a \
                 .rela.dyn section; synthesising .rela.dyn from scratch \
                 is not yet supported",
            ),
            Self::NoMatchingRelDynEntry { init_array_vaddr } => write!(
                f,
                "add_initialiser: no R_ARM_RELATIVE entry in .rel.dyn \
                 targets the .init_array slot at vaddr 0x{init_array_vaddr:x}",
            ),
            Self::NoExistingRelDyn => write!(
                f,
                "add_initialiser(Append) requires the ELF32 input to have \
                 a .rel.dyn section; synthesising .rel.dyn from scratch \
                 is not yet supported",
            ),
            Self::InitialiserUnsupportedFormat(format) => write!(
                f,
                "add_initialiser does not support {format:?} inputs"
            ),
            Self::MalformedInitialiserSection(reason) => {
                write!(f, "malformed initialiser metadata: {reason}")
            }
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
            Self::RegionFull {
                requested,
                available,
            } => write!(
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
            Self::UnsupportedArchitecture {
                operation,
                architecture,
            } => write!(
                f,
                "{operation} doesn't support this instruction set on a {architecture:?} binary",
            ),
            Self::UnsupportedInstructionSet {
                operation,
                instruction_set,
            } => write!(
                f,
                "{operation} doesn't support instruction-set backend {instruction_set};                  appended-function retention currently supports only mcforge's built-in ISAs",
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

impl From<ContainerWriteError> for EditError {
    fn from(err: ContainerWriteError) -> Self {
        Self::ContainerWrite(err)
    }
}

impl std::error::Error for EditError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::DisassembleAarch64(e) => Some(e),
            Self::DisassembleThumb(e) => Some(e),
            Self::DisassembleArm(e) => Some(e),
            Self::DisassembleX86(e) => Some(e),
            Self::EncodeX86(e) => Some(e),
            Self::EncodeAarch64(e) => Some(e),
            Self::BuildAarch64(e) => Some(e),
            Self::BuildX86(e) => Some(e),
            Self::Plan(e) => Some(e),
            Self::Layout(e) => Some(e),
            Self::Emit(e) => Some(e),
            Self::ContainerWrite(e) => Some(e),
            Self::MalformedDynamicData(e) => Some(e),
            _ => None,
        }
    }
}

impl From<DisassembleError> for EditError {
    fn from(err: DisassembleError) -> Self {
        Self::DisassembleAarch64(err)
    }
}

impl From<crate::isa::armv7::sweep::ThumbDisassembleError> for EditError {
    fn from(err: crate::isa::armv7::sweep::ThumbDisassembleError) -> Self {
        Self::DisassembleThumb(err)
    }
}

impl From<crate::isa::armv7::arm::sweep::ArmDisassembleError> for EditError {
    fn from(err: crate::isa::armv7::arm::sweep::ArmDisassembleError) -> Self {
        Self::DisassembleArm(err)
    }
}

impl From<x86::DisassembleError> for EditError {
    fn from(err: x86::DisassembleError) -> Self {
        Self::DisassembleX86(err)
    }
}

impl From<crate::rewrite::x86::BuildError> for EditError {
    fn from(err: crate::rewrite::x86::BuildError) -> Self {
        Self::BuildX86(err)
    }
}

impl From<x86::EncodeError> for EditError {
    fn from(err: x86::EncodeError) -> Self {
        Self::EncodeX86(err)
    }
}

impl From<PlanError> for EditError {
    fn from(err: PlanError) -> Self {
        Self::Plan(err)
    }
}

impl From<LayoutError> for EditError {
    fn from(err: LayoutError) -> Self {
        Self::Layout(err)
    }
}

impl From<EmitError> for EditError {
    fn from(err: EmitError) -> Self {
        Self::Emit(err)
    }
}

impl From<EncodeError> for EditError {
    fn from(err: EncodeError) -> Self {
        Self::EncodeAarch64(err)
    }
}

impl From<crate::rewrite::aarch64::BuildError> for EditError {
    fn from(err: crate::rewrite::aarch64::BuildError) -> Self {
        Self::BuildAarch64(err)
    }
}
