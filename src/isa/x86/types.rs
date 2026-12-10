//! mcforge-owned x86 types used at the public API boundary in place of the
//! `iced-x86` equivalents, so consumers never have to depend on iced (or match
//! its exact version) to build or inspect x86 code.

use std::fmt;

/// An x86 instruction mnemonic.
///
/// Opaque: compare against the associated constants (`X86Mnemonic::JMP`,
/// `X86Mnemonic::CALL`, ...), or use [`Self::name`] / `Display` for the
/// lower-case Intel spelling. Unstable conversion to and from iced lives in
/// [`super::iced`].
#[derive(Copy, Clone, Eq, PartialEq, Hash)]
pub struct X86Mnemonic(pub(crate) iced_x86::Mnemonic);

macro_rules! mnemonic_consts {
    ($($(#[$doc:meta])* $name:ident = $iced:ident),* $(,)?) => {
        impl X86Mnemonic {
            $($(#[$doc])* pub const $name: Self = Self(iced_x86::Mnemonic::$iced);)*
        }
    };
}

mnemonic_consts! {
    /// `jmp`.
    JMP = Jmp,
    /// `call`.
    CALL = Call,
    /// `ret`.
    RET = Ret,
    /// `je` / `jz`.
    JE = Je,
    /// `jne` / `jnz`.
    JNE = Jne,
    /// `jb` / `jc` / `jnae`.
    JB = Jb,
    /// `jae` / `jnb` / `jnc`.
    JAE = Jae,
    /// `jbe` / `jna`.
    JBE = Jbe,
    /// `ja` / `jnbe`.
    JA = Ja,
    /// `js`.
    JS = Js,
    /// `jns`.
    JNS = Jns,
    /// `jp` / `jpe`.
    JP = Jp,
    /// `jnp` / `jpo`.
    JNP = Jnp,
    /// `jl` / `jnge`.
    JL = Jl,
    /// `jge` / `jnl`.
    JGE = Jge,
    /// `jle` / `jng`.
    JLE = Jle,
    /// `jg` / `jnle`.
    JG = Jg,
    /// `jo`.
    JO = Jo,
    /// `jno`.
    JNO = Jno,
}

impl X86Mnemonic {
    /// Lower-case Intel spelling (`"mov"`, `"jne"`).
    pub fn name(self) -> String {
        format!("{:?}", self.0).to_ascii_lowercase()
    }
}

impl fmt::Debug for X86Mnemonic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "X86Mnemonic({})", self.name())
    }
}

impl fmt::Display for X86Mnemonic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.name())
    }
}

/// A 64-bit general-purpose register, numbered in x86-64 encoding order
/// (`Gpr::Rax as u8 == 0` … `Gpr::R15 as u8 == 15`), the same numbering the
/// analysis API ([`super::analysis::MemOperand`], `X86RegUse::gpr`) uses.
#[derive(Debug, Copy, Clone, Eq, PartialEq, Hash, PartialOrd, Ord)]
#[repr(u8)]
#[allow(missing_docs)]
pub enum Gpr {
    Rax = 0,
    Rcx,
    Rdx,
    Rbx,
    Rsp,
    Rbp,
    Rsi,
    Rdi,
    R8,
    R9,
    R10,
    R11,
    R12,
    R13,
    R14,
    R15,
}

impl Gpr {
    const ALL: [Gpr; 16] = [
        Gpr::Rax,
        Gpr::Rcx,
        Gpr::Rdx,
        Gpr::Rbx,
        Gpr::Rsp,
        Gpr::Rbp,
        Gpr::Rsi,
        Gpr::Rdi,
        Gpr::R8,
        Gpr::R9,
        Gpr::R10,
        Gpr::R11,
        Gpr::R12,
        Gpr::R13,
        Gpr::R14,
        Gpr::R15,
    ];

    /// The register with encoding number `index` (0..=15).
    pub fn from_index(index: u8) -> Option<Self> {
        Self::ALL.get(usize::from(index)).copied()
    }

    /// Encoding number, 0..=15.
    pub fn index(self) -> u8 {
        self as u8
    }

    pub(crate) fn to_iced(self) -> iced_x86::Register {
        use iced_x86::Register as R;
        [
            R::RAX,
            R::RCX,
            R::RDX,
            R::RBX,
            R::RSP,
            R::RBP,
            R::RSI,
            R::RDI,
            R::R8,
            R::R9,
            R::R10,
            R::R11,
            R::R12,
            R::R13,
            R::R14,
            R::R15,
        ][self as usize]
    }
}

/// A complete, fixed-encoding x86 instruction inside a rewrite plan (see
/// [`super::X86Operand::Synthesized`]). Opaque; build one with the
/// `rewrite::x86` helpers, or from iced through the unstable
/// [`super::iced`] module.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct SynthesizedInstruction(pub(crate) iced_x86::Instruction);

impl SynthesizedInstruction {
    /// Mnemonic of the instruction.
    pub fn mnemonic(&self) -> X86Mnemonic {
        X86Mnemonic(self.0.mnemonic())
    }
}
