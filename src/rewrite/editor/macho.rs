//! Mach-O specifics: chained fixups, raw byte staging, segment padding and growing `__TEXT`.

use super::*;

impl BinaryState {
    /// Stage a freshly-serialised `LC_DYLD_CHAINED_FIXUPS`
    /// blob to be written into the output at commit time.
    ///
    /// The new blob is placed at the existing load command's
    /// `dataoff`, overwriting the original. The blob must fit
    /// in the existing data range — i.e. `blob.len() <=
    /// LC_DYLD_CHAINED_FIXUPS.datasize`. Smaller blobs are
    /// fine: the tail is zero-padded by the serialiser.
    /// Larger blobs return
    /// [`TextEditorError::ChainedFixupsBlobTooLarge`].
    ///
    /// The companion in-segment chain entries (the on-disk
    /// pointer slots themselves) must be rewritten separately
    /// by the caller via
    /// [`crate::container::ChainedFixups::encode_into_segments`],
    /// applied as section-byte overrides on the segments whose
    /// fixup slots changed. The blob and the slots have to
    /// match for dyld to accept the binary.
    ///
    /// Mach-O only — ELF doesn't have chained fixups.
    pub fn commit_chained_fixups(
        &mut self,
        blob: &[u8],
    ) -> Result<(), TextEditorError> {
        let image = self
            .container
            .macho_image
            .as_ref()
            .ok_or(TextEditorError::NoChainedFixupsCommand)?;
        let cf = image
            .layout
            .chained_fixups
            .ok_or(TextEditorError::NoChainedFixupsCommand)?;
        if blob.len() as u64 > cf.datasize {
            return Err(TextEditorError::ChainedFixupsBlobTooLarge {
                new_size: blob.len() as u64,
                capacity: cf.datasize,
            });
        }
        // Pad with zeros up to the original datasize so the
        // unused tail bytes don't carry stale chain data.
        let mut padded = blob.to_vec();
        padded.resize(cf.datasize as usize, 0);
        self.macho_raw_byte_overrides.push((cf.dataoff, padded));
        Ok(())
    }

    /// Stage a verbatim byte override at an absolute file
    /// offset in the Mach-O output. Lower-level than
    /// [`Self::commit_chained_fixups`]; the caller is
    /// responsible for ensuring the bytes are well-formed and
    /// fit at the offset. Used to splice rewritten on-disk
    /// pointer slots (the chain entries themselves) into the
    /// segment bytes after editing a `ChainedFixups`.
    pub fn stage_macho_raw_bytes(&mut self, file_offset: u64, bytes: Vec<u8>) {
        self.macho_raw_byte_overrides.push((file_offset, bytes));
    }

    /// Commit a modified [`crate::container::ChainedFixups`]
    /// in one call: serialises the blob, stages it via
    /// [`Self::commit_chained_fixups`], and *also* stages
    /// every rewritten on-disk pointer slot at its file
    /// offset via [`Self::stage_macho_raw_bytes`]. The two
    /// pieces (chain starts in the blob, chain entries in the
    /// segment bytes) must match for dyld to accept the
    /// image; this method keeps them coherent.
    ///
    /// Use this in preference to manually calling
    /// `cf.serialize()` + `commit_chained_fixups()` +
    /// `cf.encode_into_segments()` — the manual sequence is
    /// what this method runs internally.
    ///
    /// Mach-O only.
    pub fn commit_chained_fixups_full(
        &mut self,
        cf: &crate::container::ChainedFixups,
    ) -> Result<(), TextEditorError> {
        let image = self
            .container
            .macho_image
            .as_ref()
            .ok_or(TextEditorError::NoChainedFixupsCommand)?;
        let segments = image.layout.segments.clone();
        // 1. Re-encode chain slots.
        let slot_bytes = cf
            .slot_bytes(&segments)
            .map_err(|e| TextEditorError::ContainerWrite(e.into()))?;
        // 2. Serialise the blob.
        let ser = cf
            .serialize(&segments)
            .map_err(|e| TextEditorError::ContainerWrite(e.into()))?;
        // 3. Stage the blob (size-check happens inside).
        self.commit_chained_fixups(&ser.bytes)?;
        // 4. Stage every slot byte range. Each slot is 8
        //    bytes; the writer's raw-byte overrides happily
        //    handle thousands of small entries.
        for (file_off, raw) in slot_bytes {
            self.stage_macho_raw_bytes(file_off, raw.to_vec());
        }
        Ok(())
    }

