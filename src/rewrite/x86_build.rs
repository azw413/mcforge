//! Building x86-64 instructions for the rewriter.
//!
//! Re-exported from [`rewrite::x86`](super::x86). None of these name
//! `iced-x86` types. Three ways in:
//!
//! - helpers for the instructions whose operand is a symbolic [`Target`]:
//!   [`jmp`], [`call`] and [`jcc`];
//! - helpers for position-independent references to absolute addresses:
//!   [`lea_rip`], [`call_through`] and [`jmp_through`];
//! - [`bytes`] for everything else, decoding known-good, position-independent
//!   machine code.
//!
//! ```
//! use mcforge::rewrite::{x86, SymbolId, Target};
//! use mcforge::rewrite::x86::Gpr;
//!
//! let strlen_slot = 0x1_8000_3000; // e.g. BinaryState::pe_import_slot("strlen")
//! let message = 0x1_8000_4000; // e.g. the address of appended data
//! let mut body = x86::bytes(&[
//!     0x89, 0x4c, 0x24, 0x20, // mov [rsp+0x20], ecx
//! ])?;
//! body.push(x86::lea_rip(Gpr::Rcx, message)?);
//! body.push(x86::call_through(strlen_slot)?);
//! body.push(x86::jcc(x86::Condition::Ne, Target::Symbol(SymbolId(3))));
//! assert_eq!(body.len(), 4);
//! # Ok::<(), x86::BuildError>(())
//! ```

use std::fmt;

use iced_x86::{Code, Decoder, DecoderOptions, Instruction, MemoryOperand, Register};

use super::ir::{RewriteInstruction, RewriteOperand, Target};
use crate::isa::x86::{
    isa_impl::{branch_rel32_size, rel32_code},
    EncodeError, SynthesizedInstruction, X86Isa, X86Operand,
};

pub use crate::isa::x86::{Gpr, X86Frame, X86Mnemonic};

type BuiltInstruction = RewriteInstruction<X86Isa>;

/// Why an x86 instruction couldn't be built.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum BuildError {
    /// The bytes at `offset` aren't a complete, valid x86-64 instruction.
    Decode {
        /// Offset of the instruction within the input.
        offset: usize,
    },
    /// The instruction at `offset` is position-dependent (a relative branch
    /// or call, or a RIP-relative memory operand), so its meaning would change
    /// once placed. Build it with [`jmp`], [`call`], [`jcc`], [`lea_rip`],
    /// [`call_through`] or [`jmp_through`] instead.
    PositionDependent {
        /// Offset of the instruction within the input.
        offset: usize,
        /// Its mnemonic.
        mnemonic: X86Mnemonic,
    },
    /// The target can't be used here (for example a symbolic target where
    /// only an absolute address can be resolved).
    UnsupportedTarget(Target),
    /// The instruction can't be represented in the rewrite plan.
    Unsupported {
        /// Why.
        reason: &'static str,
    },
    /// Encoding the instruction failed.
    Encode(EncodeError),
}

impl fmt::Display for BuildError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Decode { offset } => {
                write!(f, "no valid x86-64 instruction at offset {offset}")
            }
            Self::PositionDependent { offset, mnemonic } => write!(
                f,
                "{mnemonic} at offset {offset} is position-dependent; build it with \
                 jmp/call/jcc/lea_rip/call_through/jmp_through instead"
            ),
            Self::UnsupportedTarget(target) => write!(f, "target {target:?} can't be used here"),
            Self::Unsupported { reason } => f.write_str(reason),
            Self::Encode(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for BuildError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Encode(err) => Some(err),
            _ => None,
        }
    }
}

impl From<EncodeError> for BuildError {
    fn from(err: EncodeError) -> Self {
        Self::Encode(err)
    }
}

fn iced_error(err: iced_x86::IcedError) -> BuildError {
    BuildError::Encode(EncodeError::Iced(err.to_string()))
}

fn synthesized(instr: Instruction) -> Result<BuiltInstruction, BuildError> {
    Ok(crate::isa::x86::iced::synthesized(instr)?)
}

/// Decode known-good x86-64 machine code into plan instructions.
///
/// Each instruction keeps its operation and operands exactly, so it means the
/// same thing wherever it lands; the encoder may normalise redundant prefixes.
/// Position-dependent instructions (relative branches and calls, RIP-relative
/// memory operands) are refused with [`BuildError::PositionDependent`]: build
/// those with the targeted helpers instead.
pub fn bytes(code: &[u8]) -> Result<Vec<BuiltInstruction>, BuildError> {
    let mut decoder = Decoder::with_ip(64, code, 0, DecoderOptions::NONE);
    let mut out = Vec::new();
    while decoder.can_decode() {
        let offset = decoder.position();
        let instr = decoder.decode();
        if instr.is_invalid() {
            return Err(BuildError::Decode { offset });
        }
        if instr.is_ip_rel_memory_operand() || !crate::isa::x86::project_operands(&instr).is_empty()
        {
            return Err(BuildError::PositionDependent {
                offset,
                mnemonic: X86Mnemonic(instr.mnemonic()),
            });
        }
        out.push(synthesized(instr)?);
    }
    Ok(out)
}

