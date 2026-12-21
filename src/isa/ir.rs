//! Symbolic machine-instruction IR types, generic over an [`Isa`]
//! implementation.
//!
//! Branch operands are *symbolic*: they reference a block, a symbol, or a
//! constant rather than a hard-coded address. This is what lets the rewrite
//! layer's layout pass move things around freely — addresses aren't recomputed
//! until lowering, when each label gets resolved against the chosen layout.
//!
//! The IR types live in the ISA layer because they are typed directly by an
//! ISA's mnemonic, operand, register, and macro-kind associated types. The
//! rewrite pipeline consumes them from above; `rewrite::ir` re-exports this
//! module for source compatibility.

use super::{Isa, RewriteBackend};
use crate::mc::BasicBlockId;
use std::fmt::{self, Debug};

pub use crate::container::SymbolId;

/// Identifier for a constant — literal-pool entry, jump-table base, …
#[derive(Debug, Copy, Clone, Eq, PartialEq, Hash)]
pub struct ConstantId(pub usize);

/// Where an address-shaped operand points after lifting.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash)]
#[non_exhaustive]
pub enum Target {
    /// A basic block of the plan being rewritten; resolves to wherever layout
    /// places it.
    Block(BasicBlockId),
    /// A container symbol (a function, data, or an import reached through its
    /// PLT entry or stub).
    Symbol(SymbolId),
    /// An inline constant/data op, resolved to the address layout assigns
    /// to the matching [`RewriteOp::Data`].
    Constant(ConstantId),
    /// A fixed address.
    Absolute(u64),
}

/// An operand at the rewrite-IR level.
pub enum RewriteOperand<I: Isa> {
    /// An operand kept as decoded (registers, immediates, ...), re-encoded
    /// as-is.
    Decoded(I::Operand),
    /// A branch or call target, symbolic so layout can move either end.
    Branch(Target),
    /// A page-relative address operand (AArch64 `adrp`).
    Page(Target),
    /// A PC-relative data/literal-pool address operand.
    Data(Target),
}

impl<I: Isa> Clone for RewriteOperand<I> {
    fn clone(&self) -> Self {
        match self {
            Self::Decoded(o) => Self::Decoded(o.clone()),
            Self::Branch(t) => Self::Branch(*t),
            Self::Page(t) => Self::Page(*t),
            Self::Data(t) => Self::Data(*t),
        }
    }
}

impl<I: Isa> PartialEq for RewriteOperand<I> {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Decoded(a), Self::Decoded(b)) => a == b,
            (Self::Branch(a), Self::Branch(b)) => a == b,
            (Self::Page(a), Self::Page(b)) => a == b,
            (Self::Data(a), Self::Data(b)) => a == b,
            _ => false,
        }
    }
}

impl<I: Isa> Eq for RewriteOperand<I> {}

impl<I: Isa> Debug for RewriteOperand<I> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Decoded(o) => f.debug_tuple("Decoded").field(o).finish(),
            Self::Branch(t) => f.debug_tuple("Branch").field(t).finish(),
            Self::Page(t) => f.debug_tuple("Page").field(t).finish(),
            Self::Data(t) => f.debug_tuple("Data").field(t).finish(),
        }
    }
}

/// A single instruction at the rewrite-IR level.
pub struct RewriteInstruction<I: Isa> {
    /// The mnemonic.
    pub mnemonic: I::Mnemonic,
    /// Operands, in assembly order.
    pub operands: Vec<RewriteOperand<I>>,
    /// Where the instruction came from in the source, for lifted
    /// instructions: unmodified ones are copied from there verbatim when that's
    /// still correct. `None` for synthesized instructions.
    pub original_address: Option<u64>,
    /// Encoded byte length of the instruction as decoded from the
    /// source, when known: exactly the bytes it occupies in the input,
    /// so consumers can slice the source by it and consecutive lifted
    /// instructions tile the source. Populated at lift time from
    /// [`Isa::decoded_size`]. `None` for synthesized instructions with
    /// no decoded origin; [`Isa::instruction_source_size`] is used then.
    pub source_size: Option<u64>,
    /// Bytes the layout pass reserves for this instruction, when that
    /// differs from [`Self::source_size`]. Set at lift time from
    /// [`Isa::decoded_layout_size`]: x86 direct branches are always
    /// re-emitted in rel32 form, so a 2-byte `jmp short` reserves 5.
    /// `None` means "the same as the source size".
    pub layout_size: Option<u64>,
}

impl<I: Isa> RewriteInstruction<I> {
    /// Construct a synthesized instruction (no decoded origin).
    /// `source_size` and `layout_size` are left `None` so layout uses
    /// the ISA's mnemonic-derived size estimate.
    pub fn new(
        mnemonic: I::Mnemonic,
        operands: Vec<RewriteOperand<I>>,
        original_address: Option<u64>,
    ) -> Self {
        Self {
            mnemonic,
            operands,
            original_address,
            source_size: None,
            layout_size: None,
        }
    }

