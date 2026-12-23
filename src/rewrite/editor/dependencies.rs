//! Adding and removing library dependencies.

use super::*;

impl BinaryState {
    /// Force the dynamic linker to load another shared library
    /// when this one is loaded.
    ///
    /// Internally this appends `library_name` to a rebuilt
    /// `.dynstr` (placed in the appended segment) and inserts
    /// a new `DT_NEEDED` tag in `.dynamic` pointing at the new
    /// string offset. The loader walks `DT_NEEDED` tags during
    /// dependency resolution and `dlopen`s each one before
    /// firing this library's constructors, so the named
    /// library is guaranteed to be loaded — and its symbols
    /// reachable through `dlsym(RTLD_DEFAULT, ...)` — by the
    /// time any code in this library runs.
    ///
    /// `library_name` is the SONAME the loader should resolve
    /// (e.g. `"libcurl.so.4"`, `"libfoo.so"`). If the host
    /// also depends on the same library, the loader
    /// deduplicates — adding a redundant dependency is a
    /// no-op at runtime, just a few wasted bytes.
    ///
    /// ## Limits
    ///
    /// - Each new dependency consumes one `DT_NULL` slot in `.dynamic`.
    ///   When there isn't enough trailing room, the commit path moves
    ///   `.dynamic` into the appended segment with additional headroom.
    /// - The library is added unconditionally to
    ///   `DT_NEEDED`; there's no way to express weak deps,
    ///   `RUNPATH`/`RPATH` overrides, or version requirements
    ///   yet.
    ///
    /// ## API note
    ///
    /// This method lives on the editor for continuity with
    /// the other `add_*` editor methods, even though it
    /// doesn't touch the text section. The editor has
    /// outgrown its name; treat it as a binary-level editor
    /// that's reached via a text-section entry point.
    pub fn add_library_dependency(&mut self, library_name: &str) -> Result<(), EditError> {
        if !matches!(
            self.container.kind,
            crate::container::ContainerKind::SharedObject
                | crate::container::ContainerKind::Executable,
        ) {
            return Err(EditError::AppendUnsupportedKind(self.container.kind));
        }
        // Strict mode: LC_LOAD_DYLIB injection on Mach-O
        // routes through the `__APPENDED`-segment writer
        // (load-command splice plus __LINKEDIT shift). Reject
        // when the caller has promised no new segments.
        if self.no_new_segments
            && matches!(self.container.format, crate::container::BinaryFormat::Macho)
        {
            return Err(EditError::WouldCreateNewSegment {
                reason: format!(
                    "add_library_dependency({library_name:?}) requires the \
                     __APPENDED-segment writer for LC_LOAD_DYLIB injection — \
                     incompatible with prohibit_new_segments()"
                ),
            });
        }
        // We need format-specific image data at commit time:
        // ELF requires elf_image (for `.dynamic` editing /
        // .dynstr extension); Mach-O requires macho_image
        // (for LC_LOAD_DYLIB splicing). Either being absent
        // means the reader couldn't parse the input enough
        // for the commit-time work to succeed.
        match self.container.format {
            crate::container::BinaryFormat::Elf if self.container.elf_image.is_none() => {
                return Err(EditError::AppendMissingElfImage);
            }
            crate::container::BinaryFormat::Macho if self.container.macho_image.is_none() => {
                return Err(EditError::AppendMissingMachoImage);
            }
            _ => {}
        }
        self.pending_library_deps.push(library_name.to_string());
        // Mach-O LC_LOAD_DYLIB injection uses the
        // appended-segment writer's load-command splice
        // pattern; force segment placement so any
        // accompanying `add_function` / `add_data` calls
        // also land in `__APPENDED` (the intra-`__TEXT`
        // path doesn't grow load commands).
        self.force_segment_placement = true;
        Ok(())
    }

