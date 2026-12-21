//! [`Isa`] implementation for x86-64.
//!
//! - **Operands.** Decoding projects a direct near branch or call target as
//!   [`X86Operand::Branch`]; everything else rides inside the iced
//!   `Instruction` and is copied verbatim. RIP-relative memory operands
//!   aren't in the operand model, so copying an unmodified instruction to a
//!   new address re-encodes them (`relocate_unmodified`).
//! - **Synthesized instructions.** [`X86Operand::Synthesized`] carries a
//!   complete, opaque instruction, encoded as-is at its final address (built
//!   with the `rewrite::x86` helpers).
//! - **Branch relaxation.** Branches lift at their source size (`jmp short`
//!   is 2 bytes); layout grows one to its rel32 form (5 bytes, or 6 for
//!   `jcc`) only when its target is out of rel8 reach, so code moved as a
//!   whole keeps its layout.
//! - **Encoding** from operands covers near branches and calls (rel8 and
//!   rel32) and synthesized instructions.

use super::sweep::project_operands;
use super::{
    encode_instruction, Bitness, EncodeError, Gpr, X86DecodedInstruction, X86Mnemonic, X86Operand,
};
use crate::container::RelocationKind;
use crate::isa::{Isa, IsaEncodeOutput, PcRelKind, PcRelOperandError, RewriteBackend};
use iced_x86::{Code, Decoder, DecoderOptions, Instruction, Mnemonic};

/// Marker type implementing [`Isa`] for x86-64.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash)]
pub struct X86Isa;

/// x86 has no `adrp+add`/`movw+movt`-style fusion (RIP-relative is a single
/// instruction), so there are no macro kinds yet.
#[derive(Debug, Copy, Clone, Eq, PartialEq, Hash)]
#[non_exhaustive]
pub enum X86MacroKind {}

/// rel32 reaches ±2 GiB.
const REL32_HALF_RANGE: i64 = i32::MAX as i64;
/// rel8 (`jmp short`, `jcc short`): 2 bytes, reaching ±126 in layout terms
/// (see `pcrel_range_for_size`).
const REL8_SIZE: u64 = 2;
const REL8_HALF_RANGE: i64 = 126;

/// Near branch/call mnemonics with a `Branch` operand, and their rel8
/// (`None` for `call`) and rel32 encodings.
const BRANCH_FORMS: &[(Mnemonic, Option<Code>, Code)] = &[
    (Mnemonic::Jmp, Some(Code::Jmp_rel8_64), Code::Jmp_rel32_64),
    (Mnemonic::Call, None, Code::Call_rel32_64),
    (Mnemonic::Jo, Some(Code::Jo_rel8_64), Code::Jo_rel32_64),
    (Mnemonic::Jno, Some(Code::Jno_rel8_64), Code::Jno_rel32_64),
    (Mnemonic::Jb, Some(Code::Jb_rel8_64), Code::Jb_rel32_64),
    (Mnemonic::Jae, Some(Code::Jae_rel8_64), Code::Jae_rel32_64),
    (Mnemonic::Je, Some(Code::Je_rel8_64), Code::Je_rel32_64),
    (Mnemonic::Jne, Some(Code::Jne_rel8_64), Code::Jne_rel32_64),
    (Mnemonic::Jbe, Some(Code::Jbe_rel8_64), Code::Jbe_rel32_64),
    (Mnemonic::Ja, Some(Code::Ja_rel8_64), Code::Ja_rel32_64),
    (Mnemonic::Js, Some(Code::Js_rel8_64), Code::Js_rel32_64),
    (Mnemonic::Jns, Some(Code::Jns_rel8_64), Code::Jns_rel32_64),
    (Mnemonic::Jp, Some(Code::Jp_rel8_64), Code::Jp_rel32_64),
    (Mnemonic::Jnp, Some(Code::Jnp_rel8_64), Code::Jnp_rel32_64),
    (Mnemonic::Jl, Some(Code::Jl_rel8_64), Code::Jl_rel32_64),
    (Mnemonic::Jge, Some(Code::Jge_rel8_64), Code::Jge_rel32_64),
    (Mnemonic::Jle, Some(Code::Jle_rel8_64), Code::Jle_rel32_64),
    (Mnemonic::Jg, Some(Code::Jg_rel8_64), Code::Jg_rel32_64),
];

