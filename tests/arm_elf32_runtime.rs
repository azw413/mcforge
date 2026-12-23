//! ARMv7 ELF32 runtime smoke test.
//!
//! Mirrors the smallest useful slice of `tests/elf_runtime.rs`:
//! builds a tiny ARMv7 `hello` binary under qemu-user, records
//! its output, runs it through `BinaryEditor::commit_to_bytes`
//! with no edits, runs the rewritten binary, and asserts the
//! output is byte-identical.
//!
//! All tests are `#[ignore]` and require:
//!   1. Docker reachable (qemu-user via Docker Desktop or
//!      tonistiigi/binfmt).
//!   2. The `mcforge-armv7-runtime` image built by
//!      `tests/arm_elf32_runtime/setup.sh`.
//!
//! Run with:
//!   cargo test --test arm_elf32_runtime -- --ignored --nocapture
//!
//! Catches the "rewriter produces an ELF32 that no longer
//! loads" class of bug — the kind unit tests can't see because
//! they don't actually execute the rewritten binary.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use mcforge::container::Container;
use mcforge::isa::armv7::arm::ArmIsa;
use mcforge::isa::armv7::ThumbIsa;
use mcforge::isa::Isa;
use mcforge::rewrite::{
    BinaryEditor, InitialiserPosition, RewriteInstruction, RewriteOperand, Target,
};

fn image_tag() -> String {
    std::env::var("MCFORGE_ARMV7_RUNTIME_IMAGE")
        .unwrap_or_else(|_| "mcforge-armv7-runtime".to_string())
}

fn harness_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/arm_elf32_runtime")
}

fn require_docker() {
    let inspect = Command::new("docker")
        .args(["image", "inspect", &image_tag()])
        .output()
        .expect("docker image inspect");
    assert!(
        inspect.status.success(),
        "image `{}` not found. Build it first:\n  \
         tests/arm_elf32_runtime/setup.sh",
        image_tag(),
    );
}

fn docker_run(workdir_subpath: &str, argv: &[&str]) -> Output {
    let mount = format!("{}:/work", harness_dir().display());
    let workdir = format!("/work/{workdir_subpath}");
    let mut cmd = Command::new("docker");
    cmd.args([
        "run",
        "--rm",
        "--platform=linux/arm/v7",
        "-v",
        &mount,
        "-w",
        &workdir,
        &image_tag(),
    ])
    .args(argv);
    cmd.output().expect("docker run")
}

/// Build the hello fixture inside the runtime container.
/// Returns the host path to the resulting binary.
fn build_hello_fixture() -> PathBuf {
    let out = docker_run("fixtures", &["sh", "build.sh"]);
    assert!(
        out.status.success(),
        "fixture build failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    harness_dir().join("fixtures/hello")
}

/// Run a binary under qemu-arm via Docker. Returns stdout.
/// `bin_dir_subpath` is the workdir relative to the harness
/// dir; `binary_name` is the executable in that dir.
fn run_binary(bin_dir_subpath: &str, binary_name: &str) -> String {
    let run = docker_run(
        bin_dir_subpath,
        &["timeout", "10", &format!("./{binary_name}")],
    );
    assert!(
        run.status.success(),
        "running ./{binary_name} failed (exit {}):\nstdout:\n{}\nstderr:\n{}",
        run.status,
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr),
    );
    String::from_utf8(run.stdout).expect("stdout utf8")
}

fn ensure_scratch_dir() -> PathBuf {
    let scratch = harness_dir().join("scratch");
    std::fs::create_dir_all(&scratch).expect("create scratch dir");
    scratch
}

/// Make `path` executable. Required after `std::fs::write`
/// (which sets mode 0644) so qemu-arm can `./hello_rewritten`.
fn chmod_executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = std::fs::metadata(path)
        .expect("stat for chmod")
        .permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(path, perms).expect("chmod +x");
}

const EXPECTED_STDOUT: &str = "hello arm\n";

#[test]
#[ignore = "requires Docker with linux/arm/v7 (qemu-user) and the \
            mcforge-armv7-runtime image; run with --ignored --nocapture"]
fn hello_round_trips_through_container_and_runs() {
    // Build the fixture (or reuse a previous build), record
    // the baseline output, then read → parse → re-emit via
    // Container::to_bytes and confirm the resulting binary
    // still runs and prints the same line.
    require_docker();
    let bin_path = build_hello_fixture();
    let baseline = run_binary("fixtures", "hello");
    assert_eq!(baseline, EXPECTED_STDOUT, "baseline output unexpected");

    let bytes = std::fs::read(&bin_path).expect("read hello");
    let container = Container::from_bytes(&bytes).expect("parse hello");
    // Round-trip through the container layer with no edits.
    let written = container.to_bytes().expect("write hello");

    let scratch = ensure_scratch_dir();
    let out_path = scratch.join("hello_identity");
    std::fs::write(&out_path, &written).expect("write identity");
    chmod_executable(&out_path);

    let after = run_binary("scratch", "hello_identity");
    assert_eq!(
        after, EXPECTED_STDOUT,
        "identity round-trip changed program behaviour"
    );
}

