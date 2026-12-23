//! Recovery of ELF dynamic-linker metadata without section headers.
//!
//! The section table is link-time metadata and may be stripped from a
//! deployed ELF. The dynamic linker does not use it: it discovers the
//! dynamic symbol table, string table, hash tables and relocation tables
//! through `PT_DYNAMIC` plus `DT_*` virtual addresses resolved through
//! `PT_LOAD`. This module follows that same path. It is deliberately
//! read-only and best-effort: malformed or absent tables yield partial
//! metadata rather than failing the whole container parse.

use crate::container::elf_image::{
    DynamicEntry, ElfDynamicRange, ElfDynamicRangeKind, ElfDynamicRelocationTable, ElfImage,
    RecoveredDynamicRelocation,
};
use crate::container::{
    Architecture, Symbol, SymbolBinding, SymbolExtraFlags, SymbolId, SymbolKind,
};
use object::Endian as _;
use object::{elf, Endianness};
use std::collections::{HashMap, HashSet};

/// Metadata recovered from `.dynamic` after the program headers and
/// dynamic entries have been lifted.
#[derive(Debug, Default)]
pub(crate) struct DynamicAnalysis {
    /// File-backed table ranges suitable for analysis-region display.
    pub(crate) ranges: Vec<ElfDynamicRange>,
    /// Dynamic relocations recovered for sectionless inputs.
    pub(crate) relocations: Vec<RecoveredDynamicRelocation>,
}

/// Parse a `PT_DYNAMIC` segment into dynamic entries. The section-table
/// path remains preferred when available; this is the sectionless fallback.
/// A valid table must contain a `DT_NULL` terminator. Requiring it prevents
/// a malformed segment without a terminator from being interpreted as a
/// large pile of padding or adjacent data.
pub(crate) fn parse_dynamic_segment(
    bytes: &[u8],
    endian: Endianness,
    is_64: bool,
    image: &ElfImage,
) -> Vec<DynamicEntry> {
    let Some(header) = image
        .program_headers
        .iter()
        .find(|header| header.p_type == elf::PT_DYNAMIC)
    else {
        return Vec::new();
    };

    let Ok(start) = usize::try_from(header.p_offset) else {
        return Vec::new();
    };
    let Ok(len) = usize::try_from(header.p_filesz) else {
        return Vec::new();
    };
    let Some(end) = start.checked_add(len) else {
        return Vec::new();
    };
    let Some(data) = bytes.get(start..end) else {
        return Vec::new();
    };

    let entry_size = dynamic_entry_size(is_64);
    let mut entries = Vec::new();
    let mut terminated = false;
    for offset in (0..data.len()).step_by(entry_size) {
        if offset + entry_size > data.len() {
            break;
        }
        let Some(tag) = read_word(endian, is_64, data, offset) else {
            break;
        };
        let Some(value) = read_word(endian, is_64, data, offset + word_size(is_64)) else {
            break;
        };
        terminated = tag == u64::from(elf::DT_NULL);
        entries.push(DynamicEntry { tag, value });
        if terminated {
            break;
        }
    }

    if terminated {
        entries
    } else {
        Vec::new()
    }
}

/// Recover dynamic table ranges, dynamic symbols, and dynamic relocations.
///
/// Symbols and relocations are only populated when `sectionless` is true.
/// Ranges are useful for sectioned inputs as well because they expose the
/// loader's authoritative layout independently of section names.
pub(crate) fn analyse_dynamic(
    bytes: &[u8],
    endian: Endianness,
    is_64: bool,
    image: &ElfImage,
    symbols: &mut Vec<Symbol>,
    architecture: Architecture,
    sectionless: bool,
) -> DynamicAnalysis {
    let dynsym_count = dynamic_symbol_count(bytes, endian, is_64, image);
    let ranges = collect_ranges(
        bytes,
        endian,
        is_64,
        image,
        dynsym_count,
        image.dynamic.len() as u64 * dynamic_entry_size(is_64) as u64,
    );

    let mut symbol_indices = HashMap::new();
    if sectionless {
        if let Some(count) = dynsym_count {
            symbol_indices = recover_symbols(bytes, endian, is_64, image, count, symbols);
        }
    }

    let relocations = if sectionless {
        recover_relocations(bytes, endian, is_64, image, architecture, &symbol_indices)
    } else {
        Vec::new()
    };

    DynamicAnalysis {
        ranges,
        relocations,
    }
}