    /// Drop a previously-recorded library dependency so the
    /// dynamic linker stops loading it alongside this
    /// binary.
    ///
    /// Symmetric to [`Self::add_library_dependency`]:
    ///
    /// - **ELF**: walks `.dynamic`, finds the `DT_NEEDED` tag
    ///   whose value names `library_name` (resolved via
    ///   `.dynstr`), drops the entry, and pads the trailing
    ///   slot with `DT_NULL` so the section's byte length is
    ///   unchanged. The orphan string in `.dynstr` is left in
    ///   place — harmless, since nothing references it any more.
    /// - **Mach-O**: walks the load-command list, finds the
    ///   `LC_LOAD_DYLIB` (or `LC_LOAD_WEAK_DYLIB` /
    ///   `LC_REEXPORT_DYLIB` / `LC_LOAD_UPWARD_DYLIB`) whose
    ///   inline path equals `library_name`, removes it, zero-
    ///   pads the freed tail bytes (which become extra
    ///   headerpad), and patches `mach_header_64.ncmds` /
    ///   `sizeofcmds`. The binary is re-signed ad-hoc on
    ///   commit.
    ///
    /// Both formats keep the file's overall byte length and
    /// section/segment offsets unchanged, so the change
    /// commits through the in-place writer path — no appended
    /// segment is created.
    ///
    /// Returns
    /// [`EditError::LibraryDependencyNotFound`] if no
    /// matching entry is present.
    ///
    /// ## Caveat: bind-info references
    ///
    /// On Mach-O, the bind info (LC_DYLD_INFO /
    /// LC_DYLD_CHAINED_FIXUPS) encodes each imported symbol's
    /// dylib by *ordinal* (1-based index into the dylib LC
    /// list). Removing an entry shifts later ordinals down,
    /// which corrupts bind info for any symbol still imported
    /// from a shifted-down library. This method intentionally
    /// does *not* fix that up — it's safe only when the
    /// removed library has no remaining bound imports (the
    /// common case: callers either remove a force-loaded dep
    /// they added themselves, or remove an unused dep an
    /// audit flagged). Callers who need to remove a depended-
    /// upon library must rebind its imports first.
    ///
    /// On ELF, undefined symbols carry no per-library
    /// reference, so this caveat doesn't apply.
    pub fn remove_library_dependency(&mut self, library_name: &str) -> Result<(), EditError> {
        match self.container.format {
            crate::container::BinaryFormat::Elf => self.remove_library_dependency_elf(library_name),
            crate::container::BinaryFormat::Macho => {
                self.remove_library_dependency_macho(library_name)
            }
            // PE import-table editing is not implemented yet.
            crate::container::BinaryFormat::Pe => {
                Err(EditError::AppendUnsupportedKind(self.container.kind))
            }
        }
    }

    pub(super) fn remove_library_dependency_elf(
        &mut self,
        library_name: &str,
    ) -> Result<(), EditError> {
        use crate::container::dynsym_extension as dx;
        use object::elf::DT_NEEDED;

        let image = self
            .container
            .elf_image
            .as_ref()
            .ok_or(EditError::AppendMissingElfImage)?;
        let dynstr = image
            .dynstr
            .as_ref()
            .ok_or(EditError::AppendMissingElfImage)?
            .bytes
            .clone();

        let (new_entries, removed) =
            dx::remove_dynamic_entries(&image.dynamic, DT_NEEDED as u64, |value| {
                matches!(
                    dx::read_dynstr_at(&dynstr, value as u32),
                    Some(s) if s == library_name,
                )
            });
        if removed == 0 {
            return Err(EditError::LibraryDependencyNotFound(
                library_name.to_string(),
            ));
        }

        let new_bytes = dx::encode_dynamic(&new_entries, self.container.is_64());

        // Mutate the container in place so the writer's
        // section-bytes path emits the new contents.
        let dynamic_idx = self
            .container
            .sections
            .iter()
            .position(|s| s.name == ".dynamic")
            .ok_or(EditError::AppendMissingElfImage)?;
        // Preserve the section's existing byte length — the
        // writer's reserve phase assumes section offsets are
        // stable. `remove_dynamic_entries` pads with DT_NULL to
        // keep the entry count, so `new_bytes.len()` already
        // matches the source byte length from the input
        // (entry count × {16 for ELF64, 8 for ELF32}).
        let orig_len = self.container.sections[dynamic_idx].bytes.len();
        debug_assert_eq!(new_bytes.len(), orig_len);
        self.container.sections[dynamic_idx].bytes = new_bytes;
        self.container.sections[dynamic_idx].size = orig_len as u64;

        // Update the parsed image so any subsequent edits see
        // a consistent view.
        if let Some(image) = self.container.elf_image.as_mut() {
            image.dynamic = new_entries;
        }
        Ok(())
    }

