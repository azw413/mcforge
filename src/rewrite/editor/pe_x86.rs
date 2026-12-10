//! x86-64 support: the patch-only lifted section, function relocation behind trampolines, PE fixups and new x86 functions.

use super::*;

/// Per-function PE bookkeeping, collected at append time.
#[derive(Default)]
pub(super) struct PeFixups {
    pub(super) base_relocs: Vec<crate::container::PeBaseReloc>,
    pub(super) runtime_functions: Vec<crate::container::PeRuntimeFunction>,
}

/// Exception-handler symbols whose data is position-independent relative
/// to the function start (GCC's C++ and C SEH personalities: the LSDA's
/// call sites and landing pads are offsets from the function start).
pub(super) const SHAREABLE_HANDLERS: &[&str] = &[
    "__gxx_personality_seh0",
    "__gcc_personality_seh0",
    "_GCC_specific_handler",
];

/// The exception-table entry for the moved copy of source entry `rf`,
/// sharing its `UNWIND_INFO`, or why it can't be shared. `copied` lists
/// (source address, source size, new address, layout size) per copied
/// instruction.
///
/// Sharing is valid when every offset the unwind data refers to is
/// unchanged in the copy: the prologue for unwind codes (version 1); the
/// whole function for version 2 (epilog codes count from the end) and for
/// handlers, whose data locates call sites and landing pads by offset.
/// Handlers with absolute code addresses in their data (MSVC's) aren't
/// supported yet, nor is chained unwind info.
pub(super) fn share_unwind_info(
    image: &crate::container::PeImage,
    container: &Container,
    rf: &crate::container::PeRuntimeFunction,
    copied: &[(u64, u64, u64, u64)],
) -> Result<crate::container::PeRuntimeFunction, String> {
    let base = image.image_base;
    let (begin, end) = (base + rf.begin as u64, base + rf.end as u64);
    let mut inside: Vec<_> = copied
        .iter()
        .filter(|c| c.0 >= begin && c.0 < end)
        .copied()
        .collect();
    inside.sort_unstable();
    let covered: u64 = inside.iter().map(|c| c.1).sum();
    if inside.first().map(|c| c.0) != Some(begin) || covered != end - begin {
        return Err(format!(
            "only part of the code covered by its exception-table entry ({begin:#x}..{end:#x}) is moved"
        ));
    }
    let info = image
        .unwind_info(rf.unwind_info)
        .ok_or_else(|| format!("unreadable unwind info at RVA {:#x}", rf.unwind_info))?;
    if info.chained {
        return Err("chained unwind info isn't supported yet".into());
    }
    if let Some(handler) = info.handler {
        let name = container
            .symbols
            .iter()
            .find(|s| s.address == base + handler as u64 && !s.name.is_empty())
            .map(|s| s.name.as_str());
        if !name.is_some_and(|n| SHAREABLE_HANDLERS.contains(&n)) {
            return Err(format!(
                "its exception handler ({}) may hold absolute code addresses, which \
                 aren't rewritten yet",
                name.unwrap_or("unknown")
            ));
        }
    }

    let new_begin = inside[0].2;
    let strict = info.handler.is_some() || info.version >= 2;
    for &(source, len, new, size) in &inside {
        let offset = source - begin;
        if (strict || offset < info.prolog_size as u64)
            && (new - new_begin != offset || size != len)
        {
            return Err(format!(
                "its layout changed at {source:#x} (a short branch re-encoded as rel32?), so \
                 its {} no longer matches",
                if strict {
                    "exception data"
                } else {
                    "prologue unwind codes"
                },
            ));
        }
    }
    let new_end = inside.iter().map(|c| c.2 + c.3).max().unwrap();
    let rva =
        |va: u64| u32::try_from(va - base).map_err(|_| "copy is outside the image".to_string());
    Ok(crate::container::PeRuntimeFunction {
        begin: rva(new_begin)?,
        end: rva(new_end)?,
        unwind_info: rf.unwind_info,
    })
}

