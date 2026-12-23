//! Regression tests for recovering dynamic-linker metadata when an ELF's
//! section header table has been stripped.

use mcforge::container::{Container, ElfDynamicRangeKind, ElfDynamicRelocationTable, SymbolKind};
use object::elf;

const SYM_OFF: usize = 0x200;
const STR_OFF: usize = 0x248;
const HASH_OFF: usize = 0x260;
const DYNAMIC_OFF: usize = 0x280;
const RELA_OFF: usize = 0x340;
const JMPREL_OFF: usize = 0x358;
const FILE_LEN: usize = 0x380;

fn put16(bytes: &mut [u8], offset: usize, value: u16) {
    bytes[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
}

fn put32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn put64(bytes: &mut [u8], offset: usize, value: u64) {
    bytes[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
}

struct Phdr64 {
    p_type: u32,
    flags: u32,
    offset: u64,
    vaddr: u64,
    filesz: u64,
    memsz: u64,
    align: u64,
}

fn write_phdr64(bytes: &mut [u8], offset: usize, header: Phdr64) {
    put32(bytes, offset, header.p_type);
    put32(bytes, offset + 4, header.flags);
    put64(bytes, offset + 8, header.offset);
    put64(bytes, offset + 16, header.vaddr);
    put64(bytes, offset + 24, header.vaddr);
    put64(bytes, offset + 32, header.filesz);
    put64(bytes, offset + 40, header.memsz);
    put64(bytes, offset + 48, header.align);
}

fn write_sym64(
    bytes: &mut [u8],
    index: usize,
    name: u32,
    info: u8,
    shndx: u16,
    value: u64,
    size: u64,
) {
    let offset = SYM_OFF + index * 24;
    put32(bytes, offset, name);
    bytes[offset + 4] = info;
    bytes[offset + 5] = 0;
    put16(bytes, offset + 6, shndx);
    put64(bytes, offset + 8, value);
    put64(bytes, offset + 16, size);
}

fn write_dyn64(bytes: &mut [u8], index: usize, tag: u32, value: u64) {
    let offset = DYNAMIC_OFF + index * 16;
    put64(bytes, offset, u64::from(tag));
    put64(bytes, offset + 8, value);
}

fn write_rela64(
    bytes: &mut [u8],
    offset: usize,
    address: u64,
    symbol: u32,
    r_type: u32,
    addend: i64,
) {
    put64(bytes, offset, address);
    put64(
        bytes,
        offset + 8,
        (u64::from(symbol) << 32) | u64::from(r_type),
    );
    put64(bytes, offset + 16, addend as u64);
}

/// A minimal sectionless ELF64 x86-64 shared object. The PT_LOAD uses
/// identity virtual addresses so every table's virtual address is also its
/// file offset. It carries a SysV hash because that directly encodes the
/// dynamic-symbol count; GNU-hash-only recovery is exercised by the real
/// ARM fixture below.
fn build_sectionless_x86_64() -> Vec<u8> {
    let mut bytes = vec![0u8; FILE_LEN];

    // ELF header.
    bytes[0..4].copy_from_slice(b"\x7fELF");
    bytes[4] = 2; // ELFCLASS64
    bytes[5] = 1; // little-endian
    bytes[6] = 1; // EV_CURRENT
    put16(&mut bytes, 0x10, elf::ET_DYN);
    put16(&mut bytes, 0x12, elf::EM_X86_64);
    put32(&mut bytes, 0x14, 1);
    put64(&mut bytes, 0x20, 0x40); // e_phoff
    put16(&mut bytes, 0x34, 64);
    put16(&mut bytes, 0x36, 56);
    put16(&mut bytes, 0x38, 2);
    put16(&mut bytes, 0x3a, 64);
    // e_shoff, e_shnum and e_shstrndx are already zero.

    write_phdr64(
        &mut bytes,
        0x40,
        Phdr64 {
            p_type: elf::PT_LOAD,
            flags: elf::PF_R | elf::PF_X,
            offset: 0,
            vaddr: 0,
            filesz: FILE_LEN as u64,
            memsz: FILE_LEN as u64,
            align: 0x1000,
        },
    );
    write_phdr64(
        &mut bytes,
        0x78,
        Phdr64 {
            p_type: elf::PT_DYNAMIC,
            flags: elf::PF_R,
            offset: DYNAMIC_OFF as u64,
            vaddr: DYNAMIC_OFF as u64,
            filesz: 11 * 16,
            memsz: 11 * 16,
            align: 8,
        },
    );

    // .dynsym: null, imported puts, defined exported_func.
    write_sym64(&mut bytes, 1, 1, 0x12, elf::SHN_UNDEF, 0, 0);
    write_sym64(&mut bytes, 2, 6, 0x12, 1, 0x1000, 5);
    bytes[STR_OFF..STR_OFF + 20].copy_from_slice(b"\0puts\0exported_func\0");

    // Minimal SysV hash shape. nbucket=1, nchain=3; the recovery path only
    // needs nchain and structural bounds, not useful lookup chains.
    put32(&mut bytes, HASH_OFF, 1);
    put32(&mut bytes, HASH_OFF + 4, 3);

    write_dyn64(&mut bytes, 0, elf::DT_HASH, HASH_OFF as u64);
    write_dyn64(&mut bytes, 1, elf::DT_STRTAB, STR_OFF as u64);
    write_dyn64(&mut bytes, 2, elf::DT_SYMTAB, SYM_OFF as u64);
    write_dyn64(&mut bytes, 3, elf::DT_STRSZ, 20);
    write_dyn64(&mut bytes, 4, elf::DT_SYMENT, 24);
    write_dyn64(&mut bytes, 5, elf::DT_RELA, RELA_OFF as u64);
    write_dyn64(&mut bytes, 6, elf::DT_RELASZ, 24);
    write_dyn64(&mut bytes, 7, elf::DT_JMPREL, JMPREL_OFF as u64);
    write_dyn64(&mut bytes, 8, elf::DT_PLTRELSZ, 24);
    write_dyn64(&mut bytes, 9, elf::DT_PLTREL, u64::from(elf::DT_RELA));
    write_dyn64(&mut bytes, 10, elf::DT_NULL, 0);

    write_rela64(
        &mut bytes,
        RELA_OFF,
        0x370,
        0,
        elf::R_X86_64_RELATIVE,
        0x1234,
    );
    write_rela64(&mut bytes, JMPREL_OFF, 0x378, 1, elf::R_X86_64_JUMP_SLOT, 0);

    bytes
}

fn has_range(container: &Container, kind: ElfDynamicRangeKind) -> bool {
    container
        .elf_image
        .as_ref()
        .expect("elf image")
        .dynamic_ranges
        .iter()
        .any(|range| range.kind == kind)
}

#[test]
fn sectionless_elf64_recovers_dynamic_symbols_ranges_and_relocations() {
    let bytes = build_sectionless_x86_64();
    let container = Container::from_bytes(&bytes).expect("parse sectionless elf");

    assert!(container.sections.is_empty());
    assert_eq!(container.symbols.len(), 2);

    let puts = container
        .symbols
        .iter()
        .find(|symbol| symbol.name == "puts")
        .expect("recovered puts import");
    assert!(puts.is_undefined);
    assert_eq!(puts.kind, SymbolKind::Function);
    assert_eq!(puts.section, None);

    let exported = container
        .symbols
        .iter()
        .find(|symbol| symbol.name == "exported_func")
        .expect("recovered export");
    assert!(!exported.is_undefined);
    assert_eq!(exported.kind, SymbolKind::Function);
    assert_eq!(exported.address, 0x1000);
    assert_eq!(exported.size, 5);

    let image = container.elf_image.as_ref().expect("elf image");
    assert_eq!(image.dynamic.len(), 11);
    for kind in [
        ElfDynamicRangeKind::Dynamic,
        ElfDynamicRangeKind::DynSym,
        ElfDynamicRangeKind::DynStr,
        ElfDynamicRangeKind::SysVHash,
        ElfDynamicRangeKind::RelaDyn,
        ElfDynamicRangeKind::PltRelocations,
    ] {
        assert!(
            has_range(&container, kind),
            "missing dynamic range {kind:?}"
        );
    }

    assert_eq!(image.recovered_dynamic_relocations.len(), 2);
    let plt = image
        .recovered_dynamic_relocations
        .iter()
        .find(|relocation| relocation.table == ElfDynamicRelocationTable::Plt)
        .expect("plt relocation");
    let symbol = plt.symbol.expect("plt relocation symbol");
    assert_eq!(container.symbol(symbol).name, "puts");
    assert_eq!(plt.file_offset, Some(plt.address));

    let dynamic = image
        .recovered_dynamic_relocations
        .iter()
        .find(|relocation| relocation.table == ElfDynamicRelocationTable::Dynamic)
        .expect("dynamic relocation");
    assert_eq!(dynamic.addend, Some(0x1234));
}

fn strip_arm32_section_headers(bytes: &mut [u8]) {
    bytes[32..36].fill(0); // e_shoff
    bytes[48..50].fill(0); // e_shnum
    bytes[50..52].fill(0); // e_shstrndx
}

#[test]
fn sectionless_arm32_fixture_matches_sectioned_dynamic_symbols_and_reloc_count() {
    let original_bytes = include_bytes!("libtool-checker.so").to_vec();
    let original = Container::from_bytes(&original_bytes).expect("parse original");
    assert!(!original.sections.is_empty());
    assert!(
        original
            .elf_image
            .as_ref()
            .expect("elf image")
            .recovered_dynamic_relocations
            .is_empty(),
        "sectioned inputs keep using the neutral relocation model"
    );

    let mut stripped_bytes = original_bytes.clone();
    strip_arm32_section_headers(&mut stripped_bytes);
    let stripped = Container::from_bytes(&stripped_bytes).expect("parse sectionless");
    assert!(stripped.sections.is_empty());

    let symbol_shape = |container: &Container| {
        container
            .symbols
            .iter()
            .map(|symbol| {
                (
                    symbol.name.clone(),
                    symbol.address,
                    symbol.size,
                    symbol.kind,
                    symbol.binding,
                    symbol.is_undefined,
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(symbol_shape(&stripped), symbol_shape(&original));

    let image = stripped.elf_image.as_ref().expect("elf image");
    assert_eq!(image.recovered_dynamic_relocations.len(), 60);
    for kind in [
        ElfDynamicRangeKind::Dynamic,
        ElfDynamicRangeKind::DynSym,
        ElfDynamicRangeKind::DynStr,
        ElfDynamicRangeKind::SysVHash,
        ElfDynamicRangeKind::GnuHash,
        ElfDynamicRangeKind::RelDyn,
        ElfDynamicRangeKind::PltRelocations,
        ElfDynamicRangeKind::Versym,
    ] {
        assert!(has_range(&stripped, kind), "missing dynamic range {kind:?}");
    }
}

#[test]
fn malformed_dynamic_symbol_pointer_degrades_without_panicking() {
    let mut bytes = build_sectionless_x86_64();
    let symtab_value_offset = DYNAMIC_OFF + 2 * 16 + 8;
    put64(&mut bytes, symtab_value_offset, 0xffff_ffff);

    let container = Container::from_bytes(&bytes).expect("malformed input still parses");
    assert!(container.sections.is_empty());
    assert!(container.symbols.is_empty());
}
