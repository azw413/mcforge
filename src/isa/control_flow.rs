//! Compatibility re-exports for the machine-code control-flow model.
//!
//! The definitions live in [`crate::mc`], the architecture-neutral interface
//! layer implemented by ISA backends. They remain visible through `isa` for
//! existing internal and external imports.

pub use crate::mc::{ControlFlow, InstructionInfo};
