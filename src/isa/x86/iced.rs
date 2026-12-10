//! Unstable expert access to the underlying `iced-x86` representation.
//!
//! The normal API needs no iced types: inspect decoded instructions through
//! [`crate::mc::DecodedInstructionView`] and the inherent analysis methods on
//! [`X86DecodedInstruction`], and build code with the `rewrite::x86` helpers
//! ([`crate::rewrite::x86::bytes`], `jmp`, `call`, `lea_rip`, ...). This module
//! is the escape hatch for code that genuinely needs iced's full model:
//! custom formatters, exact `Code` matching, or instructions the builders
//! don't cover.
//!
//! **Stability:** everything reachable from here tracks the `iced-x86` version
//! mcforge is built against and may change in any mcforge release, including
//! patch releases that bump iced. Use the re-exported [`iced_x86`] crate rather
//! than a separate dependency so the types always match.

pub use iced_x86;

pub use super::encode::{assemble, encode_instruction, Assembled};
use super::{EncodeError, SynthesizedInstruction, X86DecodedInstruction, X86Isa, X86Mnemonic};
use crate::isa::ir::RewriteInstruction;

/// Raw `iced-x86` views of a decoded x86 instruction. Unstable; see the
/// [module documentation](self).
pub trait X86IcedExt {
    /// The underlying iced instruction. Its `ip()` matches the decoded
    /// address and its `len()` the encoded length.
    fn iced_instruction(&self) -> &iced_x86::Instruction;

    /// iced mnemonic (e.g. `Jmp`, `Mov`). Coarser than [`Self::iced_code`].
    fn iced_mnemonic(&self) -> iced_x86::Mnemonic {
        self.iced_instruction().mnemonic()
    }

    /// iced `Code`: the exact encoding form.
    fn iced_code(&self) -> iced_x86::Code {
        self.iced_instruction().code()
    }
}

impl X86IcedExt for X86DecodedInstruction {
    fn iced_instruction(&self) -> &iced_x86::Instruction {
        &self.instr
    }
}

impl X86IcedExt for SynthesizedInstruction {
    fn iced_instruction(&self) -> &iced_x86::Instruction {
        &self.0
    }
}

impl From<iced_x86::Mnemonic> for X86Mnemonic {
    fn from(mnemonic: iced_x86::Mnemonic) -> Self {
        Self(mnemonic)
    }
}

impl From<X86Mnemonic> for iced_x86::Mnemonic {
    fn from(mnemonic: X86Mnemonic) -> Self {
        mnemonic.0
    }
}

/// A rewrite-plan instruction from a complete iced [`iced_x86::Instruction`]
/// whose RIP-relative memory operand and branch target (if any) are
/// *absolute* addresses, as iced represents them. It is encoded at its final
/// address, so it works wherever the function lands. Its size is fixed and
/// recorded as both its source and layout size.
///
/// Prefer the stable builders in `rewrite::x86`; use this only for
/// instructions they can't express.
pub fn synthesized(
    instr: iced_x86::Instruction,
) -> Result<RewriteInstruction<X86Isa>, EncodeError> {
    super::synth::synthesized(instr)
}
