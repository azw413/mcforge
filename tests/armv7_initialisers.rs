use std::path::PathBuf;

use mcforge::container::{Container, DynamicEntry};
use mcforge::isa::armv7::arm::{ArmIsa, ArmMnemonicGenerated};
use mcforge::isa::armv7::operand::{DecodedOperand, Register, RegisterClass};
use mcforge::isa::armv7::{ThumbIsa, ThumbMnemonicGenerated};
use mcforge::isa::RewriteBackend;
use mcforge::rewrite::{
    BinaryEditor, EditError, InitialiserPosition, RewriteInstruction, RewriteOperand,
};

const R_ARM_RELATIVE: u32 = 23;
const DT_NULL: u64 = 0;
const DT_REL: u64 = 17;
const DT_RELSZ: u64 = 18;
const DT_RELENT: u64 = 19;
const DT_INIT_ARRAY: u64 = 25;
const DT_INIT_ARRAYSZ: u64 = 27;
const DT_RELCOUNT: u64 = 0x6fff_fffa;
const PT_LOAD: u32 = 1;
const PT_DYNAMIC: u32 = 2;

fn fixture(mode: &str, with_init: bool) -> (Vec<u8>, Container) {
    let kind = if with_init { "init" } else { "no-init" };
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(format!("elf-armv7-android-{mode}-{kind}.so"));
    let bytes = std::fs::read(&path).expect("read ARMv7 initialiser fixture");
    let container = Container::from_bytes(&bytes).expect("parse ARMv7 fixture");
    (bytes, container)
}

fn arm_ret() -> Vec<RewriteInstruction<ArmIsa>> {
    vec![RewriteInstruction {
        mnemonic: ArmMnemonicGenerated::Bx,
        operands: vec![
            RewriteOperand::Decoded(DecodedOperand::Condition(14)),
            RewriteOperand::Decoded(DecodedOperand::Register(Register {
                class: RegisterClass::R,
                index: 14,
            })),
        ],
        original_address: None,
        source_size: None,
        layout_size: None,
    }]
}

fn thumb_ret() -> Vec<RewriteInstruction<ThumbIsa>> {
    vec![RewriteInstruction {
        mnemonic: ThumbMnemonicGenerated::Bx,
        operands: vec![RewriteOperand::Decoded(DecodedOperand::Register(
            Register {
                class: RegisterClass::R,
                index: 14,
            },
        ))],
        original_address: None,
        source_size: None,
        layout_size: None,
    }]
}

fn section<'a>(container: &'a Container, name: &str) -> &'a mcforge::container::Section {
    container
        .sections
        .iter()
        .find(|section| section.name == name)
        .unwrap_or_else(|| panic!("missing section {name}"))
}

fn read_va(bytes: &[u8], container: &Container, address: u64, len: usize) -> Vec<u8> {
    let image = container.elf_image.as_ref().expect("ELF image");
    for header in &image.program_headers {
        if header.p_type != PT_LOAD
            || address < header.p_vaddr
            || address + len as u64 > header.p_vaddr + header.p_filesz
        {
            continue;
        }
        let offset = (header.p_offset + address - header.p_vaddr) as usize;
        return bytes[offset..offset + len].to_vec();
    }
    panic!(
        "VA {address:#x}..{:#x} is not file-backed",
        address + len as u64
    );
}

/// Read dynamic metadata through PT_DYNAMIC, not the stale original section
/// header after the finalizer relocates `.dynamic` into an appended segment.
fn dynamic(bytes: &[u8], container: &Container) -> Vec<DynamicEntry> {
    let image = container.elf_image.as_ref().expect("ELF image");
    let header = image
        .program_headers
        .iter()
        .find(|header| header.p_type == PT_DYNAMIC)
        .expect("PT_DYNAMIC");
    let offset = header.p_offset as usize;
    let size = header.p_filesz as usize;
    assert_eq!(size % 8, 0, "Elf32_Dyn entry size");
    bytes[offset..offset + size]
        .as_chunks::<8>()
        .0
        .iter()
        .map(|entry| DynamicEntry {
            tag: u32::from_le_bytes(entry[0..4].try_into().unwrap()) as u64,
            value: u32::from_le_bytes(entry[4..8].try_into().unwrap()) as u64,
        })
        .collect()
}

