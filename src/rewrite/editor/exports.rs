//! Exporting appended functions (ELF dynsym / Mach-O export trie).

use super::*;

impl BinaryState {
    /// Append a new function to the binary *and* expose it as a
    /// dynamic export.
    ///
    /// Same shape as [`Self::add_function`], plus: the symbol is
    /// promoted to the dynamic symbol table at commit time. After
    /// linking, callers using `dlopen` + `dlsym(handle, name)`
    /// (or another library linking against the rewritten one)
    /// will resolve the new function by name.
    ///
    /// Promotion involves rebuilding `.dynsym`, `.dynstr`,
    /// `.gnu.version`, and `.gnu.hash` and pointing the
    /// `.dynamic` `DT_SYMTAB`/`DT_STRTAB`/`DT_GNU_HASH`/`DT_VERSYM`
    /// tags at fresh copies placed in the appended segment. The
    /// original copies stay in the file but become orphaned (the
    /// loader follows the `.dynamic` tags, so they're inert).
    ///
    /// ## Limits
    ///
    /// - The new export is unversioned (versym = 1, the
    ///   generic-base version). Versioned exports
    ///   (`.gnu.version_d`-tracked) aren't yet supported.
    /// - The export's binding is `STB_GLOBAL` and visibility is
    ///   `STV_DEFAULT`. No way yet to mark it `STV_HIDDEN` or
    ///   `STV_PROTECTED`.
    /// - The regenerated `.gnu.hash` uses `nbuckets = 1` (every
    ///   hashable dynsym entry chains in one bucket). Lookup
    ///   stays fast for small export sets; large export counts
    ///   may want a higher bucket count, which would require
    ///   sorting dynsym by hash bucket and remapping indices in
    ///   `.rela.plt` / `.rela.dyn` / `.gnu.version` — out of
    ///   scope today.
    pub fn add_function_exported<I: Isa>(
        &mut self,
        name: &str,
        instructions: Vec<RewriteInstruction<I>>,
    ) -> Result<SymbolId, TextEditorError> {
        self.check_isa::<I>("add_function_exported")?;
        // Strict mode: `add_function_exported` always needs
        // the `__APPENDED`-segment writer (rebuild export
        // trie + symtab + shift __LINKEDIT). Reject up front
        // when the caller has promised no new segments.
        if self.no_new_segments
            && matches!(self.container.format, crate::container::BinaryFormat::Macho)
        {
            return Err(TextEditorError::WouldCreateNewSegment {
                reason: format!(
                    "add_function_exported({name:?}) requires the \
                     __APPENDED-segment writer to rebuild the export \
                     trie and symtab — incompatible with \
                     prohibit_new_segments()"
                ),
            });
        }
        // Mach-O export plumbing rebuilds the symtab/trie
        // and shifts __LINKEDIT — that flow only fits the
        // `__APPENDED`-segment writer path, not the
        // intra-`__TEXT` placement strategy. Mark
        // `force_segment_placement` before laying out the
        // function so its bytes land at a vaddr the segment
        // writer can accept.
        self.force_segment_placement = true;
        let symbol_id = self.add_function(name, instructions)?;
        // The function symbol's vaddr/size were populated by
        // add_function. Capture them for the dynsym promotion.
        let symbol = self.container.symbol(symbol_id);
        let export = ExportedSymbol {
            symbol_id,
            name: name.to_string(),
            vaddr: symbol.address,
            size: symbol.size,
        };
        // appended is guaranteed Some at this point — add_function
        // initialises it on first call.
        self.appended
            .as_mut()
            .expect("add_function leaves appended state populated")
            .exports
            .push(export);
        Ok(symbol_id)
    }

    ///
    /// Multiple `add_initialiser` calls compose: a later hijack of the same (or
    /// another) `.init_array` slot reads the *effective* `.rela.dyn` (honouring
    /// earlier staged overrides), so its wrapper chain-tails to the previously
    /// installed wrapper instead of orphaning it.
    pub(super) fn effective_section_bytes(&self, idx: usize) -> &[u8] {
        self.section_overrides
            .iter()
            .rev()
            .find(|(i, _)| *i == idx)
            .map(|(_, b)| b.as_slice())
            .unwrap_or(&self.container.sections[idx].bytes)
    }

