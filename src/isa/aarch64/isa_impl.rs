//! [`Isa`] implementation for AArch64.

use super::{
    encode_instruction, invert_conditional_branch, pcrel_range_bytes, Aarch64Mnemonic,
    DecodedOperand, EncodeError, InstructionTemplate, Register,
};
use crate::container::{Container, RelocationKind, SectionId};
use crate::isa::ir::{
    MacroOp, RewriteBlock, RewriteInstruction, RewriteOp, RewriteOperand, Target,
};
use crate::isa::{
    FusionRelocationInfo, Isa, IsaEncodeOutput, MacroEmitError, MacroEmittedRelocation, PcRelKind,
    PcRelOperandError, RewriteBackend, WidenedPcRelDataError,
};
use crate::mc::BasicBlockId;
use std::collections::HashMap;

/// Marker type implementing [`Isa`] for AArch64.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash)]
pub struct Aarch64Isa;

/// AArch64-specific macro-fusion kinds.
#[derive(Debug, Copy, Clone, Eq, PartialEq, Hash)]
#[non_exhaustive]
pub enum AarchMacroKind {
    /// `adrp Rd, page; add Rd, Rd, #lo12` — compute the
    /// absolute address of `target`.
    LoadAddress,
    /// `adrp Rd, page; ldr/str Rd', [Rn, #lo12]` — load
    /// from or store to `target`.
    AccessValue,
}

impl Isa for Aarch64Isa {
    type Mnemonic = Aarch64Mnemonic;
    type Register = Register;
    type Operand = DecodedOperand;
    type EncodeError = EncodeError;
    type MacroKind = AarchMacroKind;
    type DecodedInstruction = super::DecodedInstruction;

    fn runs_on(architecture: crate::container::Architecture) -> bool {
        architecture == crate::container::Architecture::Aarch64
    }

    fn decoded_address(insn: &Self::DecodedInstruction) -> u64 {
        insn.address
    }

    fn decoded_mnemonic(insn: &Self::DecodedInstruction) -> Self::Mnemonic {
        insn.mnemonic
    }

    fn decoded_operands(insn: &Self::DecodedInstruction) -> &[Self::Operand] {
        &insn.operands
    }

    fn decode(address: u64, bytes: &[u8]) -> Option<Self::DecodedInstruction> {
        let word = u32::from_le_bytes(bytes.get(0..4)?.try_into().ok()?);
        super::decode_instruction(address, word).ok()
    }

    fn pcrel_kind(operand: &Self::Operand) -> Option<(PcRelKind, u64)> {
        match operand {
            DecodedOperand::BranchTarget(addr) => Some((PcRelKind::Branch, *addr)),
            DecodedOperand::PageTarget(addr) => Some((PcRelKind::Page, *addr)),
            _ => None,
        }
    }

    fn substitute_pcrel(operand: &Self::Operand, address: u64) -> Self::Operand {
        match operand {
            DecodedOperand::BranchTarget(_) => DecodedOperand::BranchTarget(address),
            DecodedOperand::PageTarget(_) => DecodedOperand::PageTarget(address),
            other => other.clone(),
        }
    }

    fn make_pcrel_operand(
        kind: PcRelKind,
        address: u64,
    ) -> Result<Self::Operand, PcRelOperandError> {
        match kind {
            PcRelKind::Branch => Ok(DecodedOperand::BranchTarget(address)),
            PcRelKind::Page => Ok(DecodedOperand::PageTarget(address)),
            PcRelKind::Data => Err(PcRelOperandError::UnsupportedKind(kind)),
        }
    }

    fn pcrel_range_bytes(mnemonic: Self::Mnemonic) -> Option<i64> {
        pcrel_range_bytes(mnemonic)
    }

    fn invert_conditional_branch(mnemonic: Self::Mnemonic) -> Option<Self::Mnemonic> {
        invert_conditional_branch(mnemonic)
    }

    fn widened_conditional_size() -> u64 {
        8
    }

    fn widened_conditional_range() -> i64 {
        128 * 1024 * 1024
    }

    fn encode(
        mnemonic: Self::Mnemonic,
        operands: &[Self::Operand],
        address: u64,
    ) -> Result<IsaEncodeOutput, Self::EncodeError> {
        let template = InstructionTemplate {
            address,
            mnemonic,
            operands: operands.to_vec(),
        };
        let word = encode_instruction(&template)?;
        Ok(IsaEncodeOutput {
            bytes: word.to_le_bytes().to_vec(),
        })
    }

