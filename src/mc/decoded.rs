//! Architecture-neutral decoded-instruction view.
//!
//! This is the client-facing façade over one already-decoded machine
//! instruction. It deliberately sits beside the rewrite IR rather than inside
//! it: rewrite instructions may be synthesized, fused, or edited, while these
//! operations describe the instruction as it appeared in the input binary.
//! ISA backends implement [`DecodedInstructionView`] for their decoded types;
//! clients can consume bytes, immediates, explicit register operands, and
//! rendering without linking against ISA-specific decoder crates.

use std::borrow::Cow;

use crate::mc::InstructionInfo;

/// Maximum encoded instruction length currently supported by the façade.
///
/// x86 instructions are at most 15 bytes; the fixed-width ARM backends fit in
/// four. Keeping the bytes inline lets fixed-width ISAs synthesize bytes from
/// their raw instruction words while variable-width x86 preserves the exact
/// input encoding.
pub const MAX_INSTRUCTION_LEN: usize = 15;

/// Exact encoded bytes of one decoded instruction.
///
/// For x86 these are the original bytes consumed by the decoder, including
/// prefixes and padding. They are never re-encoded: re-encoding can choose a
/// shorter or otherwise different form even when the semantics are identical.
/// For fixed-width ARM-family instructions the bytes are derived from the raw
/// decoded instruction word in memory order.
#[derive(Clone, Copy, Eq, PartialEq, Hash)]
pub struct EncodedBytes {
    bytes: [u8; MAX_INSTRUCTION_LEN],
    len: u8,
}

impl EncodedBytes {
    /// Copy bytes into the fixed-capacity representation. Returns `None` when
    /// `bytes` exceeds the supported maximum instruction length.
    pub fn copy_from_slice(bytes: &[u8]) -> Option<Self> {
        if bytes.len() > MAX_INSTRUCTION_LEN {
            return None;
        }
        let mut out = [0; MAX_INSTRUCTION_LEN];
        out[..bytes.len()].copy_from_slice(bytes);
        Some(Self {
            bytes: out,
            len: bytes.len() as u8,
        })
    }

    /// Bytes of the instruction.
    pub fn as_slice(&self) -> &[u8] {
        &self.bytes[..self.len as usize]
    }

    /// Encoded length in bytes.
    pub fn len(&self) -> usize {
        self.len as usize
    }

    /// Whether there are no bytes. Normally false for a decoded instruction.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl AsRef<[u8]> for EncodedBytes {
    fn as_ref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl std::fmt::Debug for EncodedBytes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("EncodedBytes(")?;
        for byte in self.as_slice() {
            write!(f, "{byte:02x}")?;
        }
        f.write_str(")")
    }
}

/// The instruction encoding a decoded instruction belongs to.
#[derive(Debug, Copy, Clone, Eq, PartialEq, Hash)]
#[non_exhaustive]
pub enum InstructionEncoding {
    /// AArch64 / A64.
    Aarch64,
    /// ARMv7 ARM mode / A32.
    Arm,
    /// ARMv7 Thumb mode / T32.
    Thumb,
    /// x86 in 16-bit mode.
    X86_16,
    /// x86 in 32-bit mode.
    X86_32,
    /// x86 in 64-bit mode.
    X86_64,
}

/// Whether an immediate was signed, unsigned, or has no backend-specified
/// signedness.
#[derive(Debug, Copy, Clone, Eq, PartialEq, Hash)]
#[non_exhaustive]
pub enum Signedness {
    /// The backend knows the field is sign-extended or semantically signed.
    Signed,
    /// The backend knows the field is zero-extended or semantically unsigned.
    Unsigned,
    /// The encoding preserves the raw value but does not identify whether the
    /// instruction interprets it as signed.
    Unknown,
}

