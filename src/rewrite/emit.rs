//! Emit a laid-out [`RewritePlan`] back into bytes.
//!
//! Generic over [`RewriteBackend`] — encoding and widening sequences come from
//! [`Isa`], while macro emission delegates to the backend extension.

use crate::container::{Container, RelocationKind, SectionId, SectionKind, SymbolId};
use crate::isa::{
    MacroEmitError, MacroEmittedRelocation, PcRelKind, PcRelOperandError, RewriteBackend,
};
use crate::rewrite::ir::{
    ConstantId, MacroOp, RewriteInstruction, RewriteOp, RewriteOperand, Target,
};
use crate::rewrite::layout::{EmitStrategy, Layout, LayoutError};
use crate::rewrite::plan::RewritePlan;
use std::collections::HashMap;

/// A fix-up the rewriter wants the linker to apply.
#[derive(Debug, Clone, Eq, PartialEq, Hash)]
pub struct EmittedRelocation {
    /// Byte offset in the emitted bytes.
    pub offset: u64,
    /// The fix-up to apply.
    pub kind: RelocationKind,
    /// The symbol it refers to.
    pub symbol: SymbolId,
    /// Constant added to the symbol's address.
    pub addend: i64,
}

impl From<MacroEmittedRelocation> for EmittedRelocation {
    fn from(r: MacroEmittedRelocation) -> Self {
        Self {
            offset: r.offset,
            kind: r.kind,
            symbol: r.symbol,
            addend: r.addend,
        }
    }
}

/// Bytes produced by the emit pass plus any relocations the
/// linker needs.
#[derive(Debug, Clone, Eq, PartialEq, Default)]
pub struct EmitOutput {
    /// The emitted machine code.
    pub bytes: Vec<u8>,
    /// Fix-ups the emitted code still needs (references to undefined symbols
    /// in relocatable output).
    pub relocations: Vec<EmittedRelocation>,
}

#[derive(Debug, Clone, Eq, PartialEq)]
/// Why [`emit`] failed.
#[non_exhaustive]
pub enum EmitError {
    /// An instruction couldn't be encoded.
    Encode(String),
    /// A target couldn't be resolved.
    Layout(LayoutError),
    /// Widening was requested for a mnemonic that has no
    /// inversion — should not happen for well-formed plans.
    InvalidWidening,
    /// Widened sequence had no branch target operand.
    MissingWideningTarget,
    /// Instruction targets an undefined symbol but its
    /// mnemonic / kind has no relocation mapping.
    NoRelocationForMnemonic,
    /// Macro op malformed (wrong number of original
    /// instructions, etc.).
    MalformedMacro,
    /// A symbolic operand asked for a PC-relative form the instruction set
    /// does not have (for example a page operand outside AArch64).
    UnsupportedPcRelOperand(PcRelOperandError),
    /// An op emitted a different number of bytes than layout reserved for
    /// it. Every later address would be wrong (while the output still
    /// disassembles cleanly), so emit refuses instead.
    SizeMismatch {
        /// Address of the op.
        address: u64,
        /// Bytes layout reserved.
        reserved: u64,
        /// Bytes it emitted.
        emitted: u64,
    },
}

impl std::fmt::Display for EmitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Encode(message) => write!(f, "can't encode instruction: {message}"),
            Self::Layout(_) => write!(f, "can't resolve a target"),
            Self::InvalidWidening => write!(f, "widening requested for a branch with no inverse"),
            Self::MissingWideningTarget => write!(f, "widened branch has no target operand"),
            Self::NoRelocationForMnemonic => {
                write!(
                    f,
                    "undefined-symbol reference with no relocation for its instruction"
                )
            }
            Self::MalformedMacro => write!(f, "malformed macro op"),
            Self::UnsupportedPcRelOperand(err) => write!(f, "{err}"),
            Self::SizeMismatch {
                address,
                reserved,
                emitted,
            } => write!(
                f,
                "op at {address:#x} emitted {emitted} bytes, but layout reserved {reserved}",
            ),
        }
    }
}

impl std::error::Error for EmitError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Layout(e) => Some(e),
            Self::UnsupportedPcRelOperand(e) => Some(e),
            _ => None,
        }
    }
}

impl<E: std::fmt::Debug> From<MacroEmitError<E>> for EmitError {
    fn from(e: MacroEmitError<E>) -> Self {
        match e {
            MacroEmitError::Encode(inner) => EmitError::Encode(format!("{inner:?}")),
            MacroEmitError::Malformed => EmitError::MalformedMacro,
            MacroEmitError::NoRelocationForMnemonic => EmitError::NoRelocationForMnemonic,
        }
    }
}