    /// Append `payload` to the trailing padding of a Mach-O
    /// segment, returning the vaddr where the bytes will land.
    /// The bytes are staged via [`Self::stage_macho_raw_bytes`]
    /// and committed on the next `commit_to_bytes*` call.
    ///
    /// Useful for adding small payloads (e.g. new entries to
    /// `__objc_classname` / `__objc_methname` when renaming to
    /// a longer string) without growing the segment or adding
    /// a fresh `LC_SEGMENT_64`. The caller is responsible for
    /// updating any references to point at the returned vaddr
    /// — this method only reserves the bytes.
    ///
    /// Returns
    /// [`TextEditorError::ChainedFixupsBlobTooLarge`]-style
    /// error if no padding region in `segname` can hold
    /// `payload.len()` bytes; the caller should fall back to
    /// the appended-segment writer path (via existing
    /// machinery like `add_function`) for larger payloads.
    ///
    /// Mach-O only.
    pub fn append_macho_segment_padding(
        &mut self,
        segname: &str,
        payload: &[u8],
    ) -> Result<u64, TextEditorError> {
        let image = self
            .container
            .macho_image
            .as_ref()
            .ok_or(TextEditorError::AppendMissingElfImage)?;
        let regions = image.layout.segment_free_regions(segname);
        // Best-fit: smallest region that holds the payload.
        let region = regions
            .iter()
            .filter(|r| r.size >= payload.len() as u64)
            .min_by_key(|r| r.size)
            .ok_or_else(|| TextEditorError::ChainedFixupsBlobTooLarge {
                new_size: payload.len() as u64,
                capacity: regions.iter().map(|r| r.size).max().unwrap_or(0),
            })?;
        let vaddr = region.vaddr;
        let file_offset = region.file_offset;
        self.macho_raw_byte_overrides
            .push((file_offset, payload.to_vec()));
        Ok(vaddr)
    }

    /// Build a grown Mach-O under the uniform-shift model *with* the
    /// load-critical chained-fixup `+delta` fixup applied.
    ///
    /// Inserts `delta` pages at `growth_point` (the first `__TEXT`
    /// section offset), places `appended_bytes` at
    /// `appended_file_offset` in the new gap, and — because the whole
    /// image past the insert moves by `delta` — reads the chained
    /// fixups, shifts every slot location and rebase target by `delta`,
    /// and splices the re-encoded slots (into `__DATA*`) and blob (into
    /// `__LINKEDIT`) at their shifted offsets. All PC-relative code is
    /// preserved by the geometry, so no instruction re-encode is needed.
    ///
    /// The result is structurally coherent *and* fixup-correct. Its
    /// runtime proof is the `macho_runtime` harness. Export-trie /
    /// symbol-value `+delta` (tooling correctness, not load-blocking)
    /// are follow-ups.
    pub(crate) fn build_grown_macho(
        &self,
        growth_point: u64,
        delta: u64,
        appended_file_offset: u64,
        appended_bytes: &[u8],
        section_overrides: &[(usize, Vec<u8>)],
        sign: bool,
    ) -> Result<Vec<u8>, TextEditorError> {
        use crate::container::macho_writer::{write_with_text_growth_opts, MachOWriteOptions};
        let image = self
            .container
            .macho_image
            .as_ref()
            .ok_or(TextEditorError::AppendMissingElfImage)?;

        // Segment list as it will look post-grow: segments at/after the
        // insert move by `delta`; the straddling __TEXT keeps its base
        // and grows. Used to re-encode the fixups at their new offsets.
        let mut shifted = image.layout.segments.clone();
        for s in &mut shifted {
            if s.fileoff >= growth_point {
                s.vmaddr += delta;
                s.fileoff += delta;
            } else if s.fileoff + s.filesize > growth_point {
                s.vmsize += delta;
                s.filesize += delta;
            }
        }

        let mut raw_overrides: Vec<(u64, Vec<u8>)> = Vec::new();
        let mut chained_fixups_blob: Option<(u64, u64, Vec<u8>)> = None;

        // The load-critical fixup: shift every chained-fixup slot + rebase
        // target by `delta` and re-emit blob + slots at shifted offsets.
        // A minimal dylib can declare LC_DYLD_CHAINED_FIXUPS yet carry no
        // chains (no rebases/binds) — `read` reports that as `Truncated`;
        // there's nothing to shift, so skip it. Other read errors are real.
        if let Some(cfhdr) = image.layout.chained_fixups {
            match crate::container::ChainedFixups::read(image) {
                Ok(mut cf) => {
                    if cf.segments.iter().any(|s| !s.fixups.is_empty()) {
                        cf.shift_by(delta);
                        let slots = cf
                            .slot_bytes(&shifted)
                            .map_err(|e| TextEditorError::ContainerWrite(e.into()))?;
                        for (file_off, word) in slots {
                            raw_overrides.push((file_off, word.to_vec()));
                        }
                        let ser = cf
                            .serialize(&shifted)
                            .map_err(|e| TextEditorError::ContainerWrite(e.into()))?;
                        // The +delta re-encode can outgrow the original slot; let
                        // the writer place it in-slot or relocate it into a grown
                        // __LINKEDIT (parallel to the export trie).
                        chained_fixups_blob = Some((cfhdr.dataoff, cfhdr.datasize, ser.bytes));
                    }
                }
                Err(crate::container::chained_fixups::ChainedFixupsError::Truncated(_)) => {
                    // No parseable chains — nothing to shift.
                }
                Err(e) => return Err(TextEditorError::ContainerWrite(e.into())),
            }
        }

        // The exports-critical `+delta` fixup (and its relocation when the trie
        // outgrows its slot) is handled inside `write_with_text_growth_opts`,
        // which owns the file-tail geometry the relocation needs.

        let opts = MachOWriteOptions {
            sign,
            raw_byte_overrides: raw_overrides,
            chained_fixups_blob,
        };
        write_with_text_growth_opts(
            &self.container,
            growth_point,
            delta,
            appended_file_offset,
            appended_bytes,
            section_overrides,
            &opts,
        )
        .map_err(TextEditorError::ContainerWrite)
    }
}
