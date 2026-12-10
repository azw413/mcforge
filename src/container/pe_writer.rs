//! Emit linked PE images (`.exe` / `.dll`) from a [`Container`] +
//! [`PeImage`] pair.
//!
//! Two paths, both starting from the captured [`PeImage::raw_bytes`]:
//!
//! - [`write()`]: **in-place** edits. Each edited section's bytes are spliced
//!   in at its original file offset; nothing else moves. With no edits the
//!   output is byte-identical to the input.
//! - [`write_with_appended_section`]: in-place edits plus a **new section**
//!   after all existing ones (see `PeAppendedSection.md`, Phase 1). The new
//!   section starts at [`appended_section_rva`], so callers can lay out
//!   position-dependent code against it before writing.
//!
//! Whenever the output differs from the input:
//!
//! - **Base relocations** are rebuilt. An original entry whose bytes were
//!   edited is dropped, unless the edit left a pointer into the image there
//!   (e.g. a redirected vtable slot), so the loader can't "fix up" patched
//!   code when it rebases the image. Entries for the appended section are
//!   added. The table is rewritten in place if it fits, otherwise placed at
//!   the end of the appended section.
//! - The Authenticode signature (now invalid) is stripped and the optional
//!   header's `CheckSum` is recomputed. Re-signing is the caller's job.
//!
//! - **Exception table** (x64): entries for code in the appended section
//!   are added to a rebuilt, sorted copy of the table, placed at the end of
//!   the appended section, and the exception directory points at it.
//!
//! Not handled yet: growing an existing section.

use crate::container::pe_image::{
    align_up, PeBaseReloc, PeHeaders, PeImage, PeRuntimeFunction, PE_MACHINE_AMD64,
    PE_SECTION_HEADER_SIZE,
};
use crate::container::{Container, ContainerWriteError};

/// `IMAGE_DIRECTORY_ENTRY_SECURITY`: its "VirtualAddress" is a file offset.
const DIR_SECURITY: usize = 4;
/// `IMAGE_DIRECTORY_ENTRY_EXCEPTION`.
const DIR_EXCEPTION: usize = 3;
/// `IMAGE_DIRECTORY_ENTRY_BASERELOC`.
const DIR_BASERELOC: usize = 5;
/// `IMAGE_REL_BASED_HIGHLOW`: a 32-bit pointer base relocation.
pub const IMAGE_REL_BASED_HIGHLOW: u16 = 3;
/// `IMAGE_REL_BASED_DIR64`: a 64-bit pointer base relocation.
pub const IMAGE_REL_BASED_DIR64: u16 = 10;
/// `IMAGE_DIRECTORY_ENTRY_TLS`.
const DIR_TLS: usize = 9;
/// `IMAGE_SCN_MEM_WRITE`.
const IMAGE_SCN_MEM_WRITE: u32 = 0x8000_0000;
/// `IMAGE_DIRECTORY_ENTRY_DEBUG`.
const DIR_DEBUG: usize = 6;
/// `IMAGE_DIRECTORY_ENTRY_BOUND_IMPORT`: lives in the header padding.
const DIR_BOUND_IMPORT: usize = 11;
/// `IMAGE_DEBUG_DIRECTORY` entry size and the offset of `PointerToRawData`.
const DEBUG_ENTRY_SIZE: u64 = 28;
const DEBUG_ENTRY_POINTER_TO_RAW_DATA: u64 = 24;

/// `IMAGE_SCN_CNT_CODE | IMAGE_SCN_MEM_EXECUTE | IMAGE_SCN_MEM_READ`.
pub const CODE_SECTION_CHARACTERISTICS: u32 = 0x0000_0020 | 0x2000_0000 | 0x4000_0000;
const IMAGE_SCN_CNT_CODE: u32 = 0x0000_0020;

/// A section to append after every existing section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeAppendedSection {
    /// Section name, at most 8 bytes (PE images have no long-name table).
    pub name: String,
    /// Contents. Must be non-empty. Laid out for [`appended_section_rva`].
    pub bytes: Vec<u8>,
    /// `IMAGE_SCN_*` flags, e.g. [`CODE_SECTION_CHARACTERISTICS`].
    pub characteristics: u32,
    /// Base relocations for absolute addresses inside the new section (or
    /// anywhere else edited), added to the image's table.
    pub base_relocs: Vec<PeBaseReloc>,
    /// x64 exception-table entries for code in the new section, added to
    /// the image's table (e.g. a moved function sharing its original
    /// `UNWIND_INFO`).
    pub runtime_functions: Vec<PeRuntimeFunction>,
    /// x64 only: RVAs of TLS callbacks to register. Non-empty synthesizes
    /// a TLS directory at the end of this section's bytes — chained after
    /// any the input already has — and points data directory entry 9 at
    /// it. See [`write_with_appended_section`] for the full semantics.
    pub tls_callbacks: Vec<u32>,
}

