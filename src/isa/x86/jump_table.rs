//! Recognising x86-64 switch jump tables, so code that dispatches through
//! one can be moved: the table is cloned with entries for the moved code.
//!
//! Two compiler forms are recognised, each ending in `jmp reg`:
//!
//! - **Table-relative** (GCC / Clang / MinGW): `lea rT, [rip+table]`, a
//!   32-bit entry load from `[rT + idx*4]`, `add` the base, `jmp`. Each entry
//!   is an `int32` offset from the table. (At `-O0` GCC materialises the
//!   table address twice; every such `lea` is a reference.)
//! - **Image-relative** (MSVC): `lea rB, [rip+__ImageBase]`, a 32-bit load
//!   from `[rB + idx*4 + table_rva]`, `add rB`, `jmp`. Each entry is the RVA
//!   of its target.
//!
//! The entry count comes from the bounds check guarding the dispatch: the
//! nearest `cmp x, imm` + `ja` (count = imm + 1) or `jae` (count = imm)
//! before the jump. Anything else is reported as unrecognised, so callers
//! can refuse rather than guess.

use super::X86DecodedInstruction;
use iced_x86::{Code, Mnemonic, OpKind, Register};

/// How a table's entries encode their targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum JumpTableKind {
    /// `target = table + (entry as i32)`.
    TableRelative,
    /// `target = image_base + entry`.
    ImageRelative {
        /// The image base the entries are relative to.
        image_base: u64,
    },
}

/// A recognised jump table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JumpTable {
    /// Address of the `jmp reg` that dispatches through it.
    pub jump: u64,
    /// Address of the table.
    pub table: u64,
    /// How its entries encode their targets.
    pub kind: JumpTableKind,
    /// Each entry's target, in table order.
    pub targets: Vec<u64>,
    /// Addresses of the instructions that encode the table's address (the
    /// `lea`s for table-relative tables, the load for image-relative ones).
    /// Moving the code means pointing these at a clone of the table.
    pub references: Vec<u64>,
}

impl JumpTable {
    /// The 4-byte entry encoding `target` in a table at `table`.
    pub fn encode_entry(&self, table: u64, target: u64) -> Option<[u8; 4]> {
        match self.kind {
            JumpTableKind::TableRelative => {
                let offset = i32::try_from(target as i64 - table as i64).ok()?;
                Some(offset.to_le_bytes())
            }
            JumpTableKind::ImageRelative { image_base } => Some(
                u32::try_from(target.checked_sub(image_base)?)
                    .ok()?
                    .to_le_bytes(),
            ),
        }
    }
}

/// How far back from a `jmp reg` to look for the dispatch sequence.
const WINDOW: usize = 16;

/// Find the jump table behind every `jmp reg` in `insns` (one function, in
/// address order). `image_base` enables the image-relative (MSVC) form;
/// `read_u32` reads the table. Errors name the first indirect jump that
/// isn't a recognisable table.
pub fn find_jump_tables(
    insns: &[X86DecodedInstruction],
    image_base: Option<u64>,
    read_u32: impl Fn(u64) -> Option<u32>,
) -> Result<Vec<JumpTable>, String> {
    let mut tables = Vec::new();
    for (j, jmp) in insns.iter().enumerate() {
        if jmp.instr.mnemonic() != Mnemonic::Jmp || jmp.instr.op0_kind() != OpKind::Register {
            continue;
        }
        let at = jmp.address;
        let unrecognised =
            |why: &str| format!("indirect jump at {at:#x} isn't a recognised jump table: {why}");

        // The dispatch sequence: back to the previous unconditional transfer.
        let start = (0..j)
            .rev()
            .take(WINDOW)
            .find(|&i| matches!(insns[i].instr.mnemonic(), Mnemonic::Jmp | Mnemonic::Ret))
            .map_or(j.saturating_sub(WINDOW), |i| i + 1);
        let window = &insns[start..j];

        let rip_leas: Vec<&X86DecodedInstruction> = window
            .iter()
            .filter(|d| d.instr.code() == Code::Lea_r64_m && d.instr.is_ip_rel_memory_operand())
            .collect();

        // Image-relative: a scale-4 load whose base register was loaded
        // with the image base.
        let image_relative = image_base.and_then(|base| {
            let base_regs: Vec<Register> = rip_leas
                .iter()
                .filter(|d| d.instr.ip_rel_memory_address() == base)
                .map(|d| d.instr.op0_register())
                .collect();
            window.iter().find_map(|d| {
                let i = &d.instr;
                let load = i.op_count() == 2
                    && i.op1_kind() == OpKind::Memory
                    && i.memory_index_scale() == 4
                    && base_regs.contains(&i.memory_base())
                    && i.memory_displacement64() != 0;
                load.then(|| (base + i.memory_displacement64(), d.address, base))
            })
        });

        let (table, kind, references) = if let Some((table, load, base)) = image_relative {
            (
                table,
                JumpTableKind::ImageRelative { image_base: base },
                vec![load],
            )
        } else {
            let mut targets: Vec<u64> = rip_leas
                .iter()
                .map(|d| d.instr.ip_rel_memory_address())
                .collect();
            targets.sort_unstable();
            targets.dedup();
            let [table] = targets[..] else {
                return Err(unrecognised(if targets.is_empty() {
                    "no table address is loaded before it"
                } else {
                    "more than one candidate table address"
                }));
            };
            let refs = rip_leas.iter().map(|d| d.address).collect();
            (table, JumpTableKind::TableRelative, refs)
        };

        let count = bounds_check(&insns[..j])
            .ok_or_else(|| unrecognised("no `cmp`/`ja` bounds check found"))?;
        let mut targets = Vec::with_capacity(count);
        for k in 0..count as u64 {
            let raw =
                read_u32(table + 4 * k).ok_or_else(|| unrecognised("table isn't readable"))?;
            targets.push(match kind {
                JumpTableKind::TableRelative => (table as i64 + raw as i32 as i64) as u64,
                JumpTableKind::ImageRelative { image_base } => image_base + raw as u64,
            });
        }
        tables.push(JumpTable {
            jump: at,
            table,
            kind,
            targets,
            references,
        });
    }
    Ok(tables)
}