impl From<LayoutError> for EmitError {
    fn from(error: LayoutError) -> Self {
        EmitError::Layout(error)
    }
}

/// Emit `plan` according to `layout`. Returns the byte stream
/// that should land at `layout.base_address` plus any
/// relocations the rewriter needs the linker to apply.
pub fn emit<I: RewriteBackend>(
    plan: &RewritePlan<I>,
    layout: &Layout,
    container: Option<&Container>,
) -> Result<EmitOutput, EmitError> {
    let mut output = EmitOutput {
        bytes: Vec::with_capacity(layout.total_size as usize),
        relocations: Vec::new(),
    };

    let current_section = container.and_then(|container| {
        container
            .sections
            .iter()
            .find(|section| section.size > 0 && section.address == layout.base_address)
            .map(|section| section.id)
    });

    for (block_index, block) in plan.blocks.iter().enumerate() {
        for (op_index, op) in block.ops.iter().enumerate() {
            let instr_layout = layout.instruction_layouts[block_index][op_index];
            let start = output.bytes.len();
            match op {
                RewriteOp::Instruction(instruction) => {
                    emit_instruction::<I>(
                        instruction,
                        instr_layout,
                        &layout.block_addresses,
                        &layout.constant_addresses,
                        container,
                        current_section,
                        &mut output,
                    )?;
                }
                RewriteOp::Macro(macro_op) => {
                    emit_macro::<I>(
                        macro_op,
                        instr_layout.address,
                        &layout.block_addresses,
                        container,
                        current_section,
                        &mut output,
                    )?;
                }
                // Pre-encoded position-independent bytes: copied verbatim, no
                // relocations (see `RewriteOp::Raw`).
                RewriteOp::Raw(bytes) => output.bytes.extend_from_slice(bytes),
                RewriteOp::Data(data) => output.bytes.extend_from_slice(&data.bytes),
            }
            let emitted = (output.bytes.len() - start) as u64;
            if emitted != instr_layout.size {
                return Err(EmitError::SizeMismatch {
                    address: instr_layout.address,
                    reserved: instr_layout.size,
                    emitted,
                });
            }
        }
    }

    Ok(output)
}

fn emit_instruction<I: RewriteBackend>(
    instruction: &RewriteInstruction<I>,
    instr_layout: crate::rewrite::layout::InstructionLayout,
    block_addresses: &[u64],
    constant_addresses: &HashMap<ConstantId, u64>,
    container: Option<&Container>,
    current_section: Option<SectionId>,
    output: &mut EmitOutput,
) -> Result<(), EmitError> {
    let reloc = needs_relocation::<I>(instruction, container, current_section);

    // An unmodified instruction re-emitted in its own section at its original
    // address is copied verbatim from the source bytes rather than re-encoded.
    // Re-encoding from operands is lossy (extended-register addressing, some
    // FP/SIMD forms, alias encodings), and an unchanged PC-relative reference
    // (e.g. an `adrp` into another section) must not be turned into a relocation
    // the final image has no linker to apply. In a *relocatable* object, though,
    // a reference that needs a relocation must keep it (the object gets
    // relinked), so only skip verbatim for that case.
    let is_relocatable =
        container.is_some_and(|c| matches!(c.kind, crate::container::ContainerKind::Relocatable));
    if !(is_relocatable && reloc.is_some()) && instr_layout.strategy == EmitStrategy::Normal {
        if let Some(raw) = verbatim_bytes::<I>(
            instruction,
            instr_layout.address,
            instr_layout.size,
            block_addresses,
            constant_addresses,
            container,
        ) {
            output.bytes.extend_from_slice(&raw);
            return Ok(());
        }
    }

    if let Some((symbol_id, kind)) = reloc {
        return emit_with_relocation::<I>(
            instruction,
            instr_layout.address,
            symbol_id,
            kind,
            output,
        );
    }

    match instr_layout.strategy {
        EmitStrategy::Normal => {
            let operands =
                lower_operands::<I>(instruction, block_addresses, constant_addresses, container)?;
            let out = I::encode_sized(
                instruction.mnemonic,
                &operands,
                instr_layout.address,
                instr_layout.size,
            )
            .map_err(|e| EmitError::Encode(format!("{e:?}")))?;
            output.bytes.extend_from_slice(&out.bytes);
        }
        EmitStrategy::InvertedConditional => {
            // Find the original branch target and resolve it.
            let target = instruction
                .pc_relative_target()
                .ok_or(EmitError::MissingWideningTarget)?;
            let target_address = crate::rewrite::layout::resolve_target_with_constants(
                target,
                block_addresses,
                constant_addresses,
                container,
            )?;
            // Build a placeholder operand list — the trait's
            // widening encoder will substitute the inner
            // branch's target.
            let operands_template = lower_operands_with_placeholder::<I>(instruction);
            let out = I::encode_widened_conditional(
                instruction.mnemonic,
                &operands_template,
                instr_layout.address,
                target_address,
            )
            .map_err(|e| EmitError::Encode(format!("{e:?}")))?;
            output.bytes.extend_from_slice(&out.bytes);
        }
        EmitStrategy::WidenedPcRelData => {
            let target = instruction
                .pc_relative_target()
                .ok_or(EmitError::MissingWideningTarget)?;
            let target_address = crate::rewrite::layout::resolve_target_with_constants(
                target,
                block_addresses,
                constant_addresses,
                container,
            )?;
            let operands_template = lower_operands_with_placeholder::<I>(instruction);
            let out = I::encode_widened_pcrel_data(
                instruction.mnemonic,
                &operands_template,
                instr_layout.address,
                target_address,
            )
            .map_err(|e| EmitError::Encode(format!("{e:?}")))?;
            output.bytes.extend_from_slice(&out.bytes);
        }
    }
    Ok(())
}