/// PE commit with appended code or data: one new executable section after
/// every existing one, written by
/// [`pe_writer::write_with_appended_section`](crate::container::pe_writer::write_with_appended_section),
/// carrying the base relocations recorded for the appended bytes. `updated`
/// already holds the lifted-text edits (e.g. trampolines).
/// `queued_unsupported` names any queued operation PE can't do yet.
pub(super) fn commit_pe_append(
    section_name: &str,
    queued_unsupported: Option<&str>,
    section_overrides: &[(usize, Vec<u8>)],
    mut updated: Container,
    appended: AppendedFunctionsState,
) -> Result<Vec<u8>, EditError> {
    use crate::container::pe_writer;

    let unsupported = queued_unsupported
        .or_else(|| (!appended.exports.is_empty()).then_some("exported functions"));
    if let Some(what) = unsupported {
        return Err(EditError::PeUnsupported(what.to_string()));
    }
    for (index, bytes) in section_overrides {
        updated.sections[*index].bytes = bytes.clone();
    }
    if appended.bytes.is_empty() {
        return pe_writer::write(&updated).map_err(EditError::from);
    }

    let section = pe_writer::PeAppendedSection {
        name: section_name.to_string(),
        bytes: appended.bytes,
        characteristics: pe_writer::CODE_SECTION_CHARACTERISTICS,
        base_relocs: appended.pe_base_relocs,
        runtime_functions: appended.pe_runtime_functions,
        tls_callbacks: appended.pe_tls_callbacks,
    };
    let out = pe_writer::write_with_appended_section(&updated, &section)?;
    let image_base = updated.pe_image.as_ref().map_or(0, |i| i.image_base);
    if image_base + out.rva as u64 != appended.segment_vaddr {
        return Err(EditError::ContainerWrite(
            crate::container::ContainerWriteError::PeLayout(format!(
                "appended code was laid out for {:#x} but the section landed at {:#x}",
                appended.segment_vaddr,
                image_base + out.rva as u64,
            )),
        ));
    }
    Ok(out.bytes)
}

/// x86 commit: assemble the (possibly edited) instruction list via
/// iced's `BlockEncoder` and splice the result back into the section.
/// Unlike the fixed-width ISAs, x86 doesn't go through the generic
/// `lay_out`/`emit` pipeline — `BlockEncoder` owns branch sizing and
/// RIP-relative fix-up. In-place text edits produce no new relocations.
pub(super) fn commit_lifted_x86(
    section: &X86LiftedTextSection,
    container: &Container,
) -> Result<(Container, EmitOutput, SectionId), EditError> {
    // Patch mode (no lifted instruction list): write `.text` VERBATIM and apply
    // the recorded byte-patches (e.g. trampolines) in place. This is the only
    // sound mode for a real binary — re-assembling the whole section relayouts
    // every instruction and breaks RIP-relative/data refs. The in-place
    // re-assemble path below is kept for the bypass redirect API on tiny inputs.
    let output = if section.instructions.is_empty() {
        let mut bytes = container.section(section.section_id).bytes.clone();
        for (addr, patch) in &section.patches {
            let off = addr
                .checked_sub(section.base_address)
                .and_then(|o| usize::try_from(o).ok())
                .filter(|off| off + patch.len() <= bytes.len())
                .ok_or(EditError::PatchOutsideSection {
                    address: *addr,
                    len: patch.len(),
                })?;
            bytes[off..off + patch.len()].copy_from_slice(patch);
        }
        // No relocations: the bytes are the original `.text` verbatim, so its
        // existing `.rela.*` entries still apply unchanged (and the appended-
        // segment writer preserves them from the original image — it never reads
        // this field). Each patch is a self-contained `jmp rel32` trampoline,
        // which is PC-relative and needs no relocation. The relocated copy's own
        // references are folded/checked in `add_function_from_plan`.
        EmitOutput {
            bytes,
            relocations: Vec::new(),
        }
    } else {
        let assembled =
            x86::assemble(&section.instructions, section.base_address, section.bitness)?;
        EmitOutput {
            bytes: assembled.bytes,
            relocations: Vec::new(),
        }
    };
    let updated = commit_to_container(container, section.section_id, output.clone());
    Ok((updated, output, section.section_id))
}