/// What [`write_with_appended_section`] produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeAppendOutput {
    /// The new image.
    pub bytes: Vec<u8>,
    /// RVA of the new section (equal to [`appended_section_rva`]).
    pub rva: u32,
    /// File offset of the new section's raw data.
    pub file_offset: u64,
    /// The input was signed and the signature was removed.
    pub signature_stripped: bool,
    /// Bytes the headers grew by to fit the new section header (`0` if
    /// there was room).
    pub headers_grew_by: u32,
}

/// RVA at which [`write_with_appended_section`] will place a new section.
pub fn appended_section_rva(image: &PeImage) -> Result<u32, ContainerWriteError> {
    Ok(headers(image)?.next_section_rva())
}

/// Serialize a PE container back to bytes, applying in-place section
/// overrides on top of the captured raw image. If anything changed, the
/// signature is stripped and the checksum recomputed.
pub fn write(container: &Container) -> Result<Vec<u8>, ContainerWriteError> {
    let image = container
        .pe_image
        .as_ref()
        .ok_or(ContainerWriteError::PeImageMissing)?;

    let mut bytes = image.raw_bytes.clone();
    apply_section_overrides(container, image, &mut bytes)?;
    if bytes != image.raw_bytes {
        if let Some(headers) = &image.headers {
            let image_end = image.image_base + headers.size_of_image as u64;
            rebuild_base_relocs(&mut bytes, headers, image, &[], None, image_end)?;
            strip_signature(&mut bytes, headers);
            write_checksum(&mut bytes, headers);
        }
    }
    Ok(bytes)
}

