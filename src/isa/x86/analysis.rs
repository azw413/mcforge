//! x86 instruction-analysis projection types.
//!
//! [`super::sweep`] contains both the decoder and a large collection of
//! matcher methods used by VM-style consumers: register/flag effects,
//! arithmetic/memory shape recognition, atomics, SSE projections, and branch
//! classification. Those matchers are a first-class supported API, but they
//! are distinct from basic disassembly. This module is the stable import path
//! for their supporting types, so consumers do not have to treat every matcher
//! type as part of the decoder surface.
//!
//! The methods themselves remain inherent methods on
//! [`X86DecodedInstruction`](super::X86DecodedInstruction). They are
//! re-exported here only as types; no direct `iced-x86` dependency is needed
//! for consumers that use the projections.

pub use super::sweep::{
    flag_bits, AluOp, CarryOp, IncDec, MemOperand, ShiftOp, UnaryOp, Width, X86RegUse, X86RrOp,
};
