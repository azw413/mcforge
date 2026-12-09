//! The high-level editor: [`BinaryEditor`].
//!
//! The rewrite layer's primitives ([`RewritePlan`](crate::rewrite::plan::RewritePlan), [`lay_out`],
//! [`emit`], [`commit_to_container`]) compose into a deterministic
//! pipeline, but stitching them together by hand for routine edits
//! is a lot of ceremony. [`BinaryEditor`] wraps it, and adds the
//! whole-binary operations: appending functions and data, moving
//! functions, exports, initialisers and library dependencies.
//!
//! ```no_run
//! use mcforge::container::Container;
//! use mcforge::rewrite::{BinaryEditor, Target};
//!
//! let bytes = std::fs::read("libgreet.so")?;
//! let container = Container::from_bytes(&bytes)?;
//!
//! let mut editor = BinaryEditor::for_section(&container, ".text")?;
//! let printf = editor.binary.symbol_by_name("printf")?;
//! let text = editor.text.as_mut().unwrap().aarch64_mut().unwrap();
//! text.redirect_branch_at(0x1234, Target::Symbol(printf))?;
//!
//! std::fs::write("libgreet_rewritten.so", editor.commit_to_bytes()?)?;
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! Under the hood the editor lifts the named text section into a
//! [`RewritePlan`](crate::rewrite::plan::RewritePlan), records edit operations as the caller invokes
//! them, then on commit runs `lay_out` → `emit` → `commit_to_container`
//! and the format's writer ([`BinaryEditor::commit`] returns the
//! [`Container`]; [`BinaryEditor::commit_to_bytes`] the file).
//!
//! ## When to drop down to the lower-level API
//!
//! The editor is a convenience over the rewrite layer; it doesn't
//! hide anything. Use the underlying primitives directly when:
//!
//! - You need to edit multiple sections in the same container in
//!   one pass — the editor lifts one text section at a time.
//! - You need to inspect or mutate the [`RewritePlan`](crate::rewrite::plan::RewritePlan) in ways
//!   the editor doesn't expose. Get the plan via
//!   [`LiftedTextSection::plan_mut`] for direct access.
//! - You need to commit *without* a full
//!   `lay_out` + `emit` cycle (e.g., raw byte poking via
//!   [`Container::with_section_bytes`]).

use crate::container::{
    Architecture, Container, ContainerWriteError, SectionId, Symbol, SymbolId, SymbolKind,
};
use crate::isa::aarch64::{self, Aarch64Isa, DisassembleError, EncodeError};
use crate::isa::armv7::arm::ArmIsa;
use crate::isa::armv7::ThumbIsa;
use crate::isa::x86;
use crate::isa::Isa;
use crate::mc::{build_cfg, ControlFlowGraph};
use crate::rewrite::commit::commit_to_container;
use crate::rewrite::emit::{emit, EmitError};
use crate::rewrite::ir::{
    RewriteInstruction as RewriteInstructionGeneric, RewriteOp, RewriteOperand, Target,
};
use crate::rewrite::layout::{lay_out, lay_out_for_size, lay_out_scattered, LayoutError};
use crate::rewrite::plan::{EditError, RewritePlan as RewritePlanGeneric};
use crate::rewrite::EmitOutput;

mod error;
mod commit;
mod pe_x86;
mod lift;
mod symbols;
mod placement;
mod macho;
mod append;
mod exports;
mod initialisers;
mod dependencies;

pub use error::TextEditorError;
pub use initialisers::InitialiserPosition;
pub use pe_x86::{RelocateOptions, X86LiftedTextSection};
pub use placement::ScatterPlacement;
use commit::*;
use pe_x86::*;
use error::*;