/// Write the container (with any in-place edits) plus one new section
/// after all existing sections.
///
/// - The new section header goes after the existing ones. If there's no
///   room before the first section's data, the headers grow by whole
///   `FileAlignment` units and all section data moves later in the file
///   (RVAs don't change).
/// - In the file, the new section's data goes after the last section and
///   before the overlay (COFF symbol table, installer payloads), which
///   moves after it. File-offset references into moved data are updated.
/// - The signature is stripped, header sizes updated, and the checksum
///   recomputed.
pub fn write_with_appended_section(
    container: &Container,
    section: &PeAppendedSection,
) -> Result<PeAppendOutput, ContainerWriteError> {
    let image = container
        .pe_image
        .as_ref()
        .ok_or(ContainerWriteError::PeImageMissing)?;
    let headers = headers(image)?;
    validate_section(section)?;

    let mut out = image.raw_bytes.clone();
    apply_section_overrides(container, image, &mut out)?;

    // Base relocations first, while every file offset is still the
    // input's. A table that outgrows its old slot lands at the end of the
    // new section's bytes.
    let rva = headers.next_section_rva();
    let mut section_bytes = section.bytes.clone();
    let mut characteristics = section.characteristics;
    let mut extra_relocs = section.base_relocs.clone();
    if !section.tls_callbacks.is_empty() {
        synthesize_tls(
            &mut out,
            headers,
            image,
            &mut section_bytes,
            rva,
            &section.tls_callbacks,
            &mut extra_relocs,
            &mut characteristics,
        )?;
    }
    let image_end = image.image_base + rva as u64 + section_bytes.len() as u64;
    rebuild_base_relocs(
        &mut out,
        headers,
        image,
        &extra_relocs,
        Some((&mut section_bytes, rva)),
        image_end,
    )?;
    append_exception_table(
        &mut out,
        headers,
        image,
        &section.runtime_functions,
        &mut section_bytes,
        rva,
    )?;
    let signature_stripped = strip_signature(&mut out, headers);

    let layout = Layout::new(headers);
    let file_alignment = headers.file_alignment as u64;

    // 1. Room for one more section header.
    let table_end = layout.table_end(headers.sections.len());
    let slot = table_end..table_end + PE_SECTION_HEADER_SIZE;
    clear_bound_imports_in(&mut out, &layout, headers, &slot);
    let first_data = headers
        .sections
        .iter()
        .filter(|s| s.size_of_raw_data != 0)
        .map(|s| s.pointer_to_raw_data as u64)
        .min()
        .unwrap_or(headers.size_of_headers as u64);
    let header_limit = (headers.size_of_headers as u64).min(first_data);
    // Whatever part of the slot lies within the headers must be unused
    // padding (anything beyond the limit is made room for below).
    let in_headers =
        slot.start as usize..(slot.end.min(header_limit) as usize).max(slot.start as usize);
    match out.get(in_headers) {
        Some(bytes) if bytes.iter().all(|&b| b == 0) => {}
        Some(_) => return Err(layout_error("the bytes after the section table are in use")),
        None => return Err(layout_error("file too short for its section table")),
    }
    let mut headers_grew_by = 0u64;
    if slot.end > header_limit {
        headers_grew_by = align_up(slot.end - header_limit, file_alignment);
        let new_size_of_headers = headers.size_of_headers as u64 + headers_grew_by;
        let first_rva = headers
            .sections
            .iter()
            .map(|s| s.virtual_address as u64)
            .min();
        if first_rva.is_some_and(|rva| new_size_of_headers > rva) {
            return Err(layout_error(
                "no room to grow the headers before the first section's RVA",
            ));
        }
        insert_zeros(&mut out, &layout, header_limit, headers_grew_by)?;
        layout.write_u32(&mut out, layout.opt + 60, new_size_of_headers as u32);
    }

    // 2. Place the new section's data after the last section's, moving the
    //    overlay after it.
    let section_end = layout.end_of_section_data(&out);
    let file_offset = align_up(section_end, file_alignment);
    let raw_size = align_up(section_bytes.len() as u64, file_alignment);
    let overlay = out.split_off(section_end.min(out.len() as u64) as usize);
    let moved_by = file_offset + raw_size - section_end;
    out.resize(file_offset as usize, 0);
    out.extend_from_slice(&section_bytes);
    out.resize((file_offset + raw_size) as usize, 0);
    out.extend_from_slice(&overlay);
    if !overlay.is_empty() {
        // Everything at or after the old end of section data was overlay.
        shift_file_offsets(&mut out, &layout, section_end, moved_by)?;
    }

    // 3. The new section header and the header fields that cover it.
    let mut name = [0u8; 8];
    name[..section.name.len()].copy_from_slice(section.name.as_bytes());
    let h = slot.start as usize;
    out[h..h + 8].copy_from_slice(&name);
    layout.write_u32(&mut out, slot.start + 8, section_bytes.len() as u32); // VirtualSize
    layout.write_u32(&mut out, slot.start + 12, rva);
    layout.write_u32(&mut out, slot.start + 16, raw_size as u32);
    layout.write_u32(&mut out, slot.start + 20, file_offset as u32);
    layout.write_u32(&mut out, slot.start + 36, characteristics);

    let count = layout.read_u16(&out, layout.coff + 2) + 1;
    layout.write_u16(&mut out, layout.coff + 2, count);
    let size_of_image = align_up(
        rva as u64 + section_bytes.len() as u64,
        headers.section_alignment as u64,
    );
    layout.write_u32(&mut out, layout.opt + 56, size_of_image as u32);
    if section.characteristics & IMAGE_SCN_CNT_CODE != 0 {
        let size_of_code = layout.read_u32(&out, layout.opt + 4) as u64 + raw_size;
        layout.write_u32(&mut out, layout.opt + 4, size_of_code as u32);
    }
    write_checksum(&mut out, headers);

    Ok(PeAppendOutput {
        bytes: out,
        rva,
        file_offset,
        signature_stripped,
        headers_grew_by: headers_grew_by as u32,
    })
}

/// The PE image checksum (as computed by `CheckSumMappedFile`): a 16-bit
/// one's-complement sum of the file with the `CheckSum` field treated as
/// zero, plus the file length.
pub fn checksum(bytes: &[u8], checksum_offset: usize) -> u32 {
    let mut sum: u64 = 0;
    let mut i = 0;
    while i + 1 < bytes.len() {
        if i != checksum_offset && i != checksum_offset + 2 {
            sum += u16::from_le_bytes([bytes[i], bytes[i + 1]]) as u64;
            sum = (sum & 0xffff) + (sum >> 16);
        }
        i += 2;
    }
    if bytes.len() % 2 == 1 {
        sum += bytes[bytes.len() - 1] as u64;
        sum = (sum & 0xffff) + (sum >> 16);
    }
    sum = (sum & 0xffff) + (sum >> 16);
    (sum as u32).wrapping_add(bytes.len() as u32)
}

