//! Appending new functions and data.

use super::*;

impl BinaryState {
    /// Append a new function to the binary's appended code.
    ///
    /// Generic over the instruction set: pass AArch64, ARMv7 (ARM or Thumb)
    /// instructions, or x86 ones, matching the container's architecture
    /// ([`EditError::UnsupportedArchitecture`] otherwise). For a
    /// multi-block body use [`Self::add_function_from_plan`]; for x86-64
    /// functions that need a stack frame and unwind info, see
    /// [`Self::add_x86_function`].
    ///
    /// Where the code goes depends on the format: a new `PT_LOAD` R-X
    /// segment past the input's mapped range (ELF), free space inside
    /// `__TEXT` or a new segment (Mach-O), or a new section (PE). The
    /// function gets a container [`Symbol`] with `kind =
    /// SymbolKind::Function`, returned as a `SymbolId` so callers can
    /// immediately retarget existing branches at it via
    /// [`LiftedTextSection::redirect_branch_at`].
    ///
    /// Use this to add new functionality to a shared library
    /// without having to grow the original `.text`. Typical
    /// pattern: `add_function` to introduce a "decorator" body,
    /// then `redirect_branch_at` to make existing call sites
    /// invoke it instead of (or in addition to) the original
    /// target.
    ///
    /// `instructions` are laid out and emitted at the new
    /// function's assigned virtual address using the existing
    /// rewriter pipeline, so PC-relative operands inside the new
    /// function resolve correctly. Symbolic targets
    /// ([`Target::Symbol`], [`Target::Block`]) referencing other
    /// items in the container resolve at emit time the same way
    /// as for an in-section edit.
    ///
    /// ## Limits (first iteration)
    ///
    /// - The new function can call existing intra-library
    ///   functions (folded as PC-relative branches at emit) and
    ///   reference defined symbols within ±128 MiB.
    /// - The new function should not branch into the new segment
    ///   to a target *before* its own start; targets later in the
    ///   segment work as long as the layout has been computed
    ///   (i.e. for inter-function calls, register the callee via
    ///   `add_function` first, then build the caller).
    /// - Calls to imports work when the input already has a PLT
    ///   entry (ELF) or stub (Mach-O) for them: emit folds the call
    ///   to it. Imports without one are refused
    ///   ([`EditError::AppendNeedsUnsupportedRelocation`]); reach
    ///   them at runtime through `dlsym` instead.
    ///
    /// ## ARMv7
    ///
    /// - Body sizing uses [`Isa::instruction_source_size`]
    ///   (which is mnemonic-aware for Thumb: 2 bytes for
    ///   halfword-only mnemonics, else 4). Mixed-width Thumb
    ///   bodies pessimistically reserve 4 bytes per instruction
    ///   at layout time but the encoded output uses the actual
    ///   row's width.
    /// - Function entry alignment stays at 4 bytes — Thumb
    ///   entry points still need 4-byte alignment for the
    ///   PT_LOAD to be aligned, and BL/BLX targets to Thumb
    ///   functions encode with the low bit *set* via the
    ///   symbol address (not the entry vaddr) — that's a
    ///   caller responsibility.
    pub fn add_function<I: RewriteBackend>(
        &mut self,
        name: &str,
        instructions: Vec<RewriteInstruction<I>>,
    ) -> Result<SymbolId, EditError> {
        self.check_isa::<I>("add_function")?;
        self.add_function_impl(name, instructions)
    }