// AArch64-typed alias for the editor methods that bake in
// aarch64-specific instruction templates (add_function_exported,
// add_initialiser, etc.). The generic
// `LiftedTextSection<I>` works for any ISA; this alias lives
// here so the aarch64-only code reads the same as before
// generification. `add_function` itself is generic
// (see [`BinaryState::add_function_generic`]) and the
// aarch64-typed `add_function` is a thin wrapper.
type RewriteInstruction = RewriteInstructionGeneric<Aarch64Isa>;
/// High-level editor for an ELF/Mach-O binary.
///
/// Composes two scopes:
///
/// - [`BinaryEditor::binary`] — whole-binary operations
///   (appending functions, registering dynamic exports,
///   declaring library dependencies, etc.). Available
///   without lifting any text section.
/// - [`BinaryEditor::text`] — section-scoped operations
///   (redirecting branches, replacing instructions, etc.).
///   Populated by calling [`Self::lift_text_section`].
///
/// The two scopes live in separate fields so callers can hold
/// `&mut` references to both simultaneously via destructuring:
///
/// ```no_run
/// # use mcforge::container::Container;
/// use mcforge::isa::aarch64::Aarch64Mnemonic;
/// use mcforge::rewrite::{BinaryEditor, RewriteInstruction, RewriteOperand, Target};
/// # let container = Container::from_bytes(&std::fs::read("libgreet.so")?)?;
/// # let body: Vec<RewriteInstruction> = Vec::new();
/// let mut editor = BinaryEditor::new(&container)?;
/// editor.lift_text_section(".text")?;
///
/// let BinaryEditor { binary, text, .. } = &mut editor;
/// let text = text.as_mut().unwrap().aarch64_mut().unwrap();
///
/// let new_fn = binary.add_function("foo", body)?;
/// let addr = binary.function_address("greet_double").unwrap();
/// text.replace_instruction_at(addr, RewriteInstruction {
///     mnemonic: Aarch64Mnemonic::B,
///     operands: vec![RewriteOperand::Branch(Target::Symbol(new_fn))],
///     original_address: Some(addr),
///     source_size: None,
///     layout_size: None,
/// })?;
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
///
/// `commit_to_bytes` consumes both scopes and runs the writer
/// pipeline, producing a runnable byte stream.
#[derive(Debug, Clone)]
pub struct BinaryEditor {
    /// Whole-binary editing state. Always present.
    pub binary: BinaryState,
    /// The currently-lifted text section, if any. Populated
    /// by [`Self::lift_text_section`]. Section-scoped methods
    /// (e.g. `replace_instruction_at`) live on
    /// [`LiftedTextSection`] (now generic over `Isa`); the
    /// variant enum [`LiftedTextSectionAny`] wraps whichever
    /// ISA was lifted. Use the helpers
    /// `text.as_ref()?.aarch64()` etc. to reach the per-ISA
    /// view.
    pub text: Option<LiftedTextSectionAny>,
}