/// A lifted x86 / x86_64 text section.
///
/// Distinct from [`LiftedTextSection<I>`]: x86 isn't driven through the
/// `Isa`-generic rewrite plan (its branch layout is handled by
/// `BlockEncoder` at emit time, not the fixed-width widening pass), so
/// it keeps a private editable instruction list. Edit primitives mutate that
/// list; commit re-assembles it.
#[derive(Debug, Clone)]
pub struct X86LiftedTextSection {
    pub(super) section_id: SectionId,
    pub(super) base_address: u64,
    pub(super) bitness: x86::Bitness,
    /// Editable instruction list. Each instruction's `ip()` is its
    /// current source address, which `BlockEncoder` uses to resolve
    /// intra-section branch targets. Empty in *patch mode* (see
    /// [`BinaryEditor::lift`] with [`LiftMode::PatchOnly`]).
    pub(super) instructions: Vec<iced_x86::Instruction>,
    /// Byte-patches `(address, bytes)` applied over the verbatim original
    /// `.text` at commit (patch mode) — e.g. a `jmp rel32` trampoline at a
    /// relocated function's entry. Unlike the re-assemble path, this leaves the
    /// rest of `.text` byte-identical, so RIP-relative/data refs survive.
    pub(super) patches: Vec<(u64, Vec<u8>)>,
}

impl X86LiftedTextSection {
    /// Index of the instruction whose address is `address`.
    fn index_at(&self, address: u64) -> Result<usize, EditError> {
        self.instructions
            .iter()
            .position(|i| i.ip() == address)
            .ok_or(EditError::AddressNotFound(address))
    }

    /// Retarget the direct branch/call at `address` to point at the
    /// absolute address `target`. If `target` is inside this section,
    /// `BlockEncoder` fixes up the displacement (and resizes the branch
    /// if needed); otherwise it's encoded as the reaching form to the
    /// absolute target (e.g. a PLT stub).
    pub fn redirect_branch_at(&mut self, address: u64, target: u64) -> Result<(), EditError> {
        let index = self.index_at(address)?;
        self.instructions[index].set_near_branch64(target);
        Ok(())
    }

    /// Replace the instruction at `address` with `new`, built with the
    /// `rewrite::x86` helpers ([`x86::bytes`](crate::rewrite::x86::bytes),
    /// [`x86::jmp`](crate::rewrite::x86::jmp), ...). Branch targets must be
    /// [`Target::Absolute`](crate::rewrite::Target::Absolute): this section is
    /// re-assembled directly, without symbol resolution. The replacement keeps
    /// the slot's source IP so surrounding branches still resolve.
    pub fn replace_instruction_at(
        &mut self,
        address: u64,
        new: crate::rewrite::x86::RewriteInstruction,
    ) -> Result<(), EditError> {
        let index = self.index_at(address)?;
        let mut new = crate::rewrite::x86_build::to_iced(&new)?;
        new.set_ip(address);
        self.instructions[index] = new;
        Ok(())
    }

    /// The editable instruction list (read-only), as raw iced instructions.
    #[cfg(test)]
    pub(crate) fn instructions(&self) -> &[iced_x86::Instruction] {
        &self.instructions
    }

    /// Record raw `bytes` to overwrite at `address` at commit (patch mode),
    /// e.g. `int3` fill over a moved function's dead body. Refuses overlap
    /// with an existing patch.
    pub fn add_patch(&mut self, address: u64, bytes: Vec<u8>) -> Result<(), EditError> {
        let end = address + bytes.len() as u64;
        if let Some((at, existing)) = self
            .patches
            .iter()
            .find(|(at, existing)| address < at + existing.len() as u64 && *at < end)
        {
            return Err(EditError::PatchOverlap {
                address,
                len: bytes.len(),
                existing_address: *at,
                existing_len: existing.len(),
            });
        }
        self.patches.push((address, bytes));
        Ok(())
    }

