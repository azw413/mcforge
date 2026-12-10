//! Format-specific capture for linked PE images (`.exe` / `.dll`),
//! the PE analogue of [`ElfImage`](super::elf_image::ElfImage) and
//! [`MachOImage`](super::macho_image::MachOImage).
//!
//! ## Strategy (round-trip + section overrides)
//!
//! Like the Mach-O writer's first stage, the PE writer takes the
//! conservative path: snapshot the input's raw bytes verbatim and, on
//! write, splice any edited section's bytes back in at that section's
//! original file offset. Section file offsets/sizes come straight from
//! `object`'s `ObjectSection::file_range()` — no hand-rolled PE header
//! parsing — so the captured layout matches what the loader expects.
//!
//! This supports **in-place** edits (a rewritten section whose bytes are
//! the same length as the original), and appending a new section through
//! [`pe_writer::write_with_appended_section`](super::pe_writer::write_with_appended_section),
//! which uses the parsed [`PeHeaders`]. Growing an existing section is not
//! supported.

/// One section's on-disk placement, captured for the override pass.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct PeSectionFile {
    /// Section name (e.g. `.text`). Used to match the neutral
    /// [`Section`](super::types::Section) back to its file location.
    pub name: String,
    /// File offset of the section's raw data (`PointerToRawData`).
    pub file_offset: u64,
    /// On-disk size of the section's raw data (`SizeOfRawData`).
    pub file_size: u64,
}

/// One imported function from the PE import directory.
///
/// Linked-PE imports don't fit the neutral COFF [`Symbol`](super::types::Symbol)
/// model — they live in the import directory's descriptor/thunk tables, not the
/// symbol table — so they're captured here alongside the rest of the PE-specific
/// data. Either `name` (import by name) or `ordinal` (import by ordinal) is set.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct PeImport {
    /// Name of the DLL this import resolves from (e.g. `KERNEL32.dll`).
    pub library: String,
    /// Function name, when imported by name.
    pub name: Option<String>,
    /// Ordinal, when imported by ordinal.
    pub ordinal: Option<u16>,
    /// Virtual address of this import's IAT slot (the pointer the loader
    /// patches and that call sites dereference).
    pub iat_address: u64,
}

/// One entry from the PE export directory.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct PeExport {
    /// Export name, when the export is named (name-table entries). `None`
    /// for exports reachable by ordinal only.
    pub name: Option<String>,
    /// Export ordinal (already biased by the directory's ordinal base).
    pub ordinal: u32,
    /// Virtual address of the exported item. `0` when this export is a
    /// forwarder (see `forward`).
    pub address: u64,
    /// `"OtherDll.Func"` / `"OtherDll.#42"` when this export forwards to
    /// another module instead of pointing at local code/data.
    pub forward: Option<String>,
}

/// One base relocation from the `.reloc` directory.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct PeBaseReloc {
    /// Virtual address the fix-up applies to.
    pub address: u64,
    /// `IMAGE_REL_BASED_*` type code (e.g. `HIGHLOW=3`, `DIR64=10`).
    /// `IMAGE_REL_BASED_ABSOLUTE` (0, padding) entries are dropped.
    pub typ: u16,
}

/// Captured PE image: the raw input bytes plus each section's on-disk
/// placement.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct PeImage {
    /// The input file's bytes, verbatim. The writer clones this and
    /// applies section overrides on top.
    pub raw_bytes: Vec<u8>,
    /// Per-section file placement, in section-table order.
    pub sections: Vec<PeSectionFile>,
    /// Preferred load address from the optional header (`ImageBase`).
    pub image_base: u64,
    /// Entry-point virtual address (`image_base + AddressOfEntryPoint`),
    /// or `0` for a DLL/object with no entry point.
    pub entry_point: u64,
    /// Imported functions, lifted from the import directory. Empty when the
    /// image has no imports or the directory failed to parse.
    pub imports: Vec<PeImport>,
    /// Exported symbols, lifted from the export directory.
    pub exports: Vec<PeExport>,
    /// Base relocations, lifted from the `.reloc` directory (padding
    /// `ABSOLUTE` entries excluded).
    pub base_relocs: Vec<PeBaseReloc>,
    /// Header layout the writer needs to add sections. `None` if the
    /// headers couldn't be parsed; the image can then only be written
    /// back with in-place edits.
    pub headers: Option<PeHeaders>,
    /// Exception-table (`.pdata`) entries, x64 only: one per function (or
    /// function fragment) with unwind information. Empty for other
    /// machines or when the image has no exception directory.
    pub runtime_functions: Vec<PeRuntimeFunction>,
}

/// `IMAGE_FILE_MACHINE_AMD64`.
pub const PE_MACHINE_AMD64: u16 = 0x8664;

