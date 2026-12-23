//! Where new code and data go: holes in existing code, reserved regions, growing `__TEXT`, and the appended-segment address.

use super::*;

/// Best-fit allocate `need` (rounded up to 4) bytes from `holes` (each
/// `(vaddr, size)`): pick the smallest hole that fits, return its start, shrink
/// it, and drop a remainder smaller than one instruction. `None` if none fit.
pub(super) fn take_hole(holes: &mut Vec<(u64, u64)>, need: u64) -> Option<u64> {
    let need = (need + 3) & !3;
    if need == 0 {
        return None;
    }
    let idx = holes
        .iter()
        .enumerate()
        .filter(|(_, &(_, size))| size >= need)
        .min_by_key(|(_, &(_, size))| size)
        .map(|(i, _)| i)?;
    let va = holes[idx].0;
    holes[idx].0 += need;
    holes[idx].1 -= need;
    if holes[idx].1 < 4 {
        holes.remove(idx);
    }
    Some(va)
}

/// Enough state to undo one [`reserve_hole`] without cloning the whole pool.
/// `removed` is `Some((idx, entry))` when the reservation consumed the hole
/// entirely (so it was removed); otherwise the hole was shrunk in place.
pub(super) struct HoleReservation {
    va: u64,
    need: u64,
    removed: Option<(usize, (u64, u64))>,
}

/// Best-fit-reserve `need` bytes from `holes`, returning the placement `va` and a
/// [`HoleReservation`] that [`release_hole`] can roll back — O(holes) once, not a
/// full clone per call. On success the pool is mutated exactly as [`take_hole`]
/// would; callers that succeed simply drop the reservation.
pub(super) fn reserve_hole(
    holes: &mut Vec<(u64, u64)>,
    need: u64,
) -> Option<(u64, HoleReservation)> {
    let need = (need + 3) & !3;
    if need == 0 {
        return None;
    }
    let idx = holes
        .iter()
        .enumerate()
        .filter(|(_, &(_, size))| size >= need)
        .min_by_key(|(_, &(_, size))| size)
        .map(|(i, _)| i)?;
    let va = holes[idx].0;
    let original = holes[idx];
    holes[idx].0 += need;
    holes[idx].1 -= need;
    let removed = if holes[idx].1 < 4 {
        let entry = original;
        holes.remove(idx);
        Some((idx, entry))
    } else {
        None
    };
    Some((va, HoleReservation { va, need, removed }))
}

/// Undo a [`reserve_hole`]: restore the consumed bytes so a failed placement
/// leaves the pool exactly as it was.
pub(super) fn release_hole(holes: &mut Vec<(u64, u64)>, r: HoleReservation) {
    if let Some((idx, entry)) = r.removed {
        // The hole was fully consumed and removed — reinsert it verbatim.
        holes.insert(idx.min(holes.len()), entry);
    } else {
        // The hole was shrunk in place — find it by its post-reserve start
        // (`va + need`) and grow it back.
        let start = r.va + r.need;
        if let Some(h) = holes.iter_mut().find(|h| h.0 == start) {
            h.0 = r.va;
            h.1 += r.need;
        }
    }
}

/// Where each block of a plan landed after [`BinaryEditor::place_plan_scattered`].
///
/// `block_vas[i]` is the scattered virtual address of block `i`; `block_offsets[i]`
/// is that block's offset in the original contiguous blob (a prefix sum of block
/// sizes). Together they map any byte offset `o` in the original blob to its
/// scattered address: find the block `b` with the greatest `block_offsets[b] <= o`,
/// then the address is `block_vas[b] + (o - block_offsets[b])`.
#[derive(Debug, Clone)]
pub struct ScatterPlacement {
    /// The placed function's symbol (at its first block).
    pub symbol: SymbolId,
    /// Address of each block.
    pub block_vas: Vec<u64>,
    /// Each block's offset in the contiguous layout.
    pub block_offsets: Vec<u64>,
}

impl BinaryEditor {
    /// Place raw `data` (e.g. a constant pool or encrypted blob) into a freed
    /// `.text` hole instead of appending: best-fit `data.len()` bytes from
    /// `holes` (each `(vaddr, size)`), overlay the bytes there, and define an
    /// Object symbol at that address. Returns the symbol, or `None` (the hole
    /// list unchanged) when nothing fits — the caller should append instead.
    /// ISA-agnostic (works on any lifted text section, including x86 patch mode).
    pub fn place_data_in_holes(
        &mut self,
        name: &str,
        data: &[u8],
        holes: &mut Vec<(u64, u64)>,
    ) -> Option<SymbolId> {
        let va = take_hole(holes, data.len() as u64)?;
        let text = self.text.as_mut()?;
        let section = text.section_id();
        text.overlay_bytes(va, data.to_vec());
        Some(
            self.binary
                .define_text_symbol(name, va, data.len() as u64, false, section),
        )
    }

