//! Runtime tests for PE output: rewrite `libgreet.dll`, then load and run
//! it under Wine. Phase 0 of `PeAppendedSection.md`.
//!
//! The fixture is built once per run inside the `mcforge-pe-runtime` Docker
//! image (MinGW-w64 + Wine) and copied into a per-test directory, so tests
//! can run in parallel. Most checks run twice: normally, and with `host.exe rebase`,
//! which forces the loader to relocate the DLL and apply its base
//! relocations.
//!
//! All tests are `#[ignore]` because they need Docker and the image:
//!
//!   tests/pe_runtime/setup.sh
//!   cargo test --test pe_runtime -- --ignored --nocapture
//!
//! Set `MCFORGE_PE_RUNTIME_IMAGE` to use a different image tag.

use mcforge::container::Container;
use std::path::{Path, PathBuf};
use std::process::Command;

const DEFAULT_IMAGE: &str = "mcforge-pe-runtime";

/// Fixture sources copied into each test's build directory.
const LIB_DEMO_SOURCES: &[&str] = &["build.sh", "libgreet.c", "greet_eh.cpp", "host.c"];

/// Every host mode and the output the unmodified fixture prints for it.
const BASELINE: &[(&str, &str)] = &[
    ("", "double=42 offset=107\n"),
    ("single", "double=42\n"),
    ("ctor", "ctor_marker=1\n"),
    ("table", "table=42,63,441\n"),
    ("switch", "switch=10,21,32,43,54,65,76,87,-1\n"),
    ("baseaddr", "baseaddr=100\n"),
    ("throw", "eh=12,-1\n"),
    ("walk", "walk=1\n"),
    ("tail", "tail=26\n"),
];

fn image_tag() -> String {
    std::env::var("MCFORGE_PE_RUNTIME_IMAGE").unwrap_or_else(|_| DEFAULT_IMAGE.to_string())
}

fn harness_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/pe_runtime")
}

/// Fail with setup instructions when Docker or the image is missing.
fn require_docker() {
    let version = Command::new("docker").arg("version").output();
    match version {
        Ok(out) if out.status.success() => {}
        _ => panic!("docker isn't reachable; start Docker Desktop / the docker daemon"),
    }
    let inspect = Command::new("docker")
        .args(["image", "inspect", &image_tag()])
        .output()
        .expect("docker image inspect");
    assert!(
        inspect.status.success(),
        "image `{}` not found. Build it first:\n  tests/pe_runtime/setup.sh",
        image_tag(),
    );
}

/// A fresh build directory for this test (see `tests/macho_runtime.rs`,
/// which hit a race when tests shared one). libtest names each test's
/// thread after the test; a counter covers single-threaded runs.
fn private_dir() -> PathBuf {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static NEXT: AtomicUsize = AtomicUsize::new(0);

    let name = match std::thread::current().name() {
        Some(name) if name != "main" => name.replace("::", "-"),
        _ => format!("lib_demo-{}", NEXT.fetch_add(1, Ordering::Relaxed)),
    };
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("pe_runtime")
        .join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("create {}: {e}", dir.display()));
    let src = harness_dir().join("fixtures/lib_demo");
    for file in LIB_DEMO_SOURCES {
        std::fs::copy(src.join(file), dir.join(file))
            .unwrap_or_else(|e| panic!("copy {file}: {e}"));
    }
    dir
}

/// Run `argv` in the image with `dir` mounted at /work. Returns
/// (success, stdout, stderr), with Windows line endings normalised.
fn docker_run(dir: &Path, argv: &[&str]) -> (bool, String, String) {
    let mount = format!("{}:/work", dir.display());
    let out = Command::new("docker")
        .args([
            "run",
            "--rm",
            "--platform=linux/amd64",
            "-v",
            &mount,
            "-w",
            "/work",
            &image_tag(),
        ])
        .args(argv)
        .output()
        .expect("docker run");
    let clean = |b: &[u8]| String::from_utf8_lossy(b).replace("\r\n", "\n");
    (out.status.success(), clean(&out.stdout), clean(&out.stderr))
}

/// Outputs of `build.sh`, copied into each test's directory.
const FIXTURE_OUTPUTS: &[&str] = &["libgreet.dll", "libgreet_signed.dll", "host.exe"];

/// Build the fixture once per test run, in a shared directory. Building it
/// in every test at once (each a C++ compile under emulation) exhausted the
/// Docker VM's memory and got compilers killed.
fn shared_build() -> &'static Path {
    static BUILD: std::sync::OnceLock<Result<PathBuf, String>> = std::sync::OnceLock::new();
    let built = BUILD.get_or_init(|| {
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join("pe_runtime")
            .join("_shared_build");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let src = harness_dir().join("fixtures/lib_demo");
        for file in LIB_DEMO_SOURCES {
            std::fs::copy(src.join(file), dir.join(file))
                .map_err(|e| format!("copy {file}: {e}"))?;
        }
        let (ok, stdout, stderr) = docker_run(&dir, &["sh", "build.sh"]);
        if ok {
            Ok(dir)
        } else {
            Err(format!(
                "fixture build failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
            ))
        }
    });
    match built {
        Ok(dir) => dir,
        Err(e) => panic!("{e}"),
    }
}