    /// [`Self::add_function`] without the architecture check, for internal
    /// callers that build their own bodies.
    pub(super) fn add_function_impl<I: RewriteBackend>(
        &mut self,
        name: &str,
        instructions: Vec<RewriteInstruction<I>>,
    ) -> Result<SymbolId, EditError> {
        if instructions.is_empty() {
            return Err(EditError::EmptyFunction(name.to_string()));
        }

        // Make sure the input is an ET_DYN/ET_EXEC ELF — the
        // appended-segment writer is the only thing that knows how
        // to emit a fresh PT_LOAD, and that's gated to those
        // formats.
        if !matches!(
            self.container.kind,
            crate::container::ContainerKind::SharedObject
                | crate::container::ContainerKind::Executable,
        ) {
            return Err(EditError::AppendUnsupportedKind(self.container.kind));
        }

        // Estimate the body's byte size for the intra-`__TEXT`
        // capacity check. Sum per-mnemonic source sizes via the
        // Isa trait; on aarch64 / ARM-mode this is uniformly 4,
        // on Thumb it varies between 2 and 4.
        let body_bytes: u64 = instructions
            .iter()
            .map(|insn| I::instruction_source_size(insn.mnemonic))
            .sum();
        let new_size = body_bytes + 3; // 3-byte alignment slop
        self.check_intra_text_capacity(new_size, &format!("add_function({name:?})"))?;

        // Allocate vaddr for this function. First call picks the
        // segment vaddr from the input's PT_LOAD extents; later
        // calls pack into the same segment in order.
        let segment_vaddr = match &self.appended {
            Some(state) => state.segment_vaddr,
            None => self.pick_append_vaddr()?,
        };
        // Function bodies must be 4-byte aligned so PC-relative
        // branches inside them encode without a non-multiple-of-4
        // displacement. If a previous `add_data` left an
        // unaligned cumulative offset, pad up to the next 4
        // boundary before placing this function.
        let raw_cumulative = self
            .appended
            .as_ref()
            .map(|s| s.bytes.len() as u64)
            .unwrap_or(0);
        let cumulative_offset = self.align_append_offset(raw_cumulative, 4)?;
        if cumulative_offset > raw_cumulative {
            let state = self.appended.get_or_insert(AppendedFunctionsState {
                segment_vaddr,
                bytes: Vec::new(),
                exports: Vec::new(),
                items: Vec::new(),
                pe_base_relocs: Vec::new(),
                pe_runtime_functions: Vec::new(),
                pe_tls_callbacks: Vec::new(),
            });
            state.bytes.resize(cumulative_offset as usize, 0);
        }
        let function_vaddr = self.append_vaddr(segment_vaddr, cumulative_offset, body_bytes)?;

        // Register the symbol in the container *before* laying out
        // the function so the function's body can refer to itself
        // by SymbolId (e.g. for tail calls). Symbol section is set
        // to None — the new function isn't in any pre-existing
        // section — and `address` is the assigned vaddr.
        let symbol_id = SymbolId(self.container.symbols.len());
        self.container.symbols.push(crate::container::Symbol {
            id: symbol_id,
            name: name.to_string(),
            address: function_vaddr,
            size: body_bytes,
            kind: SymbolKind::Function,
            binding: crate::container::SymbolBinding::Global,
            section: None,
            is_undefined: false,
            flags: None,
        });

        // Lay out + emit the new function at its assigned vaddr.
        // `from_instructions` runs the same fusion pass `lift`
        // does, so caller-supplied macro-shaped pairs against a
        // [`Target::Symbol`] page operand fuse into a
        // [`I::MacroKind`] macro that emit resolves at the
        // function's final vaddr.
        let plan = RewritePlan::<I>::from_instructions(instructions, Some(&self.container));

        let layout = lay_out(&plan, function_vaddr, Some(&self.container))?;
        let output = emit(&plan, &layout, Some(&self.container))?;
        let pe_fixups = match self.pe_appended_function_fixups(name, &plan, &layout, false) {
            Ok(relocs) => relocs,
            Err(err) => {
                self.container.symbols.pop(); // roll back the provisional symbol
                return Err(err);
            }
        };

        // Append to the cumulative segment buffer.
        let state = self.appended.get_or_insert(AppendedFunctionsState {
            segment_vaddr,
            bytes: Vec::new(),
            exports: Vec::new(),
            items: Vec::new(),
            pe_base_relocs: Vec::new(),
            pe_runtime_functions: Vec::new(),
            pe_tls_callbacks: Vec::new(),
        });
        // Retain the plan (ISA-erased) so the Mach-O commit fallback can
        // re-emit this function at a fresh base if the intra-`__TEXT` base
        // doesn't fit. `cumulative_offset` is this body's 0-based start.
        state.items.push(RetainedAppend::Function {
            name: name.to_string(),
            offset: cumulative_offset,
            plan: wrap_retained_plan(plan),
        });
        state.pe_base_relocs.extend(pe_fixups.base_relocs);
        state
            .pe_runtime_functions
            .extend(pe_fixups.runtime_functions);
        state.bytes.extend_from_slice(&output.bytes);

        Ok(symbol_id)
    }