    /// True source length; see [`Self::source_size`].
    pub fn source_byte_size(&self) -> u64 {
        self.source_size
            .unwrap_or_else(|| I::instruction_source_size(self.mnemonic))
    }

    /// Reserved output footprint; see [`Self::layout_size`].
    pub fn layout_byte_size(&self) -> u64 {
        self.layout_size.unwrap_or_else(|| self.source_byte_size())
    }
}

impl<I: Isa> Clone for RewriteInstruction<I> {
    fn clone(&self) -> Self {
        Self {
            mnemonic: self.mnemonic,
            operands: self.operands.clone(),
            original_address: self.original_address,
            source_size: self.source_size,
            layout_size: self.layout_size,
        }
    }
}

impl<I: Isa> PartialEq for RewriteInstruction<I> {
    fn eq(&self, other: &Self) -> bool {
        self.mnemonic == other.mnemonic
            && self.operands == other.operands
            && self.original_address == other.original_address
            && self.source_size == other.source_size
            && self.layout_size == other.layout_size
    }
}

impl<I: Isa> Eq for RewriteInstruction<I> {}

impl<I: Isa> Debug for RewriteInstruction<I> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RewriteInstruction")
            .field("mnemonic", &self.mnemonic)
            .field("operands", &self.operands)
            .field("original_address", &self.original_address)
            .field("source_size", &self.source_size)
            .field("layout_size", &self.layout_size)
            .finish()
    }
}

/// A basic block at the rewrite-IR level.
pub struct RewriteBlock<I: Isa> {
    /// The CFG block this was lifted from.
    pub id: BasicBlockId,
    /// The block's code, in order.
    pub ops: Vec<RewriteOp<I>>,
}

impl<I: Isa> Clone for RewriteBlock<I> {
    fn clone(&self) -> Self {
        Self {
            id: self.id,
            ops: self.ops.clone(),
        }
    }
}

impl<I: Isa> PartialEq for RewriteBlock<I> {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id && self.ops == other.ops
    }
}

impl<I: Isa> Eq for RewriteBlock<I> {}

impl<I: Isa> Debug for RewriteBlock<I> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RewriteBlock")
            .field("id", &self.id)
            .field("ops", &self.ops)
            .finish()
    }
}

/// Inline data copied with a code region — a literal-pool word, padding, or
/// another control-flow-delimited datum. Each addressable literal must be a
/// separate op because [`Target::Constant`] denotes the op's start and carries
/// no addend.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct DataOp {
    /// Symbolic identifier used by [`Target::Constant`]. Ids must be unique
    /// within a plan.
    pub id: ConstantId,
    /// Source address of the first byte, when lifted from an input image.
    pub original_address: Option<u64>,
    /// The datum bytes, copied verbatim.
    pub bytes: Vec<u8>,
    /// Required address alignment in bytes (`0`/`1` means byte alignment).
    /// The initial layout implementation validates this alignment but does
    /// not insert padding to repair it; callers placing data after variable
    /// width mutations must emit the required padding explicitly.
    pub align: u64,
}

/// One unit of code within a [`RewriteBlock`].
#[non_exhaustive]
pub enum RewriteOp<I: Isa> {
    /// A single instruction.
    Instruction(RewriteInstruction<I>),
    /// A fused multi-instruction idiom (e.g. `adrp` + `add`).
    Macro(MacroOp<I>),
    /// Pre-encoded, **position-independent** machine-code bytes inserted into the
    /// stream verbatim. The layout pass reserves exactly `bytes.len()` and the
    /// emit pass copies the bytes unchanged — they carry no operands, no
    /// relocations, and no PC-relative fields, so they must be self-contained
    /// (e.g. inserted junk / opaque-predicate scaffolding). This is the only way
    /// to inject a synthesized instruction for an ISA whose operand model can't
    /// represent it (x86: [`Isa::Operand`] surfaces only
    /// branch targets, and [`Isa::encode`] only the
    /// branch family) — everything else is verbatim-copied from the source, and
    /// `Raw` extends that to bytes with no source instruction.
    Raw(Vec<u8>),
    /// Inline data copied with the code stream. Unlike [`Self::Raw`], this
    /// op has a symbolic identity so PC-relative data operands can resolve
    /// its assigned layout address. Its bytes are still copied verbatim;
    /// address-bearing contents must be classified or rejected by the caller.
    Data(DataOp),
}

impl<I: Isa> Clone for RewriteOp<I> {
    fn clone(&self) -> Self {
        match self {
            Self::Instruction(i) => Self::Instruction(i.clone()),
            Self::Macro(m) => Self::Macro(m.clone()),
            Self::Raw(b) => Self::Raw(b.clone()),
            Self::Data(d) => Self::Data(d.clone()),
        }
    }
}

