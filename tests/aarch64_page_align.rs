//! Cross-compiles with clang/lld when available and executes on native AArch64.

use mcforge::container::{Architecture, Container, ProgramHeader};
use mcforge::rewrite::{aarch64, BinaryEditor};
use std::path::{Path, PathBuf};
use std::process::Command;

const EXPECTED_RC: i32 = 36;
const SOURCE: &str = r#"
.text
.globl _start
.type _start,%function
_start:
    mov x0, #36
    mov x8, #93
    svc #0
.size _start, .-_start
"#;

fn have(tool: &str) -> bool {
    Command::new("which")
        .arg(tool)
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

fn loads(container: &Container) -> Vec<ProgramHeader> {
    container
        .elf_image
        .as_ref()
        .expect("ELF image")
        .program_headers
        .iter()
        .filter(|header| header.p_type == 1)
        .copied()
        .collect()
}

fn expect_native_exit(path: &Path) {
    if cfg!(target_arch = "aarch64") {
        let status = Command::new(path)
            .status()
            .unwrap_or_else(|error| panic!("run {}: {error}", path.display()));
        assert_eq!(status.code(), Some(EXPECTED_RC), "{}", path.display());
    }
}

fn build_fixture(page_align: u64) -> PathBuf {
    let stem = format!("mcforge-aarch64-page-{}-{page_align:x}", std::process::id());
    let assembly = std::env::temp_dir().join(format!("{stem}.s"));
    let output = std::env::temp_dir().join(stem);
    std::fs::write(&assembly, SOURCE).expect("write AArch64 assembly");
    let status = Command::new("clang")
        .args([
            "--target=aarch64-linux-gnu",
            "-nostdlib",
            "-static",
            "-fuse-ld=lld",
            "-Wl,--build-id=none",
        ])
        .arg(format!("-Wl,-z,max-page-size={page_align}"))
        .arg("-o")
        .arg(&output)
        .arg(&assembly)
        .status()
        .expect("run clang");
    assert!(status.success(), "AArch64 fixture build failed");
    output
}

#[test]
fn aarch64_append_preserves_page_alignment_and_executes() {
    if !have("clang") || !have("ld.lld") {
        eprintln!("AArch64 page-alignment test: missing clang/ld.lld — skipping");
        return;
    }

    for page_align in [0x1000, 0x4000, 0x10000] {
        let path = build_fixture(page_align);
        expect_native_exit(&path);
        let input = std::fs::read(&path).expect("read AArch64 fixture");
        let original = Container::from_bytes(&input).expect("parse AArch64 fixture");
        assert_eq!(original.architecture, Architecture::Aarch64);
        let original_loads = loads(&original);
        assert!(original_loads
            .iter()
            .all(|header| header.p_align == page_align));

        let mut editor = BinaryEditor::new(&original).expect("editor");
        let body = aarch64::words(&[0xd65f03c0]).expect("decode ret"); // ret
        editor
            .binary
            .add_function("append_ret", body)
            .expect("append AArch64 function");
        let written = editor.commit_to_bytes().expect("commit AArch64 append");
        let output = Container::from_bytes(&written).expect("reparse AArch64 append");
        let output_loads = loads(&output);
        for header in &output_loads {
            assert_eq!(header.p_align, page_align);
            assert_eq!(
                header.p_vaddr % page_align,
                header.p_offset % page_align,
                "PT_LOAD VA/file congruence at {header:?}"
            );
        }

        assert!(output_loads.len() > original_loads.len());
        let appended = &output_loads[original_loads.len()..];
        assert_eq!(appended.len(), 1, "one appended R-X PT_LOAD");
        assert_eq!(appended[0].p_flags, 4 | 1);
        assert_eq!(appended[0].p_vaddr % page_align, 0);
        assert_eq!(appended[0].p_offset % page_align, 0);
        assert!(appended[0].p_filesz <= 0x1000, "no extra padding page");
        assert_eq!(
            written.len() as u64,
            appended[0].p_offset + appended[0].p_filesz,
            "output ends at the exact appended/PHT extent"
        );

        // Overwriting the clang output preserves its executable mode.
        std::fs::write(&path, &written).expect("write rewritten AArch64 fixture");
        expect_native_exit(&path);
    }
}
