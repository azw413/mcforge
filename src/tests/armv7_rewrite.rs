//! ARMv7 rewrite-pipeline regression tests.

use crate::container::{
    Architecture, BinaryFormat, Container, ContainerKind, Section, SectionId, SectionKind,
};
use crate::isa::armv7::arm::ArmIsa;
use crate::isa::armv7::ThumbIsa;
use crate::isa::RewriteBackend;
use crate::rewrite::{
    emit, lay_out, ConstantId, DataOp, LayoutError, RewriteInstruction, RewriteOp, RewriteOperand,
    RewritePlan, Target,
};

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

fn retarget_literal_to_constant<I>(instruction: &mut RewriteInstruction<I>, constant: ConstantId)
where
    I: RewriteBackend<Operand = crate::isa::armv7::operand::DecodedOperand>,
{
    let mut found = false;
    for operand in &mut instruction.operands {
        if matches!(
            operand,
            RewriteOperand::Decoded(crate::isa::armv7::operand::DecodedOperand::PcRelative(_))
        ) {
            *operand = RewriteOperand::Data(Target::Constant(constant));
            found = true;
        }
    }
    assert!(found, "fixture must contain a PC-relative literal operand");
}

fn append_literal_ops<I: RewriteBackend>(
    plan: &mut RewritePlan<I>,
    insert_padding: bool,
    original_address: u64,
) {
    if insert_padding {
        plan.blocks[0].ops.push(RewriteOp::Raw(vec![0; 4]));
    }
    plan.blocks[0].ops.push(RewriteOp::Data(DataOp {
        id: ConstantId(7),
        original_address: Some(original_address),
        bytes: 0x1122_3344u32.to_le_bytes().to_vec(),
        align: 4,
    }));
}

#[test]
fn thumb_lift_symbolises_literal_loads_as_data_operands() {
    let bytes = [0x00, 0x48, 0x70, 0x47];
    let instructions = crate::isa::armv7::sweep::disassemble_bytes(0x1000, &bytes).expect("decode");
    let cfg = crate::mc::build_cfg(&instructions);
    let plan = RewritePlan::<ThumbIsa>::lift(&cfg, &instructions, None);
    let instruction = plan.instruction_at(0x1000).expect("ldr in plan");
    assert!(instruction
        .operands
        .iter()
        .any(|operand| matches!(operand, RewriteOperand::Data(Target::Absolute(0x1004)))));
}

#[test]
fn arm_lift_symbolises_literal_loads_as_data_operands() {
    let bytes = [
        0x00, 0x00, 0x9f, 0xe5, // ldr r0, [pc, #0]
        0x1e, 0xff, 0x2f, 0xe1, // bx lr
    ];
    let instructions =
        crate::isa::armv7::arm::sweep::disassemble_bytes(0x1000, &bytes).expect("decode");
    let cfg = crate::mc::build_cfg(&instructions);
    let plan = RewritePlan::<ArmIsa>::lift(&cfg, &instructions, None);
    let instruction = plan.instruction_at(0x1000).expect("ldr in plan");
    assert!(instruction
        .operands
        .iter()
        .any(|operand| matches!(operand, RewriteOperand::Data(Target::Absolute(0x1008)))));
}

#[test]
fn thumb_inline_data_copy_preserves_displacement_and_records_constant() {
    // ldr r0, [pc, #0] ; bx lr ; .word 0x11223344. With no inserted
    // bytes the copy moves as a rigid unit, so the load can be copied
    // verbatim while `Target::Constant` still records where the data landed.
    let constant = ConstantId(7);
    let mut ldr = lifted_instruction::<ThumbIsa>(0x1000, &[0x00, 0x48]);
    retarget_literal_to_constant(&mut ldr, constant);
    let bx = lifted_instruction::<ThumbIsa>(0x1002, &[0x70, 0x47]);
    let container = container_with_text(0x1000, vec![0; 16]);
    let mut plan = RewritePlan::from_instructions(vec![ldr, bx], Some(&container));
    append_literal_ops(&mut plan, false, 0x1004);

    let layout = lay_out(&plan, 0x5000, Some(&container)).expect("layout");
    assert_eq!(layout.constant_addresses.get(&constant), Some(&0x5004));
    let output = emit(&plan, &layout, Some(&container)).expect("emit").bytes;
    assert_eq!(
        output,
        [
            vec![0x00, 0x48, 0x70, 0x47],
            0x1122_3344u32.to_le_bytes().to_vec(),
        ]
        .concat()
    );
}

