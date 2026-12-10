//! Building AArch64 instructions for the rewriter.
//!
//! Re-exported from [`rewrite::aarch64`](super::aarch64). Two ways in:
//!
//! - helpers for the instructions whose operand is a symbolic [`Target`]:
//!   [`b`], [`bl`], [`b_cond`], [`cbz`], [`cbnz`], [`adrp`] and
//!   [`load_address`];
//! - [`words`] (or [`RewriteInstruction::from_word`]) for everything else,
//!   decoding known-good instruction words, with
//!   [`RewriteInstruction::with_target`] to make a decoded branch symbolic.
//!
//! ```
//! use mcforge::isa::aarch64::Register;
//! use mcforge::rewrite::{aarch64, SymbolId, Target};
//!
//! let puts = Target::Symbol(SymbolId(7));
//! let message = Target::Symbol(SymbolId(8));
//! let mut body = aarch64::words(&[
//!     0xa9bf7bfd, // stp x29, x30, [sp, #-16]!
//!     0x910003fd, // mov x29, sp
//! ])?;
//! body.extend(aarch64::load_address(Register::x(0), message)?);
//! body.push(aarch64::bl(puts));
//! body.extend(aarch64::words(&[
//!     0xa8c17bfd, // ldp x29, x30, [sp], #16
//!     0xd65f03c0, // ret
//! ])?);
//! assert_eq!(body.len(), 7);
//! # Ok::<(), aarch64::BuildError>(())
//! ```

use std::fmt;

use super::ir::{RewriteInstruction, RewriteOperand, Target};
use crate::isa::aarch64::{
    decode_instruction, Aarch64Isa, DecodeError, DecodedOperand, Register, RegisterClass,
};

type Instruction = RewriteInstruction<Aarch64Isa>;

/// Why an AArch64 instruction couldn't be built.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum BuildError {
    /// The word isn't a valid AArch64 instruction.
    Decode(DecodeError),
    /// [`RewriteInstruction::with_target`] was given an instruction with no
    /// branch or page operand.
    NoTargetOperand {
        /// The instruction's mnemonic.
        mnemonic: &'static str,
    },
    /// The register can't be used here: the wrong class, or out of range.
    InvalidRegister(Register),
    /// The target can't be used here. [`load_address`] takes a
    /// [`Target::Symbol`] or [`Target::Absolute`].
    UnsupportedTarget(Target),
}

impl fmt::Display for BuildError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Decode(err) => write!(f, "invalid instruction word: {err}"),
            Self::NoTargetOperand { mnemonic } => {
                write!(
                    f,
                    "{mnemonic} has no branch or page operand to make symbolic"
                )
            }
            Self::InvalidRegister(reg) => write!(f, "register {reg:?} can't be used here"),
            Self::UnsupportedTarget(target) => write!(f, "target {target:?} can't be used here"),
        }
    }
}

impl std::error::Error for BuildError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Decode(err) => Some(err),
            _ => None,
        }
    }
}

impl From<DecodeError> for BuildError {
    fn from(err: DecodeError) -> Self {
        Self::Decode(err)
    }
}

impl RewriteInstruction<Aarch64Isa> {
    /// Decode one instruction word into a synthesized instruction.
    ///
    /// The word is decoded as if it were at address 0, so a PC-relative
    /// operand (a branch or `adrp` target) becomes an absolute address
    /// relative to 0. Make it symbolic with [`Self::with_target`].
    pub fn from_word(word: u32) -> Result<Self, BuildError> {
        let decoded = decode_instruction(0, word)?;
        Ok(Self::new(
            decoded.mnemonic,
            decoded
                .operands
                .into_iter()
                .map(RewriteOperand::Decoded)
                .collect(),
            None,
        ))
    }

    /// Replace the instruction's branch target, or failing that its page
    /// operand, with `target`.
    pub fn with_target(mut self, target: Target) -> Result<Self, BuildError> {
        let ops = &mut self.operands;
        let slot = ops
            .iter()
            .position(|op| matches!(op, RewriteOperand::Decoded(DecodedOperand::BranchTarget(_))))
            .map(|i| (i, RewriteOperand::Branch(target)))
            .or_else(|| {
                ops.iter()
                    .position(|op| {
                        matches!(op, RewriteOperand::Decoded(DecodedOperand::PageTarget(_)))
                    })
                    .map(|i| (i, RewriteOperand::Page(target)))
            });
        match slot {
            Some((i, operand)) => {
                ops[i] = operand;
                Ok(self)
            }
            None => Err(BuildError::NoTargetOperand {
                mnemonic: self.mnemonic.as_str(),
            }),
        }
    }
}