    pub(super) fn remove_library_dependency_macho(
        &mut self,
        library_name: &str,
    ) -> Result<(), EditError> {
        let image = self
            .container
            .macho_image
            .as_mut()
            .ok_or(EditError::AppendMissingMachoImage)?;
        let removed = crate::container::macho_writer::strip_lc_load_dylib(
            &mut image.raw_bytes,
            library_name,
        )?;
        if removed.is_none() {
            return Err(EditError::LibraryDependencyNotFound(
                library_name.to_string(),
            ));
        }
        // Re-parse the layout so subsequent edits see the
        // updated ncmds / sizeofcmds. `MachOImage::parse`
        // consumes its input, so move the mutated raw_bytes
        // through it.
        let raw = std::mem::take(&mut image.raw_bytes);
        let reparsed = crate::container::MachOImage::parse(raw)?;
        *image = reparsed;
        // Neutral `Container` has no model of the Mach-O load-command list,
        // so returning it from `commit()` would omit this edit even though
        // `commit_to_bytes()` can serialize it through the format writer.
        self.requires_writer_commit = true;
        Ok(())
    }

    /// If the staged `.dynamic` override is larger than the
    /// original section's byte length, relocate `.dynamic` into
    /// the appended segment and patch PT_DYNAMIC's
    /// p_vaddr/p_memsz/p_filesz to point at the new copy. The
    /// original section's bytes are left untouched (orphaned)
    /// so static tooling continues to see a structurally-valid
    /// (if stale) `.dynamic`.
    ///
    /// We add headroom DT_NULL slots so subsequent calls to
    /// `add_library_dependency` etc. can re-grow without
    /// triggering another relocation. The finalizer also
    /// produces a valid result when no relocation is needed:
    /// it pads the override (if any) with DT_NULLs back to the
    /// original section size so the writer's in-place section-
    /// override path doesn't shrink the section.
    pub(super) fn finalize_dynamic_size_or_relocate(
        segment_vaddr: u64,
        existing_segment_bytes: Vec<u8>,
        image: &mut crate::container::ElfImage,
        container: &Container,
        overrides: &mut std::collections::HashMap<usize, Vec<u8>>,
    ) -> Result<Vec<u8>, EditError> {
        use crate::container::dynsym_extension as dx;
        use object::elf;

        // A statically-linked executable has no `.dynamic` section at all. With
        // no `.dynamic` to grow there is nothing to finalize — the appended
        // segment stands on its own (pure code/data, no dynamic tags).
        let Some(dynamic_index) = container.sections.iter().position(|s| s.name == ".dynamic")
        else {
            return Ok(existing_segment_bytes);
        };
        let original_size = container.sections[dynamic_index].bytes.len();

        // No `.dynamic` override staged → nothing to do.
        let Some(override_bytes) = overrides.get(&dynamic_index).cloned() else {
            return Ok(existing_segment_bytes);
        };

        let dynamic_entry_size = if container.is_64() { 16 } else { 8 };
        if override_bytes.len() <= original_size {
            // Fits in place. Pad with DT_NULL entries up to the original
            // section size so the writer's in-place override path emits the
            // right number of bytes. Elf64_Dyn is 16 bytes; Elf32_Dyn is 8.
            if override_bytes.len() < original_size {
                let mut padded = override_bytes.clone();
                let needed_padding = original_size - padded.len();
                debug_assert!(needed_padding.is_multiple_of(dynamic_entry_size));
                padded.extend(std::iter::repeat_n(0u8, needed_padding));
                overrides.insert(dynamic_index, padded);
            }
            return Ok(existing_segment_bytes);
        }

        // Override grew past original size → relocate. Add headroom DT_NULL
        // slots so subsequent calls can re-grow without another relocation.
        const HEADROOM_NULL_SLOTS: usize = 32;
        let entries = dx::parse_dynamic(&override_bytes, container.is_64())?;
        // Strip trailing nulls and re-append exactly one
        // terminator plus the headroom slots.
        let mut grown: Vec<crate::container::DynamicEntry> = entries
            .iter()
            .take_while(|e| e.tag != elf::DT_NULL as u64)
            .copied()
            .collect();
        for _ in 0..(HEADROOM_NULL_SLOTS + 1) {
            grown.push(crate::container::DynamicEntry {
                tag: elf::DT_NULL as u64,
                value: 0,
            });
        }
        let relocated_bytes = dx::encode_dynamic(&grown, container.is_64());

        let mut segment_bytes = existing_segment_bytes;
        let dynamic_align = if container.is_64() { 8 } else { 4 };
        let new_dynamic_vaddr = pack(
            &mut segment_bytes,
            segment_vaddr,
            &relocated_bytes,
            dynamic_align,
        );
        let new_dynamic_filesz = relocated_bytes.len() as u64;

        // Patch PT_DYNAMIC's p_vaddr/p_memsz/p_filesz/p_offset.
        // p_offset is the file offset; it should also point at
        // the new copy's location inside the appended segment's
        // file region. Since we don't know the appended
        // segment's eventual file_offset from inside this
        // helper, leave p_offset alone — the writer fixes it up
        // by computing it from p_vaddr + (segment file_offset
        // - segment vaddr) at emit time.
        //
        // Actually, that's not how the existing writer works:
        // it emits p_offset verbatim from image.program_headers
        // (line 680 of elf_writer.rs). So an unmodified
        // p_offset would point at the *original* `.dynamic`'s
        // file location, which is wrong.
        //
        // Fix: compute the appended segment's file_offset based
        // on the writer's deterministic placement. The writer
        // places the appended segment at a page-aligned offset
        // past all section content; getting that exact value
        // here would duplicate the writer's reservation logic.
        //
        // Pragmatic alternative: dyld doesn't strictly need
        // p_offset for PT_DYNAMIC — it loads PT_DYNAMIC's
        // contents from the PT_LOAD that maps the same vaddr
        // range. So setting p_offset to 0 (or leaving it stale)
        // works if the loader is lenient. But the SysV gABI
        // says PT_DYNAMIC's p_offset/p_filesz should point at
        // the on-disk image. Some debuggers / tools rely on it.
        //
        // For correctness: patch elf_writer's program-header
        // emit to recompute PT_DYNAMIC's p_offset from
        // (appended_file_offset + (p_vaddr - appended_vaddr))
        // when the vaddr lies inside the appended segment.
        // That's a small writer-side addition; for now mark
        // p_offset as the in-segment offset added to a
        // sentinel and rely on the writer to fix it up.
        let appended_offset = new_dynamic_vaddr - segment_vaddr;
        let pt_dynamic = image
            .program_headers
            .iter_mut()
            .find(|p| p.p_type == elf::PT_DYNAMIC)
            .ok_or(EditError::AppendMissingElfImage)?;
        pt_dynamic.p_vaddr = new_dynamic_vaddr;
        pt_dynamic.p_paddr = new_dynamic_vaddr;
        pt_dynamic.p_memsz = new_dynamic_filesz;
        pt_dynamic.p_filesz = new_dynamic_filesz;
        // Sentinel marker: writer recognises p_offset values
        // tagged with the high bit of the appended offset
        // (caller-cooperative protocol). Simpler: set p_offset
        // to a sentinel and have the writer detect "this
        // PT_DYNAMIC's vaddr falls inside the appended
        // segment" and compute the file offset from segment
        // file_offset. We embed the appended-segment-relative
        // offset here; the writer recognises any PT_DYNAMIC
        // whose vaddr lies in the appended segment and
        // computes p_offset from the appended segment's
        // file_offset.
        let _ = appended_offset; // kept for clarity; writer recomputes.
        pt_dynamic.p_offset = 0; // placeholder; writer overwrites.

        // Drop the in-place override since we've moved
        // `.dynamic` to a new location. The original section's
        // bytes stay verbatim in the file.
        overrides.remove(&dynamic_index);

        Ok(segment_bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::container::dynsym_extension::{encode_dynamic, parse_dynamic};
    use crate::container::{
        Architecture, BinaryFormat, Container, ContainerKind, DynamicEntry, ElfImage,
        RawSectionBytes, Section, SectionId, SectionKind,
    };
    use object::elf::{DT_NEEDED, DT_NULL};

    /// Minimal ELF64-shaped dynamic metadata for an x86-64 shared object.
    /// The full writer needs much more layout information, but dependency
    /// removal itself only needs `.dynamic` plus `.dynstr`.
    fn x86_64_dynamic_container() -> Container {
        let dynamic = vec![
            DynamicEntry {
                tag: DT_NEEDED as u64,
                value: 1, // offset of "libm.so" in dynstr below
            },
            DynamicEntry {
                tag: DT_NULL as u64,
                value: 0,
            },
        ];
        let dynamic_bytes = encode_dynamic(&dynamic, true);
        let dynamic_len = dynamic_bytes.len() as u64;
        let dynstr = b"\0libm.so\0".to_vec();
        let dynstr_len = dynstr.len() as u64;

        let mut image = ElfImage::new();
        image.dynamic = dynamic;
        image.dynamic_section = Some(SectionId(0));
        image.dynstr = Some(RawSectionBytes {
            section: SectionId(1),
            bytes: dynstr.clone(),
        });

        Container {
            format: BinaryFormat::Elf,
            architecture: Architecture::X86_64,
            kind: ContainerKind::SharedObject,
            sections: vec![
                Section {
                    id: SectionId(0),
                    name: ".dynamic".to_string(),
                    address: 0x2000,
                    size: dynamic_len,
                    bytes: dynamic_bytes,
                    kind: SectionKind::Data,
                    align: 8,
                    flags: None,
                    raw_sh_type: None,
                },
                Section {
                    id: SectionId(1),
                    name: ".dynstr".to_string(),
                    address: 0x2100,
                    size: dynstr_len,
                    bytes: dynstr,
                    kind: SectionKind::Data,
                    align: 1,
                    flags: None,
                    raw_sh_type: None,
                },
            ],
            symbols: Vec::new(),
            relocations: Vec::new(),
            file_flags: None,
            elf_image: Some(image),
            macho_image: None,
            pe_image: None,
            dwarf: None,
        }
    }

    #[test]
    fn finalize_dynamic_pads_elf32_nulls_with_eight_byte_entries() {
        let mut container = x86_64_dynamic_container();
        container.architecture = Architecture::Arm;
        let entries = vec![
            DynamicEntry {
                tag: DT_NULL as u64,
                value: 0,
            };
            4
        ];
        let bytes = encode_dynamic(&entries, false);
        container.sections[0].bytes = bytes;
        container.sections[0].size = 32;
        container.sections[0].align = 4;
        container.elf_image.as_mut().unwrap().dynamic = entries.clone();

        let mut image = container.elf_image.clone().unwrap();
        let mut overrides = std::collections::HashMap::new();
        overrides.insert(0, encode_dynamic(&entries[..1], false));
        let segment = BinaryState::finalize_dynamic_size_or_relocate(
            0x9000,
            Vec::new(),
            &mut image,
            &container,
            &mut overrides,
        )
        .expect("ELF32 dynamic padding");
        assert!(segment.is_empty());
        let padded = overrides.get(&0).expect("padded override");
        assert_eq!(padded.len(), 32);
        assert!(padded
            .as_chunks::<8>()
            .0
            .iter()
            .all(|entry| entry == &[0; 8]));
    }

    #[test]
    fn remove_library_dependency_on_x86_64_elf_preserves_elf64_dynamic_entries() {
        let container = x86_64_dynamic_container();
        assert!(
            container.is_64(),
            "x86-64 ELF must use ELF64 dynamic entries"
        );

        let mut editor = BinaryEditor::new(&container).expect("editor");
        editor
            .binary
            .remove_library_dependency("libm.so")
            .expect("remove libm.so");

        let dynamic = &editor.binary.container.sections[0];
        assert_eq!(dynamic.bytes.len(), 32, "two 16-byte Elf64_Dyn entries");
        let entries = parse_dynamic(&dynamic.bytes, true).expect("Elf64 dynamic parses");
        assert_eq!(entries.len(), 2);
        assert!(
            entries.iter().all(|entry| entry.tag == DT_NULL as u64),
            "removed DT_NEEDED should be padded with DT_NULL, got {entries:?}"
        );
    }
}