    /// Place a position-independent code `plan` into a freed `.text` hole:
    /// best-fit it, emit at the hole's address, overlay the bytes, and define a
    /// Function symbol there. Returns `None` (holes unchanged) if it doesn't fit
    /// or would require a relocation (which an overlay can't carry) — the caller
    /// appends instead. Generic over the plan's [`Isa`]; the overlay routes
    /// through the lifted section regardless of ISA (x86 lands it as a byte-patch).
    pub fn place_plan_in_holes<I: RewriteBackend>(
        &mut self,
        name: &str,
        plan: &RewritePlan<I>,
        holes: &mut Vec<(u64, u64)>,
    ) -> Result<Option<SymbolId>, EditError> {
        // Size the blob from a layout alone (no base-0 emit): `lay_out_for_size`
        // tolerates out-of-range unconditional branches, so a `bl`/`b` to a distant
        // callee doesn't spuriously fail the sizing (that branch might well be in
        // range once the blob is placed in a hole near its target). `total_size` is
        // the byte count including any conditional-branch widening.
        let size = lay_out_for_size::<I>(plan, 0, Some(&self.binary.container))?.total_size;
        // Reserve a hole without disturbing the pool on failure. `take_hole` mutates
        // in place; to keep this O(1) per call (a clone would be O(holes) → O(n²)
        // across a whole-binary run), we record the reservation and only roll it
        // back on the rare fallback path.
        let Some((va, reservation)) = reserve_hole(holes, size) else {
            return Ok(None);
        };
        // Authoritative placement at the chosen hole VA: layout (range check) then
        // emit (encode + relocation check). If a branch is genuinely out of range
        // from here, or a reference can't be folded, fall back (`Ok(None)`) so the
        // caller tries scattered / appended placement rather than aborting.
        let layout = match lay_out::<I>(plan, va, Some(&self.binary.container)) {
            Ok(l) => l,
            Err(LayoutError::DisplacementTooLarge { .. }) | Err(LayoutError::DidNotConverge) => {
                release_hole(holes, reservation);
                return Ok(None);
            }
            Err(other) => {
                release_hole(holes, reservation);
                return Err(other.into());
            }
        };
        let output = match emit::<I>(plan, &layout, Some(&self.binary.container)) {
            Ok(o) if o.relocations.is_empty() => o,
            // Blob emits a relocation we can't place, OR an out-of-range branch/adrp
            // the layout's coarser check let through — fall back either way.
            Ok(_) | Err(EmitError::Encode(_)) => {
                release_hole(holes, reservation);
                return Ok(None);
            }
            Err(other) => {
                release_hole(holes, reservation);
                return Err(EditError::Emit(other));
            }
        };
        // The size was taken from a layout at base 0; laid out at `va`, a
        // conditional branch can need widening there and the blob grows. Never
        // overlay past the reservation: that would overwrite whatever follows
        // the hole (another placed body, or a relocated function's entry
        // trampoline).
        let emitted = output.bytes.len() as u64;
        if emitted > reservation.need {
            release_hole(holes, reservation);
            return Ok(None);
        }
        let text = self
            .text
            .as_mut()
            .ok_or_else(|| EditError::SectionNotFound("<no lifted .text>".into()))?;
        let section = text.section_id();
        text.overlay_bytes(va, output.bytes);
        Ok(Some(
            self.binary
                .define_text_symbol(name, va, emitted, true, section),
        ))
    }

    /// Place a position-independent AArch64 code `plan` SCATTERED across several
    /// freed `.text` holes: assign each basic block to its own best-fit hole,
    /// lay out at the fixed per-block addresses, emit, and overlay each block's
    /// bytes at its hole. The blocks stay correct because they are connected by
    /// the plan's own inter-block branches; this only works when every such
    /// branch lands in range (PC-relative `b`/`b.cond`) and the plan emits no
    /// relocations. Returns `None` (holes unchanged) if it cannot be placed this
    /// way — the caller should try a whole-hole placement or append instead.
    ///
    /// Requires every block to be non-empty (a branch to an empty block has no
    /// well-defined scattered address); plans with an empty block fall back.
    ///
    /// On success returns a [`ScatterPlacement`] describing where each block
    /// landed (its scattered VA plus its contiguous 0-based offset), so callers
    /// that need per-instruction addresses (e.g. a computed-goto dispatch table)
    /// can map a byte offset in the original blob to its scattered address.
    pub fn place_plan_scattered<I: RewriteBackend>(
        &mut self,
        name: &str,
        plan: &RewritePlan<I>,
        holes: &mut Vec<(u64, u64)>,
    ) -> Result<Option<ScatterPlacement>, EditError> {
        if plan.blocks.is_empty() {
            return Ok(None);
        }
        // Per-block byte size = sum of each op's source byte size. lay_out_scattered
        // forbids widening, so emitted block sizes match these exactly.
        let block_sizes: Vec<u64> = plan
            .blocks
            .iter()
            .map(|b| b.ops.iter().map(|op| op.layout_byte_size()).sum())
            .collect();
        if block_sizes.contains(&0) {
            return Ok(None);
        }
        // Tentatively allocate each block into a hole using a clone of the pool,
        // so a partial failure leaves the caller's holes untouched.
        let mut tentative = holes.clone();
        let mut addrs: Vec<u64> = Vec::with_capacity(block_sizes.len());
        for &sz in &block_sizes {
            match take_hole(&mut tentative, sz) {
                Some(va) => addrs.push(va),
                None => return Ok(None),
            }
        }
        let layout = match lay_out_scattered::<I>(plan, &addrs, Some(&self.binary.container)) {
            Ok(l) => l,
            Err(LayoutError::DisplacementTooLarge { .. }) | Err(LayoutError::DidNotConverge) => {
                return Ok(None);
            }
            Err(other) => return Err(other.into()),
        };
        let output = emit::<I>(plan, &layout, Some(&self.binary.container))?;
        if !output.relocations.is_empty() {
            return Ok(None);
        }
        let total: u64 = block_sizes.iter().sum();
        // Blocks are sliced out of the output by their source sizes, so the
        // output must be exactly that long (`lay_out_scattered` forbids
        // widening); anything else would misplace bytes.
        if output.bytes.len() as u64 != total {
            return Ok(None);
        }
        // Commit the hole allocation now that placement is guaranteed.
        *holes = tentative;
        let text = self
            .text
            .as_mut()
            .ok_or_else(|| EditError::SectionNotFound("<no lifted .text>".into()))?;
        let section = text.section_id();
        // emit() produces block bytes in block order, contiguous per block.
        let mut off = 0usize;
        let mut block_offsets: Vec<u64> = Vec::with_capacity(block_sizes.len());
        for (bi, &sz) in block_sizes.iter().enumerate() {
            block_offsets.push(off as u64);
            let end = off + sz as usize;
            text.overlay_bytes(addrs[bi], output.bytes[off..end].to_vec());
            off = end;
        }
        let symbol = self
            .binary
            .define_text_symbol(name, addrs[0], total, true, section);
        Ok(Some(ScatterPlacement {
            symbol,
            block_vas: addrs,
            block_offsets,
        }))
    }
}

