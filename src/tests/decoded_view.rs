//! Tests for the architecture-neutral decoded-instruction façade.

use crate::isa::{aarch64, armv7, x86};
use crate::mc::{
    AccessMode, DecodedInstructionView, ExplicitRegisterRole, InstructionEncoding,
    MachineRegisterClass, RenderDialect, RenderOptions, Signedness,
};

fn x86_one(bytes: &[u8]) -> x86::X86DecodedInstruction {
    x86::disassemble_bytes(0x1000, bytes, x86::Bitness::Bits64)
        .expect("x86 decode")
        .remove(0)
}

#[test]
fn x86_preserves_exact_input_bytes() {
    // 66 90 is the two-byte NOP encoding. Re-encoding the semantic instruction
    // would normally choose the one-byte 90 form, so exact preservation matters.
    let insn = x86_one(&[0x66, 0x90]);
    assert_eq!(insn.encoded_bytes().as_slice(), &[0x66, 0x90]);
    assert_eq!(
        DecodedInstructionView::encoded_bytes(&insn).as_slice(),
        &[0x66, 0x90]
    );
    assert_eq!(insn.encoding(), InstructionEncoding::X86_64);
}

#[test]
fn x86_first_immediate_preserves_sign_extension_and_encoded_width() {
    // add rax, imm8(-128): 48 83 c0 80. iced knows the imm8 is sign-extended
    // to 64 bits; the encoded field itself remains eight bits wide.
    let insn = x86_one(&[0x48, 0x83, 0xc0, 0x80]);
    let immediate = insn.first_immediate().expect("immediate");
    assert_eq!(immediate.operand_index, 1);
    assert_eq!(immediate.value, -128);
    assert_eq!(effective(immediate), -128);
    assert_eq!(immediate.encoded_width, Some(8));
    assert_eq!(immediate.signedness, Signedness::Signed);
}

fn effective(immediate: crate::mc::ImmediateOperand) -> i128 {
    immediate.effective_value()
}

#[test]
fn x86_branch_targets_and_memory_displacements_are_not_immediates() {
    // jmp +0 (e8/eb-style operands are branch targets, not plain immediates),
    // then mov rax, [rbx+0x20] (the displacement is part of the memory operand).
    let jump = x86_one(&[0xeb, 0x00]);
    assert!(jump.first_immediate().is_none());
    let load = x86_one(&[0x48, 0x8b, 0x43, 0x20]);
    assert!(load.first_immediate().is_none());
}

#[test]
fn x86_intel_rendering_is_available_without_iced_at_the_api_boundary() {
    let insn = x86_one(&[0xb8, 0x78, 0x56, 0x34, 0x12]); // mov eax, 0x12345678
    assert!(insn.format_intel().starts_with("mov eax"));
    assert_eq!(
        insn.render(RenderOptions {
            dialect: RenderDialect::Intel,
        })
        .as_deref(),
        Some(insn.format_intel().as_str())
    );
}

#[test]
fn x86_explicit_register_uses_are_exact_and_exclude_implicit_effects() {
    // mov rax, [rbx + rcx*4 + 0x10]
    let insn = x86_one(&[0x48, 0x8b, 0x44, 0x8b, 0x10]);
    let uses = insn.explicit_register_uses();

    let rax = uses
        .iter()
        .find(|use_| use_.register.name == "rax")
        .expect("rax use");
    assert_eq!(rax.operand_index, 0);
    assert_eq!(rax.role, ExplicitRegisterRole::Operand);
    assert_eq!(rax.access.write, AccessMode::Definite);
    assert_eq!(rax.access.read, AccessMode::None);
    assert_eq!(rax.register.width_bits, 64);
    assert_eq!(rax.register.class, MachineRegisterClass::GeneralPurpose);

    let rbx = uses
        .iter()
        .find(|use_| use_.register.name == "rbx")
        .expect("rbx use");
    assert_eq!(rbx.operand_index, 1);
    assert_eq!(rbx.role, ExplicitRegisterRole::MemoryBase);
    assert_eq!(rbx.access, crate::mc::RegisterAccess::READ);

    let rcx = uses
        .iter()
        .find(|use_| use_.register.name == "rcx")
        .expect("rcx use");
    assert_eq!(rcx.operand_index, 1);
    assert_eq!(rcx.role, ExplicitRegisterRole::MemoryIndex);
    assert_eq!(rcx.access, crate::mc::RegisterAccess::READ);

    assert!(
        uses.iter().all(|use_| use_.register.name != "rsp"),
        "implicit stack/frame effects must not appear in the explicit projection"
    );
}

#[test]
fn x86_partial_registers_keep_their_exact_identity() {
    // mov al, bl
    let insn = x86_one(&[0x88, 0xd8]);
    let uses = insn.explicit_register_uses();
    assert_eq!(uses[0].register.name, "al");
    assert_eq!(uses[0].register.width_bits, 8);
    assert_eq!(uses[1].register.name, "bl");
}

