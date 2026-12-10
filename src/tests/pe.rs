//! Tests for the PE writer's round-trip + in-place section-override
//! logic.
//!
//! These build a `Container` + `PeImage` by hand (synthesizing a tiny
//! fake image) so the suite stays hermetic — no committed PE binaries.
//! The full read→write path was additionally verified by hand against a
//! real PE32+ EFI executable during development.

use crate::container::pe_image::{PeImage, PeSectionFile};
use crate::container::{
    Architecture, BinaryFormat, Container, ContainerKind, Section, SectionId, SectionKind,
};

/// Build a fake 16-byte PE image with a single `.text` section whose
/// raw data occupies file offsets 8..12, and a neutral container whose
/// `.text` bytes are `text`.
fn fake_pe(text: Vec<u8>) -> Container {
    let raw_bytes = vec![
        0, 1, 2, 3, 4, 5, 6, 7, 0xAA, 0xBB, 0xCC, 0xDD, 12, 13, 14, 15,
    ];
    let pe_image = PeImage {
        raw_bytes,
        sections: vec![PeSectionFile {
            name: ".text".to_string(),
            file_offset: 8,
            file_size: 4,
        }],
        image_base: 0x1_4000_0000,
        entry_point: 0,
        imports: Vec::new(),
        exports: Vec::new(),
        base_relocs: Vec::new(),
        headers: None,
        runtime_functions: Vec::new(),
    };
    Container {
        format: BinaryFormat::Pe,
        architecture: Architecture::X86_64,
        kind: ContainerKind::Executable,
        sections: vec![Section {
            id: SectionId(0),
            name: ".text".to_string(),
            address: 0x1000,
            size: text.len() as u64,
            bytes: text,
            kind: SectionKind::Text,
            align: 16,
            flags: None,
            raw_sh_type: None,
        }],
        symbols: Vec::new(),
        relocations: Vec::new(),
        file_flags: None,
        elf_image: None,
        macho_image: None,
        pe_image: Some(pe_image),
        dwarf: None,
    }
}

#[test]
fn pe_no_edit_round_trip_is_byte_identical() {
    // The container's .text matches the captured raw bytes, so emitting
    // reproduces the input verbatim.
    let container = fake_pe(vec![0xAA, 0xBB, 0xCC, 0xDD]);
    let out = container.to_bytes().expect("pe write");
    assert_eq!(out, container.pe_image.as_ref().unwrap().raw_bytes);
}

#[test]
fn pe_in_place_edit_overrides_only_that_section() {
    // Replace .text bytes; only file offsets 8..12 should change.
    let container = fake_pe(vec![0x11, 0x22, 0x33, 0x44]);
    let out = container.to_bytes().expect("pe write");
    assert_eq!(&out[8..12], &[0x11, 0x22, 0x33, 0x44]);
    // Everything outside the section is untouched.
    assert_eq!(&out[..8], &[0, 1, 2, 3, 4, 5, 6, 7]);
    assert_eq!(&out[12..], &[12, 13, 14, 15]);
}

#[test]
fn pe_length_growing_edit_is_rejected() {
    // A .text override longer than the captured raw size can't be done
    // in place — the writer must refuse rather than corrupt the image.
    let container = fake_pe(vec![0x11, 0x22, 0x33, 0x44, 0x55]); // 5 > 4
    assert!(container.to_bytes().is_err());
}

#[test]
fn pe_shorter_edit_overrides_prefix_only() {
    // A shorter override writes its bytes and leaves the rest of the
    // section's raw bytes intact (tail not zeroed).
    let container = fake_pe(vec![0x11, 0x22]);
    let out = container.to_bytes().expect("pe write");
    assert_eq!(&out[8..12], &[0x11, 0x22, 0xCC, 0xDD]);
}

// --- Appending a section (PeAppendedSection.md, Phase 1) -------------------
//
// These synthesise real (if minimal) PE32+ images in memory with
// `object::write::pe::Writer`, so the writer is exercised against genuine
// header layouts without committing binaries.

use crate::container::pe_image::PeHeaders;
use crate::container::pe_writer::{
    appended_section_rva, checksum, write_with_appended_section, PeAppendedSection,
    CODE_SECTION_CHARACTERISTICS,
};

const FILE_ALIGN: u32 = 0x200;
const SECTION_ALIGN: u32 = 0x1000;

