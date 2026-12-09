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
//! The crate has four layers; each depends only on those below it.
//!
//! | Module | What it does |
//! |---|---|
//! | [`rewrite`] | Symbolic rewrite IR, layout, emit, and the high-level [`rewrite::BinaryEditor`] |
//! | [`mc`] | Architecture-neutral control flow: basic blocks and the control-flow graph |
//! | [`isa`] | Per-architecture decode, encode and opcode tables ([`isa::aarch64`], [`isa::armv7`], [`isa::x86`]) |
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
//! x86 decoding is backed by [`iced-x86`](https://crates.io/crates/iced-x86):
//!
//! ```
//! use mcforge::isa::x86::{disassemble_bytes, Bitness};
//!
//! // push rbp ; mov rbp, rsp ; ret
//! let insns = disassemble_bytes(0x1000, &[0x55, 0x48, 0x89, 0xe5, 0xc3], Bitness::Bits64)?;
//! let sizes: Vec<u64> = insns.iter().map(|i| i.size_bytes()).collect();
//! assert_eq!(sizes, [1, 3, 1]);
//! # Ok::<(), mcforge::isa::x86::DisassembleError>(())
//! ```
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
//! let entry = container
//!     .pe_image
//!     .as_ref()
//!     .and_then(|image| image.exports.iter().find(|e| e.name.as_deref() == Some("greet_double")))
//!     .map(|export| export.address)
//!     .expect("exported");
//!
//! let mut editor = BinaryEditor::new(&container)?;
//! editor.relocate_function(entry, RelocateOptions { scrub_original: true })?;
//! std::fs::write("libgreet.moved.dll", editor.commit_to_bytes()?)?;
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! # Adding a function that calls an import (PE x64)
//!
//! [`rewrite::BinaryState::add_x86_function`] builds a function in a
//! standard frame with generated unwind information; bodies are made of
//! [`isa::x86::synthesized`] instructions.
//!
//! ```no_run
//! use iced_x86::Register;
//! use mcforge::container::Container;
//! use mcforge::isa::x86::{call_through, lea_rip};
//! use mcforge::rewrite::ir::RewriteOp;
//! use mcforge::rewrite::BinaryEditor;
//!
//! let bytes = std::fs::read("libgreet.dll")?;
//! let container = Container::from_bytes(&bytes)?;
//! let mut editor = BinaryEditor::new(&container)?;
//!
//! // strlen("hello"), through strlen's import-table slot.
//! let strlen = editor.binary.pe_import_slot("strlen").expect("imported");
//! let text = editor.binary.add_data("text", b"hello\0", 1)?;
//! let text = editor.binary.symbol_address(text);
//! let body = vec![
//!     RewriteOp::Instruction(lea_rip(Register::RCX, text)?),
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
//! use mcforge::isa::aarch64::Aarch64Mnemonic;
//! use mcforge::rewrite::{aarch64::RewriteInstruction, BinaryEditor};
//!
//! let bytes = std::fs::read("libgreet.so")?;
//! let container = Container::from_bytes(&bytes)?;
//! let mut editor = BinaryEditor::for_section(&container, ".text")?;
//!
//! let entry = editor.binary.function_address("greet_double").expect("defined");
//! let text = editor.text.as_mut().unwrap().aarch64_mut().unwrap();
//! // Replace the instruction at the function's entry with `ret`.
//! text.replace_instruction_at(entry, RewriteInstruction {
//!     mnemonic: Aarch64Mnemonic::Ret,
//!     operands: vec![],
//!     original_address: Some(entry),
//!     source_size: None,
//!     layout_size: None,
//! })?;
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
