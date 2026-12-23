//! Emit ET_DYN / ET_EXEC ELF byte streams from a [`Container`] +
//! [`ElfImage`] pair.
//!
//! `object::write::Object` (the high-level builder used by
//! [`super::writer`]) is hard-wired to ET_REL; producing a shared
//! library or executable requires the lower-level
//! `object::write::elf::Writer`, which exposes a two-phase
//! reserve/write API and full control over file/program/section
//! headers.
//!
//! ## Strategy
//!
//! Identity round-trip uses a deliberately conservative pattern:
//! reproduce the input's *layout* — every section keeps its source
//! `sh_offset`, virtual address, alignment, and content bytes — so
//! the captured program headers (which reference file offsets) and
//! the dynamic linker's view (which references virtual addresses)
//! both stay valid. We use the Writer's `reserve_until(offset)` to
//! place each section at its source file offset rather than letting
//! Writer pack them densely.
//!
//! `Writer` still owns the `.shstrtab` it generates (with our
//! captured section names) and the section header table at the end.
//! Everything else — `.text`, `.rodata`, `.dynsym`, `.dynstr`,
//! `.dynamic`, `.gnu.hash`, `.gnu.version*`, `.eh_frame_hdr`,
//! `.note.*` — is paste-through bytes from the input.
//!
//! ## What this module deliberately doesn't do
//!
//! - **Editing policy.** The writer takes a `Container` after edits have
//!   already been applied. The caller chooses the layout policy: identity
//!   round-trip through [`write`], or an appended PT_LOAD through the
//!   append-segment entry points.
//! - **Hash table regeneration in the identity path.** [`write`] byte-copies
//!   `.gnu.hash` from input. Bucket / chain / bloom contents reference dynsym
//!   indices, not addresses, so they survive identity round-trip; the append
//!   path regenerates it when exports change.
//! - **`.shstrtab` placement.** Writer puts it wherever it likes;
//!   the input's position isn't preserved. Doesn't affect runtime
//!   behaviour — `.shstrtab` is metadata for tools, not the loader.

use crate::container::elf_image::ElfImage;
use crate::container::{
    Architecture, Container, ContainerKind, ContainerWriteError, FileFlags, Section, SectionId,
    SectionKind, Symbol, SymbolKind,
};
use object::elf;
use object::write::elf::{FileHeader, ProgramHeader, SectionHeader, Writer};
use object::write::StringId;
use object::Endianness;
use std::collections::HashMap;

/// Minimum page alignment for appended segments.
const MIN_APPEND_PAGE_ALIGN: u64 = 0x1000;
/// Largest supported page alignment, also the fallback without load metadata.
const MAX_APPEND_PAGE_ALIGN: u64 = 0x10000;

/// Page alignment for an appended segment, derived from the strictest input
/// `PT_LOAD`. This preserves 16/64 KiB ARM64 layouts without inflating 4 KiB
/// ARMv7 outputs to a fixed 64 KiB boundary. Invalid or unsupported values
/// are rejected rather than silently weakening the input's requirements.
pub(crate) fn append_page_align(image: &ElfImage) -> Result<u64, ContainerWriteError> {
    let mut strictest = None;
    for header in image
        .program_headers
        .iter()
        .filter(|header| header.p_type == elf::PT_LOAD)
    {
        let normalized = normalize_append_page_align(header.p_align)?;
        strictest = Some(strictest.map_or(normalized, |current: u64| current.max(normalized)));
    }
    Ok(strictest.unwrap_or(MAX_APPEND_PAGE_ALIGN))
}

fn normalize_append_page_align(max_align: u64) -> Result<u64, ContainerWriteError> {
    if max_align == 0 || max_align == 1 {
        Ok(MIN_APPEND_PAGE_ALIGN)
    } else if max_align.is_power_of_two() && max_align <= MAX_APPEND_PAGE_ALIGN {
        Ok(max_align.max(MIN_APPEND_PAGE_ALIGN))
    } else {
        Err(ContainerWriteError::ObjectWrite(format!(
            "unsupported ELF PT_LOAD alignment {max_align:#x}; expected a power of two no greater than 0x10000 (smaller values round up to 0x1000)"
        )))
    }
}

/// ARMv7 A32 `nop` (`0xe320f000`, little-endian).
pub(crate) const ARM_NOP_PADDING: [u8; 4] = [0x00, 0xf0, 0x20, 0xe3];
/// Thumb `nop` (`0xbf00`, little-endian).
pub(crate) const THUMB_NOP_PADDING: [u8; 2] = [0x00, 0xbf];

/// Describes a fresh PT_LOAD R-X segment to append to the output.
/// Used by both the grown-text path (where the bytes are
/// rewriter-relocated text) and the add-function path (where the
/// bytes are user-supplied new functions). The caller pre-computes
/// the segment's virtual address (typically via [`pick_append_vaddr`])
/// and lays out the bytes against that address.
#[derive(Debug, Clone, Eq, PartialEq)]
pub(crate) struct AppendedSegment {
    /// Virtual address the new segment loads at. Must be aligned to
    /// [`append_page_align`] and beyond the input's mapped range.
    pub vaddr: u64,
    /// Bytes of the new segment, laid out so any internal
    /// PC-relative references resolve correctly when interpreted
    /// at virtual address `vaddr + offset`.
    pub bytes: Vec<u8>,
    /// Section name to give this segment in the output's section
    /// header table. [`AppendedSegment::new`] picks the deterministic default
    /// name; the editor overrides it with its configured name.
    pub section_name: String,
    /// PT_LOAD `p_flags` for the appended segment when emitted as a
    /// single PT_LOAD (i.e. when [`Self::code_len`] is zero or
    /// covers the whole segment). Android refuses W+X PT_LOADs;
    /// callers that mix code and data set `code_len` and let the
    /// writer split into two PT_LOADs (R+X for code, R+W for
    /// data) instead of relying on this field.
    pub p_flags: u32,
    /// Number of leading bytes in [`Self::bytes`] that contain
    /// executable code (function bodies). Bytes from `code_len`
    /// onward are data (rebuilt dynsym/dynstr, init slots,
    /// relocated `.dynamic`, etc.). When non-zero AND less than
    /// `bytes.len()`, the writer emits two PT_LOADs spanning the
    /// segment: R+X over the code prefix (rounded up to a page
    /// boundary), R+W over the data suffix. When `0`, the entire
    /// segment is treated as data and emitted under
    /// [`Self::p_flags`]. When equal to `bytes.len()`, the entire
    /// segment is treated as code and emitted under
    /// [`Self::p_flags`].
    ///
    /// Page padding is inserted between the two halves so the
    /// data region starts on a page-aligned vaddr. The editor fills
    /// an executable gap with mode-appropriate NOPs (or zeroes when
    /// the preceding appended item is data).
    pub code_len: u64,
}

impl AppendedSegment {
    pub(crate) fn new(vaddr: u64, bytes: Vec<u8>) -> Self {
        Self {
            vaddr,
            bytes,
            section_name: crate::container::AppendedSectionNames::deterministic().code,
            p_flags: elf::PF_R | elf::PF_W | elf::PF_X,
            code_len: 0,
        }
    }
}

/// A second, independent appended PT_LOAD emitted with `PF_R | PF_W`
/// (no execute) for runtime-WRITABLE data — buffers that injected
/// code decrypts/scribbles into at run time. Distinct from
/// [`AppendedSegment`] (R+X code + read-only data): it loads at its
/// own `vaddr`, which the editor picks BELOW the code append region
/// so the address is stable regardless of how much code is appended
/// afterwards (the code segment's `Target::Symbol` references are
/// resolved at emit time, so writable buffer addresses must be final
/// before any referencing function is appended).
#[derive(Debug, Clone, Eq, PartialEq)]
pub(crate) struct WritableSegment {
    pub vaddr: u64,
    pub bytes: Vec<u8>,
    pub section_name: String,
}

/// Layout decision for an appended segment that mixes code
/// and data. `code_split` is the segment-relative offset at
/// which code ends and data begins. Caller (the editor) is
/// responsible for ensuring `code_len` is page-aligned when
/// a split is requested — see the editor's commit path
/// where it pads `appended.bytes` before adding any data
/// extensions.
///
/// `code_split = 0` means no split — single PT_LOAD as
/// before.
struct CodeDataSplit {
    code_split: u64,
}

fn compute_code_data_split(
    appended: &AppendedSegment,
    page_align: u64,
) -> Result<CodeDataSplit, ContainerWriteError> {
    let total = appended.bytes.len() as u64;
    let code_len = appended.code_len;
    if code_len == 0 || code_len == total {
        return Ok(CodeDataSplit { code_split: 0 });
    }
    if code_len > total {
        return Err(ContainerWriteError::ObjectWrite(format!(
            "appended code length {code_len:#x} exceeds segment length {total:#x}"
        )));
    }
    // The data half's vaddr must satisfy ELF's
    // `vaddr % page == file_offset % page` rule. Never fall back to a
    // single potentially W+X segment when that invariant is not met.
    if !code_len.is_multiple_of(page_align) {
        return Err(ContainerWriteError::ObjectWrite(format!(
            "appended code/data split {code_len:#x} is not aligned to {page_align:#x}"
        )));
    }
    Ok(CodeDataSplit {
        code_split: code_len,
    })
}