/// A PE32+ executable with `.text` plus `data_sections` extra sections
/// (named `.d0`, `.d1`, ...), followed by `overlay` bytes and then, if
/// given, a certificate table. Header layout: 0x148 bytes of DOS + NT
/// headers, then 40 bytes per section header, padded to 0x200 — so up to
/// three sections leave room for a fourth header, and four don't.
fn synth_pe(data_sections: usize, overlay: &[u8], cert: Option<&[u8]>) -> Vec<u8> {
    use object::pe;
    use object::write::pe::{NtHeaders, Writer};

    let mut data = Vec::new();
    let mut w = Writer::new(true, SECTION_ALIGN, FILE_ALIGN, &mut data);
    w.reserve_dos_header();
    w.reserve_nt_headers(16);
    w.reserve_section_headers(1 + data_sections as u16);
    let text = w.reserve_text_section(16);
    let datas: Vec<_> = (0..data_sections)
        .map(|i| {
            let mut name = [0u8; 8];
            name[..3].copy_from_slice(format!(".d{i}").as_bytes());
            let flags = pe::IMAGE_SCN_CNT_INITIALIZED_DATA | pe::IMAGE_SCN_MEM_READ;
            w.reserve_section(name, flags, 16, 16)
        })
        .collect();
    let overlay_offset = w.reserve(overlay.len() as u32, 1);
    if let Some(cert) = cert {
        w.reserve_certificate_table(cert.len() as u32);
    }

    w.write_empty_dos_header().unwrap();
    w.write_nt_headers(NtHeaders {
        machine: pe::IMAGE_FILE_MACHINE_AMD64,
        time_date_stamp: 0,
        characteristics: pe::IMAGE_FILE_EXECUTABLE_IMAGE | pe::IMAGE_FILE_LARGE_ADDRESS_AWARE,
        major_linker_version: 0,
        minor_linker_version: 0,
        address_of_entry_point: text.virtual_address,
        image_base: 0x1_4000_0000,
        major_operating_system_version: 6,
        minor_operating_system_version: 0,
        major_image_version: 0,
        minor_image_version: 0,
        major_subsystem_version: 6,
        minor_subsystem_version: 0,
        subsystem: pe::IMAGE_SUBSYSTEM_WINDOWS_CUI,
        dll_characteristics: 0,
        size_of_stack_reserve: 0x10_0000,
        size_of_stack_commit: 0x1000,
        size_of_heap_reserve: 0x10_0000,
        size_of_heap_commit: 0x1000,
    });
    w.write_section_headers();
    w.write_section(text.file_offset, &[0xc3; 16]);
    for (i, range) in datas.iter().enumerate() {
        w.write_section(range.file_offset, &[0x10 + i as u8; 16]);
    }
    if !overlay.is_empty() {
        w.pad_until(overlay_offset);
        w.write(overlay);
    }
    if let Some(cert) = cert {
        w.write_certificate_table(cert);
    }
    data
}

fn parse(bytes: &[u8]) -> Container {
    Container::from_bytes(bytes).expect("parse synthetic PE")
}

fn headers_of(bytes: &[u8]) -> PeHeaders {
    PeHeaders::parse(bytes).expect("PE headers")
}

/// Raw data of every section, keyed by name, read through `object`.
fn section_data(bytes: &[u8]) -> Vec<(String, Vec<u8>)> {
    use object::{Object, ObjectSection};
    let file = object::File::parse(bytes).expect("object parses output");
    file.sections()
        .map(|s| (s.name().unwrap().to_string(), s.data().unwrap().to_vec()))
        .collect()
}

fn code_section(bytes: Vec<u8>) -> PeAppendedSection {
    PeAppendedSection {
        name: ".mcf".to_string(),
        bytes,
        characteristics: CODE_SECTION_CHARACTERISTICS,
        base_relocs: Vec::new(),
        runtime_functions: Vec::new(),
        tls_callbacks: Vec::new(),
    }
}

fn assert_checksum_valid(bytes: &[u8]) {
    let headers = headers_of(bytes);
    let at = headers.optional_header_offset as usize + 64;
    let stored = u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
    assert_eq!(stored, checksum(bytes, at), "stored CheckSum is correct");
}