fn dynamic_entry_size(is_64: bool) -> usize {
    if is_64 {
        16
    } else {
        8
    }
}

fn word_size(is_64: bool) -> usize {
    if is_64 {
        8
    } else {
        4
    }
}

fn symbol_entry_size(is_64: bool) -> u64 {
    if is_64 {
        24
    } else {
        16
    }
}

fn rel_entry_size(is_64: bool) -> u64 {
    if is_64 {
        16
    } else {
        8
    }
}

fn rela_entry_size(is_64: bool) -> u64 {
    if is_64 {
        24
    } else {
        12
    }
}

fn read_u16(endian: Endianness, data: &[u8], offset: usize) -> Option<u16> {
    let bytes: [u8; 2] = data.get(offset..offset.checked_add(2)?)?.try_into().ok()?;
    Some(endian.read_u16_bytes(bytes))
}

fn read_u32(endian: Endianness, data: &[u8], offset: usize) -> Option<u32> {
    let bytes: [u8; 4] = data.get(offset..offset.checked_add(4)?)?.try_into().ok()?;
    Some(endian.read_u32_bytes(bytes))
}

fn read_u64(endian: Endianness, data: &[u8], offset: usize) -> Option<u64> {
    let bytes: [u8; 8] = data.get(offset..offset.checked_add(8)?)?.try_into().ok()?;
    Some(endian.read_u64_bytes(bytes))
}

fn read_word(endian: Endianness, is_64: bool, data: &[u8], offset: usize) -> Option<u64> {
    if is_64 {
        read_u64(endian, data, offset)
    } else {
        read_u32(endian, data, offset).map(u64::from)
    }
}

fn read_iword(endian: Endianness, is_64: bool, data: &[u8], offset: usize) -> Option<i64> {
    if is_64 {
        read_u64(endian, data, offset).map(|value| value as i64)
    } else {
        read_u32(endian, data, offset).map(|value| i64::from(value as i32))
    }
}

fn read_c_string(strings: &[u8], offset: u32) -> Option<&[u8]> {
    let start = usize::try_from(offset).ok()?;
    let tail = strings.get(start..)?;
    let end = tail.iter().position(|byte| *byte == 0)?;
    Some(&tail[..end])
}

/// Determine the number of dynamic symbols using the same hash-table
/// evidence as the dynamic linker. SysV `.hash` carries the count directly
/// as `nchain`; `.gnu.hash` requires walking bucket chains to the last
/// chain terminator.
fn dynamic_symbol_count(
    bytes: &[u8],
    endian: Endianness,
    is_64: bool,
    image: &ElfImage,
) -> Option<usize> {
    if let Some(hash_vaddr) = image.dynamic_value(elf::DT_HASH) {
        if let Some(count) = sysv_symbol_count(bytes, endian, image, hash_vaddr) {
            return Some(count);
        }
    }
    let gnu_hash_vaddr = image.dynamic_value(elf::DT_GNU_HASH)?;
    gnu_symbol_count(bytes, endian, is_64, image, gnu_hash_vaddr)
}

fn sysv_symbol_count(
    bytes: &[u8],
    endian: Endianness,
    image: &ElfImage,
    hash_vaddr: u64,
) -> Option<usize> {
    let data = image.file_remainder(bytes, hash_vaddr)?;
    let bucket_count = u64::from(read_u32(endian, data, 0)?);
    let chain_count = u64::from(read_u32(endian, data, 4)?);
    let words = bucket_count.checked_add(chain_count)?;
    let byte_len = 8u64.checked_add(words.checked_mul(4)?)?;
    if byte_len > data.len() as u64 {
        return None;
    }
    usize::try_from(chain_count).ok()
}