/// The built fixture, copied into this test's private directory. Returns
/// the directory and the path to `libgreet.dll` inside it.
fn build_fixture() -> (PathBuf, PathBuf) {
    require_docker();
    let built = shared_build();
    let dir = private_dir();
    for file in FIXTURE_OUTPUTS {
        std::fs::copy(built.join(file), dir.join(file))
            .unwrap_or_else(|e| panic!("copy {file}: {e}"));
    }
    let dll = dir.join("libgreet.dll");
    (dir, dll)
}

/// Run `host.exe` under Wine; `rebase` forces the DLL off its preferred
/// base. Returns stdout with the `rebased=` line checked and removed.
fn run_host(dir: &Path, rebase: bool, mode: &str) -> Result<String, String> {
    let mut argv = vec!["wine", "host.exe"];
    if rebase {
        argv.push("rebase");
    }
    if !mode.is_empty() {
        argv.push(mode);
    }
    let (ok, stdout, stderr) = docker_run(dir, &argv);
    if !ok {
        return Err(format!(
            "host.exe {argv:?} failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
        ));
    }
    if !rebase {
        return Ok(stdout);
    }
    match stdout.strip_prefix("rebased=1\n") {
        Some(rest) => Ok(rest.to_string()),
        None => panic!("`rebase` mode didn't force a rebase; output:\n{stdout}"),
    }
}

/// Assert every host mode prints the baseline output, normally and rebased.
fn assert_baseline(dir: &Path) {
    for rebase in [false, true] {
        for (mode, expected) in BASELINE {
            let got = run_host(dir, rebase, mode).unwrap_or_else(|e| panic!("{e}"));
            assert_eq!(&got, expected, "mode {mode:?}, rebase={rebase}");
        }
    }
}

/// File-relative helpers: find an exported function and the section bytes
/// that hold it.
fn export_address(container: &Container, name: &str) -> u64 {
    container
        .pe_image
        .as_ref()
        .expect("pe_image")
        .exports
        .iter()
        .find(|e| e.name.as_deref() == Some(name))
        .unwrap_or_else(|| panic!("export {name} not found"))
        .address
}

/// Overwrite bytes at virtual address `va` in the container's section data.
fn patch(container: &mut Container, va: u64, bytes: &[u8]) {
    let id = container
        .section_for_address(va)
        .expect("section for address");
    let section = &mut container.sections[id.0];
    let off = (va - section.address) as usize;
    section.bytes[off..off + bytes.len()].copy_from_slice(bytes);
}

/// The fixture builds, and every mode prints the expected output both at
/// the preferred base and rebased.
#[test]
#[ignore = "requires Docker and the mcforge-pe-runtime image; run with --ignored"]
fn baseline_fixture_builds_and_runs() {
    let (dir, dll) = build_fixture();
    let bytes = std::fs::read(&dll).expect("read dll");
    let container = Container::from_bytes(&bytes).expect("parse libgreet.dll");
    let image = container
        .pe_image
        .as_ref()
        .expect("linked PE has a PeImage");
    assert_eq!(
        image.image_base, 0x1_8000_0000,
        "preferred base from build.sh"
    );
    assert!(
        !image.base_relocs.is_empty(),
        "ASLR-capable DLL has base relocations"
    );
    assert_baseline(&dir);
}

/// Reading and writing back with no edits gives a byte-identical file that
/// still runs.
#[test]
#[ignore = "requires Docker and the mcforge-pe-runtime image; run with --ignored"]
fn round_trip_without_edits_is_byte_identical_and_runs() {
    let (dir, dll) = build_fixture();
    for name in ["libgreet.dll", "libgreet_signed.dll"] {
        let path = dir.join(name);
        let bytes = std::fs::read(&path).expect("read");
        let written = Container::from_bytes(&bytes)
            .expect("parse")
            .to_bytes()
            .expect("write");
        assert!(written == bytes, "{name}: round trip changed the file");
    }
    let bytes = std::fs::read(&dll).unwrap();
    std::fs::write(
        &dll,
        Container::from_bytes(&bytes).unwrap().to_bytes().unwrap(),
    )
    .unwrap();
    assert_baseline(&dir);
}

/// An in-place `.text` edit through the existing PE writer runs under a
/// real loader, at the preferred base and rebased.
#[test]
#[ignore = "requires Docker and the mcforge-pe-runtime image; run with --ignored"]
fn in_place_text_edit_runs() {
    let (dir, dll) = build_fixture();
    let bytes = std::fs::read(&dll).unwrap();
    let mut container = Container::from_bytes(&bytes).unwrap();

    // greet_double(n) → n * 4:  lea eax, [rcx*4] ; ret
    let entry = export_address(&container, "greet_double");
    patch(
        &mut container,
        entry,
        &[0x8d, 0x04, 0x8d, 0x00, 0x00, 0x00, 0x00, 0xc3],
    );
    std::fs::write(&dll, container.to_bytes().expect("write")).unwrap();

    for rebase in [false, true] {
        assert_eq!(
            run_host(&dir, rebase, "").unwrap(),
            "double=84 offset=107\n",
            "rebase={rebase}"
        );
        assert_eq!(
            run_host(&dir, rebase, "table").unwrap(),
            "table=84,63,441\n",
            "rebase={rebase}"
        );
    }
}