#[test]
fn pe_headers_parse_a_synthetic_image() {
    let bytes = synth_pe(2, &[], None);
    let headers = headers_of(&bytes);
    assert!(headers.pe32_plus);
    assert_eq!(headers.file_alignment, FILE_ALIGN);
    assert_eq!(headers.section_alignment, SECTION_ALIGN);
    assert_eq!(headers.size_of_headers, 0x200);
    assert_eq!(headers.sections.len(), 3);
    assert_eq!(&headers.sections[0].raw_name, b".text\0\0\0");
    assert_eq!(headers.next_section_rva(), 0x4000);
    assert!(parse(&bytes).pe_image.unwrap().headers.is_some());
}

#[test]
fn pe_append_section_when_headers_have_room() {
    let bytes = synth_pe(2, &[], None);
    let container = parse(&bytes);
    let rva = appended_section_rva(container.pe_image.as_ref().unwrap()).unwrap();
    let out = write_with_appended_section(&container, &code_section(vec![0xcc; 5])).unwrap();

    assert_eq!(out.rva, rva);
    assert_eq!(out.headers_grew_by, 0);
    assert!(!out.signature_stripped);
    let headers = headers_of(&out.bytes);
    assert_eq!(headers.sections.len(), 4);
    let new = &headers.sections[3];
    assert_eq!(&new.raw_name, b".mcf\0\0\0\0");
    assert_eq!((new.virtual_address, new.virtual_size), (rva, 5));
    assert_eq!(new.size_of_raw_data, FILE_ALIGN);
    assert_eq!(new.characteristics, CODE_SECTION_CHARACTERISTICS);
    assert_eq!(headers.size_of_image, rva + SECTION_ALIGN);
    assert_checksum_valid(&out.bytes);

    // Old sections unchanged; the new one holds the bytes.
    let before = section_data(&bytes);
    let after = section_data(&out.bytes);
    assert_eq!(&after[..3], &before[..]);
    assert_eq!(after[3].0, ".mcf");
    assert_eq!(&after[3].1[..5], &[0xcc; 5]);
}

#[test]
fn pe_append_section_grows_headers_when_full() {
    // Four sections fill the 0x200-byte headers; a fifth header needs more.
    let bytes = synth_pe(3, &[], None);
    let before = headers_of(&bytes);
    let container = parse(&bytes);
    let out = write_with_appended_section(&container, &code_section(vec![0xcc; 5])).unwrap();

    assert_eq!(out.headers_grew_by, FILE_ALIGN);
    let after = headers_of(&out.bytes);
    assert_eq!(after.size_of_headers, before.size_of_headers + FILE_ALIGN);
    for (old, new) in before.sections.iter().zip(&after.sections) {
        assert_eq!(new.virtual_address, old.virtual_address, "RVAs don't move");
        assert_eq!(
            new.pointer_to_raw_data,
            old.pointer_to_raw_data + FILE_ALIGN,
            "data moves in the file"
        );
    }
    assert_eq!(&section_data(&out.bytes)[..4], &section_data(&bytes)[..]);
    assert_checksum_valid(&out.bytes);
}

#[test]
fn pe_append_section_goes_before_the_overlay() {
    let overlay = b"OVERLAY-PAYLOAD!";
    let bytes = synth_pe(1, overlay, None);
    let container = parse(&bytes);
    let out = write_with_appended_section(&container, &code_section(vec![0xcc; 5])).unwrap();

    let headers = headers_of(&out.bytes);
    let new = headers.sections.last().unwrap();
    let new_end = (new.pointer_to_raw_data + new.size_of_raw_data) as usize;
    assert_eq!(
        &out.bytes[new_end..],
        overlay,
        "overlay follows the new section"
    );
    assert_eq!(headers.end_of_section_data(), new_end as u64);
}

#[test]
fn pe_append_section_strips_a_trailing_signature() {
    let cert = [0x5a; 64];
    let bytes = synth_pe(1, &[], Some(&cert));
    assert_ne!(
        headers_of(&bytes).data_directories[4],
        (0, 0),
        "fixture is signed"
    );
    let container = parse(&bytes);
    let out = write_with_appended_section(&container, &code_section(vec![0xcc; 5])).unwrap();

    assert!(out.signature_stripped);
    assert_eq!(headers_of(&out.bytes).data_directories[4], (0, 0));
    assert!(!out.bytes.ends_with(&cert), "certificate bytes removed");
    assert_checksum_valid(&out.bytes);
}

