//! A file nested twenty thousand levels deep is a file anybody can hand the
//! analysis, and a recursive walk over it overflows a test thread's 2 MiB
//! stack and aborts the process — taking every other test of the binary with
//! it. `walk_own_scope` did, on parentheses, from October 13 to 17: the
//! library's unit tests after it never ran in a full suite. Each shape here
//! goes through the whole analysis, not the parse alone.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-deep-python-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// Analyse one file whole, and say whether it came back.
fn analysed(source: &str) -> bool {
    let dir = scratch();
    std::fs::write(dir.join("deep.py"), source).expect("write");
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    });
    let _ = std::fs::remove_dir_all(&dir);
    report.is_ok()
}

const DEPTH: usize = 20_000;

#[test]
fn nested_parentheses() {
    assert!(analysed(&format!(
        "x = {}1{}\n",
        "(".repeat(DEPTH),
        ")".repeat(DEPTH)
    )));
}

#[test]
fn nested_lists_assigned_to_a_name() {
    assert!(analysed(&format!(
        "table = {}1{}\n",
        "[".repeat(DEPTH),
        "]".repeat(DEPTH)
    )));
}

#[test]
fn a_subscript_of_a_subscript() {
    assert!(analysed(&format!("a = []\nx = a{}\n", "[0]".repeat(DEPTH))));
}