/// One x64 `RUNTIME_FUNCTION`: a code range and its unwind information.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Ord, PartialOrd)]
pub struct PeRuntimeFunction {
    /// RVA of the first byte.
    pub begin: u32,
    /// RVA one past the last byte.
    pub end: u32,
    /// RVA of the `UNWIND_INFO`.
    pub unwind_info: u32,
}

/// The parts of an x64 `UNWIND_INFO` that decide whether a moved copy of
/// the code can share it.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct PeUnwindInfo {
    /// 1, or 2 (adds epilog codes, given as offsets from the function end).
    pub version: u8,
    /// Length of the prologue the unwind codes describe.
    pub prolog_size: u8,
    /// RVA of the language-specific exception handler
    /// (`UNW_FLAG_EHANDLER` / `UNW_FLAG_UHANDLER`).
    pub handler: Option<u32>,
    /// `UNW_FLAG_CHAININFO`: this entry continues another function's
    /// unwind information.
    pub chained: bool,
}

impl PeImage {
    /// Parse the `UNWIND_INFO` at `rva`.
    pub fn unwind_info(&self, rva: u32) -> Option<PeUnwindInfo> {
        let at = self.headers.as_ref()?.rva_to_offset(rva)? as usize;
        let header = self.raw_bytes.get(at..at + 4)?;
        let (version, flags) = (header[0] & 0x7, header[0] >> 3);
        let codes = header[2] as usize;
        let after_codes = at + 4 + 2 * (codes + codes % 2);
        let handler = if flags & 0x3 != 0 {
            let raw = self.raw_bytes.get(after_codes..after_codes + 4)?;
            Some(u32::from_le_bytes(raw.try_into().ok()?))
        } else {
            None
        };
        Some(PeUnwindInfo {
            version,
            prolog_size: header[1],
            handler,
            chained: flags & 0x4 != 0,
        })
    }
}

/// `IMAGE_SECTION_HEADER` is 40 bytes.
pub const PE_SECTION_HEADER_SIZE: u64 = 40;

/// The parts of the DOS / COFF / optional headers and the section table
/// that the writer reads or patches, with the file offsets of the
/// structures it rewrites.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct PeHeaders {
    /// COFF `Machine` (e.g. [`PE_MACHINE_AMD64`]).
    pub machine: u16,
    /// PE32+ (64-bit) rather than PE32.
    pub pe32_plus: bool,
    /// File offset of the COFF file header (just after `PE\0\0`).
    pub coff_header_offset: u64,
    /// File offset of the optional header.
    pub optional_header_offset: u64,
    /// File offset of the section table.
    pub section_table_offset: u64,
    /// `FileAlignment`: section data starts on multiples of this in the file.
    pub file_alignment: u32,
    /// `SectionAlignment`: sections start on multiples of this in memory.
    pub section_alignment: u32,
    /// `SizeOfHeaders`: bytes of headers before the first section's data.
    pub size_of_headers: u32,
    /// `SizeOfImage`: size of the image in memory.
    pub size_of_image: u32,
    /// COFF `PointerToSymbolTable` (a file offset; `0` when absent). MinGW
    /// keeps a symbol table in linked images, after the last section.
    pub pointer_to_symbol_table: u32,
    /// `(VirtualAddress, Size)` per data directory, in index order. For the
    /// security directory (index 4) `VirtualAddress` is a *file offset*.
    pub data_directories: Vec<(u32, u32)>,
    /// Every section header, in table order (including sections with no
    /// raw data, such as `.bss`).
    pub sections: Vec<PeSectionHeader>,
}

/// One raw `IMAGE_SECTION_HEADER`.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct PeSectionHeader {
    /// The 8-byte name field, as stored (long names are `/<offset>`).
    pub raw_name: [u8; 8],
    /// `VirtualSize`: size in memory.
    pub virtual_size: u32,
    /// `VirtualAddress`: RVA of the first byte.
    pub virtual_address: u32,
    /// `SizeOfRawData`: size of the data in the file.
    pub size_of_raw_data: u32,
    /// `PointerToRawData`: file offset of the data.
    pub pointer_to_raw_data: u32,
    /// `Characteristics`: `IMAGE_SCN_*` flags.
    pub characteristics: u32,
}

impl PeHeaders {
    /// Parse the headers of a linked PE image. Returns `None` for anything
    /// malformed or truncated rather than guessing.
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        let u16_at = |o: u64| -> Option<u16> {
            let o = usize::try_from(o).ok()?;
            Some(u16::from_le_bytes(bytes.get(o..o + 2)?.try_into().ok()?))
        };
        let u32_at = |o: u64| -> Option<u32> {
            let o = usize::try_from(o).ok()?;
            Some(u32::from_le_bytes(bytes.get(o..o + 4)?.try_into().ok()?))
        };