/// If `instruction` is unmodified — its IR matches the original bytes at
/// `original_address`, which lie in the section currently being re-emitted —
/// return those original bytes for the emitter to copy verbatim. Returns `None`
/// when the instruction was changed, originates elsewhere, or can't be placed at
/// `emit_addr` without invalidating a PC-relative field; the caller then
/// re-encodes from operands.
fn verbatim_bytes<I: RewriteBackend>(
    instruction: &RewriteInstruction<I>,
    emit_addr: u64,
    reserved: u64,
    block_addresses: &[u64],
    constant_addresses: &HashMap<ConstantId, u64>,
    container: Option<&Container>,
) -> Option<Vec<u8>> {
    let orig_addr = instruction.original_address?;
    let container = container?;
    // Source bytes must come from an executable section — guards against a
    // synthesized instruction whose (bogus, often low) original address happens
    // to resolve into some data section. Code copied from another text address
    // (e.g. a relocated function body) is fine: the decode + operand check below
    // confirms the bytes really are this instruction.
    let sid = container.section_for_address(orig_addr)?;
    let section = container.section(sid);
    if section.kind != SectionKind::Text {
        return None;
    }
    let off = usize::try_from(orig_addr.checked_sub(section.address)?).ok()?;
    let tail = section.bytes.get(off..)?;
    let Some(decoded) = I::decode(orig_addr, tail) else {
        // The source word doesn't decode (an instruction outside the decoder's
        // coverage that a tolerant lift carried as a placeholder). At its own
        // unchanged address its original bytes ARE the correct emission — copy
        // them verbatim. Only safe at the original address: a relocated copy of
        // an undecodable word can't be checked for position-independence.
        if orig_addr != emit_addr {
            return None;
        }
        // The placeholder carries the ISA's instruction width via its mnemonic
        // (a fixed-width `Nop` on the AArch64 tolerant path → 4 bytes).
        let size = I::instruction_source_size(instruction.mnemonic) as usize;
        return tail.get(..size).map(<[u8]>::to_vec);
    };

    // Unmodified: same mnemonic and every operand still matches the original.
    if I::decoded_mnemonic(&decoded) != instruction.mnemonic {
        return None;
    }
    let decoded_ops = I::decoded_operands(&decoded);
    if decoded_ops.len() != instruction.operands.len() {
        return None;
    }
    // A branch whose target moved by exactly as much as the branch itself
    // (both inside code that moved as a whole) keeps its displacement, so
    // its original encoding is still correct at the new address.
    let delta = emit_addr.wrapping_sub(orig_addr);
    let mut displacement_preserved = false;
    for (d, r) in decoded_ops.iter().zip(&instruction.operands) {
        let matches = match r {
            // A plain operand must be byte-for-byte the same as decoded.
            RewriteOperand::Decoded(o) => o == d,
            // A symbolic branch/page is unmodified iff it still points where the
            // original instruction did — the lift symbolized it from this very
            // PC-relative target. (A pass that retargeted it, e.g. a trampoline
            // `b stub`, resolves elsewhere and falls through to re-encode.)
            RewriteOperand::Branch(t) => match (
                I::pcrel_kind(d),
                crate::rewrite::layout::resolve_target_with_constants(
                    *t,
                    block_addresses,
                    constant_addresses,
                    Some(container),
                ),
            ) {
                (Some((PcRelKind::Branch, abs)), Ok(now)) if now == abs => true,
                (Some((PcRelKind::Branch, abs)), Ok(now)) if now == abs.wrapping_add(delta) => {
                    displacement_preserved = true;
                    true
                }
                _ => false,
            },
            RewriteOperand::Data(t) => match (
                I::pcrel_kind(d),
                crate::rewrite::layout::resolve_target_with_constants(
                    *t,
                    block_addresses,
                    constant_addresses,
                    Some(container),
                ),
            ) {
                (Some((PcRelKind::Data, abs)), Ok(now)) if now == abs => true,
                (Some((PcRelKind::Data, abs)), Ok(now)) if now == abs.wrapping_add(delta) => {
                    displacement_preserved = true;
                    true
                }
                _ => false,
            },
            RewriteOperand::Page(t) => matches!(I::pcrel_kind(d), Some((PcRelKind::Page, abs))
                if crate::rewrite::layout::resolve_target_with_constants(
                    *t,
                    block_addresses,
                    constant_addresses,
                    Some(container),
                ).ok() == Some(abs)),
        };
        if !matches {
            return None;
        }
    }

    // Copy exactly the source instruction. If layout reserved a different
    // size for it (an x86 branch relaxed to rel32), the original bytes
    // don't fill the slot: re-encode instead.
    let size = I::decoded_size(&decoded);
    if reserved != size {
        return None;
    }
    let source = tail.get(..size as usize)?;

    // Same address, or a branch whose displacement is unchanged: the
    // original encoding is still valid. Otherwise the ISA decides
    // (position-independent code copies as-is; x86 re-encodes RIP-relative
    // memory operands for the new address).
    if orig_addr == emit_addr || displacement_preserved {
        return Some(source.to_vec());
    }
    I::relocate_unmodified(&decoded, source, emit_addr)
}

