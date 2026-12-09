//! Running appended code at load time.

use super::*;

/// Where in the existing `.init_array` chain a freshly-appended
/// initialiser should be inserted, controlling whether it runs
/// before or after the library's own constructors.
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub enum InitialiserPosition {
    /// Hijack the *first* slot. The appended code runs before any
    /// other ctor in the library — including CRT helpers like
    /// `frame_dummy`. The original first-slot ctor still runs (the
    /// wrapper chain-tails to it), so the full set of original
    /// ctors fires; the appended code is just prepended at the
    /// front. Use this when "must run before everything" matters.
    First,
    /// Hijack the *last* slot. The appended code runs after every
    /// ctor preceding the last one (CRT helpers and any earlier
    /// user ctors), but before the very last user ctor — which the
    /// wrapper chain-tails to so it still runs. Slightly less
    /// invasive: most CRT setup has already happened. Default for
    /// callers who don't care about strict ordering.
    Last,
    /// Add a *brand-new* slot to the end of `.init_array` rather
    /// than hijacking an existing one. Use this when the input
    /// has no `.init_array`, or when you want to add an
    /// initialiser without disturbing any existing ctor's
    /// behaviour.
    ///
    /// Stage-B implementation: the new `.init_array` (originals
    /// plus one new slot) and the extended `.rela.dyn` (originals
    /// plus one new `R_AARCH64_RELATIVE`) are emitted in the
    /// appended segment, and `.dynamic` is patched to point at
    /// them via DT_INIT_ARRAY / DT_INIT_ARRAYSZ / DT_RELA /
    /// DT_RELASZ / DT_RELACOUNT. New tags are inserted into
    /// trailing DT_NULL slots — the input's `.dynamic` therefore
    /// needs at least two unused DT_NULL entries when no
    /// DT_INIT_ARRAY tag is already present (one if the tags
    /// already exist).
    ///
    /// No chain-back: the user `body` is registered as a ctor in
    /// its own right and runs after all original ctors complete.
    Append,
}

