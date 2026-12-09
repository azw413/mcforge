//! Constructing an editor and lifting a text section; edits on a lifted section.

use super::*;

impl BinaryEditor {
    /// Construct a new editor over `container` without lifting any
    /// text section. Use this when the only edits are
    /// whole-binary (e.g. [`BinaryState::add_library_dependency`],
    /// [`BinaryState::add_function`]).
    pub fn new(container: &Container) -> Result<Self, TextEditorError> {
        Ok(Self {
            binary: BinaryState {
                container: container.clone(),
                appended: None,
                appended_writable: None,
                section_overrides: Vec::new(),
                pending_appended_init_slots: Vec::new(),
                pending_library_deps: Vec::new(),
                force_segment_placement: false,
                no_new_segments: false,
                macho_raw_byte_overrides: Vec::new(),
                reserved_text_region: None,
                pending_text_grow: None,
                appended_names: AppendedSectionNames::random(),
            },
            text: None,
        })
    }

    /// Lift the named text section into the [`Self::text`] field
    /// so its instructions are editable. Replaces any
    /// previously-lifted section.
    ///
    /// `name` is matched literally against
    /// `container.sections[i].name`. The section must be a
    /// [`SectionKind::Text`](crate::container::SectionKind::Text);
    /// non-text sections return [`TextEditorError::SectionNotText`].
    pub fn lift_text_section(&mut self, name: &str) -> Result<(), TextEditorError> {
        let section = self
            .binary
            .container
            .sections
            .iter()
            .find(|s| s.name == name)
            .ok_or_else(|| TextEditorError::SectionNotFound(name.to_string()))?;

        let (base, code) = section
            .for_disassembly()
            .ok_or_else(|| TextEditorError::SectionNotText {
                name: name.to_string(),
            })?;
        let section_id = section.id;

        // Dispatch on container architecture. The IR is generic
        // over `Isa`; per-ISA disassembly + CFG construction
        // happens here, then the wrapped section is stored in
        // the enum variant matching the architecture.
        let lifted = match self.binary.container.architecture {
            Architecture::Aarch64 => {
                let instructions = aarch64::disassemble_bytes(base, code)?;
                let cfg = build_cfg(&instructions);
                let plan =
                    RewritePlanGeneric::<Aarch64Isa>::lift_from_decoded_with_container(
                        &cfg,
                        &instructions,
                        &self.binary.container,
                    );
                LiftedTextSectionAny::Aarch64(LiftedTextSection {
                    section_id,
                    base_address: base,
                    instructions,
                    cfg,
                    plan,
                    overlays: Vec::new(),
                })
            }
            Architecture::Arm => {
                // ARMv7 container — Thumb-2 is the more common
                // case for production code; default to Thumb
                // sweep. Callers needing ARM-mode (A32) text
                // lift should use [`Self::lift_text_section_arm`].
                let instructions =
                    crate::isa::armv7::sweep::disassemble_bytes(base, code)
                        .map_err(thumb_disassemble_error_to_text_editor)?;
                let cfg = build_cfg(&instructions);
                let plan = RewritePlanGeneric::<ThumbIsa>::lift_from_decoded_with_container(
                    &cfg,
                    &instructions,
                    &self.binary.container,
                );
                LiftedTextSectionAny::Thumb(LiftedTextSection {
                    section_id,
                    base_address: base,
                    instructions,
                    cfg,
                    plan,
                    overlays: Vec::new(),
                })
            }
            Architecture::X86_64 | Architecture::X86 => {
                let bitness = x86::bitness_for_architecture(self.binary.container.architecture)
                    .expect("x86 architecture maps to a bitness");
                let decoded = x86::disassemble_bytes(base, code, bitness)
                    .map_err(|e| TextEditorError::DisassembleX86(e.to_string()))?;
                let instructions = decoded.into_iter().map(|d| d.instr).collect();
                LiftedTextSectionAny::X86(X86LiftedTextSection {
                    section_id,
                    base_address: base,
                    bitness,
                    instructions,
                    patches: Vec::new(),
                })
            }
            Architecture::Other => {
                return Err(TextEditorError::SectionNotText {
                    name: format!(
                        "{name} (container architecture is unsupported)"
                    ),
                });
            }
        };
        self.text = Some(lifted);
        Ok(())
    }