/// An in-place code edit over bytes that a base relocation covers must
/// survive a rebase: the writer drops the now-stale relocation so the loader
/// doesn't "fix up" the patched code. (Before Phase 2 the rebased run died
/// with an illegal instruction.)
#[test]
#[ignore = "requires Docker and the mcforge-pe-runtime image; run with --ignored"]
fn in_place_edit_over_a_base_reloc_survives_rebase() {
    let (dir, dll) = build_fixture();
    let bytes = std::fs::read(&dll).unwrap();
    let mut container = Container::from_bytes(&bytes).unwrap();

    // Find the 8-byte immediate of greet_base_addr's `movabs`, which has a
    // DIR64 base relocation.
    let entry = export_address(&container, "greet_base_addr");
    let reloc = container
        .pe_image
        .as_ref()
        .unwrap()
        .base_relocs
        .iter()
        .find(|r| r.address > entry && r.address < entry + 64)
        .expect("base relocation inside greet_base_addr")
        .address;

    // From the entry: `mov eax, 7`, NOPs through the relocated immediate,
    // then `ret`. Executing it runs over the immediate's 8 bytes.
    let len = (reloc + 8 - entry) as usize;
    let mut code = vec![0xb8, 0x07, 0x00, 0x00, 0x00];
    code.resize(len, 0x90);
    code.push(0xc3);
    patch(&mut container, entry, &code);
    let out = container.to_bytes().expect("write");
    let relocs = Container::from_bytes(&out)
        .unwrap()
        .pe_image
        .unwrap()
        .base_relocs;
    assert!(
        !relocs.iter().any(|r| r.address == reloc),
        "stale relocation dropped"
    );
    std::fs::write(&dll, out).unwrap();

    for rebase in [false, true] {
        assert_eq!(
            run_host(&dir, rebase, "baseaddr").unwrap(),
            "baseaddr=7\n",
            "rebase={rebase}"
        );
    }
}

// --- Phase 1: appending a section --------------------------------------------

use mcforge::container::pe_writer::{
    appended_section_rva, checksum, write_with_appended_section, PeAppendedSection,
    CODE_SECTION_CHARACTERISTICS,
};
use mcforge::container::PeHeaders;

/// `jmp rel32` from `from` to `to`.
fn jmp(from: u64, to: u64) -> Vec<u8> {
    let rel = i32::try_from(to as i64 - (from as i64 + 5)).expect("jmp within ±2 GiB");
    let mut code = vec![0xe9];
    code.extend_from_slice(&rel.to_le_bytes());
    code
}

fn code_section(bytes: Vec<u8>) -> PeAppendedSection {
    PeAppendedSection {
        name: ".mcf".to_string(),
        bytes,
        characteristics: CODE_SECTION_CHARACTERISTICS,
        base_relocs: Vec::new(),
        runtime_functions: Vec::new(),
        tls_callbacks: Vec::new(),
    }
}

/// Code in an appended section is mapped, executable and reachable: patch
/// `greet_double` to jump to `n * 5` in the new section. Position
/// independent, so it must work at the preferred base and rebased. The
/// MinGW COFF symbol table (in the overlay, which moves) must survive.
#[test]
#[ignore = "requires Docker and the mcforge-pe-runtime image; run with --ignored"]
fn appended_code_section_runs() {
    let (dir, dll) = build_fixture();
    let bytes = std::fs::read(&dll).unwrap();
    let mut container = Container::from_bytes(&bytes).unwrap();
    let image = container.pe_image.as_ref().unwrap();
    let base = image.image_base;
    let target = base + appended_section_rva(image).unwrap() as u64;

    let entry = export_address(&container, "greet_double");
    patch(&mut container, entry, &jmp(entry, target));
    // lea eax, [rcx + rcx*4] ; ret
    let out = write_with_appended_section(&container, &code_section(vec![0x8d, 0x04, 0x89, 0xc3]))
        .expect("append");
    assert_eq!(base + out.rva as u64, target);

    let rewritten = Container::from_bytes(&out.bytes).expect("re-parse");
    let names = |c: &Container| c.symbols.iter().map(|s| s.name.clone()).collect::<Vec<_>>();
    assert!(
        !container.symbols.is_empty(),
        "MinGW keeps a COFF symbol table"
    );
    assert_eq!(
        names(&rewritten),
        names(&container),
        "symbol table survives the overlay move"
    );
    std::fs::write(&dll, &out.bytes).unwrap();

    for rebase in [false, true] {
        assert_eq!(
            run_host(&dir, rebase, "").unwrap(),
            "double=105 offset=107\n",
            "rebase={rebase}"
        );
        assert_eq!(
            run_host(&dir, rebase, "table").unwrap(),
            "table=105,63,441\n",
            "rebase={rebase}"
        );
        for mode in ["ctor", "switch", "throw"] {
            let expected = BASELINE.iter().find(|(m, _)| *m == mode).unwrap().1;
            assert_eq!(
                run_host(&dir, rebase, mode).unwrap(),
                expected,
                "{mode}, rebase={rebase}"
            );
        }
    }
}

