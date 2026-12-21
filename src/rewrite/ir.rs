//! Rewrite-facing re-exports of the symbolic machine-instruction IR.
//!
//! The types are defined in [`crate::isa::ir`] because they are parameterised
//! directly by ISA associated types. This crate-private module keeps the
//! rewrite layer's internal `ir::*` paths, and `rewrite` re-exports the types
//! publicly. The dependency direction is explicit: rewrite consumes ISA-level
//! IR; ISA does not import the rewrite layer to name these types.

pub use crate::container::SymbolId;
pub use crate::isa::ir::{
    ConstantId, DataOp, MacroOp, RewriteBlock, RewriteInstruction, RewriteOp, RewriteOperand,
    Target,
};