/// Decode a sequence of instruction words; see
/// [`RewriteInstruction::from_word`].
pub fn words(words: &[u32]) -> Result<Vec<Instruction>, BuildError> {
    words
        .iter()
        .map(|&word| Instruction::from_word(word))
        .collect()
}

/// A condition code for [`b_cond`].
#[allow(missing_docs)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Condition {
    Eq = 0,
    Ne = 1,
    /// Unsigned higher or same (carry set).
    Hs = 2,
    /// Unsigned lower (carry clear).
    Lo = 3,
    Mi = 4,
    Pl = 5,
    Vs = 6,
    Vc = 7,
    Hi = 8,
    Ls = 9,
    Ge = 10,
    Lt = 11,
    Gt = 12,
    Le = 13,
}

impl Condition {
    /// The opposite condition (`Eq` ↔ `Ne`, `Lt` ↔ `Ge`, ...).
    pub fn invert(self) -> Self {
        use Condition::*;
        match self {
            Eq => Ne,
            Ne => Eq,
            Hs => Lo,
            Lo => Hs,
            Mi => Pl,
            Pl => Mi,
            Vs => Vc,
            Vc => Vs,
            Hi => Ls,
            Ls => Hi,
            Ge => Lt,
            Lt => Ge,
            Gt => Le,
            Le => Gt,
        }
    }
}

/// Decode a template word built here and point its target at `target`.
/// The templates are valid by construction.
fn targeted(word: u32, target: Target) -> Instruction {
    Instruction::from_word(word)
        .and_then(|instruction| instruction.with_target(target))
        .expect("AArch64 template word is valid")
}

/// `b target`.
pub fn b(target: Target) -> Instruction {
    targeted(0x1400_0000, target)
}

/// `bl target`.
pub fn bl(target: Target) -> Instruction {
    targeted(0x9400_0000, target)
}

/// `b.<cond> target`.
pub fn b_cond(condition: Condition, target: Target) -> Instruction {
    targeted(0x5400_0000 | condition as u32, target)
}

/// `cbz rt, target`, with `rt` a W or X register.
pub fn cbz(rt: Register, target: Target) -> Result<Instruction, BuildError> {
    Ok(targeted(0x3400_0000 | sf_and_index(&rt)?, target))
}

/// `cbnz rt, target`, with `rt` a W or X register.
pub fn cbnz(rt: Register, target: Target) -> Result<Instruction, BuildError> {
    Ok(targeted(0x3500_0000 | sf_and_index(&rt)?, target))
}

/// `adrp xd, target`: the 4 KiB page holding `target`.
pub fn adrp(xd: Register, target: Target) -> Result<Instruction, BuildError> {
    let page = match target {
        Target::Absolute(address) => Target::Absolute(address & !0xfff),
        other => other,
    };
    Ok(targeted(0x9000_0000 | x_index(&xd)?, page))
}

/// `adrp xd, target` followed by `add xd, xd, :lo12:target`, loading
/// `target`'s address into `xd`.
///
/// For a [`Target::Symbol`], the `add` carries a zero offset and the pair
/// is resolved together: [`BinaryState::add_function`] fuses it into one
/// address load, which layout fills in once the symbol's address is known.
/// For a [`Target::Absolute`] address, both halves are encoded directly.
///
/// [`BinaryState::add_function`]: super::BinaryState::add_function
pub fn load_address(xd: Register, target: Target) -> Result<[Instruction; 2], BuildError> {
    let rd = x_index(&xd)?;
    let (page, lo12) = match target {
        Target::Symbol(_) => (target, 0),
        Target::Absolute(address) => (Target::Absolute(address & !0xfff), (address & 0xfff) as u32),
        Target::Block(_) | Target::Constant(_) => {
            return Err(BuildError::UnsupportedTarget(target))
        }
    };
    let add = Instruction::from_word(0x9100_0000 | lo12 << 10 | rd << 5 | rd)
        .expect("AArch64 template word is valid");
    Ok([adrp(xd, page)?, add])
}

/// `xd`'s number, for an X register other than `xzr`.
fn x_index(reg: &Register) -> Result<u32, BuildError> {
    match reg.class {
        RegisterClass::X | RegisterClass::XOrSp if reg.index <= 30 => Ok(u32::from(reg.index)),
        _ => Err(BuildError::InvalidRegister(reg.clone())),
    }
}

/// The `sf` bit and register number of a W or X register (31 is the zero
/// register).
fn sf_and_index(reg: &Register) -> Result<u32, BuildError> {
    let sf = match reg.class {
        RegisterClass::W => 0,
        RegisterClass::X => 1 << 31,
        _ => return Err(BuildError::InvalidRegister(reg.clone())),
    };
    if reg.index > 31 {
        return Err(BuildError::InvalidRegister(reg.clone()));
    }
    Ok(sf | u32::from(reg.index))
}