/// Appending to a signed DLL strips the (now invalid) signature, and the
/// result loads.
#[test]
#[ignore = "requires Docker and the mcforge-pe-runtime image; run with --ignored"]
fn appended_section_on_signed_dll_strips_signature_and_runs() {
    let (dir, dll) = build_fixture();
    let signed = std::fs::read(dir.join("libgreet_signed.dll")).unwrap();
    assert_ne!(
        PeHeaders::parse(&signed).unwrap().data_directories[4],
        (0, 0),
        "fixture is signed"
    );

    let container = Container::from_bytes(&signed).unwrap();
    let out = write_with_appended_section(&container, &code_section(vec![0xcc; 16])).unwrap();
    assert!(out.signature_stripped);
    assert_eq!(
        PeHeaders::parse(&out.bytes).unwrap().data_directories[4],
        (0, 0)
    );
    std::fs::write(&dll, &out.bytes).unwrap();
    assert_baseline(&dir);
}

/// Keep appending sections until the headers run out of room and have to
/// grow (moving all section data later in the file). The result must
/// still load and behave identically.
#[test]
#[ignore = "requires Docker and the mcforge-pe-runtime image; run with --ignored"]
fn appending_until_the_headers_grow_still_runs() {
    let (dir, dll) = build_fixture();
    let mut bytes = std::fs::read(&dll).unwrap();
    let mut grew = false;
    for _ in 0..64 {
        let container = Container::from_bytes(&bytes).unwrap();
        let out = write_with_appended_section(&container, &code_section(vec![0xcc; 16])).unwrap();
        bytes = out.bytes;
        if out.headers_grew_by > 0 {
            grew = true;
            break;
        }
    }
    assert!(grew, "headers never needed to grow");
    std::fs::write(&dll, &bytes).unwrap();
    assert_baseline(&dir);
}

/// Our checksum agrees with the linker's (when the linker sets one).
#[test]
#[ignore = "requires Docker and the mcforge-pe-runtime image; run with --ignored"]
fn checksum_matches_the_linker() {
    let (dir, _dll) = build_fixture();
    for name in ["libgreet.dll", "host.exe"] {
        let bytes = std::fs::read(dir.join(name)).unwrap();
        let at = PeHeaders::parse(&bytes).unwrap().optional_header_offset as usize + 64;
        let stored = u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
        if stored == 0 {
            eprintln!("{name}: linker left CheckSum at 0; nothing to compare");
            continue;
        }
        assert_eq!(checksum(&bytes, at), stored, "{name}");
    }
}

// --- Phase 2: editor support -------------------------------------------------

use mcforge::isa::x86::{disassemble_bytes, Bitness, X86Isa};
use mcforge::mc::{ControlFlow, DecodedInstructionView, InstructionInfo};
use mcforge::rewrite::{BinaryEditor, EditError, RelocateOptions};

/// Address of a function: its export, or else its COFF symbol (MinGW keeps
/// a symbol table, so non-exported functions are found too).
fn function_address(container: &Container, name: &str) -> u64 {
    let export = container
        .pe_image
        .as_ref()
        .and_then(|i| i.exports.iter().find(|e| e.name.as_deref() == Some(name)))
        .map(|e| e.address);
    export
        .or_else(|| {
            container
                .symbols
                .iter()
                .find(|s| s.name == name && s.address != 0)
                .map(|s| s.address)
        })
        .unwrap_or_else(|| panic!("function {name} not found"))
}

/// Move each named function into the appended section behind a trampoline
/// with `relocate_function`. Returns the rewritten DLL.
fn move_functions(bytes: &[u8], names: &[&str]) -> Result<Vec<u8>, EditError> {
    move_functions_with(bytes, names, RelocateOptions::default())
}

fn move_functions_with(
    bytes: &[u8],
    names: &[&str],
    options: RelocateOptions,
) -> Result<Vec<u8>, EditError> {
    let container = Container::from_bytes(bytes).unwrap();
    let mut editor = BinaryEditor::new(&container)?;
    for name in names {
        editor.relocate_function(function_address(&container, name), options)?;
    }
    editor.commit_to_bytes()
}