#[test]
#[ignore = "requires Docker with linux/arm/v7 (qemu-user) and the \
            mcforge-armv7-runtime image; run with --ignored --nocapture"]
fn hello_round_trips_through_binary_editor_and_runs() {
    // Same as above but goes through BinaryEditor (the higher-
    // level API). With no edits applied, commit_to_bytes must
    // produce a runnable binary.
    require_docker();
    let bin_path = build_hello_fixture();
    let baseline = run_binary("fixtures", "hello");
    assert_eq!(baseline, EXPECTED_STDOUT, "baseline output unexpected");

    let bytes = std::fs::read(&bin_path).expect("read hello");
    let container = Container::from_bytes(&bytes).expect("parse hello");
    let editor = BinaryEditor::new(&container).expect("editor");
    let written = editor.commit_to_bytes().expect("commit_to_bytes");

    let scratch = ensure_scratch_dir();
    let out_path = scratch.join("hello_editor");
    std::fs::write(&out_path, &written).expect("write");
    chmod_executable(&out_path);

    let after = run_binary("scratch", "hello_editor");
    assert_eq!(
        after, EXPECTED_STDOUT,
        "no-op BinaryEditor commit changed program behaviour"
    );
}

fn symbolic_armv7_call<I: Isa>(bytes: &[u8], target: u64) -> RewriteInstruction<I> {
    let decoded = I::decode(0, bytes).expect("decode runtime call template");
    let size = I::decoded_size(&decoded);
    let mut operands: Vec<RewriteOperand<I>> = I::decoded_operands(&decoded)
        .iter()
        .cloned()
        .map(RewriteOperand::Decoded)
        .collect();
    let branch = operands
        .iter()
        .position(|operand| match operand {
            RewriteOperand::Decoded(decoded) => {
                matches!(
                    I::pcrel_kind(decoded),
                    Some((mcforge::isa::PcRelKind::Branch, _))
                )
            }
            _ => false,
        })
        .expect("call template branch operand");
    operands[branch] = RewriteOperand::Branch(Target::Absolute(target & !1));
    RewriteInstruction {
        mnemonic: I::decoded_mnemonic(&decoded),
        operands,
        original_address: None,
        source_size: Some(size),
        layout_size: None,
    }
}

fn arm_runtime_body(target_encoded: u64) -> Vec<RewriteInstruction<ArmIsa>> {
    // Tail-branch to the same-mode marker. The wrapper's BL supplies LR, so
    // the marker returns directly to the wrapper without a second call frame.
    vec![symbolic_armv7_call::<ArmIsa>(
        &0xea00_0000u32.to_le_bytes(), // b (ARM -> ARM)
        target_encoded,
    )]
}

fn thumb_runtime_body(target_encoded: u64) -> Vec<RewriteInstruction<ThumbIsa>> {
    let branch = 0xf000_9000u32; // b.w (Thumb -> Thumb)
    let bytes = [
        (branch >> 16) as u8,
        (branch >> 24) as u8,
        branch as u8,
        (branch >> 8) as u8,
    ];
    vec![symbolic_armv7_call::<ThumbIsa>(&bytes, target_encoded)]
}