    /// Append a function from a pre-built rewrite plan into a fresh `PT_LOAD`
    /// segment, returning its symbol.
    ///
    /// Like [`Self::add_function`], but the caller supplies a (possibly
    /// multi-block) [`RewritePlan`] instead of a
    /// flat instruction list. Intra-function `Target::Block` branches in the
    /// plan are resolved against the function's own layout, so this can relocate
    /// a branching function (e.g. one lifted via
    /// [`RewritePlan::lift`])
    /// with its control flow intact. Same ET_DYN/ET_EXEC requirement as
    /// `add_function`.
    pub fn add_function_from_plan<I: RewriteBackend>(
        &mut self,
        name: &str,
        plan: RewritePlan<I>,
    ) -> Result<SymbolId, EditError> {
        self.check_isa::<I>("add_function_from_plan")?;
        self.add_function_from_plan_impl(name, plan, false)
    }

    /// Refuse instructions of ISA `I` unless they run on the container's
    /// architecture.
    pub(super) fn check_isa<I: RewriteBackend>(
        &self,
        operation: &'static str,
    ) -> Result<(), EditError> {
        use std::any::TypeId;
        let supported = TypeId::of::<I>() == TypeId::of::<Aarch64Isa>()
            || TypeId::of::<I>() == TypeId::of::<ThumbIsa>()
            || TypeId::of::<I>() == TypeId::of::<ArmIsa>()
            || TypeId::of::<I>() == TypeId::of::<crate::isa::x86::X86Isa>();
        if !supported {
            return Err(EditError::UnsupportedInstructionSet {
                operation,
                instruction_set: std::any::type_name::<I>(),
            });
        }
        if I::runs_on(self.container.architecture) {
            Ok(())
        } else {
            Err(EditError::UnsupportedArchitecture {
                operation,
                architecture: self.container.architecture,
            })
        }
    }