fn gnu_symbol_count(
    bytes: &[u8],
    endian: Endianness,
    is_64: bool,
    image: &ElfImage,
    hash_vaddr: u64,
) -> Option<usize> {
    let data = image.file_remainder(bytes, hash_vaddr)?;
    let layout = gnu_hash_layout(data, endian, is_64)?;
    if layout.symbol_base == 0 {
        return None;
    }

    let mut max_symbol = 0u32;
    for index in 0..layout.bucket_count {
        let offset = layout.buckets_offset.checked_add(index as usize * 4)?;
        let bucket = read_u32(endian, data, offset)?;
        max_symbol = max_symbol.max(bucket);
    }

    // No defined symbols are referenced by the hash. By convention the
    // first `symbol_base` entries are local/undefined symbols, so the
    // table length is the base itself.
    if max_symbol < layout.symbol_base {
        return usize::try_from(layout.symbol_base).ok();
    }

    let mut chain_index = max_symbol.checked_sub(layout.symbol_base)?;
    loop {
        let offset = layout.chains_offset.checked_add(chain_index as usize * 4)?;
        let value = read_u32(endian, data, offset)?;
        max_symbol = max_symbol.checked_add(1)?;
        chain_index = chain_index.checked_add(1)?;
        if value & 1 != 0 {
            return usize::try_from(max_symbol).ok();
        }
    }
}

#[derive(Debug, Copy, Clone)]
struct GnuHashLayout {
    bucket_count: u32,
    symbol_base: u32,
    buckets_offset: usize,
    chains_offset: usize,
    header_size: u64,
}

fn gnu_hash_layout(data: &[u8], endian: Endianness, is_64: bool) -> Option<GnuHashLayout> {
    let bucket_count = read_u32(endian, data, 0)?;
    let symbol_base = read_u32(endian, data, 4)?;
    let bloom_count = read_u32(endian, data, 8)?;
    let bloom_bytes = u64::from(bloom_count).checked_mul(word_size(is_64) as u64)?;
    let buckets_offset = 16u64.checked_add(bloom_bytes)?;
    let chains_offset = buckets_offset.checked_add(u64::from(bucket_count).checked_mul(4)?)?;
    let buckets_offset = usize::try_from(buckets_offset).ok()?;
    let chains_offset = usize::try_from(chains_offset).ok()?;
    if chains_offset.checked_add(4)? > data.len() {
        return None;
    }
    Some(GnuHashLayout {
        bucket_count,
        symbol_base,
        buckets_offset,
        chains_offset,
        header_size: chains_offset as u64,
    })
}

fn collect_ranges(
    bytes: &[u8],
    endian: Endianness,
    is_64: bool,
    image: &ElfImage,
    dynsym_count: Option<usize>,
    dynamic_size: u64,
) -> Vec<ElfDynamicRange> {
    let mut ranges = Vec::new();

    if let Some(header) = image
        .program_headers
        .iter()
        .find(|header| header.p_type == elf::PT_DYNAMIC)
    {
        push_range(
            bytes,
            image,
            &mut ranges,
            ElfDynamicRangeKind::Dynamic,
            header.p_vaddr,
            dynamic_size,
        );
    }

    if let (Some(count), Some(vaddr)) = (dynsym_count, image.dynamic_value(elf::DT_SYMTAB)) {
        let natural = symbol_entry_size(is_64);
        let stride = image.dynamic_value(elf::DT_SYMENT).unwrap_or(natural);
        if stride >= natural {
            if let Some(size) = (count as u64).checked_mul(stride) {
                push_range(
                    bytes,
                    image,
                    &mut ranges,
                    ElfDynamicRangeKind::DynSym,
                    vaddr,
                    size,
                );
            }
        }
    }

    if let (Some(vaddr), Some(size)) = (
        image.dynamic_value(elf::DT_STRTAB),
        image.dynamic_value(elf::DT_STRSZ),
    ) {
        push_range(
            bytes,
            image,
            &mut ranges,
            ElfDynamicRangeKind::DynStr,
            vaddr,
            size,
        );
    }

    if let Some(vaddr) = image.dynamic_value(elf::DT_HASH) {
        if let Some(size) = sysv_hash_size(bytes, endian, image, vaddr) {
            push_range(
                bytes,
                image,
                &mut ranges,
                ElfDynamicRangeKind::SysVHash,
                vaddr,
                size,
            );
        }
    }

    if let (Some(vaddr), Some(count)) = (image.dynamic_value(elf::DT_GNU_HASH), dynsym_count) {
        if let Some(size) = gnu_hash_size(bytes, endian, is_64, image, vaddr, count) {
            push_range(
                bytes,
                image,
                &mut ranges,
                ElfDynamicRangeKind::GnuHash,
                vaddr,
                size,
            );
        }
    }

    push_tagged_range(
        bytes,
        image,
        &mut ranges,
        ElfDynamicRangeKind::RelaDyn,
        elf::DT_RELA,
        elf::DT_RELASZ,
    );
    push_tagged_range(
        bytes,
        image,
        &mut ranges,
        ElfDynamicRangeKind::RelDyn,
        elf::DT_REL,
        elf::DT_RELSZ,
    );
    push_tagged_range(
        bytes,
        image,
        &mut ranges,
        ElfDynamicRangeKind::PltRelocations,
        elf::DT_JMPREL,
        elf::DT_PLTRELSZ,
    );
    push_tagged_range(
        bytes,
        image,
        &mut ranges,
        ElfDynamicRangeKind::InitArray,
        elf::DT_INIT_ARRAY,
        elf::DT_INIT_ARRAYSZ,
    );
    push_tagged_range(
        bytes,
        image,
        &mut ranges,
        ElfDynamicRangeKind::FiniArray,
        elf::DT_FINI_ARRAY,
        elf::DT_FINI_ARRAYSZ,
    );
    push_tagged_range(
        bytes,
        image,
        &mut ranges,
        ElfDynamicRangeKind::PreinitArray,
        elf::DT_PREINIT_ARRAY,
        elf::DT_PREINIT_ARRAYSZ,
    );

    if let (Some(count), Some(vaddr)) = (dynsym_count, image.dynamic_value(elf::DT_VERSYM)) {
        if let Some(size) = (count as u64).checked_mul(2) {
            push_range(
                bytes,
                image,
                &mut ranges,
                ElfDynamicRangeKind::Versym,
                vaddr,
                size,
            );
        }
    }

    ranges
}