/// Pick a virtual address for an appended segment: the maximum
/// vaddr the input's PT_LOAD segments reach, page-aligned up.
pub(crate) fn pick_append_vaddr(image: &ElfImage) -> Result<u64, ContainerWriteError> {
    let mut max_input_vaddr = 0;
    for header in image
        .program_headers
        .iter()
        .filter(|header| header.p_type == elf::PT_LOAD)
    {
        let end = header.p_vaddr.checked_add(header.p_memsz).ok_or_else(|| {
            ContainerWriteError::ObjectWrite(format!(
                "input PT_LOAD range at {:#x} with memory size {:#x} overflows",
                header.p_vaddr, header.p_memsz
            ))
        })?;
        max_input_vaddr = max_input_vaddr.max(end);
    }
    append_align_up(image, max_input_vaddr)
}

pub fn write(container: &Container) -> Result<Vec<u8>, ContainerWriteError> {
    let image = container
        .elf_image
        .as_ref()
        .ok_or(ContainerWriteError::ElfImageMissing)?;

    // Classify the rewrite intent up-front. If anything grew we
    // route to the append-PT_LOAD path (Stage 6.3) which builds an
    // extra segment for the grown content and forwards via
    // trampolines from each grown function's original entry. The
    // common case — no growth — uses the simpler in-place path.
    let grew = container
        .sections
        .iter()
        .enumerate()
        .find_map(|(i, section)| {
            let original = image.section_layout.get(i).map(|l| l.sh_size).unwrap_or(0);
            if section.bytes.len() as u64 > original && original > 0 {
                Some(GrowingSection {
                    index: i,
                    original_extent: original,
                })
            } else {
                None
            }
        });

    if let Some(grew) = grew {
        return write_with_appended_segment(container, image, grew);
    }

    // ELF bitness: aarch64 → 64-bit, ARMv7 → 32-bit. Set
    // by container.architecture; the existing aarch64 paths
    // continue to use 64-bit unchanged.
    let is_64 = matches!(
        container.architecture,
        Architecture::Aarch64 | Architecture::X86_64
    );

    let mut buffer = Vec::new();
    let mut writer = Writer::new(Endianness::Little, is_64, &mut buffer);

    // ---------------------------------------------------------------
    // RESERVE PHASE
    // ---------------------------------------------------------------
    //
    // Each section is placed at its source file offset via
    // `reserve_until(offset)` so program-header `p_offset` values
    // stay valid. Writer's internal cursor advances monotonically;
    // the input's section ordering must therefore be sorted by
    // `sh_offset` for this to work — sections with `sh_offset = 0`
    // (NOBITS, group, and a few other types) are placed at the
    // current cursor without forcing a back-jump.

    writer.reserve_file_header();
    writer.reserve_program_headers(image.program_headers.len() as u32);

    // Allocate section indices in source order. Index 0 is the
    // null section.
    let _null_index = writer.reserve_null_section_index();
    let mut planned: Vec<PlannedSection> = Vec::with_capacity(container.sections.len());
    let mut section_index_lookup: HashMap<SectionId, u32> = HashMap::new();

    for (i, section) in container.sections.iter().enumerate() {
        let layout =
            image
                .section_layout
                .get(i)
                .copied()
                .unwrap_or(crate::container::SectionLayout {
                    sh_offset: 0,
                    sh_size: 0,
                    sh_link: 0,
                    sh_info: 0,
                    sh_entsize: 0,
                });

        let name_id = if section.name.is_empty() {
            None
        } else {
            // `Writer::add_section_name` borrows the slice; we leak
            // the section name's bytes for the lifetime of the
            // writer call. The leak ends with the function (Vec
            // dropped at end of `write`); since the writer doesn't
            // outlive this scope, it's safe in practice.
            //
            // Note: leaking is the wrong tool long-term. A future
            // refactor will replace this with an arena owned by
            // the writer function. For now it keeps the change
            // minimal.
            Some(writer.add_section_name(section.name.as_bytes().to_vec().leak()))
        };
        let section_index = writer.reserve_section_index();
        section_index_lookup.insert(section.id, section_index.0);

        let is_nobits = matches!(section.kind, SectionKind::Bss);

        // Length-change classification. The writer reserves the
        // *source extent* for in-place edits — when the new bytes
        // shrunk, we still occupy the same file region (padded
        // with NOPs/zeros below) so program-header `p_offset` /
        // `p_filesz` references stay valid. Grown sections are
        // routed to the append-PT_LOAD path before this loop runs
        // (see `write_with_appended_segment`), so we should never
        // see them here.
        let new_size = section.bytes.len() as u64;
        let original_extent = layout.sh_size;
        debug_assert!(
            new_size <= original_extent || original_extent == 0,
            "section {} grew but in-place dispatch wasn't taken",
            section.name,
        );
        let in_place_extent = if is_nobits || section.bytes.is_empty() {
            // Nothing to write to file. The section header still
            // reports the (possibly grown) size.
            0
        } else if original_extent > 0 {
            // Shrunk or unchanged: occupy the source extent.
            original_extent
        } else {
            // No captured extent (SHT_NULL / SHT_GROUP / freshly
            // synthesised). Use the new bytes verbatim.
            new_size
        };

        let file_offset = if is_nobits {
            // SHT_NOBITS sections record an `sh_offset` but consume
            // no file bytes. Pass through the captured value.
            layout.sh_offset
        } else if section.bytes.is_empty() {
            // Section that contributes neither file bytes nor
            // memory image (rare — SHT_NULL, SHT_GROUP). Place at
            // the captured offset; reserve no space.
            layout.sh_offset
        } else if layout.sh_offset > 0 {
            // Place at the source file offset so program-header
            // `p_offset` values stay valid.
            writer.reserve_until(layout.sh_offset as usize);
            writer.reserve(in_place_extent as usize, 1) as u64
        } else {
            // No source offset (SHT_NULL or freshly-synthesised
            // section). Take whatever offset Writer assigns.
            writer.reserve(in_place_extent as usize, section.align.max(1) as usize) as u64
        };

        planned.push(PlannedSection {
            section_id: section.id,
            section_index: section_index.0,
            name_id,
            file_offset,
            sh_offset: layout.sh_offset,
            sh_link: layout.sh_link,
            sh_info: layout.sh_info,
            sh_entsize: layout.sh_entsize,
            in_place_extent,
            is_nobits,
        });
    }

    // Section name table + section header table.
    writer.reserve_shstrtab_section_index();
    writer.reserve_shstrtab();
    writer.reserve_section_headers();

    // ---------------------------------------------------------------
    // WRITE PHASE
    // ---------------------------------------------------------------

    writer
        .write_file_header(&build_file_header(container, image))
        .map_err(|err| ContainerWriteError::ObjectWrite(err.to_string()))?;

    writer.write_align_program_headers();
    for phdr in &image.program_headers {
        writer.write_program_header(&ProgramHeader {
            p_type: phdr.p_type,
            p_flags: phdr.p_flags,
            p_offset: phdr.p_offset,
            p_vaddr: phdr.p_vaddr,
            p_paddr: phdr.p_paddr,
            p_filesz: phdr.p_filesz,
            p_memsz: phdr.p_memsz,
            p_align: phdr.p_align,
        });
    }

    // Section bytes, in the same order they were reserved. Each
    // section is padded out to its source offset before writing,
    // and trailing space inside its in-place extent is filled with
    // NOPs (executable) or zero bytes (other) so the section's
    // file region matches the program-header references.
    for (plan, section) in planned.iter().zip(container.sections.iter()) {
        if plan.is_nobits || section.bytes.is_empty() {
            continue;
        }
        if plan.sh_offset > 0 {
            writer.pad_until(plan.sh_offset as usize);
        } else {
            writer.write_align(section.align.max(1) as usize);
        }
        writer.write(&section.bytes);

        // Pad out to in_place_extent. Executable sections receive
        // instruction-appropriate NOPs; everything else gets zeros.
        let trailing = plan
            .in_place_extent
            .saturating_sub(section.bytes.len() as u64);
        if trailing > 0 {
            if section_is_executable(section) {
                emit_nop_padding(
                    &mut writer,
                    trailing as usize,
                    container,
                    section,
                    section.address + section.bytes.len() as u64,
                    plan.in_place_extent,
                )?;
            } else {
                writer.write(&vec![0u8; trailing as usize]);
            }
        }
    }

    // .shstrtab content.
    writer.write_shstrtab();

    // Section header table.
    writer.write_null_section_header();
    for (plan, section) in planned.iter().zip(container.sections.iter()) {
        writer.write_section_header(&build_section_header(section, plan));
    }
    writer.write_shstrtab_section_header();

    drop(writer);
    Ok(buffer)
}

/// Per-section bookkeeping carried from reserve into write.
struct PlannedSection {
    #[allow(dead_code)]
    section_id: SectionId,
    #[allow(dead_code)]
    section_index: u32,
    name_id: Option<StringId>,
    file_offset: u64,
    sh_offset: u64,
    sh_link: u32,
    sh_info: u32,
    sh_entsize: u64,
    /// Bytes occupied in the file for this section. For shrunk
    /// in-place edits this is the *source* extent (we pad to
    /// match); for grown edits this would be the new size (Stage
    /// 6.3 / append-PT_LOAD path).
    in_place_extent: u64,
    is_nobits: bool,
}