/// Rebuild the base-relocation table for the edits already applied to `out`
/// (see the module docs), adding `extra`. Called before anything moves, so
/// `headers`' file offsets are still valid. `appended` is the new section's
/// bytes and RVA, used if the table no longer fits where it was.
/// `image_end` bounds what counts as a pointer into the image.
fn rebuild_base_relocs(
    out: &mut [u8],
    headers: &PeHeaders,
    image: &PeImage,
    extra: &[PeBaseReloc],
    appended: Option<(&mut Vec<u8>, u32)>,
    image_end: u64,
) -> Result<(), ContainerWriteError> {
    let mut relocs: Vec<PeBaseReloc> = image
        .base_relocs
        .iter()
        .copied()
        .filter(|r| base_reloc_survives(r, headers, image, out, image_end))
        .collect();
    if extra.is_empty() && relocs.len() == image.base_relocs.len() {
        return Ok(()); // nothing changed
    }
    relocs.extend_from_slice(extra);
    let table = encode_base_relocs(&relocs, image.image_base)?;

    if headers.data_directories.len() <= DIR_BASERELOC {
        return Err(layout_error("no base-relocation data directory"));
    }
    let layout = Layout::new(headers);
    let dir = layout.data_directory_offset(DIR_BASERELOC);
    let (old_rva, old_size) = headers.data_directories[DIR_BASERELOC];
    let in_place = (old_rva != 0 && table.len() as u64 <= old_size as u64)
        .then(|| headers.rva_to_offset(old_rva))
        .flatten();
    if let Some(at) = in_place {
        let at = at as usize;
        out[at..at + old_size as usize].fill(0);
        out[at..at + table.len()].copy_from_slice(&table);
        layout.write_u32(out, dir + 4, table.len() as u32);
    } else if let Some((bytes, rva)) = appended {
        let at = align_up(bytes.len() as u64, 4);
        bytes.resize(at as usize, 0);
        bytes.extend_from_slice(&table);
        layout.write_u32(out, dir, rva + at as u32);
        layout.write_u32(out, dir + 4, table.len() as u32);
    } else {
        return Err(layout_error(
            "the base-relocation table grew and there is no appended section to hold it",
        ));
    }
    Ok(())
}