/// Functions moved out of `.text` into the appended section keep working,
/// normally and rebased: plain code (`greet_double`), a RIP-relative load of
/// a global (`greet_offset`), and a `movabs` of a global's address, whose
/// base relocation must follow the copy (`greet_base_addr`).
#[test]
#[ignore = "requires Docker and the mcforge-pe-runtime image; run with --ignored"]
fn moved_functions_run_from_the_appended_section() {
    let (dir, dll) = build_fixture();
    let bytes = std::fs::read(&dll).unwrap();
    let moved = ["greet_double", "greet_offset", "greet_base_addr"];
    let out = move_functions(&bytes, &moved).expect("move functions");

    // Each original entry is now a `jmp rel32` into the new section.
    let rewritten = Container::from_bytes(&out).unwrap();
    let headers = PeHeaders::parse(&out).unwrap();
    let new_section = headers.sections.last().unwrap();
    let image_base = rewritten.pe_image.as_ref().unwrap().image_base;
    let section_start = image_base + new_section.virtual_address as u64;
    let section_end = section_start + new_section.virtual_size as u64;
    for name in moved {
        let entry = export_address(&rewritten, name);
        let id = rewritten.section_for_address(entry).unwrap();
        let section = rewritten.section(id);
        let at = (entry - section.address) as usize;
        let jmp = disassemble_bytes(entry, &section.bytes[at..at + 5], Bitness::Bits64).unwrap();
        let target = match jmp[0].control_flow() {
            ControlFlow::Jump { target } => target,
            other => panic!("{name}: entry is not a direct jmp: {other:?}"),
        };
        assert!(
            jmp[0].mnemonic() == "jmp" && (section_start..section_end).contains(&target),
            "{name}: entry jumps into the appended section",
        );
    }
    // The moved movabs got its own base relocation.
    let relocs = &rewritten.pe_image.as_ref().unwrap().base_relocs;
    assert!(relocs
        .iter()
        .any(|r| (section_start..section_end).contains(&r.address)));

    std::fs::write(&dll, &out).unwrap();
    assert_baseline(&dir);
}

/// A brand-new function in the appended section, reached from existing
/// code: `greet_double` now jumps to a hook that tail-calls `greet_offset`,
/// so `greet_double(21)` returns 21 + 100.
#[test]
#[ignore = "requires Docker and the mcforge-pe-runtime image; run with --ignored"]
fn new_function_reached_from_existing_code_runs() {
    use mcforge::rewrite::Target;

    let (dir, dll) = build_fixture();
    let bytes = std::fs::read(&dll).unwrap();
    let container = Container::from_bytes(&bytes).unwrap();
    let double = export_address(&container, "greet_double");
    let offset = export_address(&container, "greet_offset");

    let mut editor = BinaryEditor::new(&container).unwrap();
    let hook = editor
        .binary
        .add_function::<X86Isa>("hook", vec![x86::jmp(Target::Absolute(offset))])
        .expect("add hook");
    let hook_addr = editor.binary.symbol_address(hook);
    editor
        .lift(
            ".text",
            mcforge::rewrite::LiftOptions::default().mode(mcforge::rewrite::LiftMode::PatchOnly),
        )
        .unwrap();
    editor
        .x86_text_mut()
        .unwrap()
        .add_trampoline(double, hook_addr)
        .unwrap();
    std::fs::write(&dll, editor.commit_to_bytes().expect("commit")).unwrap();

    for rebase in [false, true] {
        assert_eq!(
            run_host(&dir, rebase, "").unwrap(),
            "double=121 offset=107\n",
            "rebase={rebase}"
        );
        assert_eq!(
            run_host(&dir, rebase, "table").unwrap(),
            "table=121,63,441\n",
            "rebase={rebase}"
        );
    }
}

/// Moved functions that call others get exception-table entries (sharing
/// their original `UNWIND_INFO`), so the unwinder can step through them:
///
/// - `walk`: a stack walk from a callee of the moved `greet_walk_middle`
///   must find its caller. Without the copy's entry the unwinder treats it
///   as a leaf and loses the caller, deterministically.
/// - `throw`: a C++ exception passes through the moved `greet_eh_middle`
///   and is caught in the moved `greet_eh`. The catch needs the copy's
///   entry and its shared exception data (call sites and landing pads by
///   offset, valid because the copy's layout is identical: its short
///   branches stay short). Wine would deliver an exception merely passing
///   through an entry-less frame, so `walk` covers that case.
#[test]
#[ignore = "requires Docker and the mcforge-pe-runtime image; run with --ignored"]
fn exception_unwinds_through_a_moved_function() {
    let (dir, dll) = build_fixture();
    let bytes = std::fs::read(&dll).unwrap();
    let out = move_functions(
        &bytes,
        &["greet_eh", "greet_eh_middle", "greet_walk_middle"],
    )
    .expect("move");

    let rewritten = Container::from_bytes(&out).unwrap();
    let image = rewritten.pe_image.as_ref().unwrap();
    let new_section = PeHeaders::parse(&out)
        .unwrap()
        .sections
        .last()
        .unwrap()
        .clone();
    let in_new_section = |rva: u32| {
        rva >= new_section.virtual_address
            && rva < new_section.virtual_address + new_section.virtual_size
    };
    assert_eq!(
        image
            .runtime_functions
            .iter()
            .filter(|rf| in_new_section(rf.begin))
            .count(),
        3,
        "each moved copy has an exception-table entry",
    );
    std::fs::write(&dll, &out).unwrap();
    for rebase in [false, true] {
        assert_eq!(
            run_host(&dir, rebase, "walk").unwrap(),
            "walk=1\n",
            "rebase={rebase}"
        );
        assert_eq!(
            run_host(&dir, rebase, "throw").unwrap(),
            "eh=12,-1\n",
            "rebase={rebase}"
        );
    }
    assert_baseline(&dir);
}