fn emit_macro<I: RewriteBackend>(
    macro_op: &MacroOp<I>,
    here: u64,
    block_addresses: &[u64],
    container: Option<&Container>,
    current_section: Option<SectionId>,
    output: &mut EmitOutput,
) -> Result<(), EmitError> {
    let mut macro_relocations = Vec::new();
    let bytes_offset = output.bytes.len() as u64;
    I::emit_macro(
        macro_op,
        here,
        block_addresses,
        container,
        current_section,
        &mut output.bytes,
        &mut macro_relocations,
    )?;
    // Adjust relocation offsets to be absolute within the
    // output stream (the trait impl recorded them relative to
    // its bytes view, which matches output.bytes since we
    // share the buffer).
    for rel in macro_relocations {
        output.relocations.push(EmittedRelocation::from(rel));
    }
    let _ = bytes_offset; // silence warning if unused.
    Ok(())
}

fn needs_relocation<I: RewriteBackend>(
    instruction: &RewriteInstruction<I>,
    container: Option<&Container>,
    current_section: Option<SectionId>,
) -> Option<(SymbolId, PcRelKind)> {
    let container = container?;
    for operand in &instruction.operands {
        let (target, kind) = match operand {
            RewriteOperand::Branch(target) => (*target, PcRelKind::Branch),
            RewriteOperand::Page(target) => (*target, PcRelKind::Page),
            RewriteOperand::Data(target) => (*target, PcRelKind::Data),
            _ => continue,
        };
        if let Target::Symbol(id) = target {
            if symbol_needs_relocation(container, id, current_section) {
                return Some((id, kind));
            }
        }
    }
    None
}

/// True when emit must produce a relocation for a
/// `Target::Symbol(id)` rather than fold the symbol's address
/// into a displacement.
pub(crate) fn symbol_needs_relocation(
    container: &Container,
    id: SymbolId,
    current_section: Option<SectionId>,
) -> bool {
    use crate::container::SymbolKind;
    let symbol = container.symbol(id);
    if symbol.is_undefined {
        // An undefined import is callable without a relocation when the image
        // carries an in-range trampoline for it: an ELF PLT stub or a Mach-O
        // `__stubs` entry. `callable_address_of_symbol` folds the branch to that
        // trampoline's address (in the original text range, so in branch range),
        // which is what lets a relocated body keep calling libc. Final images have
        // no subsequent linker, so a deferred relocation would never be applied —
        // folding is the only correct option.
        let has_stub = container
            .elf_image
            .as_ref()
            .is_some_and(|img| img.plt_stubs.contains_key(&id))
            || container
                .macho_image
                .as_ref()
                .is_some_and(|img| img.stubs.contains_key(&id));
        return !has_stub;
    }
    // Appended code (e.g. via `add_function_from_plan`) has no owning section:
    // it's being folded into a final, fully-linked image with no subsequent
    // linker, so every defined reference — including section-relative ones like
    // an `adrp` into `.rodata` — must be folded to its address, not emitted as a
    // relocation that nothing will apply.
    let Some(current) = current_section else {
        return false;
    };
    if symbol.kind == SymbolKind::Section {
        return true;
    }
    let Some(symbol_section) = symbol.section else {
        return false;
    };
    if symbol_section == current {
        return false;
    }
    let current_section_address = container
        .sections
        .iter()
        .find(|s| s.id == current)
        .map(|s| s.address)
        .unwrap_or(0);
    current_section_address == 0
}