    /// Run the layout + emit + commit pipeline and return the
    /// rewritten container.
    ///
    /// The returned container can be serialized via
    /// [`Container::to_bytes`] to obtain a runnable byte stream
    /// — when no functions were appended via [`Self::add_function`].
    /// In the appended-function case, [`Self::commit`] returns a
    /// container whose `to_bytes` would *not* include the
    /// appended segment (the neutral container model has no slot
    /// for it). Callers who appended functions should use
    /// [`Self::commit_to_bytes`] instead, which drives the writer
    /// path that emits the new segment.
    ///
    /// On any failure (layout, emit, encoding) the editor's state
    /// is consumed and the error is returned; recovering and
    /// retrying requires constructing a fresh editor.
    /// Pack extended `.dynsym` / `.dynstr` / `.gnu.version` /
    /// `.gnu.hash` blobs into the appended segment after the
    /// existing bytes, and stage a section-bytes override for
    /// `.dynamic` so its DT_SYMTAB / DT_STRTAB / DT_STRSZ /
    /// DT_GNU_HASH / DT_VERSYM tags follow the new copies.
    /// Also handles library dependencies (`add_library_dependency`):
    /// each dep name is appended to `.dynstr` and a new
    /// `DT_NEEDED` tag is inserted into `.dynamic`.
    ///
    /// Either `exports` or `library_deps` may be empty; at
    /// least one must be non-empty when this is called (the
    /// caller gates on that).
    ///
    /// Returns the extended segment bytes. The original `.dynsym`
    /// etc. sections in the file stay in place but become
    /// orphaned — the dynamic linker follows the `.dynamic` tags
    /// (by virtual address) and never reads them again.
    pub(super) fn extend_segment_for_exports(
        segment_vaddr: u64,
        existing_segment_bytes: &[u8],
        exports: &[ExportedSymbol],
        library_deps: &[String],
        image: &crate::container::ElfImage,
        container: &Container,
        overrides: &mut std::collections::HashMap<usize, Vec<u8>>,
    ) -> Result<Vec<u8>, TextEditorError> {
        use crate::container::dynsym_extension as dx;
        use crate::container::gnu_hash;

        // Source blobs we need to extend. They're populated for
        // any ET_DYN input the reader handled.
        let source_dynsym = image
            .dynsym
            .as_ref()
            .ok_or(TextEditorError::AppendMissingElfImage)?;
        let source_dynstr = image
            .dynstr
            .as_ref()
            .ok_or(TextEditorError::AppendMissingElfImage)?;
        let source_versym = image
            .gnu_versym
            .as_ref()
            .ok_or(TextEditorError::AppendMissingElfImage)?;

        // Walk source dynsym; we'll append one entry per export.
        let mut dynsym_entries = dx::parse_dynsym(&source_dynsym.bytes)?;
        let mut dynstr_bytes = source_dynstr.bytes.clone();
        let mut versym_bytes = source_versym.bytes.clone();

        // The shndx for the appended segment's section. We don't
        // know its final section index until the writer emits;
        // for now use 0 (SHN_UNDEF). The dynamic linker resolves
        // exports by name + value, not by section index, so this
        // is fine. Tools that walk by shndx may show "?" but
        // dlopen/dlsym work.
        let appended_shndx: u16 = 0;

        for export in exports {
            // Append the name to .dynstr.
            let (name_offset, new_dynstr) = dx::append_dynstr(&dynstr_bytes, &export.name);
            dynstr_bytes = new_dynstr;

            // STB_GLOBAL << 4 | STT_FUNC = 0x12.
            let st_info = (object::elf::STB_GLOBAL << 4) | object::elf::STT_FUNC;
            // STV_DEFAULT visibility.
            let st_other = object::elf::STV_DEFAULT;

            dynsym_entries.push(dx::DynsymEntry {
                st_name: name_offset,
                st_info,
                st_other,
                st_shndx: appended_shndx,
                st_value: export.vaddr,
                st_size: export.size,
            });

            // versym: 1 = base version (unversioned but defined).
            versym_bytes = dx::append_gnu_versym(&versym_bytes, 1);
        }

        // Library dependencies: append each name to .dynstr;
        // collect the resulting offsets so we can insert one
        // DT_NEEDED tag per dep below.
        let mut dt_needed_offsets: Vec<u32> = Vec::with_capacity(library_deps.len());
        for dep in library_deps {
            let (name_offset, new_dynstr) = dx::append_dynstr(&dynstr_bytes, dep);
            dynstr_bytes = new_dynstr;
            dt_needed_offsets.push(name_offset);
        }

        // Pack the segment. The dynsym/gnu_hash/versym rebuild
        // is only needed when there are exports; for a deps-
        // only call we only repack .dynstr and update the
        // dynamic tags.
        let mut segment_bytes = existing_segment_bytes.to_vec();
        use object::elf::*;
        let mut tag_updates: Vec<(u64, u64)> = Vec::new();

        if !exports.is_empty() {
            // Rebuild .gnu.hash from the full extended dynsym.
            // symbol_base is the index of the first hashable
            // entry in the source dynsym (read it from the
            // existing .gnu.hash header).
            let source_gnu_hash = image
                .gnu_hash
                .as_ref()
                .ok_or(TextEditorError::AppendMissingElfImage)?;
            if source_gnu_hash.bytes.len() < 16 {
                return Err(TextEditorError::AppendMissingElfImage);
            }
            let symbol_base = u32::from_le_bytes(
                source_gnu_hash.bytes[4..8].try_into().unwrap(),
            );

            let hashable: Vec<gnu_hash::HashableSymbol<'_>> = dynsym_entries
                .iter()
                .enumerate()
                .skip(symbol_base as usize)
                .map(|(i, entry)| {
                    let name = name_at_offset(&dynstr_bytes, entry.st_name);
                    gnu_hash::HashableSymbol {
                        dynsym_index: i as u32,
                        name,
                    }
                })
                .collect();

            // nbuckets=1 keeps the layout invariant simple
            // regardless of where new exports land. bloom_size=1
            // (one 64-bit word) is fine for small export sets;
            // bloom_shift=6 matches what GNU emits for ELF64.
            let new_gnu_hash_bytes =
                gnu_hash::build_gnu_hash(&hashable, symbol_base, 1, 1, 6);
            let new_dynsym_bytes = dx::encode_dynsym(&dynsym_entries);

            // Order: existing segment content → dynsym →
            // dynstr → versym → gnu_hash.
            let dynsym_vaddr = pack(&mut segment_bytes, segment_vaddr, &new_dynsym_bytes, 8);
            let dynstr_vaddr = pack(&mut segment_bytes, segment_vaddr, &dynstr_bytes, 1);
            let versym_vaddr = pack(&mut segment_bytes, segment_vaddr, &versym_bytes, 2);
            let gnu_hash_vaddr =
                pack(&mut segment_bytes, segment_vaddr, &new_gnu_hash_bytes, 8);

            tag_updates.extend_from_slice(&[
                (DT_SYMTAB as u64, dynsym_vaddr),
                (DT_STRTAB as u64, dynstr_vaddr),
                (DT_STRSZ as u64, dynstr_bytes.len() as u64),
                (DT_GNU_HASH as u64, gnu_hash_vaddr),
                (DT_VERSYM as u64, versym_vaddr),
            ]);
        } else {
            // Deps-only path: only `.dynstr` got new bytes.
            let dynstr_vaddr = pack(&mut segment_bytes, segment_vaddr, &dynstr_bytes, 1);
            tag_updates.extend_from_slice(&[
                (DT_STRTAB as u64, dynstr_vaddr),
                (DT_STRSZ as u64, dynstr_bytes.len() as u64),
            ]);
        }

        let mut new_dynamic_entries = dx::update_dynamic_tags(&image.dynamic, &tag_updates);
        if !dt_needed_offsets.is_empty() {
            let additions: Vec<(u64, u64)> = dt_needed_offsets
                .iter()
                .map(|&off| (DT_NEEDED as u64, off as u64))
                .collect();
            // Use the growing variant: if the result doesn't
            // fit in the original `.dynamic` section's byte
            // length, the finalizer in `commit_to_bytes` will
            // relocate the section to the appended segment and
            // patch PT_DYNAMIC. Either way, the in-place
            // override stays valid for the relocation finalizer
            // to find.
            new_dynamic_entries = dx::insert_dynamic_tags_growing(
                &new_dynamic_entries,
                &additions,
            );
        }
        let new_dynamic_bytes = dx::encode_dynamic(&new_dynamic_entries, container.is_64());

        // Stage the .dynamic override. Find its section index in
        // the container.
        let dynamic_index = container
            .sections
            .iter()
            .position(|s| s.name == ".dynamic")
            .ok_or(TextEditorError::AppendMissingElfImage)?;
        overrides.insert(dynamic_index, new_dynamic_bytes);

        Ok(segment_bytes)
    }
}