    /// [`Self::add_function_from_plan`], where `own_unwind` says the caller
    /// will register unwind information for the function itself (so the PE
    /// guard against code that calls without any doesn't apply).
    pub(super) fn add_function_from_plan_impl<I: RewriteBackend>(
        &mut self,
        name: &str,
        plan: RewritePlan<I>,
        own_unwind: bool,
    ) -> Result<SymbolId, EditError> {
        if plan.blocks.iter().all(|b| b.ops.is_empty()) {
            return Err(EditError::EmptyFunction(name.to_string()));
        }
        if !matches!(
            self.container.kind,
            crate::container::ContainerKind::SharedObject
                | crate::container::ContainerKind::Executable,
        ) {
            return Err(EditError::AppendUnsupportedKind(self.container.kind));
        }

        // Conservative capacity estimate (a fused macro op can be >1
        // instruction); the real size is taken from the emitted bytes.
        let op_count: u64 = plan.blocks.iter().map(|b| b.ops.len() as u64).sum();
        self.check_intra_text_capacity(
            op_count * 8 + 3,
            &format!("add_function_from_plan({name:?})"),
        )?;

        let segment_vaddr = match &self.appended {
            Some(state) => state.segment_vaddr,
            None => self.pick_append_vaddr()?,
        };
        let raw_cumulative = self
            .appended
            .as_ref()
            .map(|s| s.bytes.len() as u64)
            .unwrap_or(0);
        let cumulative_offset = self.align_append_offset(raw_cumulative, 4)?;
        if cumulative_offset > raw_cumulative {
            let state = self.appended.get_or_insert(AppendedFunctionsState {
                segment_vaddr,
                bytes: Vec::new(),
                exports: Vec::new(),
                items: Vec::new(),
                pe_base_relocs: Vec::new(),
                pe_runtime_functions: Vec::new(),
                pe_tls_callbacks: Vec::new(),
            });
            state.bytes.resize(cumulative_offset as usize, 0);
        }
        let function_vaddr = self.append_vaddr(segment_vaddr, cumulative_offset, 0)?;

        // Register the symbol before layout so the body can self-reference.
        let symbol_id = SymbolId(self.container.symbols.len());
        self.container.symbols.push(crate::container::Symbol {
            id: symbol_id,
            name: name.to_string(),
            address: function_vaddr,
            size: 0,
            kind: SymbolKind::Function,
            binding: crate::container::SymbolBinding::Global,
            section: None,
            is_undefined: false,
            flags: None,
        });

        let layout = lay_out(&plan, function_vaddr, Some(&self.container))?;
        let output = emit(&plan, &layout, Some(&self.container))?;
        // The symbol was registered before layout (so the body can name
        // itself); now the emitted size is known, record it.
        self.container.symbols[symbol_id.0].size = output.bytes.len() as u64;
        let pe_fixups = match self.pe_appended_function_fixups(name, &plan, &layout, own_unwind) {
            Ok(relocs) => relocs,
            Err(err) => {
                self.container.symbols.pop(); // roll back the provisional symbol
                return Err(err);
            }
        };
        // The appended-segment writer copies `output.bytes` verbatim and emits
        // no dynamic relocations for them. Emit folds every *resolvable*
        // reference (intra-binary branches/calls and PLT-stubbed externals) to a
        // concrete displacement, so a non-empty relocation set here is a
        // reference we cannot place — fail loudly rather than drop it and ship a
        // binary that jumps to the wrong address. Mirrors the hole-placement
        // paths (`place_plan_in_holes`/`place_plan_scattered`), which bail for
        // the same reason.
        if !output.relocations.is_empty() {
            // Roll back the symbol we provisionally registered above.
            self.container.symbols.pop();
            return Err(EditError::AppendNeedsUnsupportedRelocation {
                name: name.to_string(),
                count: output.relocations.len(),
            });
        }
        self.container.symbols[symbol_id.0].size = output.bytes.len() as u64;

        let state = self.appended.get_or_insert(AppendedFunctionsState {
            segment_vaddr,
            bytes: Vec::new(),
            exports: Vec::new(),
            items: Vec::new(),
            pe_base_relocs: Vec::new(),
            pe_runtime_functions: Vec::new(),
            pe_tls_callbacks: Vec::new(),
        });
        // Retain the plan (ISA-erased) so the Mach-O commit fallback can
        // re-emit this function at a fresh base if the intra-`__TEXT` base
        // doesn't fit. `cumulative_offset` is this body's 0-based start.
        state.items.push(RetainedAppend::Function {
            name: name.to_string(),
            offset: cumulative_offset,
            plan: wrap_retained_plan(plan),
        });
        state.pe_base_relocs.extend(pe_fixups.base_relocs);
        state
            .pe_runtime_functions
            .extend(pe_fixups.runtime_functions);
        state.bytes.extend_from_slice(&output.bytes);

        Ok(symbol_id)
    }

    /// Overwrite bytes already appended (at absolute `address`), e.g. to
    /// retarget an instruction once the address it refers to is known. The
    /// length can't change.
    pub(super) fn overwrite_appended(
        &mut self,
        address: u64,
        bytes: &[u8],
    ) -> Result<(), EditError> {
        let state = self
            .appended
            .as_mut()
            .ok_or(EditError::NotAppended(address))?;
        let at = address
            .checked_sub(state.segment_vaddr)
            .map(|o| o as usize)
            .filter(|&o| o + bytes.len() <= state.bytes.len())
            .ok_or(EditError::NotAppended(address))?;
        state.bytes[at..at + bytes.len()].copy_from_slice(bytes);
        Ok(())
    }