fn branch_form(m: Mnemonic) -> Option<&'static (Mnemonic, Option<Code>, Code)> {
    BRANCH_FORMS.iter().find(|(mnemonic, _, _)| *mnemonic == m)
}

/// The rel8 encoding of a near branch (`call` has none).
fn rel8_code(m: Mnemonic) -> Option<Code> {
    branch_form(m).and_then(|(_, rel8, _)| *rel8)
}

/// The rel32 encoding of a near branch or call.
pub(crate) fn rel32_code(m: Mnemonic) -> Option<Code> {
    branch_form(m).map(|(_, _, rel32)| *rel32)
}

/// Encoded size of the rel32 form we always emit for a near branch/call:
/// `jmp`/`call` = 5 (opcode + rel32), `jcc` = 6 (`0F 8x` + rel32).
pub(crate) fn branch_rel32_size(m: Mnemonic) -> Option<u64> {
    match m {
        Mnemonic::Jmp | Mnemonic::Call => Some(5),
        m if is_branch_mnemonic(m) => Some(6), // jcc family
        _ => None,
    }
}

/// True for the near branch/call mnemonics whose target is a `Branch` operand.
fn is_branch_mnemonic(m: Mnemonic) -> bool {
    branch_form(m).is_some()
}

impl Isa for X86Isa {
    type Mnemonic = X86Mnemonic;
    type Register = Gpr;
    type Operand = X86Operand;
    type EncodeError = EncodeError;
    type MacroKind = X86MacroKind;
    type DecodedInstruction = X86DecodedInstruction;

    fn runs_on(architecture: crate::container::Architecture) -> bool {
        architecture == crate::container::Architecture::X86_64
    }

    fn decoded_address(insn: &Self::DecodedInstruction) -> u64 {
        insn.address
    }

    fn decoded_mnemonic(insn: &Self::DecodedInstruction) -> Self::Mnemonic {
        X86Mnemonic(insn.instr.mnemonic())
    }

    /// Variable-length: the true decoded length.
    fn decoded_size(insn: &Self::DecodedInstruction) -> u64 {
        insn.size_bytes()
    }

    // decoded_layout_size: the default (the source size). Direct branches
    // start in their source form — a 2-byte `jmp short` stays 2 bytes — and
    // layout relaxes one to rel32 only when its target is out of rel8 reach
    // (`long_form_size`). Code moved as a whole keeps its internal short
    // branches, so its layout is unchanged.

    fn is_call(mnemonic: Self::Mnemonic) -> bool {
        mnemonic == X86Mnemonic::CALL
    }

    /// Copy an unmodified instruction to `emit_addr`. Direct branches
    /// re-encode from their `Branch` operand. RIP-relative memory operands
    /// aren't in the operand model, so they're re-encoded here: iced keeps the
    /// absolute target from decoding and recomputes the displacement for the
    /// new address. The re-encoding must keep the same length (the layout
    /// reserved the source size); out of ±2 GiB reach it fails and the
    /// emitter reports the instruction as unencodable.
    fn relocate_unmodified(
        decoded: &Self::DecodedInstruction,
        source: &[u8],
        emit_addr: u64,
    ) -> Option<Vec<u8>> {
        if !decoded.operands.is_empty() {
            return None;
        }
        if decoded.instr.is_ip_rel_memory_operand() {
            let bytes = encode_instruction(&decoded.instr, emit_addr, Bitness::Bits64).ok()?;
            return (bytes.len() == source.len()).then_some(bytes);
        }
        Some(source.to_vec())
    }

    fn decoded_operands(insn: &Self::DecodedInstruction) -> &[Self::Operand] {
        // Branch/call targets projected at decode time; non-branch instructions
        // have none (copied verbatim). RIP-relative data refs are not surfaced
        // as operands; `relocate_unmodified` re-encodes their displacement.
        &insn.operands
    }