    fn encode_widened_conditional(
        mnemonic: Self::Mnemonic,
        operands_template: &[Self::Operand],
        here: u64,
        far_target: u64,
    ) -> Result<IsaEncodeOutput, Self::EncodeError> {
        let inverted =
            invert_conditional_branch(mnemonic).expect("widening called on non-conditional branch");
        let skip = here.wrapping_add(8);
        // Build the inverted-cond instruction targeting skip.
        let mut inv_operands: Vec<DecodedOperand> = operands_template
            .iter()
            .map(|o| match o {
                DecodedOperand::BranchTarget(_) => DecodedOperand::BranchTarget(skip),
                other => other.clone(),
            })
            .collect();
        // If the original had no BranchTarget operand at all,
        // append one so the encoder has a target. (AArch64
        // conditional branches always carry one, so this is
        // defensive.)
        if !inv_operands
            .iter()
            .any(|o| matches!(o, DecodedOperand::BranchTarget(_)))
        {
            inv_operands.push(DecodedOperand::BranchTarget(skip));
        }
        let inverted_word = encode_instruction(&InstructionTemplate {
            address: here,
            mnemonic: inverted,
            operands: inv_operands,
        })?;
        let far_word = encode_instruction(&InstructionTemplate {
            address: here.wrapping_add(4),
            mnemonic: Aarch64Mnemonic::B,
            operands: vec![DecodedOperand::BranchTarget(far_target)],
        })?;
        let mut bytes = Vec::with_capacity(8);
        bytes.extend_from_slice(&inverted_word.to_le_bytes());
        bytes.extend_from_slice(&far_word.to_le_bytes());
        Ok(IsaEncodeOutput { bytes })
    }

    fn is_widenable_pcrel_data(mnemonic: Self::Mnemonic) -> bool {
        mnemonic == Aarch64Mnemonic::Adr
    }

    fn widened_pcrel_data_size() -> u64 {
        // adrp + add
        8
    }

    fn widened_pcrel_data_range() -> i64 {
        // adrp: signed imm21 page count (±2^20 pages) scaled by
        // 4096 → ±2^32 bytes; the trailing add covers the
        // within-page offset exactly.
        1i64 << 32
    }

    fn encode_widened_pcrel_data(
        mnemonic: Self::Mnemonic,
        operands_template: &[Self::Operand],
        here: u64,
        far_target: u64,
    ) -> Result<IsaEncodeOutput, WidenedPcRelDataError<Self::EncodeError>> {
        if mnemonic != Aarch64Mnemonic::Adr {
            return Err(WidenedPcRelDataError::UnsupportedMnemonic);
        }
        // The original adr is `adr <Xd>, <target>` — the
        // destination register is operand 0. Reuse it verbatim
        // so the widened sequence writes the same register.
        let register = operands_template
            .first()
            .filter(|o| matches!(o, DecodedOperand::Register(_)))
            .cloned()
            .ok_or(WidenedPcRelDataError::InvalidOperandTemplate)?;
        let page = far_target & !0xfff;
        let page_offset = (far_target & 0xfff) as i64;
        let adrp_word = encode_instruction(&InstructionTemplate {
            address: here,
            mnemonic: Aarch64Mnemonic::Adrp,
            operands: vec![register.clone(), DecodedOperand::PageTarget(page)],
        })
        .map_err(WidenedPcRelDataError::Encode)?;
        let add_word = encode_instruction(&InstructionTemplate {
            address: here.wrapping_add(4),
            mnemonic: Aarch64Mnemonic::Add,
            operands: vec![
                register.clone(),
                register,
                DecodedOperand::Immediate(page_offset),
            ],
        })
        .map_err(WidenedPcRelDataError::Encode)?;
        let mut bytes = Vec::with_capacity(8);
        bytes.extend_from_slice(&adrp_word.to_le_bytes());
        bytes.extend_from_slice(&add_word.to_le_bytes());
        Ok(IsaEncodeOutput { bytes })
    }

