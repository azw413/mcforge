//! Architecture-neutral decoded-instruction façade for ARMv7 ARM and Thumb.
//!
//! The ARMv7 backend's operand model does not yet retain immediate widths or
//! complete memory-address structure, so the immediate and explicit-register
//! projections here are intentionally conservative. Exact encoded bytes are
//! still recovered from the retained raw instruction words in memory order.

use std::borrow::Cow;

use super::arm::ArmDecodedInstruction;
use super::format_decode::thumb_expand_imm;
use super::operand::{DecodedOperand, Register, RegisterClass};
use super::sweep::ThumbDecodedInstruction;
use super::table::ThumbWidth;
use crate::mc::{
    DecodedInstructionView, EncodedBytes, ExplicitRegisterRole, ExplicitRegisterUse,
    ImmediateOperand, InstructionEncoding, MachineRegister, MachineRegisterClass, RegisterAccess,
    RenderOptions, Signedness,
};

fn machine_register(register: &Register) -> MachineRegister {
    let (class, width_bits, prefix) = match register.class {
        RegisterClass::R | RegisterClass::Low => (MachineRegisterClass::GeneralPurpose, 32, "r"),
        RegisterClass::S => (MachineRegisterClass::FloatingPoint, 32, "s"),
        RegisterClass::D => (MachineRegisterClass::FloatingPoint, 64, "d"),
        RegisterClass::Q => (MachineRegisterClass::Vector, 128, "q"),
    };
    MachineRegister {
        class,
        index: register.index,
        width_bits,
        name: format!("{}{}", prefix, register.index),
    }
}

fn explicit_register_uses(operands: &[DecodedOperand]) -> Vec<ExplicitRegisterUse> {
    let mut out = Vec::new();
    for (operand_index, operand) in operands.iter().enumerate() {
        match operand {
            DecodedOperand::Register(register) => out.push(ExplicitRegisterUse {
                register: machine_register(register),
                operand_index,
                role: ExplicitRegisterRole::Operand,
                access: RegisterAccess::UNKNOWN,
            }),
            DecodedOperand::RegisterList(bits) => {
                for index in 0..16 {
                    if bits & (1 << index) != 0 {
                        out.push(ExplicitRegisterUse {
                            register: machine_register(&Register {
                                class: RegisterClass::R,
                                index,
                            }),
                            operand_index,
                            role: ExplicitRegisterRole::RegisterList,
                            access: RegisterAccess::UNKNOWN,
                        });
                    }
                }
            }
            _ => {}
        }
    }
    out
}

const THUMB_MODIFIED_IMM_MASK: u32 = 0x0400_70ff;
const ARM_OPERAND2_MASK: u32 = 0x0210_0fff;

fn immediate_operand(
    operand_index: usize,
    value: i128,
    encoded_width: Option<u8>,
) -> ImmediateOperand {
    ImmediateOperand {
        operand_index,
        value,
        encoded_width,
        signedness: Signedness::Unsigned,
        shift: 0,
    }
}

fn immediate_from_opaque_bits(
    operand_index: usize,
    bits: u32,
    mask: u32,
) -> Option<ImmediateOperand> {
    if mask == THUMB_MODIFIED_IMM_MASK {
        // ThumbExpandImm raw encoding: i:imm3:imm8 at bit 26,
        // bits 12..14 and bits 0..7.
        let imm8 = bits & 0xff;
        let imm3 = (bits >> 12) & 0x7;
        let i_bit = (bits >> 26) & 0x1;
        let imm12 = (i_bit << 11) | (imm3 << 8) | imm8;
        return Some(immediate_operand(
            operand_index,
            thumb_expand_imm(imm12) as i128,
            Some(12),
        ));
    }

    if mask == ARM_OPERAND2_MASK && bits & (1 << 25) != 0 {
        // A32 operand2 immediate form: imm8 rotated right by twice rot4.
        // When bit 25 is clear this operand is register/shift shaped, not an
        // immediate, so it is deliberately not projected.
        let imm8 = bits & 0xff;
        let rot4 = (bits >> 8) & 0xf;
        let value = imm8.rotate_right(rot4 * 2);
        return Some(immediate_operand(operand_index, value as i128, Some(12)));
    }

    None
}

fn first_immediate(operands: &[DecodedOperand]) -> Option<ImmediateOperand> {
    operands
        .iter()
        .enumerate()
        .find_map(|(operand_index, operand)| match operand {
            DecodedOperand::Immediate(value) => Some(ImmediateOperand {
                operand_index,
                value: *value as i128,
                encoded_width: None,
                signedness: Signedness::Unknown,
                shift: 0,
            }),
            DecodedOperand::OpaqueBits { bits, mask } => {
                immediate_from_opaque_bits(operand_index, *bits, *mask)
            }
            _ => None,
        })
}

fn arm_encoded_bytes(word: u32) -> EncodedBytes {
    EncodedBytes::copy_from_slice(&word.to_le_bytes()).expect("ARM instructions are four bytes")
}

fn thumb_encoded_bytes(word: u32, width: ThumbWidth) -> EncodedBytes {
    let bytes = match width {
        ThumbWidth::Halfword => {
            let halfword = word as u16;
            halfword.to_le_bytes().to_vec()
        }
        ThumbWidth::Word => {
            // The decoder stores the first in-memory halfword in the high 16
            // bits and the second in the low 16 bits. Memory order is each
            // halfword little-endian, first halfword first.
            let first = (word >> 16) as u16;
            let second = word as u16;
            let mut bytes = first.to_le_bytes().to_vec();
            bytes.extend_from_slice(&second.to_le_bytes());
            bytes
        }
    };
    EncodedBytes::copy_from_slice(&bytes).expect("Thumb instructions are at most four bytes")
}

impl DecodedInstructionView for ArmDecodedInstruction {
    fn encoding(&self) -> InstructionEncoding {
        InstructionEncoding::Arm
    }

    fn mnemonic(&self) -> Cow<'static, str> {
        Cow::Borrowed(self.mnemonic_name())
    }

    fn encoded_bytes(&self) -> EncodedBytes {
        arm_encoded_bytes(self.word)
    }

    fn first_immediate(&self) -> Option<ImmediateOperand> {
        first_immediate(&self.operands)
    }

    fn explicit_register_uses(&self) -> Vec<ExplicitRegisterUse> {
        explicit_register_uses(&self.operands)
    }

    fn render(&self, _options: RenderOptions) -> Option<String> {
        // ARM-mode operand rendering is not implemented faithfully yet.
        None
    }
}

impl DecodedInstructionView for ThumbDecodedInstruction {
    fn encoding(&self) -> InstructionEncoding {
        InstructionEncoding::Thumb
    }

    fn mnemonic(&self) -> Cow<'static, str> {
        Cow::Borrowed(self.mnemonic_name())
    }

    fn encoded_bytes(&self) -> EncodedBytes {
        thumb_encoded_bytes(self.word, self.width)
    }

    fn first_immediate(&self) -> Option<ImmediateOperand> {
        first_immediate(&self.operands)
    }

    fn explicit_register_uses(&self) -> Vec<ExplicitRegisterUse> {
        explicit_register_uses(&self.operands)
    }

    fn render(&self, _options: RenderOptions) -> Option<String> {
        // Thumb operand rendering is not implemented faithfully yet.
        None
    }
}
