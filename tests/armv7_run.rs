//! End-to-end ARMv7 function relocation validation via qemu-user.
//!
//! Skips cleanly if clang/lld or qemu-arm are unavailable. The fixtures are
//! statically linked freestanding executables, so no ARM32 sysroot is needed.

use std::path::{Path, PathBuf};
use std::process::Command;

use mcforge::container::Container;
use mcforge::isa::armv7::arm::{ArmIsa, ArmMnemonicGenerated};
use mcforge::isa::armv7::operand::DecodedOperand;
use mcforge::isa::armv7::{
    disassemble_function_at, FunctionDisassembly, ThumbIsa, ThumbMnemonicGenerated,
};
use mcforge::isa::Isa;
use mcforge::mc::build_cfg;
use mcforge::rewrite::{BinaryEditor, RewritePlan};

const EXPECTED_RC: i32 = 36;

const THUMB_SRC: &str = r#"
.syntax unified
.thumb
.text
.globl _start
.type _start,%function
_start:
    movs r0, #7
    bl addmul
    movs r7, #1
    svc #0
.size _start, .-_start

.globl addmul
.type addmul,%function
addmul:
    adds r0, r0, #5
    movs r1, #3
    muls r0, r1, r0
    bx lr
.size addmul, .-addmul
"#;

const ARM_SRC: &str = r#"
.syntax unified
.arm
.text
.globl _start
.type _start,%function
_start:
    mov r0, #7
    bl addmul
    mov r7, #1
    svc #0
.size _start, .-_start

.globl addmul
.type addmul,%function
addmul:
    add r0, r0, #5
    mov r1, #3
    mul r0, r1, r0
    bx lr
.size addmul, .-addmul
"#;