/// Synthesize a TLS directory registering `callbacks` (RVAs in the final
/// image) and point data directory entry 9 at it.
///
/// Layout appended to the section's bytes, 8-aligned:
///
/// ```text
/// [IMAGE_TLS_DIRECTORY64: 40 bytes][callback array: (n+1) qwords][index dword?]
/// ```
///
/// An input that already has a TLS directory is *chained*, not replaced:
/// the new directory copies every field of the original, the new callback
/// array lists the original callbacks first (they still run, in order),
/// and the original directory becomes dead bytes — nothing in the image
/// references it once entry 9 is repointed. The copied `AddressOfIndex`
/// keeps pointing at the original `_tls_index` variable, so compiled TLS
/// access keeps working; the loader writes the module's index there as
/// before.
///
/// When the input has no TLS directory, the raw-data bounds stay zero
/// (an empty TLS template is legitimate) and the index field points at a
/// fresh dword appended after the array — the loader writes the module's
/// TLS index there unconditionally, so it must be writable memory, which
/// is why the section gains `IMAGE_SCN_MEM_WRITE` in that case (and only
/// then: chained images already have a writable index dword).
///
/// Every absolute VA written — the four directory fields and each live
/// array entry — is laid out for the preferred image base and backed by a
/// `DIR64` base relocation pushed onto `extra_relocs`, so the wiring
/// survives ASLR. (A relocs-stripped image never gets rebased, so the
/// preferred-base values are already correct there.)
#[allow(clippy::too_many_arguments)] // Writer backend input plumbing; due for a narrow input struct.
fn synthesize_tls(
    out: &mut [u8],
    headers: &PeHeaders,
    image: &PeImage,
    bytes: &mut Vec<u8>,
    rva: u32,
    callbacks: &[u32],
    extra_relocs: &mut Vec<PeBaseReloc>,
    characteristics: &mut u32,
) -> Result<(), ContainerWriteError> {
    if !headers.pe32_plus {
        return Err(layout_error(
            "TLS callback synthesis is only implemented for PE32+ (x64)",
        ));
    }
    let image_base = image.image_base;
    let section_va = image_base + rva as u64;

    // Parse the input's TLS directory, if any.
    let dir_entry = headers
        .data_directories
        .get(DIR_TLS)
        .copied()
        .unwrap_or((0, 0));
    let mut raw_start = 0u64;
    let mut raw_end = 0u64;
    let mut index_va = 0u64;
    let mut zero_fill = 0u32;
    let mut tls_characteristics = 0u32;
    let mut original_callbacks: Vec<u64> = Vec::new();
    if dir_entry.0 != 0 {
        let at = headers
            .rva_to_offset(dir_entry.0)
            .ok_or_else(|| layout_error("TLS directory RVA lies outside every section"))?
            as usize;
        let dir_bytes = out
            .get(at..at + 40)
            .ok_or_else(|| layout_error("TLS directory extends past the end of the file"))?;
        let read_u64 = |off: usize| u64::from_le_bytes(dir_bytes[off..off + 8].try_into().unwrap());
        let read_u32 = |off: usize| u32::from_le_bytes(dir_bytes[off..off + 4].try_into().unwrap());
        raw_start = read_u64(0);
        raw_end = read_u64(8);
        index_va = read_u64(16);
        let callbacks_va = read_u64(24);
        zero_fill = read_u32(32);
        tls_characteristics = read_u32(36);
        if callbacks_va != 0 {
            // Walk the null-terminated array of callback VAs.
            let array_rva = u32::try_from(callbacks_va.wrapping_sub(image_base))
                .map_err(|_| layout_error("TLS callback array VA is below the image base"))?;
            let mut at = headers
                .rva_to_offset(array_rva)
                .ok_or_else(|| layout_error("TLS callback array lies outside every section"))?
                as usize;
            loop {
                let Some(window) = out.get(at..at + 8) else {
                    return Err(layout_error(
                        "TLS callback array is not null-terminated within the image",
                    ));
                };
                let value = u64::from_le_bytes(window.try_into().unwrap());
                if value == 0 {
                    break;
                }
                original_callbacks.push(value);
                at += 8;
                if original_callbacks.len() > 256 {
                    return Err(layout_error(
                        "TLS callback array has no terminator within 256 entries",
                    ));
                }
            }
        }
    }

    // Lay out the synthesized structures at the end of the section.
    let pad = align_up(bytes.len() as u64, 8) - bytes.len() as u64;
    bytes.resize(bytes.len() + pad as usize, 0);
    let dir_off = bytes.len() as u64;
    bytes.resize(bytes.len() + 40, 0);
    let array_off = bytes.len() as u64;
    let total_entries = original_callbacks.len() + callbacks.len() + 1;
    bytes.resize(bytes.len() + total_entries * 8, 0);
    let scratch_index = index_va == 0;
    let index_off = if scratch_index {
        let at = bytes.len() as u64;
        bytes.resize(bytes.len() + 4, 0);
        // The loader writes through this pointer, so the section must be
        // writable. (Chained images reuse the input's own index dword.)
        *characteristics |= IMAGE_SCN_MEM_WRITE;
        Some(at)
    } else {
        None
    };

    // Fill the directory. Fields are VAs for the preferred base; every one
    // is backed by a DIR64 reloc so the loader fixes them under ASLR.
    let callbacks_va = section_va + array_off;
    if let Some(off) = index_off {
        index_va = section_va + off;
    }
    let mut write_dir = |off: u64, value: u64, reloc: bool| {
        let at = (dir_off + off) as usize;
        bytes[at..at + 8].copy_from_slice(&value.to_le_bytes());
        if reloc && value != 0 {
            extra_relocs.push(PeBaseReloc {
                address: section_va + dir_off + off,
                typ: IMAGE_REL_BASED_DIR64,
            });
        }
    };
    write_dir(0, raw_start, true);
    write_dir(8, raw_end, true);
    write_dir(16, index_va, true);
    write_dir(24, callbacks_va, true);
    let zf = (dir_off + 32) as usize;
    bytes[zf..zf + 4].copy_from_slice(&zero_fill.to_le_bytes());
    let ch = (dir_off + 36) as usize;
    bytes[ch..ch + 4].copy_from_slice(&tls_characteristics.to_le_bytes());

    // Fill the callback array: originals first (they still run), then the
    // new ones, then the null terminator.
    let mut at = array_off as usize;
    for value in original_callbacks
        .iter()
        .copied()
        .chain(callbacks.iter().map(|cb| image_base + u64::from(*cb)))
    {
        bytes[at..at + 8].copy_from_slice(&value.to_le_bytes());
        extra_relocs.push(PeBaseReloc {
            address: section_va + at as u64,
            typ: IMAGE_REL_BASED_DIR64,
        });
        at += 8;
    }
    // terminator stays zero

    // Point data directory entry 9 at the synthesized directory.
    if headers.data_directories.len() <= DIR_TLS {
        return Err(layout_error(
            "the optional header has no TLS data directory slot",
        ));
    }
    let layout = Layout::new(headers);
    let dd = layout.data_directory_offset(DIR_TLS);
    layout.write_u32(out, dd, rva + dir_off as u32);
    layout.write_u32(out, dd + 4, 40);
    Ok(())
}