fn tag(entries: &[DynamicEntry], wanted: u64) -> u64 {
    entries
        .iter()
        .find(|entry| entry.tag == wanted)
        .unwrap_or_else(|| panic!("missing dynamic tag {wanted:#x}"))
        .value
}

fn read_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn thumb_word(bytes: &[u8], offset: usize) -> u32 {
    let first = u16::from_le_bytes(bytes[offset..offset + 2].try_into().unwrap()) as u32;
    let second = u16::from_le_bytes(bytes[offset + 2..offset + 4].try_into().unwrap()) as u32;
    (first << 16) | second
}

fn branch_targets(bytes: &[u8], address: u64, thumb: bool) -> Vec<u64> {
    if thumb {
        mcforge::isa::armv7::disassemble_bytes(address, bytes)
            .expect("disassemble Thumb wrapper")
            .iter()
            .filter_map(|instruction| {
                instruction
                    .operands
                    .iter()
                    .find_map(|operand| match operand {
                        DecodedOperand::BranchTarget(target) => Some(*target),
                        _ => None,
                    })
            })
            .collect()
    } else {
        mcforge::isa::armv7::arm::disassemble_bytes(address, bytes)
            .expect("disassemble ARM wrapper")
            .iter()
            .filter_map(|instruction| {
                instruction
                    .operands
                    .iter()
                    .find_map(|operand| match operand {
                        DecodedOperand::BranchTarget(target) => Some(*target),
                        _ => None,
                    })
            })
            .collect()
    }
}

fn assert_wrapper(
    bytes: &[u8],
    container: &Container,
    wrapper_vaddr: u64,
    wrapper_thumb: bool,
    body_vaddr: u64,
    original_encoded: u64,
) {
    let wrapper_len = if wrapper_thumb { 22 } else { 36 };
    let code = read_va(bytes, container, wrapper_vaddr, wrapper_len);
    if wrapper_thumb {
        assert_eq!(&code[0..2], &[0x1f, 0xb5], "Thumb push frame");
        assert_eq!(
            &code[6..12],
            &[0x00, 0x98, 0x01, 0x99, 0x02, 0x9a],
            "Thumb argument reloads must remain LDR, not a different opcode"
        );
        assert_eq!(
            &code[16..20],
            &[0x05, 0x9b, 0x06, 0xb0],
            "Thumb saved-LR reload and stack teardown"
        );
    } else {
        assert_eq!(&code[0..4], &[0x1f, 0x40, 0x2d, 0xe9], "ARM push frame");
        assert_eq!(
            &code[8..20],
            &[0x00, 0x00, 0x9d, 0xe5, 0x04, 0x10, 0x9d, 0xe5, 0x08, 0x20, 0x9d, 0xe5,],
            "ARM argument reloads must remain LDR, not BICS"
        );
        assert_eq!(
            &code[24..32],
            &[0x14, 0x30, 0x9d, 0xe5, 0x18, 0xd0, 0x8d, 0xe2],
            "ARM saved-LR reload and stack teardown"
        );
    }
    assert_eq!(
        branch_targets(&code, wrapper_vaddr, wrapper_thumb),
        vec![body_vaddr & !1, original_encoded & !1],
        "wrapper must call the user body and then the original constructor"
    );

    let original_thumb = original_encoded & 1 != 0;
    let expect_blx = original_thumb != wrapper_thumb;
    if wrapper_thumb {
        let user_call = thumb_word(&code, 2);
        let original_call = thumb_word(&code, 12);
        assert_eq!(user_call & 0xf800_d000, 0xf000_d000, "Thumb BL body");
        if expect_blx {
            assert_eq!(
                original_call & 0xf800_d001,
                0xf000_c000,
                "Thumb BLX original"
            );
        } else {
            assert_eq!(
                original_call & 0xf800_d000,
                0xf000_d000,
                "Thumb BL original"
            );
        }
        assert_eq!(&code[20..22], &[0x18, 0x47], "bx r3 returns via saved LR");
    } else {
        let user_call = read_u32(&code, 4);
        let original_call = read_u32(&code, 20);
        assert_eq!(user_call & 0x0f00_0000, 0x0b00_0000, "ARM BL body");
        if expect_blx {
            assert_eq!(original_call & 0xfe00_0000, 0xfa00_0000, "ARM BLX original");
        } else {
            assert_eq!(original_call & 0x0f00_0000, 0x0b00_0000, "ARM BL original");
        }
        assert_eq!(
            &code[32..36],
            &[0x13, 0xff, 0x2f, 0xe1],
            "bx r3 returns via saved LR"
        );
    }
}