    /// Record a `jmp rel32` trampoline at `entry` targeting absolute `target`
    /// (e.g. a relocated copy in the appended segment). At commit, the 5-byte
    /// `E9 rel32` overwrites the original bytes at `entry`; the rest of `.text`
    /// is written verbatim. `rel32` reaches ±2 GiB, so the appended segment is
    /// always in range. Use with [`BinaryEditor::lift`] with [`LiftMode::PatchOnly`] (patch
    /// mode); the function's now-dead body past the 5 bytes is never executed.
    pub fn add_trampoline(&mut self, entry: u64, target: u64) -> Result<(), EditError> {
        let instr = iced_x86::Instruction::with_branch(iced_x86::Code::Jmp_rel32_64, target)
            .map_err(|e| x86::EncodeError::Iced(e.to_string()))?;
        let bytes = x86::encode_instruction(&instr, entry, self.bitness)?;
        self.patches.push((entry, bytes));
        Ok(())
    }
}

/// Options for [`BinaryEditor::relocate_function`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct RelocateOptions {
    /// Fill the original body after the trampoline with `int3`, so the
    /// original code is gone from the output. Refused if anything else
    /// refers into the body (a branch from another function, an export, or
    /// a base-relocated pointer). Without it, the body is left in place,
    /// which keeps such references working.
    pub scrub_original: bool,
}

impl RelocateOptions {
    /// Set [`Self::scrub_original`].
    pub fn scrub_original(mut self, scrub: bool) -> Self {
        self.scrub_original = scrub;
        self
    }
}

