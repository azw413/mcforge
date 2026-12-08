//! Building x86-64 code for rewrite plans: synthesized instructions, and
//! the standard frame [`BinaryState::add_x86_function`] wraps around a body.
//!
//! [`BinaryState::add_x86_function`]: crate::rewrite::BinaryState::add_x86_function

use super::{encode_instruction, Bitness, EncodeError, X86Isa, X86Operand};
use crate::rewrite::ir::{RewriteInstruction, RewriteOperand};
use iced_x86::{Code, Instruction, MemoryOperand, Register};

/// A plan instruction from a complete iced [`Instruction`] whose RIP-relative
/// memory operand and branch target (if any) are *absolute* addresses, as
/// iced represents them. It is encoded at its final address, so it works
/// wherever the function lands.
///
/// Its size is fixed (RIP-relative operands always use disp32, and the
/// instruction's `Code` fixes any branch form), so it is recorded as both
/// its source and layout size. Prefer [`RewriteOperand::Branch`] for plain
/// branches to code: those get symbolic targets and branch relaxation.
pub fn synthesized(instr: Instruction) -> Result<RewriteInstruction<X86Isa>, EncodeError> {
    // Measure the encoding near its target so a RIP-relative or branch
    // displacement is in reach; the size doesn't depend on the address.
    let probe = if instr.is_ip_rel_memory_operand() {
        instr.ip_rel_memory_address()
    } else if instr.near_branch_target() != 0 {
        instr.near_branch_target()
    } else {
        0
    };
    let size = encode_instruction(&instr, probe, Bitness::Bits64)?.len() as u64;
    Ok(RewriteInstruction {
        mnemonic: instr.mnemonic(),
        operands: vec![RewriteOperand::Decoded(X86Operand::Synthesized(instr))],
        original_address: None,
        source_size: Some(size),
        layout_size: None,
    })
}

/// `call qword ptr [rip + slot]`: call through a pointer slot, e.g. a PE
/// import's IAT entry (see `BinaryState::pe_import_slot`).
pub fn call_through(slot: u64) -> Result<RewriteInstruction<X86Isa>, EncodeError> {
    let operand = MemoryOperand::with_base_displ(Register::RIP, slot as i64);
    synthesized(Instruction::with1(Code::Call_rm64, operand).map_err(|e| EncodeError::Iced(e.to_string()))?)
}

/// `jmp qword ptr [rip + slot]`: tail-call through a pointer slot.
pub fn jmp_through(slot: u64) -> Result<RewriteInstruction<X86Isa>, EncodeError> {
    let operand = MemoryOperand::with_base_displ(Register::RIP, slot as i64);
    synthesized(Instruction::with1(Code::Jmp_rm64, operand).map_err(|e| EncodeError::Iced(e.to_string()))?)
}

/// `lea reg, [rip + address]`: the address of data or code, position-
/// independently.
pub fn lea_rip(reg: Register, address: u64) -> Result<RewriteInstruction<X86Isa>, EncodeError> {
    let operand = MemoryOperand::with_base_displ(Register::RIP, address as i64);
    synthesized(Instruction::with2(Code::Lea_r64_m, reg, operand).map_err(|e| EncodeError::Iced(e.to_string()))?)
}

/// The frame [`BinaryState::add_x86_function`] builds: `sub rsp, N` on entry
/// and `add rsp, N; ret` at the end, with `N` covering the 32-byte shadow
/// space callees may use plus `locals` bytes at `[rsp+32]`, and keeping `rsp`
/// 16-byte aligned at calls (it is 8 mod 16 on entry).
///
/// [`BinaryState::add_x86_function`]: crate::rewrite::BinaryState::add_x86_function
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct X86Frame {
    /// `N`: bytes allocated below the return address.
    pub size: u32,
    /// `sub rsp, N`.
    pub prologue: Vec<u8>,
    /// `add rsp, N ; ret`.
    pub epilogue: Vec<u8>,
}

impl X86Frame {
    /// The frame for `locals` bytes of locals. `None` if that's too big to
    /// describe in unwind info (over ~512 KiB).
    pub fn new(locals: u32) -> Option<Self> {
        let size = (32u32.checked_add(locals)?.checked_add(8 + 15)? & !15) - 8;
        if size > 0x7fff8 {
            return None;
        }
        let (prologue, epilogue) = if size <= 120 {
            (vec![0x48, 0x83, 0xec, size as u8], vec![0x48, 0x83, 0xc4, size as u8, 0xc3])
        } else {
            let imm = size.to_le_bytes();
            let mut sub = vec![0x48, 0x81, 0xec];
            sub.extend_from_slice(&imm);
            let mut add = vec![0x48, 0x81, 0xc4];
            add.extend_from_slice(&imm);
            add.push(0xc3);
            (sub, add)
        };
        Some(Self { size, prologue, epilogue })
    }

    /// The x64 `UNWIND_INFO` describing this frame: version 1, no handler,
    /// no frame register, one stack allocation at the end of the prologue
    /// (`UWOP_ALLOC_SMALL` up to 128 bytes, else `UWOP_ALLOC_LARGE`).
    pub fn unwind_info(&self) -> Vec<u8> {
        let prolog = self.prologue.len() as u8;
        let codes: Vec<u8> = if self.size <= 128 {
            let op_info = ((self.size - 8) / 8) as u8;
            vec![prolog, 2 | (op_info << 4), 0, 0] // + padding slot
        } else {
            let slots = ((self.size / 8) as u16).to_le_bytes();
            vec![prolog, 1, slots[0], slots[1]]
        };
        let count = if self.size <= 128 { 1 } else { 2 };
        let mut info = vec![0x01, prolog, count, 0x00];
        info.extend_from_slice(&codes);
        info
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_keep_calls_aligned_and_cover_shadow_space() {
        for locals in [0, 8, 16, 100, 4096] {
            let frame = X86Frame::new(locals).unwrap();
            assert_eq!(frame.size % 16, 8, "rsp is 8 mod 16 on entry, 0 at calls");
            assert!(frame.size >= 32 + locals);
        }
        assert_eq!(X86Frame::new(0).unwrap().prologue, vec![0x48, 0x83, 0xec, 0x28]);
    }

    #[test]
    fn unwind_info_describes_the_allocation() {
        // sub rsp, 0x28: UWOP_ALLOC_SMALL with OpInfo (0x28 - 8) / 8 = 4.
        let small = X86Frame::new(0).unwrap();
        assert_eq!(small.unwind_info(), vec![0x01, 4, 1, 0, 4, 0x42, 0, 0]);
        // sub rsp, 0x1028: UWOP_ALLOC_LARGE, size / 8 in the next slot.
        let large = X86Frame::new(4096).unwrap();
        assert_eq!(large.size, 0x1028);
        assert_eq!(large.unwind_info(), vec![0x01, 7, 2, 0, 7, 0x01, 0x05, 0x02]);
    }

    #[test]
    fn call_through_is_rip_relative_and_six_bytes() {
        let call = call_through(0x1_8000_2000).unwrap();
        assert_eq!(call.source_size, Some(6));
        let instr = match &call.operands[0] {
            RewriteOperand::Decoded(X86Operand::Synthesized(instr)) => instr,
            other => panic!("expected a synthesized operand, got {other:?}"),
        };
        let at = 0x1_8000_1000;
        let bytes = encode_instruction(instr, at, Bitness::Bits64).unwrap();
        assert_eq!(&bytes[..2], &[0xff, 0x15]);
        let disp = i32::from_le_bytes(bytes[2..6].try_into().unwrap()) as i64;
        assert_eq!(at as i64 + 6 + disp, 0x1_8000_2000);
    }
}
