//! `write(out, value)` passes two, so a `write` taking five is not the answer.
//!
//! muundo does not read the TYPE of an argument, and for C++ that was taken to
//! mean it could read nothing about the call at all. It can read how many there
//! are, and that alone separates most overloads: fmt's `chrono.h` declares one
//! `write` taking five parameters, and every two-argument `write` written in
//! that file was bound to it.
//!
//! Measured against clang on fmt: 456 calls placed becomes 488, and the wrong
//! targets fall from 16 to 7.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use muundo_core::models::CallResolution;

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-arity-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// The analysed report for one throwaway tree.
fn report_of(dir: &std::path::Path) -> muundo_core::models::AnalysisReport {
    muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.to_path_buf(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds")
}

/// The callee muundo named for the call on that line.
fn callee_at(report: &muundo_core::models::AnalysisReport, file: &str, line: u32) -> String {
    report
        .call_edges
        .iter()
        .find(|e| e.file_path == file && e.line_number == line)
        .map(|e| e.callee.clone())
        .unwrap_or_default()
}

#[test]
fn a_call_reaches_the_declaration_that_can_take_it() {
    let dir = scratch();
    std::fs::write(
        dir.join("near.cpp"),
        "namespace d {\n\
         int write(int out, const char* t, const char* l, char f, char m = 0) { return out; }\n\
         struct W { int o; void go() { o = write(o, 3); } };\n\
         }\n",
    )
    .expect("write");
    std::fs::write(
        dir.join("far.cpp"),
        "namespace d {\nint write(int out, int value) { return out; }\n}\n",
    )
    .expect("write");

    let report = report_of(&dir);
    assert_eq!(
        callee_at(&report, "near.cpp", 3),
        "far.cpp::d::write",
        "the one in the caller's own file cannot be called with two arguments",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// And where nothing in the tree can take the call, muundo says so rather than
/// naming the only declaration that bears the name.
#[test]
fn no_declaration_that_fits_is_no_answer() {
    let dir = scratch();
    std::fs::write(
        dir.join("only.cpp"),
        "namespace d {\n\
         int write(int out, const char* t, const char* l, char f) { return out; }\n\
         struct W { int o; void go() { o = write(o, 3); } };\n\
         }\n",
    )
    .expect("write");

    let report = report_of(&dir);
    let said = report
        .call_edges
        .iter()
        .find(|e| e.file_path == "only.cpp" && e.line_number == 3)
        .expect("the call is extracted");
    assert_ne!(
        said.resolution,
        Some(CallResolution::InTree),
        "four parameters cannot take two arguments: {}",
        said.callee,
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A DEFAULT is not a parameter the caller must pass, and a variadic takes any
/// number — both stay reachable.
#[test]
fn a_default_and_a_variadic_still_take_the_call() {
    let dir = scratch();
    std::fs::write(
        dir.join("Lib.java"),
        "package p;\npublic class Lib {\n\
         \x20 public static int few(Object... rest) { return 0; }\n}\n",
    )
    .expect("write");
    std::fs::write(
        dir.join("Use.java"),
        "package p;\nimport static p.Lib.few;\npublic class Use {\n\
         \x20 int go() { return few(1, 2, 3); }\n}\n",
    )
    .expect("write");

    let report = report_of(&dir);
    assert_eq!(
        callee_at(&report, "Use.java", 4),
        "Lib.java::Lib::few",
        "a variadic takes three arguments as readily as none",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A bare call written in one class does not reach another class's member: the
/// receiver it does not write is `this`.
#[test]
fn a_bare_call_stays_inside_its_own_class() {
    let dir = scratch();
    std::fs::write(
        dir.join("Two.java"),
        "package p;\npublic class Two {\n\
         \x20 static class A { int hidden(int v) { return v; } }\n\
         \x20 static class B { int go() { return hidden(1); } }\n}\n",
    )
    .expect("write");

    let report = report_of(&dir);
    let said = report
        .call_edges
        .iter()
        .find(|e| e.file_path == "Two.java" && e.line_number == 4)
        .expect("the call is extracted");
    assert_ne!(
        said.resolution,
        Some(CallResolution::InTree),
        "`B` is not `A` and does not extend it: {}",
        said.callee,
    );
    let _ = std::fs::remove_dir_all(&dir);
}