/// Entry count from the nearest `cmp x, imm` + `ja`/`jae` before the jump.
fn bounds_check(before: &[X86DecodedInstruction]) -> Option<usize> {
    before.windows(2).rev().find_map(|pair| {
        let (cmp, jcc) = (&pair[0].instr, &pair[1].instr);
        let imm = matches!(
            cmp.op1_kind(),
            OpKind::Immediate8
                | OpKind::Immediate8to32
                | OpKind::Immediate32
                | OpKind::Immediate8to64
                | OpKind::Immediate32to64
        );
        if cmp.mnemonic() != Mnemonic::Cmp || !imm {
            return None;
        }
        let bound = cmp.immediate(1) as usize;
        match jcc.mnemonic() {
            Mnemonic::Ja => Some(bound + 1),
            Mnemonic::Jae => Some(bound),
            _ => None,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::isa::x86::{disassemble_bytes, encode_instruction, Bitness};
    use iced_x86::{Instruction, MemoryOperand};
    use std::collections::HashMap;

    fn reader(table: u64, entries: &[u32]) -> impl Fn(u64) -> Option<u32> {
        let map: HashMap<u64, u32> = entries
            .iter()
            .enumerate()
            .map(|(i, e)| (table + 4 * i as u64, *e))
            .collect();
        move |a| map.get(&a).copied()
    }

    /// Assemble `instrs` back to back from `base`.
    fn assemble(base: u64, instrs: &[Instruction]) -> Vec<u8> {
        let mut bytes = Vec::new();
        for i in instrs {
            bytes
                .extend(encode_instruction(i, base + bytes.len() as u64, Bitness::Bits64).unwrap());
        }
        bytes
    }

    /// The fixture's GCC -O0 `greet_switch` (see tests/pe_runtime), verbatim.
    #[test]
    fn recognises_gcc_o0_table() {
        let base = 0x1_8000_13e6;
        let code = [
            0x55, 0x48, 0x89, 0xe5, 0x89, 0x4d, 0x10, 0x83, 0x7d, 0x10, 0x07, 0x77, 0x5b, 0x8b,
            0x45, 0x10, 0x48, 0x8d, 0x14, 0x85, 0x00, 0x00, 0x00, 0x00, 0x48, 0x8d, 0x05, 0xfb,
            0xeb, 0x01, 0x00, 0x8b, 0x04, 0x02, 0x48, 0x98, 0x48, 0x8d, 0x15, 0xef, 0xeb, 0x01,
            0x00, 0x48, 0x01, 0xd0, 0xff, 0xe0,
        ];
        let insns = disassemble_bytes(base, &code, Bitness::Bits64).unwrap();
        let table = 0x1_8002_0000u64;
        let cases: Vec<u64> = [
            0x1416, 0x141d, 0x1424, 0x142b, 0x1432, 0x1439, 0x1440, 0x1447,
        ]
        .iter()
        .map(|o| 0x1_8000_0000 + o)
        .collect();
        let entries: Vec<u32> = cases
            .iter()
            .map(|t| (*t as i64 - table as i64) as i32 as u32)
            .collect();

        let found = find_jump_tables(&insns, Some(0x1_8000_0000), reader(table, &entries)).unwrap();
        assert_eq!(found.len(), 1);
        let t = &found[0];
        assert_eq!(
            (t.jump, t.table, t.kind),
            (0x1_8000_1414, table, JumpTableKind::TableRelative)
        );
        assert_eq!(t.targets, cases, "8 cases from `cmp 7; ja`");
        assert_eq!(
            t.references,
            vec![0x1_8000_13fe, 0x1_8000_140a],
            "both leas"
        );
        assert_eq!(
            t.encode_entry(table, cases[0]),
            Some(entries[0].to_le_bytes())
        );
    }

    /// The optimised GCC shape: one lea, movsxd, `jae` bound.
    #[test]
    fn recognises_gcc_optimised_table() {
        let base = 0x1000;
        let table = 0x8000;
        let instrs = [
            Instruction::with2(Code::Cmp_rm32_imm8, Register::ECX, 5).unwrap(),
            Instruction::with_branch(Code::Jae_rel8_64, 0x1040).unwrap(),
            Instruction::with2(
                Code::Lea_r64_m,
                Register::RDX,
                MemoryOperand::with_base_displ(Register::RIP, table as i64),
            )
            .unwrap(),
            Instruction::with2(
                Code::Movsxd_r64_rm32,
                Register::RAX,
                MemoryOperand::with_base_index_scale(Register::RDX, Register::RCX, 4),
            )
            .unwrap(),
            Instruction::with2(Code::Add_rm64_r64, Register::RAX, Register::RDX).unwrap(),
            Instruction::with1(Code::Jmp_rm64, Register::RAX).unwrap(),
        ];
        let code = assemble(base, &instrs);
        let insns = disassemble_bytes(base, &code, Bitness::Bits64).unwrap();
        let entries: Vec<u32> = (0..5)
            .map(|i| (0x1040 + 8 * i - table as i64) as i32 as u32)
            .collect();
        let found = find_jump_tables(&insns, None, reader(table, &entries)).unwrap();
        assert_eq!(
            found[0].targets,
            (0..5).map(|i| 0x1040 + 8 * i as u64).collect::<Vec<_>>(),
            "5 cases from `cmp 5; jae`"
        );
        assert_eq!(found[0].references.len(), 1);
    }

    /// MSVC: entries are RVAs, loaded relative to `__ImageBase`.
    #[test]
    fn recognises_msvc_image_relative_table() {
        let image_base = 0x1_4000_0000u64;
        let base = image_base + 0x1000;
        let table_rva = 0x5000u32;
        let instrs = [
            Instruction::with2(Code::Cmp_rm32_imm8, Register::ECX, 3).unwrap(),
            Instruction::with_branch(Code::Ja_rel32_64, base + 0x100).unwrap(),
            Instruction::with2(
                Code::Lea_r64_m,
                Register::RDX,
                MemoryOperand::with_base_displ(Register::RIP, image_base as i64),
            )
            .unwrap(),
            Instruction::with2(Code::Movsxd_r64_rm32, Register::RAX, Register::ECX).unwrap(),
            Instruction::with2(
                Code::Mov_r32_rm32,
                Register::ECX,
                MemoryOperand::new(
                    Register::RDX,
                    Register::RAX,
                    4,
                    table_rva as i64,
                    8,
                    false,
                    Register::None,
                ),
            )
            .unwrap(),
            Instruction::with2(Code::Add_rm64_r64, Register::RCX, Register::RDX).unwrap(),
            Instruction::with1(Code::Jmp_rm64, Register::RCX).unwrap(),
        ];
        let code = assemble(base, &instrs);
        let insns = disassemble_bytes(base, &code, Bitness::Bits64).unwrap();
        let entries: Vec<u32> = (0..4).map(|i| 0x1040 + 0x10 * i).collect();
        let table = image_base + table_rva as u64;
        let found = find_jump_tables(&insns, Some(image_base), reader(table, &entries)).unwrap();
        let t = &found[0];
        assert_eq!(
            (t.table, t.kind),
            (table, JumpTableKind::ImageRelative { image_base })
        );
        assert_eq!(
            t.targets,
            entries
                .iter()
                .map(|e| image_base + *e as u64)
                .collect::<Vec<_>>(),
            "4 cases from `cmp 3; ja`"
        );
        assert_eq!(
            t.references,
            vec![insns[4].address],
            "the load holds the table RVA"
        );
        assert_eq!(
            t.encode_entry(table, image_base + 0x1040),
            Some(0x1040u32.to_le_bytes())
        );
    }

    #[test]
    fn unrecognised_indirect_jumps_are_reported() {
        // mov rax, rcx ; jmp rax  — a function-pointer call, not a table.
        let insns =
            disassemble_bytes(0x1000, &[0x48, 0x89, 0xc8, 0xff, 0xe0], Bitness::Bits64).unwrap();
        let err = find_jump_tables(&insns, None, |_| None).unwrap_err();
        assert!(
            err.contains("0x1003") && err.contains("no table address"),
            "{err}"
        );

        // A table lea but no bounds check.
        let instrs = [
            Instruction::with2(
                Code::Lea_r64_m,
                Register::RDX,
                MemoryOperand::with_base_displ(Register::RIP, 0x8000),
            )
            .unwrap(),
            Instruction::with1(Code::Jmp_rm64, Register::RDX).unwrap(),
        ];
        let insns = disassemble_bytes(0x1000, &assemble(0x1000, &instrs), Bitness::Bits64).unwrap();
        assert!(find_jump_tables(&insns, None, |_| Some(0))
            .unwrap_err()
            .contains("bounds check"));
    }
}
