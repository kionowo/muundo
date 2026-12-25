//! Fuzz the PARSE path — muundo's real attack surface.
//!
//! muundo ingests source code it does not control (any repository a caller
//! points it at). Every extractor slices the source by tree-sitter byte ranges
//! (`&source[node.byte_range()]`), indexes children, and does arithmetic on
//! positions — all of which panic on inputs a human reviewer will never think
//! to write: ranges landing mid-UTF-8-codepoint, truncated constructs, absurd
//! nesting, mixed scripts, lone surrogates in escapes.
//!
//! The target drives the REAL public entry point (`parse_file_with_options`)
//! through a temp file, so UTF-8 validation, size caps and the containment read
//! path are all exercised — not a bypassed in-memory shortcut.
//!
//! The first input byte selects the language so one corpus covers every grammar.
#![no_main]

use libfuzzer_sys::fuzz_target;
use std::sync::OnceLock;

use muundo_core::parser::{parse_file_with_options, ParseOptions};

const EXTS: &[&str] = &[
    "py", "js", "ts", "tsx", "rs", "go", "java", "cs", "c", "cpp", "adb", "kt", "yaml",
];

fuzz_target!(|data: &[u8]| {
    if data.is_empty() {
        return;
    }
    let ext = EXTS[data[0] as usize % EXTS.len()];
    let body = &data[1..];

    // ONE temp dir for the whole campaign, reused across iterations: creating
    // and removing a directory per execution dominated the runtime (~187
    // exec/s). Reusing it keeps the real on-disk read path while spending the
    // budget on coverage instead of on mkdir/rmdir syscalls.
    static DIR: OnceLock<Option<tempfile::TempDir>> = OnceLock::new();
    let Some(dir) = DIR.get_or_init(|| tempfile::tempdir().ok()) else {
        return;
    };
    // One fixed path per extension, truncated on each write.
    let path = dir.path().join(format!("fuzz.{ext}"));
    if std::fs::write(&path, body).is_err() {
        return;
    }

    // A parse ERROR is a fine outcome (non-UTF-8, over-cap, unparseable);
    // a PANIC is not — that is what this target hunts.
    let _ = parse_file_with_options(&path, ParseOptions::default());
});