    /// AArch64 tolerant lift: like [`Self::lift_text_section`], but words the
    /// decoder doesn't recognise become placeholder `NOP`s (the lift never fails
    /// on an unsupported encoding), and their addresses are returned. The caller
    /// MUST NOT rewrite any function overlapping a returned address — the
    /// placeholders don't round-trip, so those functions must be left verbatim.
    /// Non-AArch64 containers fall back to the strict [`Self::lift_text_section`]
    /// and return an empty list (other ISAs have no tolerant sweep yet).
    pub fn lift_text_section_tolerant(
        &mut self,
        name: &str,
    ) -> Result<Vec<(u64, u32)>, TextEditorError> {
        if !matches!(self.binary.container.architecture, Architecture::Aarch64) {
            self.lift_text_section(name)?;
            return Ok(Vec::new());
        }
        let section = self
            .binary
            .container
            .sections
            .iter()
            .find(|s| s.name == name)
            .ok_or_else(|| TextEditorError::SectionNotFound(name.to_string()))?;
        let (base, code) = section
            .for_disassembly()
            .ok_or_else(|| TextEditorError::SectionNotText { name: name.to_string() })?;
        let section_id = section.id;

        let (instructions, undecodable) = aarch64::disassemble_bytes_tolerant(base, code)?;
        let cfg = build_cfg(&instructions);
        let plan = RewritePlanGeneric::<Aarch64Isa>::lift_from_decoded_with_container(
            &cfg,
            &instructions,
            &self.binary.container,
        );
        self.text = Some(LiftedTextSectionAny::Aarch64(LiftedTextSection {
            section_id,
            base_address: base,
            instructions,
            cfg,
            plan,
            overlays: Vec::new(),
        }));
        Ok(undecodable)
    }

    /// Lift the named text section as ARM-mode (A32) rather
    /// than Thumb-2. Use this for sections (most commonly the
    /// PLT) that the linker emits as A32 even in an
    /// otherwise-Thumb binary. Errors if the container's
    /// architecture isn't ARMv7.
    pub fn lift_text_section_arm(&mut self, name: &str) -> Result<(), TextEditorError> {
        if !matches!(self.binary.container.architecture, Architecture::Arm) {
            return Err(TextEditorError::SectionNotText {
                name: format!("{name} (lift_text_section_arm requires ARMv7 container)"),
            });
        }
        let section = self
            .binary
            .container
            .sections
            .iter()
            .find(|s| s.name == name)
            .ok_or_else(|| TextEditorError::SectionNotFound(name.to_string()))?;
        let (base, code) = section
            .for_disassembly()
            .ok_or_else(|| TextEditorError::SectionNotText {
                name: name.to_string(),
            })?;
        let section_id = section.id;
        let instructions =
            crate::isa::armv7::arm::sweep::disassemble_bytes(base, code)
                .map_err(arm_disassemble_error_to_text_editor)?;
        let cfg = build_cfg(&instructions);
        let plan = RewritePlanGeneric::<ArmIsa>::lift_from_decoded_with_container(
            &cfg,
            &instructions,
            &self.binary.container,
        );
        self.text = Some(LiftedTextSectionAny::Arm(LiftedTextSection {
            section_id,
            base_address: base,
            instructions,
            cfg,
            plan,
            overlays: Vec::new(),
        }));
        Ok(())
    }

    /// Convenience constructor: build a new [`BinaryEditor`] and
    /// lift the named text section in one step. Equivalent to
    /// `BinaryEditor::new(container)?.lift_text_section(name)?`.
    /// Preserved for callers migrating from the old `TextEditor::for_section`.
    pub fn for_section(container: &Container, name: &str) -> Result<Self, TextEditorError> {
        let mut editor = Self::new(container)?;
        editor.lift_text_section(name)?;
        Ok(editor)
    }

    /// Like [`Self::for_section`], but tolerant of undecodable instructions
    /// (AArch64 only): words the decoder doesn't recognise are lifted as
    /// placeholder `NOP`s and their `(address, word)` returned, instead of failing
    /// the whole lift. The caller MUST avoid rewriting any function that overlaps a
    /// returned address — those placeholders don't round-trip, so the function's
    /// original bytes must be left verbatim. For non-AArch64 containers this is
    /// identical to [`Self::for_section`] and always returns an empty list.
    pub fn for_section_tolerant(
        container: &Container,
        name: &str,
    ) -> Result<(Self, Vec<(u64, u32)>), TextEditorError> {
        let mut editor = Self::new(container)?;
        let undecodable = editor.lift_text_section_tolerant(name)?;
        Ok((editor, undecodable))
    }
}

