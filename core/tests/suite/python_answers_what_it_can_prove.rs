//! Two ordinary Python lines muundo had no answer for.
//!
//! `len(x)` reaches the interpreter, and `import pkg` then `pkg.helper()`
//! reaches a package that re-exports its parts. Measured against click's own
//! run: 863 calls placed becomes 2 186, and the share of ALL its calls carrying
//! any answer goes from 46 % to 77 %.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-python-proof-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// Write one file, making the directories it needs.
fn put(dir: &Path, name: &str, body: &str) {
    let path = dir.join(name);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("parent dir");
    }
    std::fs::write(path, body).expect("write");
}

/// Every callee muundo named on one line of one file, with its answer.
fn at(report: &muundo_core::models::AnalysisReport, file: &str, line: u32) -> String {
    report
        .call_edges
        .iter()
        .filter(|e| e.file_path == file && e.line_number == line)
        .map(|e| format!("{} [{:?}]", e.callee, e.resolution))
        .collect::<Vec<_>>()
        .join(",")
}

/// Analyse a tree that only this test wrote.
fn analysed(dir: &Path) -> muundo_core::models::AnalysisReport {
    muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.to_path_buf(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds")
}

/// `import pkg` then `pkg.helper()` — the most ordinary line in Python, and it
/// reaches a package whose initializer declares nothing and re-exports
/// everything.
#[test]
fn a_package_that_gathers_its_parts_is_followed_through() {
    let dir = scratch();
    put(&dir, "pkg/util.py", "def helper(x):\n    return x\n");
    put(
        &dir,
        "pkg/__init__.py",
        "from .util import helper\n\n__all__ = [\"helper\"]\n",
    );
    put(
        &dir,
        "use.py",
        "import pkg\nfrom pkg import helper as aliased\n\n\ndef go():\n\
         \x20   pkg.helper(1)\n\
         \x20   aliased(2)\n",
    );

    let report = analysed(&dir);
    for line in [6, 7] {
        assert!(
            at(&report, "use.py", line).contains("pkg/util.py::helper"),
            "line {line}: {}",
            at(&report, "use.py", line),
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A built-in the tree does not shadow reaches the interpreter, and saying so
/// is proof: a tree that defines its own `len` declares one.
#[test]
fn a_builtin_the_tree_does_not_shadow_says_it_left() {
    let dir = scratch();
    put(
        &dir,
        "a.py",
        "def size(xs):\n    return len(xs)\n\n\ndef count(xs):\n    return sum(xs)\n",
    );
    put(
        &dir,
        "b.py",
        "def sum(xs):\n    return 0\n\n\ndef total(xs):\n    return sum(xs)\n",
    );

    let report = analysed(&dir);
    assert!(
        at(&report, "a.py", 2).contains("Outside"),
        "`len` reaches the interpreter: {}",
        at(&report, "a.py", 2),
    );
    // NOT WHERE THE FILE DECLARES ONE. `b.py` defines `sum`, and its own
    // call reaches it. `a.py` imports nothing from `b.py`: Python looks a bare
    // name up in the file, then the built-ins, so its `sum` is still the
    // interpreter's.
    assert!(
        !at(&report, "b.py", 6).contains("Outside"),
        "b.py:6 must not claim outside: {}",
        at(&report, "b.py", 6),
    );
    assert!(
        at(&report, "a.py", 6).contains("Outside"),
        "a.py:6 is the built-in: {}",
        at(&report, "a.py", 6),
    );
    let _ = std::fs::remove_dir_all(&dir);
}