#[test]
fn thumb_inline_data_retargets_literal_load_when_data_is_shifted() {
    // Inserting four bytes between the instruction stream and its literal
    // changes the literal displacement. The structured PC-relative operand
    // must override the opaque addressing bits rather than copying them.
    let constant = ConstantId(7);
    let mut ldr = lifted_instruction::<ThumbIsa>(0x1000, &[0x00, 0x48]);
    retarget_literal_to_constant(&mut ldr, constant);
    let bx = lifted_instruction::<ThumbIsa>(0x1002, &[0x70, 0x47]);
    let container = container_with_text(0x1000, vec![0; 16]);
    let mut plan = RewritePlan::from_instructions(vec![ldr, bx], Some(&container));
    append_literal_ops(&mut plan, true, 0x1004);

    let layout = lay_out(&plan, 0x5000, Some(&container)).expect("layout");
    assert_eq!(layout.constant_addresses.get(&constant), Some(&0x5008));
    let output = emit(&plan, &layout, Some(&container)).expect("emit").bytes;
    assert_eq!(
        output,
        [
            // pc base is 0x5004, so target 0x5008 is one literal word away.
            vec![0x01, 0x48, 0x70, 0x47],
            vec![0; 4],
            0x1122_3344u32.to_le_bytes().to_vec(),
        ]
        .concat()
    );
}

#[test]
fn arm_inline_data_retargets_literal_load_when_data_is_shifted() {
    // ldr r0, [pc, #0] ; bx lr ; padding ; .word. ARM keeps the U bit in
    // the opaque addressing operand; the structured target must update only
    // the imm12 displacement.
    let constant = ConstantId(7);
    let mut ldr = lifted_instruction::<ArmIsa>(0x1000, &[0x00, 0x00, 0x9f, 0xe5]);
    retarget_literal_to_constant(&mut ldr, constant);
    let bx = lifted_instruction::<ArmIsa>(0x1004, &[0x1e, 0xff, 0x2f, 0xe1]);
    let container = container_with_text(0x1000, vec![0; 16]);
    let mut plan = RewritePlan::from_instructions(vec![ldr, bx], Some(&container));
    append_literal_ops(&mut plan, true, 0x1008);

    let layout = lay_out(&plan, 0x5000, Some(&container)).expect("layout");
    assert_eq!(layout.constant_addresses.get(&constant), Some(&0x500c));
    let output = emit(&plan, &layout, Some(&container)).expect("emit").bytes;
    assert_eq!(
        output,
        [
            // pc base is 0x5008, so target 0x500c is four bytes away.
            vec![0x04, 0x00, 0x9f, 0xe5],
            vec![0x1e, 0xff, 0x2f, 0xe1],
            vec![0; 4],
            0x1122_3344u32.to_le_bytes().to_vec(),
        ]
        .concat()
    );
}