impl BinaryState {
    /// Promise that no operation in this commit will create
    /// a new segment. Once set, any call that would require
    /// adding (or expanding into) a fresh `__APPENDED`-style
    /// segment fails immediately with
    /// [`EditError::WouldCreateNewSegment`].
    ///
    /// Required for iOS / App Store submissions: dylibs with
    /// more than one R-X segment are rejected during review.
    /// On Mach-O, calling this enforces:
    ///
    /// - `add_function` / `add_data` / `add_initialiser`
    ///   payloads must fit in `__TEXT` free regions (gaps
    ///   between sections + segment-tail padding).
    /// - `add_function_exported` errors at queue time —
    ///   rebuilding the export trie / symtab / strtab needs
    ///   `__LINKEDIT`-shifting which only the
    ///   `__APPENDED`-segment writer provides.
    /// - `add_library_dependency` errors at queue time —
    ///   LC_LOAD_DYLIB injection uses the same writer path.
    ///
    /// On ELF the flag is silently ignored. ELF's
    /// append-PT_LOAD is the standard pattern for runtime
    /// rewriting and there's no analogue of App Store gating.
    ///
    /// The flag is one-way: once set, it stays set for the
    /// lifetime of the editor. Callers who want a permissive
    /// editor should construct a fresh one.
    pub fn prohibit_new_segments(&mut self) {
        self.no_new_segments = true;
    }

    /// Name the segments and sections a commit appends, for ELF and
    /// Mach-O output. Without this call each editor uses
    /// [`AppendedSectionNames::deterministic`], keeping output reproducible;
    /// use [`AppendedSectionNames::random`] or custom names when that is the
    /// desired operational trade-off. Fails if a name is empty, contains NUL,
    /// or (Mach-O) exceeds 16 bytes.
    pub fn set_appended_section_names(
        &mut self,
        names: AppendedSectionNames,
    ) -> Result<(), EditError> {
        names.validate().map_err(EditError::InvalidAppendedName)?;
        self.appended_names = names;
        Ok(())
    }

    /// The names this editor will give appended segments/sections.
    pub fn appended_section_names(&self) -> &AppendedSectionNames {
        &self.appended_names
    }

    /// Check whether placing `additional_bytes` in the
    /// existing intra-`__TEXT` free region (the one already
    /// chosen via [`Self::pick_append_vaddr`]) would still
    /// fit. Used by `add_function` / `add_data` /
    /// `add_initialiser` in strict mode to fail fast when a
    /// payload outgrows the available padding instead of
    /// silently overflowing into adjacent sections.
    ///
    /// No-op when not in strict mode, when format isn't
    /// Mach-O, or when the appended segment isn't intra-text
    /// (i.e. a segment fallback is already in play).
    pub(super) fn check_intra_text_capacity(
        &self,
        additional_bytes: u64,
        op_name: &str,
    ) -> Result<(), EditError> {
        if !self.no_new_segments {
            return Ok(());
        }
        if !matches!(self.container.format, crate::container::BinaryFormat::Macho) {
            return Ok(());
        }
        let Some(appended) = &self.appended else {
            return Ok(());
        };
        let Some(image) = self.container.macho_image.as_ref() else {
            return Ok(());
        };
        let regions = image.layout.text_free_regions();
        // Find the region the segment_vaddr lives in.
        let Some(region) = regions.iter().find(|r| {
            appended.segment_vaddr >= r.vaddr && appended.segment_vaddr < r.vaddr + r.size
        }) else {
            // Not intra-text — segment fallback already
            // active; that's an internal inconsistency in
            // strict mode but we don't error here (caller
            // will hit it elsewhere).
            return Ok(());
        };
        let used = appended.segment_vaddr - region.vaddr + appended.bytes.len() as u64;
        if used + additional_bytes > region.size {
            return Err(EditError::WouldCreateNewSegment {
                reason: format!(
                    "{op_name} ({additional_bytes} bytes) exceeds the \
                     available __TEXT free region (used {used} of {} \
                     bytes); growing into a new segment is forbidden \
                     by prohibit_new_segments()",
                    region.size,
                ),
            });
        }
        Ok(())
    }