impl<I: Isa> PartialEq for RewriteOp<I> {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Instruction(a), Self::Instruction(b)) => a == b,
            (Self::Macro(a), Self::Macro(b)) => a == b,
            (Self::Raw(a), Self::Raw(b)) => a == b,
            (Self::Data(a), Self::Data(b)) => a == b,
            _ => false,
        }
    }
}

impl<I: Isa> Eq for RewriteOp<I> {}

impl<I: Isa> Debug for RewriteOp<I> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Instruction(i) => f.debug_tuple("Instruction").field(i).finish(),
            Self::Macro(m) => f.debug_tuple("Macro").field(m).finish(),
            Self::Raw(b) => f.debug_tuple("Raw").field(b).finish(),
            Self::Data(d) => f.debug_tuple("Data").field(d).finish(),
        }
    }
}

/// A multi-instruction idiom recognised at lift time.
pub struct MacroOp<I: Isa> {
    /// Which idiom.
    pub kind: I::MacroKind,
    /// The register the idiom computes into.
    pub register: I::Register,
    /// The address the idiom refers to.
    pub target: Target,
    /// The instructions it was fused from, in order.
    pub original_instructions: Vec<RewriteInstruction<I>>,
    /// Their source addresses.
    pub original_addresses: Vec<u64>,
}

impl<I: Isa> Clone for MacroOp<I> {
    fn clone(&self) -> Self {
        Self {
            kind: self.kind,
            register: self.register.clone(),
            target: self.target,
            original_instructions: self.original_instructions.clone(),
            original_addresses: self.original_addresses.clone(),
        }
    }
}

impl<I: Isa> PartialEq for MacroOp<I> {
    fn eq(&self, other: &Self) -> bool {
        self.kind == other.kind
            && self.register == other.register
            && self.target == other.target
            && self.original_instructions == other.original_instructions
            && self.original_addresses == other.original_addresses
    }
}

impl<I: Isa> Eq for MacroOp<I> {}

impl<I: Isa> Debug for MacroOp<I> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MacroOp")
            .field("kind", &self.kind)
            .field("register", &self.register)
            .field("target", &self.target)
            .field("original_instructions", &self.original_instructions)
            .field("original_addresses", &self.original_addresses)
            .finish()
    }
}

impl<I: RewriteBackend> RewriteOp<I> {
    /// Bytes this op occupies in the *source*: the true decoded length
    /// recorded at lift time (the ISA's mnemonic-derived estimate for
    /// synthesized instructions). Use it to slice or account for source
    /// bytes; consecutive lifted ops tile the source exactly.
    pub fn source_byte_size(&self) -> u64 {
        match self {
            Self::Instruction(insn) => insn.source_byte_size(),
            Self::Macro(macro_op) => I::macro_source_size(&macro_op.original_instructions),
            Self::Raw(bytes) => bytes.len() as u64,
            Self::Data(data) => data.bytes.len() as u64,
        }
    }

    /// Bytes the layout pass reserves for this op in the *output*. Equal
    /// to [`Self::source_byte_size`] except where re-emission changes the
    /// encoding size (x86 direct branches, always re-emitted as rel32).
    pub fn layout_byte_size(&self) -> u64 {
        match self {
            Self::Instruction(insn) => insn.layout_byte_size(),
            Self::Macro(macro_op) => I::macro_layout_size(&macro_op.original_instructions),
            Self::Raw(bytes) => bytes.len() as u64,
            Self::Data(data) => data.bytes.len() as u64,
        }
    }

    /// Source address of the op (the first instruction's, for a macro).
    pub fn first_original_address(&self) -> Option<u64> {
        match self {
            Self::Instruction(insn) => insn.original_address,
            Self::Macro(macro_op) => macro_op.original_addresses.first().copied(),
            Self::Raw(_) => None,
            Self::Data(data) => data.original_address,
        }
    }

    /// Whether the op was lifted from `address` (any of a macro's
    /// instructions counts).
    pub fn matches_source_address(&self, address: u64) -> bool {
        match self {
            Self::Instruction(insn) => insn.original_address == Some(address),
            Self::Macro(macro_op) => macro_op.original_addresses.contains(&address),
            Self::Raw(_) => false,
            Self::Data(data) => data.original_address == Some(address),
        }
    }
}

impl<I: Isa> RewriteInstruction<I> {
    /// Whether any operand is a symbolic branch or page target.
    pub fn has_pc_relative_operand(&self) -> bool {
        self.operands.iter().any(|operand| {
            matches!(
                operand,
                RewriteOperand::Branch(_) | RewriteOperand::Page(_) | RewriteOperand::Data(_)
            )
        })
    }

    /// The first symbolic branch or page target, if any.
    pub fn pc_relative_target(&self) -> Option<Target> {
        self.operands.iter().find_map(|operand| match operand {
            RewriteOperand::Branch(t) | RewriteOperand::Page(t) | RewriteOperand::Data(t) => {
                Some(*t)
            }
            _ => None,
        })
    }
}
