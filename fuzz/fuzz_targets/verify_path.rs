//! Fuzz report-path VALIDATION — separately from report deserialization
//! (`verify_report` covers that half).
//!
//! `muundo verify` validates every report-referenced path with
//! `verify_path::check_verification_path` BEFORE any open(2): containment
//! under the verification root, existence, symlink refusal, regular-file
//! type. The report is untrusted, so this function receives arbitrary
//! attacker-chosen path bytes; it must be total — no panic, no hang — for
//! any input, including embedded NULs handled by `Path`, `..` chains,
//! overlong components, and non-UTF-8-ish edge sequences that survive the
//! str conversion.
//!
//! Read-only filesystem probes (canonicalize/stat) are intentional: that IS
//! the code under test. Nothing is opened, created, or written.
#![no_main]

use libfuzzer_sys::fuzz_target;
use std::path::Path;

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    let candidate = Path::new(text);
    // Absolute root (always resolvable) and relative root (resolves against
    // the fuzzer's cwd) — both must be handled without panicking.
    let _ = muundo_core::verify_path::check_verification_path(candidate, &std::env::temp_dir());
    let _ = muundo_core::verify_path::check_verification_path(candidate, Path::new("."));
});