fn commit_hijack<I: RewriteBackend>(
    input: &[u8],
    body: Vec<RewriteInstruction<I>>,
    position: InitialiserPosition,
) -> (Vec<u8>, Container, u64, u64, u64) {
    let container = Container::from_bytes(input).expect("parse input");
    let init = section(&container, ".init_array");
    let slot_index = match position {
        InitialiserPosition::First => 0,
        InitialiserPosition::Last => init.bytes.len() / 4 - 1,
        InitialiserPosition::Append => unreachable!(),
        _ => unreachable!(),
    };
    let original_encoded = read_u32(&init.bytes, slot_index * 4) as u64;
    let mut editor = BinaryEditor::new(&container).expect("editor");
    let body_id = editor
        .binary
        .add_initialiser("hook", body, position)
        .expect("add ARMv7 initialiser");
    let body_vaddr = editor.binary.symbol_address(body_id);
    let wrapper_vaddr = editor
        .binary
        .function_address("hook__wrapper")
        .expect("wrapper symbol");
    let written = editor.commit_to_bytes().expect("commit hijack");
    let reparsed = Container::from_bytes(&written).expect("reparse hijack");
    (
        written,
        reparsed,
        body_vaddr,
        wrapper_vaddr,
        original_encoded,
    )
}

fn check_hijack<I: RewriteBackend>(
    mode: &str,
    body: Vec<RewriteInstruction<I>>,
    wrapper_thumb: bool,
    position: InitialiserPosition,
) {
    let (input, original) = fixture(mode, true);
    let (written, output, body_vaddr, wrapper_vaddr, original_encoded) =
        commit_hijack(&input, body, position);
    let original_init = section(&original, ".init_array");
    let output_init = section(&output, ".init_array");
    let slot_index = match position {
        InitialiserPosition::First => 0,
        InitialiserPosition::Last => original_init.bytes.len() / 4 - 1,
        InitialiserPosition::Append => unreachable!(),
        _ => unreachable!(),
    };
    assert_eq!(output_init.bytes.len(), original_init.bytes.len());
    for index in 0..original_init.bytes.len() / 4 {
        let expected = if index == slot_index {
            (wrapper_vaddr & !1) | u64::from(wrapper_thumb)
        } else {
            read_u32(&original_init.bytes, index * 4) as u64
        };
        assert_eq!(read_u32(&output_init.bytes, index * 4) as u64, expected);
    }
    assert_eq!(
        section(&output, ".rel.dyn").bytes,
        section(&original, ".rel.dyn").bytes,
        "REL entries stay unchanged during a slot hijack"
    );
    assert_wrapper(
        &written,
        &output,
        wrapper_vaddr,
        wrapper_thumb,
        body_vaddr,
        original_encoded,
    );
}

#[test]
fn elf32_hijack_supports_arm_thumb_and_mixed_mode_chaining() {
    for position in [InitialiserPosition::First, InitialiserPosition::Last] {
        check_hijack("arm", arm_ret(), false, position);
        check_hijack("arm", thumb_ret(), true, position);
        check_hijack("thumb", arm_ret(), false, position);
        check_hijack("thumb", thumb_ret(), true, position);
    }
}

