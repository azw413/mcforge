//! Symbolic, relocation-aware code rewriting.
//!
//! The rewrite layer turns a decoded code region into an editable IR whose
//! branch operands are *symbolic*: instead of pointing at a hard-coded
//! address, each PC-relative target carries a [`Target`] — a reference to
//! a basic block, an extern symbol, a constant pool entry, or a literal
//! address. This is what lets the layout pass freely insert, delete, and
//! grow code without invalidating displacements.
//!
//! ## Pipeline
//!
//! ```text
//!   bytes ──► sweep ──► instructions ──► CFG
//!                                         │
//!                                         ▼
//!                                  RewritePlan::lift
//!                                         │
//!                                         ▼  edit operations
//!                                  (mutate operands, blocks, terminators)
//!                                         │
//!                                         ▼
//!                                    lay_out(plan, base)
//!                                         │
//!                                         ▼
//!                                    emit(plan, layout) ──► bytes
//! ```
//!
//! ## Status
//!
//! - In-place patches (no shifting), single-block edits, and inserts that
//!   trigger conditional-branch widening: implemented and tested.
//! - Out-of-range unconditional branches (>128 MiB) and branch islands are not
//!   yet implemented; layout returns [`LayoutError::DisplacementTooLarge`]
//!   in those cases.
//! - Symbol targets are resolved against the container's symbols at layout
//!   and emit time. Inline data is represented by [`RewriteOp::Data`];
//!   [`Target::Constant`] operands resolve to the layout address of their
//!   matching data op. Data bytes are copied verbatim and alignment padding
//!   is the caller's responsibility.

mod aarch64_build;
pub(crate) mod commit;
pub(crate) mod data;
pub(crate) mod editor;
pub(crate) mod emit;
pub(crate) mod ir;
pub(crate) mod layout;
pub(crate) mod plan;
pub(crate) mod space;
mod x86_build;

pub use crate::isa::RewriteBackend;
pub use commit::commit_to_container;
pub use data::{
    commit_to_data_container, emit_data_section, DataEditError, DataEmitOutput, DataItem, DataLift,
    DataLiftError, DataPayload, DataSection,
};
pub use editor::{
    AppendedSectionNames, BinaryEditor, BinaryState, EditError, InitialiserPosition, LiftMode,
    LiftOptions, LiftReport, LiftedIsa, LiftedTextSection, LiftedTextSectionAny, RegionId,
    RelocateOptions, Reservation, ScatterPlacement, X86LiftedTextSection,
};
pub use emit::{emit, EmitError, EmitOutput, EmittedRelocation};
pub use ir::{
    ConstantId, DataOp, MacroOp, RewriteBlock, RewriteInstruction, RewriteOp, RewriteOperand,
    SymbolId, Target,
};
pub use plan::RewritePlan;

/// Per-instruction-set shorthands for the generic rewrite types.
///
/// The types in [`crate::rewrite`] are generic over the instruction set
/// ([`crate::isa::Isa`]). Each of these modules fixes the parameter, so
/// `rewrite::aarch64::RewriteInstruction` is
/// `rewrite::RewriteInstruction<Aarch64Isa>`.
macro_rules! isa_aliases {
    ($(#[$doc:meta])* $module:ident, $isa:ty, $isa_name:literal $(; $($extra:item)*)?) => {
        $(#[$doc])*
        pub mod $module {
            $($($extra)*)?
            #[doc = concat!("[`RewriteInstruction`](super::RewriteInstruction) for ", $isa_name, ".")]
            pub type RewriteInstruction = super::ir::RewriteInstruction<$isa>;
            #[doc = concat!("[`RewriteOperand`](super::RewriteOperand) for ", $isa_name, ".")]
            pub type RewriteOperand = super::ir::RewriteOperand<$isa>;
            #[doc = concat!("[`RewriteOp`](super::RewriteOp) for ", $isa_name, ".")]
            pub type RewriteOp = super::ir::RewriteOp<$isa>;
            #[doc = concat!("[`RewriteBlock`](super::RewriteBlock) for ", $isa_name, ".")]
            pub type RewriteBlock = super::ir::RewriteBlock<$isa>;
            #[doc = concat!("[`RewritePlan`] for ", $isa_name, ".")]
            pub type RewritePlan = super::plan::RewritePlan<$isa>;
            #[doc = concat!("[`MacroOp`](super::MacroOp) for ", $isa_name, ".")]
            pub type MacroOp = super::ir::MacroOp<$isa>;
            #[doc = concat!("The macro kinds ", $isa_name, " fuses instruction pairs into.")]
            pub type MacroKind = <$isa as crate::isa::Isa>::MacroKind;
            #[doc = concat!("[`LiftedTextSection`](super::LiftedTextSection) for ", $isa_name, ".")]
            pub type LiftedTextSection = super::editor::LiftedTextSection<$isa>;
        }
    };
}

isa_aliases!(
    /// The rewrite types for AArch64, and helpers for building instructions:
    /// see [`b`](aarch64::b), [`load_address`](aarch64::load_address) and
    /// [`words`](aarch64::words).
    aarch64, crate::isa::aarch64::Aarch64Isa, "AArch64";
    pub use super::aarch64_build::*;
);
isa_aliases!(
    /// The rewrite types for ARMv7 in ARM (A32) mode.
    arm,
    crate::isa::armv7::arm::ArmIsa,
    "ARMv7 ARM mode"
);
isa_aliases!(
    /// The rewrite types for ARMv7 in Thumb (T32) mode.
    thumb,
    crate::isa::armv7::ThumbIsa,
    "ARMv7 Thumb mode"
);
isa_aliases!(
    /// The rewrite types for x86-64, and helpers for building instructions
    /// without naming `iced-x86` types: see [`bytes`](x86::bytes),
    /// [`jmp`](x86::jmp), [`call`](x86::call), [`jcc`](x86::jcc) and
    /// [`lea_rip`](x86::lea_rip).
    x86, crate::isa::x86::X86Isa, "x86-64";
    pub use super::x86_build::*;
);

pub use layout::{
    lay_out, lay_out_for_size, lay_out_scattered, EmitStrategy, InstructionLayout, Layout,
    LayoutError,
};
pub use plan::PlanError;
pub use space::{
    plan_reservation, Carve, CarveError, Exhaustion, FreeExtent, PlannedReservation, Region,
    ReserveError, ReserveRequest, SpaceSource,
};

pub use crate::mc::ControlFlowGraph;