    fn decode(address: u64, bytes: &[u8]) -> Option<Self::DecodedInstruction> {
        // 64-bit only for now (TODO: 32-bit via container bitness).
        let mut dec = Decoder::with_ip(64, bytes, address, DecoderOptions::NONE);
        if !dec.can_decode() {
            return None;
        }
        let instr = dec.decode();
        if instr.is_invalid() {
            return None;
        }
        let encoded =
            crate::mc::EncodedBytes::copy_from_slice(&bytes[..instr.len().min(bytes.len())])?;
        (encoded.len() == instr.len()).then_some(X86DecodedInstruction {
            address,
            instr,
            operands: project_operands(&instr),
            encoded,
            bitness: super::sweep::Bitness::Bits64,
        })
    }

    fn pcrel_kind(operand: &Self::Operand) -> Option<(PcRelKind, u64)> {
        match operand {
            X86Operand::Branch(addr) => Some((PcRelKind::Branch, *addr)),
            // Fixed encoding; iced resolves its RIP-relative/branch target at
            // the final address, so layout has nothing to retarget or widen.
            X86Operand::Synthesized(_) => None,
        }
    }

    fn substitute_pcrel(operand: &Self::Operand, address: u64) -> Self::Operand {
        match operand {
            X86Operand::Branch(_) => X86Operand::Branch(address),
            other => other.clone(),
        }
    }

    fn make_pcrel_operand(
        kind: PcRelKind,
        address: u64,
    ) -> Result<Self::Operand, PcRelOperandError> {
        // x86 only produces `Branch`-style PC-relative operands (no `Page`).
        match kind {
            PcRelKind::Branch => Ok(X86Operand::Branch(address)),
            PcRelKind::Page | PcRelKind::Data => Err(PcRelOperandError::UnsupportedKind(kind)),
        }
    }

    fn pcrel_range_bytes(mnemonic: Self::Mnemonic) -> Option<i64> {
        is_branch_mnemonic(mnemonic.0).then_some(REL32_HALF_RANGE)
    }

    /// rel8 forms (`jmp short`, `jcc short`: 2 bytes) reach −128..=127 from
    /// the *end* of the instruction; layout measures from its start, which
    /// gives −126..=129. ±126 stays inside that.
    fn pcrel_range_for_size(mnemonic: Self::Mnemonic, size: u64) -> Option<i64> {
        if !is_branch_mnemonic(mnemonic.0) {
            return None;
        }
        Some(if size == REL8_SIZE {
            REL8_HALF_RANGE
        } else {
            REL32_HALF_RANGE
        })
    }

    fn long_form_size(mnemonic: Self::Mnemonic, size: u64) -> Option<u64> {
        branch_rel32_size(mnemonic.0).filter(|&long| size < long)
    }

    fn encode_sized(
        mnemonic: Self::Mnemonic,
        operands: &[Self::Operand],
        address: u64,
        size: u64,
    ) -> Result<IsaEncodeOutput, Self::EncodeError> {
        // Only a branch with a symbolic target has a size-selected form; a
        // synthesized instruction (which may also be 2 bytes, e.g. `neg ecx`)
        // carries its own encoding.
        let branch_target = operands.iter().find_map(|o| match o {
            X86Operand::Branch(a) => Some(*a),
            X86Operand::Synthesized(_) => None,
        });
        let Some(target) = branch_target.filter(|_| size == REL8_SIZE) else {
            return Self::encode(mnemonic, operands, address);
        };
        let code = rel8_code(mnemonic.0).ok_or_else(|| {
            EncodeError::Iced(format!("x86 encode: {mnemonic:?} has no rel8 form"))
        })?;
        let instr =
            Instruction::with_branch(code, target).map_err(|e| EncodeError::Iced(e.to_string()))?;
        let bytes = encode_instruction(&instr, address, Bitness::Bits64)?;
        if bytes.len() as u64 != REL8_SIZE {
            return Err(EncodeError::Iced(format!(
                "x86 encode: {mnemonic:?} to {target:#x} doesn't fit rel8 at {address:#x}"
            )));
        }
        Ok(IsaEncodeOutput { bytes })
    }

    fn invert_conditional_branch(_mnemonic: Self::Mnemonic) -> Option<Self::Mnemonic> {
        // Unused: rel32 forms never go out of range, so the layout pass never
        // widens. TODO(x86): map Je<->Jne etc. if a widening path is ever added.
        None
    }

    fn widened_conditional_size() -> u64 {
        // Inert (no widening). A `jcc rel32; ` is self-sized.
        0
    }

