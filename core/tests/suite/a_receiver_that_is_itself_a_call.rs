//! `parseString(json).getAsJsonArray()` — the receiver is a call, and the
//! declaration it reached says what it returns.
//!
//! This was the largest thing muundo could not name: 1 131 of the 1 375 calls
//! gson writes that it left unplaced. Reading the declared return type closes
//! it without inferring anything — the type is written in the source, on the
//! declaration, exactly as a parameter's type is.
//!
//! Measured against javac on gson: 9 670 calls placed becomes 10 356, with the
//! same two wrong targets. Against Go's own call graph on cobra, 383 becomes
//! 675 — Go writes the type of every parameter, which it had never been asked
//! for.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-chain-{}-{}",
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

/// Every callee muundo named in one file, by line.
fn callees(report: &muundo_core::models::AnalysisReport, file: &str) -> Vec<(u32, String)> {
    report
        .call_edges
        .iter()
        .filter(|e| e.file_path == file)
        .map(|e| (e.line_number, e.callee.clone()))
        .collect()
}

#[test]
fn java_follows_what_the_first_call_returns() {
    let dir = scratch();
    std::fs::write(
        dir.join("Inner.java"),
        "package p;\npublic class Inner {\n  public int deep() { return 1; }\n}\n",
    )
    .expect("write");
    std::fs::write(
        dir.join("Outer.java"),
        "package p;\npublic class Outer {\n  public Inner make() { return new Inner(); }\n}\n",
    )
    .expect("write");
    std::fs::write(
        dir.join("Use.java"),
        "package p;\npublic class Use {\n  int go(Outer o) { return o.make().deep(); }\n}\n",
    )
    .expect("write");

    let found = callees(&report_of(&dir), "Use.java");
    assert!(
        found.contains(&(3, "Inner.java::Inner::deep".to_string())),
        "the second link is on what the first one returns: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// And a chain written DOWN THE PAGE is the same chain: each link is recorded
/// on the line its own name is on.
#[test]
fn a_chain_written_down_the_page_is_followed_too() {
    let dir = scratch();
    std::fs::write(
        dir.join("Builder.java"),
        "package p;\npublic class Builder {\n\
         \x20 public Builder with() { return this; }\n\
         \x20 public Made create() { return new Made(); }\n}\n",
    )
    .expect("write");
    std::fs::write(
        dir.join("Made.java"),
        "package p;\npublic class Made { public int run() { return 1; } }\n",
    )
    .expect("write");
    std::fs::write(
        dir.join("Use.java"),
        "package p;\npublic class Use {\n  int go() {\n    return new Builder()\n\
         \x20       .with()\n        .create()\n        .run();\n  }\n}\n",
    )
    .expect("write");

    let found = callees(&report_of(&dir), "Use.java");
    assert!(
        found.contains(&(7, "Made.java::Made::run".to_string())),
        "three links down the page: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Go writes the type of every parameter and every receiver, and had never
/// been asked for either.
#[test]
fn go_reads_the_types_it_writes() {
    let dir = scratch();
    std::fs::write(
        dir.join("a.go"),
        "package main\n\n\
         type Inner struct{}\n\n\
         func (i Inner) Deep() int { return 1 }\n\n\
         type Outer struct{}\n\n\
         func (o Outer) Make() Inner { return Inner{} }\n\n\
         func Go(o Outer) int { return o.Make().Deep() }\n",
    )
    .expect("write");

    let found = callees(&report_of(&dir), "a.go");
    assert!(
        found.contains(&(11, "a.go::Outer::Make".to_string())),
        "the parameter's written type places the first link: {found:?}",
    );
    assert!(
        found.contains(&(11, "a.go::Inner::Deep".to_string())),
        "what it returns places the second: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `var made = new Reader()` writes its type after the `=`, in Java as in C#.
#[test]
fn java_var_reads_the_construction() {
    let dir = scratch();
    std::fs::write(
        dir.join("Reader.java"),
        "package p;\npublic class Reader { public int value() { return 2; } }\n",
    )
    .expect("write");
    std::fs::write(
        dir.join("Writer.java"),
        "package p;\npublic class Writer { public int value() { return 1; } }\n",
    )
    .expect("write");
    std::fs::write(
        dir.join("Use.java"),
        "package p;\npublic class Use {\n\
         \x20 int go() { var made = new Reader(); return made.value(); }\n}\n",
    )
    .expect("write");

    let found = callees(&report_of(&dir), "Use.java");
    assert!(
        found.contains(&(3, "Reader.java::Reader::value".to_string())),
        "the type the construction names, not the other one: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `raw as Opts` writes the type where a literal cannot carry an annotation.
#[test]
fn typescript_reads_an_as_assertion() {
    let dir = scratch();
    std::fs::write(
        dir.join("a.ts"),
        "export interface Opts { parseJson(text: string): number; }\n\
         export class Other { parseJson(text: string): number { return 2; } }\n\
         export function go(raw: unknown): number {\n\
         \x20 const opts = raw as Opts;\n\
         \x20 return opts.parseJson(\"x\");\n\
         }\n",
    )
    .expect("write");

    let found = callees(&report_of(&dir), "a.ts");
    assert!(
        found.contains(&(5, "a.ts::Opts::parseJson".to_string())),
        "the asserted type, not the other class: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}