fn push_tagged_range(
    bytes: &[u8],
    image: &ElfImage,
    ranges: &mut Vec<ElfDynamicRange>,
    kind: ElfDynamicRangeKind,
    address_tag: u32,
    size_tag: u32,
) {
    if let (Some(vaddr), Some(size)) = (
        image.dynamic_value(address_tag),
        image.dynamic_value(size_tag),
    ) {
        push_range(bytes, image, ranges, kind, vaddr, size);
    }
}

fn push_range(
    bytes: &[u8],
    image: &ElfImage,
    ranges: &mut Vec<ElfDynamicRange>,
    kind: ElfDynamicRangeKind,
    vaddr: u64,
    size: u64,
) {
    if size == 0 {
        return;
    }
    let Some(file_offset) = image.file_offset_for_vaddr(vaddr, size) else {
        return;
    };
    if image.file_slice(bytes, vaddr, size).is_none() {
        return;
    }
    ranges.push(ElfDynamicRange {
        kind,
        vaddr,
        size,
        file_offset,
    });
}

fn sysv_hash_size(bytes: &[u8], endian: Endianness, image: &ElfImage, vaddr: u64) -> Option<u64> {
    let data = image.file_remainder(bytes, vaddr)?;
    let bucket_count = u64::from(read_u32(endian, data, 0)?);
    let chain_count = u64::from(read_u32(endian, data, 4)?);
    8u64.checked_add(bucket_count.checked_add(chain_count)?.checked_mul(4)?)
}

fn gnu_hash_size(
    bytes: &[u8],
    endian: Endianness,
    is_64: bool,
    image: &ElfImage,
    vaddr: u64,
    dynsym_count: usize,
) -> Option<u64> {
    let data = image.file_remainder(bytes, vaddr)?;
    let layout = gnu_hash_layout(data, endian, is_64)?;
    let count = u32::try_from(dynsym_count).ok()?;
    let chain_count = count.checked_sub(layout.symbol_base)?;
    layout
        .header_size
        .checked_add(u64::from(chain_count).checked_mul(4)?)
}