/// The first immediate-like explicit operand of an instruction.
///
/// Branch displacements, branch targets, PC-relative data references, and
/// memory displacements are deliberately excluded. `value` is the immediate
/// after the backend's normal sign/zero extension but before `shift` is
/// applied; use [`Self::effective_value`] for the shifted assembly-level value.
/// `encoded_width` is the width of the immediate field in bits when the
/// decoder preserves that information. It is not the width of the register or
/// memory operand the immediate is used with.
#[derive(Debug, Copy, Clone, Eq, PartialEq, Hash)]
#[non_exhaustive]
pub struct ImmediateOperand {
    /// Index in the instruction's explicit operand list.
    pub operand_index: usize,
    /// Sign/zero-extended immediate before `shift` is applied.
    pub value: i128,
    /// Width of the encoded immediate field in bits, if known.
    pub encoded_width: Option<u8>,
    /// How `value` should be interpreted.
    pub signedness: Signedness,
    /// Logical-left shift applied after extension. Zero for most instructions.
    pub shift: u8,
}

impl ImmediateOperand {
    /// The assembly-level immediate value after applying `shift`.
    pub fn effective_value(&self) -> i128 {
        self.value << self.shift
    }
}

/// How definitely one side of a register access happens.
#[derive(Debug, Copy, Clone, Eq, PartialEq, Hash)]
#[non_exhaustive]
pub enum AccessMode {
    /// The access does not occur.
    None,
    /// The access definitely occurs.
    Definite,
    /// The access is conditional on architectural state.
    Conditional,
    /// The backend cannot currently classify the access.
    Unknown,
}

/// Read/write access of one explicit register use.
///
/// This models conditional reads and writes independently. For example an
/// x86 `cmov` destination is definitely read and conditionally written. It is
/// intentionally separate from liveness-oriented projections such as x86's
/// `register_effects`, which include implicit architectural registers.
#[derive(Debug, Copy, Clone, Eq, PartialEq, Hash)]
pub struct RegisterAccess {
    /// Read access mode.
    pub read: AccessMode,
    /// Write access mode.
    pub write: AccessMode,
}

impl RegisterAccess {
    /// Definite read, no write.
    pub const READ: Self = Self {
        read: AccessMode::Definite,
        write: AccessMode::None,
    };

    /// Definite write, no read.
    pub const WRITE: Self = Self {
        read: AccessMode::None,
        write: AccessMode::Definite,
    };

    /// Definite read and write.
    pub const READ_WRITE: Self = Self {
        read: AccessMode::Definite,
        write: AccessMode::Definite,
    };

    /// No read or write.
    pub const NONE: Self = Self {
        read: AccessMode::None,
        write: AccessMode::None,
    };

    /// Both sides are unclassified.
    pub const UNKNOWN: Self = Self {
        read: AccessMode::Unknown,
        write: AccessMode::Unknown,
    };
}

/// Broad architectural bank of a machine register.
#[derive(Debug, Copy, Clone, Eq, PartialEq, Hash)]
#[non_exhaustive]
pub enum MachineRegisterClass {
    /// General-purpose integer register.
    GeneralPurpose,
    /// SIMD/vector register.
    Vector,
    /// Scalar floating-point register.
    FloatingPoint,
    /// x87 floating-point stack register.
    X87,
    /// MMX register.
    Mmx,
    /// Vector mask register.
    Mask,
    /// Segment register.
    Segment,
    /// Control register.
    Control,
    /// Debug register.
    Debug,
    /// Test register.
    Test,
    /// Bounds register.
    Bound,
    /// Tile register.
    Tile,
    /// System or miscellaneous register.
    System,
    /// Another register bank.
    Other,
}

/// An exact machine register as it appears in an explicit operand.
///
/// `name` is lower-case assembler spelling and preserves partial-register
/// identity (`al`, `ah`, `ax`, `eax`, and `rax` are distinct). `index`,
/// `width_bits`, and `class` provide structure for clients that do not want to
/// parse names. Index numbering is architecture/backend-defined within its
/// class; for x86 GPRs it is the architectural register number where one is
/// available.
#[derive(Debug, Clone, Eq, PartialEq, Hash)]
#[non_exhaustive]
pub struct MachineRegister {
    /// Broad register bank.
    pub class: MachineRegisterClass,
    /// Backend-defined register number within its bank.
    pub index: u8,
    /// Register width in bits.
    pub width_bits: u16,
    /// Lower-case assembler register name.
    pub name: String,
}