    /// Pick a virtual address for a fresh appended segment.
    /// Page-aligned past the highest existing mapped vaddr.
    /// Format-aware: ELF reads PT_LOAD entries from the
    /// captured `elf_image`; Mach-O reads `LC_SEGMENT_64`
    /// entries from `macho_image.layout`.
    pub(super) fn pick_append_vaddr(&self) -> Result<u64, EditError> {
        match self.container.format {
            crate::container::BinaryFormat::Elf => {
                let image = self
                    .container
                    .elf_image
                    .as_ref()
                    .ok_or(EditError::AppendMissingElfImage)?;
                let mut floor = 0;
                for header in image
                    .program_headers
                    .iter()
                    .filter(|header| header.p_type == object::elf::PT_LOAD)
                {
                    let end = header.p_vaddr.checked_add(header.p_memsz).ok_or_else(|| {
                        ContainerWriteError::ObjectWrite(format!(
                            "input PT_LOAD range at {:#x} with memory size {:#x} overflows",
                            header.p_vaddr, header.p_memsz
                        ))
                    })?;
                    floor = floor.max(end);
                }
                // Sit above any already-placed appended region so the
                // code and writable segments never overlap (whichever
                // was allocated first keeps the lower vaddr).
                if let Some(a) = &self.appended {
                    let end = a
                        .segment_vaddr
                        .checked_add(a.bytes.len() as u64)
                        .ok_or_else(|| {
                            ContainerWriteError::ObjectWrite("appended ELF range overflows".into())
                        })?;
                    floor = floor.max(end);
                }
                if let Some(w) = &self.appended_writable {
                    let end = w
                        .segment_vaddr
                        .checked_add(w.bytes.len() as u64)
                        .ok_or_else(|| {
                            ContainerWriteError::ObjectWrite("writable ELF range overflows".into())
                        })?;
                    floor = floor.max(end);
                }
                let page_align = crate::container::elf_writer::append_page_align(image)?;
                let aligned = crate::container::elf_writer::append_align_up(image, floor)?;
                let aligned = aligned.max(page_align);
                crate::container::elf_writer::validate_append_range(&self.container, aligned, 0)?;
                Ok(aligned)
            }
            crate::container::BinaryFormat::Macho => {
                let image = self
                    .container
                    .macho_image
                    .as_ref()
                    .ok_or(EditError::AppendMissingMachoImage)?;
                // Prefer placing into a free region inside the
                // existing `__TEXT` segment so the output
                // doesn't grow a new R-X segment (App Store
                // submissions reject dylibs / executables with
                // more than one R-X segment).
                //
                // Bypass when `force_segment_placement` is
                // set: callers that need `__LINKEDIT`-shifting
                // metadata writes (`add_function_exported`,
                // `add_library_dependency`) flag this before
                // any byte placement so the layout matches
                // what the segment writer expects.
                //
                // We don't know the eventual payload size at
                // `pick_append_vaddr` time — `add_function` /
                // `add_data` are called incrementally. Pick
                // the start of the largest free region as a
                // hint; the commit-time path validates the
                // accumulated size still fits.
                if !self.force_segment_placement {
                    if let Some((vaddr, _file_offset)) = image.layout.allocate_in_text(4, 4) {
                        return Ok(vaddr);
                    }
                }
                // Strict mode: bail rather than fall through
                // to the segment fallback, which would create
                // an `__APPENDED` segment.
                if self.no_new_segments {
                    return Err(EditError::WouldCreateNewSegment {
                        reason: "Mach-O `__TEXT` has no free region big \
                                 enough for the requested append, and \
                                 prohibit_new_segments() forbids creating \
                                 a new `__APPENDED` segment"
                            .into(),
                    });
                }
                // No __TEXT free region — fall back to the
                // appended-segment path. Output will have an
                // extra R-X `__APPENDED` segment, which works
                // for macOS but won't pass App Store review.
                let max_input_vaddr = image.layout.max_vaddr_end();
                const PAGE: u64 = 0x4000; // arm64 macOS page size
                const GAP: u64 = 16 * PAGE;
                let aligned = (max_input_vaddr + GAP + PAGE - 1) & !(PAGE - 1);
                Ok(aligned.max(PAGE))
            }
            // PE: one new section after every existing one. The writer
            // places it at exactly this RVA.
            crate::container::BinaryFormat::Pe => {
                let image = self
                    .container
                    .pe_image
                    .as_ref()
                    .ok_or(EditError::AppendUnsupportedKind(self.container.kind))?;
                if self.appended_writable.is_some() {
                    return Err(EditError::PeUnsupported("writable appended data".into()));
                }
                let rva = crate::container::pe_writer::appended_section_rva(image)?;
                Ok(image.image_base + rva as u64)
            }
        }
    }