#[test]
fn elf32_repeated_thumb_hijack_chains_through_effective_slot() {
    let (input, _) = fixture("thumb", true);
    let container = Container::from_bytes(&input).expect("parse");
    let mut editor = BinaryEditor::new(&container).expect("editor");
    editor
        .binary
        .add_initialiser("first", thumb_ret(), InitialiserPosition::First)
        .expect("first hijack");
    let first_wrapper = editor
        .binary
        .function_address("first__wrapper")
        .expect("first wrapper");
    let second_body = editor
        .binary
        .add_initialiser("second", thumb_ret(), InitialiserPosition::First)
        .expect("second hijack");
    let second_body_vaddr = editor.binary.symbol_address(second_body);
    let second_wrapper = editor
        .binary
        .function_address("second__wrapper")
        .expect("second wrapper");
    let written = editor.commit_to_bytes().expect("commit repeated hijack");
    let output = Container::from_bytes(&written).expect("reparse");
    assert_eq!(
        read_u32(&section(&output, ".init_array").bytes, 0) as u64,
        second_wrapper | 1
    );
    assert_wrapper(
        &written,
        &output,
        second_wrapper,
        true,
        second_body_vaddr,
        first_wrapper | 1,
    );
}

fn check_append(mode: &str, thumb: bool, with_init: bool) {
    let (input, original) = fixture(mode, with_init);
    let original_dynamic = dynamic(&input, &original);
    let original_init_vaddr = original_dynamic
        .iter()
        .find(|entry| entry.tag == DT_INIT_ARRAY)
        .map(|entry| entry.value)
        .unwrap_or(0);
    let original_init_size = original_dynamic
        .iter()
        .find(|entry| entry.tag == DT_INIT_ARRAYSZ)
        .map(|entry| entry.value as usize)
        .unwrap_or(0);
    let original_init = if original_init_size == 0 {
        Vec::new()
    } else {
        read_va(&input, &original, original_init_vaddr, original_init_size)
    };
    let original_rel_vaddr = tag(&original_dynamic, DT_REL);
    let original_rel_size = tag(&original_dynamic, DT_RELSZ) as usize;
    let original_rel = read_va(&input, &original, original_rel_vaddr, original_rel_size);
    let original_relcount = tag(&original_dynamic, DT_RELCOUNT) as usize;

    let mut editor = BinaryEditor::new(&original).expect("editor");
    let body_id = if thumb {
        editor
            .binary
            .add_initialiser("append", thumb_ret(), InitialiserPosition::Append)
            .expect("append Thumb initialiser")
    } else {
        editor
            .binary
            .add_initialiser("append", arm_ret(), InitialiserPosition::Append)
            .expect("append ARM initialiser")
    };
    let body_vaddr = editor.binary.symbol_address(body_id);
    let written = editor.commit_to_bytes().expect("commit append");
    let output = Container::from_bytes(&written).expect("reparse append");
    let output_dynamic = dynamic(&written, &output);

    assert!(
        written.len() < 0x10000,
        "tiny {mode} fixture grew from {} to {} bytes with fixed 64 KiB padding",
        input.len(),
        written.len()
    );

    let expected_align = original
        .elf_image
        .as_ref()
        .expect("original ELF image")
        .program_headers
        .iter()
        .filter(|header| header.p_type == PT_LOAD)
        .map(|header| header.p_align)
        .max()
        .expect("original PT_LOAD alignment");
    assert_eq!(expected_align, 0x1000, "fixture uses 4 KiB pages");
    for header in output
        .elf_image
        .as_ref()
        .expect("output ELF image")
        .program_headers
        .iter()
        .filter(|header| header.p_type == PT_LOAD)
    {
        assert_eq!(
            header.p_align, expected_align,
            "appended PT_LOAD must preserve the input page alignment"
        );
    }

    let new_init_vaddr = tag(&output_dynamic, DT_INIT_ARRAY);
    let new_init_size = tag(&output_dynamic, DT_INIT_ARRAYSZ) as usize;
    assert_eq!(new_init_size, original_init_size + 4);
    let new_init = read_va(&written, &output, new_init_vaddr, new_init_size);
    let mut expected_init = original_init.clone();
    expected_init.extend_from_slice(&(((body_vaddr & !1) | u64::from(thumb)) as u32).to_le_bytes());
    assert_eq!(
        new_init, expected_init,
        "REL slot contains its implicit addend"
    );

    let new_rel_vaddr = tag(&output_dynamic, DT_REL);
    let new_rel_size = tag(&output_dynamic, DT_RELSZ) as usize;
    assert_eq!(new_rel_size, original_rel_size + 8);
    assert_eq!(tag(&output_dynamic, DT_RELENT), 8);
    assert_eq!(
        tag(&output_dynamic, DT_RELCOUNT),
        original_relcount as u64 + 1
    );
    let new_rel = read_va(&written, &output, new_rel_vaddr, new_rel_size);

    let mut expected_rel: Vec<(u32, u32)> = original_rel
        .as_chunks::<8>()
        .0
        .iter()
        .map(|entry| {
            let mut offset = read_u32(entry, 0);
            let info = read_u32(entry, 4);
            let offset64 = offset as u64;
            if original_init_size > 0
                && offset64 >= original_init_vaddr
                && offset64 < original_init_vaddr + original_init_size as u64
            {
                offset = (new_init_vaddr + offset64 - original_init_vaddr) as u32;
            }
            (offset, info)
        })
        .collect();
    expected_rel.insert(
        original_relcount,
        (
            (new_init_vaddr + original_init_size as u64) as u32,
            R_ARM_RELATIVE,
        ),
    );
    let actual_rel: Vec<(u32, u32)> = new_rel
        .as_chunks::<8>()
        .0
        .iter()
        .map(|entry| (read_u32(entry, 0), read_u32(entry, 4)))
        .collect();
    assert_eq!(actual_rel, expected_rel);
    assert_eq!(
        output_dynamic
            .iter()
            .filter(|entry| entry.tag == DT_INIT_ARRAY)
            .count(),
        1
    );
    assert!(output_dynamic.iter().any(|entry| entry.tag == DT_NULL));
}

