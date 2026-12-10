//! Constructing an editor and lifting a text section; edits on a lifted section.

use super::*;
use crate::isa::RewriteBackend;

impl BinaryEditor {
    /// Construct a new editor over `container` without lifting any
    /// text section. Use this when the only edits are
    /// whole-binary (e.g. [`BinaryState::add_library_dependency`],
    /// [`BinaryState::add_function`]).
    pub fn new(container: &Container) -> Result<Self, EditError> {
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
                appended_names: AppendedSectionNames::deterministic(),
                requires_writer_commit: false,
            },
            text: None,
        })
    }

    /// Lift the named text section so its code can be edited, replacing any
    /// section lifted before. Get at it afterwards with [`Self::text_mut`]
    /// (AArch64, Thumb, ARM) or [`Self::x86_text_mut`].
    ///
    /// `name` is matched literally against the container's section names
    /// (`.text`, `__text`, …); the section must hold code
    /// ([`EditError::SectionNotText`] otherwise). `options` picks the
    /// instruction set and how strict decoding is:
    ///
    /// ```no_run
    /// # use mcforge::container::Container;
    /// # use mcforge::rewrite::{BinaryEditor, LiftMode, LiftOptions};
    /// # let container: Container = unimplemented!();
    /// let mut editor = BinaryEditor::new(&container)?;
    /// // The PLT of an ARMv7 binary is ARM-mode code.
    /// editor.lift(".plt", LiftOptions::default().mode(LiftMode::Arm))?;
    /// # Ok::<(), mcforge::rewrite::EditError>(())
    /// ```
    pub fn lift(&mut self, name: &str, options: LiftOptions) -> Result<LiftReport, EditError> {
        let architecture = self.binary.container.architecture;
        let section = self
            .binary
            .container
            .sections
            .iter()
            .find(|s| s.name == name)
            .ok_or_else(|| EditError::SectionNotFound(name.to_string()))?;
        let (base, code) = section
            .for_disassembly()
            .ok_or_else(|| EditError::SectionNotText {
                name: name.to_string(),
            })?;
        let section_id = section.id;
        let container = &self.binary.container;
        let unsupported = |operation| EditError::UnsupportedArchitecture {
            operation,
            architecture,
        };
        let mut report = LiftReport::default();

        let lifted = match (architecture, options.mode) {
            (Architecture::Aarch64, LiftMode::Auto) => {
                let instructions = if options.tolerant {
                    let (instructions, undecodable) =
                        aarch64::disassemble_bytes_tolerant(base, code)?;
                    report.undecodable = undecodable;
                    instructions
                } else {
                    aarch64::disassemble_bytes(base, code)?
                };
                LiftedTextSectionAny::Aarch64(lift_decoded(
                    section_id,
                    base,
                    instructions,
                    container,
                ))
            }
            (Architecture::Arm, LiftMode::Auto | LiftMode::Thumb) => {
                let instructions = crate::isa::armv7::sweep::disassemble_bytes(base, code)?;
                LiftedTextSectionAny::Thumb(lift_decoded(section_id, base, instructions, container))
            }
            (Architecture::Arm, LiftMode::Arm) => {
                let instructions = crate::isa::armv7::arm::sweep::disassemble_bytes(base, code)?;
                LiftedTextSectionAny::Arm(lift_decoded(section_id, base, instructions, container))
            }
            (Architecture::X86_64 | Architecture::X86, LiftMode::Auto | LiftMode::PatchOnly) => {
                let bitness = x86::bitness_for_architecture(architecture)
                    .expect("x86 architecture maps to a bitness");
                let instructions = if options.mode == LiftMode::PatchOnly {
                    Vec::new()
                } else {
                    x86::disassemble_bytes(base, code, bitness)?
                        .into_iter()
                        .map(|d| d.instr)
                        .collect()
                };
                LiftedTextSectionAny::X86(X86LiftedTextSection {
                    section_id,
                    base_address: base,
                    bitness,
                    instructions,
                    patches: Vec::new(),
                })
            }
            (_, LiftMode::Thumb) => return Err(unsupported("lift (Thumb mode)")),
            (_, LiftMode::Arm) => return Err(unsupported("lift (ARM mode)")),
            (_, LiftMode::PatchOnly) => return Err(unsupported("lift (patch-only mode)")),
            (_, LiftMode::Auto) => return Err(unsupported("lift")),
        };
        self.text = Some(lifted);
        Ok(report)
    }

    /// Build an editor and lift the named text section with the default
    /// [`LiftOptions`]: `BinaryEditor::new(container)?` then
    /// [`lift(name, LiftOptions::default())`](Self::lift).
    pub fn for_section(container: &Container, name: &str) -> Result<Self, EditError> {
        let mut editor = Self::new(container)?;
        editor.lift(name, LiftOptions::default())?;
        Ok(editor)
    }

    /// The lifted AArch64, Thumb or ARM section, or an error if nothing is
    /// lifted ([`EditError::NoTextLifted`]) or it's another instruction set
    /// ([`EditError::LiftedIsaMismatch`]). Name the instruction set with a
    /// type annotation or turbofish:
    ///
    /// ```no_run
    /// # use mcforge::rewrite::{aarch64, BinaryEditor};
    /// # let editor: BinaryEditor = unimplemented!();
    /// let text: &aarch64::LiftedTextSection = editor.text()?;
    /// # Ok::<(), mcforge::rewrite::EditError>(())
    /// ```
    pub fn text<I: LiftedIsa>(&self) -> Result<&LiftedTextSection<I>, EditError> {
        let any = self.text.as_ref().ok_or(EditError::NoTextLifted)?;
        I::view(any).ok_or(EditError::LiftedIsaMismatch {
            requested: I::NAME,
            lifted: any.isa_name(),
        })
    }

    /// Mutable [`Self::text`].
    pub fn text_mut<I: LiftedIsa>(&mut self) -> Result<&mut LiftedTextSection<I>, EditError> {
        let any = self.text.as_mut().ok_or(EditError::NoTextLifted)?;
        let lifted = any.isa_name();
        I::view_mut(any).ok_or(EditError::LiftedIsaMismatch {
            requested: I::NAME,
            lifted,
        })
    }

    /// The whole-binary state and the lifted section at once, for code that
    /// edits both (e.g. appends a function, then redirects a call to it):
    ///
    /// ```no_run
    /// # use mcforge::rewrite::{aarch64, BinaryEditor, Target};
    /// # let mut editor: BinaryEditor = unimplemented!();
    /// # let body: Vec<aarch64::RewriteInstruction> = vec![];
    /// let (binary, text) = editor.split_mut::<mcforge::isa::aarch64::Aarch64Isa>()?;
    /// let hook = binary.add_function("hook", body)?;
    /// text.redirect_branch_at(0x1234, Target::Symbol(hook))?;
    /// # Ok::<(), mcforge::rewrite::EditError>(())
    /// ```
    pub fn split_mut<I: LiftedIsa>(
        &mut self,
    ) -> Result<(&mut BinaryState, &mut LiftedTextSection<I>), EditError> {
        let any = self.text.as_mut().ok_or(EditError::NoTextLifted)?;
        let lifted = any.isa_name();
        let text = I::view_mut(any).ok_or(EditError::LiftedIsaMismatch {
            requested: I::NAME,
            lifted,
        })?;
        Ok((&mut self.binary, text))
    }

    /// The lifted x86 section; errors as [`Self::text`].
    pub fn x86_text(&self) -> Result<&X86LiftedTextSection, EditError> {
        let any = self.text.as_ref().ok_or(EditError::NoTextLifted)?;
        any.x86().ok_or(EditError::LiftedIsaMismatch {
            requested: "x86",
            lifted: any.isa_name(),
        })
    }

    /// Mutable [`Self::x86_text`].
    pub fn x86_text_mut(&mut self) -> Result<&mut X86LiftedTextSection, EditError> {
        self.split_x86_mut().map(|(_, text)| text)
    }

    /// [`Self::split_mut`] for x86.
    pub fn split_x86_mut(
        &mut self,
    ) -> Result<(&mut BinaryState, &mut X86LiftedTextSection), EditError> {
        let any = self.text.as_mut().ok_or(EditError::NoTextLifted)?;
        let lifted = any.isa_name();
        let text = any.x86_mut().ok_or(EditError::LiftedIsaMismatch {
            requested: "x86",
            lifted,
        })?;
        Ok((&mut self.binary, text))
    }

    /// The lifted section whatever its instruction set, or `None` if nothing
    /// is lifted.
    pub fn lifted(&self) -> Option<&LiftedTextSectionAny> {
        self.text.as_ref()
    }

    /// Mutable [`Self::lifted`].
    pub fn lifted_mut(&mut self) -> Option<&mut LiftedTextSectionAny> {
        self.text.as_mut()
    }
}