    // ---- Reserve / carve text-space API -------------------------------
    //
    // A controlled front-end over the same intra-`__TEXT` placement the
    // region-less `add_function` uses. `reserve_text_region` pins a
    // contiguous R-X span (harvested from `__TEXT` free space via the
    // pure `space` allocator) and bounds total placement to its
    // capacity; the `*_in` methods carve functions/data out of it. This
    // increment fulfils reservations from free space only — the
    // `Exhaustion::Grow` path (extend `__TEXT`, shift `__DATA*`) reports
    // `WouldRequireTextGrowth` rather than growing.

    /// Reserve a contiguous R-X region inside `__TEXT`'s free space.
    ///
    /// Harvests the segment's inter-section holes and tail pad, picks a
    /// span via [`space::plan_reservation`](crate::rewrite::space::plan_reservation), and returns a
    /// [`Reservation`] you can carve out of. Fails (rather than moving
    /// anything) unless `req.on_exhaustion` is [`Exhaustion::Grow`](crate::rewrite::space::Exhaustion::Grow), in
    /// which case it reports [`EditError::WouldRequireTextGrowth`]
    /// (the grow path is a later increment).
    ///
    /// Mach-O only for now. Must run before front/load-command edits
    /// (`add_library_dependency`, exported appends) so the region base
    /// it hands out can't be invalidated by `__text` moving.
    pub fn reserve_text_region(
        &mut self,
        req: crate::rewrite::space::ReserveRequest,
    ) -> Result<Reservation, EditError> {
        if !matches!(self.container.format, crate::container::BinaryFormat::Macho) {
            return Err(EditError::ReserveUnsupportedFormat(self.container.format));
        }
        if !self.pending_library_deps.is_empty() || self.force_segment_placement {
            return Err(EditError::ReserveNeedsFrontEditsFirst);
        }
        if self.reserved_text_region.is_some() || self.appended.is_some() {
            return Err(EditError::TextRegionAlreadyReserved);
        }
        let extents = self.macho_text_free_extents()?;
        let plan = match crate::rewrite::space::plan_reservation(&extents, &req) {
            Ok(plan) => plan,
            // Free space is insufficient and the caller allowed a grow:
            // switch to the uniform-shift grow geometry, which commit
            // routes through build_grown_macho.
            Err(crate::rewrite::space::ReserveError::GrowthRequired { .. }) => {
                let needed = req.min_bytes.saturating_add(req.headroom);
                return self.setup_grow_reservation(needed);
            }
            Err(e) => return Err(e.into()),
        };
        // Seed the appended state at the reserved base so the existing
        // intra-`__TEXT` commit path places the carved content.
        self.appended = Some(AppendedFunctionsState {
            segment_vaddr: plan.base_address,
            bytes: Vec::new(),
            exports: Vec::new(),
            items: Vec::new(),
            pe_base_relocs: Vec::new(),
            pe_runtime_functions: Vec::new(),
            pe_tls_callbacks: Vec::new(),
        });
        let id = RegionId(0);
        self.reserved_text_region = Some((id, plan.region()));
        Ok(Reservation {
            region: id,
            base_address: plan.base_address,
            base_file_offset: plan.base_file_offset,
            capacity: plan.capacity,
            sources: vec![(plan.source, plan.capacity)],
        })
    }

    /// Set up a **deferred** `__TEXT` grow: fix the grow geometry (insert point
    /// and gap base) now, but leave the growth size to be computed at commit from
    /// the actual appended payload. Unlike [`Self::reserve_text_region`] with
    /// [`Exhaustion::Grow`](crate::rewrite::space::Exhaustion::Grow)(crate::rewrite::space::Exhaustion::Grow), there is no
    /// fixed-capacity region to carve from — callers append with the ordinary
    /// `add_function` / `add_data` path (their content lands in the gap because
    /// `appended.segment_vaddr` is the gap base), and commit grows `__TEXT` by
    /// exactly enough pages to hold whatever accumulated. If nothing is appended,
    /// no grow happens and the commit is unchanged.
    ///
    /// This is the "spill the whole binary's overflow into one grown segment"
    /// mode: the caller places what it can in freed holes and lets everything else
    /// append here, without knowing the total up front. Mach-O only; must run
    /// before any append / front edit (it seeds the append state).
    pub fn reserve_text_grow(&mut self) -> Result<(), EditError> {
        if !matches!(self.container.format, crate::container::BinaryFormat::Macho) {
            return Err(EditError::ReserveUnsupportedFormat(self.container.format));
        }
        if !self.pending_library_deps.is_empty() || self.force_segment_placement {
            return Err(EditError::ReserveNeedsFrontEditsFirst);
        }
        if self.reserved_text_region.is_some() || self.appended.is_some() {
            return Err(EditError::TextRegionAlreadyReserved);
        }
        let (growth_point, base_address) = {
            let image = self
                .container
                .macho_image
                .as_ref()
                .ok_or(EditError::AppendMissingMachoImage)?;
            let text = image
                .layout
                .segments
                .iter()
                .find(|s| s.name == "__TEXT")
                .ok_or(EditError::AppendMissingElfImage)?;
            let growth_point = image
                .layout
                .sections
                .iter()
                .filter(|s| s.segname == "__TEXT" && s.file_offset > 0)
                .map(|s| s.file_offset)
                .min()
                .ok_or(EditError::AppendMissingElfImage)?;
            (growth_point, text.vmaddr + (growth_point - text.fileoff))
        };
        // delta == 0 marks "size at commit from the appended payload".
        self.pending_text_grow = Some((growth_point, 0));
        self.appended = Some(AppendedFunctionsState {
            segment_vaddr: base_address,
            bytes: Vec::new(),
            exports: Vec::new(),
            items: Vec::new(),
            pe_base_relocs: Vec::new(),
            pe_runtime_functions: Vec::new(),
            pe_tls_callbacks: Vec::new(),
        });
        Ok(())
    }