/// What `relocate_function` and the PE append path still refuse, each
/// with its reason, leaving the editor unchanged.
#[test]
#[ignore = "requires Docker and the mcforge-pe-runtime image; run with --ignored"]
fn unsupported_moves_are_refused_with_a_reason() {
    use mcforge::rewrite::Target;

    let (_dir, dll) = build_fixture();
    let bytes = std::fs::read(&dll).unwrap();
    let container = Container::from_bytes(&bytes).unwrap();
    let mut editor = BinaryEditor::new(&container).unwrap();
    // greet_tail_user jumps into the middle of greet_tail_owner, so the
    // owner can't be scrubbed (moving it without scrubbing is fine; see
    // `scrubbed_functions_still_run`).
    let scrub = RelocateOptions::default().scrub_original(true);
    match editor.relocate_function(function_address(&container, "greet_tail_owner"), scrub) {
        Err(EditError::CannotRelocateFunction { reason, .. }) => {
            assert!(
                reason.contains("can't scrub") && reason.contains("branch at"),
                "{reason}"
            )
        }
        other => panic!("expected CannotRelocateFunction, got {other:?}"),
    }

    // Code built from scratch that calls has no unwind information to share.
    let target = function_address(&container, "greet_double");
    let err = editor
        .binary
        .add_function::<X86Isa>("calls", vec![x86::call(Target::Absolute(target))]);
    assert!(
        matches!(err, Err(EditError::PeAppendNeedsUnwindInfo { .. })),
        "{err:?}"
    );

    // Nothing was appended or patched by the refusals.
    assert!(editor.lifted().is_none());
    assert_eq!(editor.commit_to_bytes().unwrap(), bytes, "unchanged");
}

// --- Phase 4: new functions that call imports ---------------------------------

use mcforge::rewrite::x86;
use mcforge::rewrite::x86::{call_through, lea_rip, Gpr};
use mcforge::rewrite::RewriteOp;

fn op(
    insn: Result<mcforge::rewrite::RewriteInstruction<X86Isa>, x86::BuildError>,
) -> RewriteOp<X86Isa> {
    RewriteOp::Instruction(insn.expect("encodable"))
}

/// Known-good, position-independent machine code as plan ops.
fn code(bytes: &[u8]) -> Vec<RewriteOp<X86Isa>> {
    x86::bytes(bytes)
        .expect("valid position-independent code")
        .into_iter()
        .map(RewriteOp::Instruction)
        .collect()
}

/// Patch `function`'s entry with a trampoline to `to`, commit, and write the
/// DLL.
fn redirect_and_write(
    mut editor: BinaryEditor,
    container: &Container,
    function: &str,
    to: u64,
    dll: &std::path::Path,
) {
    editor
        .lift(
            ".text",
            mcforge::rewrite::LiftOptions::default().mode(mcforge::rewrite::LiftMode::PatchOnly),
        )
        .unwrap();
    let entry = function_address(container, function);
    editor
        .x86_text_mut()
        .unwrap()
        .add_trampoline(entry, to)
        .unwrap();
    std::fs::write(dll, editor.commit_to_bytes().expect("commit")).unwrap();
}

/// A new function calls an import through its IAT slot, on a string in
/// appended data: `greet_double` now returns `strlen("hello mcforge")`.
#[test]
#[ignore = "requires Docker and the mcforge-pe-runtime image; run with --ignored"]
fn new_function_calls_an_import() {
    let (dir, dll) = build_fixture();
    let container = Container::from_bytes(&std::fs::read(&dll).unwrap()).unwrap();
    let mut editor = BinaryEditor::new(&container).unwrap();
    let strlen = editor
        .binary
        .pe_import_slot("strlen")
        .expect("fixture imports strlen");
    let msg = editor
        .binary
        .add_data("msg", b"hello mcforge\0", 1)
        .unwrap();
    let msg = editor.binary.symbol_address(msg);
    let hook = editor
        .binary
        .add_x86_function(
            "hook_strlen",
            0,
            vec![op(lea_rip(Gpr::Rcx, msg)), op(call_through(strlen))],
        )
        .expect("add hook");
    let hook = editor.binary.symbol_address(hook);
    redirect_and_write(editor, &container, "greet_double", hook, &dll);

    for rebase in [false, true] {
        assert_eq!(
            run_host(&dir, rebase, "").unwrap(),
            "double=13 offset=107\n",
            "rebase={rebase}"
        );
        assert_eq!(
            run_host(&dir, rebase, "table").unwrap(),
            "table=13,63,441\n",
            "rebase={rebase}"
        );
    }
}