fn recover_symbols(
    bytes: &[u8],
    endian: Endianness,
    is_64: bool,
    image: &ElfImage,
    count: usize,
    symbols: &mut Vec<Symbol>,
) -> HashMap<u32, SymbolId> {
    let mut indices = HashMap::new();
    let Some(symtab_vaddr) = image.dynamic_value(elf::DT_SYMTAB) else {
        return indices;
    };
    let Some(strtab_vaddr) = image.dynamic_value(elf::DT_STRTAB) else {
        return indices;
    };
    let Some(strings_size) = image.dynamic_value(elf::DT_STRSZ) else {
        return indices;
    };

    let natural = symbol_entry_size(is_64);
    let stride = image.dynamic_value(elf::DT_SYMENT).unwrap_or(natural);
    if stride < natural {
        return indices;
    }
    let Some(table_size) = (count as u64).checked_mul(stride) else {
        return indices;
    };
    let Some(table) = image.file_slice(bytes, symtab_vaddr, table_size) else {
        return indices;
    };
    let Some(strings) = image.file_slice(bytes, strtab_vaddr, strings_size) else {
        return indices;
    };

    let stride = match usize::try_from(stride) {
        Ok(stride) => stride,
        Err(_) => return indices,
    };

    for index in 1..count {
        let Some(offset) = index.checked_mul(stride) else {
            break;
        };
        let Some(raw) = parse_symbol(endian, is_64, table, offset) else {
            continue;
        };
        let name = read_c_string(strings, raw.name_offset)
            .and_then(|bytes| std::str::from_utf8(bytes).ok())
            .unwrap_or("")
            .to_string();
        let kind = match raw.info & 0x0f {
            elf::STT_FUNC => SymbolKind::Function,
            elf::STT_OBJECT => SymbolKind::Object,
            elf::STT_SECTION => SymbolKind::Section,
            elf::STT_FILE => SymbolKind::File,
            _ => SymbolKind::Unknown,
        };
        let binding = match raw.info >> 4 {
            elf::STB_LOCAL => SymbolBinding::Local,
            elf::STB_GLOBAL => SymbolBinding::Global,
            elf::STB_WEAK => SymbolBinding::Weak,
            _ => SymbolBinding::Unknown,
        };
        let id = SymbolId(symbols.len());
        symbols.push(Symbol {
            id,
            name,
            address: raw.value,
            size: raw.size,
            kind,
            binding,
            section: None,
            is_undefined: raw.shndx == elf::SHN_UNDEF,
            flags: Some(SymbolExtraFlags::Elf {
                st_info: raw.info,
                st_other: raw.other,
            }),
        });
        indices.insert(index as u32, id);
    }

    indices
}

#[derive(Debug, Copy, Clone)]
struct RawSymbol {
    name_offset: u32,
    info: u8,
    other: u8,
    shndx: u16,
    value: u64,
    size: u64,
}

fn parse_symbol(endian: Endianness, is_64: bool, table: &[u8], offset: usize) -> Option<RawSymbol> {
    if is_64 {
        Some(RawSymbol {
            name_offset: read_u32(endian, table, offset)?,
            info: *table.get(offset.checked_add(4)?)?,
            other: *table.get(offset.checked_add(5)?)?,
            shndx: read_u16(endian, table, offset.checked_add(6)?)?,
            value: read_u64(endian, table, offset.checked_add(8)?)?,
            size: read_u64(endian, table, offset.checked_add(16)?)?,
        })
    } else {
        Some(RawSymbol {
            name_offset: read_u32(endian, table, offset)?,
            value: u64::from(read_u32(endian, table, offset.checked_add(4)?)?),
            size: u64::from(read_u32(endian, table, offset.checked_add(8)?)?),
            info: *table.get(offset.checked_add(12)?)?,
            other: *table.get(offset.checked_add(13)?)?,
            shndx: read_u16(endian, table, offset.checked_add(14)?)?,
        })
    }
}