#[test]
fn elf32_append_rebuilds_rel_and_dynamic_metadata() {
    for with_init in [false, true] {
        check_append("arm", false, with_init);
        check_append("thumb", true, with_init);
    }
}

#[test]
fn elf32_append_preserves_a_prior_hijack_when_rebuilding_the_carrier() {
    let (_, original) = fixture("thumb", true);
    let original_init = section(&original, ".init_array").bytes.clone();
    let original_first = read_u32(&original_init, 0) as u64;
    let original_second = read_u32(&original_init, 4) as u64;
    let mut editor = BinaryEditor::new(&original).expect("editor");
    editor
        .binary
        .add_initialiser("hijack", thumb_ret(), InitialiserPosition::First)
        .expect("hijack before append");
    let hijack_wrapper = editor
        .binary
        .function_address("hijack__wrapper")
        .expect("hijack wrapper");
    let hijack_body = editor
        .binary
        .function_address("hijack__body")
        .expect("hijack body");
    let append_body = editor
        .binary
        .add_initialiser("append", thumb_ret(), InitialiserPosition::Append)
        .expect("append after hijack");
    let append_body_vaddr = editor.binary.symbol_address(append_body);
    let written = editor.commit_to_bytes().expect("commit combined edit");
    let output = Container::from_bytes(&written).expect("reparse combined edit");
    let output_dynamic = dynamic(&written, &output);
    let init_vaddr = tag(&output_dynamic, DT_INIT_ARRAY);
    let init_size = tag(&output_dynamic, DT_INIT_ARRAYSZ) as usize;
    assert_eq!(init_size, original_init.len() + 4);
    let init = read_va(&written, &output, init_vaddr, init_size);
    assert_eq!(read_u32(&init, 0) as u64, hijack_wrapper | 1);
    assert_eq!(read_u32(&init, 4) as u64, original_second);
    assert_eq!(read_u32(&init, 8) as u64, append_body_vaddr | 1);
    assert_wrapper(
        &written,
        &output,
        hijack_wrapper,
        true,
        hijack_body,
        original_first,
    );

    let rel_vaddr = tag(&output_dynamic, DT_REL);
    let rel_size = tag(&output_dynamic, DT_RELSZ) as usize;
    let rel = read_va(&written, &output, rel_vaddr, rel_size);
    let entries: Vec<(u32, u32)> = rel
        .as_chunks::<8>()
        .0
        .iter()
        .map(|entry| (read_u32(entry, 0), read_u32(entry, 4)))
        .collect();
    assert!(entries.contains(&(init_vaddr as u32, R_ARM_RELATIVE)));
    assert!(entries.contains(&((init_vaddr + 4) as u32, R_ARM_RELATIVE)));
    assert_eq!(
        entries.last(),
        Some(&((init_vaddr + 8) as u32, R_ARM_RELATIVE))
    );
}