/// Add `extra` entries to the exception table: the original entries plus
/// the new ones, sorted by start address (the loader binary-searches it),
/// written at the end of the appended section's bytes.
fn append_exception_table(
    out: &mut [u8],
    headers: &PeHeaders,
    image: &PeImage,
    extra: &[PeRuntimeFunction],
    bytes: &mut Vec<u8>,
    rva: u32,
) -> Result<(), ContainerWriteError> {
    if extra.is_empty() {
        return Ok(());
    }
    if headers.machine != PE_MACHINE_AMD64 {
        return Err(layout_error(
            "exception-table entries are only supported for x64",
        ));
    }
    if headers.data_directories.len() <= DIR_EXCEPTION {
        return Err(layout_error("no exception data directory"));
    }
    let mut entries: Vec<PeRuntimeFunction> = image.runtime_functions.clone();
    entries.extend_from_slice(extra);
    entries.sort_unstable();
    entries.dedup();
    if entries.windows(2).any(|w| w[0].end > w[1].begin) {
        return Err(layout_error("exception-table entries overlap"));
    }

    let at = align_up(bytes.len() as u64, 4);
    bytes.resize(at as usize, 0);
    for e in &entries {
        for field in [e.begin, e.end, e.unwind_info] {
            bytes.extend_from_slice(&field.to_le_bytes());
        }
    }
    let layout = Layout::new(headers);
    let dir = layout.data_directory_offset(DIR_EXCEPTION);
    layout.write_u32(out, dir, rva + at as u32);
    layout.write_u32(out, dir + 4, (entries.len() * 12) as u32);
    Ok(())
}

/// Whether an original base relocation still applies: its bytes are
/// unchanged, or were overwritten with another pointer into the image.
fn base_reloc_survives(
    reloc: &PeBaseReloc,
    headers: &PeHeaders,
    image: &PeImage,
    out: &[u8],
    image_end: u64,
) -> bool {
    let width = match reloc.typ {
        IMAGE_REL_BASED_DIR64 => 8,
        IMAGE_REL_BASED_HIGHLOW => 4,
        _ => 2,
    };
    let rva = reloc.address.wrapping_sub(image.image_base) as u32;
    let Some(at) = headers.rva_to_offset(rva).map(|o| o as usize) else {
        return true; // no file bytes (e.g. .bss): nothing was edited
    };
    let (Some(old), Some(new)) = (image.raw_bytes.get(at..at + width), out.get(at..at + width))
    else {
        return true;
    };
    if old == new {
        return true;
    }
    let value = match reloc.typ {
        IMAGE_REL_BASED_DIR64 => u64::from_le_bytes(new.try_into().unwrap()),
        IMAGE_REL_BASED_HIGHLOW => u32::from_le_bytes(new.try_into().unwrap()) as u64,
        _ => return false, // partial fix-ups: an edit invalidates them
    };
    (image.image_base..image_end).contains(&value)
}

/// Encode base relocations as `IMAGE_BASE_RELOCATION` blocks: one per 4 KiB
/// page, entries sorted, each block padded to 4 bytes with an `ABSOLUTE`
/// entry.
fn encode_base_relocs(
    relocs: &[PeBaseReloc],
    image_base: u64,
) -> Result<Vec<u8>, ContainerWriteError> {
    let mut rvas: Vec<(u32, u16)> = relocs
        .iter()
        .map(|r| {
            u32::try_from(r.address.wrapping_sub(image_base))
                .map(|rva| (rva, r.typ))
                .map_err(|_| layout_error("base relocation outside the image"))
        })
        .collect::<Result<_, _>>()?;
    rvas.sort_unstable();
    rvas.dedup();

    let mut table = Vec::new();
    let mut i = 0;
    while i < rvas.len() {
        let page = rvas[i].0 & !0xfff;
        let entries: Vec<u16> = rvas[i..]
            .iter()
            .take_while(|(rva, _)| rva & !0xfff == page)
            .map(|(rva, typ)| (typ << 12) | (rva & 0xfff) as u16)
            .collect();
        i += entries.len();
        let padded = entries.len() + entries.len() % 2;
        table.extend_from_slice(&page.to_le_bytes());
        table.extend_from_slice(&(8 + 2 * padded as u32).to_le_bytes());
        for entry in &entries {
            table.extend_from_slice(&entry.to_le_bytes());
        }
        if padded > entries.len() {
            table.extend_from_slice(&0u16.to_le_bytes());
        }
    }
    Ok(table)
}

fn headers(image: &PeImage) -> Result<&PeHeaders, ContainerWriteError> {
    image
        .headers
        .as_ref()
        .ok_or_else(|| layout_error("the PE headers couldn't be parsed"))
}