/// A new function reaches a function the DLL doesn't import, through the
/// imported `GetModuleHandleW` + `GetProcAddress`: `greet_double(n)` now
/// returns `labs(-n)`. Uses a local to keep `n` across the calls.
#[test]
#[ignore = "requires Docker and the mcforge-pe-runtime image; run with --ignored"]
fn new_function_reaches_an_unimported_function() {
    let (dir, dll) = build_fixture();
    let container = Container::from_bytes(&std::fs::read(&dll).unwrap()).unwrap();
    let mut editor = BinaryEditor::new(&container).unwrap();
    let get_module = editor
        .binary
        .pe_import_slot("GetModuleHandleW")
        .expect("imported");
    let get_proc = editor
        .binary
        .pe_import_slot("GetProcAddress")
        .expect("imported");
    assert!(
        editor.binary.pe_import_slot("labs").is_err(),
        "labs is not imported"
    );

    let wide: Vec<u8> = "msvcrt.dll\0"
        .encode_utf16()
        .flat_map(|c| c.to_le_bytes())
        .collect();
    let dll_name = editor.binary.add_data("msvcrt_name", &wide, 2).unwrap();
    let dll_name = editor.binary.symbol_address(dll_name);
    let proc_name = editor.binary.add_data("labs_name", b"labs\0", 1).unwrap();
    let proc_name = editor.binary.symbol_address(proc_name);
    let mut body = code(&[0x89, 0x4c, 0x24, 0x20]); // mov [rsp+0x20], ecx (save n)
    body.push(op(lea_rip(Gpr::Rcx, dll_name)));
    body.push(op(call_through(get_module))); // GetModuleHandleW(L"msvcrt.dll")
    body.extend(code(&[0x48, 0x8b, 0xc8])); // mov rcx, rax
    body.push(op(lea_rip(Gpr::Rdx, proc_name)));
    body.push(op(call_through(get_proc))); // GetProcAddress(module, "labs")
    body.extend(code(&[
        0x8b, 0x4c, 0x24, 0x20, // mov ecx, [rsp+0x20]
        0xf7, 0xd9, // neg ecx
        0xff, 0xd0, // call rax: labs(-n)
    ]));
    let hook = editor
        .binary
        .add_x86_function("hook_labs", 8, body)
        .expect("add hook");
    let hook = editor.binary.symbol_address(hook);
    redirect_and_write(editor, &container, "greet_double", hook, &dll);

    for rebase in [false, true] {
        assert_eq!(
            run_host(&dir, rebase, "").unwrap(),
            "double=21 offset=107\n",
            "rebase={rebase}"
        );
    }
}

/// The unwind information generated for a new function is correct: a hook
/// replacing `greet_walk_middle` calls `greet_walk_leaf`, whose exact-frame
/// stack walk must step through the hook's frame to find `greet_walk`.
///
/// A `nop` follows the call so the return address isn't the epilogue: an
/// x64 unwinder that finds itself at `add rsp, N; ret` simulates that code
/// and ignores the unwind codes, which would let wrong codes pass.
#[test]
#[ignore = "requires Docker and the mcforge-pe-runtime image; run with --ignored"]
fn new_function_has_working_unwind_info() {
    use mcforge::rewrite::Target;

    let (dir, dll) = build_fixture();
    let container = Container::from_bytes(&std::fs::read(&dll).unwrap()).unwrap();
    let mut editor = BinaryEditor::new(&container).unwrap();
    let leaf = function_address(&container, "greet_walk_leaf");
    let call_leaf = x86::call(Target::Absolute(leaf));
    let hook = editor
        .binary
        .add_x86_function(
            "hook_walk",
            0,
            vec![
                RewriteOp::Instruction(call_leaf),
                RewriteOp::Raw(vec![0x90]),
            ],
        )
        .expect("add hook");
    let hook = editor.binary.symbol_address(hook);
    redirect_and_write(editor, &container, "greet_walk_middle", hook, &dll);

    let rewritten = Container::from_bytes(&std::fs::read(&dll).unwrap()).unwrap();
    let image = rewritten.pe_image.as_ref().unwrap();
    let hook_rva = (hook - image.image_base) as u32;
    assert!(
        image
            .runtime_functions
            .iter()
            .any(|rf| rf.begin == hook_rva),
        "hook has an exception-table entry"
    );
    for rebase in [false, true] {
        assert_eq!(
            run_host(&dir, rebase, "walk").unwrap(),
            "walk=1\n",
            "rebase={rebase}"
        );
    }
}

// --- Phase 5: jump tables and scrubbing ---------------------------------------

