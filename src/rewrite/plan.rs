//! `RewritePlan` — the editable rewrite-IR container.
//!
//! Generic over an [`Isa`] implementation so the same plan
//! type works for AArch64, ARMv7-Thumb, and ARMv7-ARM.
//!
//! Workflow:
//!
//! 1. [`RewritePlan::lift`] / [`RewritePlan::lift_with_container`]
//!    converts a CFG plus its decoded instructions into a plan
//!    whose branch targets are symbolic. The ISA's
//!    [`Isa::fuse_macros`] hook recognises common
//!    multi-instruction idioms and represents them as
//!    [`MacroOp`](crate::rewrite::ir::MacroOp) entries.
//! 2. Edit operations (`redirect_branch`, `redirect_macro_target`,
//!    `replace_terminator`, `insert_*`) mutate the plan in place.
//! 3. The layout pass decides where each block lands.
//! 4. The emit pass walks the laid-out plan and produces bytes.

use crate::container::Container;
use crate::isa::{FusionRelocationInfo, Isa, PcRelKind};
use crate::mc::{BasicBlockId, ControlFlowGraph};
use crate::rewrite::ir::{
    RewriteBlock, RewriteInstruction, RewriteOp, RewriteOperand, Target,
};
use std::collections::HashMap;

/// An editable, symbolic representation of a code region.
pub struct RewritePlan<I: Isa> {
    /// The function's blocks, in layout order.
    pub blocks: Vec<RewriteBlock<I>>,
}

impl<I: Isa> Default for RewritePlan<I> {
    fn default() -> Self {
        Self { blocks: Vec::new() }
    }
}

impl<I: Isa> Clone for RewritePlan<I> {
    fn clone(&self) -> Self {
        Self { blocks: self.blocks.clone() }
    }
}

impl<I: Isa> PartialEq for RewritePlan<I> {
    fn eq(&self, other: &Self) -> bool {
        self.blocks == other.blocks
    }
}

impl<I: Isa> Eq for RewritePlan<I> {}

impl<I: Isa> std::fmt::Debug for RewritePlan<I> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RewritePlan").field("blocks", &self.blocks).finish()
    }
}

#[derive(Debug, Clone, Eq, PartialEq)]
/// Why an edit to a [`RewritePlan`] failed.
pub enum EditError {
    /// No op was lifted from this source address.
    AddressNotFound(u64),
    /// The op at this address has no branch operand to redirect.
    NoBranchOperand(u64),
    /// The op at this address isn't a fused macro.
    NotAMacro(u64),
    /// The op at this address isn't a single instruction.
    NotAnInstruction(u64),
    /// No block has this id.
    UnknownBlock(BasicBlockId),
}

/// Per-instruction view into a decoded slice. The plan layer
/// is generic over how decoded instructions are represented;
/// callers feed in `(address, mnemonic, operands)` triples.
pub struct DecodedRef<'a, I: Isa> {
    /// Address of the instruction.
    pub address: u64,
    /// Its mnemonic.
    pub mnemonic: I::Mnemonic,
    /// Its decoded operands.
    pub operands: &'a [I::Operand],
    /// Encoded byte length of the source instruction. Threaded into
    /// the lifted [`RewriteInstruction::source_size`].
    pub size: u64,
    /// Bytes layout reserves for it when re-emitted ([`Isa::decoded_layout_size`]).
    /// Threaded into [`RewriteInstruction::layout_size`] when it differs
    /// from `size`.
    pub layout_size: u64,
}

impl<I: Isa> RewritePlan<I> {
    /// Convenience: lift directly from a slice of per-ISA
    /// `DecodedInstruction`s without the caller having to
    /// build a [`DecodedRef`] vec. Works for any ISA via the
    /// [`Isa::decoded_address`] / [`Isa::decoded_mnemonic`] /
    /// [`Isa::decoded_operands`] accessors.
    pub fn lift_from_decoded(
        cfg: &ControlFlowGraph,
        instructions: &[I::DecodedInstruction],
    ) -> Self {
        let refs: Vec<DecodedRef<I>> = instructions
            .iter()
            .map(|i| DecodedRef {
                address: I::decoded_address(i),
                mnemonic: I::decoded_mnemonic(i),
                operands: I::decoded_operands(i),
                size: I::decoded_size(i),
                layout_size: I::decoded_layout_size(i),
            })
            .collect();
        Self::lift_inner(cfg, &refs, None)
    }