/// Build the CFG and plan for a freshly decoded section.
fn lift_decoded<I: RewriteBackend>(
    section_id: SectionId,
    base_address: u64,
    instructions: Vec<I::DecodedInstruction>,
    container: &Container,
) -> LiftedTextSection<I>
where
    I::DecodedInstruction: crate::mc::InstructionInfo,
{
    let cfg = build_cfg(&instructions);
    let plan = RewritePlan::<I>::lift(&cfg, &instructions, Some(container));
    LiftedTextSection {
        section_id,
        base_address,
        instructions,
        cfg,
        plan,
        overlays: Vec::new(),
    }
}

/// How [`BinaryEditor::lift`] decodes a section.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum LiftMode {
    /// The container's natural instruction set: AArch64, Thumb for ARMv7,
    /// or x86 / x86-64.
    #[default]
    Auto,
    /// ARMv7 Thumb (T32). The same as `Auto` on an ARMv7 binary.
    Thumb,
    /// ARMv7 ARM mode (A32): for sections such as the PLT that the linker
    /// emits as A32 even in an otherwise-Thumb binary.
    Arm,
    /// x86 only: don't decode, just prepare the section for byte patches and
    /// trampolines ([`X86LiftedTextSection::add_patch`],
    /// [`X86LiftedTextSection::add_trampoline`]). The rest of the section is
    /// written back byte for byte, so its RIP-relative references stay valid.
    /// This is the mode [`BinaryEditor::relocate_function`] works in.
    PatchOnly,
}