/// Every movable fixture function moved *and scrubbed* (original bodies
/// filled with `int3`), then every host mode run, normally and rebased.
/// With the originals gone, any path still going through them would crash:
/// in particular `greet_switch` must dispatch through its cloned jump table
/// into the moved copy. `greet_tail_owner` is moved without scrubbing
/// (another function jumps into its body).
#[test]
#[ignore = "requires Docker and the mcforge-pe-runtime image; run with --ignored"]
fn scrubbed_functions_still_run() {
    let (dir, dll) = build_fixture();
    let bytes = std::fs::read(&dll).unwrap();
    let container = Container::from_bytes(&bytes).unwrap();
    let mut editor = BinaryEditor::new(&container).unwrap();
    let scrub = RelocateOptions::default().scrub_original(true);
    let scrubbed = [
        "greet_double",
        "greet_offset",
        "greet_base_addr",
        "greet_switch",
        "greet_eh",
        "greet_eh_middle",
        "greet_walk_middle",
        "greet_tail_user",
    ];
    for name in scrubbed {
        editor
            .relocate_function(function_address(&container, name), scrub)
            .unwrap_or_else(|e| panic!("{name}: {e}"));
    }
    editor
        .relocate_function(
            function_address(&container, "greet_tail_owner"),
            RelocateOptions::default(),
        )
        .expect("move greet_tail_owner");
    let out = editor.commit_to_bytes().expect("commit");

    // The scrubbed originals are a trampoline then int3.
    let rewritten = Container::from_bytes(&out).unwrap();
    let switch = function_address(&container, "greet_switch");
    let section = rewritten.section(rewritten.section_for_address(switch).unwrap());
    let at = (switch - section.address) as usize;
    assert_eq!(section.bytes[at], 0xe9, "trampoline");
    assert!(
        section.bytes[at + 5..at + 0x60].iter().all(|&b| b == 0xcc),
        "body scrubbed"
    );

    std::fs::write(&dll, &out).unwrap();
    assert_baseline(&dir);
}

/// A TLS callback registered with `add_tls_callback_x86` runs at DLL load,
/// before `DllMain`: it ORs 0x2 into `greet_ctor_marker` (which DllMain
/// ORs 0x1 into), so `ctor` mode printing 3 proves both ran. The rebase
/// pass is the meaningful one: every VA in the synthesized TLS directory
/// and callback array is absolute, so the wiring only survives a forced
/// relocation if the emitted DIR64 base relocations are correct.
#[test]
#[ignore = "requires Docker and the mcforge-pe-runtime image; run with --ignored"]
fn tls_callback_runs_at_dll_load() {
    let (dir, dll) = build_fixture();
    let bytes = std::fs::read(&dll).unwrap();
    let container = Container::from_bytes(&bytes).unwrap();
    let had_tls = container
        .pe_image
        .as_ref()
        .and_then(|i| i.headers.as_ref())
        .and_then(|h| h.data_directories.get(9))
        .is_some_and(|&(rva, _)| rva != 0);
    eprintln!(
        "fixture {} a pre-existing TLS directory",
        if had_tls { "HAS" } else { "has NO" }
    );

    let marker = export_address(&container, "greet_ctor_marker");
    let mut editor = BinaryEditor::new(&container).unwrap();
    let mut body = vec![op(lea_rip(Gpr::Rax, marker))];
    body.extend(code(&[0x83, 0x08, 0x02])); // or dword [rax], 2
    editor
        .binary
        .add_tls_callback_x86("tls_mark", 0, body)
        .expect("add tls callback");
    std::fs::write(&dll, editor.commit_to_bytes().expect("commit")).unwrap();

    for rebase in [false, true] {
        assert_eq!(
            run_host(&dir, rebase, "ctor").unwrap(),
            "ctor_marker=3\n",
            "rebase={rebase}"
        );
    }
}

/// Chained injection into an executable whose CRT already uses TLS:
/// `host.exe` carries a TLS directory of its own (MinGW CRT static TLS),
/// so the synthesized directory chains behind real callbacks that must
/// still run for the process to initialize correctly. The injected body
/// is empty (Wine doesn't invoke TLS callbacks for the main executable —
/// a Wine gap, so execution can't be proven here; DLL callback execution
/// is covered by `tls_callback_runs_at_dll_load`). Correct output in
/// every mode, under rebase too, is what proves the wiring: the original
/// callbacks survive the chain, the loader accepts the relocated
/// directory and its DIR64 fix-ups, and the program is byte-for-byte as
/// healthy as unmodified.
#[test]
#[ignore = "requires Docker and the mcforge-pe-runtime image; run with --ignored"]
fn tls_callback_chained_into_exe_leaves_host_healthy() {
    let (dir, _dll) = build_fixture();
    let exe = dir.join("host.exe");
    let bytes = std::fs::read(&exe).unwrap();
    let container = Container::from_bytes(&bytes).unwrap();
    let had_tls = container
        .pe_image
        .as_ref()
        .and_then(|i| i.headers.as_ref())
        .and_then(|h| h.data_directories.get(9))
        .is_some_and(|&(rva, _)| rva != 0);
    assert!(had_tls, "host.exe is expected to carry CRT static TLS");

    let mut editor = BinaryEditor::new(&container).unwrap();
    editor
        .binary
        .add_tls_callback_x86("tls_noop", 0, Vec::new())
        .expect("add tls callback");
    std::fs::write(&exe, editor.commit_to_bytes().expect("commit")).unwrap();

    for rebase in [false, true] {
        for (mode, expected) in BASELINE {
            assert_eq!(
                run_host(&dir, rebase, mode).unwrap(),
                *expected,
                "rebase={rebase} mode={mode}"
            );
        }
    }
}