fn recover_relocations(
    bytes: &[u8],
    endian: Endianness,
    is_64: bool,
    image: &ElfImage,
    architecture: Architecture,
    symbol_indices: &HashMap<u32, SymbolId>,
) -> Vec<RecoveredDynamicRelocation> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    // Parse PLT entries first. Some linkers include the PLT table inside
    // the DT_REL[A] extent; keeping the first copy preserves the more
    // specific `Plt` provenance while the dedupe key drops the duplicate.
    if let (Some(vaddr), Some(size)) = (
        image.dynamic_value(elf::DT_JMPREL),
        image.dynamic_value(elf::DT_PLTRELSZ),
    ) {
        let is_rela = match image.dynamic_value(elf::DT_PLTREL) {
            Some(value) if value == u64::from(elf::DT_RELA) => Some(true),
            Some(value) if value == u64::from(elf::DT_REL) => Some(false),
            _ => None,
        };
        if let Some(is_rela) = is_rela {
            parse_relocation_table(
                bytes,
                endian,
                is_64,
                image,
                architecture,
                symbol_indices,
                vaddr,
                size,
                is_rela,
                ElfDynamicRelocationTable::Plt,
                &mut out,
                &mut seen,
            );
        }
    }

    if let (Some(vaddr), Some(size)) = (
        image.dynamic_value(elf::DT_RELA),
        image.dynamic_value(elf::DT_RELASZ),
    ) {
        parse_relocation_table(
            bytes,
            endian,
            is_64,
            image,
            architecture,
            symbol_indices,
            vaddr,
            size,
            true,
            ElfDynamicRelocationTable::Dynamic,
            &mut out,
            &mut seen,
        );
    }
    if let (Some(vaddr), Some(size)) = (
        image.dynamic_value(elf::DT_REL),
        image.dynamic_value(elf::DT_RELSZ),
    ) {
        parse_relocation_table(
            bytes,
            endian,
            is_64,
            image,
            architecture,
            symbol_indices,
            vaddr,
            size,
            false,
            ElfDynamicRelocationTable::Dynamic,
            &mut out,
            &mut seen,
        );
    }

    out
}

#[allow(clippy::too_many_arguments)]
fn parse_relocation_table(
    bytes: &[u8],
    endian: Endianness,
    is_64: bool,
    image: &ElfImage,
    architecture: Architecture,
    symbol_indices: &HashMap<u32, SymbolId>,
    vaddr: u64,
    size: u64,
    is_rela: bool,
    table_kind: ElfDynamicRelocationTable,
    out: &mut Vec<RecoveredDynamicRelocation>,
    seen: &mut HashSet<(u64, u32, Option<i64>, u32)>,
) {
    let natural = if is_rela {
        rela_entry_size(is_64)
    } else {
        rel_entry_size(is_64)
    };
    let stride_tag = if is_rela {
        elf::DT_RELAENT
    } else {
        elf::DT_RELENT
    };
    let stride = image.dynamic_value(stride_tag).unwrap_or(natural);
    if stride < natural || stride == 0 {
        return;
    }
    let Some(table) = image.file_slice(bytes, vaddr, size) else {
        return;
    };
    let Ok(stride) = usize::try_from(stride) else {
        return;
    };
    let natural = natural as usize;

    for offset in (0..table.len()).step_by(stride) {
        if offset + natural > table.len() {
            break;
        }
        let (address, info, addend) = if is_64 {
            let Some(address) = read_u64(endian, table, offset) else {
                continue;
            };
            let Some(info) = read_u64(endian, table, offset + 8) else {
                continue;
            };
            let addend = if is_rela {
                read_iword(endian, is_64, table, offset + 16)
            } else {
                None
            };
            (address, info, addend)
        } else {
            let Some(address) = read_u32(endian, table, offset) else {
                continue;
            };
            let Some(info) = read_u32(endian, table, offset + 4) else {
                continue;
            };
            let addend = if is_rela {
                read_iword(endian, is_64, table, offset + 8)
            } else {
                None
            };
            (u64::from(address), u64::from(info), addend)
        };

        let (symbol_index, raw_type) = if is_64 {
            ((info >> 32) as u32, (info & 0xffff_ffff) as u32)
        } else {
            ((info >> 8) as u32, (info & 0xff) as u32)
        };
        if !seen.insert((address, raw_type, addend, symbol_index)) {
            continue;
        }
        let kind = crate::container::reader::map_elf_relocation(raw_type, architecture);
        out.push(RecoveredDynamicRelocation {
            table: table_kind,
            address,
            file_offset: image.file_offset_for_vaddr(address, 1),
            kind,
            raw_type,
            addend,
            symbol: symbol_indices.get(&symbol_index).copied(),
        });
    }
}
