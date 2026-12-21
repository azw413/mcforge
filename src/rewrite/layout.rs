//! Address assignment and branch-range fix-up.
//!
//! Generic over [`Isa`].

use crate::container::Container;
use crate::isa::RewriteBackend;
use crate::rewrite::ir::{ConstantId, RewriteInstruction, RewriteOp, Target};
use crate::rewrite::plan::RewritePlan;
use std::collections::HashMap;

const MAX_LAYOUT_ITERATIONS: usize = 16;

/// Layout decision for a single instruction at emit time.
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
#[non_exhaustive]
pub enum EmitStrategy {
    /// Encode normally.
    Normal,
    /// Widen a conditional branch into:
    ///
    /// ```text
    /// <inverted_cond> .Lskip
    /// <unconditional>  far_target
    /// .Lskip:
    /// ```
    InvertedConditional,
    /// Widen a byte-granular PC-relative data address
    /// (AArch64 `adr`, ±1 MiB) into a page-reach sequence:
    ///
    /// ```text
    /// adrp <rd>, <far_target page>
    /// add  <rd>, <rd>, #<far_target page-offset>
    /// ```
    WidenedPcRelData,
}

/// Where one op of a plan was placed.
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub struct InstructionLayout {
    /// Its address.
    pub address: u64,
    /// Bytes reserved for it; [`emit`](crate::rewrite::emit()) must produce
    /// exactly this many.
    pub size: u64,
    /// How it is to be encoded (normally, or widened to reach its target).
    pub strategy: EmitStrategy,
}

/// The result of [`lay_out`]: an address and size for every op of a plan,
/// with out-of-range branches relaxed or widened until everything reaches
/// its target.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct Layout {
    /// Address of the first byte.
    pub base_address: u64,
    /// Total size in bytes.
    pub total_size: u64,
    /// Address of each block, indexed like the plan's blocks.
    pub block_addresses: Vec<u64>,
    /// Placement of each op, indexed `[block][op]` like the plan.
    pub instruction_layouts: Vec<Vec<InstructionLayout>>,
    /// Assigned start address of each inline data constant in the plan.
    pub constant_addresses: HashMap<ConstantId, u64>,
}

/// Why [`lay_out`] failed.
#[derive(Debug, Clone, Eq, PartialEq)]
#[non_exhaustive]
pub enum LayoutError {
    /// A branch or address operand can't reach its target, even widened.
    DisplacementTooLarge {
        /// Address of the instruction.
        instruction_address: u64,
        /// Address it refers to.
        target_address: u64,
        /// The distance between them.
        displacement: i64,
    },
    /// A target kind layout can't resolve to an address (e.g. a constant).
    UnresolvableTarget {
        /// Which kind.
        kind: &'static str,
    },
    /// Two inline data ops use the same constant id.
    DuplicateConstant {
        /// The duplicated id.
        constant_id: usize,
    },
    /// Inline data was laid out at an address violating its required alignment.
    ConstantMisaligned {
        /// The constant id.
        constant_id: usize,
        /// Assigned address.
        address: u64,
        /// Required alignment.
        alignment: u64,
    },
    /// A symbol target has no address (an import with no PLT entry or
    /// stub).
    UndefinedSymbol {
        /// Index of the symbol.
        symbol_id: usize,
    },
    /// A symbol target was used without a container to resolve it in.
    SymbolWithoutContainer,
    /// Branch relaxation/widening didn't settle within its iteration limit.
    DidNotConverge,
}

impl std::fmt::Display for LayoutError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DisplacementTooLarge {
                instruction_address,
                target_address,
                displacement,
            } => {
                write!(
                    f,
                    "{target_address:#x} is out of reach of the instruction at \
                     {instruction_address:#x} ({displacement:+#x} bytes)",
                )
            }
            Self::UnresolvableTarget { kind } => write!(f, "can't resolve a {kind} target"),
            Self::DuplicateConstant { constant_id } => {
                write!(f, "duplicate inline-data constant id {constant_id}")
            }
            Self::ConstantMisaligned {
                constant_id,
                address,
                alignment,
            } => write!(
                f,
                "inline-data constant {constant_id} at {address:#x} is not {alignment}-byte aligned"
            ),
            Self::UndefinedSymbol { symbol_id } => {
                write!(
                    f,
                    "symbol #{symbol_id} has no address (an import with no stub?)"
                )
            }
            Self::SymbolWithoutContainer => {
                write!(f, "symbol target with no container to resolve it")
            }
            Self::DidNotConverge => write!(f, "branch relaxation didn't converge"),
        }
    }
}

impl std::error::Error for LayoutError {}

/// Lay out `plan` starting at `base_address`.
pub fn lay_out<I: RewriteBackend>(
    plan: &RewritePlan<I>,
    base_address: u64,
    container: Option<&Container>,
) -> Result<Layout, LayoutError> {
    lay_out_inner(plan, base_address, container, false)
}