fn build_file_header(container: &Container, image: &ElfImage) -> FileHeader {
    let (os_abi, abi_version, e_flags) = match container.file_flags {
        Some(FileFlags::Elf {
            os_abi,
            abi_version,
            e_flags,
        }) => (os_abi, abi_version, e_flags),
        None => (elf::ELFOSABI_NONE, 0, 0),
    };
    let e_type = match container.kind {
        ContainerKind::SharedObject => elf::ET_DYN,
        ContainerKind::Executable => elf::ET_EXEC,
        // The dispatcher in `Container::to_bytes` only routes
        // SharedObject / Executable here; other kinds shouldn't
        // reach this far. Default conservatively to ET_DYN.
        _ => elf::ET_DYN,
    };

    let e_machine = match container.architecture {
        Architecture::Aarch64 => elf::EM_AARCH64,
        Architecture::Arm => elf::EM_ARM,
        Architecture::X86_64 => elf::EM_X86_64,
        Architecture::X86 => elf::EM_386,
        Architecture::Other => elf::EM_AARCH64, // best-effort default
    };

    FileHeader {
        os_abi,
        abi_version,
        e_type,
        e_machine,
        e_entry: image.e_entry,
        e_flags,
    }
}

fn build_section_header(section: &Section, plan: &PlannedSection) -> SectionHeader {
    // sh_type: prefer the captured raw value when present; else map
    // from the neutral kind. Exception: a copied source `.shstrtab`
    // is demoted to PROGBITS. This writer regenerates the section
    // header string table itself (`write_shstrtab`), so the source
    // copy is dead weight carried only to keep source section
    // indices stable (sh_link/sh_info references depend on them).
    // Emitted as a second SHT_STRTAB it makes the output unreadable
    // for `object::write::elf::Builder::read` — which accepts only
    // the single e_shstrndx-referenced table — so downstream tools
    // that re-read a rewritten binary that way fail
    // with "Unsupported SHT_STRTAB section". As PROGBITS the bytes
    // are inert and the file round-trips.
    let sh_type = if section.name == ".shstrtab" {
        elf::SHT_PROGBITS
    } else {
        section.raw_sh_type.unwrap_or(match section.kind {
            SectionKind::Text | SectionKind::Data | SectionKind::Rodata => elf::SHT_PROGBITS,
            SectionKind::Bss => elf::SHT_NOBITS,
            SectionKind::Debug => elf::SHT_PROGBITS,
            SectionKind::Other => elf::SHT_PROGBITS,
        })
    };
    let sh_flags = match section.flags {
        Some(crate::container::SectionFlags::Elf { sh_flags }) => sh_flags,
        None => default_sh_flags_for_kind(section.kind),
    };
    let sh_offset = if plan.is_nobits || plan.sh_offset > 0 {
        plan.sh_offset
    } else {
        plan.file_offset
    };
    // For shrunk-in-place sections, report the section's nominal
    // (source) size so consumers see it as logically unchanged —
    // the padded NOPs within the original extent fall under the
    // section, not "between" it and the next.
    let sh_size = if plan.in_place_extent > section.size {
        plan.in_place_extent
    } else {
        section.size
    };

    SectionHeader {
        name: plan.name_id,
        sh_type,
        sh_flags,
        sh_addr: section.address,
        sh_offset,
        sh_size,
        sh_link: plan.sh_link,
        sh_info: plan.sh_info,
        sh_addralign: section.align.max(1),
        sh_entsize: plan.sh_entsize,
    }
}

/// Identifies the section that grew past its source extent.
struct GrowingSection {
    /// Index into `container.sections` of the grown section.
    index: usize,
    /// Source `sh_size` — the file extent the section originally
    /// occupied. The append-PT_LOAD path fills this region with
    /// NOPs + trampolines; the actual grown bytes go into a fresh
    /// segment at high virtual address.
    original_extent: u64,
}

/// Emit an ELF byte stream when one section's content
/// has grown past its source extent. Strategy:
///
///   1. Original section keeps its source `sh_offset` / `sh_addr`,
///      gets filled with NOPs everywhere except at known function
///      entry points, where a trampoline (`b <new_addr>`) forwards
///      execution to the relocated function body.
///   2. The grown content goes into a freshly-allocated PT_LOAD
///      R-X segment at a high, page-aligned virtual address (and a
///      file offset past the end of the source layout).
///   3. The program header table is moved to the end of the file
///      so we have room for the extra entry without colliding with
///      whatever section sits right after the original phdr range.
///
/// Limitations of this first iteration (worth widening later):
/// - Only the first growing section is handled. A rewrite that
///   grew two sections simultaneously would need richer planning.
/// - PT_PHDR is dropped from the output rather than rewritten.
///   The new program-header table lives at file end (after the
///   appended segment) and the dynamic linker uses
///   `e_phoff` for the canonical lookup; PT_PHDR is the
///   runtime-introspection convenience copy and bionic / glibc
///   handle its absence (`dl_iterate_phdr` falls back, libgcc
///   unwinder copes). This is necessary for Android NDK inputs,
///   which carry PT_PHDR by default.
/// - Trampolines are unconditional 26-bit branches (`b imm`),
///   reaching ±128 MiB. If the new segment ends up further than
///   that, callers would silently misroute. This first version
///   places the new segment immediately after a 4 KiB page boundary
///   beyond original `sh_addr`, well within range.
fn write_with_appended_segment(
    container: &Container,
    image: &ElfImage,
    grown: GrowingSection,
) -> Result<Vec<u8>, ContainerWriteError> {
    let grown_section = &container.sections[grown.index];

    // Pick the new segment's virtual address. Make sure we're past
    // the grown section's nominal end too, since some inputs have a
    // lone trailing section that's not in any PT_LOAD's memsz.
    let base_vaddr = pick_append_vaddr(image)?;
    let grown_end = grown_section
        .address
        .checked_add(grown.original_extent)
        .ok_or_else(|| {
            ContainerWriteError::ObjectWrite(format!(
                "grown section range at {:#x} with extent {:#x} overflows",
                grown_section.address, grown.original_extent
            ))
        })?;
    let new_seg_vaddr = append_align_up(image, base_vaddr.max(grown_end))?;
    validate_append_range(container, new_seg_vaddr, grown_section.bytes.len() as u64)?;

    // Build the original-extent stub bytes: NOPs everywhere except
    // at function entry points, which become trampolines forwarding
    // to the corresponding offset in the new segment.
    let stub_bytes = build_original_extent_stub(
        grown_section,
        grown.original_extent,
        new_seg_vaddr,
        container,
    )?;

    let appended = AppendedSegment::new(new_seg_vaddr, grown_section.bytes.clone());
    let mut overrides = HashMap::new();
    overrides.insert(grown.index, stub_bytes);
    write_with_appended_segment_inner(container, image, appended, overrides, None)
}

