//! Malformed-input smoke tests for the container reader.
//!
//! These are deterministic fuzzing smoke tests, not correctness tests: the
//! parser may accept or reject a mutation, but it must not panic.

use mcforge::container::Container;

fn parse_truncations(bytes: &[u8]) {
    // Every byte would be quadratic in parser cost for little useful extra
    // coverage. A prime stride still visits offsets throughout headers,
    // load commands/sections, and payload, while exact small lengths cover
    // the fixed-header boundary cases.
    for len in 0..bytes.len().min(256) {
        let _ = Container::from_bytes(&bytes[..len]);
    }
    for len in (256..bytes.len()).step_by(97) {
        let _ = Container::from_bytes(&bytes[..len]);
    }
}

fn parse_deterministic_corruptions(bytes: &[u8]) {
    // xorshift64*: deterministic across platforms and test runs.
    let mut state = 0x9e3779b97f4a7c15u64;
    for _ in 0..768 {
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        let noise = state.wrapping_mul(0x2545f4914f6cdd1d);
        let offset = (noise as usize) % bytes.len();
        let xor = (((noise >> 32) as u8) | 1).max(1);
        let mut mutated = bytes.to_vec();
        mutated[offset] ^= xor;
        let _ = Container::from_bytes(&mutated);
    }
}

#[test]
fn truncated_elf_inputs_do_not_panic() {
    parse_truncations(include_bytes!("libtool-checker.so"));
}

#[test]
fn corrupted_elf_inputs_do_not_panic() {
    parse_deterministic_corruptions(include_bytes!("libtool-checker.so"));
}

#[test]
fn truncated_macho_inputs_do_not_panic() {
    parse_truncations(include_bytes!("macho_objc_fixture/libgreet_objc.dylib"));
}

#[test]
fn corrupted_macho_inputs_do_not_panic() {
    parse_deterministic_corruptions(include_bytes!("macho_objc_fixture/libgreet_objc.dylib"));
}

#[test]
fn arbitrary_decoder_inputs_do_not_panic() {
    let mut state = 0x243f6a8885a308d3u64;
    for len in 0..64usize {
        let mut bytes = Vec::with_capacity(len);
        for _ in 0..len {
            state ^= state >> 12;
            state ^= state << 25;
            state ^= state >> 27;
            bytes.push((state.wrapping_mul(0x2545f4914f6cdd1d) >> 56) as u8);
        }

        let _ = mcforge::isa::aarch64::disassemble_bytes(0x1000, &bytes);
        let _ = mcforge::isa::armv7::sweep::disassemble_bytes(0x1000, &bytes);
        let _ = mcforge::isa::armv7::arm::sweep::disassemble_bytes(0x1000, &bytes);
        let _ = mcforge::isa::x86::sweep::disassemble_bytes(
            0x1000,
            &bytes,
            mcforge::isa::x86::Bitness::Bits64,
        );
        let _ = mcforge::isa::x86::sweep::disassemble_bytes(
            0x1000,
            &bytes,
            mcforge::isa::x86::Bitness::Bits32,
        );
    }
}