fn have(tool: &str) -> bool {
    Command::new("which")
        .arg(tool)
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

fn build_fixture(tag: &str, source: &str) -> Option<PathBuf> {
    if !have("clang") || !have("ld.lld") || !have("qemu-arm") {
        return None;
    }
    let output = std::env::temp_dir().join(format!("mcforge-armv7-{tag}-{}", std::process::id()));
    let assembly = output.with_extension("s");
    std::fs::write(&assembly, source).ok()?;
    let status = Command::new("clang")
        .args([
            "--target=armv7-linux-gnueabihf",
            "-nostdlib",
            "-static",
            "-fuse-ld=lld",
            "-Wl,--build-id=none",
            "-o",
        ])
        .arg(&output)
        .arg(&assembly)
        .status()
        .ok()?;
    status.success().then_some(output)
}

fn qemu_run(path: &Path) -> i32 {
    Command::new("qemu-arm")
        .arg(path)
        .status()
        .expect("qemu-arm run")
        .code()
        .unwrap_or(-1)
}

fn write_executable(path: &Path, bytes: &[u8]) {
    std::fs::write(path, bytes).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

fn patch_va(container: &Container, bytes: &mut [u8], address: u64, patch: &[u8]) {
    let image = container.elf_image.as_ref().expect("ELF image");
    let header = image
        .program_headers
        .iter()
        .find(|ph| {
            ph.p_type == 1
                && address >= ph.p_vaddr
                && address + patch.len() as u64 <= ph.p_vaddr + ph.p_filesz
        })
        .unwrap_or_else(|| panic!("no PT_LOAD covers patch VA {address:#x}"));
    let offset = (header.p_offset + (address - header.p_vaddr)) as usize;
    bytes[offset..offset + patch.len()].copy_from_slice(patch);
}

fn encoded_function_entry(container: &Container, name: &str) -> u64 {
    container
        .symbols
        .iter()
        .find(|symbol| symbol.name == name && symbol.size > 0)
        .unwrap_or_else(|| panic!("{name} symbol"))
        .address
}

fn unconditional_thumb_trampoline(entry: u64, target: u64) -> Vec<u8> {
    let template = vec![
        DecodedOperand::Condition(14),
        DecodedOperand::BranchTarget(entry + 8),
    ];
    <ThumbIsa as Isa>::encode_widened_conditional(
        ThumbMnemonicGenerated::B,
        &template,
        entry,
        target,
    )
    .expect("Thumb trampoline")
    .bytes
}

fn unconditional_arm_trampoline(entry: u64, target: u64) -> Vec<u8> {
    let template = vec![
        DecodedOperand::Condition(14),
        DecodedOperand::BranchTarget(entry + 8),
    ];
    <ArmIsa as Isa>::encode_widened_conditional(ArmMnemonicGenerated::B, &template, entry, target)
        .expect("ARM trampoline")
        .bytes
}

fn relocate_thumb(bytes: &[u8]) -> (u64, u64, Vec<u8>) {
    let container = Container::from_bytes(bytes).expect("parse fixture");
    let encoded_entry = encoded_function_entry(&container, "addmul");
    let entry = encoded_entry & !1;
    let disassembly = match disassemble_function_at(&container, encoded_entry) {
        Some(FunctionDisassembly::Thumb(disassembly)) => disassembly,
        other => panic!("addmul should disassemble as Thumb, got {other:?}"),
    };
    let cfg = build_cfg(&disassembly.instructions);
    let plan = RewritePlan::<ThumbIsa>::lift(&cfg, &disassembly.instructions, Some(&container));

    let mut editor = BinaryEditor::new(&container).expect("editor");
    let copy = editor
        .binary
        .add_function_from_plan::<ThumbIsa>("addmul_copy", plan)
        .expect("append Thumb copy");
    let copy_address = editor.binary.symbol_address(copy);
    let output = editor.commit_to_bytes().expect("commit");
    (entry, copy_address, output)
}

fn relocate_arm(bytes: &[u8]) -> (u64, u64, Vec<u8>) {
    let container = Container::from_bytes(bytes).expect("parse fixture");
    let encoded_entry = encoded_function_entry(&container, "addmul");
    let entry = encoded_entry & !1;
    let disassembly = match disassemble_function_at(&container, encoded_entry) {
        Some(FunctionDisassembly::Arm(disassembly)) => disassembly,
        other => panic!("addmul should disassemble as ARM, got {other:?}"),
    };
    let cfg = build_cfg(&disassembly.instructions);
    let plan = RewritePlan::<ArmIsa>::lift(&cfg, &disassembly.instructions, Some(&container));

    let mut editor = BinaryEditor::new(&container).expect("editor");
    let copy = editor
        .binary
        .add_function_from_plan::<ArmIsa>("addmul_copy", plan)
        .expect("append ARM copy");
    let copy_address = editor.binary.symbol_address(copy);
    let output = editor.commit_to_bytes().expect("commit");
    (entry, copy_address, output)
}

fn assert_relocated_fixture_runs(tag: &str, source: &str, thumb: bool) {
    let Some(original) = build_fixture(tag, source) else {
        eprintln!("armv7_run: clang/lld/qemu-arm unavailable — skipping");
        return;
    };
    assert_eq!(qemu_run(&original), EXPECTED_RC, "original fixture");

    let input = std::fs::read(&original).unwrap();
    let (entry, copy_address, mut output) = if thumb {
        relocate_thumb(&input)
    } else {
        relocate_arm(&input)
    };
    let trampoline = if thumb {
        unconditional_thumb_trampoline(entry, copy_address)
    } else {
        unconditional_arm_trampoline(entry, copy_address)
    };
    let reparsed = Container::from_bytes(&output).expect("reparse committed output");
    patch_va(&reparsed, &mut output, entry, &trampoline);

    let rewritten = original.with_extension("rewritten");
    write_executable(&rewritten, &output);
    assert_eq!(
        qemu_run(&rewritten),
        EXPECTED_RC,
        "relocated {tag} copy must reproduce the original exit status"
    );
}

#[test]
fn thumb_relocated_leaf_function_executes_correctly() {
    assert_relocated_fixture_runs("thumb", THUMB_SRC, true);
}

#[test]
fn arm_relocated_leaf_function_executes_correctly() {
    assert_relocated_fixture_runs("arm", ARM_SRC, false);
}