    fn widened_conditional_range() -> i64 {
        REL32_HALF_RANGE
    }

    fn encode(
        mnemonic: Self::Mnemonic,
        operands: &[Self::Operand],
        address: u64,
    ) -> Result<IsaEncodeOutput, Self::EncodeError> {
        // A synthesized instruction carries its full encoding.
        if let Some(instr) = operands.iter().find_map(|o| match o {
            X86Operand::Synthesized(instr) => Some(&instr.0),
            X86Operand::Branch(_) => None,
        }) {
            let bytes = encode_instruction(instr, address, Bitness::Bits64)?;
            return Ok(IsaEncodeOutput { bytes });
        }
        // Otherwise a near branch/call in rel32 form (layout picks rel8 through
        // `encode_sized`). Unmodified instructions are copied verbatim via
        // `decode`, so this only needs the ones the rewrite synthesizes.
        let target = operands.iter().find_map(|o| match o {
            X86Operand::Branch(a) => Some(*a),
            X86Operand::Synthesized(_) => None,
        });
        if let Some(target) = target {
            let code = rel32_code(mnemonic.0).ok_or_else(|| {
                EncodeError::Iced(format!(
                    "x86 encode: branch mnemonic {mnemonic:?} not yet mapped"
                ))
            })?;
            let instr = Instruction::with_branch(code, target)
                .map_err(|e| EncodeError::Iced(e.to_string()))?;
            let bytes = encode_instruction(&instr, address, Bitness::Bits64)?;
            return Ok(IsaEncodeOutput { bytes });
        }
        // TODO(x86): general re-encode from a full operand model.
        Err(EncodeError::Iced(format!(
            "x86 encode: {mnemonic:?} with non-branch operands not yet supported"
        )))
    }

    fn encode_widened_conditional(
        _mnemonic: Self::Mnemonic,
        _operands_template: &[Self::Operand],
        _here: u64,
        _far_target: u64,
    ) -> Result<IsaEncodeOutput, Self::EncodeError> {
        // Unreachable with the rel32-only policy (nothing widens).
        Err(EncodeError::Iced(
            "x86 conditional widening is unused".into(),
        ))
    }

    fn relocation_kind_for(mnemonic: Self::Mnemonic, kind: PcRelKind) -> Option<RelocationKind> {
        match kind {
            PcRelKind::Branch => match mnemonic.0 {
                Mnemonic::Call => Some(RelocationKind::X86Plt32),
                m if is_branch_mnemonic(m) => Some(RelocationKind::X86Pc32),
                _ => None,
            },
            // x86 has no page-relative operand.
            PcRelKind::Page | PcRelKind::Data => None,
        }
    }

    fn is_pc_relative_relocation(kind: RelocationKind) -> bool {
        matches!(
            kind,
            RelocationKind::X86Pc32 | RelocationKind::X86Plt32 | RelocationKind::X86GotPcRel
        )
    }

    fn is_lift_relevant_relocation(kind: RelocationKind) -> bool {
        Self::is_pc_relative_relocation(kind)
    }

    // fuse_macros / emit_macro / macro_source_size: defaults. instruction_source_size
    // defaults to 4 — wrong for synthesized x86 ops; callers must set RewriteInstruction
    // .source_size explicitly (or this is overridden) once the mutation layer lands.
}

impl RewriteBackend for X86Isa {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_reports_variable_length() {
        // ret (1 byte) and jmp rel32 (5 bytes).
        let ret = X86Isa::decode(0x1000, &[0xc3]).unwrap();
        assert_eq!(X86Isa::decoded_size(&ret), 1);
        assert_eq!(X86Isa::decoded_mnemonic(&ret), X86Mnemonic(Mnemonic::Ret));

        let jmp = X86Isa::decode(0x1000, &[0xe9, 0x00, 0x00, 0x00, 0x00]).unwrap();
        assert_eq!(X86Isa::decoded_size(&jmp), 5);
        assert_eq!(X86Isa::decoded_mnemonic(&jmp), X86Mnemonic(Mnemonic::Jmp));
    }