/// Where an explicit register occurs within an operand.
#[derive(Debug, Copy, Clone, Eq, PartialEq, Hash)]
#[non_exhaustive]
pub enum ExplicitRegisterRole {
    /// A direct register operand, or the register part of a compound operand.
    Operand,
    /// Base register of an explicit memory operand.
    MemoryBase,
    /// Index register of an explicit memory operand.
    MemoryIndex,
    /// Segment register used by an explicit memory operand.
    Segment,
    /// One register in an explicit register-list operand.
    RegisterList,
}

/// One explicit register use in an instruction.
///
/// Only registers visible in the assembly operand list are projected.
/// Implicit architectural effects are intentionally out of scope: use an
/// ISA-specific liveness/effects API for those. Access is exact where the
/// backend has operand-access metadata; otherwise it is `RegisterAccess::UNKNOWN`
/// (apart from memory addressing registers whose address calculation read is
/// structural).
#[derive(Debug, Clone, Eq, PartialEq, Hash)]
#[non_exhaustive]
pub struct ExplicitRegisterUse {
    /// The exact register.
    pub register: MachineRegister,
    /// Index in the instruction's explicit operand list.
    pub operand_index: usize,
    /// Where in the operand the register occurs.
    pub role: ExplicitRegisterRole,
    /// Read/write access semantics.
    pub access: RegisterAccess,
}

/// Assembly rendering dialect.
#[derive(Debug, Copy, Clone, Eq, PartialEq, Hash)]
#[non_exhaustive]
pub enum RenderDialect {
    /// The architecture's canonical/default assembler spelling.
    Canonical,
    /// Intel syntax. Meaningful for x86 only.
    Intel,
}

/// Options for assembly rendering.
#[derive(Debug, Copy, Clone, Eq, PartialEq, Hash)]
pub struct RenderOptions {
    /// Requested dialect.
    pub dialect: RenderDialect,
}

impl Default for RenderOptions {
    fn default() -> Self {
        Self {
            dialect: RenderDialect::Canonical,
        }
    }
}

/// Client-facing architecture-neutral view of one decoded instruction.
///
/// This trait extends [`InstructionInfo`], which remains the smaller control-flow
/// interface used by CFG construction. Unlike rewrite IR, every operation here
/// describes the input instruction, before rewriting. Implementations are not
/// required to have a complete assembler renderer yet; [`Self::render`] returns
/// `None` when the backend cannot render the instruction faithfully.
pub trait DecodedInstructionView: InstructionInfo {
    /// Instruction encoding family and mode.
    fn encoding(&self) -> InstructionEncoding;

    /// Exact encoded bytes consumed by the decoder.
    fn encoded_bytes(&self) -> EncodedBytes;

    /// Base mnemonic in lower case, as the canonical renderer spells it: no
    /// operands, prefixes (`lock`, `rep`), condition-code or vector-arrangement
    /// suffixes. Where the canonical syntax prefers an alias (AArch64
    /// `mov` for `orr xd, xzr, xm`) the alias is returned, matching
    /// [`Self::render`]. Unlike `render`, every backend implements this.
    fn mnemonic(&self) -> Cow<'static, str>;

    /// First immediate-like explicit operand, excluding branch targets,
    /// PC-relative references, and memory displacements.
    fn first_immediate(&self) -> Option<ImmediateOperand>;

    /// Explicitly spelled register uses, excluding implicit architectural effects.
    fn explicit_register_uses(&self) -> Vec<ExplicitRegisterUse>;

    /// Render the instruction, or `None` when the backend cannot provide a
    /// faithful rendering in the requested dialect.
    fn render(&self, options: RenderOptions) -> Option<String>;
}