fn emit_with_relocation<I: RewriteBackend>(
    instruction: &RewriteInstruction<I>,
    here: u64,
    symbol: SymbolId,
    kind: PcRelKind,
    output: &mut EmitOutput,
) -> Result<(), EmitError> {
    let reloc_kind = I::relocation_kind_for(instruction.mnemonic, kind)
        .ok_or(EmitError::NoRelocationForMnemonic)?;

    // Encode with the operand pointing back at `here` so the
    // displacement is zero. Linker fills in the real value.
    let operands: Vec<I::Operand> = instruction
        .operands
        .iter()
        .map(|operand| match operand {
            RewriteOperand::Decoded(d) => Ok(d.clone()),
            RewriteOperand::Branch(_) => I::make_pcrel_operand(PcRelKind::Branch, here),
            RewriteOperand::Page(_) => I::make_pcrel_operand(PcRelKind::Page, here & !0xfff),
            RewriteOperand::Data(_) => I::make_pcrel_operand(PcRelKind::Data, here),
        })
        .collect::<Result<_, _>>()
        .map_err(EmitError::UnsupportedPcRelOperand)?;

    let out = I::encode(instruction.mnemonic, &operands, here)
        .map_err(|e| EmitError::Encode(format!("{e:?}")))?;
    let offset = output.bytes.len() as u64;
    output.bytes.extend_from_slice(&out.bytes);
    output.relocations.push(EmittedRelocation {
        offset,
        kind: reloc_kind,
        symbol,
        addend: 0,
    });
    Ok(())
}

fn lower_operands<I: RewriteBackend>(
    instruction: &RewriteInstruction<I>,
    block_addresses: &[u64],
    constant_addresses: &HashMap<ConstantId, u64>,
    container: Option<&Container>,
) -> Result<Vec<I::Operand>, EmitError> {
    let mut out = Vec::with_capacity(instruction.operands.len());
    for operand in &instruction.operands {
        out.push(lower_operand::<I>(
            operand,
            block_addresses,
            constant_addresses,
            container,
        )?);
    }
    Ok(out)
}

fn lower_operand<I: RewriteBackend>(
    operand: &RewriteOperand<I>,
    block_addresses: &[u64],
    constant_addresses: &HashMap<ConstantId, u64>,
    container: Option<&Container>,
) -> Result<I::Operand, EmitError> {
    match operand {
        RewriteOperand::Decoded(d) => Ok(d.clone()),
        RewriteOperand::Branch(target) => {
            let address = crate::rewrite::layout::resolve_target_with_constants(
                *target,
                block_addresses,
                constant_addresses,
                container,
            )?;
            I::make_pcrel_operand(PcRelKind::Branch, address)
                .map_err(EmitError::UnsupportedPcRelOperand)
        }
        RewriteOperand::Page(target) => {
            let address = crate::rewrite::layout::resolve_target_with_constants(
                *target,
                block_addresses,
                constant_addresses,
                container,
            )?;
            I::make_pcrel_operand(PcRelKind::Page, address)
                .map_err(EmitError::UnsupportedPcRelOperand)
        }
        RewriteOperand::Data(target) => {
            let address = crate::rewrite::layout::resolve_target_with_constants(
                *target,
                block_addresses,
                constant_addresses,
                container,
            )?;
            I::make_pcrel_operand(PcRelKind::Data, address)
                .map_err(EmitError::UnsupportedPcRelOperand)
        }
    }
}

fn lower_operands_with_placeholder<I: RewriteBackend>(
    instruction: &RewriteInstruction<I>,
) -> Vec<I::Operand> {
    instruction
        .operands
        .iter()
        .filter_map(|o| match o {
            RewriteOperand::Decoded(d) => Some(d.clone()),
            _ => None,
        })
        .collect()
}