/// Options for [`BinaryEditor::lift`]. Build with the setters:
/// `LiftOptions::default().tolerant(true)`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct LiftOptions {
    /// How to decode the section.
    pub mode: LiftMode,
    /// AArch64 only: lift words the decoder doesn't recognise as placeholder
    /// `NOP`s instead of failing, and report them in
    /// [`LiftReport::undecodable`]. Other instruction sets ignore it and fail
    /// on the first undecodable instruction.
    pub tolerant: bool,
}

impl LiftOptions {
    /// Set [`Self::mode`].
    pub fn mode(mut self, mode: LiftMode) -> Self {
        self.mode = mode;
        self
    }

    /// Set [`Self::tolerant`].
    pub fn tolerant(mut self, tolerant: bool) -> Self {
        self.tolerant = tolerant;
        self
    }
}

/// What [`BinaryEditor::lift`] found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct LiftReport {
    /// With [`LiftOptions::tolerant`]: the `(address, word)` of each
    /// instruction lifted as a placeholder. Don't rewrite any function that
    /// overlaps one of these addresses: the placeholders don't round-trip, so
    /// those functions must be left as they are.
    pub undecodable: Vec<(u64, u32)>,
}

impl<I: RewriteBackend> LiftedTextSection<I> {
    /// Direct access to the underlying [`RewritePlan`]. Use this
    /// when you need to inspect or mutate the plan beyond what
    /// the editor's proxy methods expose.
    pub fn plan_mut(&mut self) -> &mut RewritePlan<I> {
        &mut self.plan
    }

    /// Read-only view of the [`RewritePlan`].
    pub fn plan(&self) -> &RewritePlan<I> {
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
    /// target. Convenience proxy for [`RewritePlan::redirect_branch`].
    ///
    /// `address` is the absolute virtual address of the branch (as
    /// it appears in the disassembly); for ET_DYN that's the
    /// section's source `sh_addr` plus the in-section offset.
    pub fn redirect_branch_at(
        &mut self,
        address: u64,
        new_target: Target,
    ) -> Result<(), EditError> {
        self.plan.redirect_branch(address, new_target)?;
        Ok(())
    }

    /// Redirect the symbolic target of the macro op at `address`.
    /// Convenience proxy for [`RewritePlan::redirect_macro_target`].
    pub fn redirect_macro_target_at(
        &mut self,
        address: u64,
        new_target: Target,
    ) -> Result<(), EditError> {
        self.plan.redirect_macro_target(address, new_target)?;
        Ok(())
    }

    /// Replace the instruction at `address` with a new one. The
    /// new instruction is provided as a [`RewriteInstruction`] so
    /// callers can express symbolic operands directly. A replacement with
    /// no `original_address` takes the slot's, so later edits can still
    /// find it at `address`.
    pub fn replace_instruction_at(
        &mut self,
        address: u64,
        mut new_instruction: RewriteInstruction<I>,
    ) -> Result<(), EditError> {
        new_instruction.original_address.get_or_insert(address);
        // A function whose entry instruction fused into a macro (e.g. adrp+add)
        // would otherwise be un-editable at its entry: split it so the entry is a
        // plain instruction the trampoline can replace.
        self.plan.unfuse_macro_at(address);
        let target = self
            .plan
            .instruction_at_mut(address)
            .ok_or(PlanError::AddressNotFound(address))?;
        *target = new_instruction;
        Ok(())
    }

    /// Insert one or more instructions immediately after the op at
    /// `address`. Proxy for [`RewritePlan::insert_after_address`].
    pub fn insert_after_address(
        &mut self,
        address: u64,
        new_instructions: Vec<RewriteInstruction<I>>,
    ) -> Result<(), EditError> {
        self.plan.insert_after_address(address, new_instructions)?;
        Ok(())
    }

    /// Remove the op at `address`. Proxy for
    /// [`RewritePlan::remove_at_address`]. The removed op is
    /// dropped; callers who need it should hold a clone first.
    pub fn remove_at_address(&mut self, address: u64) -> Result<(), EditError> {
        self.plan.remove_at_address(address)?;
        Ok(())
    }
}