    /// Why the body `(entry, end)` of a function can't be scrubbed, if
    /// anything else refers into it: an export, a base-relocated pointer, or
    /// a direct branch from another function (found by decoding every other
    /// function: PE exception-table ranges, or sized function symbols).
    /// Doesn't see jump tables of other functions.
    pub(super) fn interior_reference(&self, entry: u64, end: u64) -> Option<String> {
        use crate::isa::x86::X86Isa;
        let inside = |a: u64| a > entry && a < end;
        let container = &self.container;
        let read = |va: u64, len: usize| -> Option<&[u8]> {
            let section = container.section(container.section_for_address(va)?);
            let at = usize::try_from(va - section.address).ok()?;
            section.bytes.get(at..at + len)
        };

        let mut ranges: Vec<(u64, u64)> = Vec::new();
        if let Some(image) = &container.pe_image {
            if let Some(export) = image.exports.iter().find(|e| inside(e.address)) {
                return Some(format!(
                    "export {:?} points into it",
                    export.name.as_deref().unwrap_or("?")
                ));
            }
            for reloc in image
                .base_relocs
                .iter()
                .filter(|r| r.typ == crate::container::pe_writer::IMAGE_REL_BASED_DIR64)
            {
                if let Some(value) =
                    read(reloc.address, 8).map(|b| u64::from_le_bytes(b.try_into().unwrap()))
                {
                    if inside(value) {
                        return Some(format!("a pointer at {:#x} points into it", reloc.address));
                    }
                }
            }
            ranges.extend(image.runtime_functions.iter().map(|rf| {
                (
                    image.image_base + rf.begin as u64,
                    image.image_base + rf.end as u64,
                )
            }));
        } else {
            ranges.extend(
                container
                    .symbols
                    .iter()
                    .filter(|s| s.kind == SymbolKind::Function && s.size > 0 && !s.is_undefined)
                    .map(|s| (s.address, s.address + s.size)),
            );
        }
        for (start, stop) in ranges.into_iter().filter(|&(a, b)| b <= entry || a >= end) {
            let Some(code) = read(start, (stop - start) as usize) else {
                continue;
            };
            let mut offset = 0;
            while offset < code.len() {
                let Some(insn) = X86Isa::decode(start + offset as u64, &code[offset..]) else {
                    break;
                };
                if let Some(crate::isa::x86::X86Operand::Branch(target)) = insn.operands.first() {
                    if inside(*target) {
                        return Some(format!("a branch at {:#x} jumps into it", insn.address));
                    }
                }
                offset += insn.size_bytes() as usize;
            }
        }
        None
    }

    /// End address of the function starting at `entry`: from its PE
    /// exception-table entry, or else a defined symbol with a size.
    pub(super) fn function_extent(&self, entry: u64) -> Option<u64> {
        if let Some(image) = &self.container.pe_image {
            let rva = entry.checked_sub(image.image_base)?;
            if let Some(rf) = image
                .runtime_functions
                .iter()
                .find(|rf| rf.begin as u64 == rva)
            {
                return Some(image.image_base + rf.end as u64);
            }
        }
        self.container
            .symbols
            .iter()
            .find(|s| s.address == entry && s.size > 0 && !s.is_undefined)
            .map(|s| entry + s.size)
    }

    /// Append a read-only byte blob to the binary in the same
    /// segment that [`Self::add_function`] populates.
    ///
    /// Returns a `SymbolId` whose address points at the first
    /// byte of the blob in the appended segment. Use this to
    /// place strings, lookup tables, and other constant data the
    /// new functions reference. The new function can compute the
    /// blob's address via the standard `adrp + add` pair against
    /// `Target::Symbol(blob_id)`, which `add_function`'s emit
    /// pass folds to the right page-relative addressing.
    ///
    /// The new segment is R-X (readable + executable, no write
    /// flag), which fits read-only data and code. For runtime-WRITABLE
    /// data (a separate R+W segment), use [`Self::add_writable_data`].
    ///
    /// `align` is the byte alignment the blob requires (1 for
    /// strings, 4 for u32 tables, etc.). The cumulative segment
    /// is padded to satisfy it.
    pub fn add_data(
        &mut self,
        name: &str,
        bytes: &[u8],
        align: u64,
    ) -> Result<SymbolId, EditError> {
        if !matches!(
            self.container.kind,
            crate::container::ContainerKind::SharedObject
                | crate::container::ContainerKind::Executable,
        ) {
            return Err(EditError::AppendUnsupportedKind(self.container.kind));
        }

        // Strict mode: bound the cumulative payload to the
        // chosen intra-`__TEXT` free region.
        let new_size = bytes.len() as u64 + align.saturating_sub(1);
        self.check_intra_text_capacity(new_size, &format!("add_data({name:?})"))?;

        // Initialise the appended state lazily — same pattern as
        // add_function.
        let segment_vaddr = match &self.appended {
            Some(state) => state.segment_vaddr,
            None => self.pick_append_vaddr()?,
        };

        // Pad cumulative bytes up to the requested alignment.
        let cumulative = self
            .appended
            .as_ref()
            .map(|state| state.bytes.len() as u64)
            .unwrap_or(0);
        let aligned_cumulative = self.align_append_offset(cumulative, align)?;
        let blob_vaddr =
            self.append_vaddr(segment_vaddr, aligned_cumulative, bytes.len() as u64)?;
        let state = self.appended.get_or_insert(AppendedFunctionsState {
            segment_vaddr,
            bytes: Vec::new(),
            exports: Vec::new(),
            items: Vec::new(),
            pe_base_relocs: Vec::new(),
            pe_runtime_functions: Vec::new(),
            pe_tls_callbacks: Vec::new(),
        });
        if aligned_cumulative > cumulative {
            state.bytes.resize(aligned_cumulative as usize, 0);
        }
        // Retain the raw bytes (base-independent) at their aligned offset so
        // the Mach-O commit fallback can copy them verbatim when re-emitting
        // the payload at a fresh segment base.
        state.items.push(RetainedAppend::Data {
            name: name.to_string(),
            offset: aligned_cumulative,
            bytes: bytes.to_vec(),
        });
        state.bytes.extend_from_slice(bytes);

        // Register the symbol after we know the blob's vaddr.
        let symbol_id = SymbolId(self.container.symbols.len());
        self.container.symbols.push(crate::container::Symbol {
            id: symbol_id,
            name: name.to_string(),
            address: blob_vaddr,
            size: bytes.len() as u64,
            kind: SymbolKind::Object,
            binding: crate::container::SymbolBinding::Global,
            section: None,
            is_undefined: false,
            flags: None,
        });

        Ok(symbol_id)
    }