/// Shared driver for "emit ELF with one extra appended PT_LOAD R-X
/// segment." Used by the grown-text path and the
/// add-function path. The original sections are written at their
/// source offsets (with optional byte overrides per section index
/// in `section_byte_overrides`); the appended segment's bytes go in
/// a fresh PT_LOAD past the input's mapped range.
pub(crate) fn write_with_appended_segment_inner(
    container: &Container,
    image: &ElfImage,
    appended: AppendedSegment,
    section_byte_overrides: HashMap<usize, Vec<u8>>,
    writable: Option<WritableSegment>,
) -> Result<Vec<u8>, ContainerWriteError> {
    // Drop the input's PT_PHDR (file_offset/vaddr point at the
    // input's old PHT location, not the new one we'll emit at
    // file end) and emit a fresh PT_PHDR below pointing at the
    // new PHT.
    //
    // Earlier this path simply omitted PT_PHDR, on the assumption
    // bionic falls back to `e_phoff`. It does — but the fallback
    // anchors off the PT_LOAD with `p_offset == 0` and computes
    // `loaded = load_bias + e_phoff`. That implicitly assumes
    // file_offset == vaddr, which is false for our appended
    // segment (vaddr=new_seg_vaddr, file_offset >> vaddr after
    // page alignment). Result on Android: `loaded phdr ... not
    // in loadable segment`. A correct PT_PHDR avoids the
    // fallback entirely.
    let phdrs_to_emit: Vec<&crate::container::ProgramHeader> = image
        .program_headers
        .iter()
        .filter(|p| p.p_type != elf::PT_PHDR)
        .collect();

    let new_seg_vaddr = appended.vaddr;

    // Caller (the editor commit path) is responsible for
    // padding `appended.bytes` so that `code_len` is itself
    // page-aligned when a code/data split is requested. With
    // that contract, the writer just emits two PT_LOADs
    // covering the code prefix and the data suffix at their
    // existing positions — no in-writer padding needed.
    //
    // For `code_len = 0` (all-data) or `code_len ==
    // bytes.len()` (all-code) we emit a single PT_LOAD as
    // before; the split fields are zeroed.
    let page_align = append_page_align(image)?;
    let split = compute_code_data_split(&appended, page_align)?;
    let new_seg_filesz = appended.bytes.len() as u64;
    let new_seg_memsz = new_seg_filesz;
    validate_append_range(container, new_seg_vaddr, new_seg_filesz)?;
    if let Some(writable) = writable.as_ref() {
        validate_append_range(container, writable.vaddr, writable.bytes.len() as u64)?;
    }

    // ---------------------------------------------------------------
    // Drive Writer through reserve / write phases. Original sections
    // land at their source offsets (with optional byte overrides);
    // the appended segment's bytes follow the section header table.
    // ---------------------------------------------------------------

    let is_64 = matches!(
        container.architecture,
        Architecture::Aarch64 | Architecture::X86_64
    );
    let mut buffer = Vec::new();
    let mut writer = Writer::new(Endianness::Little, is_64, &mut buffer);

    writer.reserve_file_header();

    let _null_index = writer.reserve_null_section_index();
    let mut planned: Vec<PlannedSection> = Vec::with_capacity(container.sections.len());

    // Pass 1 (source order): allocate section names + indices.
    // This MUST iterate in container.sections order so the
    // resulting section indices match the source — sh_link /
    // sh_info references and any caller code that uses
    // SectionId.0 as the section index keep working.
    struct SectionPrep {
        name_id: Option<object::write::StringId>,
        section_index: u32,
        layout: crate::container::SectionLayout,
        is_nobits: bool,
        effective_bytes_len: u64,
        in_place_extent: u64,
    }
    let mut prepped: Vec<SectionPrep> = Vec::with_capacity(container.sections.len());
    for (i, section) in container.sections.iter().enumerate() {
        let layout =
            image
                .section_layout
                .get(i)
                .copied()
                .unwrap_or(crate::container::SectionLayout {
                    sh_offset: 0,
                    sh_size: 0,
                    sh_link: 0,
                    sh_info: 0,
                    sh_entsize: 0,
                });
        let name_id = if section.name.is_empty() {
            None
        } else {
            Some(writer.add_section_name(section.name.as_bytes().to_vec().leak()))
        };
        let section_index = writer.reserve_section_index();
        let is_nobits = matches!(section.kind, SectionKind::Bss);
        let effective_bytes_len = section_byte_overrides
            .get(&i)
            .map(|v| v.len() as u64)
            .unwrap_or(section.bytes.len() as u64);
        let in_place_extent = if is_nobits || effective_bytes_len == 0 {
            0
        } else if layout.sh_size > 0 {
            layout.sh_size.max(effective_bytes_len)
        } else {
            effective_bytes_len
        };
        prepped.push(SectionPrep {
            name_id,
            section_index: section_index.0,
            layout,
            is_nobits,
            effective_bytes_len,
            in_place_extent,
        });
    }

    // Pass 2 (sh_offset order): reserve file space.
    // `Writer::reserve_until` advances the cursor monotonically
    // and asserts cursor ≤ target, so sections with content
    // (`sh_offset > 0`, non-NOBITS, non-empty bytes) must be
    // placed in ascending sh_offset order even when that
    // differs from source-index order. Real-world ELFs that
    // round-trip through `object::build::elf::Builder` can have
    // section header entries whose indices don't match file
    // offset order — a perfectly legal layout the previous
    // single-pass writer panicked on.
    //
    // Sections that don't reserve file space (NOBITS, empty
    // bytes, sh_offset == 0) are accumulated in source order
    // after the placement pass with `file_offset = sh_offset`.
    let mut placement_order: Vec<usize> = (0..container.sections.len())
        .filter(|&i| {
            !prepped[i].is_nobits
                && prepped[i].effective_bytes_len != 0
                && prepped[i].layout.sh_offset > 0
        })
        .collect();
    placement_order.sort_by_key(|&i| prepped[i].layout.sh_offset);

    let mut file_offsets: Vec<u64> = vec![0; container.sections.len()];
    for &i in &placement_order {
        let layout = &prepped[i].layout;
        writer.reserve_until(layout.sh_offset as usize);
        let off = writer.reserve(prepped[i].in_place_extent as usize, 1) as u64;
        file_offsets[i] = off;
    }
    // Sections with sh_offset = 0 but non-empty bytes get
    // appended at the current cursor in source order
    // (rare — typically synthetic relocatable sections).
    for (i, section) in container.sections.iter().enumerate() {
        if prepped[i].is_nobits || prepped[i].effective_bytes_len == 0 {
            file_offsets[i] = prepped[i].layout.sh_offset;
            continue;
        }
        if prepped[i].layout.sh_offset > 0 {
            // Already placed in pass 2.
            continue;
        }
        let off = writer.reserve(
            prepped[i].in_place_extent as usize,
            section.align.max(1) as usize,
        ) as u64;
        file_offsets[i] = off;
    }

    // Pass 3 (source order): build the `planned` vec so
    // subsequent emission code keeps using source indices.
    for (i, section) in container.sections.iter().enumerate() {
        planned.push(PlannedSection {
            section_id: section.id,
            section_index: prepped[i].section_index,
            name_id: prepped[i].name_id,
            file_offset: file_offsets[i],
            sh_offset: prepped[i].layout.sh_offset,
            sh_link: prepped[i].layout.sh_link,
            sh_info: prepped[i].layout.sh_info,
            sh_entsize: prepped[i].layout.sh_entsize,
            in_place_extent: prepped[i].in_place_extent,
            is_nobits: prepped[i].is_nobits,
        });
    }

    // Add the appended segment's section name *before*
    // reserve_shstrtab — Writer's `add_section_name` is illegal
    // afterwards.
    let appended_name_id =
        writer.add_section_name(appended.section_name.as_bytes().to_vec().leak());
    let appended_section_index = writer.reserve_section_index();

    // Section name + index for the writable segment (if any). Reserved
    // before `reserve_shstrtab_section_index` so the count is final.
    let writable_name_id = writable
        .as_ref()
        .map(|w| writer.add_section_name(w.section_name.as_bytes().to_vec().leak()));
    let _writable_section_index = writable.as_ref().map(|_| writer.reserve_section_index());

    writer.reserve_shstrtab_section_index();
    writer.reserve_shstrtab();
    writer.reserve_section_headers();

    // Reserve the writable segment's bytes first (page-aligned), so it
    // lands in the file BEFORE the code segment and the code PT_LOAD's
    // coverage (which runs from the code offset through the trailing
    // PHT) never overlaps it.
    let writable_file_offset = writable.as_ref().map(|w| {
        writer.write_align(page_align as usize);
        writer.reserve(w.bytes.len(), page_align as usize) as u64
    });

    // Reserve the appended segment's bytes at a fresh, page-aligned
    // file offset. Place it after the section header table so all
    // earlier offsets stay valid.
    writer.write_align(page_align as usize);
    let appended_file_offset = writer.reserve(new_seg_filesz as usize, page_align as usize) as u64;
    validate_append_file_range(container, appended_file_offset, new_seg_filesz)?;
    if let (Some(writable), Some(offset)) = (writable.as_ref(), writable_file_offset) {
        validate_append_file_range(container, offset, writable.bytes.len() as u64)?;
    }

    // Finally reserve the program header table at the end. We
    // reserve_program_headers *late* so its offset reflects the
    // post-content position; Writer reads `e_phoff` from this.
    // Count: filtered phdrs (no PT_PHDR) + 1 fresh PT_PHDR
    // pointing at the new PHT location + 1 or 2 PT_LOAD
    // entries for the appended segment (one segment, or one
    // each for the code prefix + data suffix when the segment
    // mixes both — see `compute_code_data_split`).
    let appended_pt_load_count: u32 = if split.code_split == 0 { 1 } else { 2 };
    let writable_pt_load_count: u32 = if writable.is_some() { 1 } else { 0 };
    writer.reserve_program_headers(
        (phdrs_to_emit.len() as u32) + 1 + appended_pt_load_count + writable_pt_load_count,
    );

    // ---------------------------------------------------------------
    // Write phase
    // ---------------------------------------------------------------

    writer
        .write_file_header(&build_file_header(container, image))
        .map_err(|err| ContainerWriteError::ObjectWrite(err.to_string()))?;

    // Original sections, with per-section byte overrides where
    // requested. Iteration order MUST match the sh_offset order
    // we used in the reserve phase — `Writer::pad_until` /
    // `write` advance the buffer cursor monotonically and
    // assert against backwards moves. Source-index order is
    // preserved by the section header table separately
    // (planned[i].section_index is set during reserve), so it's
    // safe to write content out of source order.
    let mut write_order: Vec<usize> = (0..container.sections.len())
        .filter(|&i| {
            !planned[i].is_nobits
                && {
                    let bytes = section_byte_overrides
                        .get(&i)
                        .map(|v| v.as_slice())
                        .unwrap_or(&container.sections[i].bytes);
                    !bytes.is_empty()
                }
                && planned[i].sh_offset > 0
        })
        .collect();
    write_order.sort_by_key(|&i| planned[i].sh_offset);
    let mut tail: Vec<usize> = (0..container.sections.len())
        .filter(|&i| {
            !planned[i].is_nobits
                && {
                    let bytes = section_byte_overrides
                        .get(&i)
                        .map(|v| v.as_slice())
                        .unwrap_or(&container.sections[i].bytes);
                    !bytes.is_empty()
                }
                && planned[i].sh_offset == 0
        })
        .collect();
    write_order.append(&mut tail);

    for &i in &write_order {
        let plan = &planned[i];
        let section = &container.sections[i];
        let bytes_to_write: &[u8] = section_byte_overrides
            .get(&i)
            .map(|v| v.as_slice())
            .unwrap_or(&section.bytes);
        if plan.sh_offset > 0 {
            writer.pad_until(plan.sh_offset as usize);
        } else {
            writer.write_align(section.align.max(1) as usize);
        }
        writer.write(bytes_to_write);

        let trailing = plan
            .in_place_extent
            .saturating_sub(bytes_to_write.len() as u64);
        if trailing > 0 {
            if section_is_executable(section) {
                emit_nop_padding(
                    &mut writer,
                    trailing as usize,
                    container,
                    section,
                    section.address + bytes_to_write.len() as u64,
                    plan.in_place_extent,
                )?;
            } else {
                writer.write(&vec![0u8; trailing as usize]);
            }
        }
    }

    writer.write_shstrtab();

    // Section headers. Order matches the reservation order:
    // null → source sections → appended → shstrtab.
    writer.write_null_section_header();
    for (plan, section) in planned.iter().zip(container.sections.iter()) {
        writer.write_section_header(&build_section_header(section, plan));
    }
    writer.write_section_header(&SectionHeader {
        name: Some(appended_name_id),
        sh_type: elf::SHT_PROGBITS,
        sh_flags: u64::from(elf::SHF_ALLOC | elf::SHF_EXECINSTR),
        sh_addr: new_seg_vaddr,
        sh_offset: appended_file_offset,
        sh_size: new_seg_filesz,
        sh_link: 0,
        sh_info: 0,
        sh_addralign: 4,
        sh_entsize: 0,
    });
    // Section header for the writable segment (matches the index
    // reserved between the appended index and shstrtab).
    if let (Some(w), Some(nid), Some(woff)) =
        (writable.as_ref(), writable_name_id, writable_file_offset)
    {
        writer.write_section_header(&SectionHeader {
            name: Some(nid),
            sh_type: elf::SHT_PROGBITS,
            sh_flags: u64::from(elf::SHF_ALLOC | elf::SHF_WRITE),
            sh_addr: w.vaddr,
            sh_offset: woff,
            sh_size: w.bytes.len() as u64,
            sh_link: 0,
            sh_info: 0,
            sh_addralign: page_align,
            sh_entsize: 0,
        });
    }
    writer.write_shstrtab_section_header();
    let _ = appended_section_index;

    // Writable segment content first (reserved before the appended
    // bytes), then the appended segment. write_align matches each
    // reserve call.
    if let Some(w) = writable.as_ref() {
        writer.write_align(page_align as usize);
        writer.write(&w.bytes);
    }
    writer.write_align(page_align as usize);
    writer.write(&appended.bytes);

    // Program header table at end. If a phdr's p_vaddr falls
    // inside the appended segment (e.g. PT_DYNAMIC after a
    // `.dynamic` relocation), recompute its p_offset from the
    // appended segment's file_offset so static tooling and
    // strict loaders find the on-disk content where the phdr
    // says it should be.
    writer.write_align_program_headers();
    // Emit a fresh PT_PHDR pointing at the new PHT location.
    // Without it, bionic's FindPhdr falls back to anchoring
    // off the PT_LOAD with `p_offset == 0` and computes
    // `loaded = load_bias + e_phoff`, which assumes
    // file_offset == vaddr — false for our appended segment
    // (vaddr=new_seg_vaddr, file_offset=appended_file_offset).
    // Result: bionic computes a phdr address inside the first
    // PT_LOAD's vaddr range, then CheckPhdr fails because the
    // address is past that segment's `p_filesz`.
    //
    // PT_PHDR must precede the first PT_LOAD per ELF spec
    // (and SysV uses it for AT_PHDR). Counted in
    // `reserve_program_headers((N + 2) as u32)` above.
    // Elf64_Phdr is 56 bytes with 8-byte alignment; Elf32_Phdr is
    // 32 bytes with 4-byte alignment. Using the ELF64 values for
    // ARMv7 makes PT_PHDR disagree with e_phoff and overstates the
    // PT_LOAD coverage needed for the PHT. Reuse the Writer's class
    // decision from the start of this function.
    let phdr_entry_size: u64 = if is_64 { 56 } else { 32 };
    let elf_align: u64 = if is_64 { 8 } else { 4 };
    let phdr_count: u64 = (phdrs_to_emit.len() as u64)
        + 1
        + appended_pt_load_count as u64
        + writable_pt_load_count as u64;
    let overflow = |message: &str| ContainerWriteError::ObjectWrite(message.to_string());
    let pht_size = phdr_count
        .checked_mul(phdr_entry_size)
        .ok_or_else(|| overflow("ELF program-header size overflows"))?;
    let appended_file_end = appended_file_offset
        .checked_add(new_seg_filesz)
        .ok_or_else(|| overflow("appended ELF file range overflows"))?;
    let pht_file_offset = align_up_checked(appended_file_end, elf_align)
        .ok_or_else(|| overflow("ELF program-header file offset overflows"))?;
    let pht_vaddr = new_seg_vaddr
        .checked_add(
            pht_file_offset
                .checked_sub(appended_file_offset)
                .ok_or_else(|| overflow("ELF program-header file range underflows"))?,
        )
        .ok_or_else(|| overflow("ELF program-header virtual address overflows"))?;
    // Cover the program-header table — bionic verifies the
    // runtime PHT address lies within some PT_LOAD; otherwise
    // it rejects with `loaded phdr ... not in loadable segment`.
    let pht_end = pht_file_offset
        .checked_add(pht_size)
        .ok_or_else(|| overflow("ELF program-header file range overflows"))?;
    let total_cover = pht_end
        .checked_sub(appended_file_offset)
        .ok_or_else(|| overflow("ELF appended coverage underflows"))?;
    validate_append_file_range(container, appended_file_offset, total_cover)?;
    validate_append_range(container, new_seg_vaddr, total_cover)?;
    let new_seg_end = new_seg_vaddr
        .checked_add(new_seg_filesz)
        .ok_or_else(|| overflow("appended ELF virtual range overflows"))?;
    writer.write_program_header(&ProgramHeader {
        p_type: elf::PT_PHDR,
        p_flags: elf::PF_R,
        p_offset: pht_file_offset,
        p_vaddr: pht_vaddr,
        p_paddr: pht_vaddr,
        p_filesz: pht_size,
        p_memsz: pht_size,
        p_align: elf_align,
    });
    for phdr in &phdrs_to_emit {
        let phdr_end = phdr
            .p_vaddr
            .checked_add(phdr.p_filesz)
            .ok_or_else(|| overflow("input program-header virtual range overflows"))?;
        let p_offset = if phdr.p_vaddr >= new_seg_vaddr && phdr_end <= new_seg_end {
            appended_file_offset
                .checked_add(phdr.p_vaddr - new_seg_vaddr)
                .ok_or_else(|| overflow("relocated program-header file offset overflows"))?
        } else {
            phdr.p_offset
        };
        writer.write_program_header(&ProgramHeader {
            p_type: phdr.p_type,
            p_flags: phdr.p_flags,
            p_offset,
            p_vaddr: phdr.p_vaddr,
            p_paddr: phdr.p_paddr,
            p_filesz: phdr.p_filesz,
            p_memsz: phdr.p_memsz,
            p_align: phdr.p_align,
        });
    }

    // The writable segment's own R+W PT_LOAD, emitted before the code
    // PT_LOAD(s) so PT_LOADs ascend by vaddr (it sits below the code
    // append region). Its file region is disjoint from the code
    // segment's coverage (reserved earlier in the file).
    if let (Some(w), Some(woff)) = (writable.as_ref(), writable_file_offset) {
        let wlen = w.bytes.len() as u64;
        writer.write_program_header(&ProgramHeader {
            p_type: elf::PT_LOAD,
            p_flags: elf::PF_R | elf::PF_W,
            p_offset: woff,
            p_vaddr: w.vaddr,
            p_paddr: w.vaddr,
            p_filesz: wlen,
            p_memsz: wlen,
            p_align: page_align,
        });
    }

    // One PT_LOAD or two:
    // - One: caller didn't request a code/data split, so
    //   the entire appended region (including the trailing
    //   PHT) gets `appended.p_flags`. Single-class appends
    //   use this — pure data (library_inject) under R+W,
    //   pure code under R+X, or back-compat RWX.
    // - Two: caller set `code_len` and the writer split.
    //   PT_LOAD #1 covers the code prefix at R+X (page-
    //   aligned via `code_split`). PT_LOAD #2 covers the
    //   data suffix + the PHT at R+W. Android refuses W+X
    //   so this is mandatory whenever an append needs both.
    if split.code_split == 0 {
        writer.write_program_header(&ProgramHeader {
            p_type: elf::PT_LOAD,
            p_flags: appended.p_flags,
            p_offset: appended_file_offset,
            p_vaddr: new_seg_vaddr,
            p_paddr: new_seg_vaddr,
            p_filesz: total_cover,
            p_memsz: total_cover,
            p_align: page_align,
        });
    } else {
        let data_file_offset = appended_file_offset
            .checked_add(split.code_split)
            .ok_or_else(|| overflow("split ELF data file offset overflows"))?;
        let data_vaddr = new_seg_vaddr
            .checked_add(split.code_split)
            .ok_or_else(|| overflow("split ELF data virtual address overflows"))?;
        let data_len = total_cover
            .checked_sub(split.code_split)
            .ok_or_else(|| overflow("split ELF data length underflows"))?;
        validate_append_range(container, data_vaddr, data_len)?;
        writer.write_program_header(&ProgramHeader {
            p_type: elf::PT_LOAD,
            p_flags: elf::PF_R | elf::PF_X,
            p_offset: appended_file_offset,
            p_vaddr: new_seg_vaddr,
            p_paddr: new_seg_vaddr,
            p_filesz: split.code_split,
            p_memsz: split.code_split,
            p_align: page_align,
        });
        writer.write_program_header(&ProgramHeader {
            p_type: elf::PT_LOAD,
            p_flags: elf::PF_R | elf::PF_W,
            p_offset: data_file_offset,
            p_vaddr: data_vaddr,
            p_paddr: data_vaddr,
            p_filesz: data_len,
            p_memsz: data_len,
            p_align: page_align,
        });
    }
    let _ = new_seg_memsz;

    drop(writer);
    Ok(buffer)
}