impl BinaryState {
    /// Append a function that runs at library load time, before
    /// any other code in the library is reachable from the host.
    ///
    /// **How it works.** ELF shared objects expose a list of
    /// constructor function pointers via the `.init_array`
    /// section, which the dynamic linker walks during `dlopen` /
    /// initial process startup. Each slot is an 8-byte pointer
    /// fixed up at load time by an `R_AARCH64_RELATIVE` entry in
    /// `.rela.dyn`. `add_initialiser` redirects one such slot
    /// (the first or last, per `position`) to a
    /// freshly-appended wrapper that:
    ///
    /// 1. saves the loader-supplied `(argc, argv, envp)`
    ///    arguments (`x0`/`x1`/`x2`) on the stack;
    /// 2. calls the user-supplied `body` as a regular function;
    /// 3. restores `(argc, argv, envp)`;
    /// 4. tail-calls the *original* constructor that the slot
    ///    pointed to (so existing init code still runs);
    /// 5. returns to the loader.
    ///
    /// The chain order within the hijacked slot is therefore
    /// "user code first, original ctor second" — RunBefore
    /// semantics. `position` controls which slot is hijacked:
    /// [`InitialiserPosition::First`] makes the appended code
    /// run before *every* other ctor in the library;
    /// [`InitialiserPosition::Last`] inserts it ahead of the
    /// final ctor only (CRT helpers and earlier user ctors run
    /// untouched, before the wrapper).
    ///
    /// `body` is a complete AArch64 function: it must include
    /// its own prologue, epilogue, and `ret`. The wrapper calls
    /// it with `bl`, so the body is treated as a leaf-style
    /// callee that may freely use any caller-saved registers.
    /// `x0`/`x1`/`x2` reaching the body carry the loader's
    /// `(argc, argv, envp)`; the body may ignore them.
    ///
    /// ## Limits (Stage A)
    ///
    /// - The input must already have a non-empty `.init_array`.
    ///   Synthesising `.init_array` from scratch (and growing
    ///   `.rela.dyn` / extending `.dynamic`) is Stage B.
    ///   Returns [`TextEditorError::NoExistingInitArray`]
    ///   otherwise.
    /// - We hijack a single slot per call (first or last). Other
    ///   slots run unchanged. Calling `add_initialiser` more
    ///   than once with the same position will hijack the same
    ///   slot twice, which works but produces a chain (each
    ///   call's wrapper tail-calls the previous wrapper) — for
    ///   most use cases, prefer one call per position.
    /// - The slot must be relocated by an `R_AARCH64_RELATIVE`
    ///   entry in `.rela.dyn`. Other relocation kinds (e.g.
    ///   IRELATIVE for ifuncs) return
    ///   [`TextEditorError::NoMatchingRelaDynEntry`].
    ///
    /// ## Returns
    ///
    /// The [`SymbolId`] of the user `body` function (not the
    /// wrapper). Callers can pass it to other editor methods if
    /// they want to call the same code from elsewhere.
    pub fn add_initialiser(
        &mut self,
        name: &str,
        body: Vec<A64Instruction>,
        position: InitialiserPosition,
    ) -> Result<SymbolId, TextEditorError> {
        self.check_isa::<Aarch64Isa>("add_initialiser")?;
        if body.is_empty() {
            return Err(TextEditorError::EmptyFunction(name.to_string()));
        }
        if !matches!(
            self.container.kind,
            crate::container::ContainerKind::SharedObject
                | crate::container::ContainerKind::Executable,
        ) {
            return Err(TextEditorError::AppendUnsupportedKind(self.container.kind));
        }

        // Mach-O dispatch: handled separately below since the
        // mechanics differ (no `.init_array` / `.rela.dyn`;
        // hijack works by patching `__init_offsets[0]` to
        // point at our wrapper, and the wrapper chain-tails to
        // the original ctor).
        if matches!(self.container.format, crate::container::BinaryFormat::Macho) {
            return self.add_initialiser_macho(name, body, position);
        }

        // Append branch: brand-new slot. No hijack, no
        // chain-back. Defer the heavy lifting to commit time —
        // we just register the user body and stash its vaddr.
        if matches!(position, InitialiserPosition::Append) {
            // Cheap up-front validation so failures surface
            // before we commit to mutating state. .rela.dyn
            // synthesis isn't yet supported, so the input must
            // already have one.
            if !self
                .container
                .sections
                .iter()
                .any(|s| s.name == ".rela.dyn")
            {
                return Err(TextEditorError::NoExistingRelaDyn);
            }
            // We need an ELF image to apply the eventual
            // `.dynamic` edit at commit time. DT_INIT_ARRAY /
            // DT_INIT_ARRAYSZ tag insertion (when absent) or
            // existing-tag updates (when present) happen then —
            // if `.dynamic` doesn't have trailing DT_NULL
            // room for any new tags, the writer relocates
            // `.dynamic` into the appended segment (rewriting
            // PT_DYNAMIC) instead of failing here. See
            // [`Self::extend_segment_for_grown_dynamic`].
            if self.container.elf_image.is_none() {
                return Err(TextEditorError::AppendMissingElfImage);
            }

            let body_name = format!("{name}__body");
            let user_body_id = self.add_function(&body_name, body)?;
            let user_body_vaddr = self.container.symbol(user_body_id).address;
            self.pending_appended_init_slots.push(user_body_vaddr);
            return Ok(user_body_id);
        }

        // First/Last branch: hijack an existing slot.
        // Locate the last .init_array slot's vaddr and the
        // matching R_AARCH64_RELATIVE entry's current addend
        // (= original constructor's runtime offset). All before
        // we touch anything mutable, so we can fail cleanly.
        let init_array_idx = self
            .container
            .sections
            .iter()
            .position(|s| s.name == ".init_array")
            .ok_or(TextEditorError::NoExistingInitArray)?;
        let init_array_section = &self.container.sections[init_array_idx];
        if init_array_section.bytes.len() < 8 {
            return Err(TextEditorError::NoExistingInitArray);
        }
        // .init_array entries are 8-byte function pointers.
        // Pick the slot to hijack based on `position`: First is
        // index 0, Last is the final 8-byte chunk.
        let slot_count = init_array_section.bytes.len() / 8;
        let slot_index = match position {
            InitialiserPosition::First => 0usize,
            InitialiserPosition::Last => slot_count - 1,
            InitialiserPosition::Append => unreachable!("handled above"),
        };
        let slot_offset_in_section = slot_index * 8;
        let slot_vaddr =
            init_array_section.address + slot_offset_in_section as u64;

        let rela_dyn_idx = self
            .container
            .sections
            .iter()
            .position(|s| s.name == ".rela.dyn")
            .ok_or(TextEditorError::NoMatchingRelaDynEntry {
                init_array_vaddr: slot_vaddr,
            })?;
        let rela_dyn_bytes = self.effective_section_bytes(rela_dyn_idx);
        // Each Elf64_Rela is 24 bytes: r_offset(8) + r_info(8) + r_addend(8).
        // We want the entry whose r_offset == slot_vaddr and
        // whose relocation type is R_AARCH64_RELATIVE (1027 / 0x403).
        const RELA_ENTRY_SIZE: usize = 24;
        const R_AARCH64_RELATIVE: u32 = 1027;
        let mut found_entry_offset: Option<usize> = None;
        let mut original_ctor_offset_addend: i64 = 0;
        for entry_off in (0..rela_dyn_bytes.len()).step_by(RELA_ENTRY_SIZE) {
            if entry_off + RELA_ENTRY_SIZE > rela_dyn_bytes.len() {
                break;
            }
            let r_offset = u64::from_le_bytes(
                rela_dyn_bytes[entry_off..entry_off + 8].try_into().unwrap(),
            );
            let r_info = u64::from_le_bytes(
                rela_dyn_bytes[entry_off + 8..entry_off + 16].try_into().unwrap(),
            );
            let r_addend = i64::from_le_bytes(
                rela_dyn_bytes[entry_off + 16..entry_off + 24].try_into().unwrap(),
            );
            // Lower 32 bits of r_info are the relocation type for
            // ELF64.
            let r_type = (r_info & 0xffff_ffff) as u32;
            if r_offset == slot_vaddr && r_type == R_AARCH64_RELATIVE {
                found_entry_offset = Some(entry_off);
                original_ctor_offset_addend = r_addend;
                break;
            }
        }
        let rela_entry_off = found_entry_offset.ok_or(
            TextEditorError::NoMatchingRelaDynEntry {
                init_array_vaddr: slot_vaddr,
            },
        )?;

        // The original ctor's runtime offset (from the addend)
        // equals its vaddr in the (un-relocated) .so — the
        // dynamic linker will compute `load_bias + addend` at
        // load time and `load_bias + Symbol.address` at runtime
        // for the original ctor, so they reconcile. Translate
        // the addend into a Symbol so the rewriter can fold
        // `bl Target::Symbol(...)` into a PC-relative branch
        // against the real function. The matching symbol must
        // already exist in the symbol table.
        let original_ctor_vaddr = original_ctor_offset_addend as u64;
        let original_ctor_id = self
            .container
            .symbols
            .iter()
            .find(|s| {
                s.kind == SymbolKind::Function
                    && !s.is_undefined
                    && s.address == original_ctor_vaddr
            })
            .map(|s| s.id)
            .ok_or_else(|| TextEditorError::SymbolNotFound(format!(
                "<original ctor at vaddr 0x{original_ctor_vaddr:x}>"
            )))?;

        // Step 1: register the user body via add_function. It's
        // an ordinary appended function with its own
        // prologue/epilogue.
        let body_name = format!("{name}__body");
        let user_body_id = self.add_function(&body_name, body)?;

        // Step 2: synthesise the wrapper. Builds a small fixed
        // sequence:
        //
        //   stp x29, x30, [sp, #-48]!
        //   stp x0,  x1,  [sp, #16]      ; preserve argc, argv
        //   str x2,       [sp, #32]      ; preserve envp
        //   mov x29, sp
        //   bl  user_body
        //   ldp x0,  x1,  [sp, #16]
        //   ldr x2,       [sp, #32]
        //   bl  original_ctor
        //   ldp x29, x30, [sp], #48
        //   ret
        //
        // bl user_body and bl original_ctor are symbolic so the
        // rewriter resolves their offsets against the wrapper's
        // final vaddr.
        use crate::isa::aarch64::DecodedOperand;
        use crate::rewrite::ir::RewriteOperand;
        // Templates here are fixed bit patterns we author
        // ourselves and validated up front (see verify-encodings
        // notes alongside this method); decoding can't fail in
        // practice. `expect` makes the assumption explicit
        // rather than burying it in a `From` impl that would
        // suggest decode failures are recoverable here.
        let template = |word: u32| -> A64Instruction {
            let decoded = aarch64::decode_instruction(0, word)
                .expect("static add_initialiser wrapper template must decode");
            A64Instruction {
                mnemonic: decoded.mnemonic,
                operands: decoded
                    .operands
                    .into_iter()
                    .map(RewriteOperand::Decoded)
                    .collect(),
                original_address: None,
                source_size: None,
                layout_size: None,
            }
        };
        let symbolic_bl = |word: u32, target: Target| -> Result<A64Instruction, TextEditorError> {
            let mut t = template(word);
            for op in t.operands.iter_mut() {
                if matches!(op, RewriteOperand::Decoded(DecodedOperand::BranchTarget(_))) {
                    *op = RewriteOperand::Branch(target);
                    return Ok(t);
                }
            }
            // BL template is supposed to have a BranchTarget; if
            // the table evolves and removes it, surface that
            // clearly rather than silently failing.
            Err(TextEditorError::Encode(EncodeError::Unimplemented {
                kind: "bl template has no BranchTarget operand to substitute",
            }))
        };

        let wrapper_body: Vec<A64Instruction> = vec![
            template(0xa9bd7bfd),                              // stp x29, x30, [sp, #-48]!
            template(0xa90107e0),                              // stp x0,  x1,  [sp, #16]
            template(0xf90013e2),                              // str x2,       [sp, #32]
            template(0x910003fd),                              // mov x29, sp
            symbolic_bl(0x94000000, Target::Symbol(user_body_id))?, // bl user_body
            template(0xa94107e0),                              // ldp x0,  x1,  [sp, #16]
            template(0xf94013e2),                              // ldr x2,       [sp, #32]
            symbolic_bl(0x94000000, Target::Symbol(original_ctor_id))?, // bl original_ctor
            template(0xa8c37bfd),                              // ldp x29, x30, [sp], #48
            template(0xd65f03c0),                              // ret
        ];
        let wrapper_name = format!("{name}__wrapper");
        let wrapper_id = self.add_function(&wrapper_name, wrapper_body)?;
        let wrapper_vaddr = self.container.symbol(wrapper_id).address;

        // Step 3: rewrite the matching .rela.dyn entry's addend
        // to point at our wrapper. The slot bytes themselves
        // don't need changing — R_AARCH64_RELATIVE writes
        // `load_bias + addend` into the slot at load time,
        // ignoring the slot's static contents.
        let mut new_rela_dyn = self.effective_section_bytes(rela_dyn_idx).to_vec();
        new_rela_dyn[rela_entry_off + 16..rela_entry_off + 24]
            .copy_from_slice(&(wrapper_vaddr as i64).to_le_bytes());
        self.section_overrides.push((rela_dyn_idx, new_rela_dyn));

        Ok(user_body_id)
    }