impl BinaryEditor {
    /// Move the x86-64 function at `entry` into the appended code region and
    /// patch a `jmp` trampoline over its original entry, so every existing
    /// caller, function pointer and export reaches the copy. Returns the
    /// copy's symbol.
    ///
    /// The function's extent comes from its exception-table entry (PE) or a
    /// sized symbol; the whole extent is moved, landing pads included. On
    /// PE the copy gets base relocations and, when its unwind information
    /// can be shared, an exception-table entry (see
    /// [`BinaryState::add_function_from_plan`]).
    ///
    /// **Jump tables** (`switch`) are recognised (see
    /// [`crate::isa::x86::jump_table`]) and cloned into the appended region
    /// with entries for the copy, and the copy's table references point at
    /// the clone — so the moved function dispatches into itself. Not yet on
    /// Mach-O.
    ///
    /// With [`RelocateOptions::scrub_original`], the original body after the
    /// trampoline is filled with `int3`, provided nothing else refers into it.
    ///
    /// Refused, before anything changes, with
    /// [`EditError::CannotRelocateFunction`] when: the extent is
    /// unknown or shorter than the 5-byte trampoline; the bytes don't decode
    /// exactly up to the end; an indirect jump isn't a recognised jump table
    /// (or a tail call through a RIP-relative pointer slot); a jump-table
    /// entry lands outside the function or mid-instruction; scrubbing was
    /// asked for but something refers into the body; or a different text
    /// section is already lifted for editing. Further refusals come from the
    /// append itself (e.g. unwind information that can't be shared for a
    /// function that calls).
    pub fn relocate_function(
        &mut self,
        entry: u64,
        options: RelocateOptions,
    ) -> Result<SymbolId, EditError> {
        use crate::isa::x86::jump_table::find_jump_tables;
        use crate::isa::x86::X86Isa;
        use iced_x86::{Mnemonic, OpKind};
        let refuse = |reason: String| EditError::CannotRelocateFunction {
            address: entry,
            reason,
        };

        let container = &self.binary.container;
        if container.architecture != Architecture::X86_64 {
            return Err(refuse("only x86-64 is supported so far".into()));
        }
        let end = self.binary.function_extent(entry).ok_or_else(|| {
            refuse("its extent is unknown (no exception-table entry or sized symbol)".into())
        })?;
        if end < entry + 5 {
            return Err(refuse("it's shorter than the 5-byte trampoline".into()));
        }
        let section = container
            .section_for_address(entry)
            .map(|id| container.section(id))
            .ok_or_else(|| refuse("it isn't in any section".into()))?;
        let section_id = section.id;
        let section_name = section.name.clone();
        let start = (entry - section.address) as usize;
        let stop = usize::try_from(end - section.address)
            .ok()
            .filter(|&stop| stop <= section.bytes.len())
            .ok_or_else(|| refuse("its extent runs past its section".into()))?;
        let code = &section.bytes[start..stop];

        let mut instructions = Vec::new();
        let mut offset = 0;
        let mut dispatches = false;
        while offset < code.len() {
            let address = entry + offset as u64;
            let insn = X86Isa::decode(address, &code[offset..])
                .ok_or_else(|| refuse(format!("the bytes at {address:#x} don't decode")))?;
            if insn.instr.mnemonic() == Mnemonic::Jmp && insn.operands.is_empty() {
                match insn.instr.op0_kind() {
                    OpKind::Register => dispatches = true, // a jump table, checked below
                    OpKind::Memory if insn.instr.is_ip_rel_memory_operand() => {} // tail call via a slot
                    _ => {
                        return Err(refuse(format!(
                            "it contains an indirect jump through memory at {address:#x}, \
                             which isn't supported"
                        )))
                    }
                }
            }
            offset += insn.size_bytes() as usize;
            instructions.push(insn);
        }
        if offset != code.len() {
            return Err(refuse("its last instruction runs past its end".into()));
        }

        let tables = if dispatches {
            if container.format == crate::container::BinaryFormat::Macho {
                return Err(refuse(
                    "jump tables in moved code aren't supported on Mach-O yet".into(),
                ));
            }
            let image_base = container.pe_image.as_ref().map(|i| i.image_base);
            let read_u32 = |va: u64| {
                let section = container.section(container.section_for_address(va)?);
                let at = usize::try_from(va - section.address).ok()?;
                Some(u32::from_le_bytes(
                    section.bytes.get(at..at + 4)?.try_into().ok()?,
                ))
            };
            let tables = find_jump_tables(&instructions, image_base, read_u32).map_err(&refuse)?;
            let boundaries: std::collections::HashSet<u64> =
                instructions.iter().map(|i| i.address).collect();
            for table in &tables {
                if let Some(bad) = table.targets.iter().find(|t| !boundaries.contains(t)) {
                    return Err(refuse(format!(
                        "the jump table at {:#x} has an entry ({bad:#x}) outside the function \
                         or mid-instruction",
                        table.table
                    )));
                }
            }
            tables
        } else {
            Vec::new()
        };

        match &self.text {
            None => {}
            Some(LiftedTextSectionAny::X86(t))
                if t.section_id == section_id && t.instructions.is_empty() => {}
            Some(_) => {
                return Err(refuse(
                    "another text section is already lifted for editing (relocation \
                     patches the original in byte-patch mode)"
                        .into(),
                ))
            }
        }
        if options.scrub_original {
            if let Some(reason) = self.binary.interior_reference(entry, end) {
                return Err(refuse(format!("can't scrub the original: {reason}")));
            }
        }

        let name = container
            .symbols
            .iter()
            .find(|s| s.address == entry && !s.name.is_empty() && !s.is_undefined)
            .map_or_else(|| format!("sub_{entry:x}"), |s| s.name.clone());
        let cfg = build_cfg(&instructions);
        let plan = RewritePlan::<X86Isa>::lift(&cfg, &instructions, Some(container));
        // The copy keeps its table references pointing at the original table
        // for now; they're fixed-size RIP-relative/disp32 encodings, so the
        // layout doesn't depend on where the clone goes.
        let copy = self
            .binary
            .add_function_from_plan(&format!("{name}_moved"), plan.clone())?;
        let copy_address = self.binary.symbol_address(copy);

        if !tables.is_empty() {
            // Where each original instruction landed in the copy (the same
            // deterministic layout the append just emitted).
            let layout = lay_out(&plan, copy_address, Some(&self.binary.container))?;
            let mut moved_to = std::collections::HashMap::new();
            for (block, placed) in plan.blocks.iter().zip(&layout.instruction_layouts) {
                for (op, at) in block.ops.iter().zip(placed) {
                    if let RewriteOp::Instruction(insn) = op {
                        if let Some(source) = insn.original_address {
                            moved_to.insert(source, at.address);
                        }
                    }
                }
            }
            for (index, table) in tables.iter().enumerate() {
                // The clone goes right after everything appended so far.
                let clone = self.binary.pending_append_vaddr(4)?;
                let mut entries = Vec::with_capacity(table.targets.len() * 4);
                for target in &table.targets {
                    let entry_bytes =
                        table.encode_entry(clone, moved_to[target]).ok_or_else(|| {
                            refuse(format!("jump-table entry for {target:#x} is out of range"))
                        })?;
                    entries.extend_from_slice(&entry_bytes);
                }
                let clone_symbol =
                    self.binary
                        .add_data(&format!("{name}_moved.jt{index}"), &entries, 4)?;
                debug_assert_eq!(self.binary.symbol_address(clone_symbol), clone);

                for reference in &table.references {
                    let source = instructions
                        .iter()
                        .find(|i| i.address == *reference)
                        .expect("reference is one of the function's instructions");
                    let mut retargeted = source.instr;
                    let displacement = match table.kind {
                        crate::isa::x86::jump_table::JumpTableKind::TableRelative => clone,
                        crate::isa::x86::jump_table::JumpTableKind::ImageRelative {
                            image_base,
                        } => clone - image_base,
                    };
                    retargeted.set_memory_displacement64(displacement);
                    let at = moved_to[reference];
                    let bytes = x86::encode_instruction(&retargeted, at, x86::Bitness::Bits64)?;
                    if bytes.len() as u64 != source.size_bytes() {
                        return Err(refuse(format!(
                            "retargeting the jump-table reference at {reference:#x} changed its size"
                        )));
                    }
                    self.binary.overwrite_appended(at, &bytes)?;
                }
            }
        }

        if self.text.is_none() {
            self.lift(
                &section_name,
                LiftOptions::default().mode(LiftMode::PatchOnly),
            )?;
        }
        let text = self.x86_text_mut()?;
        text.add_trampoline(entry, copy_address)?;
        if options.scrub_original && end > entry + 5 {
            text.add_patch(entry + 5, vec![0xcc; (end - entry - 5) as usize])?;
        }
        Ok(copy)
    }
}

