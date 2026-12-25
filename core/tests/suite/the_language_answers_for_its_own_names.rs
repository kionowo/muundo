//! `Some(x)` is a call, and no tree declares it.
//!
//! Rust's prelude answers for a closed list of names — the variant constructors
//! and the macros every file uses. A call to one is not a call this analysis
//! failed to place, and saying `outside` is proof rather than a guess: a tree
//! that defines its own `Some` declares one, and then the rule does not fire.
//! Measured against clap: the share of its calls carrying any answer goes from
//! 52.0 % to 55.3 %.
//!
//! The same proof holds for Go's predeclared functions, Kotlin's default
//! imports, a JavaScript test runner's globals, ArkUI's, and C#'s operators
//! written like a call — each list in `core/data/builtins/`. Java needs no
//! list: a bare call there is a method, and a tree that declares none of
//! that name has none for it to reach.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-prelude-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// Every answer muundo gave on one line of one file.
fn at(report: &muundo_core::models::AnalysisReport, file: &str, line: u32) -> String {
    report
        .call_edges
        .iter()
        .filter(|e| e.file_path == file && e.line_number == line)
        .map(|e| format!("{} [{:?}]", e.callee, e.resolution))
        .collect::<Vec<_>>()
        .join(",")
}

/// The analysis of `files`, written under a fresh directory.
fn analysed(files: &[(&str, &str)]) -> (PathBuf, muundo_core::models::AnalysisReport) {
    let dir = scratch();
    for (path, text) in files {
        let path = dir.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).expect("dir");
        std::fs::write(path, text).expect("write");
    }
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    (dir, report)
}

/// Whether the call to `callee` on `line` of `file` was answered `outside`.
fn left(report: &muundo_core::models::AnalysisReport, file: &str, line: u32, callee: &str) -> bool {
    let answered = at(report, file, line);
    assert!(
        answered.contains(callee),
        "no call to {callee} at {file}:{line}: {answered}"
    );
    answered.contains(&format!("{callee} [Some(Outside)]"))
}

#[test]
fn gos_predeclared_functions_are_the_languages_unless_a_package_declares_one() {
    let (dir, report) = analysed(&[
        ("a/a.go", "package a\n\nfunc Size(xs []int) int {\n\treturn len(xs)\n}\n"),
        (
            "b/b.go",
            "package b\n\nfunc cap(n int) int { return n }\n\nfunc Top(n int) int {\n\treturn cap(n)\n}\n",
        ),
    ]);
    assert!(left(&report, "a/a.go", 4, "len"));
    assert!(!left(&report, "b/b.go", 6, "cap"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_test_runners_globals_and_kotlins_default_imports_leave_the_tree() {
    let (dir, report) = analysed(&[
        (
            "test/a.test.js",
            "describe('a', () => {\n  it('b', () => {});\n});\n",
        ),
        (
            "src/A.kt",
            "package a\n\nfun names(): List<String> = listOf(\"a\")\n",
        ),
        ("build.gradle.kts", "plugins {}\nval xs = listOf(\"a\")\n"),
    ]);
    assert!(left(&report, "test/a.test.js", 1, "describe"));
    assert!(left(&report, "test/a.test.js", 2, "it"));
    assert!(left(&report, "src/A.kt", 3, "listOf"));
    // A GRADLE SCRIPT runs its lambdas with the project as `this`.
    assert!(!left(&report, "build.gradle.kts", 2, "listOf"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_java_bare_call_no_method_of_the_tree_is_named_after_leaves_it() {
    let (dir, report) = analysed(&[(
        "src/test/java/a/ATest.java",
        "package a;\n\nimport static org.junit.Assert.*;\n\n\
             class ATest {\n\
             \x20   void t() {\n\
             \x20       assertTrue(check());\n\
             \x20       StringBuilder b = new StringBuilder();\n\
             \x20   }\n\
             \x20   boolean check() { return true; }\n}\n",
    )]);
    let test = "src/test/java/a/ATest.java";
    assert!(left(&report, test, 7, "assertTrue"));
    assert!(!left(&report, test, 7, "check"));
    assert!(left(&report, test, 8, "StringBuilder"));
    let _ = std::fs::remove_dir_all(&dir);
}

/// A prelude name the tree does not shadow left the tree; one it does has not.
#[test]
fn rusts_prelude_is_answered_unless_the_tree_shadows_it() {
    let dir = scratch();
    std::fs::create_dir_all(dir.join("src")).expect("src");
    std::fs::write(
        dir.join("src/lib.rs"),
        "pub fn wrap(v: u8) -> Option<u8> {\n    Some(v)\n}\n\n\
         pub fn shout() -> String {\n    format(\"x\")\n}\n\n\
         fn format(s: &str) -> String {\n    s.to_string()\n}\n",
    )
    .expect("write");

    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");

    assert!(
        at(&report, "src/lib.rs", 2).contains("Outside"),
        "the prelude answers for `Some`: {}",
        at(&report, "src/lib.rs", 2),
    );
    // AND NOT WHERE THE TREE DECLARES ONE. This crate writes its own `format`,
    // so the proof is gone and the call must resolve in the tree instead.
    assert!(
        !at(&report, "src/lib.rs", 6).contains("Outside"),
        "the tree declares format: {}",
        at(&report, "src/lib.rs", 6),
    );
    let _ = std::fs::remove_dir_all(&dir);
}
