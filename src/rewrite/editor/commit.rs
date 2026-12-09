//! Committing an edit: laying out and emitting lifted code, then writing the binary.

use super::*;

/// Run the lay_out / emit / commit_to_container pipeline for
/// a single lifted-text section against `container`. Generic
/// over the ISA so all three variants of
/// [`LiftedTextSectionAny`] share one code path.
pub(super) fn commit_lifted_section<I: Isa>(
    section: &LiftedTextSection<I>,
    container: &Container,
) -> Result<(Container, EmitOutput, SectionId), TextEditorError> {
    let layout = lay_out(&section.plan, section.base_address, Some(container))?;
    let mut output: EmitOutput = emit(&section.plan, &layout, Some(container))?;
    // Drop raw overlays (hole-placed code/data) onto the emitted bytes.
    for (va, bytes) in &section.overlays {
        let off = va.wrapping_sub(section.base_address) as usize;
        if let Some(slot) = output.bytes.get_mut(off..off + bytes.len()) {
            slot.copy_from_slice(bytes);
        }
    }
    let updated = commit_to_container(container, section.section_id, output.clone());
    Ok((updated, output, section.section_id))
}

/// Run the layout + emit + container-update pipeline for
/// whichever ISA's section is lifted, returning the updated
/// container and the EmitOutput for the appended-segment
/// override path. Used by `commit_to_bytes`'s Some(appended)
/// branch.
pub(super) fn commit_lifted_any(
    text: &LiftedTextSectionAny,
    container: &Container,
) -> Result<(Container, EmitOutput, SectionId), TextEditorError> {
    match text {
        LiftedTextSectionAny::Aarch64(s) => commit_lifted_section(s, container),
        LiftedTextSectionAny::Thumb(s) => commit_lifted_section(s, container),
        LiftedTextSectionAny::Arm(s) => commit_lifted_section(s, container),
        LiftedTextSectionAny::X86(s) => commit_lifted_x86(s, container),
    }
}

/// Emit a lifted fixed-width section as it should appear **after a `__TEXT`
/// grow** — laid out at `base_address + delta` (its post-shift address) with
/// `container` already carrying post-shift symbol addresses. Returns the section
/// index (into `container.sections`) and the edited bytes, for use as a
/// `section_override` to `write_with_text_growth_opts`.
///
/// Laying out at `base + delta` keeps every intra-`__text` branch/adrp correct
/// (source and target both moved by the page-aligned `delta`, so PC-relative
/// encodings are unchanged) while resolving trampolines to the **unshifted** gap
/// (their target symbols were deliberately left un-shifted). Overlays (hole-placed
/// copies) apply at the same in-section offset `va - base_address` — the `+delta`
/// on both the emit base and the copy's final address cancels — so their
/// pre-shift bytes stay valid (a hole and its targets shift together).
pub(super) fn emit_lifted_section_shifted<I: Isa>(
    section: &LiftedTextSection<I>,
    container: &Container,
    delta: u64,
) -> Result<(usize, Vec<u8>), TextEditorError> {
    let base = section.base_address + delta;
    let layout = lay_out(&section.plan, base, Some(container))?;
    let mut output = emit(&section.plan, &layout, Some(container))?;
    for (va, bytes) in &section.overlays {
        let off = va.wrapping_sub(section.base_address) as usize;
        if let Some(slot) = output.bytes.get_mut(off..off + bytes.len()) {
            slot.copy_from_slice(bytes);
        }
    }
    Ok((section.section_id.0, output.bytes))
}

/// [`emit_lifted_section_shifted`] over the ISA-erased lifted section. Grow is a
/// fixed-width-ISA path (Mach-O aarch64/arm); x86 text-growth isn't supported.
pub(super) fn emit_lifted_any_shifted(
    text: &LiftedTextSectionAny,
    container: &Container,
    delta: u64,
) -> Result<(usize, Vec<u8>), TextEditorError> {
    match text {
        LiftedTextSectionAny::Aarch64(s) => emit_lifted_section_shifted(s, container, delta),
        LiftedTextSectionAny::Thumb(s) => emit_lifted_section_shifted(s, container, delta),
        LiftedTextSectionAny::Arm(s) => emit_lifted_section_shifted(s, container, delta),
        LiftedTextSectionAny::X86(_) => Err(TextEditorError::ContainerWrite(
            ContainerWriteError::ObjectWrite(
                "text-growth commit is fixed-width-ISA only (x86 lifted section)".into(),
            ),
        )),
    }
}