#[test]
fn pe_in_place_edit_strips_signature_and_fixes_checksum() {
    let bytes = synth_pe(1, &[], Some(&[0x5a; 64]));
    // No edit: byte-identical, signature intact.
    assert_eq!(parse(&bytes).to_bytes().unwrap(), bytes);

    let mut container = parse(&bytes);
    let text = container
        .sections
        .iter_mut()
        .find(|s| s.name == ".text")
        .unwrap();
    text.bytes[0] = 0x90;
    let out = container.to_bytes().unwrap();
    assert_eq!(headers_of(&out).data_directories[4], (0, 0));
    assert_checksum_valid(&out);
}

#[test]
fn pe_append_section_rejects_bad_input() {
    let container = parse(&synth_pe(1, &[], None));
    let mut long = code_section(vec![0xcc]);
    long.name = ".ninechar".to_string();
    assert!(write_with_appended_section(&container, &long).is_err());
    assert!(write_with_appended_section(&container, &code_section(Vec::new())).is_err());
}

// --- Base relocations (PeAppendedSection.md, Phase 2) ----------------------

const SYNTH_BASE: u64 = 0x1_4000_0000;

/// A PE32+ image with `.text`, a `.d0` section whose first 8 bytes hold a
/// pointer to `.text` (with a DIR64 base relocation), and `.reloc`.
/// Returns the bytes and the pointer slot's VA.
fn synth_pe_with_pointer() -> (Vec<u8>, u64) {
    use object::pe;
    use object::write::pe::{NtHeaders, Writer};

    let mut data = Vec::new();
    let mut w = Writer::new(true, SECTION_ALIGN, FILE_ALIGN, &mut data);
    w.reserve_dos_header();
    w.reserve_nt_headers(16);
    w.reserve_section_headers(3);
    let text = w.reserve_text_section(16);
    let flags = pe::IMAGE_SCN_CNT_INITIALIZED_DATA | pe::IMAGE_SCN_MEM_READ;
    let d0 = w.reserve_section(*b".d0\0\0\0\0\0", flags, 16, 16);
    w.add_reloc(d0.virtual_address, pe::IMAGE_REL_BASED_DIR64);
    w.reserve_reloc_section();

    w.write_empty_dos_header().unwrap();
    w.write_nt_headers(NtHeaders {
        machine: pe::IMAGE_FILE_MACHINE_AMD64,
        time_date_stamp: 0,
        characteristics: pe::IMAGE_FILE_EXECUTABLE_IMAGE | pe::IMAGE_FILE_LARGE_ADDRESS_AWARE,
        major_linker_version: 0,
        minor_linker_version: 0,
        address_of_entry_point: text.virtual_address,
        image_base: SYNTH_BASE,
        major_operating_system_version: 6,
        minor_operating_system_version: 0,
        major_image_version: 0,
        minor_image_version: 0,
        major_subsystem_version: 6,
        minor_subsystem_version: 0,
        subsystem: pe::IMAGE_SUBSYSTEM_WINDOWS_CUI,
        dll_characteristics: pe::IMAGE_DLLCHARACTERISTICS_DYNAMIC_BASE,
        size_of_stack_reserve: 0x10_0000,
        size_of_stack_commit: 0x1000,
        size_of_heap_reserve: 0x10_0000,
        size_of_heap_commit: 0x1000,
    });
    w.write_section_headers();
    w.write_section(text.file_offset, &[0xc3; 16]);
    let mut d0_bytes = (SYNTH_BASE + text.virtual_address as u64)
        .to_le_bytes()
        .to_vec();
    d0_bytes.resize(16, 0);
    w.write_section(d0.file_offset, &d0_bytes);
    w.write_reloc_section();
    (data, SYNTH_BASE + d0.virtual_address as u64)
}

/// Base relocations as `object` reads them back: (VA, type).
fn read_base_relocs(bytes: &[u8]) -> Vec<(u64, u16)> {
    let container = parse(bytes);
    let image = container.pe_image.unwrap();
    image
        .base_relocs
        .iter()
        .map(|r| (r.address, r.typ))
        .collect()
}

fn set_section_bytes(container: &mut Container, va: u64, bytes: &[u8]) {
    let id = container.section_for_address(va).unwrap();
    let section = &mut container.sections[id.0];
    let off = (va - section.address) as usize;
    section.bytes[off..off + bytes.len()].copy_from_slice(bytes);
}