impl<I: Isa> LiftedTextSection<I> {
    /// Direct access to the underlying [`RewritePlan`](RewritePlanGeneric). Use this
    /// when you need to inspect or mutate the plan beyond what
    /// the editor's proxy methods expose.
    pub fn plan_mut(&mut self) -> &mut RewritePlanGeneric<I> {
        &mut self.plan
    }

    /// Read-only view of the [`RewritePlan`](RewritePlanGeneric).
    pub fn plan(&self) -> &RewritePlanGeneric<I> {
        &self.plan
    }

    /// Decoded instructions for the section, in source order.
    /// Useful when you need to know what's at a given address
    /// before deciding how to rewrite it.
    pub fn instructions(&self) -> &[I::DecodedInstruction] {
        &self.instructions
    }

    /// Control-flow graph for the section. Useful when an edit
    /// needs to reason about basic-block boundaries (e.g.,
    /// inserting at the end of a particular block).
    pub fn cfg(&self) -> &ControlFlowGraph {
        &self.cfg
    }

    /// Base virtual address of the edited section.
    pub fn base_address(&self) -> u64 {
        self.base_address
    }

    /// Overlay `bytes` onto the section at virtual address `va`, applied after
    /// layout/emit at commit time (so it overwrites whatever the plan emitted
    /// there). Use it to place pre-assembled, position-independent code or data
    /// into a freed region of this section — e.g. reusing the hole left by a
    /// destroyed function body instead of appending a new segment. The caller is
    /// responsible for keeping `[va, va+len)` inside the section and not
    /// overlapping live instructions or other overlays.
    pub fn overlay_bytes(&mut self, va: u64, bytes: Vec<u8>) {
        self.overlays.push((va, bytes));
    }

    /// The section id this view edits. Lets callers correlate
    /// with the binary's container for cross-cutting work.
    pub fn section_id(&self) -> SectionId {
        self.section_id
    }

    /// Redirect the branch instruction at `address` to a new
    /// target. Convenience proxy for [`RewritePlan::redirect_branch`](RewritePlanGeneric::redirect_branch).
    ///
    /// `address` is the absolute virtual address of the branch (as
    /// it appears in the disassembly); for ET_DYN that's the
    /// section's source `sh_addr` plus the in-section offset.
    pub fn redirect_branch_at(
        &mut self,
        address: u64,
        new_target: Target,
    ) -> Result<(), TextEditorError> {
        self.plan.redirect_branch(address, new_target)?;
        Ok(())
    }

    /// Redirect the symbolic target of the macro op at `address`.
    /// Convenience proxy for [`RewritePlan::redirect_macro_target`](RewritePlanGeneric::redirect_macro_target).
    pub fn redirect_macro_target_at(
        &mut self,
        address: u64,
        new_target: Target,
    ) -> Result<(), TextEditorError> {
        self.plan.redirect_macro_target(address, new_target)?;
        Ok(())
    }

    /// Replace the instruction at `address` with a new one. The
    /// new instruction is provided as a [`RewriteInstruction`](RewriteInstructionGeneric) so
    /// callers can express symbolic operands directly.
    pub fn replace_instruction_at(
        &mut self,
        address: u64,
        new_instruction: RewriteInstructionGeneric<I>,
    ) -> Result<(), TextEditorError> {
        // A function whose entry instruction fused into a macro (e.g. adrp+add)
        // would otherwise be un-editable at its entry: split it so the entry is a
        // plain instruction the trampoline can replace.
        self.plan.unfuse_macro_at(address);
        let target = self
            .plan
            .instruction_at_mut(address)
            .ok_or(EditError::AddressNotFound(address))?;
        *target = new_instruction;
        Ok(())
    }

    /// Insert one or more instructions immediately after the op at
    /// `address`. Proxy for [`RewritePlan::insert_after_address`](RewritePlanGeneric::insert_after_address).
    pub fn insert_after_address(
        &mut self,
        address: u64,
        new_instructions: Vec<RewriteInstructionGeneric<I>>,
    ) -> Result<(), TextEditorError> {
        self.plan.insert_after_address(address, new_instructions)?;
        Ok(())
    }

    /// Remove the op at `address`. Proxy for
    /// [`RewritePlan::remove_at_address`](RewritePlanGeneric::remove_at_address). The removed op is
    /// dropped; callers who need it should hold a clone first.
    pub fn remove_at_address(&mut self, address: u64) -> Result<(), TextEditorError> {
        self.plan.remove_at_address(address)?;
        Ok(())
    }
}