    /// Bytes accumulated for a pending **deferred** `__TEXT` grow (one armed by
    /// [`Self::reserve_text_grow`], i.e. `delta` not yet fixed). This is the exact
    /// payload commit will drop into the grown gap; commit page-rounds it up to the
    /// grow `delta`, so `Some(0)` means the grow is armed but nothing overflowed
    /// into it and commit will perform **no** grow. `None` when no deferred grow is
    /// armed (no reservation, or a fixed-`delta` reservation). Lets a caller report
    /// whether the image actually grew without re-parsing the committed bytes.
    pub fn pending_grow_payload_len(&self) -> Option<u64> {
        match self.pending_text_grow {
            Some((_, 0)) => Some(self.appended.as_ref().map_or(0, |a| a.bytes.len() as u64)),
            _ => None,
        }
    }

    /// Set up a reservation fulfilled by growing `__TEXT` (uniform-shift)
    /// rather than from free space. The reserved region is the inserted
    /// gap just before `__text`; the pending grow geometry is recorded so
    /// commit routes through [`Self::build_grown_macho`].
    pub(super) fn setup_grow_reservation(&mut self, needed: u64) -> Result<Reservation, EditError> {
        use crate::rewrite::space::{Region, SpaceSource};
        const PAGE: u64 = 0x4000;
        let (growth_point, base_address) = {
            let image = self
                .container
                .macho_image
                .as_ref()
                .ok_or(EditError::AppendMissingMachoImage)?;
            let text = image
                .layout
                .segments
                .iter()
                .find(|s| s.name == "__TEXT")
                .ok_or(EditError::AppendMissingElfImage)?;
            let growth_point = image
                .layout
                .sections
                .iter()
                .filter(|s| s.segname == "__TEXT" && s.file_offset > 0)
                .map(|s| s.file_offset)
                .min()
                .ok_or(EditError::AppendMissingElfImage)?;
            (growth_point, text.vmaddr + (growth_point - text.fileoff))
        };
        let pages = needed.div_ceil(PAGE).max(1);
        let delta = pages * PAGE;
        self.pending_text_grow = Some((growth_point, delta));
        self.appended = Some(AppendedFunctionsState {
            segment_vaddr: base_address,
            bytes: Vec::new(),
            exports: Vec::new(),
            items: Vec::new(),
            pe_base_relocs: Vec::new(),
            pe_runtime_functions: Vec::new(),
            pe_tls_callbacks: Vec::new(),
        });
        let id = RegionId(0);
        self.reserved_text_region = Some((
            id,
            Region::new(
                base_address,
                growth_point,
                delta,
                SpaceSource::GrewText { pages },
            ),
        ));
        Ok(Reservation {
            region: id,
            base_address,
            base_file_offset: growth_point,
            capacity: delta,
            sources: vec![(SpaceSource::GrewText { pages }, delta)],
        })
    }

    /// The address the next `align`-aligned carve in `region` would
    /// land at, without consuming anything. Lets a caller that encodes
    /// its own machine code target a stable address before placing it
    /// with [`Self::add_raw_code_in`].
    pub fn next_address_in(&self, region: RegionId, align: u64) -> Result<u64, EditError> {
        if align == 0 {
            return Err(EditError::InvalidAlignment);
        }
        let (id, r) = self
            .reserved_text_region
            .as_ref()
            .ok_or(EditError::NoSuchRegion)?;
        if *id != region {
            return Err(EditError::NoSuchRegion);
        }
        let cur = r
            .base_address()
            .checked_add(r.used())
            .ok_or(EditError::RegionFull {
                requested: 0,
                available: r.remaining(),
            })?;
        let rem = cur % align;
        if rem == 0 {
            Ok(cur)
        } else {
            cur.checked_add(align - rem).ok_or(EditError::RegionFull {
                requested: 0,
                available: r.remaining(),
            })
        }
    }

    /// Remaining free bytes in `region`, or `None` if the handle is
    /// stale.
    pub fn region_remaining(&self, region: RegionId) -> Option<u64> {
        self.reserved_text_region
            .as_ref()
            .filter(|(id, _)| *id == region)
            .map(|(_, r)| r.remaining())
    }