/// The condition of a conditional jump ([`jcc`]).
#[derive(Debug, Copy, Clone, Eq, PartialEq, Hash)]
pub enum Condition {
    /// Overflow (`jo`).
    O,
    /// No overflow (`jno`).
    No,
    /// Below / carry, unsigned `<` (`jb`).
    B,
    /// Above or equal / no carry, unsigned `>=` (`jae`).
    Ae,
    /// Equal / zero (`je`).
    E,
    /// Not equal / not zero (`jne`).
    Ne,
    /// Below or equal, unsigned `<=` (`jbe`).
    Be,
    /// Above, unsigned `>` (`ja`).
    A,
    /// Sign (`js`).
    S,
    /// No sign (`jns`).
    Ns,
    /// Parity even (`jp`).
    P,
    /// Parity odd (`jnp`).
    Np,
    /// Less, signed `<` (`jl`).
    L,
    /// Greater or equal, signed `>=` (`jge`).
    Ge,
    /// Less or equal, signed `<=` (`jle`).
    Le,
    /// Greater, signed `>` (`jg`).
    G,
}

impl Condition {
    /// The opposite condition.
    pub fn invert(self) -> Self {
        use Condition::*;
        match self {
            O => No,
            No => O,
            B => Ae,
            Ae => B,
            E => Ne,
            Ne => E,
            Be => A,
            A => Be,
            S => Ns,
            Ns => S,
            P => Np,
            Np => P,
            L => Ge,
            Ge => L,
            Le => G,
            G => Le,
        }
    }

    /// The `jcc` mnemonic for this condition.
    pub fn jump_mnemonic(self) -> X86Mnemonic {
        use Condition::*;
        match self {
            O => X86Mnemonic::JO,
            No => X86Mnemonic::JNO,
            B => X86Mnemonic::JB,
            Ae => X86Mnemonic::JAE,
            E => X86Mnemonic::JE,
            Ne => X86Mnemonic::JNE,
            Be => X86Mnemonic::JBE,
            A => X86Mnemonic::JA,
            S => X86Mnemonic::JS,
            Ns => X86Mnemonic::JNS,
            P => X86Mnemonic::JP,
            Np => X86Mnemonic::JNP,
            L => X86Mnemonic::JL,
            Ge => X86Mnemonic::JGE,
            Le => X86Mnemonic::JLE,
            G => X86Mnemonic::JG,
        }
    }
}

fn targeted(mnemonic: X86Mnemonic, target: Target) -> BuiltInstruction {
    RewriteInstruction {
        mnemonic,
        operands: vec![RewriteOperand::Branch(target)],
        original_address: None,
        // Built branches start in their rel32 form; layout never needs to
        // relax them.
        source_size: branch_rel32_size(mnemonic.0),
        layout_size: None,
    }
}

/// `jmp target` (rel32).
pub fn jmp(target: Target) -> BuiltInstruction {
    targeted(X86Mnemonic::JMP, target)
}

/// `call target` (rel32).
pub fn call(target: Target) -> BuiltInstruction {
    targeted(X86Mnemonic::CALL, target)
}

/// `j<cc> target` (rel32).
pub fn jcc(condition: Condition, target: Target) -> BuiltInstruction {
    targeted(condition.jump_mnemonic(), target)
}

/// `call qword ptr [rip + slot]`: call through a pointer slot, e.g. a PE
/// import's IAT entry (see `BinaryState::pe_import_slot`).
pub fn call_through(slot: u64) -> Result<BuiltInstruction, BuildError> {
    let operand = MemoryOperand::with_base_displ(Register::RIP, slot as i64);
    synthesized(Instruction::with1(Code::Call_rm64, operand).map_err(iced_error)?)
}

/// `jmp qword ptr [rip + slot]`: tail-call through a pointer slot.
pub fn jmp_through(slot: u64) -> Result<BuiltInstruction, BuildError> {
    let operand = MemoryOperand::with_base_displ(Register::RIP, slot as i64);
    synthesized(Instruction::with1(Code::Jmp_rm64, operand).map_err(iced_error)?)
}

/// `lea reg, [rip + address]`: the address of data or code, position-
/// independently.
pub fn lea_rip(reg: Gpr, address: u64) -> Result<BuiltInstruction, BuildError> {
    let operand = MemoryOperand::with_base_displ(Register::RIP, address as i64);
    synthesized(Instruction::with2(Code::Lea_r64_m, reg.to_iced(), operand).map_err(iced_error)?)
}