#[test]
fn pe_edit_over_a_relocated_slot_drops_its_base_reloc() {
    let (bytes, slot) = synth_pe_with_pointer();
    assert_eq!(read_base_relocs(&bytes), vec![(slot, 10)]);

    // Overwrite the pointer with code-like bytes: the loader must no longer
    // add the rebase delta there.
    let mut container = parse(&bytes);
    set_section_bytes(&mut container, slot, &[0x90; 8]);
    let out = container.to_bytes().unwrap();
    assert_eq!(read_base_relocs(&out), vec![]);
    assert_checksum_valid(&out);
}

#[test]
fn pe_edit_storing_another_image_pointer_keeps_its_base_reloc() {
    let (bytes, slot) = synth_pe_with_pointer();
    let mut container = parse(&bytes);
    // Redirect the slot to another address inside the image.
    set_section_bytes(&mut container, slot, &(SYNTH_BASE + 0x1008).to_le_bytes());
    let out = container.to_bytes().unwrap();
    assert_eq!(read_base_relocs(&out), vec![(slot, 10)]);
}

#[test]
fn pe_edit_elsewhere_leaves_the_reloc_table_untouched() {
    let (bytes, _slot) = synth_pe_with_pointer();
    let mut container = parse(&bytes);
    let text = container
        .sections
        .iter_mut()
        .find(|s| s.name == ".text")
        .unwrap();
    text.bytes[0] = 0x90;
    let out = container.to_bytes().unwrap();
    let reloc_dir = |b: &[u8]| headers_of(b).data_directories[5];
    assert_eq!(reloc_dir(&out), reloc_dir(&bytes));
    assert_eq!(read_base_relocs(&out), read_base_relocs(&bytes));
}

#[test]
fn pe_append_adds_base_relocs_for_the_new_section() {
    let (bytes, slot) = synth_pe_with_pointer();
    let container = parse(&bytes);
    let rva = appended_section_rva(container.pe_image.as_ref().unwrap()).unwrap();
    let new_slot = SYNTH_BASE + rva as u64 + 8;
    let mut section = code_section(vec![0xcc; 16]);
    section.base_relocs = vec![crate::container::PeBaseReloc {
        address: new_slot,
        typ: 10,
    }];
    let out = write_with_appended_section(&container, &section).unwrap();

    // The larger table no longer fits in `.reloc`, so it moved into the new
    // section; the directory points there and lists both entries.
    let (dir_rva, dir_size) = headers_of(&out.bytes).data_directories[5];
    assert!(dir_rva >= rva, "table moved into the appended section");
    assert!(dir_size > 0);
    assert_eq!(
        read_base_relocs(&out.bytes),
        vec![(slot, 10), (new_slot, 10)]
    );
    assert_checksum_valid(&out.bytes);
}

// --- Exception table (PeAppendedSection.md, Phase 3) -----------------------

/// A PE32+ x64 image with 32 bytes of `.text`, two `UNWIND_INFO`s in
/// `.xdata` (a plain `push rbp` prologue; and one with an exception handler
/// at `.text + 0x10`), and a `.pdata` entry for each half of `.text`.
/// Returns the bytes and the `.text` RVA.
fn synth_pe_with_pdata() -> (Vec<u8>, u32) {
    use object::pe;
    use object::write::pe::{NtHeaders, Writer};

    let mut data = Vec::new();
    let mut w = Writer::new(true, SECTION_ALIGN, FILE_ALIGN, &mut data);
    w.reserve_dos_header();
    w.reserve_nt_headers(16);
    w.reserve_section_headers(3);
    let text = w.reserve_text_section(32);
    let xdata = w.reserve_xdata_section(20);
    let pdata = w.reserve_pdata_section(24);

    w.write_empty_dos_header().unwrap();
    w.write_nt_headers(NtHeaders {
        machine: pe::IMAGE_FILE_MACHINE_AMD64,
        time_date_stamp: 0,
        characteristics: pe::IMAGE_FILE_EXECUTABLE_IMAGE | pe::IMAGE_FILE_LARGE_ADDRESS_AWARE,
        major_linker_version: 0,
        minor_linker_version: 0,
        address_of_entry_point: text.virtual_address,
        image_base: SYNTH_BASE,
        major_operating_system_version: 6,
        minor_operating_system_version: 0,
        major_image_version: 0,
        minor_image_version: 0,
        major_subsystem_version: 6,
        minor_subsystem_version: 0,
        subsystem: pe::IMAGE_SUBSYSTEM_WINDOWS_CUI,
        dll_characteristics: 0,
        size_of_stack_reserve: 0x10_0000,
        size_of_stack_commit: 0x1000,
        size_of_heap_reserve: 0x10_0000,
        size_of_heap_commit: 0x1000,
    });
    w.write_section_headers();
    w.write_section(text.file_offset, &[0x55, 0x5d, 0xc3, 0xcc].repeat(8));
    // UNWIND_INFO 1 at +0: v1, no flags, prologue 1, 1 code (push rbp at
    // offset 1), padded to an even count.
    // UNWIND_INFO 2 at +8: v1, UNW_FLAG_EHANDLER (1 << 3), prologue 1,
    // 1 code, padding, then the handler RVA.
    let handler = text.virtual_address + 0x10;
    let mut x = vec![0x01, 0x01, 0x01, 0x00, 0x01, 0x50, 0x00, 0x00];
    x.extend_from_slice(&[0x09, 0x01, 0x01, 0x00, 0x01, 0x50, 0x00, 0x00]);
    x.extend_from_slice(&handler.to_le_bytes());
    w.write_section(xdata.file_offset, &x);
    let mut p = Vec::new();
    for (begin, end, info) in [
        (
            text.virtual_address,
            text.virtual_address + 16,
            xdata.virtual_address,
        ),
        (
            text.virtual_address + 16,
            text.virtual_address + 32,
            xdata.virtual_address + 8,
        ),
    ] {
        for v in [begin, end, info] {
            p.extend_from_slice(&v.to_le_bytes());
        }
    }
    w.write_section(pdata.file_offset, &p);
    (data, text.virtual_address)
}