    /// Like [`Self::lift_from_decoded`] but threads a
    /// [`Container`] for symbol resolution during lift.
    pub fn lift_from_decoded_with_container(
        cfg: &ControlFlowGraph,
        instructions: &[I::DecodedInstruction],
        container: &Container,
    ) -> Self {
        let refs: Vec<DecodedRef<I>> = instructions
            .iter()
            .map(|i| DecodedRef {
                address: I::decoded_address(i),
                mnemonic: I::decoded_mnemonic(i),
                operands: I::decoded_operands(i),
                size: I::decoded_size(i),
                layout_size: I::decoded_layout_size(i),
            })
            .collect();
        Self::lift_inner(cfg, &refs, Some(container))
    }
}

impl RewritePlan<crate::isa::aarch64::Aarch64Isa> {
    /// AArch64 convenience alias for
    /// [`Self::lift_from_decoded`]. Preserved so callers
    /// migrating from the pre-generic API don't have to
    /// rename.
    pub fn lift(
        cfg: &ControlFlowGraph,
        instructions: &[crate::isa::aarch64::DecodedInstruction],
    ) -> Self {
        Self::lift_from_decoded(cfg, instructions)
    }

    /// AArch64 convenience alias for
    /// [`Self::lift_from_decoded_with_container`].
    pub fn lift_with_container(
        cfg: &ControlFlowGraph,
        instructions: &[crate::isa::aarch64::DecodedInstruction],
        container: &Container,
    ) -> Self {
        Self::lift_from_decoded_with_container(cfg, instructions, container)
    }
}

impl<I: Isa> RewritePlan<I> {
    /// An empty plan.
    pub fn new() -> Self {
        Self::default()
    }

    /// Build a single-block plan from a flat list of
    /// [`RewriteInstruction`]s, running the ISA's macro-fusion
    /// pass.
    pub fn from_instructions(
        instructions: Vec<RewriteInstruction<I>>,
        container: Option<&Container>,
    ) -> Self {
        let block_at_address = HashMap::new();
        let relocations = HashMap::new();
        let ops = I::fuse_macros(instructions, &block_at_address, container, &relocations);
        Self {
            blocks: vec![RewriteBlock {
                id: BasicBlockId(0),
                ops,
            }],
        }
    }

