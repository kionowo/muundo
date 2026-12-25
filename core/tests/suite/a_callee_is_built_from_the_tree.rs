//! A callee is built from the parts the tree gives, not from its source span.
//!
//! An extractor used to record `node_text` — the raw span — so a chain written
//! across lines arrived with its newlines and its indentation inside it, and a
//! pass in the analyzer took them back out by scanning characters. That pass
//! glued `new ArrayList` into `newArrayList` and lost 3 278 of gson's resolved
//! edges before a guard was added to undo the damage.
//!
//! The tree says where the parts are, so nothing has to be classified. What this
//! file pins is the one rule and the one exception:
//!
//! * a node is split into its children only when they cover every byte of it
//!   apart from whitespace — a raw string's delimiters belong to no child, and
//!   splitting that one loses them;
//! * where two WORDS would run together, one space goes back.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-callee-text-{}-{}",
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
    std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
    std::fs::write(path, body).expect("write");
}

/// Every callee muundo wrote, whatever it resolved to.
fn callees(dir: &Path) -> Vec<String> {
    muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.to_path_buf(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds")
    .call_edges
    .iter()
    .map(|e| e.callee.clone())
    .collect()
}

/// A chain written across lines is one path, with no whitespace in it.
#[test]
fn a_chain_across_lines_carries_no_whitespace() {
    let dir = scratch();
    put(
        &dir,
        "lib.rs",
        "pub fn go(names: Vec<String>) -> usize {\n\
         \x20   names\n\
         \x20       .iter()\n\
         \x20       .count()\n\
         }\n",
    );

    let found = callees(&dir);
    assert!(
        found.iter().any(|c| c == "names.iter"),
        "the receiver survives the line break: {found:?}",
    );
    assert!(
        found.iter().all(|c| !c.contains(char::is_whitespace)),
        "no callee carries whitespace: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Two WORDS keep one space between them.
///
/// `new ArrayList` is two words, and running them together made `newArrayList` —
/// a name nothing declares.
#[test]
fn two_words_keep_one_space() {
    let dir = scratch();
    put(
        &dir,
        "Main.java",
        "import java.util.ArrayList;\n\
         \n\
         class Main {\n\
         \x20 Object go() {\n\
         \x20   return new ArrayList<String>();\n\
         \x20 }\n\
         }\n",
    );

    // The edge RESOLVES here, so what this pins is the absence of the glued
    // form — the shape that named nothing and cost gson 3 278 edges.
    let found = callees(&dir);
    assert!(
        found.iter().all(|c| !c.contains("newArrayList")),
        "the two words are never run together: {found:?}",
    );
    assert!(
        found.iter().any(|c| c.ends_with("ArrayList")),
        "and the call is still on that type: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A callee never begins inside a literal.
///
/// A raw string's delimiters belong to no child of it, so a node whose children
/// do not cover it is taken whole. Splitting one produced
/// `{"version":1,"snapshot.to_vec` — the `br#"` and the `"#` gone, and a callee
/// starting with a brace, which names nothing and is not a shape any rule
/// expects.
#[test]
fn a_callee_never_begins_inside_a_literal() {
    let dir = scratch();
    put(
        &dir,
        "lib.rs",
        "pub fn go() -> Vec<u8> {\n\
         \x20   br#\"{\"version\":1}\"#.to_vec()\n\
         }\n",
    );

    let found = callees(&dir);
    assert!(
        found
            .iter()
            .all(|c| !c.starts_with(['{', '}', '"', ',', ':'])),
        "no callee starts inside a literal: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A comment between two links does not become part of the path.
#[test]
fn a_comment_between_two_links_is_not_in_the_path() {
    let dir = scratch();
    put(
        &dir,
        "lib.rs",
        "pub fn go(names: Vec<String>) -> usize {\n\
         \x20   names\n\
         \x20       // count them\n\
         \x20       .len()\n\
         }\n",
    );

    let found = callees(&dir);
    assert!(
        found.iter().all(|c| !c.contains("count them")),
        "no comment in a callee: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}
