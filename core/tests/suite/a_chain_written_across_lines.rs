//! A long chain is formatted across lines, and it used to lose its receiver.
//!
//! `self.names\n    .iter()` reached the resolver as the bare word `iter`,
//! which every receiver rule refuses on purpose — a bare name may reach
//! anything a language makes visible. Half the calls of clap carrying no answer
//! at all were shaped like that.
//!
//! The second rule here is what the receiver then buys: a field typed
//! `Vec<String>` belongs to `Vec`, and this tree declares no `Vec`, so the call
//! left it. Measured: gson 86.7 % -> 92.9 % of its calls carry an answer,
//! cobra's coverage 86.5 % -> 87.7 % at precision 1.000.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-chain-lines-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// Every callee muundo named, with the answer it carries.
fn answers(dir: &Path, name: &str, body: &str) -> Vec<(String, String)> {
    std::fs::write(dir.join(name), body).expect("write");
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.to_path_buf(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    report
        .call_edges
        .iter()
        .map(|e| (e.callee.clone(), format!("{:?}", e.resolution)))
        .collect()
}

/// The receiver survives the line break, and the type it was given answers.
#[test]
fn the_receiver_survives_the_line_break() {
    let dir = scratch();
    let found = answers(
        &dir,
        "a.rs",
        "pub struct Holder {\n\
         \x20   names: Vec<String>,\n\
         }\n\
         \n\
         impl Holder {\n\
         \x20   pub fn first(&self) -> Option<&String> {\n\
         \x20       self.names\n\
         \x20           .iter()\n\
         \x20           .next()\n\
         \x20   }\n\
         }\n",
    );
    assert!(
        found.contains(&("self.names.iter".to_string(), "Some(Outside)".to_string())),
        "the chain keeps its receiver and `Vec` is not ours: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A space BETWEEN TWO WORDS is load-bearing and stays.
///
/// `new Thing()\n  .go()` must not become `newThing().go`. Gluing them cost
/// 3 278 of gson's resolved edges in one run, because a construction stopped
/// looking like one.
#[test]
fn two_words_keep_the_space_between_them() {
    let dir = scratch();
    let found = answers(
        &dir,
        "b.ts",
        "export class Thing {\n\
         \x20 go(): number { return 1; }\n\
         }\n\
         \n\
         export function use(): number {\n\
         \x20 return new Thing()\n\
         \x20   .go();\n\
         }\n",
    );
    assert!(
        found.iter().any(|(callee, _)| callee.contains("Thing")
            && !callee.contains("newThing")
            && callee.ends_with("go")),
        "the construction is still two words: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A field whose type this tree DOES declare is not answered `outside`.
#[test]
fn a_type_the_tree_declares_is_left_alone() {
    let dir = scratch();
    let found = answers(
        &dir,
        "c.rs",
        "pub struct Inner;\n\
         \n\
         impl Inner {\n\
         \x20   pub fn go(&self) -> u8 {\n\
         \x20       1\n\
         \x20   }\n\
         }\n\
         \n\
         pub struct Outer {\n\
         \x20   held: Inner,\n\
         }\n\
         \n\
         impl Outer {\n\
         \x20   pub fn run(&self) -> u8 {\n\
         \x20       self.held.go()\n\
         \x20   }\n\
         }\n",
    );
    assert!(
        found
            .iter()
            .any(|(callee, answer)| callee.ends_with("Inner::go") && answer == "Some(InTree)"),
        "the tree declares `Inner`, so the call lands here: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}