#[test]
fn aarch64_view_recovers_bytes_immediates_registers_and_rendering() {
    // movk x9, #0xabcd, lsl #16
    let insn = aarch64::decode_instruction(0x1000, 0xf2b579a9).expect("decode movk");
    assert_eq!(insn.encoding(), InstructionEncoding::Aarch64);
    assert_eq!(
        insn.encoded_bytes().as_slice(),
        &0xf2b579a9u32.to_le_bytes()
    );

    let immediate = insn.first_immediate().expect("immediate");
    assert_eq!(immediate.value, 0xabcd);
    assert_eq!(immediate.shift, 16);
    assert_eq!(immediate.effective_value(), 0xabcd_i128 << 16);
    assert_eq!(immediate.signedness, Signedness::Signed);

    assert!(insn
        .explicit_register_uses()
        .iter()
        .any(|use_| use_.register.name == "x9"));
    assert_eq!(
        insn.render(RenderOptions::default()).as_deref(),
        Some("movk x9, #0xabcd, lsl #16")
    );
}

#[test]
fn aarch64_memory_registers_have_structural_memory_roles() {
    // ldr x12, [x13, x14]
    let insn = aarch64::decode_instruction(0x1000, 0xf86e69ac).expect("decode ldr");
    let uses = insn.explicit_register_uses();
    let base = uses
        .iter()
        .find(|use_| use_.register.name == "x13")
        .expect("base register");
    assert_eq!(base.role, ExplicitRegisterRole::MemoryBase);
    assert_eq!(base.access, crate::mc::RegisterAccess::READ);
    let index = uses
        .iter()
        .find(|use_| use_.register.name == "x14")
        .expect("index register");
    assert_eq!(index.role, ExplicitRegisterRole::MemoryIndex);
    assert_eq!(index.access, crate::mc::RegisterAccess::READ);
}

#[test]
fn thumb_view_recovers_16_and_32_bit_input_bytes() {
    // movs r0, #1 — Thumb-1 16-bit encoding 2001, in memory as 01 20.
    let narrow = armv7::disassemble_bytes(0x1000, &[0x01, 0x20]).expect("thumb16");
    assert_eq!(narrow[0].encoding(), InstructionEncoding::Thumb);
    assert_eq!(narrow[0].encoded_bytes().as_slice(), &[0x01, 0x20]);
    assert_eq!(narrow[0].first_immediate().expect("immediate").value, 1);

    // mov.w r0, #1 — Thumb-2 encoding f04f 0001. The decoder stores the first
    // halfword in the high bits; byte recovery must reverse that correctly.
    let wide = armv7::disassemble_bytes(0x1000, &[0x4f, 0xf0, 0x01, 0x00]).expect("thumb32");
    assert_eq!(
        wide[0].encoded_bytes().as_slice(),
        &[0x4f, 0xf0, 0x01, 0x00]
    );
    assert_eq!(wide[0].first_immediate().expect("immediate").value, 1);
}

#[test]
fn arm_view_recovers_little_endian_word_bytes() {
    // mov r0, #1 — A32 encoding e3a00001, in memory as 01 00 a0 e3.
    let insns =
        armv7::arm::disassemble_bytes(0x1000, &[0x01, 0x00, 0xa0, 0xe3]).expect("arm decode");
    assert_eq!(insns[0].encoding(), InstructionEncoding::Arm);
    assert_eq!(
        insns[0].encoded_bytes().as_slice(),
        &[0x01, 0x00, 0xa0, 0xe3]
    );
    assert_eq!(insns[0].first_immediate().expect("immediate").value, 1);
}

#[test]
fn mnemonic_is_neutral_lower_case_on_every_backend() {
    // x86: prefixes are not part of the mnemonic.
    assert_eq!(x86_one(&[0xc3]).mnemonic(), "ret");
    assert_eq!(x86_one(&[0x0f, 0x44, 0xc1]).mnemonic(), "cmove");
    assert_eq!(x86_one(&[0xf3, 0xa4]).mnemonic(), "movsb");
    assert_eq!(x86_one(&[0xf0, 0x48, 0x01, 0x18]).mnemonic(), "add");

    // AArch64: base mnemonic without the arrangement suffix render() adds,
    // and the same alias choice as render().
    let movk = aarch64::decode_instruction(0x1000, 0xf2b579a9).expect("movk");
    assert_eq!(movk.mnemonic(), "movk");
    let beq = aarch64::decode_instruction(0x1000, 0x54000040).expect("b.eq");
    let rendered = beq.render(RenderOptions::default()).expect("render b.eq");
    assert!(
        rendered.starts_with(&*beq.mnemonic()),
        "{rendered:?} vs {:?}",
        beq.mnemonic()
    );

    // ARM and Thumb provide a mnemonic even though render() is not yet
    // implemented for them.
    let arm = armv7::arm::disassemble_bytes(0x1000, &[0x01, 0x00, 0xa0, 0xe3]).expect("arm");
    assert_eq!(arm[0].mnemonic(), "mov");
    assert!(arm[0].render(RenderOptions::default()).is_none());
    let thumb = armv7::disassemble_bytes(0x1000, &[0x01, 0x20]).expect("thumb");
    assert!(thumb[0].mnemonic().starts_with("mov"));
}

#[test]
fn iced_escape_hatch_exposes_the_underlying_instruction() {
    use crate::isa::x86::iced::{iced_x86, X86IcedExt};
    let insn = x86_one(&[0x48, 0x89, 0xd8]); // mov rax, rbx
    assert_eq!(insn.iced_mnemonic(), iced_x86::Mnemonic::Mov);
    assert_eq!(insn.iced_code(), iced_x86::Code::Mov_rm64_r64);
    assert_eq!(insn.iced_instruction().len(), 3);
    assert_eq!(insn.iced_instruction().ip(), 0x1000);
}