    /// Append runtime-WRITABLE data, returning a `SymbolId` whose
    /// address points at the first byte of the blob.
    ///
    /// Unlike [`Self::add_data`] (whose bytes live in the R+X appended
    /// segment and are read-only at runtime), these bytes land in a
    /// separate `PF_R | PF_W` PT_LOAD — use it for buffers that
    /// appended code writes to at run time (e.g. decrypting data into
    /// scratch). The blob's address is final on return (the writable
    /// segment is placed at its own vaddr, below the code append
    /// region), so an appended function may reference it via
    /// `Target::Symbol` even though more code is appended afterwards.
    ///
    /// To keep addresses stable, call this BEFORE appending any
    /// function that references the returned symbol — and, ideally,
    /// before any `add_function`/`add_data` at all, so the writable
    /// region claims the low append slot and the (growing) code region
    /// sits above it. ELF only.
    pub fn add_writable_data(
        &mut self,
        name: &str,
        bytes: &[u8],
        align: u64,
    ) -> Result<SymbolId, EditError> {
        if !matches!(
            self.container.kind,
            crate::container::ContainerKind::SharedObject
                | crate::container::ContainerKind::Executable,
        ) {
            return Err(EditError::AppendUnsupportedKind(self.container.kind));
        }
        if self.container.format != crate::container::BinaryFormat::Elf {
            return Err(EditError::AppendUnsupportedKind(self.container.kind));
        }

        let new_size = bytes.len() as u64 + align.saturating_sub(1);
        self.check_intra_text_capacity(new_size, &format!("add_writable_data({name:?})"))?;

        // Pick the writable region's base lazily, above anything already
        // placed (mirrors `add_data`'s use of the code region's vaddr).
        let segment_vaddr = match &self.appended_writable {
            Some(state) => state.segment_vaddr,
            None => self.pick_append_vaddr()?,
        };
        let cumulative = self
            .appended_writable
            .as_ref()
            .map(|state| state.bytes.len() as u64)
            .unwrap_or(0);
        let aligned_cumulative = self.align_append_offset(cumulative, align)?;
        let blob_vaddr =
            self.append_vaddr(segment_vaddr, aligned_cumulative, bytes.len() as u64)?;
        let state = self.appended_writable.get_or_insert(WritableState {
            segment_vaddr,
            bytes: Vec::new(),
        });
        if aligned_cumulative > cumulative {
            state.bytes.resize(aligned_cumulative as usize, 0);
        }
        state.bytes.extend_from_slice(bytes);

        let symbol_id = SymbolId(self.container.symbols.len());
        self.container.symbols.push(crate::container::Symbol {
            id: symbol_id,
            name: name.to_string(),
            address: blob_vaddr,
            size: bytes.len() as u64,
            kind: SymbolKind::Object,
            binding: crate::container::SymbolBinding::Global,
            section: None,
            is_undefined: false,
            flags: None,
        });

        Ok(symbol_id)
    }
}