    /// Append a new function's (typed) body into `region`. Lays out and
    /// emits at the region's next 4-aligned address, so its internal
    /// branches and PC-relative references resolve against where it
    /// actually lands. Returns the new function's symbol.
    ///
    /// The body may reference *other* already-registered symbols but not
    /// itself (its own symbol is minted after emit) in this increment.
    pub fn add_function_in<I: RewriteBackend>(
        &mut self,
        region: RegionId,
        name: &str,
        instructions: Vec<RewriteInstruction<I>>,
    ) -> Result<SymbolId, EditError> {
        self.check_isa::<I>("add_function_in")?;
        if instructions.is_empty() {
            return Err(EditError::EmptyFunction(name.to_string()));
        }
        let target_addr = self.next_address_in(region, 4)?;
        // Lay out + emit at the target address (pure — no state change,
        // so a RegionFull carve below rolls nothing back).
        let plan = RewritePlan::<I>::from_instructions(instructions, Some(&self.container));
        let layout = lay_out(&plan, target_addr, Some(&self.container))?;
        let output = emit(&plan, &layout, Some(&self.container))?;
        let carve = {
            let r = self.active_region_mut(region)?;
            r.carve(output.bytes.len() as u64, 4)?
        };
        debug_assert_eq!(carve.address, target_addr);
        {
            let state = self.appended.as_mut().ok_or(EditError::NoSuchRegion)?;
            state.bytes.resize(carve.offset_in_region as usize, 0);
            state.bytes.extend_from_slice(&output.bytes);
            state.items.push(RetainedAppend::Function {
                name: name.to_string(),
                offset: carve.offset_in_region,
                plan: wrap_retained_plan(plan),
            });
        }
        let symbol_id = SymbolId(self.container.symbols.len());
        self.container.symbols.push(crate::container::Symbol {
            id: symbol_id,
            name: name.to_string(),
            address: carve.address,
            size: output.bytes.len() as u64,
            kind: SymbolKind::Function,
            binding: crate::container::SymbolBinding::Global,
            section: None,
            is_undefined: false,
            flags: None,
        });
        Ok(symbol_id)
    }

    /// Append a pre-built (typed) `plan` into `region` — the plan-based analogue
    /// of [`Self::add_function_in`], for callers (e.g. a mutation pass) that
    /// already hold a multi-block [`RewritePlan`]. Lays out + emits at the
    /// region's next 4-aligned address, **retains the plan** so a grow commit can
    /// re-emit it against post-shift symbol addresses (its `bl`/`adrp` targets in
    /// the shifted `__text`/`__DATA` move by `delta`; the copy sits in the
    /// unshifted gap), and returns the new function symbol.
    ///
    /// Fails (region unchanged) if the plan emits an unplaceable relocation — the
    /// caller should leave that function native rather than ship a wrong jump.
    pub fn add_function_from_plan_in<I: RewriteBackend>(
        &mut self,
        region: RegionId,
        name: &str,
        plan: RewritePlan<I>,
    ) -> Result<SymbolId, EditError> {
        self.check_isa::<I>("add_function_from_plan_in")?;
        if plan.blocks.iter().all(|b| b.ops.is_empty()) {
            return Err(EditError::EmptyFunction(name.to_string()));
        }
        let target_addr = self.next_address_in(region, 4)?;
        // Pure lay out + emit at the target address (no state change, so a
        // RegionFull carve below rolls nothing back).
        let layout = lay_out(&plan, target_addr, Some(&self.container))?;
        let output = emit(&plan, &layout, Some(&self.container))?;
        // A resolvable plan folds every reference to a concrete displacement; a
        // surviving relocation is something we can't place — bail so the caller
        // can leave the function native (mirrors `add_function_from_plan` and the
        // hole-placement paths).
        if !output.relocations.is_empty() {
            return Err(EditError::AppendNeedsUnsupportedRelocation {
                name: name.to_string(),
                count: output.relocations.len(),
            });
        }
        let carve = {
            let r = self.active_region_mut(region)?;
            r.carve(output.bytes.len() as u64, 4)?
        };
        debug_assert_eq!(carve.address, target_addr);
        {
            let state = self.appended.as_mut().ok_or(EditError::NoSuchRegion)?;
            state.bytes.resize(carve.offset_in_region as usize, 0);
            state.bytes.extend_from_slice(&output.bytes);
            state.items.push(RetainedAppend::Function {
                name: name.to_string(),
                offset: carve.offset_in_region,
                plan: wrap_retained_plan(plan),
            });
        }
        let symbol_id = SymbolId(self.container.symbols.len());
        self.container.symbols.push(crate::container::Symbol {
            id: symbol_id,
            name: name.to_string(),
            address: carve.address,
            size: output.bytes.len() as u64,
            kind: SymbolKind::Function,
            binding: crate::container::SymbolBinding::Global,
            section: None,
            is_undefined: false,
            flags: None,
        });
        Ok(symbol_id)
    }

    /// Append read-only data into `region`, aligned to `align`. Returns
    /// its symbol (kind `Object`).
    pub fn add_data_in(
        &mut self,
        region: RegionId,
        name: &str,
        bytes: &[u8],
        align: u64,
    ) -> Result<SymbolId, EditError> {
        self.place_raw_in_region(region, name, bytes, align, SymbolKind::Object)
    }

