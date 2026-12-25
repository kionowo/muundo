//! `w.value(1)` where the source wrote `JsonWriter w` — that is evidence, not
//! a guess.
//!
//! muundo does not track what a name HOLDS, and it never will. But it does not
//! have to: Java writes the type in the declaration, two lines up, in a node
//! the parser already reads and used to throw away. A parameter, a local, a
//! field — the three shapes Java has.
//!
//! Measured against javac on gson: the calls muundo places go from 3 686 to
//! 8 748 of 11 044, with one wrong target. Against the same compiler on
//! caller→callee pairs, muundo goes from 43 % to 85 % and passes graft, which
//! reads 75 % and is contradicted six times more often.
//!
//! What it deliberately does NOT do: infer. A type this tree does not declare
//! reaches nothing, and a type declaring the name twice is an overload — which
//! needs the argument types, the line this engine does not cross. A `var`
//! writes no type on the declaration, and the source still writes one: on the
//! CALL that filled it, as a return type — `var w = make()` holds what `make`
//! declares it returns, the same reading Rust's `let` and Kotlin's `val` have
//! always had. Where that call is not declared either, there is nothing to
//! read, and muundo says so.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use muundo_core::models::CallResolution;

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-written-type-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// Two types with the same method name. Only the declaration tells them apart.
fn two_types(dir: &std::path::Path) {
    std::fs::write(
        dir.join("Writer.java"),
        "package p;\npublic class Writer {\n  public int value(int v) { return 1; }\n}\n",
    )
    .expect("write");
    std::fs::write(
        dir.join("Reader.java"),
        "package p;\npublic class Reader {\n  public int value(int v) { return 2; }\n}\n",
    )
    .expect("write");
}

#[test]
fn a_parameter_a_local_and_a_field_each_say_what_they_are() {
    let dir = scratch();
    two_types(&dir);
    std::fs::write(
        dir.join("Use.java"),
        "package p;\npublic class Use {\n\
         \x20 private Writer field;\n\
         \x20 int viaParameter(Reader given) { return given.value(1); }\n\
         \x20 int viaLocal() { Writer made = null; return made.value(2); }\n\
         \x20 int viaField() { return field.value(3); }\n}\n",
    )
    .expect("write");

    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");

    let at = |line: u32| -> String {
        report
            .call_edges
            .iter()
            .find(|e| e.file_path == "Use.java" && e.line_number == line)
            .map(|e| e.callee.clone())
            .unwrap_or_default()
    };
    assert_eq!(at(4), "Reader.java::Reader::value", "a parameter's type");
    assert_eq!(at(5), "Writer.java::Writer::value", "a local's type");
    assert_eq!(at(6), "Writer.java::Writer::value", "a field's type");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A `var` holds what the call that filled it declares it returns; a `var`
/// filled by a call nothing declares holds nothing muundo will name.
#[test]
fn no_written_type_is_still_no_answer() {
    let dir = scratch();
    two_types(&dir);
    std::fs::write(
        dir.join("Use.java"),
        "package p;\npublic class Use {\n\
         \x20 int go() { var read = make(); return read.value(1); }\n\
         \x20 int blind() { var guessed = mystery(); return guessed.value(2); }\n\
         \x20 Writer make() { return null; }\n}\n",
    )
    .expect("write");

    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");

    let at = |line: u32| -> &muundo_core::models::CallEdge {
        report
            .call_edges
            .iter()
            .find(|e| {
                e.file_path == "Use.java"
                    && e.line_number == line
                    && (e.callee.ends_with("value") || e.callee.ends_with(".value"))
            })
            .expect("the call is extracted")
    };
    assert_eq!(
        at(3).callee,
        "Writer.java::Writer::value",
        "`make` declares what it returns, and `var read = make()` holds that"
    );
    assert_ne!(
        at(4).resolution,
        Some(CallResolution::InTree),
        "`mystery` is declared nowhere, so there is nothing to read: {}",
        at(4).callee
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Rust writes its types the same way, and gets the same answer.
///
/// A parameter (`a: &Bar`), a typed `let`, and a struct's field — the field
/// reaching its whole FILE, because a struct and the `impl` that uses it live
/// together in every Rust codebase measured here. `let q = other();` writes no
/// type and still says nothing.
///
/// Against rustc on clap_builder, the calls muundo places go from 795 to
/// 1 356 of 3 569, and on caller→callee pairs from 36 % to 58 % — past
/// graft's 53 %, with 91 answers the compiler contradicts against its 430.
#[test]
fn rust_reads_a_parameter_a_let_and_a_field() {
    let dir = scratch();
    std::fs::write(
        dir.join("writer.rs"),
        "pub struct Writer;\nimpl Writer {\n    pub fn value(&self, v: i32) -> i32 { 1 }\n}\n",
    )
    .expect("write");
    std::fs::write(
        dir.join("reader.rs"),
        "pub struct Reader;\nimpl Reader {\n    pub fn value(&self, v: i32) -> i32 { 2 }\n}\n",
    )
    .expect("write");
    std::fs::write(
        dir.join("use.rs"),
        "use crate::writer::Writer;\nuse crate::reader::Reader;\n\n\
         pub struct Holder {\n    held: Writer,\n}\n\n\
         impl Holder {\n\
         \x20   pub fn via_parameter(&self, given: &Reader) -> i32 { given.value(1) }\n\
         \x20   pub fn via_let(&self) -> i32 { let made: Writer = Writer; made.value(2) }\n\
         \x20   pub fn via_field(&self) -> i32 { self.held.value(3) }\n\
         \x20   pub fn via_nothing(&self) -> i32 { let q = make(); q.value(4) }\n}\n",
    )
    .expect("write");

    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");

    let at = |line: u32| -> String {
        report
            .call_edges
            .iter()
            .filter(|e| e.file_path == "use.rs" && e.line_number == line)
            .find(|e| e.callee.ends_with("value"))
            .map(|e| e.callee.clone())
            .unwrap_or_default()
    };
    assert_eq!(at(9), "reader.rs::Reader::value", "a parameter's type");
    assert_eq!(at(10), "writer.rs::Writer::value", "a typed let");
    assert_eq!(at(11), "writer.rs::Writer::value", "a field's type");
    assert_ne!(
        at(12),
        "writer.rs::Writer::value",
        "`let q = make()` writes no type, so there is nothing to read"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
