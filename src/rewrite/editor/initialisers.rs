//! Running appended code at load time.

use super::*;

/// Where in the existing `.init_array` chain a freshly-appended
/// initialiser should be inserted, controlling whether it runs
/// before or after the library's own constructors.
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
#[non_exhaustive]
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
    /// The new `.init_array` (originals plus one new slot) and extended
    /// relocation table are emitted in the appended segment. ELF64 uses
    /// `.rela.dyn` / `R_AARCH64_RELATIVE` and DT_RELA / DT_RELASZ /
    /// DT_RELACOUNT; ELF32 ARMv7 uses `.rel.dyn` / `R_ARM_RELATIVE` and
    /// DT_REL / DT_RELSZ / DT_RELCOUNT. DT_INIT_ARRAY / DT_INIT_ARRAYSZ
    /// are updated in both formats. When `.dynamic` lacks spare trailing
    /// DT_NULL entries for new tags, commit relocates it and retargets
    /// PT_DYNAMIC.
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
    /// initial process startup. ELF64 slots are 8-byte pointers fixed up by
    /// `R_AARCH64_RELATIVE` entries in `.rela.dyn`; ELF32 ARMv7 slots are
    /// 4-byte implicit addends fixed up by `R_ARM_RELATIVE` entries in
    /// `.rel.dyn`. `add_initialiser` redirects one slot (the first or last,
    /// per `position`) to a freshly-appended wrapper that:
    ///
    /// 1. saves the loader-supplied argument registers (`x0`–`x2` on
    ///    AArch64, `r0`–`r2` on ARMv7) and its return address;
    /// 2. calls the user-supplied `body` as a regular function;
    /// 3. restores the argument registers;
    /// 4. calls the *original* constructor so existing init code still runs;
    /// 5. returns to the loader.
    ///
    /// ARMv7 wrappers use same-mode BL or interworking BLX as required by
    /// the original constructor's Thumb bit.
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
    /// `body` is a complete function in the container's instruction set
    /// (AArch64, ARM, or Thumb): it must include its own prologue, epilogue,
    /// and return. The wrapper calls it with BL, so the body may freely use
    /// caller-saved registers but must obey the platform callee-saved rules.
    /// The loader's argument registers reach the body unchanged.
    ///
    /// ## Limits for `First` / `Last`
    ///
    /// - The input must already have a non-empty `.init_array`; use
    ///   [`InitialiserPosition::Append`] to synthesise or extend one.
    ///   Returns [`EditError::NoExistingInitArray`] otherwise.
    /// - We hijack a single slot per call (first or last). Other
    ///   slots run unchanged. Calling `add_initialiser` more
    ///   than once with the same position will hijack the same
    ///   slot twice, which works but produces a chain (each
    ///   call's wrapper tail-calls the previous wrapper) — for
    ///   most use cases, prefer one call per position.
    /// - The slot must be relocated by an `R_AARCH64_RELATIVE` entry in
    ///   `.rela.dyn` (ELF64) or an `R_ARM_RELATIVE` entry in `.rel.dyn`
    ///   (ELF32 ARMv7). Other relocation kinds return
    ///   [`EditError::NoMatchingRelaDynEntry`] or
    ///   [`EditError::NoMatchingRelDynEntry`].
    ///
    /// ## Returns
    ///
    /// The [`SymbolId`] of the user `body` function (not the
    /// wrapper). Callers can pass it to other editor methods if
    /// they want to call the same code from elsewhere.
    pub fn add_initialiser<I: RewriteBackend>(
        &mut self,
        name: &str,
        body: Vec<RewriteInstruction<I>>,
        position: InitialiserPosition,
    ) -> Result<SymbolId, EditError> {
        use std::any::{Any, TypeId};

        self.check_isa::<I>("add_initialiser")?;
        if TypeId::of::<I>() == TypeId::of::<Aarch64Isa>() {
            let body: Box<dyn Any> = Box::new(body);
            let body = *body
                .downcast::<Vec<A64Instruction>>()
                .expect("AArch64 TypeId matches the body instruction type");
            return self.add_initialiser_aarch64(name, body, position);
        }
        if TypeId::of::<I>() == TypeId::of::<ArmIsa>()
            || TypeId::of::<I>() == TypeId::of::<ThumbIsa>()
        {
            return self.add_initialiser_armv7(name, body, position);
        }
        Err(EditError::UnsupportedInstructionSet {
            operation: "add_initialiser",
            instruction_set: std::any::type_name::<I>(),
        })
    }

    fn add_initialiser_aarch64(
        &mut self,
        name: &str,
        body: Vec<A64Instruction>,
        position: InitialiserPosition,
    ) -> Result<SymbolId, EditError> {
        if body.is_empty() {
            return Err(EditError::EmptyFunction(name.to_string()));
        }
        if !matches!(
            self.container.kind,
            crate::container::ContainerKind::SharedObject
                | crate::container::ContainerKind::Executable,
        ) {
            return Err(EditError::AppendUnsupportedKind(self.container.kind));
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
                return Err(EditError::NoExistingRelaDyn);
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
                return Err(EditError::AppendMissingElfImage);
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
            .ok_or(EditError::NoExistingInitArray)?;
        let init_array_section = &self.container.sections[init_array_idx];
        if init_array_section.bytes.len() < 8 {
            return Err(EditError::NoExistingInitArray);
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
        let slot_vaddr = init_array_section.address + slot_offset_in_section as u64;

        let rela_dyn_idx = self
            .container
            .sections
            .iter()
            .position(|s| s.name == ".rela.dyn")
            .ok_or(EditError::NoMatchingRelaDynEntry {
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
            let r_offset =
                u64::from_le_bytes(rela_dyn_bytes[entry_off..entry_off + 8].try_into().unwrap());
            let r_info = u64::from_le_bytes(
                rela_dyn_bytes[entry_off + 8..entry_off + 16]
                    .try_into()
                    .unwrap(),
            );
            let r_addend = i64::from_le_bytes(
                rela_dyn_bytes[entry_off + 16..entry_off + 24]
                    .try_into()
                    .unwrap(),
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
        let rela_entry_off = found_entry_offset.ok_or(EditError::NoMatchingRelaDynEntry {
            init_array_vaddr: slot_vaddr,
        })?;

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
            .ok_or_else(|| {
                EditError::SymbolNotFound(format!(
                    "<original ctor at vaddr 0x{original_ctor_vaddr:x}>"
                ))
            })?;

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
        let wrapper_body = initialiser_wrapper(user_body_id, original_ctor_id);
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

    /// ELF32 ARMv7 implementation. REL relocations store their addend in
    /// the `.init_array` slot itself, so hijacking updates the slot rather
    /// than the relocation entry. Function pointers carry Thumb mode in bit
    /// zero; direct branch targets always use the real (bit-clear) address.
    fn add_initialiser_armv7<I: RewriteBackend>(
        &mut self,
        name: &str,
        body: Vec<RewriteInstruction<I>>,
        position: InitialiserPosition,
    ) -> Result<SymbolId, EditError> {
        use std::any::TypeId;

        let wrapper_is_thumb = TypeId::of::<I>() == TypeId::of::<ThumbIsa>();
        if body.is_empty() {
            return Err(EditError::EmptyFunction(name.to_string()));
        }
        if !matches!(
            self.container.kind,
            crate::container::ContainerKind::SharedObject
                | crate::container::ContainerKind::Executable,
        ) {
            return Err(EditError::AppendUnsupportedKind(self.container.kind));
        }
        if self.container.format != crate::container::BinaryFormat::Elf {
            return Err(EditError::InitialiserUnsupportedFormat(
                self.container.format,
            ));
        }

        if matches!(position, InitialiserPosition::Append) {
            let rel_dyn_idx = self
                .container
                .sections
                .iter()
                .position(|section| section.name == ".rel.dyn")
                .ok_or(EditError::NoExistingRelDyn)?;
            validate_elf32_rel_dyn(&self.container, rel_dyn_idx)?;
            let body_name = format!("{name}__body");
            let user_body_id = self.add_function(&body_name, body)?;
            let body_vaddr = self.container.symbol(user_body_id).address & !1u64;
            let encoded_body = body_vaddr | u64::from(wrapper_is_thumb);
            self.pending_appended_init_slots.push(encoded_body);
            return Ok(user_body_id);
        }

        let init_array_idx = self
            .container
            .sections
            .iter()
            .position(|section| section.name == ".init_array")
            .ok_or(EditError::NoExistingInitArray)?;
        let init_array_bytes = self.effective_section_bytes(init_array_idx).to_vec();
        if init_array_bytes.len() < 4 {
            return Err(EditError::NoExistingInitArray);
        }
        if !init_array_bytes.len().is_multiple_of(4) {
            return Err(EditError::MalformedInitialiserSection(
                ".init_array length is not a multiple of four",
            ));
        }
        let slot_count = init_array_bytes.len() / 4;
        let slot_index = match position {
            InitialiserPosition::First => 0,
            InitialiserPosition::Last => slot_count - 1,
            InitialiserPosition::Append => unreachable!("handled above"),
        };
        let slot_offset = slot_index * 4;
        let slot_vaddr = self.container.sections[init_array_idx].address + slot_offset as u64;
        let original_ctor_encoded = u32::from_le_bytes(
            init_array_bytes[slot_offset..slot_offset + 4]
                .try_into()
                .expect("four-byte initialiser slot"),
        ) as u64;
        let original_ctor_vaddr = original_ctor_encoded & !1u64;

        // As on AArch64, require a defined function symbol for the original
        // target. Compare real addresses so a repeated hijack of an appended
        // Thumb wrapper (whose neutral symbol keeps the real, even VA) works.
        if !self.container.symbols.iter().any(|symbol| {
            symbol.kind == SymbolKind::Function
                && !symbol.is_undefined
                && symbol.address & !1u64 == original_ctor_vaddr
        }) {
            return Err(EditError::SymbolNotFound(format!(
                "<original ctor at encoded vaddr 0x{original_ctor_encoded:x}>"
            )));
        }

        let rel_dyn_idx = self
            .container
            .sections
            .iter()
            .position(|section| section.name == ".rel.dyn")
            .ok_or(EditError::NoMatchingRelDynEntry {
                init_array_vaddr: slot_vaddr,
            })?;
        validate_elf32_rel_dyn(&self.container, rel_dyn_idx)?;
        let rel_dyn_bytes = self.effective_section_bytes(rel_dyn_idx);
        const REL_ENTRY_SIZE: usize = 8;
        const R_ARM_RELATIVE: u32 = 23;
        if !rel_dyn_bytes.len().is_multiple_of(REL_ENTRY_SIZE) {
            return Err(EditError::MalformedInitialiserSection(
                ".rel.dyn length is not a multiple of eight",
            ));
        }
        let mut found = false;
        for entry in rel_dyn_bytes.as_chunks::<REL_ENTRY_SIZE>().0 {
            let r_offset = u32::from_le_bytes(entry[0..4].try_into().unwrap()) as u64;
            let r_info = u32::from_le_bytes(entry[4..8].try_into().unwrap());
            let r_type = r_info & 0xff;
            let r_sym = r_info >> 8;
            if r_offset == slot_vaddr && r_type == R_ARM_RELATIVE && r_sym == 0 {
                found = true;
                break;
            }
        }
        if !found {
            return Err(EditError::NoMatchingRelDynEntry {
                init_array_vaddr: slot_vaddr,
            });
        }

        let body_name = format!("{name}__body");
        let user_body_id = self.add_function(&body_name, body)?;
        let user_body_vaddr = self.container.symbol(user_body_id).address & !1u64;
        let wrapper = armv7_initialiser_wrapper::<I>(
            user_body_vaddr,
            original_ctor_encoded,
            wrapper_is_thumb,
        );
        let wrapper_name = format!("{name}__wrapper");
        let wrapper_id = self.add_function_from_plan(&wrapper_name, wrapper)?;
        let wrapper_vaddr = self.container.symbol(wrapper_id).address & !1u64;
        let encoded_wrapper = wrapper_vaddr | u64::from(wrapper_is_thumb);
        let encoded_wrapper = u32::try_from(encoded_wrapper).map_err(|_| {
            EditError::MalformedInitialiserSection(
                "an ELF32 wrapper address does not fit in four bytes",
            )
        })?;

        let mut new_init_array = init_array_bytes;
        new_init_array[slot_offset..slot_offset + 4]
            .copy_from_slice(&encoded_wrapper.to_le_bytes());
        self.section_overrides
            .push((init_array_idx, new_init_array));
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
    ///   instead) return [`EditError::NoExistingInitArray`].
    pub(super) fn add_initialiser_macho(
        &mut self,
        name: &str,
        body: Vec<A64Instruction>,
        position: InitialiserPosition,
    ) -> Result<SymbolId, EditError> {
        if matches!(position, InitialiserPosition::Append) {
            return Err(EditError::MachoUnsupported(
                "add_initialiser with InitialiserPosition::Append".into(),
            ));
        }
        let macho_image = self
            .container
            .macho_image
            .as_ref()
            .ok_or(EditError::AppendMissingMachoImage)?;

        // Find the `__init_offsets` section.
        let init_offsets_section = macho_image
            .layout
            .section("__TEXT", "__init_offsets")
            .ok_or(EditError::NoExistingInitArray)?;
        if init_offsets_section.size < 4 {
            return Err(EditError::NoExistingInitArray);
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
            .ok_or(EditError::NoExistingInitArray)?;
        let original_offsets_bytes = self.container.sections[container_section_idx].bytes.clone();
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
                EditError::SymbolNotFound(format!(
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
        let wrapper_body = initialiser_wrapper(user_body_id, original_ctor_id);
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
    ///      Place the result in the segment.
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
    ) -> Result<Vec<u8>, EditError> {
        use crate::container::dynsym_extension as dx;
        use object::elf::*;

        if container.architecture == Architecture::Arm {
            return Self::extend_segment_for_appended_init_slots_elf32(
                segment_vaddr,
                existing_segment_bytes,
                pending_slots,
                image,
                container,
                overrides,
            );
        }

        // .rela.dyn must exist (Stage-B limit).
        let rela_dyn_idx = container
            .sections
            .iter()
            .position(|s| s.name == ".rela.dyn")
            .ok_or(EditError::NoExistingRelaDyn)?;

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
        let original_init_array_section =
            container.sections.iter().find(|s| s.name == ".init_array");
        let original_init_array_bytes: Vec<u8> = original_init_array_section
            .map(|s| s.bytes.clone())
            .unwrap_or_default();
        let original_init_array_vaddr = original_init_array_section.map(|s| s.address).unwrap_or(0);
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
        combined.extend(new_relative_entries);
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
            .ok_or(EditError::AppendMissingElfImage)?;
        let starting_dynamic: Vec<crate::container::DynamicEntry> =
            match overrides.get(&dynamic_index) {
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
            new_dynamic_entries = dx::insert_dynamic_tags_growing(&new_dynamic_entries, additions);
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

    /// ELF32 counterpart to the ELF64 append builder. `.init_array` slots
    /// are four-byte implicit REL addends and `.rel.dyn` entries are eight-byte
    /// `Elf32_Rel` records. New slot bytes therefore contain the encoded body
    /// address (including the Thumb bit), not zero.
    fn extend_segment_for_appended_init_slots_elf32(
        segment_vaddr: u64,
        existing_segment_bytes: Vec<u8>,
        pending_slots: &[u64],
        image: &crate::container::ElfImage,
        container: &Container,
        overrides: &mut std::collections::HashMap<usize, Vec<u8>>,
    ) -> Result<Vec<u8>, EditError> {
        use crate::container::dynsym_extension as dx;
        use object::elf::*;

        const REL_ENTRY_SIZE: usize = 8;
        const R_ARM_RELATIVE: u32 = 23;
        let rel_dyn_idx = container
            .sections
            .iter()
            .position(|section| section.name == ".rel.dyn")
            .ok_or(EditError::NoExistingRelDyn)?;
        validate_elf32_rel_dyn(container, rel_dyn_idx)?;
        let original_rel_dyn = overrides
            .get(&rel_dyn_idx)
            .cloned()
            .unwrap_or_else(|| container.sections[rel_dyn_idx].bytes.clone());
        if !original_rel_dyn.len().is_multiple_of(REL_ENTRY_SIZE) {
            return Err(EditError::MalformedInitialiserSection(
                ".rel.dyn length is not a multiple of eight",
            ));
        }

        let original_init_array_idx = container
            .sections
            .iter()
            .position(|section| section.name == ".init_array");
        let original_init_array_bytes = match original_init_array_idx {
            Some(index) => overrides
                .get(&index)
                .cloned()
                .unwrap_or_else(|| container.sections[index].bytes.clone()),
            None => Vec::new(),
        };
        if !original_init_array_bytes.len().is_multiple_of(4) {
            return Err(EditError::MalformedInitialiserSection(
                ".init_array length is not a multiple of four",
            ));
        }
        let original_init_array_vaddr = original_init_array_idx
            .map(|index| container.sections[index].address)
            .unwrap_or(0);
        let original_init_array_len = original_init_array_bytes.len() as u64;

        let mut new_init_array_bytes = original_init_array_bytes.clone();
        for &encoded_body in pending_slots {
            let encoded_body = u32::try_from(encoded_body).map_err(|_| {
                EditError::MalformedInitialiserSection(
                    "an ELF32 constructor address does not fit in four bytes",
                )
            })?;
            new_init_array_bytes.extend_from_slice(&encoded_body.to_le_bytes());
        }
        let mut segment_bytes = existing_segment_bytes;
        let new_init_array_vaddr =
            pack(&mut segment_bytes, segment_vaddr, &new_init_array_bytes, 4);
        let new_init_array_size = new_init_array_bytes.len() as u64;

        let mut decoded: Vec<(u32, u32)> = Vec::with_capacity(original_rel_dyn.len() / 8);
        for entry in original_rel_dyn.as_chunks::<REL_ENTRY_SIZE>().0 {
            let mut r_offset = u32::from_le_bytes(entry[0..4].try_into().unwrap());
            let r_info = u32::from_le_bytes(entry[4..8].try_into().unwrap());
            let offset64 = r_offset as u64;
            if original_init_array_len > 0
                && offset64 >= original_init_array_vaddr
                && offset64 < original_init_array_vaddr + original_init_array_len
            {
                let delta = offset64 - original_init_array_vaddr;
                r_offset = u32::try_from(new_init_array_vaddr + delta).map_err(|_| {
                    EditError::MalformedInitialiserSection(
                        "a translated ELF32 relocation offset does not fit in four bytes",
                    )
                })?;
            }
            decoded.push((r_offset, r_info));
        }

        // DT_RELCOUNT describes the leading relative run. Insert new entries
        // at the end of that run, not at the back of the table, so GLOB_DAT and
        // other relocations never end up inside the counted prefix.
        let leading_relatives = decoded
            .iter()
            .take_while(|(_, r_info)| r_info & 0xff == R_ARM_RELATIVE && r_info >> 8 == 0)
            .count();
        if let Some(declared) = image
            .dynamic
            .iter()
            .find(|entry| entry.tag == DT_RELCOUNT as u64)
            .map(|entry| entry.value as usize)
        {
            if declared > leading_relatives || declared > decoded.len() {
                return Err(EditError::MalformedInitialiserSection(
                    "DT_RELCOUNT exceeds the leading R_ARM_RELATIVE run",
                ));
            }
        }
        let new_slots_first_vaddr = new_init_array_vaddr + original_init_array_len;
        let new_relative_entries: Vec<(u32, u32)> = pending_slots
            .iter()
            .enumerate()
            .map(|(index, _)| {
                let slot_vaddr = new_slots_first_vaddr + index as u64 * 4;
                u32::try_from(slot_vaddr)
                    .map(|offset| (offset, R_ARM_RELATIVE))
                    .map_err(|_| {
                        EditError::MalformedInitialiserSection(
                            "a new ELF32 relocation offset does not fit in four bytes",
                        )
                    })
            })
            .collect::<Result<_, _>>()?;
        let mut combined = Vec::with_capacity(decoded.len() + new_relative_entries.len());
        combined.extend_from_slice(&decoded[..leading_relatives]);
        combined.extend_from_slice(&new_relative_entries);
        combined.extend_from_slice(&decoded[leading_relatives..]);
        let mut new_rel_dyn = Vec::with_capacity(combined.len() * REL_ENTRY_SIZE);
        for (r_offset, r_info) in combined {
            new_rel_dyn.extend_from_slice(&r_offset.to_le_bytes());
            new_rel_dyn.extend_from_slice(&r_info.to_le_bytes());
        }
        let new_rel_dyn_vaddr = pack(&mut segment_bytes, segment_vaddr, &new_rel_dyn, 4);
        let new_rel_dyn_size = new_rel_dyn.len() as u64;
        let new_relcount = (leading_relatives + pending_slots.len()) as u64;

        let dynamic_index = container
            .sections
            .iter()
            .position(|section| section.name == ".dynamic")
            .ok_or(EditError::AppendMissingElfImage)?;
        let starting_dynamic = match overrides.get(&dynamic_index) {
            Some(bytes) => dx::parse_dynamic(bytes, false)?,
            None => image.dynamic.clone(),
        };
        for tag in [DT_REL, DT_RELSZ, DT_RELENT] {
            if !starting_dynamic.iter().any(|entry| entry.tag == tag as u64) {
                return Err(EditError::MalformedInitialiserSection(
                    "ELF32 constructor append requires DT_REL, DT_RELSZ and DT_RELENT",
                ));
            }
        }
        if starting_dynamic
            .iter()
            .find(|entry| entry.tag == DT_RELENT as u64)
            .is_some_and(|entry| entry.value != REL_ENTRY_SIZE as u64)
        {
            return Err(EditError::MalformedInitialiserSection(
                "DT_RELENT is not eight for Elf32_Rel",
            ));
        }

        let updates = &[
            (DT_REL as u64, new_rel_dyn_vaddr),
            (DT_RELSZ as u64, new_rel_dyn_size),
            (DT_RELCOUNT as u64, new_relcount),
            (DT_INIT_ARRAY as u64, new_init_array_vaddr),
            (DT_INIT_ARRAYSZ as u64, new_init_array_size),
        ];
        let mut new_dynamic = dx::update_dynamic_tags(&starting_dynamic, updates);
        let additions: Vec<(u64, u64)> = updates
            .iter()
            .copied()
            .filter(|(tag, _)| {
                *tag != DT_RELCOUNT as u64
                    && !starting_dynamic.iter().any(|entry| entry.tag == *tag)
            })
            .collect();
        if !additions.is_empty() {
            new_dynamic = dx::insert_dynamic_tags_growing(&new_dynamic, &additions);
        }
        overrides.insert(dynamic_index, dx::encode_dynamic(&new_dynamic, false));

        // The loader follows the new DT_* pointers. The original sections are
        // orphaned, so stale in-place overrides must not be emitted as though
        // they were the active constructor metadata.
        overrides.remove(&rel_dyn_idx);
        if let Some(index) = original_init_array_idx {
            overrides.remove(&index);
        }
        Ok(segment_bytes)
    }
}

/// Validate that the section-based REL view matches the loader's dynamic
/// view before using it as a constructor carrier. In particular, rebuilding
/// a section that merely contains DT_REL could drop entries or duplicate
/// PLT relocations into the new dynamic table.
fn validate_elf32_rel_dyn(container: &Container, rel_dyn_idx: usize) -> Result<(), EditError> {
    use object::elf::{DT_JMPREL, DT_PLTRELSZ, DT_REL, DT_RELENT, DT_RELSZ};

    let section = &container.sections[rel_dyn_idx];
    if !section.bytes.len().is_multiple_of(8) {
        return Err(EditError::MalformedInitialiserSection(
            ".rel.dyn length is not a multiple of eight",
        ));
    }
    let image = container
        .elf_image
        .as_ref()
        .ok_or(EditError::AppendMissingElfImage)?;
    let value = |tag| {
        image
            .dynamic
            .iter()
            .find(|entry| entry.tag == u64::from(tag))
            .map(|entry| entry.value)
    };
    if section.size != section.bytes.len() as u64
        || value(DT_REL) != Some(section.address)
        || value(DT_RELSZ) != Some(section.size)
        || value(DT_RELENT) != Some(8)
    {
        return Err(EditError::MalformedInitialiserSection(
            ".rel.dyn does not exactly match DT_REL/DT_RELSZ/DT_RELENT",
        ));
    }

    let rel_start = section.address;
    let rel_end =
        rel_start
            .checked_add(section.size)
            .ok_or(EditError::MalformedInitialiserSection(
                ".rel.dyn address range overflows",
            ))?;
    match (value(DT_JMPREL), value(DT_PLTRELSZ)) {
        (Some(plt_start), Some(plt_size)) => {
            let plt_end =
                plt_start
                    .checked_add(plt_size)
                    .ok_or(EditError::MalformedInitialiserSection(
                        "DT_JMPREL address range overflows",
                    ))?;
            if rel_start < plt_end && plt_start < rel_end {
                return Err(EditError::MalformedInitialiserSection(
                    "DT_JMPREL overlaps .rel.dyn; refusing to duplicate PLT relocations",
                ));
            }
        }
        (None, None) => {}
        _ => {
            return Err(EditError::MalformedInitialiserSection(
                "DT_JMPREL and DT_PLTRELSZ must be present together",
            ))
        }
    }
    Ok(())
}

/// Build an ARMv7 constructor wrapper in the same mode as the user body.
/// The 24-byte frame preserves r0–r2 and the loader's LR across both calls
/// and keeps SP eight-byte aligned. Same-mode calls use BL; a mode-changing
/// call to the original constructor uses BLX. All targets are real (bit-clear)
/// VAs so the PC-relative encodings remain valid under load bias.
fn armv7_initialiser_wrapper<I: RewriteBackend>(
    user_body_vaddr: u64,
    original_ctor_encoded: u64,
    wrapper_is_thumb: bool,
) -> RewritePlan<I> {
    fn push<I: RewriteBackend>(output: &mut Vec<RewriteOp<I>>, bytes: &[u8], target: Option<u64>) {
        let Some(target) = target else {
            // Fixed non-branch instructions must not be re-encoded from a
            // mnemonic-only representation: some ARM addressing forms have
            // multiple rows and can otherwise change opcode (for example
            // LDR -> BICS). Raw ops preserve the validated template exactly.
            output.push(RewriteOp::Raw(bytes.to_vec()));
            return;
        };
        let decoded = I::decode(0, bytes).expect("fixed ARMv7 initialiser template decodes");
        let size = I::decoded_size(&decoded);
        assert_eq!(size as usize, bytes.len(), "template instruction width");
        let mut operands: Vec<RewriteOperand<I>> = I::decoded_operands(&decoded)
            .iter()
            .cloned()
            .map(RewriteOperand::Decoded)
            .collect();
        let branch = operands
            .iter()
            .position(|operand| match operand {
                RewriteOperand::Decoded(decoded) => matches!(
                    I::pcrel_kind(decoded),
                    Some((crate::isa::PcRelKind::Branch, _))
                ),
                _ => false,
            })
            .expect("fixed ARMv7 call template has a branch target");
        operands[branch] = RewriteOperand::Branch(Target::Absolute(target & !1u64));
        output.push(RewriteOp::Instruction(RewriteInstruction {
            mnemonic: I::decoded_mnemonic(&decoded),
            operands,
            original_address: None,
            source_size: Some(size),
            layout_size: None,
        }));
    }

    let original_is_thumb = original_ctor_encoded & 1 != 0;
    let original_call_is_blx = original_is_thumb != wrapper_is_thumb;
    let mut output = Vec::new();
    if wrapper_is_thumb {
        push::<I>(&mut output, &[0x1f, 0xb5], None); // push {r0-r4,lr}
        push::<I>(
            &mut output,
            &[0x00, 0xf0, 0x00, 0xf8],
            Some(user_body_vaddr),
        ); // bl
        push::<I>(&mut output, &[0x00, 0x98], None); // ldr r0, [sp]
        push::<I>(&mut output, &[0x01, 0x99], None); // ldr r1, [sp,#4]
        push::<I>(&mut output, &[0x02, 0x9a], None); // ldr r2, [sp,#8]
        let original_call: &[u8] = if original_call_is_blx {
            &[0x00, 0xf0, 0x00, 0xe8] // blx (Thumb -> ARM)
        } else {
            &[0x00, 0xf0, 0x00, 0xf8] // bl (Thumb -> Thumb)
        };
        push::<I>(&mut output, original_call, Some(original_ctor_encoded));
        push::<I>(&mut output, &[0x05, 0x9b], None); // ldr r3, [sp,#20]
        push::<I>(&mut output, &[0x06, 0xb0], None); // add sp, sp, #24
        push::<I>(&mut output, &[0x18, 0x47], None); // bx r3 (loader LR)
    } else {
        push::<I>(&mut output, &[0x1f, 0x40, 0x2d, 0xe9], None); // push {r0-r4,lr}
        push::<I>(
            &mut output,
            &[0x00, 0x00, 0x00, 0xeb],
            Some(user_body_vaddr),
        ); // bl
        push::<I>(&mut output, &[0x00, 0x00, 0x9d, 0xe5], None); // ldr r0, [sp]
        push::<I>(&mut output, &[0x04, 0x10, 0x9d, 0xe5], None); // ldr r1, [sp,#4]
        push::<I>(&mut output, &[0x08, 0x20, 0x9d, 0xe5], None); // ldr r2, [sp,#8]
        let original_call: &[u8] = if original_call_is_blx {
            &[0x00, 0x00, 0x00, 0xfa] // blx (ARM -> Thumb)
        } else {
            &[0x00, 0x00, 0x00, 0xeb] // bl (ARM -> ARM)
        };
        push::<I>(&mut output, original_call, Some(original_ctor_encoded));
        push::<I>(&mut output, &[0x14, 0x30, 0x9d, 0xe5], None); // ldr r3, [sp,#20]
        push::<I>(&mut output, &[0x18, 0xd0, 0x8d, 0xe2], None); // add sp, sp, #24
        push::<I>(&mut output, &[0x13, 0xff, 0x2f, 0xe1], None); // bx r3 (loader LR)
    }
    RewritePlan {
        blocks: vec![crate::rewrite::ir::RewriteBlock {
            id: crate::mc::BasicBlockId(0),
            ops: output,
        }],
    }
}

/// The wrapper an initialiser hijack installs: preserves the ctor arguments
/// (`x0`–`x2`, which the loader passes as `argc, argv, envp`) across a call to
/// `user_body`, then calls `original_ctor` with them.
fn initialiser_wrapper(user_body: SymbolId, original_ctor: SymbolId) -> Vec<A64Instruction> {
    use crate::rewrite::aarch64::{bl, words};
    // Fixed words, covered by the initialiser tests: decoding can't fail.
    let words = |w: &[u32]| words(w).expect("initialiser wrapper words decode");
    let mut body = words(&[
        0xa9bd7bfd, // stp x29, x30, [sp, #-48]!
        0xa90107e0, // stp x0,  x1,  [sp, #16]
        0xf90013e2, // str x2,       [sp, #32]
        0x910003fd, // mov x29, sp
    ]);
    body.push(bl(Target::Symbol(user_body)));
    body.extend(words(&[
        0xa94107e0, // ldp x0,  x1,  [sp, #16]
        0xf94013e2, // ldr x2,       [sp, #32]
    ]));
    body.push(bl(Target::Symbol(original_ctor)));
    body.extend(words(&[
        0xa8c37bfd, // ldp x29, x30, [sp], #48
        0xd65f03c0, // ret
    ]));
    body
}
