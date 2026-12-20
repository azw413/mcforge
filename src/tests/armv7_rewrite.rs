//! ARMv7 rewrite-pipeline regression tests.

use crate::container::{
    Architecture, BinaryFormat, Container, ContainerKind, Section, SectionId, SectionKind,
};
use crate::isa::armv7::arm::ArmIsa;
use crate::isa::armv7::ThumbIsa;
use crate::isa::RewriteBackend;
use crate::rewrite::{emit, lay_out, RewriteInstruction, RewriteOperand, RewritePlan};

fn container_with_text(address: u64, bytes: Vec<u8>) -> Container {
    Container {
        format: BinaryFormat::Elf,
        architecture: Architecture::Arm,
        kind: ContainerKind::SharedObject,
        sections: vec![Section {
            id: SectionId(0),
            name: ".text".to_string(),
            address,
            size: bytes.len() as u64,
            bytes,
            kind: SectionKind::Text,
            align: 4,
            flags: None,
            raw_sh_type: None,
        }],
        symbols: Vec::new(),
        relocations: Vec::new(),
        file_flags: None,
        elf_image: None,
        macho_image: None,
        pe_image: None,
        dwarf: None,
    }
}

fn lifted_instruction<I: RewriteBackend>(address: u64, bytes: &[u8]) -> RewriteInstruction<I> {
    let decoded = I::decode(address, bytes).expect("source instruction decodes");
    RewriteInstruction {
        mnemonic: I::decoded_mnemonic(&decoded),
        operands: I::decoded_operands(&decoded)
            .iter()
            .cloned()
            .map(RewriteOperand::Decoded)
            .collect(),
        original_address: Some(address),
        source_size: Some(I::decoded_size(&decoded)),
        layout_size: None,
    }
}

fn emit_relocated_copy<I: RewriteBackend>(source_address: u64, source: &[u8]) -> Vec<u8> {
    let container = container_with_text(source_address, source.to_vec());
    let instruction = lifted_instruction::<I>(source_address, source);
    let plan = RewritePlan::<I>::from_instructions(vec![instruction], Some(&container));
    let layout = lay_out(&plan, 0x5000, Some(&container)).expect("layout");
    emit(&plan, &layout, Some(&container))
        .expect("emit relocated copy")
        .bytes
}

#[test]
fn relocated_unmodified_thumb_add_immediate_copy_is_byte_exact() {
    // Bytes `40 1d` = adds r0, r0, #5. Before the encoder enforced
    // operand consumption, mnemonic-only re-encoding picked the earlier
    // high-register add row and dropped the immediate operand; with the
    // sweep's row-tail OpaqueBits this became `40 45` (cmp r0, r8).
    let source = [0x40, 0x1d];
    assert_eq!(emit_relocated_copy::<ThumbIsa>(0x1000, &source), source);
}

#[test]
fn relocated_unmodified_thumb_neon_copy_is_byte_exact() {
    // Thumb `vadd.f32 s0, s1, s2` encoding. NEON rows are preserved as
    // one full-word OpaqueBits operand rather than structurally re-encoded,
    // so this specifically exercises the emitter's decode-and-copy-verbatim
    // path rather than mnemonic-only re-encoding.
    let source = [0x30, 0xee, 0x81, 0x0a];
    assert_eq!(emit_relocated_copy::<ThumbIsa>(0x1000, &source), source);
}

#[test]
fn relocated_unmodified_arm_neon_copy_is_byte_exact() {
    // ARM `vadd.f32 s0, s1, s2` encoding.
    let source = [0x81, 0x0a, 0x30, 0xee];
    assert_eq!(emit_relocated_copy::<ArmIsa>(0x1000, &source), source);
}