impl BinaryState {
    /// The IAT slot of the PE import called `name` (e.g. `"GetProcAddress"`):
    /// the pointer the loader fills with the function's address. Call
    /// through it with [`crate::rewrite::x86::call_through`].
    /// [`EditError::SymbolNotFound`] if the image doesn't import it (or isn't
    /// PE).
    pub fn pe_import_slot(&self, name: &str) -> Result<u64, EditError> {
        self.container
            .pe_image
            .as_ref()
            .and_then(|image| {
                image
                    .imports
                    .iter()
                    .find(|i| i.name.as_deref() == Some(name))
            })
            .map(|i| i.iat_address)
            .ok_or_else(|| EditError::SymbolNotFound(name.to_string()))
    }

    /// Append a new x86-64 function: `body` wrapped in a standard frame
    /// ([`crate::isa::x86::X86Frame`]) — `sub rsp, N` on entry, `add rsp, N;
    /// ret` at the end — with `locals` bytes of locals at `[rsp+32]` and the
    /// 32-byte shadow space callees need. `rsp` is 16-byte aligned at calls.
    ///
    /// `body` runs on entry with the caller's arguments still in registers
    /// and must fall through to the end (no `ret` of its own); the return
    /// value is whatever it leaves in `rax`. Build it with the
    /// [`crate::rewrite::x86`] helpers ([`bytes`](crate::rewrite::x86::bytes),
    /// `call_through`, `lea_rip`, `jmp`/`jcc`, ...) and position-independent
    /// `RewriteOp::Raw` bytes.
    ///
    /// On PE x64 the frame's `UNWIND_INFO` is appended as data and the
    /// function gets an exception-table entry, so it may call other code:
    /// exceptions and stack walks unwind through it correctly.
    pub fn add_x86_function(
        &mut self,
        name: &str,
        locals: u32,
        body: Vec<crate::rewrite::ir::RewriteOp<crate::isa::x86::X86Isa>>,
    ) -> Result<SymbolId, EditError> {
        use crate::rewrite::ir::{RewriteBlock, RewriteOp};
        if self.container.architecture != Architecture::X86_64 {
            return Err(EditError::UnsupportedArchitecture {
                operation: "add_x86_function",
                architecture: self.container.architecture,
            });
        }
        let frame =
            crate::isa::x86::X86Frame::new(locals).ok_or(EditError::FrameTooLarge { locals })?;
        let mut ops = vec![RewriteOp::Raw(frame.prologue.clone())];
        ops.extend(body);
        ops.push(RewriteOp::Raw(frame.epilogue.clone()));
        let plan = RewritePlan {
            blocks: vec![RewriteBlock {
                id: crate::mc::BasicBlockId(0),
                ops,
            }],
        };
        let symbol = self.add_function_from_plan_impl(name, plan, true)?;

        let pe_x64 = self.container.pe_image.as_ref().and_then(|image| {
            let amd64 =
                image.headers.as_ref()?.machine == crate::container::pe_image::PE_MACHINE_AMD64;
            amd64.then_some(image.image_base)
        });
        if let Some(image_base) = pe_x64 {
            let begin = self.symbol_address(symbol);
            let end = begin + self.container.symbols[symbol.0].size;
            let info = self.add_data(&format!("{name}.unwind"), &frame.unwind_info(), 4)?;
            let info_address = self.symbol_address(info);
            let rva = |va: u64| {
                u32::try_from(va - image_base).map_err(|_| EditError::AddressOutsidePeImage(va))
            };
            let entry = crate::container::PeRuntimeFunction {
                begin: rva(begin)?,
                end: rva(end)?,
                unwind_info: rva(info_address)?,
            };
            self.appended
                .as_mut()
                .expect("function was just appended")
                .pe_runtime_functions
                .push(entry);
        }
        Ok(symbol)
    }