/// Backwards-compatible alias for the old name. New code
/// should use [`BinaryEditor`].
#[deprecated(
    since = "0.1.0",
    note = "renamed to BinaryEditor; use BinaryEditor::new(&container) or \
            BinaryEditor::for_section(&container, name) (the old constructor) \
            instead",
)]
pub type TextEditor = BinaryEditor;
/// Whole-binary editing state.
///
/// Holds the working copy of the [`Container`] plus the
/// queues / overrides accumulated by editor methods (appended
/// functions, dynamic-tag updates, etc.). Every method here
/// operates without needing a lifted text section.
#[derive(Debug, Clone)]
pub struct BinaryState {
    /// The container being edited. Mutated as functions are added
    /// (their symbols land in `container.symbols`); the existing
    /// section table and bytes stay otherwise unchanged until
    /// [`BinaryEditor::commit`] runs the layout pipeline.
    container: Container,
    /// Functions added via [`Self::add_function`]. Each entry is
    /// already laid out and emitted at its assigned virtual
    /// address; commit only needs to concatenate and append.
    /// `None` until the first add_function call so containers that
    /// only do in-place edits keep going through the cheaper
    /// in-place writer path.
    appended: Option<AppendedFunctionsState>,
    /// Runtime-WRITABLE appended data ([`Self::add_writable_data`]),
    /// emitted at commit as a separate `PF_R | PF_W` PT_LOAD at its own
    /// vaddr (picked BELOW the code append region so buffer addresses
    /// are stable before any referencing function is appended). `None`
    /// until the first `add_writable_data` call.
    appended_writable: Option<WritableState>,
    /// Whole-section byte overrides queued by editor methods
    /// (e.g. [`Self::add_initialiser`] queues a rewritten
    /// `.rela.dyn`). Applied at commit time on the
    /// appended-segment writer path. Keyed by section index;
    /// later entries supersede earlier ones for the same
    /// section.
    section_overrides: Vec<(usize, Vec<u8>)>,
    /// New `.init_array` slots that should land in the appended
    /// segment with matching new `R_AARCH64_RELATIVE` entries
    /// in a rebuilt `.rela.dyn`. Populated by
    /// [`Self::add_initialiser`] with
    /// [`InitialiserPosition::Append`]. Resolved at commit
    /// time alongside (or instead of) the dynsym-export rebuild.
    pending_appended_init_slots: Vec<u64>,
    /// Library names queued by [`Self::add_library_dependency`].
    /// At commit time each name is appended to `.dynstr` and a
    /// new `DT_NEEDED` tag is inserted into `.dynamic` pointing
    /// at the new dynstr offset. The new `.dynstr` lives in the
    /// appended segment (via the same machinery the export path
    /// uses).
    pending_library_deps: Vec<String>,
    /// When true, the Mach-O writer's intra-`__TEXT`
    /// placement strategy is bypassed and the
    /// appended-segment fallback is used instead. Set by
    /// methods that require an `__APPENDED` segment for
    /// their format-specific bookkeeping
    /// (`add_function_exported` needs `__LINKEDIT` shifting
    /// for the rebuilt symtab/trie; `add_library_dependency`
    /// just needs the segment writer's path active).
    force_segment_placement: bool,
    /// When true, any operation that would require creating
    /// a new segment fails immediately with
    /// [`TextEditorError::WouldCreateNewSegment`]. Set by
    /// callers via [`Self::prohibit_new_segments`] to enforce
    /// iOS / App Store compatibility (which rejects dylibs
    /// with multiple R-X segments). Affects Mach-O only —
    /// for ELF, where appended PT_LOAD is the standard
    /// pattern, the flag is silently ignored.
    no_new_segments: bool,
    /// Caller-staged absolute-file-offset byte overrides
    /// passed to the Mach-O writer verbatim. Used by
    /// [`Self::commit_chained_fixups`] (and similar future
    /// methods) to splice a freshly-serialised blob into the
    /// output at a known file offset without going through the
    /// neutral container model — there's no Container concept
    /// for "the LC_DYLD_CHAINED_FIXUPS blob," so this is the
    /// least-invasive way to land it.
    macho_raw_byte_overrides: Vec<(u64, Vec<u8>)>,
    /// The active text-space reservation, if any. Established by
    /// [`Self::reserve_text_region`] and consumed by the region-scoped
    /// placement methods (`add_function_in` / `add_data_in` /
    /// `add_raw_code_in`). The [`space::Region`] is the bump allocator
    /// whose cursor stays in lockstep with the shared `appended`
    /// buffer's length, so the two never disagree about where the next
    /// item lands. `None` until the first reservation; a single region
    /// is supported per edit in this increment.
    reserved_text_region: Option<(RegionId, crate::rewrite::space::Region)>,
    /// When a reservation needed more room than free space offered and
    /// the policy was [`crate::rewrite::space::Exhaustion::Grow`], the
    /// uniform-shift growth geometry `(growth_point, delta)`. Commit
    /// routes to [`Self::build_grown_macho`] when this is set.
    pending_text_grow: Option<(u64, u64)>,
    /// Names given to the appended segments/sections. Random per editor
    /// unless set via [`Self::set_appended_section_names`].
    appended_names: AppendedSectionNames,
}
pub use crate::container::AppendedSectionNames;
/// Opaque handle to a reserved text-space region. Passed back to the
/// region-scoped placement methods. `Copy` so it composes with the
/// `binary`/`text` borrow split the way `SymbolId`/`SectionId` do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RegionId(pub u32);
/// The result of a successful [`BinaryState::reserve_text_region`]: a
/// contiguous R-X span you can carve functions/data out of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reservation {
    /// Handle to pass to `add_function_in` / `add_data_in` /
    /// `add_raw_code_in` / `next_address_in`.
    pub region: RegionId,
    /// Virtual address of the span start. Stable for the life of the
    /// reservation (provided front/load-command edits were settled
    /// first — see [`TextEditorError::ReserveNeedsFrontEditsFirst`]).
    pub base_address: u64,
    /// File offset of the span start.
    pub base_file_offset: u64,
    /// Total bytes reserved (`min_bytes + headroom`).
    pub capacity: u64,
    /// What free space fulfilled the reservation, and how much of each.
    /// A single contiguous run today, so one entry — but shaped as a
    /// list so scattered fulfilment can report multiple sources later.
    pub sources: Vec<(crate::rewrite::space::SpaceSource, u64)>,
}
/// A text section lifted into editable IR form.
///
/// Created by [`BinaryEditor::lift_text_section`]; modified by
/// section-scoped methods (`redirect_branch_at`,
/// `replace_instruction_at`, etc.). Lives in
/// [`BinaryEditor::text`] so the parent editor can hold `&mut`
/// references to both scopes via destructuring.
#[derive(Debug, Clone)]
pub struct LiftedTextSection<I: Isa> {
    /// Section id we're rewriting.
    section_id: SectionId,
    /// Base address the section loads at.
    base_address: u64,
    /// Decoded instructions for the section (cached so subsequent
    /// edit operations don't re-disassemble).
    instructions: Vec<I::DecodedInstruction>,
    /// CFG built from the instructions; lift consumes both.
    cfg: ControlFlowGraph,
    /// The mutable plan. Edit primitives delegate to this.
    plan: RewritePlanGeneric<I>,
    /// Raw byte overlays applied to the emitted section after layout/emit, keyed
    /// by virtual address. Used to drop pre-assembled, position-independent code
    /// or data into freed regions ("holes") of the section without routing it
    /// through the per-instruction plan.
    overlays: Vec<(u64, Vec<u8>)>,
}
/// Variant wrapper holding a lifted section for any supported
/// ISA. `BinaryEditor::text` holds an `Option` of this, so the
/// editor can dispatch on the container's architecture without
/// the rest of `BinaryEditor` becoming generic.
///
/// Callers that know which ISA they're rewriting downcast via
/// [`Self::aarch64_mut`] / [`Self::thumb_mut`] / [`Self::arm_mut`]
/// to reach the per-ISA section-scoped methods (the rewriter's
/// aarch64-specific helpers like `add_function` /
/// `add_initialiser` live on `BinaryState` and operate on the
/// AArch64 path regardless).
#[derive(Debug, Clone)]
pub enum LiftedTextSectionAny {
    /// An AArch64 section.
    Aarch64(LiftedTextSection<Aarch64Isa>),
    /// A Thumb (T32) section.
    Thumb(LiftedTextSection<ThumbIsa>),
    /// An ARM-mode (A32) section.
    Arm(LiftedTextSection<ArmIsa>),
    /// An x86 / x86-64 section.
    X86(X86LiftedTextSection),
}
impl LiftedTextSectionAny {
    /// AArch64-typed view. `None` if the lifted section is a
    /// different ISA.
    pub fn aarch64(&self) -> Option<&LiftedTextSection<Aarch64Isa>> {
        match self {
            Self::Aarch64(s) => Some(s),
            _ => None,
        }
    }