#[test]
fn elf32_initialiser_rejects_missing_or_malformed_carriers() {
    let (_, no_init_container) = fixture("arm", false);
    let mut editor = BinaryEditor::new(&no_init_container).expect("editor");
    assert_eq!(
        editor
            .binary
            .add_initialiser("missing", arm_ret(), InitialiserPosition::First)
            .unwrap_err(),
        EditError::NoExistingInitArray
    );

    let (_, container) = fixture("arm", true);
    let mut without_rel = container.clone();
    without_rel
        .sections
        .retain(|section| section.name != ".rel.dyn");
    let mut editor = BinaryEditor::new(&without_rel).expect("editor");
    assert_eq!(
        editor
            .binary
            .add_initialiser("missing", arm_ret(), InitialiserPosition::Append)
            .unwrap_err(),
        EditError::NoExistingRelDyn
    );

    let init_vaddr = section(&container, ".init_array").address;
    let rel_idx = container
        .sections
        .iter()
        .position(|section| section.name == ".rel.dyn")
        .unwrap();
    let mut wrong_target = container.sections[rel_idx].bytes.clone();
    for entry in wrong_target.as_chunks_mut::<8>().0 {
        if read_u32(entry, 0) as u64 == init_vaddr {
            entry[0..4].copy_from_slice(&0u32.to_le_bytes());
        }
    }
    let wrong_container =
        container.with_section_bytes(mcforge::container::SectionId(rel_idx), wrong_target);
    let mut editor = BinaryEditor::new(&wrong_container).expect("editor");
    assert_eq!(
        editor
            .binary
            .add_initialiser("wrong", arm_ret(), InitialiserPosition::First)
            .unwrap_err(),
        EditError::NoMatchingRelDynEntry {
            init_array_vaddr: init_vaddr
        }
    );

    let mut mismatched = container.clone();
    mismatched
        .elf_image
        .as_mut()
        .unwrap()
        .dynamic
        .iter_mut()
        .find(|entry| entry.tag == DT_RELSZ)
        .unwrap()
        .value += 8;
    let mut editor = BinaryEditor::new(&mismatched).expect("editor");
    assert_eq!(
        editor
            .binary
            .add_initialiser("mismatched", arm_ret(), InitialiserPosition::First)
            .unwrap_err(),
        EditError::MalformedInitialiserSection(
            ".rel.dyn does not exactly match DT_REL/DT_RELSZ/DT_RELENT"
        )
    );

    let mut malformed = container.sections[rel_idx].bytes.clone();
    malformed.pop();
    let malformed_container =
        container.with_section_bytes(mcforge::container::SectionId(rel_idx), malformed);
    let mut editor = BinaryEditor::new(&malformed_container).expect("editor");
    assert_eq!(
        editor
            .binary
            .add_initialiser("malformed", arm_ret(), InitialiserPosition::First)
            .unwrap_err(),
        EditError::MalformedInitialiserSection(".rel.dyn length is not a multiple of eight")
    );
}
