//! Read, analyse and **rewrite compiled binaries**.
//!
//! `mcforge` takes an unmodified shared library or executable, lets you
//! change its code and data or graft new code onto it, and writes back a
//! file the platform's loader still accepts. It covers three binary formats
//! (ELF, Mach-O, PE/COFF) and three instruction sets (AArch64, ARMv7 ARM +
//! Thumb, x86 / x86-64).
//!
//! # Layers
//!
//! The crate has four modules in a directed dependency graph. [`container`]
//! and [`mc`] are independent lower layers; [`isa`] depends on both, and
//! [`rewrite`] depends on all three. `mc` owns architecture-neutral traits and
//! analysis algorithms; ISA backends implement those traits. Typed symbolic
//! machine-instruction IR lives in [`isa::ir`] and is re-exported from
//! [`rewrite`] (as [`rewrite::RewriteInstruction`], [`rewrite::RewriteOp`],
//! ...) for rewriting.
//!
//! | Module | What it does |
//! |---|---|
//! | [`rewrite`] | Layout, emit, and the high-level [`rewrite::BinaryEditor`] |
//! | [`isa`] | Per-architecture decode/encode, symbolic machine IR, and opcode tables ([`isa::aarch64`], [`isa::armv7`], [`isa::x86`]) |
//! | [`mc`] | Architecture-neutral decoded-instruction views, basic blocks, and the control-flow graph |
//! | [`container`] | Format-neutral binaries ([`container::Container`]) and the format writers |
//!
//! Most users start from [`container::Container::from_bytes`] and
//! [`rewrite::BinaryEditor`].
//!
//! # Decoding
//!
//! ```
//! use mcforge::isa::aarch64::{self, DecodedOperand};
//!
//! // `bl #0x40`, at address 0x1000.
//! let insn = aarch64::decode_instruction(0x1000, 0x9400_0010)?;
//! assert_eq!(insn.format_mnemonic(), "bl");
//! assert!(matches!(insn.operands[0], DecodedOperand::BranchTarget(0x1040)));
//! # Ok::<(), aarch64::DecodeError>(())
//! ```
//!
//! x86 decoding uses `iced-x86` internally, but clients never need to depend
//! on it. [`mc::DecodedInstructionView`] projects the mnemonic, exact input
//! bytes, immediates, explicit register operands, and rendering through
//! mcforge-owned types, the same way on every architecture:
//!
//! ```
//! use mcforge::isa::x86::{disassemble_bytes, Bitness};
//! use mcforge::mc::{DecodedInstructionView, RenderDialect, RenderOptions};
//!
//! // mov eax, 0x12345678
//! let insns = disassemble_bytes(0x1000, &[0xb8, 0x78, 0x56, 0x34, 0x12], Bitness::Bits64)?;
//! let insn = &insns[0];
//! assert_eq!(insn.mnemonic(), "mov");
//! assert_eq!(DecodedInstructionView::encoded_bytes(insn).as_slice(), &[0xb8, 0x78, 0x56, 0x34, 0x12]);
//! assert_eq!(DecodedInstructionView::first_immediate(insn).unwrap().value, 0x12345678);
//! assert!(DecodedInstructionView::explicit_register_uses(insn).iter().any(|use_| use_.register.name == "eax"));
//! assert!(DecodedInstructionView::render(insn, RenderOptions { dialect: RenderDialect::Intel }).unwrap().starts_with("mov eax"));
//! # Ok::<(), mcforge::isa::x86::DisassembleError>(())
//! ```
//!
//! Code that genuinely needs iced's own model can opt in through the unstable
//! [`isa::x86::iced`] module; building x86 code needs no iced types either
//! (see [`rewrite::x86`]).
//!
//! # Inspecting a binary
//!
//! ```no_run
//! use mcforge::container::Container;
//!
//! let bytes = std::fs::read("libgreet.so")?;
//! let container = Container::from_bytes(&bytes)?;
//! println!("{:?} {:?} {:?}", container.format, container.architecture, container.kind);
//! for function in container.functions() {
//!     println!("{:#x} {} ({} bytes)", function.address, function.name, function.size);
//! }
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! # Moving a function (x86-64)
//!
//! [`rewrite::BinaryEditor::relocate_function`] moves a whole function into
//! new code appended to the binary and patches a jump over its old entry,
//! so every caller reaches the copy. On PE it keeps base relocations,
//! exception-table entries and switch jump tables correct, and can wipe the
//! original body.
//!
//! ```no_run
//! use mcforge::container::Container;
//! use mcforge::rewrite::{BinaryEditor, RelocateOptions};
//!
//! let bytes = std::fs::read("libgreet.dll")?;
//! let container = Container::from_bytes(&bytes)?;
//! let entry = container.export_address("greet_double").expect("exported");
//!
//! let mut editor = BinaryEditor::new(&container)?;
//! editor.relocate_function(entry, RelocateOptions::default().scrub_original(true))?;
//! std::fs::write("libgreet.moved.dll", editor.commit_to_bytes()?)?;
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! # Adding a function that calls an import (PE x64)
//!
//! [`rewrite::BinaryState::add_x86_function`] builds a function in a
//! standard frame with generated unwind information; bodies are made of
//! instructions built with the [`rewrite::x86`] helpers.
//!
//! ```no_run
//! use mcforge::container::Container;
//! use mcforge::rewrite::x86::{call_through, lea_rip, Gpr};
//! use mcforge::rewrite::RewriteOp;
//! use mcforge::rewrite::BinaryEditor;
//!
//! let bytes = std::fs::read("libgreet.dll")?;
//! let container = Container::from_bytes(&bytes)?;
//! let mut editor = BinaryEditor::new(&container)?;
//!
//! // strlen("hello"), through strlen's import-table slot.
//! let strlen = editor.binary.pe_import_slot("strlen")?;
//! let text = editor.binary.add_data("text", b"hello\0", 1)?;
//! let text = editor.binary.symbol_address(text);
//! let body = vec![
//!     RewriteOp::Instruction(lea_rip(Gpr::Rcx, text)?),
//!     RewriteOp::Instruction(call_through(strlen)?),
//! ];
//! let hook = editor.binary.add_x86_function("hook", 0, body)?;
//! # let _ = hook;
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! # Editing AArch64 code in place
//!
//! ```no_run
//! use mcforge::container::Container;
//! use mcforge::rewrite::{aarch64, BinaryEditor};
//!
//! let bytes = std::fs::read("libgreet.so")?;
//! let container = Container::from_bytes(&bytes)?;
//! let mut editor = BinaryEditor::for_section(&container, ".text")?;
//!
//! let entry = editor.binary.function_address("greet_double")?;
//! let text: &mut aarch64::LiftedTextSection = editor.text_mut()?;
//! // Replace the instruction at the function's entry with `ret`.
//! text.replace_instruction_at(entry, aarch64::RewriteInstruction::from_word(0xd65f03c0)?)?;
//! std::fs::write("libgreet.edited.so", editor.commit_to_bytes()?)?;
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! # Output
//!
//! - Names of appended segments and sections are random per edit
//!   ([`container::AppendedSectionNames`]), so rewritten binaries don't all
//!   carry the same marker; set them explicitly for reproducible output.
//! - Mach-O output is re-signed ad hoc (`codesign -s -`);
//!   [`rewrite::BinaryEditor::commit_to_bytes_unsigned`] skips that.
//! - PE output has its Authenticode signature stripped (it's invalid after
//!   any edit) and its checksum recomputed. Re-sign it yourself.
//!
//! # Licence
//!
//! Dual-licensed under GPL-3.0 or a commercial licence; see the repository.

#![warn(missing_docs)]
#![warn(rustdoc::broken_intra_doc_links)]

pub mod container;
pub mod isa;
pub mod mc;
pub mod rewrite;

#[cfg(test)]
mod tests;