/// Add `delta` to every `Target::Absolute(a)` with `a >= threshold` in a plan.
/// Used by the `__TEXT` grow for gap-placed copies: references with no symbol are
/// baked as absolutes by `resolve_address` (a `__cstring` load, a `__stubs` call
/// in a linked binary), and re-emitting them verbatim would leave a gap copy —
/// which sits at the OLD `__text` base — pointing at the pre-shift address (now
/// inside the inserted gap). Every referent at/after the insert moved by `delta`;
/// gap copies never reference each other by absolute, so this only follows the
/// shift. Symbolic and block targets are untouched (handled by the symbol shift /
/// intra-copy layout).
pub(super) fn shift_plan_absolute_targets<I: Isa>(
    plan: &mut RewritePlanGeneric<I>,
    threshold: u64,
    delta: u64,
) {
    let bump = |a: &mut u64| {
        if *a >= threshold {
            *a += delta;
        }
    };
    for block in &mut plan.blocks {
        for op in &mut block.ops {
            match op {
                RewriteOp::Instruction(instr) => {
                    for operand in &mut instr.operands {
                        if let RewriteOperand::Branch(Target::Absolute(a))
                        | RewriteOperand::Page(Target::Absolute(a)) = operand
                        {
                            bump(a);
                        }
                    }
                }
                // Fused load-address macros (adrp+add) carry the FULL absolute
                // target — the __cstring / data pointer a gap copy loads.
                RewriteOp::Macro(m) => {
                    if let Target::Absolute(a) = &mut m.target {
                        bump(a);
                    }
                }
                RewriteOp::Raw(_) => {}
            }
        }
    }
}

/// [`shift_plan_absolute_targets`] over the ISA-erased retained plan.
pub(super) fn shift_retained_absolute_targets(plan: &mut RetainedPlanAny, threshold: u64, delta: u64) {
    match plan {
        RetainedPlanAny::Aarch64(p) => shift_plan_absolute_targets(p, threshold, delta),
        RetainedPlanAny::Thumb(p) => shift_plan_absolute_targets(p, threshold, delta),
        RetainedPlanAny::Arm(p) => shift_plan_absolute_targets(p, threshold, delta),
        RetainedPlanAny::X86(p) => shift_plan_absolute_targets(p, threshold, delta),
    }
}

/// [`shift_plan_absolute_targets`] over the ISA-erased **lifted `__text`** plan.
/// The lifted section is re-emitted at `base + delta` under a grow; a RETAINED
/// native function's symbol-less external refs — `bl` into `__stubs`, `adrp` into
/// `__cstring`/`__got`, all baked as `Target::Absolute` by `resolve_address` —
/// point at referents that also moved `+delta`, but the emitter resolves an
/// absolute target against its literal (pre-shift) address from a post-shift PC,
/// landing the ref `delta` bytes low (in the inserted gap). Following the shift
/// here makes those `Target::Absolute` refs resolve to the moved referent, exactly
/// as [`shift_retained_absolute_targets`] does for gap copies. Symbolic / block
/// targets are untouched (the symbol table shift and intra-copy layout own those,
/// and trampolines to the un-shifted gap must stay un-shifted).
pub(super) fn shift_lifted_any_absolute_targets(text: &mut LiftedTextSectionAny, threshold: u64, delta: u64) {
    match text {
        LiftedTextSectionAny::Aarch64(s) => {
            shift_plan_absolute_targets(&mut s.plan, threshold, delta)
        }
        LiftedTextSectionAny::Thumb(s) => shift_plan_absolute_targets(&mut s.plan, threshold, delta),
        LiftedTextSectionAny::Arm(s) => shift_plan_absolute_targets(&mut s.plan, threshold, delta),
        // x86 text-growth isn't supported (see emit_lifted_any_shifted).
        LiftedTextSectionAny::X86(_) => {}
    }
}

impl BinaryEditor {
    /// Run the layout + emit + commit pipeline and return the
    /// rewritten container.
    ///
    /// The returned container can be serialized via
    /// [`Container::to_bytes`] to obtain a runnable byte stream
    /// — when no functions were appended via
    /// [`BinaryState::add_function`]. In the appended-function
    /// case, the returned container's `to_bytes` would *not*
    /// include the appended segment (the neutral container
    /// model has no slot for it). Callers who appended functions
    /// should use [`Self::commit_to_bytes`] instead, which drives
    /// the writer path that emits the new segment.
    ///
    /// On any failure (layout, emit, encoding) the editor's state
    /// is consumed and the error is returned; recovering and
    /// retrying requires constructing a fresh editor.
    pub fn commit(self) -> Result<Container, TextEditorError> {
        let text = self
            .text
            .ok_or_else(|| TextEditorError::SectionNotFound(
                "<no lifted text section; call lift_text_section before commit>".into(),
            ))?;
        let (edited, _output, _section_id) =
            commit_lifted_any(&text, &self.binary.container)?;
        Ok(edited)
    }

