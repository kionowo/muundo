//! Two ordinary Kotlin lines muundo had no answer for.
//!
//! `val b = Thing.builder()` then `b.add(x)` — the name `add` is declared on a
//! nested class, and nothing said `b` held one. And `xs.toList()`, where
//! `toList` is an extension function written at file scope rather than a member
//! of `xs`. Measured against KotlinPoet: coverage 58.0 % -> 76.0 %.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-kotlin-bindings-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// Every callee muundo named on one line of one file.
fn at(report: &muundo_core::models::AnalysisReport, file: &str, line: u32) -> String {
    report
        .call_edges
        .iter()
        .filter(|e| e.file_path == file && e.line_number == line)
        .map(|e| e.callee.clone())
        .collect::<Vec<_>>()
        .join(",")
}

/// Analyse a tree that only this test wrote.
fn analysed(dir: &Path, name: &str, body: &str) -> muundo_core::models::AnalysisReport {
    std::fs::write(dir.join(name), body).expect("write");
    muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.to_path_buf(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds")
}

/// `val x = f()` says what `x` holds, and the calls on `x` follow from it.
#[test]
fn a_val_holds_what_the_call_returned() {
    let dir = scratch();
    let report = analysed(
        &dir,
        "a.kt",
        "class Thing {\n\
         \x20   class Builder {\n\
         \x20       fun add(v: Int): Builder = this\n\
         \x20       fun build(): Thing = Thing()\n\
         \x20   }\n\
         \x20   companion object {\n\
         \x20       fun builder(): Builder = Builder()\n\
         \x20   }\n\
         }\n\
         \n\
         fun make(): Thing {\n\
         \x20   val b = Thing.builder()\n\
         \x20   b.add(1)\n\
         \x20   return b.build()\n\
         }\n",
    );
    assert!(
        at(&report, "a.kt", 13).contains("Builder::add"),
        "line 13: {}",
        at(&report, "a.kt", 13),
    );
    assert!(
        at(&report, "a.kt", 14).contains("Builder::build"),
        "line 14: {}",
        at(&report, "a.kt", 14),
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// An extension function is written at file scope and called on a receiver.
/// Declared exactly once there, it is the only thing the call can reach.
#[test]
fn an_extension_function_is_found_at_file_scope() {
    let dir = scratch();
    let report = analysed(
        &dir,
        "b.kt",
        "fun List<Int>.doubled(): List<Int> = map { it * 2 }\n\
         \n\
         fun go(xs: List<Int>): List<Int> {\n\
         \x20   return xs.doubled()\n\
         }\n",
    );
    assert!(
        at(&report, "b.kt", 4).contains("doubled"),
        "line 4: {}",
        at(&report, "b.kt", 4),
    );
    let _ = std::fs::remove_dir_all(&dir);
}