    /// Append a function that the Windows loader calls at image load,
    /// before the entry point: a TLS callback.
    ///
    /// `body` is wrapped in the same frame/unwind machinery as
    /// [`Self::add_x86_function`]; the callback runs with the standard
    /// `NTSYSAPI void (PVOID dll, DWORD reason, PVOID reserved)` ABI, so
    /// `rcx`/`edx`/`r8` carry the loader's arguments (the body may ignore
    /// them). Registration order is preserved: callbacks run in the order
    /// they were added, after any the input image already had (an existing
    /// TLS directory is chained, not replaced — its fields and callbacks
    /// are copied into the synthesized one).
    ///
    /// At commit the writer appends an `IMAGE_TLS_DIRECTORY64`, the
    /// null-terminated callback array and — for images that had no TLS
    /// directory of their own — a scratch index dword to the appended
    /// section, points data directory entry 9 at it, and emits the `DIR64`
    /// base relocations backing every absolute VA, so the wiring survives
    /// ASLR. The scratch-index case marks the appended section writable
    /// (the loader writes the module's TLS index through that pointer).
    ///
    /// PE32+ (x64) executables only; the callback code itself must be
    /// position-independent, like any appended function.
    pub fn add_tls_callback_x86(
        &mut self,
        name: &str,
        locals: u32,
        body: Vec<crate::rewrite::ir::RewriteOp<crate::isa::x86::X86Isa>>,
    ) -> Result<SymbolId, EditError> {
        if !matches!(self.container.format, crate::container::BinaryFormat::Pe) {
            return Err(EditError::PeUnsupported(
                "TLS callbacks are a PE mechanism".to_string(),
            ));
        }
        let image_base = self
            .container
            .pe_image
            .as_ref()
            .map(|i| i.image_base)
            .ok_or(EditError::AppendMissingPeImage)?;
        let symbol = self.add_x86_function(name, locals, body)?;
        let va = self.symbol_address(symbol);
        let rva = u32::try_from(va.wrapping_sub(image_base))
            .map_err(|_| EditError::AddressOutsidePeImage(va))?;
        self.appended
            .as_mut()
            .expect("function was just appended")
            .pe_tls_callbacks
            .push(rva);
        Ok(symbol)
    }