/// Lower a built instruction to a concrete iced instruction for the
/// whole-section x86 editor, which re-assembles iced instructions directly.
/// Only absolute branch targets can be resolved there.
pub(crate) fn to_iced(insn: &BuiltInstruction) -> Result<Instruction, BuildError> {
    for operand in &insn.operands {
        match operand {
            RewriteOperand::Decoded(X86Operand::Synthesized(SynthesizedInstruction(instr))) => {
                return Ok(*instr)
            }
            RewriteOperand::Decoded(X86Operand::Branch(address))
            | RewriteOperand::Branch(Target::Absolute(address)) => {
                let code = rel32_code(insn.mnemonic.0).ok_or(BuildError::Unsupported {
                    reason: "branch operand on a non-branch mnemonic",
                })?;
                return Instruction::with_branch(code, *address).map_err(iced_error);
            }
            RewriteOperand::Branch(target) | RewriteOperand::Page(target) => {
                return Err(BuildError::UnsupportedTarget(*target))
            }
            #[allow(unreachable_patterns)]
            _ => {}
        }
    }
    Err(BuildError::Unsupported {
        reason: "instruction has no encodable operand; build it with rewrite::x86 helpers",
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::isa::x86::{encode_instruction, Bitness};

    fn synthesized_of(insn: &BuiltInstruction) -> &Instruction {
        match &insn.operands[0] {
            RewriteOperand::Decoded(X86Operand::Synthesized(SynthesizedInstruction(i))) => i,
            other => panic!("expected a synthesized operand, got {other:?}"),
        }
    }

    #[test]
    fn call_through_is_rip_relative_and_six_bytes() {
        let call = call_through(0x1_8000_2000).unwrap();
        assert_eq!(call.source_size, Some(6));
        let at = 0x1_8000_1000;
        let bytes = encode_instruction(synthesized_of(&call), at, Bitness::Bits64).unwrap();
        assert_eq!(&bytes[..2], &[0xff, 0x15]);
        let disp = i32::from_le_bytes(bytes[2..6].try_into().unwrap()) as i64;
        assert_eq!(at as i64 + 6 + disp, 0x1_8000_2000);
    }

    #[test]
    fn lea_rip_uses_the_requested_register() {
        let lea = lea_rip(Gpr::R9, 0x2000).unwrap();
        let bytes = encode_instruction(synthesized_of(&lea), 0x1000, Bitness::Bits64).unwrap();
        // lea r9, [rip+disp32]: REX.WR 8D /r with mod=00 rm=101, reg=001.
        assert_eq!(&bytes[..3], &[0x4c, 0x8d, 0x0d]);
    }

    #[test]
    fn bytes_round_trips_position_independent_code() {
        let code = [
            0x89, 0x4c, 0x24, 0x20, // mov [rsp+0x20], ecx
            0x48, 0x89, 0xc1, // mov rcx, rax
            0xf7, 0xd9, // neg ecx
            0xff, 0xd0, // call rax
            0x83, 0x08, 0x02, // or dword [rax], 2
        ];
        let built = bytes(&code).unwrap();
        assert_eq!(built.len(), 5);
        let mut out = Vec::new();
        for insn in &built {
            out.extend(encode_instruction(synthesized_of(insn), 0x5000, Bitness::Bits64).unwrap());
        }
        assert_eq!(out, code);
        assert_eq!(built[3].mnemonic, X86Mnemonic::CALL);
    }

    #[test]
    fn bytes_refuses_position_dependent_code() {
        // nop ; call rel32
        let err = bytes(&[0x90, 0xe8, 0, 0, 0, 0]).unwrap_err();
        assert_eq!(
            err,
            BuildError::PositionDependent {
                offset: 1,
                mnemonic: X86Mnemonic::CALL
            }
        );
        // mov rax, [rip+0]
        assert!(matches!(
            bytes(&[0x48, 0x8b, 0x05, 0, 0, 0, 0]),
            Err(BuildError::PositionDependent { offset: 0, .. })
        ));
        // Truncated instruction.
        assert_eq!(
            bytes(&[0x48, 0x8b]).unwrap_err(),
            BuildError::Decode { offset: 0 }
        );
    }

    #[test]
    fn branch_helpers_are_symbolic_rel32() {
        let target = Target::Absolute(0x4000);
        assert_eq!(jmp(target).source_size, Some(5));
        assert_eq!(call(target).source_size, Some(5));
        let jne = jcc(Condition::Ne, target);
        assert_eq!(jne.mnemonic, X86Mnemonic::JNE);
        assert_eq!(jne.source_size, Some(6));
        assert_eq!(jne.operands, vec![RewriteOperand::Branch(target)]);
        assert_eq!(Condition::Ne.invert(), Condition::E);
    }

    #[test]
    fn to_iced_resolves_absolute_branches_only() {
        let jmp_abs = to_iced(&jmp(Target::Absolute(0x4000))).unwrap();
        assert_eq!(jmp_abs.code(), Code::Jmp_rel32_64);
        assert_eq!(jmp_abs.near_branch_target(), 0x4000);
        let symbolic = Target::Symbol(crate::container::SymbolId(1));
        assert_eq!(
            to_iced(&jmp(symbolic)).unwrap_err(),
            BuildError::UnsupportedTarget(symbolic)
        );
    }
}