    /// Commit a `__TEXT` grow: emit the in-place `.text` edits (trampolines,
    /// hole/fold overlays) **and** the carved overflow into the inserted gap, all
    /// at their post-shift addresses.
    ///
    /// The grow inserts `delta` bytes at `growth_point` (the first `__TEXT`
    /// section offset), pushing `__text` and everything after it up by `delta`;
    /// the reserved region is the freed gap at the *old* `__text` address. So:
    ///  1. shift every original symbol at/after the insert by `delta` (the whole
    ///     image past the gap moves), leaving the carved gap symbols in place;
    ///  2. re-emit the carved gap copies against those shifted symbols (they sit
    ///     in the unshifted gap but call/`adrp` into shifted `__text`/`__DATA`);
    ///  3. re-emit the edited lifted `.text` at `base + delta`, so its trampolines
    ///     resolve to hole copies (shifted) and gap copies (unshifted) alike;
    ///  4. hand the edited `.text` (a section override) and the gap payload to the
    ///     grow writer, which also applies the chained-fixup / export-trie `+delta`.
    ///
    /// Hole-placed copies need no re-emit: they and their targets both shift by
    /// `delta`, so their pre-shift bytes stay correct once placed at `+delta`.
    pub(super) fn commit_grown(mut self, growth_point: u64, delta: u64, sign: bool) -> Result<Vec<u8>, TextEditorError> {
        // The vaddr at the insertion point = the reserved gap base = old __text vaddr.
        let insert_vaddr = {
            let image = self
                .binary
                .container
                .macho_image
                .as_ref()
                .ok_or(TextEditorError::AppendMissingElfImage)?;
            let seg = image
                .layout
                .segments
                .iter()
                .find(|s| s.name == "__TEXT")
                .ok_or(TextEditorError::AppendMissingElfImage)?;
            seg.vmaddr + (growth_point - seg.fileoff)
        };

        // Carved (gap) symbols must NOT shift. Identify them by (name,
        // gap_base+offset) as `rebase` does — the gap overlaps original `__text`
        // pre-shift, so the address alone can't tell a carve from the original
        // symbol it will displace.
        let carved: std::collections::HashSet<SymbolId> = match &self.binary.appended {
            Some(app) => {
                let gap_base = app.segment_vaddr;
                app.items
                    .iter()
                    .filter_map(|item| {
                        let (name, offset) = match item {
                            RetainedAppend::Function { name, offset, .. } => (name.clone(), *offset),
                            RetainedAppend::Data { name, offset, .. } => (name.clone(), *offset),
                        };
                        let addr = gap_base + offset;
                        self.binary
                            .container
                            .symbols
                            .iter()
                            .find(|s| s.name == name && s.address == addr)
                            .map(|s| s.id)
                    })
                    .collect()
            }
            None => std::collections::HashSet::new(),
        };

        // (1) Shift originals past the insert.
        for s in &mut self.binary.container.symbols {
            if s.address >= insert_vaddr && !carved.contains(&s.id) {
                s.address += delta;
            }
        }

        // (2) Re-emit the gap copies against the shifted symbols (new_base == the
        // existing gap base, so this only re-encodes their references). Move the
        // state out to split the `appended` / `container` borrows.
        let payload = if let Some(mut app) = self.binary.appended.take() {
            let gap_base = app.segment_vaddr;
            // Follow the shift for symbol-less references (Target::Absolute) into
            // the moved region before re-emitting — otherwise a gap copy's
            // `__cstring`/`__stubs` refs point back into the gap.
            for item in &mut app.items {
                if let RetainedAppend::Function { plan, .. } = item {
                    shift_retained_absolute_targets(plan, insert_vaddr, delta);
                }
            }
            app.rebase(gap_base, &mut self.binary.container)?
        } else {
            Vec::new()
        };

        // (3) Emit the edited lifted `__text` at its post-shift base. First follow
        // the shift for a retained native function's symbol-less external refs
        // (`bl __stubs`, `adrp __cstring`/`__got`) — baked as `Target::Absolute`,
        // they'd otherwise resolve `delta` bytes low into the gap (mirrors the gap-
        // copy shift in step 2). Symbolic trampolines into the un-shifted gap stay
        // put (they're `Target::Symbol`, not touched here).
        if let Some(text) = self.text.as_mut() {
            shift_lifted_any_absolute_targets(text, insert_vaddr, delta);
        }
        let section_overrides: Vec<(usize, Vec<u8>)> = match &self.text {
            Some(text) => vec![emit_lifted_any_shifted(text, &self.binary.container, delta)?],
            None => Vec::new(),
        };

        // (4) Assemble via the grow writer (chained-fixup / export-trie +delta inside).
        self.binary.build_grown_macho(
            growth_point,
            delta,
            growth_point,
            &payload,
            &section_overrides,
            sign,
        )
    }