/// Build the bytes that occupy the original extent of a grown
/// section. The first instruction of every function whose body now
/// lives in the appended segment is replaced with a `b imm26`
/// trampoline pointing at the corresponding offset in the new
/// segment; everything else becomes NOP padding.
///
/// "Function entry" is identified by walking the container's
/// symbol table for `STT_FUNC` symbols whose section is the grown
/// section. Each symbol's `address` gives its source virtual
/// address; the new segment's matching offset is
/// `new_seg_vaddr + (symbol.address - section.address)`.
fn build_original_extent_stub(
    section: &Section,
    original_extent: u64,
    new_seg_vaddr: u64,
    container: &Container,
) -> Result<Vec<u8>, ContainerWriteError> {
    match container.architecture {
        Architecture::Aarch64 => {
            build_original_extent_stub_aarch64(section, original_extent, new_seg_vaddr, container)
        }
        Architecture::Arm => {
            build_original_extent_stub_arm(section, original_extent, new_seg_vaddr, container)
        }
        // x86 / x86-64: same `jmp rel32` trampoline (E9 + 32-bit displacement).
        Architecture::X86_64 | Architecture::X86 => {
            build_original_extent_stub_x86(section, original_extent, new_seg_vaddr, container)
        }
        Architecture::Other => Err(ContainerWriteError::UnsupportedArchitecture),
    }
}

