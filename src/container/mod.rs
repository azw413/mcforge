//! Binary containers: ELF, Mach-O and PE/COFF, read and written.
//!
//! This is the bottom of the stack. [`Container::from_bytes`] turns a file
//! into a format-neutral model — [`Section`]s, [`Symbol`]s,
//! [`Relocation`]s, and [`Function`]s derived from symbols or DWARF — that
//! the analysis and rewrite layers consume. [`Container::to_bytes`] writes
//! it back: relocatable objects through the `object` crate's builder,
//! linked images (shared objects and executables) through
//! layout-preserving format writers.
//!
//! Linked images also carry a format "image" ([`ElfImage`], [`MachOImage`],
//! [`PeImage`]) with the structures the neutral model leaves out: program
//! headers and `.dynamic`, load commands and chained fixups, PE headers,
//! imports, base relocations and the exception table. The public
//! submodules expose parsers and builders for several of them, plus
//! read-only Objective-C and Swift metadata readers for Mach-O.
//!
//! ## Example
//!
//! ```no_run
//! use mcforge::container::Container;
//! use mcforge::isa::aarch64;
//!
//! let bytes = std::fs::read("hello.o")?;
//! let container = Container::from_bytes(&bytes)?;
//!
//! for section in container.text_sections() {
//!     let (base, code) = section.for_disassembly().unwrap();
//!     let instructions = aarch64::disassemble_bytes(base, code)
//!         .map_err(|e| format!("{e:?}"))?;
//!     let cfg = mcforge::mc::build_cfg(&instructions);
//!     println!("{}: {} blocks", section.name, cfg.blocks.len());
//! }
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

pub(crate) mod appended_names;
mod dwarf;
// Writer-level byte helpers, public only so the integration tests and
// examples can exercise them directly. Not part of the stable API.
pub(crate) mod chained_fixups;
#[doc(hidden)]
pub mod dynamic_relocs;
#[doc(hidden)]
pub mod dynsym_extension;
pub(crate) mod elf_dynamic;
mod elf_image;
pub(crate) mod elf_writer;
pub(crate) mod gnu_hash;
pub(crate) mod macho_dyld_info;
pub(crate) mod macho_export_trie;
mod macho_image;
pub(crate) mod macho_objc;
pub(crate) mod macho_swift;
pub(crate) mod macho_symtab;
pub(crate) mod macho_unwind;
pub(crate) mod macho_writer;
pub(crate) mod pe_image;
#[doc(hidden)]
pub mod pe_writer;
mod reader;
mod types;
mod writer;

pub use appended_names::AppendedSectionNames;
pub use chained_fixups::{
    ChainedFixups, ChainedFixupsError, ChainedImport, Fixup, FixupTarget, PointerFormat,
    ResolvedTarget, SegmentFixups, SerializedChainedFixups,
};
pub use elf_image::{
    DynamicEntry, ElfDynamicRange, ElfDynamicRangeKind, ElfDynamicRelocationTable, ElfImage,
    ProgramHeader, RawNoteSection, RawSectionBytes, RecoveredDynamicRelocation, SectionLayout,
};
pub use macho_image::{
    MachOBuildVersion, MachODysymtab, MachOFreeRegion, MachOImage, MachOLayout, MachOLinkeditData,
    MachOSection, MachOSegment, MachOStubEntry, MachOSymtab,
};
pub use macho_objc::{
    build_chained_fixup_map, read_objc_metadata, ChainedFixupMap, ChainedFixupTarget, ObjCCategory,
    ObjCClass, ObjCImageInfo, ObjCIvar, ObjCMetadata, ObjCMethod, ObjCProperty, ObjCProtocol,
    ObjCReadError,
};
pub use macho_swift::{
    read_swift_metadata, SwiftConformance, SwiftField, SwiftMetadata, SwiftProtocol,
    SwiftReadError, SwiftRef, SwiftType, SwiftTypeKind, SwiftVTableEntry,
};
pub use pe_image::{
    PeBaseReloc, PeExport, PeHeaders, PeImage, PeImport, PeRuntimeFunction, PeSectionFile,
    PeSectionHeader, PeUnwindInfo, PE_MACHINE_AMD64,
};
pub use types::{
    Architecture, BinaryFormat, Container, ContainerError, ContainerKind, DwarfFunction, DwarfInfo,
    FileFlags, Function, FunctionProvenance, Relocation, RelocationId, RelocationKind, Section,
    SectionFlags, SectionId, SectionKind, Symbol, SymbolBinding, SymbolExtraFlags, SymbolId,
    SymbolKind,
};
pub use writer::ContainerWriteError;

impl Container {
    /// Parse a Mach-O or ELF byte slice. The format is auto-detected from
    /// the file header.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, ContainerError> {
        reader::parse(bytes)
    }

    /// Serialize back to a Mach-O or ELF byte stream.
    ///
    /// Round-trip is "compatible," not byte-identical: the writer
    /// reconstructs sections, symbols, and relocations through
    /// `object::write` but does not preserve every header detail of the
    /// source file. Use this together with [`Self::with_section_bytes`] to
    /// land rewriter output back into a valid object file.
    ///
    /// Dispatch by [`ContainerKind`]:
    /// - [`ContainerKind::Relocatable`] → ET_REL / MH_OBJECT writer
    ///   (the `object::write::Object` path; supports both ELF and
    ///   Mach-O).
    /// - [`ContainerKind::SharedObject`] / [`ContainerKind::Executable`]
    ///   on ELF, Mach-O, or PE → the linked-image writer, reproducing the
    ///   input's layout from the attached format capture.
    /// - Anything else → [`ContainerWriteError::UnsupportedKind`].
    pub fn to_bytes(&self) -> Result<Vec<u8>, ContainerWriteError> {
        match (self.format, self.kind) {
            (_, ContainerKind::Relocatable) => writer::write(self),
            (BinaryFormat::Elf, ContainerKind::SharedObject | ContainerKind::Executable) => {
                elf_writer::write(self)
            }
            (BinaryFormat::Macho, ContainerKind::SharedObject | ContainerKind::Executable) => {
                macho_writer::write(self)
            }
            (BinaryFormat::Pe, ContainerKind::SharedObject | ContainerKind::Executable) => {
                pe_writer::write(self)
            }
            _ => Err(ContainerWriteError::UnsupportedKind { kind: self.kind }),
        }
    }

    /// Return a clone of this container with one section's bytes
    /// replaced. The section's `size` is updated to match the new length.
    /// Other sections are untouched (no shifting), so this is suitable
    /// for in-place rewriter output where the new bytes are the same
    /// length as the original — or for cases where the caller has
    /// already laid the new content out within the original extent.
    pub fn with_section_bytes(&self, section: SectionId, new_bytes: Vec<u8>) -> Self {
        let mut out = self.clone();
        let target = &mut out.sections[section.0];
        target.size = new_bytes.len() as u64;
        target.bytes = new_bytes;
        out
    }
}