fn layout_error(detail: &str) -> ContainerWriteError {
    ContainerWriteError::PeLayout(detail.to_string())
}

fn validate_section(section: &PeAppendedSection) -> Result<(), ContainerWriteError> {
    let name = &section.name;
    if name.is_empty() || name.len() > 8 || name.contains('\0') {
        return Err(ContainerWriteError::InvalidAppendedName(format!(
            "PE section name {name:?} must be 1 to 8 bytes with no NUL"
        )));
    }
    if section.bytes.is_empty() {
        return Err(layout_error("the appended section is empty"));
    }
    Ok(())
}

/// File offsets of the header structures the writer patches. These don't
/// move: growth happens after the headers.
struct Layout {
    coff: u64,
    opt: u64,
    table: u64,
    pe32_plus: bool,
}

impl Layout {
    fn new(headers: &PeHeaders) -> Self {
        Self {
            coff: headers.coff_header_offset,
            opt: headers.optional_header_offset,
            table: headers.section_table_offset,
            pe32_plus: headers.pe32_plus,
        }
    }

    fn table_end(&self, count: usize) -> u64 {
        self.table + count as u64 * PE_SECTION_HEADER_SIZE
    }

    fn data_directory_offset(&self, index: usize) -> u64 {
        self.opt + if self.pe32_plus { 112 } else { 96 } + index as u64 * 8
    }

    fn read_u16(&self, b: &[u8], at: u64) -> u16 {
        let at = at as usize;
        u16::from_le_bytes([b[at], b[at + 1]])
    }

    fn read_u32(&self, b: &[u8], at: u64) -> u32 {
        let at = at as usize;
        u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
    }

    fn write_u16(&self, b: &mut [u8], at: u64, v: u16) {
        b[at as usize..at as usize + 2].copy_from_slice(&v.to_le_bytes());
    }

    fn write_u32(&self, b: &mut [u8], at: u64, v: u32) {
        b[at as usize..at as usize + 4].copy_from_slice(&v.to_le_bytes());
    }

    fn section_count(&self, b: &[u8]) -> usize {
        self.read_u16(b, self.coff + 2) as usize
    }

    /// End of the last section's raw data, read from the current bytes.
    fn end_of_section_data(&self, b: &[u8]) -> u64 {
        (0..self.section_count(b))
            .map(|i| self.table + i as u64 * PE_SECTION_HEADER_SIZE)
            .filter(|&h| self.read_u32(b, h + 16) != 0)
            .map(|h| self.read_u32(b, h + 20) as u64 + self.read_u32(b, h + 16) as u64)
            .max()
            .unwrap_or(0)
    }

    /// Map an RVA to a file offset using the current section table.
    fn rva_to_offset(&self, b: &[u8], rva: u32) -> Option<u64> {
        (0..self.section_count(b))
            .map(|i| self.table + i as u64 * PE_SECTION_HEADER_SIZE)
            .find_map(|h| {
                let va = self.read_u32(b, h + 12);
                let raw = self.read_u32(b, h + 16);
                (rva >= va && rva < va + raw)
                    .then(|| self.read_u32(b, h + 20) as u64 + (rva - va) as u64)
            })
    }
}

/// Insert `len` zero bytes at file offset `at`, updating every file
/// offset at or after it.
fn insert_zeros(
    out: &mut Vec<u8>,
    layout: &Layout,
    at: u64,
    len: u64,
) -> Result<(), ContainerWriteError> {
    let tail = out.split_off(at as usize);
    out.resize(out.len() + len as usize, 0);
    out.extend_from_slice(&tail);
    shift_file_offsets(out, layout, at, len)
}