    /// Like [`Self::commit`] but also serializes the resulting
    /// container to bytes. Convenience for the common case where
    /// the caller wants a runnable `.so`/`.o` blob immediately.
    ///
    /// When functions were registered via
    /// [`BinaryState::add_function`], this drives the elf_writer's
    /// append-segment path so the new functions land in a fresh
    /// PT_LOAD segment beyond the input's mapped range.
    ///
    /// Callers who only used whole-binary methods (e.g. just
    /// [`BinaryState::add_library_dependency`]) without lifting a
    /// text section can call this directly — the in-section
    /// rewrite phase is skipped when no text section is present.
    pub fn commit_to_bytes(self) -> Result<Vec<u8>, TextEditorError> {
        self.commit_to_bytes_with_sign(true)
    }

    /// Like [`Self::commit_to_bytes`] but emits an unsigned
    /// Mach-O. Useful when the caller wants to apply a real
    /// codesign identity out-of-band (the default `codesign
    /// -s - --force` produces an ad-hoc signature that macOS
    /// loads but Gatekeeper rejects). For ELF this is
    /// equivalent to [`Self::commit_to_bytes`] — there's no
    /// signing step.
    ///
    /// The output won't load on macOS 10.15+ without
    /// post-processing signing.
    pub fn commit_to_bytes_unsigned(self) -> Result<Vec<u8>, TextEditorError> {
        self.commit_to_bytes_with_sign(false)
    }