    /// Lift a `(CFG, decoded-refs)` pair into a rewrite plan.
    /// The generic form takes [`DecodedRef`] slices —
    /// per-ISA helpers (e.g. AArch64's [`Self::lift`]) provide
    /// nicer wrappers that take the ISA's native
    /// `DecodedInstruction` type directly.
    pub fn lift_refs<'a>(
        cfg: &ControlFlowGraph,
        instructions: &'a [DecodedRef<'a, I>],
    ) -> Self {
        Self::lift_inner(cfg, instructions, None)
    }

    /// Generic form of [`Self::lift_with_container`] taking
    /// [`DecodedRef`] slices directly.
    pub fn lift_refs_with_container<'a>(
        cfg: &ControlFlowGraph,
        instructions: &'a [DecodedRef<'a, I>],
        container: &Container,
    ) -> Self {
        Self::lift_inner(cfg, instructions, Some(container))
    }

    fn lift_inner<'a>(
        cfg: &ControlFlowGraph,
        instructions: &'a [DecodedRef<'a, I>],
        container: Option<&Container>,
    ) -> Self {
        let block_at_address: HashMap<u64, BasicBlockId> = cfg
            .blocks
            .iter()
            .map(|block| (block.start, block.id))
            .collect();

        let pc_relative_relocations = container
            .map(build_pc_relative_relocation_lookup::<I>)
            .unwrap_or_default();

        let blocks = cfg
            .blocks
            .iter()
            .map(|block| {
                let lifted: Vec<RewriteInstruction<I>> = instructions
                    [block.instructions.clone()]
                .iter()
                .map(|insn| {
                    lift_instruction::<I>(
                        insn,
                        &block_at_address,
                        container,
                        &pc_relative_relocations,
                    )
                })
                .collect();
                let ops = I::fuse_macros(
                    lifted,
                    &block_at_address,
                    container,
                    &pc_relative_relocations,
                );
                RewriteBlock { id: block.id, ops }
            })
            .collect();

        Self { blocks }
    }

    fn locate(&self, address: u64) -> Option<(usize, usize)> {
        for (block_index, block) in self.blocks.iter().enumerate() {
            for (op_index, op) in block.ops.iter().enumerate() {
                if op.matches_source_address(address) {
                    return Some((block_index, op_index));
                }
            }
        }
        None
    }

    /// The op lifted from source `address`.
    pub fn op_at(&self, address: u64) -> Option<&RewriteOp<I>> {
        self.locate(address).map(|(b, i)| &self.blocks[b].ops[i])
    }

    /// The op lifted from source `address`, mutably.
    pub fn op_at_mut(&mut self, address: u64) -> Option<&mut RewriteOp<I>> {
        let (b, i) = self.locate(address)?;
        Some(&mut self.blocks[b].ops[i])
    }

    /// If a fused [`RewriteOp::Macro`] *begins* at `address`, split it back into
    /// its source instructions so the first is individually addressable. No-op if
    /// there's no op at `address`, it isn't a macro, or the macro starts earlier.
    ///
    /// Needed to edit a function whose entry instruction was fused — e.g. one that
    /// opens with an `adrp`+`add` load-address macro. Without this, an edit at the
    /// entry (a trampoline) finds a `Macro`, which [`Self::instruction_at_mut`]
    /// can't return, and the edit fails. Splitting is safe: the macro carries its
    /// original instructions, and re-emitting them raw is equivalent to the fused
    /// form (the fusion is a layout optimisation, not a semantic change).
    pub fn unfuse_macro_at(&mut self, address: u64) {
        let Some((b, i)) = self.locate(address) else {
            return;
        };
        let replacement: Vec<RewriteOp<I>> = match &self.blocks[b].ops[i] {
            RewriteOp::Macro(m)
                if m.original_instructions
                    .first()
                    .and_then(|ins| ins.original_address)
                    == Some(address) =>
            {
                m.original_instructions
                    .iter()
                    .cloned()
                    .map(RewriteOp::Instruction)
                    .collect()
            }
            _ => return,
        };
        self.blocks[b].ops.splice(i..=i, replacement);
    }

    /// The single instruction lifted from source `address` (not a macro).
    pub fn instruction_at(&self, address: u64) -> Option<&RewriteInstruction<I>> {
        match self.op_at(address)? {
            RewriteOp::Instruction(insn) => Some(insn),
            RewriteOp::Macro(_) | RewriteOp::Raw(_) => None,
        }
    }

    /// The single instruction lifted from source `address`, mutably.
    pub fn instruction_at_mut(&mut self, address: u64) -> Option<&mut RewriteInstruction<I>> {
        match self.op_at_mut(address)? {
            RewriteOp::Instruction(insn) => Some(insn),
            RewriteOp::Macro(_) | RewriteOp::Raw(_) => None,
        }
    }

    /// Point the branch at source `address` at `new_target`.
    pub fn redirect_branch(&mut self, address: u64, new_target: Target) -> Result<(), EditError> {
        let op = self
            .op_at_mut(address)
            .ok_or(EditError::AddressNotFound(address))?;
        let instr = match op {
            RewriteOp::Instruction(instr) => instr,
            RewriteOp::Macro(_) | RewriteOp::Raw(_) => {
                return Err(EditError::NotAnInstruction(address))
            }
        };
        for operand in &mut instr.operands {
            match operand {
                RewriteOperand::Branch(target) | RewriteOperand::Page(target) => {
                    *target = new_target;
                    return Ok(());
                }
                _ => {}
            }
        }
        Err(EditError::NoBranchOperand(address))
    }

    /// Point the macro at source `address` at `new_target`.
    pub fn redirect_macro_target(
        &mut self,
        address: u64,
        new_target: Target,
    ) -> Result<(), EditError> {
        let op = self
            .op_at_mut(address)
            .ok_or(EditError::AddressNotFound(address))?;
        match op {
            RewriteOp::Macro(macro_op) => {
                macro_op.target = new_target;
                Ok(())
            }
            RewriteOp::Instruction(_) | RewriteOp::Raw(_) => Err(EditError::NotAMacro(address)),
        }
    }

    /// Replace the op at source `address` with `new` (typically a block's
    /// terminating branch).
    pub fn replace_terminator(
        &mut self,
        block: BasicBlockId,
        new_terminator: RewriteInstruction<I>,
    ) -> Result<(), EditError> {
        let block_index = block.0;
        let block = self
            .blocks
            .get_mut(block_index)
            .ok_or(EditError::UnknownBlock(BasicBlockId(block_index)))?;
        let new = RewriteOp::Instruction(new_terminator);
        if let Some(last) = block.ops.last_mut() {
            *last = new;
        } else {
            block.ops.push(new);
        }
        Ok(())
    }

    /// Insert instructions after the op at source `address`, in order.
    pub fn insert_after_address(
        &mut self,
        address: u64,
        new_instructions: Vec<RewriteInstruction<I>>,
    ) -> Result<(), EditError> {
        let (block_index, op_index) = self
            .locate(address)
            .ok_or(EditError::AddressNotFound(address))?;
        let block = &mut self.blocks[block_index];
        let insert_at = op_index + 1;
        for (offset, instruction) in new_instructions.into_iter().enumerate() {
            block
                .ops
                .insert(insert_at + offset, RewriteOp::Instruction(instruction));
        }
        Ok(())
    }

    /// Remove the op at source `address`, returning it.
    pub fn remove_at_address(&mut self, address: u64) -> Result<RewriteOp<I>, EditError> {
        let (block_index, op_index) = self
            .locate(address)
            .ok_or(EditError::AddressNotFound(address))?;
        Ok(self.blocks[block_index].ops.remove(op_index))
    }
}