    fn relocation_kind_for(mnemonic: Self::Mnemonic, kind: PcRelKind) -> Option<RelocationKind> {
        match kind {
            PcRelKind::Page => match mnemonic {
                Aarch64Mnemonic::Adrp => Some(RelocationKind::AdrpPage21),
                _ => None,
            },
            PcRelKind::Data => None,
            PcRelKind::Branch => match mnemonic {
                Aarch64Mnemonic::B | Aarch64Mnemonic::Bl => Some(RelocationKind::Branch26),
                Aarch64Mnemonic::Beq
                | Aarch64Mnemonic::Bne
                | Aarch64Mnemonic::Bcs
                | Aarch64Mnemonic::Bcc
                | Aarch64Mnemonic::Bmi
                | Aarch64Mnemonic::Bpl
                | Aarch64Mnemonic::Bvs
                | Aarch64Mnemonic::Bvc
                | Aarch64Mnemonic::Bhi
                | Aarch64Mnemonic::Bls
                | Aarch64Mnemonic::Bge
                | Aarch64Mnemonic::Blt
                | Aarch64Mnemonic::Bgt
                | Aarch64Mnemonic::Ble
                | Aarch64Mnemonic::Cbz
                | Aarch64Mnemonic::Cbnz => Some(RelocationKind::Branch19),
                Aarch64Mnemonic::Tbz | Aarch64Mnemonic::Tbnz => Some(RelocationKind::Branch14),
                _ => None,
            },
        }
    }

    fn is_pc_relative_relocation(kind: RelocationKind) -> bool {
        matches!(
            kind,
            RelocationKind::Branch26
                | RelocationKind::Branch19
                | RelocationKind::Branch14
                | RelocationKind::AdrpPage21
        )
    }

    fn is_lift_relevant_relocation(kind: RelocationKind) -> bool {
        matches!(
            kind,
            RelocationKind::Branch26
                | RelocationKind::Branch19
                | RelocationKind::Branch14
                | RelocationKind::AdrpPage21
                | RelocationKind::AddPageOffset12
                | RelocationKind::LoadStorePageOffset12 { .. }
        )
    }

    // instruction_source_size + macro_source_size: defaults
    // are correct for AArch64 (4 bytes per instruction).
}

impl RewriteBackend for Aarch64Isa {
    fn fuse_macros(
        instructions: Vec<RewriteInstruction<Self>>,
        block_at_address: &HashMap<u64, BasicBlockId>,
        container: Option<&Container>,
        relocations: &HashMap<u64, FusionRelocationInfo>,
    ) -> Vec<RewriteOp<Self>> {
        super::fusion::fuse_macros(instructions, block_at_address, container, relocations)
    }

    fn emit_macro(
        macro_op: &MacroOp<Self>,
        here: u64,
        block_addresses: &[u64],
        container: Option<&Container>,
        current_section: Option<SectionId>,
        bytes: &mut Vec<u8>,
        relocations: &mut Vec<MacroEmittedRelocation>,
    ) -> Result<(), MacroEmitError<Self::EncodeError>> {
        super::macro_emit::emit_macro(
            macro_op,
            here,
            block_addresses,
            container,
            current_section,
            bytes,
            relocations,
        )
    }
}

// Suppress unused-import lint for crate::isa::ir types
// the trait impl re-exports indirectly.
#[allow(dead_code)]
fn _phantom_use(
    _b: RewriteBlock<Aarch64Isa>,
    _o: RewriteOperand<Aarch64Isa>,
    _t: Target,
    _m: MacroOp<Aarch64Isa>,
) {
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn widened_pcrel_data_rejects_wrong_mnemonic_without_panicking() {
        let err = Aarch64Isa::encode_widened_pcrel_data(Aarch64Mnemonic::Add, &[], 0x1000, 0x2000)
            .expect_err("only adr widens to adrp+add");
        assert!(matches!(err, WidenedPcRelDataError::UnsupportedMnemonic));
    }

    #[test]
    fn widened_pcrel_data_rejects_missing_register_template_without_panicking() {
        let err = Aarch64Isa::encode_widened_pcrel_data(Aarch64Mnemonic::Adr, &[], 0x1000, 0x2000)
            .expect_err("the widened sequence needs the original destination register");
        assert!(matches!(err, WidenedPcRelDataError::InvalidOperandTemplate));
    }
}