/// x86/x86-64 trampoline builder. The dead original body is filled with `0x90`
/// (NOP); each `STT_FUNC` entry in the grown section is overwritten with a 5-byte
/// near jump (`E9` + `rel32`) to the function's relocated copy in the appended
/// segment. `rel32` reaches ±2 GiB, so the appended segment is always in range
/// (no widening needed), and x86 has no instruction-alignment requirement.
fn build_original_extent_stub_x86(
    section: &Section,
    original_extent: u64,
    new_seg_vaddr: u64,
    container: &Container,
) -> Result<Vec<u8>, ContainerWriteError> {
    let mut bytes = vec![0x90u8; original_extent as usize];

    for symbol in &container.symbols {
        use crate::container::SymbolKind;
        if symbol.kind != SymbolKind::Function || symbol.section != Some(section.id) {
            continue;
        }
        if symbol.address < section.address || symbol.address >= section.address + original_extent {
            continue;
        }
        let symbol_offset = symbol.address - section.address;
        let trampoline_address = section.address + symbol_offset;
        let target_address = new_seg_vaddr.checked_add(symbol_offset).ok_or_else(|| {
            ContainerWriteError::ObjectWrite("trampoline target address overflows".into())
        })?;

        // `jmp rel32`: displacement is relative to the END of the 5-byte jump.
        let displacement = i128::from(target_address) - (i128::from(trampoline_address) + 5);
        if !(i128::from(i32::MIN)..=i128::from(i32::MAX)).contains(&displacement) {
            return Err(ContainerWriteError::ObjectWrite(format!(
                "x86 trampoline displacement for {} ({displacement}) exceeds rel32 range",
                symbol.name,
            )));
        }
        let dst = symbol_offset as usize;
        if dst + 5 > bytes.len() {
            return Err(ContainerWriteError::ObjectWrite(format!(
                "function {} at offset {dst:#x} doesn't fit (needs 5 bytes) in original extent {original_extent}",
                symbol.name,
            )));
        }
        bytes[dst] = 0xE9;
        bytes[dst + 1..dst + 5].copy_from_slice(&(displacement as i32).to_le_bytes());
    }

    Ok(bytes)
}

fn build_original_extent_stub_aarch64(
    section: &Section,
    original_extent: u64,
    new_seg_vaddr: u64,
    container: &Container,
) -> Result<Vec<u8>, ContainerWriteError> {
    let mut bytes = vec![0u8; original_extent as usize];
    for chunk in bytes.as_chunks_mut::<4>().0 {
        chunk.copy_from_slice(&[0x1f, 0x20, 0x03, 0xd5]);
    }

    for symbol in &container.symbols {
        use crate::container::SymbolKind;
        if symbol.kind != SymbolKind::Function {
            continue;
        }
        if symbol.section != Some(section.id) {
            continue;
        }
        if symbol.address < section.address || symbol.address >= section.address + original_extent {
            continue;
        }
        let symbol_offset = symbol.address - section.address;
        let trampoline_address = section.address + symbol_offset;
        let target_address = new_seg_vaddr.checked_add(symbol_offset).ok_or_else(|| {
            ContainerWriteError::ObjectWrite("trampoline target address overflows".into())
        })?;

        let displacement_bytes = i128::from(target_address) - i128::from(trampoline_address);
        if displacement_bytes % 4 != 0 {
            return Err(ContainerWriteError::ObjectWrite(format!(
                "trampoline target {target_address:#x} for {} not 4-aligned \
                 vs source {trampoline_address:#x}",
                symbol.name,
            )));
        }
        let displacement_words = displacement_bytes / 4;
        if !(-(1i128 << 25)..(1i128 << 25)).contains(&displacement_words) {
            return Err(ContainerWriteError::ObjectWrite(format!(
                "trampoline displacement for {} ({} words) exceeds \
                 b imm26 range",
                symbol.name, displacement_words,
            )));
        }
        let imm26 = (displacement_words as u32) & 0x3ff_ffff;
        let word: u32 = 0x14000000 | imm26;
        let dst = symbol_offset as usize;
        if dst + 4 > bytes.len() {
            return Err(ContainerWriteError::ObjectWrite(format!(
                "function {} at offset {dst:#x} doesn't fit in original extent {original_extent}",
                symbol.name,
            )));
        }
        bytes[dst..dst + 4].copy_from_slice(&word.to_le_bytes());
    }

    Ok(bytes)
}

#[derive(Debug, Copy, Clone, Eq, PartialEq)]
enum ArmPaddingMode {
    Arm,
    Thumb,
    Data,
}

fn arm_mapping_symbol_mode(symbol: &Symbol) -> Option<ArmPaddingMode> {
    let name = symbol.name.as_bytes();
    if name.len() < 2 || name[0] != b'$' {
        return None;
    }
    match name[1] {
        b'a' => Some(ArmPaddingMode::Arm),
        b't' => Some(ArmPaddingMode::Thumb),
        b'd' => Some(ArmPaddingMode::Data),
        _ => None,
    }
}

/// Return the common mode of all function symbols in the section, or
/// `None` when there are no functions or their modes differ. Thumb
/// function symbols carry the standard low-bit marker.
fn arm_uniform_function_mode(
    container: &Container,
    section: &Section,
    extent: u64,
) -> Option<ArmPaddingMode> {
    let mut uniform = None;
    for symbol in &container.symbols {
        if symbol.kind != SymbolKind::Function
            || symbol.section != Some(section.id)
            || symbol.is_undefined
        {
            continue;
        }
        let entry = symbol.address & !1u64;
        if entry < section.address || entry >= section.address + extent {
            continue;
        }
        let mode = if symbol.address & 1 == 1 {
            ArmPaddingMode::Thumb
        } else {
            ArmPaddingMode::Arm
        };
        if uniform.is_some_and(|previous| previous != mode) {
            return None;
        }
        uniform = Some(mode);
    }
    uniform
}

/// Find the mapping symbol in force at `address`. Mapping symbols run
/// until the next `$a`, `$t`, or `$d` marker in the same section.
fn arm_mapping_mode_at(
    container: &Container,
    section: &Section,
    address: u64,
) -> Result<Option<ArmPaddingMode>, ContainerWriteError> {
    let mut best: Option<(u64, ArmPaddingMode)> = None;
    for symbol in &container.symbols {
        if symbol.section != Some(section.id)
            || symbol.is_undefined
            || symbol.address < section.address
            || symbol.address > address
        {
            continue;
        }
        let Some(mode) = arm_mapping_symbol_mode(symbol) else {
            continue;
        };
        match best {
            None => best = Some((symbol.address, mode)),
            Some((best_address, _)) if symbol.address > best_address => {
                best = Some((symbol.address, mode));
            }
            Some((best_address, best_mode))
                if symbol.address == best_address && mode != best_mode =>
            {
                return Err(ContainerWriteError::ObjectWrite(format!(
                    "conflicting ARM mapping symbols at {:#x} in section {}",
                    symbol.address, section.name
                )));
            }
            Some(_) => {}
        }
    }
    Ok(best.map(|(_, mode)| mode))
}

fn arm_padding_mode_at(
    container: &Container,
    section: &Section,
    address: u64,
    extent: u64,
) -> Result<ArmPaddingMode, ContainerWriteError> {
    if let Some(mode) = arm_mapping_mode_at(container, section, address)? {
        return Ok(mode);
    }
    if let Some(mode) = arm_uniform_function_mode(container, section, extent) {
        return Ok(mode);
    }
    Err(ContainerWriteError::ObjectWrite(format!(
        "cannot prove A32/Thumb mode for executable padding in section {} at {address:#x}; \
         provide $a/$t/$d mapping symbols or keep the section single-mode",
        section.name
    )))
}

fn arm_padding_bytes(
    count: usize,
    mode: ArmPaddingMode,
    context: &str,
) -> Result<Vec<u8>, ContainerWriteError> {
    let pattern: &[u8] = match mode {
        ArmPaddingMode::Arm => &ARM_NOP_PADDING,
        ArmPaddingMode::Thumb => &THUMB_NOP_PADDING,
        ArmPaddingMode::Data => return Ok(vec![0; count]),
    };
    if !count.is_multiple_of(pattern.len()) {
        return Err(ContainerWriteError::ObjectWrite(format!(
            "{context} has {count} padding bytes, which is not aligned to the \
             {}-byte instruction size",
            pattern.len()
        )));
    }
    let mut bytes = Vec::with_capacity(count);
    while bytes.len() < count {
        bytes.extend_from_slice(pattern);
    }
    Ok(bytes)
}