/// Lay out `plan` purely to determine its **byte size** (and confirm it emits no
/// relocations), independent of where it will finally sit. Unlike [`lay_out`],
/// an out-of-range *unconditional* branch is NOT an error here: such a branch
/// never changes size, so it can't affect the measured layout, and the size probe
/// runs at a placeholder base (e.g. `0`) that has no relation to the real
/// placement — checking its range would be meaningless and rejects blobs that are
/// perfectly in range once placed near their targets. Out-of-range *conditional*
/// branches still widen (they DO change size), so the size stays accurate. The
/// real placement (via [`lay_out`] at the chosen VA) performs the authoritative
/// range check.
pub fn lay_out_for_size<I: RewriteBackend>(
    plan: &RewritePlan<I>,
    base_address: u64,
    container: Option<&Container>,
) -> Result<Layout, LayoutError> {
    lay_out_inner(plan, base_address, container, true)
}

fn lay_out_inner<I: RewriteBackend>(
    plan: &RewritePlan<I>,
    base_address: u64,
    container: Option<&Container>,
    size_probe: bool,
) -> Result<Layout, LayoutError> {
    let mut instruction_layouts: Vec<Vec<InstructionLayout>> = plan
        .blocks
        .iter()
        .map(|block| {
            block
                .ops
                .iter()
                .map(|op| InstructionLayout {
                    address: 0,
                    size: op.layout_byte_size(),
                    strategy: EmitStrategy::Normal,
                })
                .collect()
        })
        .collect();

    for _iteration in 0..MAX_LAYOUT_ITERATIONS {
        let (block_addresses, total_size) =
            assign_addresses(plan, &mut instruction_layouts, base_address);
        let constant_addresses = collect_constant_addresses(plan, &instruction_layouts)?;

        let grew = widen_out_of_range::<I>(
            plan,
            &mut instruction_layouts,
            &block_addresses,
            &constant_addresses,
            container,
            size_probe,
        )?;

        if !grew {
            return Ok(Layout {
                base_address,
                total_size,
                block_addresses,
                instruction_layouts,
                constant_addresses,
            });
        }
    }

    Err(LayoutError::DidNotConverge)
}

/// Lay out `plan` with each block placed at a caller-chosen address
/// (`block_addresses[i]`), e.g. scattered across freed `.text` holes. Every
/// block must end with an explicit branch (no implicit fallthrough across the
/// gaps). Returns `Err(DidNotConverge)` if any PC-relative branch ends up out of
/// range (the caller should fall back to a contiguous placement), since widening
/// would change sizes and break the fixed hole assignment.
pub fn lay_out_scattered<I: RewriteBackend>(
    plan: &RewritePlan<I>,
    block_addresses: &[u64],
    container: Option<&Container>,
) -> Result<Layout, LayoutError> {
    let mut instruction_layouts: Vec<Vec<InstructionLayout>> = plan
        .blocks
        .iter()
        .map(|block| {
            block
                .ops
                .iter()
                .map(|op| InstructionLayout {
                    address: 0,
                    size: op.layout_byte_size(),
                    strategy: EmitStrategy::Normal,
                })
                .collect()
        })
        .collect();

    let mut total_size = 0u64;
    for (bi, layouts) in instruction_layouts.iter_mut().enumerate() {
        let mut current = block_addresses[bi];
        for layout in layouts {
            layout.address = current;
            current = current.wrapping_add(layout.size);
            total_size += layout.size;
        }
    }

    let constant_addresses = collect_constant_addresses(plan, &instruction_layouts)?;

    // No widening for a fixed placement — if anything is out of range, bail.
    let grew = widen_out_of_range::<I>(
        plan,
        &mut instruction_layouts,
        block_addresses,
        &constant_addresses,
        container,
        false,
    )?;
    if grew {
        return Err(LayoutError::DidNotConverge);
    }

    Ok(Layout {
        base_address: block_addresses.first().copied().unwrap_or(0),
        total_size,
        block_addresses: block_addresses.to_vec(),
        instruction_layouts,
        constant_addresses,
    })
}

fn collect_constant_addresses<I: RewriteBackend>(
    plan: &RewritePlan<I>,
    instruction_layouts: &[Vec<InstructionLayout>],
) -> Result<HashMap<ConstantId, u64>, LayoutError> {
    let mut constants = HashMap::new();
    for (block_index, block) in plan.blocks.iter().enumerate() {
        for (op_index, op) in block.ops.iter().enumerate() {
            let RewriteOp::Data(data) = op else {
                continue;
            };
            let layout = instruction_layouts[block_index][op_index];
            if data.align > 1 && !layout.address.is_multiple_of(data.align) {
                return Err(LayoutError::ConstantMisaligned {
                    constant_id: data.id.0,
                    address: layout.address,
                    alignment: data.align,
                });
            }
            if constants.insert(data.id, layout.address).is_some() {
                return Err(LayoutError::DuplicateConstant {
                    constant_id: data.id.0,
                });
            }
        }
    }
    Ok(constants)
}