    /// AArch64-typed view, mutably. `None` for a different ISA.
    pub fn aarch64_mut(&mut self) -> Option<&mut LiftedTextSection<Aarch64Isa>> {
        match self {
            Self::Aarch64(s) => Some(s),
            _ => None,
        }
    }

    /// Thumb-typed view. `None` for a different ISA.
    pub fn thumb(&self) -> Option<&LiftedTextSection<ThumbIsa>> {
        match self {
            Self::Thumb(s) => Some(s),
            _ => None,
        }
    }

    /// Thumb-typed view, mutably. `None` for a different ISA.
    pub fn thumb_mut(&mut self) -> Option<&mut LiftedTextSection<ThumbIsa>> {
        match self {
            Self::Thumb(s) => Some(s),
            _ => None,
        }
    }

    /// ARM-mode-typed view. `None` for a different ISA.
    pub fn arm(&self) -> Option<&LiftedTextSection<ArmIsa>> {
        match self {
            Self::Arm(s) => Some(s),
            _ => None,
        }
    }

    /// ARM-mode-typed view, mutably. `None` for a different ISA.
    pub fn arm_mut(&mut self) -> Option<&mut LiftedTextSection<ArmIsa>> {
        match self {
            Self::Arm(s) => Some(s),
            _ => None,
        }
    }

