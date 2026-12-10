//! x86 / x86_64 instruction support, backed by the `iced-x86`
//! decoder/encoder.
//!
//! Unlike the AArch64 and ARMv7 modules — which carry hand-imported
//! opcode tables — the x86 layer delegates the heavy lifting (variable-
//! length decode, operand extraction, re-encoding) to `iced-x86`. This
//! module's job is to wrap iced's types in the crate's neutral
//! abstractions:
//!
//! - [`X86DecodedInstruction`] implements the client-facing
//!   [`DecodedInstructionView`](crate::mc::DecodedInstructionView): mnemonic,
//!   exact input bytes, first-immediate extraction, explicit-register
//!   projection, and Intel rendering are available without consumers naming
//!   or depending on iced.
//!   It also implements [`InstructionInfo`](crate::isa::InstructionInfo) so the
//!   architecture-neutral CFG builder works unchanged.
//! - [`sweep::disassemble_bytes`] is the linear-sweep entry point that
//!   mirrors `aarch64::disassemble_bytes` / `armv7::…::disassemble_bytes`.
//!
//! Both 64-bit (x86-64) and 32-bit (i386) code are supported; the decode
//! width is selected by [`Bitness`], derived from the container's
//! [`Architecture`] via
//! [`bitness_for_architecture`].
//!
//! Beyond decoding, [`X86DecodedInstruction`] carries a first-class analysis
//! API for register/flag effects and VM-style instruction-shape matchers.
//! Those matcher support types are organised under [`analysis`] rather than
//! being presented as basic disassembler primitives.
//!
//! The encode path and the [`Isa`](crate::isa::Isa) implementation plug x86
//! into the rewrite pipeline. Neither decoding nor building code exposes
//! iced: decoded instructions keep their iced representation private, the
//! rewrite-facing types are mcforge-owned ([`X86Mnemonic`], [`Gpr`],
//! [`SynthesizedInstruction`]), and `rewrite::x86` provides the instruction
//! builders. Code that genuinely needs iced opts in through the unstable
//! [`iced`] module, which also re-exports the matching `iced_x86` crate.

pub mod analysis;
pub mod control_flow;
mod encode;
pub mod iced;
pub mod isa_impl;
pub mod jump_table;
pub mod sweep;
mod synth;
mod types;

pub use encode::EncodeError;
pub(crate) use encode::{assemble, encode_instruction};
pub use isa_impl::X86Isa;
pub(crate) use sweep::project_operands;
pub use sweep::{disassemble_bytes, Bitness, DisassembleError, X86DecodedInstruction, X86Operand};
pub use synth::X86Frame;
pub use types::{Gpr, SynthesizedInstruction, X86Mnemonic};

use crate::container::Architecture;

/// Map a container architecture onto the x86 decode width. Returns
/// `None` for non-x86 architectures.
pub fn bitness_for_architecture(architecture: Architecture) -> Option<Bitness> {
    match architecture {
        Architecture::X86_64 => Some(Bitness::Bits64),
        Architecture::X86 => Some(Bitness::Bits32),
        _ => None,
    }
}