fn lift_instruction<'a, I: Isa>(
    insn: &DecodedRef<'a, I>,
    block_at_address: &HashMap<u64, BasicBlockId>,
    container: Option<&Container>,
    pc_relative_relocations: &HashMap<u64, FusionRelocationInfo>,
) -> RewriteInstruction<I> {
    // If a relocation applies to this instruction and targets
    // a PC-relative operand, prefer it over whatever
    // displacement the decoded operand carries.
    let reloc_target = pc_relative_relocations
        .get(&insn.address)
        .filter(|r| I::is_pc_relative_relocation(r.kind))
        .and_then(|r| r.symbol.map(Target::Symbol));

    let operands = insn
        .operands
        .iter()
        .map(|operand| match I::pcrel_kind(operand) {
            Some((PcRelKind::Branch, addr)) => {
                let target = reloc_target.unwrap_or_else(|| {
                    resolve_address(addr, block_at_address, container)
                });
                RewriteOperand::Branch(target)
            }
            // An ADRP's page base is NOT a reference to whatever block or
            // symbol happens to start on that page boundary — what it addresses
            // is page + the companion's lo12, which only fusion
            // (`try_fuse_adrp_add`) can see. Symbolizing the bare page to a
            // coincident block made the block's relocated, unaligned address
            // reach the ADRP encoder (`InvalidOperand { AddrAdrp }`) and also
            // blocked fusing the pair. Keep it absolute; fusion resolves the
            // combined target to a block/symbol itself.
            Some((PcRelKind::Page, addr)) => {
                RewriteOperand::Page(reloc_target.unwrap_or(Target::Absolute(addr)))
            }
            None => RewriteOperand::Decoded(operand.clone()),
        })
        .collect();
    RewriteInstruction {
        mnemonic: insn.mnemonic,
        operands,
        original_address: Some(insn.address),
        source_size: Some(insn.size),
        layout_size: (insn.layout_size != insn.size).then_some(insn.layout_size),
    }
}

fn build_pc_relative_relocation_lookup<I: Isa>(
    container: &Container,
) -> HashMap<u64, FusionRelocationInfo> {
    let mut map = HashMap::new();
    for relocation in &container.relocations {
        if !I::is_lift_relevant_relocation(relocation.kind) {
            continue;
        }
        let section = container.section(relocation.section);
        let address = section.address + relocation.offset;
        let symbol = relocation.symbol;
        map.entry(address)
            .or_insert(FusionRelocationInfo {
                kind: relocation.kind,
                symbol,
            });
    }
    map
}

fn resolve_address(
    address: u64,
    block_at_address: &HashMap<u64, BasicBlockId>,
    container: Option<&Container>,
) -> Target {
    if let Some(&id) = block_at_address.get(&address) {
        return Target::Block(id);
    }
    if let Some(container) = container {
        if let Some(symbol) = container.symbol_at_address(address) {
            return Target::Symbol(symbol.id);
        }
    }
    Target::Absolute(address)
}
