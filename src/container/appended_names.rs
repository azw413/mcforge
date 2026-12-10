//! Names given to the segments and sections a commit appends.
//!
//! The loader ignores these names, but anyone inspecting the output
//! sees them. Editors use a fixed, transparent set of names by default so
//! output is reproducible. Callers that want names shaped like ordinary
//! toolchain output can opt into [`AppendedSectionNames::random`], and
//! callers with specific placement or operational requirements can spell
//! out every field themselves.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};

/// Mach-O `segname` / `sectname` fields are fixed 16-byte arrays.
pub const MACHO_NAME_MAX: usize = 16;

/// PE image section names are an 8-byte field; unlike COFF objects,
/// images have no string table for longer names.
pub const PE_NAME_MAX: usize = 8;

/// Names for the segments and sections a commit appends.
///
/// ELF output uses [`Self::code`] for the appended R-X segment's section and
/// [`Self::writable`] for the separate R-W segment of
/// [`BinaryState::add_writable_data`](crate::rewrite::BinaryState::add_writable_data).
/// Mach-O output uses [`Self::macho_segment`] / [`Self::macho_section`] for
/// the appended `LC_SEGMENT_64` and its section. PE output uses
/// [`Self::pe_code`] for the appended code section.
///
/// There is deliberately no `Default` implementation because the choice is
/// operational: use [`Self::deterministic`] (what a new editor starts with),
/// [`Self::random`], or spell out the names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppendedSectionNames {
    /// ELF: name of the appended code segment's section.
    pub code: String,
    /// ELF: name of the appended writable segment's section.
    pub writable: String,
    /// Mach-O: `segname` of the appended segment (at most 16 bytes).
    pub macho_segment: String,
    /// Mach-O: `sectname` of the appended segment's section (at most
    /// 16 bytes). Omitted from the output when load-command space is
    /// too tight for a `section_64`.
    pub macho_section: String,
    /// PE: name of the appended code section (at most 8 bytes).
    pub pe_code: String,
}

impl AppendedSectionNames {
    /// Fixed names used by default. These deliberately identify mcforge in
    /// favour of reproducible output; callers who need non-constant or
    /// toolchain-looking names can use [`Self::random`] or provide their own.
    pub fn deterministic() -> Self {
        Self {
            code: ".text.mcforge".to_string(),
            writable: ".data.mcforge".to_string(),
            macho_segment: "__MCFORGE".to_string(),
            macho_section: "__mcforge".to_string(),
            pe_code: ".mcforge".to_string(),
        }
    }

    /// A fresh set of random names, different on every call, shaped like
    /// ordinary toolchain output: `.text.<id>` / `.data.<id>` for ELF and
    /// `__<ID>` / `__<id>` for Mach-O, and `.<id>` (8 bytes) for PE.
    ///
    /// This is an explicit opt-in for callers that do not want a constant
    /// appended-section name in output. The randomness only has to stop the
    /// names being constant; it is not cryptographic.
    pub fn random() -> Self {
        Self {
            code: format!(".text.{}", random_ident(8, false)),
            writable: format!(".data.{}", random_ident(8, false)),
            macho_segment: format!("__{}", random_ident(8, true)),
            macho_section: format!("__{}", random_ident(8, false)),
            pe_code: format!(".{}", random_ident(PE_NAME_MAX - 1, false)),
        }
    }

    /// Check every name can be written into the output: non-empty, no
    /// NUL bytes, and the Mach-O and PE names fit their fixed-size fields.
    pub fn validate(&self) -> Result<(), String> {
        let fields = [
            ("code", &self.code, None),
            ("writable", &self.writable, None),
            ("macho_segment", &self.macho_segment, Some(MACHO_NAME_MAX)),
            ("macho_section", &self.macho_section, Some(MACHO_NAME_MAX)),
            ("pe_code", &self.pe_code, Some(PE_NAME_MAX)),
        ];
        for (field, name, max) in fields {
            if name.is_empty() {
                return Err(format!("appended {field} name is empty"));
            }
            if name.contains('\0') {
                return Err(format!(
                    "appended {field} name {name:?} contains a NUL byte"
                ));
            }
            if let Some(max) = max {
                if name.len() > max {
                    return Err(format!(
                        "appended {field} name {name:?} is {} bytes; at most {max} allowed",
                        name.len(),
                    ));
                }
            }
        }
        Ok(())
    }
}

/// `len` (at most 13) random ASCII letters, upper- or lower-case.
fn random_ident(len: usize, upper: bool) -> String {
    debug_assert!(len <= 13, "26^13 < 2^64");
    let base = if upper { b'A' } else { b'a' };
    let mut bits = random_u64();
    (0..len)
        .map(|_| {
            let c = base + (bits % 26) as u8;
            bits /= 26;
            c as char
        })
        .collect()
}

/// 64 random bits from std's per-process randomly keyed SipHash, fed a
/// counter and the clock so successive calls differ.
fn random_u64() -> u64 {
    static CALLS: AtomicU64 = AtomicU64::new(0);
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u64(CALLS.fetch_add(1, Ordering::Relaxed));
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    hasher.write_u64(nanos);
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deterministic_names_are_stable_and_valid() {
        let a = AppendedSectionNames::deterministic();
        assert_eq!(a, AppendedSectionNames::deterministic());
        a.validate().expect("deterministic names are valid");
    }

    #[test]
    fn random_names_differ_and_are_valid() {
        let a = AppendedSectionNames::random();
        let b = AppendedSectionNames::random();
        assert_ne!(a, b);
        a.validate().expect("random names are valid");
        assert!(
            a.code.starts_with(".text.") && a.writable.starts_with(".data."),
            "{a:?}"
        );
        assert!(
            a.macho_segment.starts_with("__") && a.macho_segment.len() <= MACHO_NAME_MAX,
            "{a:?}"
        );
        assert!(
            a.pe_code.starts_with('.') && a.pe_code.len() == PE_NAME_MAX,
            "{a:?}"
        );
    }

    #[test]
    fn validate_rejects_overlong_macho_names() {
        let mut names = AppendedSectionNames::random();
        names.macho_segment = "__SEVENTEEN_BYTES".to_string();
        assert!(names.validate().is_err());
        let mut names = AppendedSectionNames::random();
        names.pe_code = ".ninechr".to_string() + "s";
        assert!(names.validate().is_err());
    }
}
