//! Instruction set architecture support.
//!
//! Architecture modules own raw instruction encodings, operand schemas, and
//! encode/decode validation. Higher layers should depend on typed ISA results
//! rather than matching raw opcode tables directly.

pub mod aarch64;
pub mod armv7;
pub mod x86;

mod control_flow;
pub mod ir;
mod isa_trait;
pub use control_flow::{ControlFlow, InstructionInfo};
pub use isa_trait::{
    FusionRelocationInfo, Isa, IsaEncodeOutput, MacroEmitError, MacroEmittedRelocation, PcRelKind,
    PcRelOperandError, RewriteBackend, WidenedPcRelDataError,
};