    /// Indirect calls and jumps have no branch target to retarget, so they
    /// are copied verbatim and must report their true decoded length — not
    /// the 5-byte `rel32` size reserved for direct branches. Reported bug:
    /// `call qword [r15+0x88]` (7 bytes) was sized as 5, and a consumer
    /// slicing by that size dropped the top of the disp32.
    #[test]
    fn indirect_call_and_jmp_report_their_decoded_length() {
        let cases: &[(&[u8], u64, &str)] = &[
            (
                &[0x41, 0xff, 0x97, 0x88, 0x00, 0x00, 0x00],
                7,
                "call qword [r15+0x88]",
            ),
            (
                &[0xff, 0x15, 0x00, 0x00, 0x00, 0x00],
                6,
                "call qword [rip+0]",
            ),
            (&[0xff, 0xd0], 2, "call rax"),
            (&[0x41, 0xff, 0xd3], 3, "call r11"),
            (
                &[0xff, 0x25, 0x00, 0x00, 0x00, 0x00],
                6,
                "jmp qword [rip+0]",
            ),
            (&[0xff, 0xe0], 2, "jmp rax"),
            (&[0x41, 0xff, 0x24, 0xc4], 4, "jmp qword [r12+rax*8]"),
        ];
        for (bytes, size, what) in cases {
            let insn = X86Isa::decode(0x1000, bytes).unwrap();
            assert_eq!(insn.size_bytes(), *size, "{what}: decoder length");
            assert!(
                X86Isa::decoded_operands(&insn).is_empty(),
                "{what}: no branch operand"
            );
            assert_eq!(X86Isa::decoded_size(&insn), *size, "{what}: source size");
            assert_eq!(
                X86Isa::decoded_layout_size(&insn),
                *size,
                "{what}: layout size"
            );
        }
    }

    /// Direct near branches start at their source size and relax to rel32
    /// only when out of reach: rel8 forms reach ±126 (layout terms) and
    /// grow to 5 (`jmp`) or 6 (`jcc`) bytes; rel32 forms can't grow.
    #[test]
    fn direct_branches_start_at_source_size_and_relax_to_rel32() {
        // (bytes, source size, relaxes to, reach, description)
        type Case = (&'static [u8], u64, Option<u64>, i64, &'static str);
        let cases: &[Case] = &[
            (
                &[0xe8, 0x00, 0x00, 0x00, 0x00],
                5,
                None,
                REL32_HALF_RANGE,
                "call rel32",
            ),
            (
                &[0xe9, 0x00, 0x00, 0x00, 0x00],
                5,
                None,
                REL32_HALF_RANGE,
                "jmp rel32",
            ),
            (&[0xeb, 0x00], 2, Some(5), REL8_HALF_RANGE, "jmp rel8"),
            (&[0x74, 0x00], 2, Some(6), REL8_HALF_RANGE, "je rel8"),
            (
                &[0x0f, 0x84, 0x00, 0x00, 0x00, 0x00],
                6,
                None,
                REL32_HALF_RANGE,
                "je rel32",
            ),
        ];
        for (bytes, size, long, range, what) in cases {
            let insn = X86Isa::decode(0x1000, bytes).unwrap();
            let m = X86Isa::decoded_mnemonic(&insn);
            assert_eq!(X86Isa::decoded_size(&insn), *size, "{what}: source size");
            assert_eq!(
                X86Isa::decoded_layout_size(&insn),
                *size,
                "{what}: starts at source size"
            );
            assert_eq!(
                X86Isa::long_form_size(m, *size),
                *long,
                "{what}: relaxes to"
            );
            assert_eq!(
                X86Isa::pcrel_range_for_size(m, *size),
                Some(*range),
                "{what}: reach"
            );
        }
        assert_eq!(
            X86Isa::pcrel_range_for_size(X86Mnemonic(Mnemonic::Mov), 3),
            None
        );
    }

    /// A 2-byte synthesized instruction is not a rel8 branch.
    #[test]
    fn encode_sized_leaves_two_byte_synthesized_instructions_alone() {
        let neg = Instruction::with1(Code::Neg_rm32, iced_x86::Register::ECX).unwrap();
        let out = X86Isa::encode_sized(
            X86Mnemonic(Mnemonic::Neg),
            &[X86Operand::Synthesized(
                super::super::SynthesizedInstruction(neg),
            )],
            0x1000,
            2,
        )
        .unwrap();
        assert_eq!(out.bytes, vec![0xf7, 0xd9]);
    }