    pub(super) fn commit_to_bytes_with_sign(mut self, sign: bool) -> Result<Vec<u8>, TextEditorError> {
        // Dispatch on container format up-front for the
        // appended-segment case. ELF and Mach-O have separate
        // append-segment writers; only ELF uses the
        // dynsym/init/dynamic finalizers below.
        let is_macho = matches!(
            self.binary.container.format,
            crate::container::BinaryFormat::Macho,
        );

        // Uniform-shift grow path: the whole operation (byte insertion,
        // load-command patch, chained-fixup + export-trie +delta) lives
        // in build_grown_macho. The reserved region's placed content is
        // the appended buffer, dropped into the inserted gap.
        if let Some((growth_point, mut delta)) = self.binary.pending_text_grow {
            // A deferred grow (delta == 0, from `reserve_text_grow`) is sized here
            // from the actual appended payload — page-rounded so the gap holds it.
            if delta == 0 {
                const PAGE: u64 = 0x4000;
                let payload = self.binary.appended.as_ref().map_or(0, |a| a.bytes.len() as u64);
                delta = ((payload + PAGE - 1) / PAGE) * PAGE;
            }
            if delta == 0 {
                // Nothing accumulated in the reserved gap — no grow needed. Drop
                // the empty reservation so the normal in-place commit path runs.
                self.binary.pending_text_grow = None;
                self.binary.appended = None;
            } else {
                return self.commit_grown(growth_point, delta, sign);
            }
        }

        // Library-dep additions need to land in the appended
        // segment (ELF: they grow `.dynstr`, which can't grow
        // in place; Mach-O: the LC_LOAD_DYLIB splice just
        // needs the appended-segment writer path active so
        // the commit goes through `write_with_appended_segment`
        // rather than the round-trip writer). If a caller used
        // only `add_library_dependency` and no `add_function` /
        // `add_data`, lazily initialise an empty appended
        // segment so the override-supporting writer path runs.
        if self.binary.appended.is_none()
            && (!self.binary.pending_library_deps.is_empty()
                || self.binary.appended_writable.is_some())
        {
            // Writable data (or a library dep) but no appended code: the
            // appended-segment writer path carries both, so lazily make
            // an empty code segment. `pick_append_vaddr` already sits
            // above the writable region, so they stay disjoint.
            let segment_vaddr = self.binary.pick_append_vaddr()?;
            self.binary.appended = Some(AppendedFunctionsState {
                segment_vaddr,
                bytes: Vec::new(),
                exports: Vec::new(),
                items: Vec::new(),
                pe_base_relocs: Vec::new(),
                pe_runtime_functions: Vec::new(),
            });
        }
        // Take the lifted section and the binary state out so
        // we can consume both. `binary` is bound mutably because
        // the Mach-O append fallback may need to rebase the
        // appended payload (and its symbols in `binary.container`)
        // BEFORE the lifted-text commit reads that symbol table.
        let BinaryEditor { mut binary, text } = self;
        match binary.appended {
            None => {
                // No appended functions — straightforward path.
                // If no text section was lifted either, the
                // only edits are whole-binary mutations the
                // caller applied directly to `container` (e.g.
                // `remove_library_dependency`); fall through
                // to the in-place writer with the mutated
                // container as-is.
                let edited = match text {
                    Some(text) => {
                        let (edited, _output, _section_id) =
                            commit_lifted_any(&text, &binary.container)?;
                        edited
                    }
                    None => binary.container.clone(),
                };
                // On Mach-O, route through the writer's
                // options-aware entry point when the caller
                // wants an unsigned build or staged raw
                // overrides (e.g. a rewritten chained-fixups
                // blob). For ELF, `sign` is meaningless and
                // raw overrides aren't supported through this
                // path — fall through to `Container::to_bytes`.
                if is_macho && (!sign || !binary.macho_raw_byte_overrides.is_empty()) {
                    let opts = crate::container::macho_writer::MachOWriteOptions {
                        sign,
                        raw_byte_overrides: binary.macho_raw_byte_overrides.clone(),
                        chained_fixups_blob: None,
                    };
                    crate::container::macho_writer::write_with_options(&edited, &opts)
                        .map_err(TextEditorError::from)
                } else {
                    edited.to_bytes().map_err(TextEditorError::from)
                }
            }
            Some(mut appended) => {
                // Mach-O append-fallback rebase, performed BEFORE the
                // lifted-text commit below. `pick_append_vaddr`
                // optimistically picks an intra-`__TEXT` base at the
                // *first* append (before the total payload size is known)
                // and bakes it into every emitted body / symbol address.
                // If the finished payload no longer fits a `__TEXT` free
                // region, an `__APPENDED` segment at that stale base would
                // overlap `__TEXT`, so we must rebase it above the mapped
                // range. This MUST happen before `commit_lifted_any`
                // resolves the lifted `__text`'s symbolic branch targets
                // (e.g. a trampoline `b <stub>`) against
                // `binary.container`'s symbol table — otherwise the
                // trampoline bakes in the OLD (now-unmapped) stub address
                // and the rebased binary SIGBUSes. The placement decision
                // reads only the *layout* (`__TEXT` extents, free regions,
                // max_vaddr_end), which the text commit does not change, so
                // it is safe to evaluate against the pre-commit container.
                //
                // Scalars are read out (and the immutable borrow dropped)
                // before taking `&mut binary.container` for the rebase, to
                // avoid overlapping borrows.
                if is_macho {
                    let (do_rebase, new_base) = match binary.container.macho_image.as_ref() {
                        Some(img) => {
                            // Intra-`__TEXT` placement is eligible iff no
                            // exports / library deps are queued and some
                            // `__TEXT` free region holds the whole payload —
                            // the same test the post-commit branch uses.
                            let intra_fits = appended.exports.is_empty()
                                && binary.pending_library_deps.is_empty()
                                && img
                                    .layout
                                    .text_free_regions()
                                    .iter()
                                    .any(|r| {
                                        appended.segment_vaddr >= r.vaddr
                                            && appended.segment_vaddr
                                                + appended.bytes.len() as u64
                                                <= r.vaddr + r.size
                                    });
                            let base_in_text = img
                                .layout
                                .segments
                                .iter()
                                .find(|s| s.name == "__TEXT")
                                .map(|t| {
                                    appended.segment_vaddr >= t.vmaddr
                                        && appended.segment_vaddr < t.vmaddr + t.vmsize
                                })
                                .unwrap_or(false);
                            if base_in_text && !intra_fits {
                                // Same safe-base computation as
                                // `pick_append_vaddr`'s Mach-O segment
                                // fallback: sit a fixed gap above the highest
                                // mapped vaddr, page-aligned.
                                const PAGE: u64 = 0x4000; // arm64 macOS page size
                                const GAP: u64 = 16 * PAGE;
                                let max_input_vaddr = img.layout.max_vaddr_end();
                                let new_base = ((max_input_vaddr + GAP + PAGE - 1)
                                    & !(PAGE - 1))
                                    .max(PAGE);
                                (true, new_base)
                            } else {
                                (false, 0)
                            }
                        }
                        None => (false, 0),
                    };
                    if do_rebase {
                        // Rebase against the very container whose symbol
                        // table `commit_lifted_any` reads below, so the
                        // lifted-text trampolines resolve to the rebased
                        // (new-base) stub addresses. After this,
                        // `appended.segment_vaddr` / `appended.bytes` are
                        // already at the new base for both the text commit
                        // and the later `__APPENDED` segment construction.
                        appended.rebase(new_base, &mut binary.container)?;
                    }
                }

                // Run the in-place layout/emit for the lifted
                // section (if any) so branch redirects to new
                // functions get folded against the
                // (already-updated) symbol table. If no section
                // was lifted, skip in-section rewriting — only
                // whole-binary edits land.
                let mut overrides = std::collections::HashMap::new();
                let updated = match text {
                    Some(text) => {
                        let (updated, output, section_id_for_override) =
                            commit_lifted_any(&text, &binary.container)?;
                        let _ = output; // emit output captured for section override below
                        let section_index = section_id_for_override.0;
                        overrides.insert(
                            section_index,
                            updated.sections[section_index].bytes.clone(),
                        );
                        updated
                    }
                    None => binary.container.clone(),
                };

                if matches!(binary.container.format, crate::container::BinaryFormat::Pe) {
                    let queued_unsupported = [
                        (!binary.pending_library_deps.is_empty(), "library dependencies"),
                        (!binary.pending_appended_init_slots.is_empty(), "initialisers"),
                        (binary.appended_writable.is_some(), "writable appended data"),
                    ]
                    .into_iter()
                    .find_map(|(queued, what)| queued.then_some(what));
                    return commit_pe_append(
                        &binary.appended_names.pe_code,
                        queued_unsupported,
                        &binary.section_overrides,
                        updated,
                        appended,
                    );
                }

                if is_macho {
                    // Caller-staged section_overrides (e.g. from
                    // text-edit commits above) are merged with
                    // the editor's queue so the writer applies
                    // them at original file offsets before
                    // splicing in the new segment.
                    let mut all_overrides: Vec<(usize, Vec<u8>)> = overrides
                        .into_iter()
                        .collect();
                    for (idx, bytes) in &binary.section_overrides {
                        all_overrides.push((*idx, bytes.clone()));
                    }

                    // Intra-`__TEXT` placement (Phase 6.5):
                    // when the appended bytes fit in a
                    // `__TEXT` free region, place them there
                    // without growing the load-command list.
                    // Required for App Store submissions
                    // (which reject dylibs with multiple R-X
                    // segments). Only available when no
                    // exports / library deps are queued —
                    // those need `__LINKEDIT`-shifting flows
                    // that the appended-segment path
                    // provides.
                    let macho_image = updated
                        .macho_image
                        .as_ref()
                        .ok_or(TextEditorError::AppendMissingElfImage)?;
                    let intra_text_eligible = appended.exports.is_empty()
                        && binary.pending_library_deps.is_empty()
                        && macho_image
                            .layout
                            .text_free_regions()
                            .iter()
                            .any(|r| {
                                appended.segment_vaddr >= r.vaddr
                                    && appended.segment_vaddr + appended.bytes.len() as u64
                                        <= r.vaddr + r.size
                            });
                    if intra_text_eligible {
                        let region = macho_image
                            .layout
                            .text_free_regions()
                            .into_iter()
                            .find(|r| {
                                appended.segment_vaddr >= r.vaddr
                                    && appended.segment_vaddr + appended.bytes.len() as u64
                                        <= r.vaddr + r.size
                            })
                            .unwrap();
                        let file_offset = region.file_offset
                            + (appended.segment_vaddr - region.vaddr);
                        let intra = crate::container::macho_writer::IntraTextAppend {
                            vaddr: appended.segment_vaddr,
                            file_offset,
                            bytes: appended.bytes,
                        };
                        let opts = crate::container::macho_writer::MachOWriteOptions {
                            sign,
                            raw_byte_overrides: binary.macho_raw_byte_overrides.clone(),
                            chained_fixups_blob: None,
                        };
                        return crate::container::macho_writer::write_with_intra_text_append_opts(
                            &updated, intra, &all_overrides, &opts,
                        )
                        .map_err(TextEditorError::from);
                    }

                    // The intra-`__TEXT` placement above didn't fire, so the
                    // payload doesn't fit a `__TEXT` free region. When the
                    // optimistic `pick_append_vaddr` base sits inside `__TEXT`,
                    // the payload was already rebased to a safe segment base
                    // above the mapped range at the START of this branch —
                    // BEFORE the lifted-text commit — so its trampolines
                    // resolve to the rebased stub addresses. By here,
                    // `appended.segment_vaddr` / `appended.bytes` (and the
                    // appended symbols in `updated`, derived from the rebased
                    // `binary.container`) already carry the new base; the
                    // `__APPENDED` segment is built directly from them with no
                    // further rebase.

                    // Phase 3+ append-segment fallback. Output
                    // will have an extra `__APPENDED` R-X
                    // segment, which works on macOS but won't
                    // pass App Store review.
                    //
                    // Phase 5: registered exports become
                    // MachOExportRequest entries the writer
                    // splices into LC_DYLD_EXPORTS_TRIE +
                    // LC_SYMTAB.
                    let macho_exports: Vec<crate::container::macho_writer::MachOExportRequest> =
                        appended
                            .exports
                            .iter()
                            .map(|exp| {
                                crate::container::macho_writer::MachOExportRequest {
                                    name: exp.name.clone(),
                                    vaddr: exp.vaddr,
                                }
                            })
                            .collect();
                    let mut segment = crate::container::macho_writer::AppendedSegment::new(
                        appended.segment_vaddr,
                        appended.bytes,
                    );
                    segment.segment_name = binary.appended_names.macho_segment.clone();
                    segment.section_name = binary.appended_names.macho_section.clone();
                    let opts = crate::container::macho_writer::MachOWriteOptions {
                        sign,
                        raw_byte_overrides: binary.macho_raw_byte_overrides.clone(),
                        chained_fixups_blob: None,
                    };
                    return crate::container::macho_writer::write_with_appended_segment_opts(
                        &updated,
                        segment,
                        &all_overrides,
                        &macho_exports,
                        &binary.pending_library_deps,
                        &opts,
                    )
                    .map_err(TextEditorError::from);
                }

                let mut image = updated
                    .elf_image
                    .as_ref()
                    .ok_or(TextEditorError::AppendMissingElfImage)?
                    .clone();

                // Apply any queued whole-section overrides
                // (e.g. .rela.dyn rewritten by add_initialiser).
                // Insert in order so later queues win on the same
                // section index.
                for (idx, bytes) in &binary.section_overrides {
                    overrides.insert(*idx, bytes.clone());
                }

                // If the segment will mix code (function bodies
                // already in `appended.bytes`) with data (rebuilt
                // dynsym/dynstr or relocated `.dynamic`), pad the
                // code prefix up to APPEND_PAGE_ALIGN here, BEFORE
                // any extension routine assigns vaddrs to data.
                // Reason: the writer emits two PT_LOADs for split
                // segments (Android refuses W+X), so code and
                // data must occupy disjoint pages. If we don't
                // pad here, the data extensions get vaddrs
                // computed from `appended.bytes.len()` (unpadded),
                // but the writer would then have to shift the
                // bytes in-file to reach a page boundary —
                // breaking the vaddr → file_offset mapping the
                // editor already baked into `.dynamic` tags.
                // Padding upfront keeps vaddrs and file offsets
                // in sync.
                let needs_split = !appended.bytes.is_empty()
                    && (!appended.exports.is_empty()
                        || !binary.pending_library_deps.is_empty()
                        || !binary.pending_appended_init_slots.is_empty());
                if needs_split {
                    let cur = appended.bytes.len() as u64;
                    let aligned = (cur
                        + crate::container::elf_writer::APPEND_PAGE_ALIGN
                        - 1)
                        & !(crate::container::elf_writer::APPEND_PAGE_ALIGN - 1);
                    let pad = (aligned - cur) as usize;
                    if pad > 0 {
                        // NOP-pad — same instruction (`nop`)
                        // mcforge emits elsewhere when it
                        // needs filler in executable regions.
                        let nop = [0x1fu8, 0x20, 0x03, 0xd5];
                        let mut padded = Vec::with_capacity(appended.bytes.len() + pad);
                        padded.extend_from_slice(&appended.bytes);
                        for _ in 0..(pad / 4) {
                            padded.extend_from_slice(&nop);
                        }
                        for _ in 0..(pad % 4) {
                            padded.push(0);
                        }
                        appended.bytes = padded;
                    }
                }

                // If exports or library dependencies were
                // registered, extend the dynsym family / dynstr
                // and pack the new copies into the appended
                // segment at the end.
                let needs_dynsym_dynstr_rebuild = !appended.exports.is_empty()
                    || !binary.pending_library_deps.is_empty();
                let mut segment_bytes = if !needs_dynsym_dynstr_rebuild {
                    appended.bytes.clone()
                } else {
                    BinaryState::extend_segment_for_exports(
                        appended.segment_vaddr,
                        &appended.bytes,
                        &appended.exports,
                        &binary.pending_library_deps,
                        &image,
                        &updated,
                        &mut overrides,
                    )?
                };
                // If add_initialiser(Append) was called, extend
                // the segment with a rebuilt .init_array (and
                // matching .rela.dyn) and stage the .dynamic
                // tag updates that point the loader at them.
                if !binary.pending_appended_init_slots.is_empty() {
                    segment_bytes = BinaryState::extend_segment_for_appended_init_slots(
                        appended.segment_vaddr,
                        segment_bytes,
                        &binary.pending_appended_init_slots,
                        &image,
                        &updated,
                        &mut overrides,
                    )?;
                }
                // Finalizer: if the staged `.dynamic` override
                // grew past the original section's byte length,
                // relocate `.dynamic` into the appended segment
                // and patch PT_DYNAMIC to point at it.
                segment_bytes = BinaryState::finalize_dynamic_size_or_relocate(
                    appended.segment_vaddr,
                    segment_bytes,
                    &mut image,
                    &updated,
                    &mut overrides,
                )?;
                // The first `appended.bytes.len()` bytes of the
                // segment are executable code (function bodies +
                // any page-padding the split branch above
                // inserted). `extend_segment_for_exports` and
                // friends append data after that. The writer uses
                // `code_len` to choose between a single PT_LOAD
                // (all-code or all-data) and a split (R+X over
                // the code prefix, R+W over the data suffix).
                // Android refuses W+X PT_LOADs, so any append
                // that mixes both must split.
                let original_code_len = appended.bytes.len() as u64;
                let no_executable_append = appended.exports.is_empty()
                    && appended.bytes.is_empty()
                    && binary.pending_appended_init_slots.is_empty();
                let mut segment = crate::container::elf_writer::AppendedSegment::new(
                    appended.segment_vaddr,
                    segment_bytes,
                );
                segment.section_name = binary.appended_names.code.clone();
                if no_executable_append {
                    use object::elf;
                    segment.p_flags = elf::PF_R | elf::PF_W;
                } else if original_code_len > 0
                    && (original_code_len as usize) < segment.bytes.len()
                {
                    // Mixed code + data — request a writer split.
                    segment.code_len = original_code_len;
                } else {
                    // Pure-code append (no exports/dyn rebuild).
                    use object::elf;
                    segment.p_flags = elf::PF_R | elf::PF_X;
                }
                let writable_seg = binary.appended_writable.as_ref().map(|w| {
                    crate::container::elf_writer::WritableSegment {
                        vaddr: w.segment_vaddr,
                        bytes: w.bytes.clone(),
                        section_name: binary.appended_names.writable.clone(),
                    }
                });
                crate::container::elf_writer::write_with_appended_segment_inner(
                    &updated, &image, segment, overrides, writable_seg,
                )
                .map_err(TextEditorError::from)
            }
        }
    }
}

/// Append `payload` to `segment_bytes` at the next `align`-aligned
/// offset and return the virtual address it lands at. Used by
/// [`TextEditor::extend_segment_for_exports`] to pack the four
/// rebuilt sections after the function bodies.
pub(super) fn pack(segment_bytes: &mut Vec<u8>, segment_vaddr: u64, payload: &[u8], align: u64) -> u64 {
    if align > 1 {
        let current = segment_bytes.len() as u64;
        let aligned = (current + align - 1) & !(align - 1);
        if aligned > current {
            segment_bytes.resize(aligned as usize, 0);
        }
    }
    let offset = segment_bytes.len() as u64;
    segment_bytes.extend_from_slice(payload);
    segment_vaddr + offset
}

/// Read a NUL-terminated name at `offset` in a string-table-style
/// byte slice. Returns an empty slice if the offset is out of
/// range or no NUL is found before the end (defensive — callers
/// should pass valid offsets).
pub(super) fn name_at_offset(strtab: &[u8], offset: u32) -> &[u8] {
    let offset = offset as usize;
    if offset >= strtab.len() {
        return &[];
    }
    match strtab[offset..].iter().position(|&b| b == 0) {
        Some(end) => &strtab[offset..offset + end],
        None => &[],
    }
}