#[test]
fn pe_reads_the_exception_table_and_unwind_info() {
    let (bytes, text) = synth_pe_with_pdata();
    let image = parse(&bytes).pe_image.unwrap();
    assert_eq!(image.runtime_functions.len(), 2);
    let first = image.runtime_functions[0];
    assert_eq!((first.begin, first.end), (text, text + 16));

    let plain = image.unwind_info(first.unwind_info).unwrap();
    assert_eq!(
        (
            plain.version,
            plain.prolog_size,
            plain.handler,
            plain.chained
        ),
        (1, 1, None, false)
    );
    let with_handler = image
        .unwind_info(image.runtime_functions[1].unwind_info)
        .unwrap();
    assert_eq!(with_handler.handler, Some(text + 0x10));
}

#[test]
fn pe_append_adds_exception_table_entries() {
    use crate::container::PeRuntimeFunction;
    let (bytes, text) = synth_pe_with_pdata();
    let container = parse(&bytes);
    let original = container
        .pe_image
        .as_ref()
        .unwrap()
        .runtime_functions
        .clone();
    let rva = appended_section_rva(container.pe_image.as_ref().unwrap()).unwrap();

    // A moved copy of the first function, sharing its UNWIND_INFO.
    let mut section = code_section([0x55, 0x5d, 0xc3, 0xcc].repeat(4));
    let moved = PeRuntimeFunction {
        begin: rva,
        end: rva + 16,
        unwind_info: original[0].unwind_info,
    };
    section.runtime_functions = vec![moved];
    let out = write_with_appended_section(&container, &section).unwrap();

    let (dir_rva, dir_size) = headers_of(&out.bytes).data_directories[3];
    assert!(
        dir_rva > rva,
        "table placed after the code in the new section"
    );
    assert_eq!(dir_size, 36);
    let entries = parse(&out.bytes).pe_image.unwrap().runtime_functions;
    assert_eq!(
        entries,
        vec![original[0], original[1], moved],
        "originals kept, sorted"
    );
    assert!(entries[0].begin == text);
    assert_checksum_valid(&out.bytes);
}

#[test]
fn export_address_reads_the_pe_export_table() {
    use crate::container::pe_image::PeExport;
    let mut container = fake_pe(vec![0xc3]);
    container.pe_image.as_mut().unwrap().exports = vec![
        PeExport {
            name: Some("greet".into()),
            ordinal: 1,
            address: 0x1_4000_1000,
            forward: None,
        },
        PeExport {
            name: Some("forwarded".into()),
            ordinal: 2,
            address: 0,
            forward: Some("KERNEL32.HeapAlloc".into()),
        },
        PeExport {
            name: None,
            ordinal: 3,
            address: 0x1_4000_1010,
            forward: None,
        },
    ];
    assert_eq!(container.export_address("greet"), Some(0x1_4000_1000));
    // A forwarder has no address in this image.
    assert_eq!(container.export_address("forwarded"), None);
    assert_eq!(container.export_address("missing"), None);
}