    #[test]
    fn encode_sized_selects_rel8_or_rel32() {
        let short = X86Isa::encode_sized(
            X86Mnemonic(Mnemonic::Je),
            &[X86Operand::Branch(0x1010)],
            0x1000,
            2,
        )
        .unwrap();
        assert_eq!(short.bytes, vec![0x74, 0x0e]);
        let long = X86Isa::encode_sized(
            X86Mnemonic(Mnemonic::Je),
            &[X86Operand::Branch(0x1010)],
            0x1000,
            6,
        )
        .unwrap();
        assert_eq!(long.bytes.len(), 6);
        assert!(
            X86Isa::encode_sized(
                X86Mnemonic(Mnemonic::Je),
                &[X86Operand::Branch(0x2000)],
                0x1000,
                2
            )
            .is_err(),
            "out of rel8 reach"
        );
        assert!(
            X86Isa::encode_sized(
                X86Mnemonic(Mnemonic::Call),
                &[X86Operand::Branch(0x1010)],
                0x1000,
                2
            )
            .is_err(),
            "no rel8 call"
        );
    }

    /// The report's repro, end to end: lift the indirect call (between two
    /// other instructions) into a plan and check every op's size, and that
    /// the ops tile the source bytes exactly.
    #[test]
    fn lifted_plan_ops_tile_source_with_indirect_call() {
        use crate::isa::x86::{disassemble_bytes, Bitness};
        use crate::mc::build_cfg;
        use crate::rewrite::plan::RewritePlan;

        // push rbp ; call qword [r15+0x88] ; pop rbp ; ret
        let bytes = [0x55, 0x41, 0xff, 0x97, 0x88, 0x00, 0x00, 0x00, 0x5d, 0xc3];
        let insns = disassemble_bytes(0x4000, &bytes, Bitness::Bits64).unwrap();
        let cfg = build_cfg(&insns);
        let plan = RewritePlan::<X86Isa>::lift(&cfg, &insns, None);
        let sizes: Vec<u64> = plan
            .blocks
            .iter()
            .flat_map(|b| b.ops.iter().map(|op| op.source_byte_size()))
            .collect();
        assert_eq!(sizes, vec![1, 7, 1, 1]);
        assert_eq!(sizes.iter().sum::<u64>(), bytes.len() as u64);
    }

    #[test]
    fn encode_jmp_rel32() {
        // jmp 0x1000 placed at 0x10 -> E9 + (0x1000 - (0x10 + 5)).
        let out = X86Isa::encode(
            X86Mnemonic(Mnemonic::Jmp),
            &[X86Operand::Branch(0x1000)],
            0x10,
        )
        .unwrap();
        assert_eq!(out.bytes.len(), 5);
        assert_eq!(out.bytes[0], 0xE9);
        let disp = i32::from_le_bytes(out.bytes[1..5].try_into().unwrap());
        assert_eq!(disp as i64, 0x1000 - (0x10 + 5));
    }

    #[test]
    fn pcrel_branch_round_trips() {
        let op = X86Isa::make_pcrel_operand(PcRelKind::Branch, 0x4321).expect("branch operand");
        assert_eq!(X86Isa::pcrel_kind(&op), Some((PcRelKind::Branch, 0x4321)));
        assert_eq!(
            X86Isa::substitute_pcrel(&op, 0x9999),
            X86Operand::Branch(0x9999)
        );
    }

    #[test]
    fn pcrel_page_is_structured_error_not_silent_branch_or_panic() {
        assert_eq!(
            X86Isa::make_pcrel_operand(PcRelKind::Page, 0x4321),
            Err(PcRelOperandError::UnsupportedKind(PcRelKind::Page))
        );
    }
    #[test]
    fn widened_pcrel_data_is_structured_error_not_panic() {
        let err =
            X86Isa::encode_widened_pcrel_data(X86Mnemonic(Mnemonic::Nop), &[], 0x1000, 0x2000)
                .expect_err("x86 has no widenable PC-relative data form");
        assert!(matches!(
            err,
            crate::isa::WidenedPcRelDataError::UnsupportedForm
        ));
    }
}