/// Add `by` to every file offset in the headers that is `>= from`: section
/// data / relocation / line-number pointers, the COFF symbol table pointer,
/// and debug directory `PointerToRawData`.
fn shift_file_offsets(
    out: &mut [u8],
    layout: &Layout,
    from: u64,
    by: u64,
) -> Result<(), ContainerWriteError> {
    let moves = |v: u32| v != 0 && v as u64 >= from;
    let shifted = |v: u32| -> Result<u32, ContainerWriteError> {
        u32::try_from(v as u64 + by).map_err(|_| layout_error("file offsets exceed 4 GiB"))
    };

    for i in 0..layout.section_count(out) {
        let h = layout.table + i as u64 * PE_SECTION_HEADER_SIZE;
        for field in [20, 24, 28] {
            // PointerToRawData, PointerToRelocations, PointerToLinenumbers.
            let v = layout.read_u32(out, h + field);
            if moves(v) {
                let v = shifted(v)?;
                layout.write_u32(out, h + field, v);
            }
        }
    }
    let symtab = layout.read_u32(out, layout.coff + 8);
    if moves(symtab) {
        let v = shifted(symtab)?;
        layout.write_u32(out, layout.coff + 8, v);
    }

    // Debug directory entries carry a file offset to their data.
    let dir = layout.data_directory_offset(DIR_DEBUG);
    if dir + 8 <= layout.table {
        let (rva, size) = (layout.read_u32(out, dir), layout.read_u32(out, dir + 4));
        if rva != 0 && size != 0 {
            if let Some(start) = layout.rva_to_offset(out, rva) {
                let count = size as u64 / DEBUG_ENTRY_SIZE;
                for i in 0..count {
                    let field = start + i * DEBUG_ENTRY_SIZE + DEBUG_ENTRY_POINTER_TO_RAW_DATA;
                    if field + 4 > out.len() as u64 {
                        break;
                    }
                    let v = layout.read_u32(out, field);
                    if moves(v) {
                        let v = shifted(v)?;
                        layout.write_u32(out, field, v);
                    }
                }
            }
        }
    }
    Ok(())
}

/// Drop the bound-import directory if it occupies `slot`. Bound imports
/// only speed up loading; the loader resolves imports normally without
/// them.
fn clear_bound_imports_in(
    out: &mut [u8],
    layout: &Layout,
    headers: &PeHeaders,
    slot: &std::ops::Range<u64>,
) {
    let Some(&(offset, size)) = headers.data_directories.get(DIR_BOUND_IMPORT) else {
        return;
    };
    if size == 0 {
        return;
    }
    // Bound imports live in the headers, where RVA == file offset.
    let (start, end) = (offset as u64, offset as u64 + size as u64);
    if start < slot.end && slot.start < end && end <= out.len() as u64 {
        out[start as usize..end as usize].fill(0);
        let dir = layout.data_directory_offset(DIR_BOUND_IMPORT);
        layout.write_u32(out, dir, 0);
        layout.write_u32(out, dir + 4, 0);
    }
}

/// Remove the Authenticode signature: clear the security directory and,
/// when the certificate table is at the end of the file (where signing
/// tools put it), drop its bytes. Returns whether there was one.
fn strip_signature(out: &mut Vec<u8>, headers: &PeHeaders) -> bool {
    let Some(&(offset, size)) = headers.data_directories.get(DIR_SECURITY) else {
        return false;
    };
    if offset == 0 || size == 0 {
        return false;
    }
    let layout = Layout::new(headers);
    let dir = layout.data_directory_offset(DIR_SECURITY);
    layout.write_u32(out, dir, 0);
    layout.write_u32(out, dir + 4, 0);
    let end = offset as u64 + size as u64;
    if end >= out.len() as u64 && (offset as u64) <= out.len() as u64 {
        out.truncate(offset as usize);
    }
    true
}

fn write_checksum(out: &mut [u8], headers: &PeHeaders) {
    let at = headers.optional_header_offset as usize + 64;
    let value = checksum(out, at);
    out[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

fn apply_section_overrides(
    container: &Container,
    image: &PeImage,
    out: &mut [u8],
) -> Result<(), ContainerWriteError> {
    for section in &container.sections {
        if section.bytes.is_empty() {
            continue;
        }
        // Match the neutral section back to its on-disk placement by
        // name. Sections without a file presence (e.g. uninitialized
        // `.bss`-style sections) won't be found and are skipped.
        let Some(entry) = image.section_by_name(&section.name) else {
            continue;
        };
        if entry.file_offset == 0 || entry.file_size == 0 {
            continue;
        }
        // Only the bytes physically present on disk can be overridden.
        // A section's virtual size can exceed its raw size (tail-zero
        // padding); clamp the override to the raw size.
        let writable = section.bytes.len().min(entry.file_size as usize);
        if section.bytes.len() as u64 > entry.file_size {
            return Err(ContainerWriteError::ObjectWrite(format!(
                "PE writer: section {:?} override ({} bytes) is larger than \
                 the captured on-disk size ({} bytes); length-growing edits \
                 aren't supported",
                section.name,
                section.bytes.len(),
                entry.file_size,
            )));
        }
        let start = entry.file_offset as usize;
        let end = start + writable;
        if end > out.len() {
            return Err(ContainerWriteError::ObjectWrite(format!(
                "PE writer: section {:?} extends past end of file",
                section.name,
            )));
        }
        out[start..end].copy_from_slice(&section.bytes[..writable]);
    }
    Ok(())
}