/// Fill a grown section's original extent according to its mapping
/// symbols. Without mappings, a section is fillable only when all its
/// function symbols agree on one mode; guessing across an A32/Thumb
/// boundary would emit instructions that are invalid in one mode.
fn fill_arm_original_extent(
    bytes: &mut [u8],
    section: &Section,
    original_extent: u64,
    container: &Container,
) -> Result<(), ContainerWriteError> {
    let section_end = section.address + original_extent;
    let mut mappings: Vec<(u64, ArmPaddingMode)> = container
        .symbols
        .iter()
        .filter(|symbol| {
            symbol.section == Some(section.id)
                && !symbol.is_undefined
                && symbol.address >= section.address
                && symbol.address < section_end
        })
        .filter_map(|symbol| arm_mapping_symbol_mode(symbol).map(|mode| (symbol.address, mode)))
        .collect();
    mappings.sort_by_key(|(address, _)| *address);

    let mut regions: Vec<(usize, ArmPaddingMode)> = Vec::with_capacity(mappings.len());
    for (address, mode) in mappings {
        let offset = (address - section.address) as usize;
        if let Some((previous_offset, previous_mode)) = regions.last_mut() {
            if *previous_offset == offset {
                if *previous_mode != mode {
                    return Err(ContainerWriteError::ObjectWrite(format!(
                        "conflicting ARM mapping symbols at {address:#x} in section {}",
                        section.name
                    )));
                }
                continue;
            }
        }
        regions.push((offset, mode));
    }

    if regions.is_empty() {
        let mode = arm_padding_mode_at(container, section, section.address, original_extent)?;
        let padding = arm_padding_bytes(bytes.len(), mode, "ARM original extent")?;
        bytes.copy_from_slice(&padding);
        return Ok(());
    }

    if regions[0].0 != 0 {
        let mode = arm_padding_mode_at(container, section, section.address, original_extent)?;
        regions.insert(0, (0, mode));
    }
    for index in 0..regions.len() {
        let start = regions[index].0;
        let end = regions
            .get(index + 1)
            .map(|(offset, _)| *offset)
            .unwrap_or(bytes.len());
        let padding =
            arm_padding_bytes(end - start, regions[index].1, "ARM original-extent region")?;
        bytes[start..end].copy_from_slice(&padding);
    }
    Ok(())
}

/// ARMv7 trampoline builder. Functions in ARM-mode (symbol
/// address low-bit clear) get an ARM `B` (4 bytes, ±32 MiB
/// range, encoding `0xea000000 | imm24`). Functions in
/// Thumb-mode (low-bit set) get a Thumb-2 32-bit `B.W` (4
/// bytes encoded as two halfwords, ±16 MiB range,
/// encoding-T4).
fn build_original_extent_stub_arm(
    section: &Section,
    original_extent: u64,
    new_seg_vaddr: u64,
    container: &Container,
) -> Result<Vec<u8>, ContainerWriteError> {
    let mut bytes = vec![0u8; original_extent as usize];
    fill_arm_original_extent(&mut bytes, section, original_extent, container)?;

    for symbol in &container.symbols {
        use crate::container::SymbolKind;
        if symbol.kind != SymbolKind::Function {
            continue;
        }
        if symbol.section != Some(section.id) {
            continue;
        }
        // Strip the Thumb low-bit before range checks.
        let entry_addr = symbol.address & !1u64;
        let is_thumb = symbol.address & 1 == 1;
        if entry_addr < section.address || entry_addr >= section.address + original_extent {
            continue;
        }
        let symbol_offset = entry_addr - section.address;
        let trampoline_address = section.address + symbol_offset;
        let target_address = new_seg_vaddr.checked_add(symbol_offset).ok_or_else(|| {
            ContainerWriteError::ObjectWrite("trampoline target address overflows".into())
        })?;

        let displacement_bytes = i128::from(target_address) - i128::from(trampoline_address);
        let dst = symbol_offset as usize;

        if is_thumb {
            // Thumb-2 B.W (encoding T4): 32-bit branch with
            // ±16 MiB reach. PC reads as `instr_addr + 4`.
            let off = displacement_bytes - 4;
            if off % 2 != 0 {
                return Err(ContainerWriteError::ObjectWrite(format!(
                    "Thumb trampoline target {target_address:#x} for {} not 2-aligned",
                    symbol.name,
                )));
            }
            if !(-(1i128 << 24)..(1i128 << 24)).contains(&off) {
                return Err(ContainerWriteError::ObjectWrite(format!(
                    "Thumb trampoline displacement for {} ({} bytes) exceeds B.W range",
                    symbol.name, off,
                )));
            }
            // Encoding T4 of B (unconditional Thumb-2):
            //   hw1 = 11110 S imm10
            //   hw2 = 10 J1 1 J2 imm11
            //   I1 = NOT(J1 XOR S), I2 = NOT(J2 XOR S)
            //   offset = sign_ext(S:I1:I2:imm10:imm11:0)
            let off_u = off as u32 & 0x01ff_fffe; // mask to 25 bits incl bit 0
            let imm11 = (off_u >> 1) & 0x7ff;
            let imm10 = (off_u >> 12) & 0x3ff;
            let s = ((off >> 24) & 0x1) as u32;
            let i1 = ((off >> 23) & 0x1) as u32;
            let i2 = ((off >> 22) & 0x1) as u32;
            let j1 = (!i1 ^ s) & 0x1;
            let j2 = (!i2 ^ s) & 0x1;
            let hw1: u16 = (0xf000 | (s << 10) | imm10) as u16;
            let hw2: u16 = (0x9000 | (j1 << 13) | (j2 << 11) | imm11) as u16;
            if dst + 4 > bytes.len() {
                return Err(ContainerWriteError::ObjectWrite(format!(
                    "function {} at offset {dst:#x} doesn't fit in original extent {original_extent}",
                    symbol.name,
                )));
            }
            bytes[dst..dst + 2].copy_from_slice(&hw1.to_le_bytes());
            bytes[dst + 2..dst + 4].copy_from_slice(&hw2.to_le_bytes());
        } else {
            // ARM-mode B (24-bit imm × 4, ±32 MiB). PC reads
            // as `instr_addr + 8`.
            if displacement_bytes % 4 != 0 {
                return Err(ContainerWriteError::ObjectWrite(format!(
                    "ARM trampoline target {target_address:#x} for {} not 4-aligned",
                    symbol.name,
                )));
            }
            let imm24 = (displacement_bytes - 8) / 4;
            if !(-(1i128 << 23)..(1i128 << 23)).contains(&imm24) {
                return Err(ContainerWriteError::ObjectWrite(format!(
                    "ARM trampoline displacement for {} ({} words) exceeds B imm24 range",
                    symbol.name, imm24,
                )));
            }
            let word: u32 = 0xea00_0000 | ((imm24 as u32) & 0x00ff_ffff);
            if dst + 4 > bytes.len() {
                return Err(ContainerWriteError::ObjectWrite(format!(
                    "function {} at offset {dst:#x} doesn't fit in original extent {original_extent}",
                    symbol.name,
                )));
            }
            bytes[dst..dst + 4].copy_from_slice(&word.to_le_bytes());
        }
    }

    Ok(bytes)
}

fn align_up_checked(value: u64, align: u64) -> Option<u64> {
    let remainder = value % align;
    if remainder == 0 {
        Some(value)
    } else {
        value.checked_add(align - remainder)
    }
}

pub(crate) fn append_align_up(image: &ElfImage, value: u64) -> Result<u64, ContainerWriteError> {
    let page_align = append_page_align(image)?;
    align_up_checked(value, page_align).ok_or_else(|| {
        ContainerWriteError::ObjectWrite(format!(
            "appended ELF address overflow while aligning {value:#x} to {page_align:#x}"
        ))
    })
}

pub(crate) fn validate_append_file_range(
    container: &Container,
    start: u64,
    len: u64,
) -> Result<(), ContainerWriteError> {
    let end = start.checked_add(len).ok_or_else(|| {
        ContainerWriteError::ObjectWrite(format!(
            "appended ELF file range at {start:#x} with length {len:#x} overflows"
        ))
    })?;
    let is_64 = matches!(
        container.architecture,
        Architecture::Aarch64 | Architecture::X86_64
    );
    if !is_64 && (start > u64::from(u32::MAX) || end > u64::from(u32::MAX) + 1) {
        return Err(ContainerWriteError::ObjectWrite(format!(
            "appended ELF32 file range {start:#x}..{end:#x} exceeds the 4 GiB file space"
        )));
    }
    Ok(())
}

pub(crate) fn validate_append_range(
    container: &Container,
    start: u64,
    len: u64,
) -> Result<(), ContainerWriteError> {
    let end = start.checked_add(len).ok_or_else(|| {
        ContainerWriteError::ObjectWrite(format!(
            "appended ELF range at {start:#x} with length {len:#x} overflows"
        ))
    })?;
    let is_64 = matches!(
        container.architecture,
        Architecture::Aarch64 | Architecture::X86_64
    );
    if !is_64 && (start > u64::from(u32::MAX) || end > u64::from(u32::MAX) + 1) {
        return Err(ContainerWriteError::ObjectWrite(format!(
            "appended ELF32 range {start:#x}..{end:#x} exceeds the 4 GiB address space"
        )));
    }
    Ok(())
}