    /// PE bookkeeping for an appended function laid out at `layout`. No-op
    /// for ELF and Mach-O.
    ///
    /// - **Base relocations:** each op copied from the source keeps its
    ///   bytes (the layout reserved its source size), so a relocation at
    ///   `source + k` moves to `copy + k`.
    /// - **Exception-table entries** (x64): a source entry fully covered by
    ///   the copied ops gets a matching entry for the copy, sharing the
    ///   original `UNWIND_INFO` — valid when the offsets that unwind data
    ///   refers to are unchanged (see [`share_unwind_info`]).
    /// - **Guard:** code containing a call needs an entry when the image
    ///   has an exception table, or an exception unwinding through it would
    ///   terminate the process. Without one the function is refused.
    pub(super) fn pe_appended_function_fixups<I: RewriteBackend>(
        &self,
        name: &str,
        plan: &RewritePlan<I>,
        layout: &crate::rewrite::layout::Layout,
        own_unwind: bool,
    ) -> Result<PeFixups, EditError> {
        let mut fixups = PeFixups::default();
        let Some(image) = self.container.pe_image.as_ref() else {
            return Ok(fixups);
        };
        let has_exception_table = image
            .headers
            .as_ref()
            .and_then(|h| h.data_directories.get(3))
            .is_some_and(|&(_, size)| size != 0);

        // Every copied instruction: (source address, source size, new
        // address, layout size).
        let mut copied: Vec<(u64, u64, u64, u64)> = Vec::new();
        let mut has_call = false;
        for (block, placed) in plan.blocks.iter().zip(&layout.instruction_layouts) {
            for (op, at) in block.ops.iter().zip(placed) {
                let RewriteOp::Instruction(insn) = op else {
                    continue;
                };
                has_call |= I::is_call(insn.mnemonic);
                let (Some(source), Some(len)) = (insn.original_address, insn.source_size) else {
                    continue;
                };
                copied.push((source, len, at.address, at.size));
                if at.size != len {
                    continue; // re-encoded at a different size: no copied bytes
                }
                fixups.base_relocs.extend(
                    image
                        .base_relocs
                        .iter()
                        .filter(|r| r.address >= source && r.address < source + len)
                        .map(|r| crate::container::PeBaseReloc {
                            address: at.address + (r.address - source),
                            typ: r.typ,
                        }),
                );
            }
        }

        let mut refusal = None;
        if let (Some(lo), Some(hi)) = (
            copied.iter().map(|c| c.0).min(),
            copied.iter().map(|c| c.0 + c.1).max(),
        ) {
            let base = image.image_base;
            for rf in image
                .runtime_functions
                .iter()
                .filter(|rf| base + (rf.begin as u64) < hi && base + (rf.end as u64) > lo)
            {
                match share_unwind_info(image, &self.container, rf, &copied) {
                    Ok(entry) => fixups.runtime_functions.push(entry),
                    Err(reason) => refusal = Some((base + rf.begin as u64, reason)),
                }
            }
        }
        if has_exception_table && has_call && fixups.runtime_functions.is_empty() && !own_unwind {
            return Err(match refusal {
                Some((address, reason)) => EditError::CannotRelocateFunction { address, reason },
                None => EditError::PeAppendNeedsUnwindInfo {
                    name: name.to_string(),
                },
            });
        }
        Ok(fixups)
    }
}