    /// Append pre-encoded raw machine code into `region`, aligned to
    /// `align`. The caller is responsible for having encoded the bytes
    /// against the address [`Self::next_address_in`] reports for the
    /// same `align` — the region places them verbatim and never rebases
    /// a free-space reservation, so a stable target address is
    /// guaranteed. Returns its symbol (kind `Function`).
    pub fn add_raw_code_in(
        &mut self,
        region: RegionId,
        name: &str,
        bytes: &[u8],
        align: u64,
    ) -> Result<SymbolId, EditError> {
        self.place_raw_in_region(region, name, bytes, align, SymbolKind::Function)
    }

    /// Shared raw-bytes placement for [`Self::add_data_in`] /
    /// [`Self::add_raw_code_in`]. Keeps the region cursor and the shared
    /// `appended` buffer in lockstep.
    pub(super) fn place_raw_in_region(
        &mut self,
        region: RegionId,
        name: &str,
        bytes: &[u8],
        align: u64,
        kind: SymbolKind,
    ) -> Result<SymbolId, EditError> {
        if align == 0 {
            return Err(EditError::InvalidAlignment);
        }
        let carve = {
            let r = self.active_region_mut(region)?;
            r.carve(bytes.len() as u64, align)?
        };
        {
            let state = self.appended.as_mut().ok_or(EditError::NoSuchRegion)?;
            state.bytes.resize(carve.offset_in_region as usize, 0);
            state.bytes.extend_from_slice(bytes);
            state.items.push(RetainedAppend::Data {
                name: name.to_string(),
                offset: carve.offset_in_region,
                bytes: bytes.to_vec(),
            });
        }
        let symbol_id = SymbolId(self.container.symbols.len());
        self.container.symbols.push(crate::container::Symbol {
            id: symbol_id,
            name: name.to_string(),
            address: carve.address,
            size: bytes.len() as u64,
            kind,
            binding: crate::container::SymbolBinding::Global,
            section: None,
            is_undefined: false,
            flags: None,
        });
        Ok(symbol_id)
    }

    /// Look up the active region by handle for a mutable carve.
    pub(super) fn active_region_mut(
        &mut self,
        region: RegionId,
    ) -> Result<&mut crate::rewrite::space::Region, EditError> {
        match &mut self.reserved_text_region {
            Some((id, r)) if *id == region => Ok(r),
            _ => Err(EditError::NoSuchRegion),
        }
    }

    /// Build the free-space extents the allocator draws on from the
    /// Mach-O `__TEXT` free regions. The highest-address run is the tail
    /// pad; earlier ones are inter-section holes. (`text_free_regions`
    /// skips the header-pad region, so no `HeaderPad` source is offered
    /// yet — that's a later increment.)
    pub(super) fn macho_text_free_extents(
        &self,
    ) -> Result<Vec<crate::rewrite::space::FreeExtent>, EditError> {
        use crate::rewrite::space::{FreeExtent, SpaceSource};
        let image = self
            .container
            .macho_image
            .as_ref()
            .ok_or(EditError::AppendMissingMachoImage)?;
        let mut regions: Vec<_> = image
            .layout
            .text_free_regions()
            .into_iter()
            .filter(|r| r.segment_name == "__TEXT")
            .collect();
        regions.sort_by_key(|r| r.vaddr);
        let last = regions.len().saturating_sub(1);
        Ok(regions
            .iter()
            .enumerate()
            .map(|(i, r)| FreeExtent {
                address: r.vaddr,
                file_offset: r.file_offset,
                len: r.size,
                source: if i == last {
                    SpaceSource::TailPad
                } else {
                    SpaceSource::InterSectionHole
                },
            })
            .collect())
    }

    pub(super) fn align_append_offset(&self, value: u64, align: u64) -> Result<u64, EditError> {
        if align <= 1 {
            return Ok(value);
        }
        if !align.is_power_of_two() {
            return Err(EditError::InvalidAlignment);
        }
        let aligned = value.checked_add(align - 1).ok_or_else(|| {
            ContainerWriteError::ObjectWrite("append offset alignment overflows".into())
        })?;
        Ok(aligned & !(align - 1))
    }

    pub(super) fn append_vaddr(&self, base: u64, offset: u64, len: u64) -> Result<u64, EditError> {
        let address = base.checked_add(offset).ok_or_else(|| {
            ContainerWriteError::ObjectWrite("appended address addition overflows".into())
        })?;
        if self.container.format == crate::container::BinaryFormat::Elf {
            crate::container::elf_writer::validate_append_range(&self.container, address, len)?;
        }
        Ok(address)
    }

    /// The vaddr the next [`Self::add_data`] with this `align` will assign — without
    /// appending anything. Lets a caller build position-dependent appended content
    /// (e.g. a blob that must reference other sections by a fixed delta) before
    /// committing it. Pure: mirrors `add_data`'s placement exactly.
    pub fn pending_append_vaddr(&self, align: u64) -> Result<u64, EditError> {
        let segment_vaddr = match &self.appended {
            Some(state) => state.segment_vaddr,
            None => self.pick_append_vaddr()?,
        };
        let cumulative = self
            .appended
            .as_ref()
            .map(|s| s.bytes.len() as u64)
            .unwrap_or(0);
        let aligned_cumulative = self.align_append_offset(cumulative, align)?;
        self.append_vaddr(segment_vaddr, aligned_cumulative, 0)
    }
}