    /// x86 / x86_64-typed view. `None` if the lifted section is a
    /// different ISA.
    pub fn x86(&self) -> Option<&X86LiftedTextSection> {
        match self {
            Self::X86(s) => Some(s),
            _ => None,
        }
    }

    /// x86-typed view, mutably. `None` for a different ISA.
    pub fn x86_mut(&mut self) -> Option<&mut X86LiftedTextSection> {
        match self {
            Self::X86(s) => Some(s),
            _ => None,
        }
    }

    /// ISA-agnostic accessors. Useful for read-only consumers
    /// that just need the section id or base address (e.g. the
    /// commit pipeline) without caring which ISA the section
    /// was lifted as.
    pub fn section_id(&self) -> SectionId {
        match self {
            Self::Aarch64(s) => s.section_id,
            Self::Thumb(s) => s.section_id,
            Self::Arm(s) => s.section_id,
            Self::X86(s) => s.section_id,
        }
    }

    /// Address of the lifted section's first byte.
    pub fn base_address(&self) -> u64 {
        match self {
            Self::Aarch64(s) => s.base_address,
            Self::Thumb(s) => s.base_address,
            Self::Arm(s) => s.base_address,
            Self::X86(s) => s.base_address,
        }
    }

    /// ISA-agnostic raw byte overlay at virtual address `va`, applied to the
    /// committed section. For the fixed-width ISAs this is an *overlay* on top of
    /// the re-laid-out section; for x86 it's a *byte-patch* on top of the verbatim
    /// section (same `(va, bytes)` model under both, applied at commit). The
    /// hole-placement helpers use this to drop position-independent code/data into
    /// freed `.text` regions without caring which ISA the section is.
    pub fn overlay_bytes(&mut self, va: u64, bytes: Vec<u8>) {
        match self {
            Self::Aarch64(s) => s.overlay_bytes(va, bytes),
            Self::Thumb(s) => s.overlay_bytes(va, bytes),
            Self::Arm(s) => s.overlay_bytes(va, bytes),
            Self::X86(s) => s.patches.push((va, bytes)),
        }
    }
}