fn assign_addresses<I: RewriteBackend>(
    plan: &RewritePlan<I>,
    instruction_layouts: &mut [Vec<InstructionLayout>],
    base_address: u64,
) -> (Vec<u64>, u64) {
    let mut current = base_address;
    let mut block_addresses = Vec::with_capacity(plan.blocks.len());

    for layouts in instruction_layouts.iter_mut() {
        block_addresses.push(current);
        for layout in layouts {
            layout.address = current;
            current = current.wrapping_add(layout.size);
        }
    }

    (block_addresses, current.wrapping_sub(base_address))
}

fn widen_out_of_range<I: RewriteBackend>(
    plan: &RewritePlan<I>,
    instruction_layouts: &mut [Vec<InstructionLayout>],
    block_addresses: &[u64],
    constant_addresses: &HashMap<ConstantId, u64>,
    container: Option<&Container>,
    size_probe: bool,
) -> Result<bool, LayoutError> {
    let mut grew = false;

    for (block_index, block) in plan.blocks.iter().enumerate() {
        for (instr_index, op) in block.ops.iter().enumerate() {
            let RewriteOp::Instruction(instr) = op else {
                continue;
            };
            let Some(target) = pc_relative_layout_target(instr) else {
                continue;
            };

            let target_address = match resolve_target_with_constants(
                target,
                block_addresses,
                constant_addresses,
                container,
            ) {
                Ok(addr) => addr,
                Err(LayoutError::UndefinedSymbol { .. }) => continue,
                Err(other) => return Err(other),
            };
            let here = instruction_layouts[block_index][instr_index].address;
            let strategy = instruction_layouts[block_index][instr_index].strategy;
            let size = instruction_layouts[block_index][instr_index].size;
            let displacement = (target_address as i64).wrapping_sub(here as i64);

            let range = effective_range::<I>(instr.mnemonic, strategy, size);
            let Some(range) = range else { continue };

            if displacement >= -range && displacement < range {
                continue;
            }

            match strategy {
                EmitStrategy::Normal => {
                    if let Some(long) = I::long_form_size(instr.mnemonic, size) {
                        // Branch relaxation (x86 rel8 → rel32). Growing moves
                        // everything after it, so the loop re-checks every
                        // branch on the next iteration. Done in size probes
                        // too: it only ever over-estimates.
                        instruction_layouts[block_index][instr_index].size = long;
                        grew = true;
                    } else if I::invert_conditional_branch(instr.mnemonic).is_some() {
                        instruction_layouts[block_index][instr_index].strategy =
                            EmitStrategy::InvertedConditional;
                        instruction_layouts[block_index][instr_index].size =
                            I::widened_conditional_size();
                        grew = true;
                    } else if I::is_widenable_pcrel_data(instr.mnemonic) {
                        instruction_layouts[block_index][instr_index].strategy =
                            EmitStrategy::WidenedPcRelData;
                        instruction_layouts[block_index][instr_index].size =
                            I::widened_pcrel_data_size();
                        grew = true;
                    } else if size_probe {
                        // Size probe: an out-of-range unconditional branch doesn't
                        // change size, and the probe base is unrelated to the final
                        // placement, so its range is meaningless here. Skip it — the
                        // real placement layout validates the range.
                        continue;
                    } else {
                        return Err(LayoutError::DisplacementTooLarge {
                            instruction_address: here,
                            target_address,
                            displacement,
                        });
                    }
                }
                EmitStrategy::InvertedConditional | EmitStrategy::WidenedPcRelData => {
                    if size_probe {
                        continue;
                    }
                    return Err(LayoutError::DisplacementTooLarge {
                        instruction_address: here,
                        target_address,
                        displacement,
                    });
                }
            }
        }
    }

    Ok(grew)
}

pub(crate) fn effective_range<I: RewriteBackend>(
    mnemonic: I::Mnemonic,
    strategy: EmitStrategy,
    size: u64,
) -> Option<i64> {
    match strategy {
        EmitStrategy::Normal => I::pcrel_range_for_size(mnemonic, size),
        EmitStrategy::InvertedConditional => Some(I::widened_conditional_range()),
        EmitStrategy::WidenedPcRelData => Some(I::widened_pcrel_data_range()),
    }
}

fn pc_relative_layout_target<I: RewriteBackend>(instr: &RewriteInstruction<I>) -> Option<Target> {
    use crate::rewrite::ir::RewriteOperand;
    instr.operands.iter().find_map(|operand| match operand {
        RewriteOperand::Branch(target) | RewriteOperand::Data(target) => Some(*target),
        _ => None,
    })
}

pub(crate) fn resolve_target_with_constants(
    target: Target,
    block_addresses: &[u64],
    constant_addresses: &HashMap<ConstantId, u64>,
    container: Option<&Container>,
) -> Result<u64, LayoutError> {
    match target {
        Target::Block(id) => Ok(block_addresses[id.0]),
        Target::Absolute(addr) => Ok(addr),
        Target::Symbol(id) => {
            let container = container.ok_or(LayoutError::SymbolWithoutContainer)?;
            container
                .callable_address_of_symbol(id)
                .ok_or(LayoutError::UndefinedSymbol { symbol_id: id.0 })
        }
        Target::Constant(id) => constant_addresses
            .get(&id)
            .copied()
            .ok_or(LayoutError::UnresolvableTarget { kind: "Constant" }),
    }
}