        if bytes.get(0..2)? != b"MZ" {
            return None;
        }
        let pe_offset = u32_at(0x3c)? as u64;
        if bytes.get(pe_offset as usize..pe_offset as usize + 4)? != b"PE\0\0" {
            return None;
        }
        let coff = pe_offset + 4;
        let machine = u16_at(coff)?;
        let number_of_sections = u16_at(coff + 2)?;
        let pointer_to_symbol_table = u32_at(coff + 8)?;
        let size_of_optional_header = u16_at(coff + 16)? as u64;
        let opt = coff + 20;
        let pe32_plus = match u16_at(opt)? {
            0x10b => false,
            0x20b => true,
            _ => return None,
        };
        let (count_at, dirs_at) = if pe32_plus { (108, 112) } else { (92, 96) };
        let dir_count = u32_at(opt + count_at)?.min(16) as u64;
        if dirs_at + dir_count * 8 > size_of_optional_header {
            return None;
        }
        let data_directories = (0..dir_count)
            .map(|i| {
                Some((
                    u32_at(opt + dirs_at + i * 8)?,
                    u32_at(opt + dirs_at + i * 8 + 4)?,
                ))
            })
            .collect::<Option<Vec<_>>>()?;

        let table = opt + size_of_optional_header;
        let sections = (0..number_of_sections as u64)
            .map(|i| {
                let h = table + i * PE_SECTION_HEADER_SIZE;
                let o = usize::try_from(h).ok()?;
                Some(PeSectionHeader {
                    raw_name: bytes.get(o..o + 8)?.try_into().ok()?,
                    virtual_size: u32_at(h + 8)?,
                    virtual_address: u32_at(h + 12)?,
                    size_of_raw_data: u32_at(h + 16)?,
                    pointer_to_raw_data: u32_at(h + 20)?,
                    characteristics: u32_at(h + 36)?,
                })
            })
            .collect::<Option<Vec<_>>>()?;

        let file_alignment = u32_at(opt + 36)?;
        let section_alignment = u32_at(opt + 32)?;
        if !file_alignment.is_power_of_two() || !section_alignment.is_power_of_two() {
            return None;
        }
        Some(Self {
            machine,
            pe32_plus,
            coff_header_offset: coff,
            optional_header_offset: opt,
            section_table_offset: table,
            file_alignment,
            section_alignment,
            size_of_headers: u32_at(opt + 60)?,
            size_of_image: u32_at(opt + 56)?,
            pointer_to_symbol_table,
            data_directories,
            sections,
        })
    }

    /// End of the last section's raw data in the file. Anything after it
    /// is overlay: the COFF symbol table, a signature, installer payloads.
    pub fn end_of_section_data(&self) -> u64 {
        self.sections
            .iter()
            .filter(|s| s.size_of_raw_data != 0)
            .map(|s| s.pointer_to_raw_data as u64 + s.size_of_raw_data as u64)
            .max()
            .unwrap_or(self.size_of_headers as u64)
    }

    /// File offset of `rva`, if it falls in some section's raw data.
    pub fn rva_to_offset(&self, rva: u32) -> Option<u64> {
        self.sections.iter().find_map(|s| {
            let start = s.virtual_address;
            (rva >= start && rva - start < s.size_of_raw_data)
                .then(|| s.pointer_to_raw_data as u64 + (rva - start) as u64)
        })
    }

    /// x64 exception-table entries, read from the exception directory.
    pub fn runtime_functions(&self, bytes: &[u8]) -> Vec<PeRuntimeFunction> {
        let Some(&(rva, size)) = self.data_directories.get(3) else {
            return Vec::new();
        };
        if self.machine != PE_MACHINE_AMD64 || rva == 0 || size == 0 {
            return Vec::new();
        }
        let Some(at) = self.rva_to_offset(rva) else {
            return Vec::new();
        };
        let u32_at = |o: usize| {
            bytes
                .get(o..o + 4)
                .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
        };
        (0..size as usize / 12)
            .map_while(|i| {
                let e = at as usize + i * 12;
                Some(PeRuntimeFunction {
                    begin: u32_at(e)?,
                    end: u32_at(e + 4)?,
                    unwind_info: u32_at(e + 8)?,
                })
            })
            .collect()
    }

    /// RVA where a section appended after all existing ones would start:
    /// the end of the highest section, rounded up to `SectionAlignment`.
    pub fn next_section_rva(&self) -> u32 {
        let end = self
            .sections
            .iter()
            .map(|s| s.virtual_address as u64 + s.virtual_size.max(s.size_of_raw_data) as u64)
            .max()
            .unwrap_or(self.size_of_headers as u64)
            .max(self.size_of_image as u64);
        align_up(end, self.section_alignment as u64) as u32
    }
}

pub(crate) fn align_up(value: u64, align: u64) -> u64 {
    debug_assert!(align.is_power_of_two());
    (value + align - 1) & !(align - 1)
}

impl PeImage {
    /// Look up a section's file placement by name.
    pub fn section_by_name(&self, name: &str) -> Option<&PeSectionFile> {
        self.sections.iter().find(|s| s.name == name)
    }
}