// Back-compat aliases. Methods on the aarch64 variant — which
// most existing code calls — now live on
// `LiftedTextSection<Aarch64Isa>`. Callers using the old
// `editor.text.as_mut().unwrap().replace_instruction_at(...)`
// shape get a deref-style helper via
// [`LiftedTextSectionAny::aarch64_mut`].
//
// `BinaryEditor::text` stores [`LiftedTextSectionAny`]; the
// aarch64 short-form is at [`BinaryEditor::aarch64_text_mut`].
/// An appended [`RewritePlan`](crate::rewrite::RewritePlan) with its source
/// [`Isa`] erased, so the heterogeneous `add_function*` paths can all retain
/// their plan in one `Vec`. Mirrors the "generic `I` → erased enum" mechanism
/// [`LiftedTextSectionAny`] uses for lifted sections: a variant per concrete
/// ISA, each holding the ISA-typed value. The commit-time re-emit pass
/// ([`AppendedFunctionsState::rebase`]) matches on the variant to recover the
/// concrete `I` for `lay_out::<I>` / `emit::<I>`.
#[derive(Debug, Clone)]
enum RetainedPlanAny {
    Aarch64(RewritePlanGeneric<Aarch64Isa>),
    Thumb(RewritePlanGeneric<ThumbIsa>),
    Arm(RewritePlanGeneric<ArmIsa>),
    X86(RewritePlanGeneric<crate::isa::x86::X86Isa>),
}
/// Erases a generic `RewritePlan<I>` into [`RetainedPlanAny`] from a context
/// that only knows `I: Isa` (e.g. `add_function_generic::<I>`), so the retained
/// plan can live in the heterogeneous `RetainedAppend` vec. Solves the same
/// "generic `I` → erased enum" problem `LiftedTextSectionAny` solves at its
/// construction sites — but here `I` is a type parameter, not a matched
/// concrete type, so we recover the concrete ISA by `Any`-downcasting (every
/// `Isa` is `'static`, so this is a `TypeId` check). Panics only if a new ISA
/// is added without a matching arm here, which is caught immediately by the
/// `add_function*` tests.
fn wrap_retained_plan<I: Isa>(plan: RewritePlanGeneric<I>) -> RetainedPlanAny {
    use std::any::Any;
    // `Option<RewritePlan<I>>` lets us `take` the concrete value out of the
    // `&mut dyn Any` once a downcast matches, without cloning or transmuting.
    let mut held: Option<RewritePlanGeneric<I>> = Some(plan);
    let any: &mut dyn Any = &mut held;
    if let Some(p) = any.downcast_mut::<Option<RewritePlanGeneric<Aarch64Isa>>>() {
        return RetainedPlanAny::Aarch64(p.take().expect("plan present"));
    }
    if let Some(p) = any.downcast_mut::<Option<RewritePlanGeneric<ThumbIsa>>>() {
        return RetainedPlanAny::Thumb(p.take().expect("plan present"));
    }
    if let Some(p) = any.downcast_mut::<Option<RewritePlanGeneric<ArmIsa>>>() {
        return RetainedPlanAny::Arm(p.take().expect("plan present"));
    }
    if let Some(p) =
        any.downcast_mut::<Option<RewritePlanGeneric<crate::isa::x86::X86Isa>>>()
    {
        return RetainedPlanAny::X86(p.take().expect("plan present"));
    }
    unreachable!("RetainedPlanAny has no variant for this Isa — add one");
}
/// One appended item retained so the Mach-O commit fallback can re-emit it at a
/// fresh segment base when the optimistic intra-`__TEXT` base doesn't fit. The
/// emitted bytes can't simply be shifted — `adrp`/page-relative and
/// cross-symbol references are absolute — so functions are re-laid-out and
/// re-emitted at the new base. Raw data is base-independent and copied verbatim.
#[derive(Debug, Clone)]
enum RetainedAppend {
    /// A function appended via `add_function*`: re-emittable at any base by
    /// `lay_out` + `emit` of `plan` at `base + offset`.
    Function {
        name: String,
        offset: u64,
        plan: RetainedPlanAny,
    },
    /// Raw appended data ([`BinaryState::add_data`]): base-independent bytes
    /// copied verbatim at `offset`. The bytes don't move relative to the base,
    /// but the blob's *symbol* address does — appended functions reference it by
    /// `adrp`/`add` against `Target::Symbol(name)`, which resolves to the symbol
    /// address — so `name` is retained to rebase that symbol with the segment.
    Data {
        name: String,
        offset: u64,
        bytes: Vec<u8>,
    },
}
/// Cumulative state for functions appended via
/// [`TextEditor::add_function`]. Lives behind an `Option` on the
/// editor so callers who never add functions stay on the cheaper
/// in-place commit path.
#[derive(Debug, Clone)]
struct AppendedFunctionsState {
    /// Virtual address of the new segment's first byte. Picked at
    /// the first add_function call by walking the input's PT_LOAD
    /// extents.
    segment_vaddr: u64,
    /// Concatenated bytes of every appended function in addition
    /// order. The function at `segment_vaddr + offset` lives at
    /// `bytes[offset..offset+len]`.
    bytes: Vec<u8>,
    /// Functions registered with the dynamic linker via
    /// [`TextEditor::add_function_exported`]. At commit time the
    /// writer extends `.dynsym` / `.dynstr` / `.gnu.version` and
    /// regenerates `.gnu.hash` to expose these for dlopen/dlsym.
    /// Empty when callers only use the unexported `add_function`.
    exports: Vec<ExportedSymbol>,
    /// Per-item re-emit information, in addition order, used by the
    /// Mach-O commit fallback ([`Self::rebase`]) when the optimistic
    /// intra-`__TEXT` base doesn't fit and the payload must be
    /// re-emitted at a fresh segment base. Each entry records its
    /// 0-based `offset` into `bytes` so the rebased buffer can be
    /// reconstructed (including alignment padding) from offsets
    /// alone. Empty until the first `add_function` / `add_data`.
    items: Vec<RetainedAppend>,
    /// PE only: base relocations for absolute addresses inside the
    /// appended bytes (e.g. a moved function's `movabs` of a global),
    /// passed to the PE writer at commit.
    pe_base_relocs: Vec<crate::container::PeBaseReloc>,
    /// PE x64 only: exception-table entries for appended code (moved
    /// functions sharing their original unwind information).
    pe_runtime_functions: Vec<crate::container::PeRuntimeFunction>,
}
impl AppendedFunctionsState {
    /// Re-emit every appended function at `new_base` (the Mach-O fallback when
    /// the optimistic intra-`__TEXT` base baked into the emitted bytes doesn't
    /// fit a `__TEXT` free region). The bytes can't simply be shifted —
    /// `adrp`/page-relative and cross-symbol references are absolute — so each
    /// function is re-laid-out + re-emitted at `new_base + offset`.
    ///
    /// Operates on `container`: it updates each appended symbol's address there
    /// (so the *caller* must pass the very container whose symbols / `macho_image`
    /// the writer consumes) and uses it as the emit context so cross-function
    /// references resolve to the rebased addresses. Updates
    /// `self.segment_vaddr` / `self.bytes` and returns the rebuilt concatenated
    /// bytes (which equal the new `self.bytes`).
    fn rebase(
        &mut self,
        new_base: u64,
        container: &mut Container,
    ) -> Result<Vec<u8>, TextEditorError> {
        let old_base = self.segment_vaddr;

        // Phase 1: move every appended symbol — functions AND data blobs — to its
        // rebased address FIRST, so references emitted in phase 2 resolve to the
        // new addresses (not the stale intra-`__TEXT` ones). This must include
        // data: appended functions reach an `add_data` blob (e.g. a VM's bytecode)
        // by `adrp`/`add` against its `Target::Symbol`, which folds to the symbol
        // address at emit — a stale data symbol sends that load to the old page.
        // Match by name *and* old address (`old_base + offset`) so we never
        // disturb an unrelated homonym elsewhere in the symbol table.
        for item in &self.items {
            let (name, offset) = match item {
                RetainedAppend::Function { name, offset, .. } => (name, *offset),
                RetainedAppend::Data { name, offset, .. } => (name, *offset),
            };
            let old_addr = old_base + offset;
            let new_addr = new_base + offset;
            if let Some(sym) = container
                .symbols
                .iter_mut()
                .find(|s| s.name == *name && s.address == old_addr)
            {
                sym.address = new_addr;
            }
        }

        // Phase 2: rebuild the concatenated buffer at `new_base`. Functions are
        // re-laid-out + re-emitted at their rebased vaddr; data is copied
        // verbatim. Inter-item alignment padding is reconstructed implicitly
        // from each item's recorded offset (the buffer is zero-filled to the
        // offset before each item is written).
        let mut bytes = vec![0u8; self.bytes.len()];
        for item in &self.items {
            match item {
                RetainedAppend::Function { offset, plan, .. } => {
                    let vaddr = new_base + offset;
                    let emitted = match plan {
                        RetainedPlanAny::Aarch64(p) => {
                            let layout = lay_out::<Aarch64Isa>(p, vaddr, Some(container))?;
                            emit::<Aarch64Isa>(p, &layout, Some(container))?
                        }
                        RetainedPlanAny::Thumb(p) => {
                            let layout = lay_out::<ThumbIsa>(p, vaddr, Some(container))?;
                            emit::<ThumbIsa>(p, &layout, Some(container))?
                        }
                        RetainedPlanAny::Arm(p) => {
                            let layout = lay_out::<ArmIsa>(p, vaddr, Some(container))?;
                            emit::<ArmIsa>(p, &layout, Some(container))?
                        }
                        RetainedPlanAny::X86(p) => {
                            let layout =
                                lay_out::<crate::isa::x86::X86Isa>(p, vaddr, Some(container))?;
                            emit::<crate::isa::x86::X86Isa>(p, &layout, Some(container))?
                        }
                    };
                    // Same invariant as the append path: a re-emitted body that
                    // still carries relocations references something we cannot
                    // place — fail loudly rather than ship a wrong jump.
                    if !emitted.relocations.is_empty() {
                        return Err(TextEditorError::AppendNeedsUnsupportedRelocation {
                            name: match item {
                                RetainedAppend::Function { name, .. } => name.clone(),
                                RetainedAppend::Data { .. } => String::new(),
                            },
                            count: emitted.relocations.len(),
                        });
                    }
                    let start = *offset as usize;
                    let end = start + emitted.bytes.len();
                    if end > bytes.len() {
                        bytes.resize(end, 0);
                    }
                    bytes[start..end].copy_from_slice(&emitted.bytes);
                }
                RetainedAppend::Data { offset, bytes: data, .. } => {
                    let start = *offset as usize;
                    let end = start + data.len();
                    if end > bytes.len() {
                        bytes.resize(end, 0);
                    }
                    bytes[start..end].copy_from_slice(data);
                }
            }
        }

        self.segment_vaddr = new_base;
        self.bytes = bytes.clone();
        Ok(bytes)
    }
}
/// Accumulated runtime-writable appended data (see
/// [`BinaryState::add_writable_data`]). Concatenated in addition order
/// at `segment_vaddr`; emitted as a separate R+W PT_LOAD at commit.
#[derive(Debug, Clone)]
struct WritableState {
    segment_vaddr: u64,
    bytes: Vec<u8>,
}
/// One symbol slated for promotion to a dynsym export at commit
/// time. Created by [`TextEditor::add_function_exported`].
#[derive(Debug, Clone)]
struct ExportedSymbol {
    /// Symbol id in the container's static `.symtab`. Reserved
    /// for future cross-checks (e.g., refusing duplicate exports
    /// of the same id); current commit path resolves by name and
    /// vaddr only.
    #[allow(dead_code)]
    symbol_id: SymbolId,
    /// Public name to write into `.dynstr`. Same string as the
    /// symbol's static name today.
    name: String,
    /// Virtual address (assigned when add_function laid the
    /// body out).
    vaddr: u64,
    /// Function size in bytes.
    size: u64,
}