    /// Mach-O implementation of [`Self::add_initialiser`].
    /// Hijacks the existing `__init_offsets` slot (which
    /// modern macOS toolchains emit by default in lieu of
    /// `__mod_init_func`) to point at a freshly-appended
    /// wrapper that chain-tail-calls back to the original
    /// constructor.
    ///
    /// Limitations:
    ///
    /// - Only `InitialiserPosition::First` and `::Last` are
    ///   supported. They behave identically when the input
    ///   has only one ctor (the typical case for hand-written
    ///   Mach-O dylibs). `::Append` (brand-new slot)
    ///   isn't yet implemented — would need to grow
    ///   `__init_offsets` in place, which shifts subsequent
    ///   `__TEXT` content.
    /// - The input must already have a non-empty
    ///   `__init_offsets` section. Inputs without one
    ///   (e.g. legacy toolchains that emit `__mod_init_func`
    ///   instead) return [`TextEditorError::NoExistingInitArray`].
    pub(super) fn add_initialiser_macho(
        &mut self,
        name: &str,
        body: Vec<A64Instruction>,
        position: InitialiserPosition,
    ) -> Result<SymbolId, TextEditorError> {
        if matches!(position, InitialiserPosition::Append) {
            return Err(TextEditorError::Encode(EncodeError::Unimplemented {
                kind: "Mach-O add_initialiser(Append) not yet implemented",
            }));
        }
        let macho_image = self
            .container
            .macho_image
            .as_ref()
            .ok_or(TextEditorError::AppendMissingElfImage)?;

        // Find the `__init_offsets` section.
        let init_offsets_section = macho_image
            .layout
            .section("__TEXT", "__init_offsets")
            .ok_or(TextEditorError::NoExistingInitArray)?;
        if init_offsets_section.size < 4 {
            return Err(TextEditorError::NoExistingInitArray);
        }

        // Each entry is a u32 image-base-relative offset.
        let entry_count = (init_offsets_section.size / 4) as usize;
        let slot_index = match position {
            InitialiserPosition::First => 0,
            InitialiserPosition::Last => entry_count - 1,
            InitialiserPosition::Append => unreachable!(),
        };
        let slot_byte_offset = slot_index * 4;

        // Read the original ctor offset from the section bytes.
        // Find the matching neutral container section by
        // address — `__init_offsets` is the section at
        // init_offsets_section.vaddr in the container's
        // sections list.
        let container_section_idx = self
            .container
            .sections
            .iter()
            .position(|s| s.address == init_offsets_section.vaddr)
            .ok_or(TextEditorError::NoExistingInitArray)?;
        let original_offsets_bytes =
            self.container.sections[container_section_idx].bytes.clone();
        let mut original_offset_bytes = [0u8; 4];
        original_offset_bytes
            .copy_from_slice(&original_offsets_bytes[slot_byte_offset..slot_byte_offset + 4]);
        let original_ctor_offset = u32::from_le_bytes(original_offset_bytes) as u64;

        // The original ctor's image-base-relative offset.
        // Locate it in the container's symbol table by
        // address (Mach-O dylibs typically load at vaddr 0,
        // so image-base offset == vaddr).
        let original_ctor_id = self
            .container
            .symbols
            .iter()
            .find(|s| {
                s.kind == SymbolKind::Function
                    && !s.is_undefined
                    && s.address == original_ctor_offset
            })
            .map(|s| s.id)
            .ok_or_else(|| {
                TextEditorError::SymbolNotFound(format!(
                    "<original ctor at offset 0x{original_ctor_offset:x}>"
                ))
            })?;

        // Step 1: register the user body via add_function.
        let body_name = format!("{name}__body");
        let user_body_id = self.add_function(&body_name, body)?;

        // Step 2: synthesise the wrapper (same shape as ELF).
        // Wrapper preserves x0/x1/x2 across user_body since
        // dyld calls ctors with `(argc, argv, envp)` in those
        // registers.
        use crate::isa::aarch64::DecodedOperand;
        use crate::rewrite::ir::RewriteOperand;
        let template = |word: u32| -> A64Instruction {
            let decoded = aarch64::decode_instruction(0, word)
                .expect("static add_initialiser wrapper template must decode");
            A64Instruction {
                mnemonic: decoded.mnemonic,
                operands: decoded
                    .operands
                    .into_iter()
                    .map(RewriteOperand::Decoded)
                    .collect(),
                original_address: None,
                source_size: None,
                layout_size: None,
            }
        };
        let symbolic_bl = |word: u32, target: Target| -> Result<A64Instruction, TextEditorError> {
            let mut t = template(word);
            for op in t.operands.iter_mut() {
                if matches!(op, RewriteOperand::Decoded(DecodedOperand::BranchTarget(_))) {
                    *op = RewriteOperand::Branch(target);
                    return Ok(t);
                }
            }
            Err(TextEditorError::Encode(EncodeError::Unimplemented {
                kind: "bl template has no BranchTarget operand to substitute",
            }))
        };
        let wrapper_body: Vec<A64Instruction> = vec![
            template(0xa9bd7bfd),                                       // stp x29, x30, [sp, #-48]!
            template(0xa90107e0),                                       // stp x0,  x1,  [sp, #16]
            template(0xf90013e2),                                       // str x2,       [sp, #32]
            template(0x910003fd),                                       // mov x29, sp
            symbolic_bl(0x94000000, Target::Symbol(user_body_id))?,     // bl user_body
            template(0xa94107e0),                                       // ldp x0,  x1,  [sp, #16]
            template(0xf94013e2),                                       // ldr x2,       [sp, #32]
            symbolic_bl(0x94000000, Target::Symbol(original_ctor_id))?, // bl original_ctor
            template(0xa8c37bfd),                                       // ldp x29, x30, [sp], #48
            template(0xd65f03c0),                                       // ret
        ];
        let wrapper_name = format!("{name}__wrapper");
        let wrapper_id = self.add_function(&wrapper_name, wrapper_body)?;
        let wrapper_vaddr = self.container.symbol(wrapper_id).address;

        // Step 3: override the __init_offsets slot bytes to
        // point at our wrapper. The section override is
        // same-length (4 bytes), so it lands in place via the
        // Mach-O writer's existing section_overrides path.
        let mut new_init_offsets = original_offsets_bytes;
        new_init_offsets[slot_byte_offset..slot_byte_offset + 4]
            .copy_from_slice(&(wrapper_vaddr as u32).to_le_bytes());
        self.section_overrides
            .push((container_section_idx, new_init_offsets));

        Ok(user_body_id)
    }