fn run_initialiser_host(library_path: &str) -> String {
    let output = docker_run(
        "fixtures",
        &["timeout", "10", "./initialiser-host", library_path],
    );
    assert!(
        output.status.success(),
        "initialiser host failed for {library_path}: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("host stdout utf8")
        .trim()
        .to_string()
}

fn initialiser_fixture_name(mode: &str, page_align: u64) -> String {
    let suffix = match page_align {
        0x1000 => "-4k",
        0x4000 => "-16k",
        0x10000 => "",
        _ => panic!("unsupported test page alignment {page_align:#x}"),
    };
    format!("libinitialiser-{mode}{suffix}.so")
}

fn assert_runtime_page_layout(
    input: &[u8],
    written: &[u8],
    page_align: u64,
    position: InitialiserPosition,
) {
    let original = Container::from_bytes(input).expect("parse original runtime library");
    let output = Container::from_bytes(written).expect("parse rewritten runtime library");
    let original_loads = original
        .elf_image
        .as_ref()
        .expect("original ELF image")
        .program_headers
        .iter()
        .filter(|header| header.p_type == 1)
        .count();
    let loads: Vec<_> = output
        .elf_image
        .as_ref()
        .expect("output ELF image")
        .program_headers
        .iter()
        .filter(|header| header.p_type == 1)
        .collect();
    for header in &loads {
        assert_eq!(header.p_align, page_align);
        assert_eq!(
            header.p_vaddr % page_align,
            header.p_offset % page_align,
            "PT_LOAD VA/file congruence at {header:?}"
        );
    }

    assert!(loads.len() > original_loads, "missing appended PT_LOAD");
    let appended = &loads[original_loads..];
    if matches!(position, InitialiserPosition::Append) {
        assert_eq!(appended.len(), 2, "Append needs distinct RX/RW loads");
        assert_eq!(appended[0].p_flags, 4 | 1, "appended code is R-X");
        assert_eq!(appended[1].p_flags, 4 | 2, "appended data is R-W");
        assert_eq!(appended[0].p_filesz, page_align, "one code padding page");
    } else {
        assert_eq!(appended.len(), 1, "slot hijack appends one R-X load");
        assert_eq!(appended[0].p_flags, 4 | 1, "appended code is R-X");
    }
    let last = appended.last().expect("appended PT_LOAD");
    assert_eq!(
        written.len() as u64,
        last.p_offset + last.p_filesz,
        "output ends at the exact appended/PHT extent"
    );
}

fn run_initialiser_case(
    library_mode: &str,
    wrapper_mode: &str,
    position: InitialiserPosition,
    expected: &str,
    page_align: u64,
) {
    let fixtures = harness_dir().join("fixtures");
    let input_path = fixtures.join(initialiser_fixture_name(library_mode, page_align));
    let input = std::fs::read(&input_path).expect("read initialiser runtime library");
    let container = Container::from_bytes(&input).expect("parse initialiser runtime library");
    let mark_name = format!("mark_injected_{wrapper_mode}");
    let mark = container
        .symbols
        .iter()
        .find(|symbol| symbol.name == mark_name && !symbol.is_undefined)
        .expect("same-mode mark_injected symbol");
    let mark_encoded = mark.address;
    let mut editor = BinaryEditor::new(&container).expect("editor");
    match wrapper_mode {
        "arm" => {
            editor
                .binary
                .add_initialiser("inject", arm_runtime_body(mark_encoded), position)
                .expect("add ARM initialiser");
        }
        "thumb" => {
            editor
                .binary
                .add_initialiser("inject", thumb_runtime_body(mark_encoded), position)
                .expect("add Thumb initialiser");
        }
        _ => panic!("unknown wrapper mode {wrapper_mode}"),
    }
    let written = editor
        .commit_to_bytes()
        .expect("commit initialiser runtime edit");
    assert_runtime_page_layout(&input, &written, page_align, position);
    let file_name =
        format!("libinitialiser-{library_mode}-{wrapper_mode}-{position:?}-{page_align:x}.so");
    let output_path = ensure_scratch_dir().join(&file_name);
    std::fs::write(&output_path, &written).expect("write mutated initialiser library");
    let library_path = format!("/work/scratch/{file_name}");
    assert_eq!(
        run_initialiser_host(&library_path),
        expected,
        "wrong constructor order for library={library_mode} wrapper={wrapper_mode} position={position:?}"
    );
}

#[test]
#[ignore = "requires Docker with linux/arm/v7 (qemu-user) and the \
            mcforge-armv7-runtime image; run with --ignored --nocapture"]
fn elf32_initialisers_execute_and_chain_under_qemu() {
    require_docker();
    let build = docker_run("fixtures", &["sh", "build_initialiser.sh"]);
    assert!(
        build.status.success(),
        "initialiser fixture build failed:\n{}\n{}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );

    for page_align in [0x1000, 0x4000, 0x10000] {
        for mode in ["arm", "thumb"] {
            let fixture = initialiser_fixture_name(mode, page_align);
            assert_eq!(
                run_initialiser_host(&format!("/work/fixtures/{fixture}")),
                "2 1 2",
                "baseline constructor order for {mode} at {page_align:#x}"
            );
            for wrapper_mode in ["arm", "thumb"] {
                run_initialiser_case(
                    mode,
                    wrapper_mode,
                    InitialiserPosition::First,
                    "3 4 1 2",
                    page_align,
                );
            }
            run_initialiser_case(mode, mode, InitialiserPosition::Last, "3 1 4 2", page_align);
            run_initialiser_case(
                mode,
                mode,
                InitialiserPosition::Append,
                "3 1 2 4",
                page_align,
            );
        }
    }
}
