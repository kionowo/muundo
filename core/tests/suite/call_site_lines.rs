//! A call's line is where its NAME is written, and a macro's contents are code.
//!
//! Both found by the rustc oracle (`scripts/corpus_rust.py`), which compares
//! muundo with what the compiler compiled BY FILE AND LINE. On `clap_builder`,
//! 3 569 compiled call sites: the two fixes below took the sites muundo
//! appeared to miss from 719 to 36, and precision from 0.871 to 0.908.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch(tag: &str) -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-callline-{tag}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// Analyse one file and return (callee, line) for every call edge.
///
/// The callee is reduced to its own leaf on BOTH separators. What this test is
/// about is the LINE, and the first link of a chain written across lines now
/// keeps the receiver the source wrote — `x.trim`, where it used to arrive as
/// the bare word `trim`.
fn lines_of(dir: &std::path::Path, name: &str, body: &str) -> Vec<(String, u32)> {
    std::fs::write(dir.join(name), body).unwrap();
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.to_path_buf(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    report
        .call_edges
        .iter()
        .map(|e| {
            (
                e.callee
                    .rsplit("::")
                    .next()
                    .unwrap_or("")
                    .rsplit('.')
                    .next()
                    .unwrap_or("")
                    .to_string(),
                e.line_number,
            )
        })
        .collect()
}

#[test]
fn every_call_in_a_chain_is_reported_on_its_own_line() {
    // One call expression starts at the RECEIVER, so a twenty-line builder
    // chain reported twenty calls at one line — 525 of the 719 sites the
    // compiler had and muundo appeared to miss.
    let dir = scratch("chain");
    let found = lines_of(
        &dir,
        "m.rs",
        "pub fn chained(x: &str) -> usize {\n    x\n        .trim()\n        .to_string()\n        .len()\n}\n",
    );
    for (name, line) in [("trim", 3), ("to_string", 4), ("len", 5)] {
        assert!(
            found.contains(&(name.to_string(), line)),
            "`{name}` is written on line {line}: {found:?}",
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_call_written_inside_a_macro_is_a_call() {
    // tree-sitter hands a macro's arguments back as an unparsed token tree, so
    // `format!("{}", helper())` produced NO edge at all — and `format!`,
    // `write!`, `assert!` and `vec!` are everywhere in Rust.
    let dir = scratch("macro");
    let found = lines_of(
        &dir,
        "m.rs",
        "pub fn helper() -> String { String::from(\"x\") }\n\n\
         pub fn inside(v: &str) -> String {\n    format!(\"{}{}\", helper(), v)\n}\n\n\
         pub fn listed() -> Vec<String> {\n    vec![helper(), helper()]\n}\n",
    );
    assert!(
        found.contains(&("helper".to_string(), 4)),
        "the call inside `format!` is on line 4: {found:?}",
    );
    assert_eq!(
        found
            .iter()
            .filter(|(n, l)| n == "helper" && *l == 8)
            .count(),
        2,
        "and `vec!` holds two of them on line 8: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_macro_rules_template_is_not_read_as_code() {
    // Its body is a TEMPLATE full of `$name` metavariables. The calls in it are
    // not calls anybody made, and re-parsing it would invent edges from a
    // pattern.
    let dir = scratch("template");
    let found = lines_of(
        &dir,
        "m.rs",
        "pub fn helper() -> i32 { 1 }\n\n\
         macro_rules! twice {\n    ($f:ident) => {\n        $f() + helper()\n    };\n}\n",
    );
    assert!(
        !found.iter().any(|(_, line)| *line == 5),
        "nothing is read out of the template body: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}
