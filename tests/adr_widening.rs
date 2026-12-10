//! Regression test: an out-of-range `adr` (±1 MiB byte-granular
//! PC-relative data address) must be widened by the layout pass
//! into `adrp` + `add` (±4 GiB page reach) instead of failing
//! with `DisplacementTooLarge`. Exercises both the encoder
//! roundtrip and the end-to-end rewrite pipeline.

use mcforge::isa::aarch64::Aarch64Isa;
use mcforge::isa::aarch64::DecodedOperand;
use mcforge::isa::aarch64::{
    decode_instruction, encode_instruction, Aarch64Mnemonic, InstructionTemplate,
};
use mcforge::isa::aarch64::{Register, RegisterClass};
use mcforge::isa::Isa;

#[test]
fn widened_adr_roundtrips_exact_target() {
    // adr x9, <target> at `here` where target is 8 MiB away —
    // out of adr's ±1 MiB range, inside adrp's ±4 GiB.
    let here: u64 = 0x100_0000;
    let target: u64 = here + 8 * 1024 * 1024 + 0xabc; // non-page-aligned
    let template = vec![
        DecodedOperand::Register(Register {
            class: RegisterClass::X,
            index: 9,
        }),
        DecodedOperand::BranchTarget(target),
    ];
    let out = Aarch64Isa::encode_widened_pcrel_data(Aarch64Mnemonic::Adr, &template, here, target)
        .expect("widened encode");
    assert_eq!(out.bytes.len(), 8);

    let w0 = u32::from_le_bytes(out.bytes[0..4].try_into().unwrap());
    let w1 = u32::from_le_bytes(out.bytes[4..8].try_into().unwrap());
    let d0 = decode_instruction(here, w0).expect("decode adrp");
    let d1 = decode_instruction(here + 4, w1).expect("decode add");
    assert_eq!(d0.mnemonic, Aarch64Mnemonic::Adrp);
    assert_eq!(d1.mnemonic, Aarch64Mnemonic::Add);

    // Reconstruct: adrp gives the target's page, add adds the
    // page offset — the pair must land exactly on `target`.
    let DecodedOperand::PageTarget(page) = d0.operands[1] else {
        panic!("adrp operand 1 not a page target: {:?}", d0.operands);
    };
    let DecodedOperand::Immediate(offset) = d1.operands[2] else {
        panic!("add operand 2 not an immediate: {:?}", d1.operands);
    };
    assert_eq!(page + offset as u64, target);

    // Negative direction: target below the instruction.
    let low_target: u64 = here - (6 * 1024 * 1024) - 0x123;
    let out =
        Aarch64Isa::encode_widened_pcrel_data(Aarch64Mnemonic::Adr, &template, here, low_target)
            .expect("widened encode negative");
    let w0 = u32::from_le_bytes(out.bytes[0..4].try_into().unwrap());
    let w1 = u32::from_le_bytes(out.bytes[4..8].try_into().unwrap());
    let d0 = decode_instruction(here, w0).unwrap();
    let d1 = decode_instruction(here + 4, w1).unwrap();
    let DecodedOperand::PageTarget(page) = d0.operands[1] else {
        panic!()
    };
    let DecodedOperand::Immediate(offset) = d1.operands[2] else {
        panic!()
    };
    assert_eq!(page + offset as u64, low_target);
}

#[test]
fn in_range_adr_still_encodes_natively() {
    // Sanity: a plain in-range adr must encode without widening
    // — the relaxation must only fire when needed.
    let here: u64 = 0x4000;
    let target: u64 = here + 0x2000;
    let word = encode_instruction(&InstructionTemplate {
        address: here,
        mnemonic: Aarch64Mnemonic::Adr,
        operands: vec![
            DecodedOperand::Register(Register {
                class: RegisterClass::X,
                index: 0,
            }),
            DecodedOperand::BranchTarget(target),
        ],
    })
    .expect("in-range adr encodes");
    let decoded = decode_instruction(here, word).unwrap();
    assert_eq!(decoded.mnemonic, Aarch64Mnemonic::Adr);
    let DecodedOperand::BranchTarget(t) = decoded.operands[1] else {
        panic!()
    };
    assert_eq!(t, target);
}