fn default_sh_flags_for_kind(kind: SectionKind) -> u64 {
    use object::elf::*;
    match kind {
        SectionKind::Text => u64::from(SHF_ALLOC | SHF_EXECINSTR),
        SectionKind::Data => u64::from(SHF_ALLOC | SHF_WRITE),
        SectionKind::Rodata => u64::from(SHF_ALLOC),
        SectionKind::Bss => u64::from(SHF_ALLOC | SHF_WRITE),
        SectionKind::Debug => 0,
        SectionKind::Other => 0,
    }
}

/// True for sections that need NOP padding (rather than zeros) when
/// the rewrite shrinks them inside their original file extent.
/// Falling-through code on a SHF_EXECINSTR section needs valid
/// instructions in the trailing space; everything else is fine
/// with zeros.
fn section_is_executable(section: &Section) -> bool {
    use object::elf::SHF_EXECINSTR;
    match section.flags {
        Some(crate::container::SectionFlags::Elf { sh_flags }) => {
            sh_flags & u64::from(SHF_EXECINSTR) != 0
        }
        // Fall back to neutral kind. SectionKind::Text always
        // implies executable; everything else doesn't.
        None => matches!(section.kind, SectionKind::Text),
    }
}

/// Write instruction-appropriate padding for a shrunk executable
/// section. ARMv7 uses mapping symbols or a proven single function
/// mode; other architectures retain their existing fixed patterns.
fn emit_nop_padding(
    writer: &mut Writer<'_>,
    count: usize,
    container: &Container,
    section: &Section,
    address: u64,
    extent: u64,
) -> Result<(), ContainerWriteError> {
    let padding = if container.architecture == Architecture::Arm {
        let mode = arm_padding_mode_at(container, section, address, extent)?;
        arm_padding_bytes(count, mode, "ARM trailing padding")?
    } else {
        let pattern: &[u8] = match container.architecture {
            // AArch64 NOP: 0xd503201f little-endian.
            Architecture::Aarch64 => &[0x1f, 0x20, 0x03, 0xd5],
            // x86 NOP is the single byte 0x90; the fill loop repeats it.
            Architecture::X86_64 | Architecture::X86 => &[0x90],
            Architecture::Other => &[0; 4],
            Architecture::Arm => unreachable!("handled above"),
        };
        let mut padding = Vec::with_capacity(count);
        while padding.len() < count {
            padding.extend_from_slice(pattern);
        }
        padding.truncate(count);
        padding
    };
    writer.write(&padding);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::container::{BinaryFormat, Symbol, SymbolBinding, SymbolId, SymbolKind};

    #[test]
    fn append_alignment_normalizes_page_sizes_and_rejects_unsupported_values() {
        for (input, expected) in [
            (0, 0x1000),
            (1, 0x1000),
            (0x800, 0x1000),
            (0x1000, 0x1000),
            (0x4000, 0x4000),
            (0x10000, 0x10000),
        ] {
            assert_eq!(
                normalize_append_page_align(input).expect("supported alignment"),
                expected,
                "{input:#x}"
            );
        }
        for input in [0x3000, 0x20000, u64::MAX] {
            assert!(
                normalize_append_page_align(input).is_err(),
                "{input:#x} must be rejected"
            );
        }
    }

    #[test]
    fn append_alignment_uses_the_strictest_input_load() {
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/elf-armv7-android-arm-init.so");
        let bytes = std::fs::read(path).expect("read ARMv7 alignment fixture");
        let mut container = Container::from_bytes(&bytes).expect("parse ARMv7 fixture");
        let image = container.elf_image.as_mut().expect("ELF image");
        assert_eq!(append_page_align(image).expect("4 KiB alignment"), 0x1000);
        assert!(append_align_up(image, u64::MAX).is_err());

        let mut loads = image
            .program_headers
            .iter_mut()
            .filter(|header| header.p_type == elf::PT_LOAD);
        loads.next().expect("first PT_LOAD").p_align = 0x4000;
        for header in loads {
            header.p_align = 0x1000;
        }
        assert_eq!(append_page_align(image).expect("16 KiB alignment"), 0x4000);

        image
            .program_headers
            .iter_mut()
            .filter(|header| header.p_type == elf::PT_LOAD)
            .nth(1)
            .expect("second PT_LOAD")
            .p_align = 0x3000;
        assert!(
            append_page_align(image).is_err(),
            "an invalid lower alignment must not be hidden by a valid maximum"
        );
    }

    #[test]
    fn append_range_enforces_the_elf32_address_space() {
        let container = arm_container(Vec::new());
        assert!(validate_append_range(&container, u64::from(u32::MAX), 1).is_ok());
        assert!(validate_append_range(&container, u64::from(u32::MAX), 2).is_err());
        assert!(validate_append_range(&container, u64::from(u32::MAX) + 1, 0).is_err());
        assert!(validate_append_range(&container, u64::MAX, 2).is_err());
        assert!(validate_append_file_range(&container, u64::from(u32::MAX), 1).is_ok());
        assert!(validate_append_file_range(&container, u64::from(u32::MAX), 2).is_err());
        assert!(validate_append_file_range(&container, u64::from(u32::MAX) + 1, 0).is_err());

        let mut container64 = container;
        container64.architecture = Architecture::Aarch64;
        assert!(validate_append_range(&container64, u64::from(u32::MAX) + 1, 0x1000).is_ok());
        assert!(validate_append_file_range(&container64, u64::from(u32::MAX) + 1, 0x1000).is_ok());
    }

    #[test]
    fn code_data_split_rejects_misaligned_code_prefixes() {
        let mut appended = AppendedSegment::new(0x1000, vec![0; 0x1004]);
        appended.code_len = 4;
        assert!(compute_code_data_split(&appended, 0x1000).is_err());
        appended.code_len = 0x1000;
        assert_eq!(
            compute_code_data_split(&appended, 0x1000)
                .expect("aligned split")
                .code_split,
            0x1000
        );
        appended.code_len = 0x1008;
        assert!(compute_code_data_split(&appended, 0x1000).is_err());
    }

    fn arm_container(symbols: Vec<Symbol>) -> Container {
        Container {
            format: BinaryFormat::Elf,
            architecture: Architecture::Arm,
            kind: ContainerKind::SharedObject,
            sections: vec![Section {
                id: SectionId(0),
                name: ".text".to_string(),
                address: 0x1000,
                size: 16,
                bytes: vec![0; 16],
                kind: SectionKind::Text,
                align: 4,
                flags: None,
                raw_sh_type: None,
            }],
            symbols,
            relocations: Vec::new(),
            file_flags: None,
            elf_image: None,
            macho_image: None,
            pe_image: None,
            dwarf: None,
        }
    }

    fn arm_symbol(id: usize, name: &str, address: u64, kind: SymbolKind) -> Symbol {
        Symbol {
            id: SymbolId(id),
            name: name.to_string(),
            address,
            size: 4,
            kind,
            binding: SymbolBinding::Global,
            section: Some(SectionId(0)),
            is_undefined: false,
            flags: None,
        }
    }

    #[test]
    fn arm_original_extent_padding_uses_arm_nops_for_uniform_arm_section() {
        let container = arm_container(vec![arm_symbol(
            0,
            "arm_function",
            0x1000,
            SymbolKind::Function,
        )]);
        let bytes = build_original_extent_stub_arm(&container.sections[0], 16, 0x2000, &container)
            .expect("uniform A32 padding");

        for chunk in bytes[4..].as_chunks::<4>().0 {
            assert_eq!(chunk, &ARM_NOP_PADDING);
        }
    }

    #[test]
    fn arm_original_extent_padding_honours_mapping_symbols() {
        let container = arm_container(vec![
            arm_symbol(0, "$a", 0x1000, SymbolKind::Unknown),
            arm_symbol(1, "$t", 0x1008, SymbolKind::Unknown),
            arm_symbol(2, "$d", 0x100c, SymbolKind::Unknown),
        ]);
        let bytes = build_original_extent_stub_arm(&container.sections[0], 16, 0x2000, &container)
            .expect("mapping-symbol padding");

        assert_eq!(&bytes[0..8], ARM_NOP_PADDING.repeat(2));
        assert_eq!(&bytes[8..12], THUMB_NOP_PADDING.repeat(2));
        assert_eq!(&bytes[12..16], &[0, 0, 0, 0]);
    }

    #[test]
    fn trampoline_displacements_reject_extreme_addresses_without_wrapping() {
        let container = arm_container(vec![arm_symbol(
            0,
            "arm_function",
            0x1000,
            SymbolKind::Function,
        )]);
        let far_above_i64 = 0x8000_0000_0000_1000;
        assert!(build_original_extent_stub_x86(
            &container.sections[0],
            16,
            far_above_i64,
            &container
        )
        .is_err());
        assert!(build_original_extent_stub_aarch64(
            &container.sections[0],
            16,
            far_above_i64,
            &container
        )
        .is_err());
        assert!(build_original_extent_stub_arm(
            &container.sections[0],
            16,
            far_above_i64,
            &container
        )
        .is_err());
    }

    #[test]
    fn arm_original_extent_padding_rejects_unproven_mixed_modes() {
        let container = arm_container(vec![
            arm_symbol(0, "arm_function", 0x1000, SymbolKind::Function),
            arm_symbol(1, "thumb_function", 0x1009, SymbolKind::Function),
        ]);
        let err = build_original_extent_stub_arm(&container.sections[0], 16, 0x2000, &container)
            .expect_err("mixed modes without mapping symbols must not be guessed");
        assert!(
            err.to_string().contains("mapping symbols"),
            "unexpected error: {err}"
        );
    }
}