#[test]
fn thumb_conditional_branch_beyond_t3_range_is_widened() {
    // Minimal conditional-branch IR, without row-tail OpaqueBits (whose
    // preservation during Thumb widening is a separate IR redesign).
    let branch = RewriteInstruction::<ThumbIsa> {
        mnemonic: crate::isa::armv7::table_generated::ThumbMnemonicGenerated::B,
        operands: vec![
            RewriteOperand::Decoded(crate::isa::armv7::operand::DecodedOperand::Condition(0)),
            RewriteOperand::Branch(Target::Absolute(0x50_0000)),
        ],
        original_address: Some(0x1000),
        source_size: Some(2),
        layout_size: None,
    };
    let container = container_with_text(0x1000, vec![0; 4]);
    let plan = RewritePlan::from_instructions(vec![branch], Some(&container));
    let layout = lay_out(&plan, 0x5000, Some(&container)).expect("widen far conditional branch");
    let output = emit(&plan, &layout, Some(&container))
        .expect("emit widened conditional branch")
        .bytes;
    assert_eq!(output.len(), 8);

    let decoded = crate::isa::armv7::sweep::disassemble_bytes(0x5000, &output)
        .expect("decode widened branch pair");
    assert_eq!(decoded.len(), 2);
    let far_target = decoded[1]
        .operands
        .iter()
        .find_map(|operand| match operand {
            crate::isa::armv7::operand::DecodedOperand::BranchTarget(target) => Some(*target),
            _ => None,
        });
    assert_eq!(far_target, Some(0x50_0000));
}

#[test]
fn thumb16_out_of_range_literal_is_a_layout_error() {
    // More than 1020 bytes of insertion puts a 16-bit literal load beyond
    // its forward-only reach. Layout must reject it before emission rather
    // than silently truncating the displacement.
    let constant = ConstantId(7);
    let mut ldr = lifted_instruction::<ThumbIsa>(0x1000, &[0x00, 0x48]);
    retarget_literal_to_constant(&mut ldr, constant);
    let bx = lifted_instruction::<ThumbIsa>(0x1002, &[0x70, 0x47]);
    let container = container_with_text(0x1000, vec![0; 16]);
    let mut plan = RewritePlan::from_instructions(vec![ldr, bx], Some(&container));
    plan.blocks[0].ops.push(RewriteOp::Raw(vec![0; 1024]));
    plan.blocks[0].ops.push(RewriteOp::Data(DataOp {
        id: constant,
        original_address: Some(0x1004),
        bytes: 0x1122_3344u32.to_le_bytes().to_vec(),
        align: 4,
    }));

    let error = lay_out(&plan, 0x5000, Some(&container)).expect_err("layout must fail");
    assert!(matches!(error, LayoutError::DisplacementTooLarge { .. }));
}

#[test]
fn duplicate_inline_data_constant_is_a_layout_error() {
    let mut plan = RewritePlan::<ThumbIsa>::new();
    plan.blocks.push(crate::rewrite::RewriteBlock {
        id: crate::mc::BasicBlockId(0),
        ops: vec![
            RewriteOp::Data(DataOp {
                id: ConstantId(3),
                original_address: None,
                bytes: vec![0; 4],
                align: 4,
            }),
            RewriteOp::Data(DataOp {
                id: ConstantId(3),
                original_address: None,
                bytes: vec![0; 4],
                align: 4,
            }),
        ],
    });
    let error = lay_out(&plan, 0x5000, None).expect_err("duplicate id must fail");
    assert!(matches!(
        error,
        LayoutError::DuplicateConstant { constant_id: 3 }
    ));
}

#[test]
fn misaligned_inline_data_constant_is_a_layout_error() {
    let mut plan = RewritePlan::<ThumbIsa>::new();
    plan.blocks.push(crate::rewrite::RewriteBlock {
        id: crate::mc::BasicBlockId(0),
        ops: vec![
            RewriteOp::Raw(vec![0; 2]),
            RewriteOp::Data(DataOp {
                id: ConstantId(4),
                original_address: None,
                bytes: vec![0; 4],
                align: 4,
            }),
        ],
    });
    let error = lay_out(&plan, 0x5000, None).expect_err("misalignment must fail");
    assert!(matches!(
        error,
        LayoutError::ConstantMisaligned {
            constant_id: 4,
            address: 0x5002,
            alignment: 4,
        }
    ));
}