    /// Build a fresh `.init_array` and matching `.rela.dyn` in
    /// the appended segment for callers that asked for new
    /// initialiser slots via [`InitialiserPosition::Append`].
    ///
    /// Steps:
    /// 1. Read the existing `.init_array` (may be empty/absent)
    ///    and the existing `.rela.dyn` (must be present).
    /// 2. Concatenate existing init_array entries with one new
    ///    8-byte zero slot per pending entry, place the result
    ///    in the segment. The slot's static contents don't
    ///    matter — `R_AARCH64_RELATIVE` writes
    ///    `load_bias + addend` at load time.
    /// 3. Build a new `.rela.dyn` by:
    ///    - copying every entry from the source `.rela.dyn`,
    ///      translating any `r_offset` that pointed at the
    ///      original `.init_array` to the equivalent offset in
    ///      the new `.init_array` (slots that previously sat
    ///      inside the original section are now at the new
    ///      vaddr);
    ///    - appending one new `R_AARCH64_RELATIVE` entry for
    ///      each pending slot, addend = the body's vaddr.
    ///    Place the result in the segment.
    /// 4. Override `.dynamic` to:
    ///    - add `DT_INIT_ARRAY` / `DT_INIT_ARRAYSZ` if absent,
    ///      or update them if present;
    ///    - update `DT_RELA` / `DT_RELASZ` / `DT_RELACOUNT`
    ///      to point at the new `.rela.dyn`.
    pub(super) fn extend_segment_for_appended_init_slots(
        segment_vaddr: u64,
        existing_segment_bytes: Vec<u8>,
        pending_slots: &[u64],
        image: &crate::container::ElfImage,
        container: &Container,
        overrides: &mut std::collections::HashMap<usize, Vec<u8>>,
    ) -> Result<Vec<u8>, TextEditorError> {
        use crate::container::dynsym_extension as dx;
        use object::elf::*;

        // .rela.dyn must exist (Stage-B limit).
        let rela_dyn_idx = container
            .sections
            .iter()
            .position(|s| s.name == ".rela.dyn")
            .ok_or(TextEditorError::NoExistingRelaDyn)?;

        // The original .rela.dyn bytes — use the override if a
        // hijack-path call already staged one, otherwise the
        // section's source bytes.
        let original_rela_dyn = overrides
            .get(&rela_dyn_idx)
            .cloned()
            .unwrap_or_else(|| container.sections[rela_dyn_idx].bytes.clone());

        // Original .init_array section, if present. Empty Vec
        // when absent — we can still synthesise a fresh
        // .init_array entirely.
        let original_init_array_section = container
            .sections
            .iter()
            .find(|s| s.name == ".init_array");
        let original_init_array_bytes: Vec<u8> = original_init_array_section
            .map(|s| s.bytes.clone())
            .unwrap_or_default();
        let original_init_array_vaddr = original_init_array_section
            .map(|s| s.address)
            .unwrap_or(0);
        let original_init_array_len = original_init_array_bytes.len() as u64;

        // Build new .init_array bytes: original + one 8-byte
        // zero slot per pending entry. The result will be
        // placed in the segment; its eventual vaddr is computed
        // after we pack.
        let mut new_init_array_bytes = original_init_array_bytes.clone();
        let added_slot_count = pending_slots.len();
        for _ in 0..added_slot_count {
            new_init_array_bytes.extend_from_slice(&0u64.to_le_bytes());
        }

        // Pack .init_array into the segment first so we know
        // its vaddr before we build .rela.dyn.
        let mut segment_bytes = existing_segment_bytes;
        let new_init_array_vaddr =
            pack(&mut segment_bytes, segment_vaddr, &new_init_array_bytes, 8);
        let new_init_array_size = new_init_array_bytes.len() as u64;

        // Build new .rela.dyn:
        //   - decode each source entry, translating r_offset if
        //     it falls inside the original .init_array;
        //   - INSERT new R_AARCH64_RELATIVE entries within the
        //     leading-RELATIVE block (where DT_RELACOUNT
        //     terminates) so the contiguous-RELATIVE invariant
        //     is preserved. Loaders rely on this: with
        //     `DT_RELACOUNT = N`, the first N entries must all
        //     be RELATIVE. Inserting at the back would push
        //     non-RELATIVE entries inside the RELATIVE prefix.
        const RELA_ENTRY_SIZE: usize = 24;
        const R_AARCH64_RELATIVE: u32 = 1027;
        // Decode source entries first.
        let mut decoded: Vec<(u64, u64, i64)> = Vec::new();
        for entry_off in (0..original_rela_dyn.len()).step_by(RELA_ENTRY_SIZE) {
            if entry_off + RELA_ENTRY_SIZE > original_rela_dyn.len() {
                break;
            }
            let mut r_offset = u64::from_le_bytes(
                original_rela_dyn[entry_off..entry_off + 8]
                    .try_into()
                    .unwrap(),
            );
            let r_info = u64::from_le_bytes(
                original_rela_dyn[entry_off + 8..entry_off + 16]
                    .try_into()
                    .unwrap(),
            );
            let r_addend = i64::from_le_bytes(
                original_rela_dyn[entry_off + 16..entry_off + 24]
                    .try_into()
                    .unwrap(),
            );
            if original_init_array_len > 0
                && r_offset >= original_init_array_vaddr
                && r_offset < original_init_array_vaddr + original_init_array_len
            {
                let delta = r_offset - original_init_array_vaddr;
                r_offset = new_init_array_vaddr + delta;
            }
            decoded.push((r_offset, r_info, r_addend));
        }
        // Build the new entries to insert (one per pending
        // slot). Slot vaddrs land at the end of the new
        // .init_array (after the originals), in pending_slots
        // order.
        let new_slots_first_vaddr = new_init_array_vaddr + original_init_array_len;
        let mut new_relative_entries: Vec<(u64, u64, i64)> = Vec::with_capacity(added_slot_count);
        for (i, &body_vaddr) in pending_slots.iter().enumerate() {
            let slot_vaddr = new_slots_first_vaddr + (i as u64) * 8;
            new_relative_entries.push((slot_vaddr, R_AARCH64_RELATIVE as u64, body_vaddr as i64));
        }
        // Insert position: just after the last RELATIVE entry
        // in the source. The source's leading RELATIVE block
        // ends at index `relacount`; we insert the new
        // RELATIVE entries there. Anything after stays put.
        let original_relacount_usize = image
            .dynamic
            .iter()
            .find(|e| e.tag == DT_RELACOUNT as u64)
            .map(|e| e.value as usize)
            .unwrap_or(decoded.len()); // if no RELACOUNT, treat all as RELATIVE
        let mut combined: Vec<(u64, u64, i64)> =
            Vec::with_capacity(decoded.len() + new_relative_entries.len());
        combined.extend(decoded.iter().take(original_relacount_usize).copied());
        combined.extend(new_relative_entries.into_iter());
        combined.extend(decoded.iter().skip(original_relacount_usize).copied());

        let mut new_rela_dyn = Vec::with_capacity(combined.len() * RELA_ENTRY_SIZE);
        for (r_offset, r_info, r_addend) in &combined {
            new_rela_dyn.extend_from_slice(&r_offset.to_le_bytes());
            new_rela_dyn.extend_from_slice(&r_info.to_le_bytes());
            new_rela_dyn.extend_from_slice(&r_addend.to_le_bytes());
        }

        // Pack new .rela.dyn into the segment.
        let new_rela_dyn_vaddr = pack(&mut segment_bytes, segment_vaddr, &new_rela_dyn, 8);
        let new_rela_dyn_size = new_rela_dyn.len() as u64;
        // DT_RELACOUNT is "number of leading R_AARCH64_RELATIVE
        // entries". The source RELACOUNT counts all relative
        // entries from the source's leading run; new entries
        // we append are also RELATIVE so they extend that run
        // (the runtime linker just iterates the count).
        let original_relacount = image
            .dynamic
            .iter()
            .find(|e| e.tag == DT_RELACOUNT as u64)
            .map(|e| e.value)
            .unwrap_or(0);
        let new_relacount = original_relacount + added_slot_count as u64;

        // Update or insert .dynamic tags. If the dynsym/deps
        // path already staged a .dynamic override, chain off
        // that — otherwise we'd lose its DT_NEEDED additions
        // when we re-encode from `image.dynamic`.
        let dynamic_index = container
            .sections
            .iter()
            .position(|s| s.name == ".dynamic")
            .ok_or(TextEditorError::AppendMissingElfImage)?;
        let starting_dynamic: Vec<crate::container::DynamicEntry> = match overrides.get(&dynamic_index) {
            Some(bytes) => dx::parse_dynamic(bytes, container.is_64())?,
            None => image.dynamic.clone(),
        };
        let has_init_array_tag = starting_dynamic
            .iter()
            .any(|e| e.tag == DT_INIT_ARRAY as u64);
        let updates: &[(u64, u64)] = &[
            (DT_RELA as u64, new_rela_dyn_vaddr),
            (DT_RELASZ as u64, new_rela_dyn_size),
            (DT_RELACOUNT as u64, new_relacount),
            // If the tags exist, update them; if not, the
            // update_dynamic_tags helper passes through, and the
            // insert step below adds them.
            (DT_INIT_ARRAY as u64, new_init_array_vaddr),
            (DT_INIT_ARRAYSZ as u64, new_init_array_size),
        ];
        let mut new_dynamic_entries = dx::update_dynamic_tags(&starting_dynamic, updates);
        if !has_init_array_tag {
            // Use the growing variant: if the original
            // `.dynamic` doesn't have trailing-DT_NULL room for
            // these additions, the finalizer in
            // `commit_to_bytes` relocates `.dynamic` into the
            // appended segment and patches PT_DYNAMIC.
            let additions = &[
                (DT_INIT_ARRAY as u64, new_init_array_vaddr),
                (DT_INIT_ARRAYSZ as u64, new_init_array_size),
            ];
            new_dynamic_entries =
                dx::insert_dynamic_tags_growing(&new_dynamic_entries, additions);
        }
        let new_dynamic_bytes = dx::encode_dynamic(&new_dynamic_entries, container.is_64());
        overrides.insert(dynamic_index, new_dynamic_bytes);

        // We've placed a new .rela.dyn in the appended segment
        // and pointed DT_RELA at it; the original section bytes
        // become orphaned (the loader walks via DT_RELA, by
        // virtual address). Drop any prior in-place override
        // for .rela.dyn — keeping it would write its bytes at
        // the original file offset which the loader no longer
        // reads, but it's also confusing for any tools that
        // read the section header.
        //
        // Actually, we want to leave the section bytes alone
        // *unless* a Stage-A hijack also staged .rela.dyn
        // changes. The hijack-path edit modified an addend at
        // the original .init_array slot vaddr, but we've now
        // moved .init_array to a new vaddr. Keeping the old
        // override would point a relative reloc at an obsolete
        // vaddr — harmless (loader doesn't read that .rela.dyn
        // any more) but messy.
        //
        // For simplicity: if both Append and a hijack path ran
        // in the same commit, the hijack already wrote into
        // the *original* rela.dyn bytes which we copied into
        // `original_rela_dyn` above and translated through to
        // the new section. So the override has already been
        // honoured. We can safely drop the standalone override
        // for .rela.dyn since we're providing a more
        // up-to-date one inside the segment.
        overrides.remove(&rela_dyn_idx);

        Ok(segment_bytes)
    }
}
