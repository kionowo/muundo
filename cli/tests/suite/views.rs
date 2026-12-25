//! `analyze --fields` answers with a view, and the view says what it is not.
//!
//! The failure this guards against is the quiet one: a caller asks for a
//! smaller answer, receives `call_edges: []`, and reads it as "this tree makes
//! no calls". Every test here checks a statement the document makes about
//! itself, not just the bytes it saved.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

const BIN: &str = env!("CARGO_BIN_EXE_muundo");

/// A throwaway directory that belongs to exactly this call.
fn scratch(tag: &str) -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-view-{tag}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// A tree with one call in it, so an empty `call_edges` would be a lie.
fn tree() -> PathBuf {
    let dir = scratch("tree");
    std::fs::write(
        dir.join("m.py"),
        "def helper():\n    return 1\n\n\ndef run():\n    return helper()\n",
    )
    .unwrap();
    dir
}

/// Run analyze with extra flags; return (exit_ok, parsed envelope).
fn analyze(root: &Path, flags: &[&str]) -> (bool, serde_json::Value) {
    let out = Command::new(BIN)
        .args(["analyze", "--root"])
        .arg(root)
        .args(["--output", "json"])
        .args(flags)
        .output()
        .expect("run analyze");
    let envelope = serde_json::from_slice(&out.stdout)
        .or_else(|_| serde_json::from_slice(&out.stderr))
        .unwrap_or(serde_json::json!({}));
    (out.status.success(), envelope)
}

#[test]
fn a_view_omits_by_name_rather_than_by_silence() {
    let dir = tree();
    let (ok, out) = analyze(&dir, &["--fields", "entities"]);
    assert!(ok, "a view is an answer: {out}");
    let data = &out["data"];

    assert!(
        data.get("call_edges").is_none(),
        "an omitted family must not appear at all: {data}",
    );
    let omitted = data["view"]["omitted"].as_array().expect("omitted");
    assert!(
        omitted.iter().any(|f| f == "calls"),
        "and the view names it: {data}",
    );
    assert_eq!(data["view"]["selected"], serde_json::json!(["entities"]));
    assert!(
        data["entities"].as_array().expect("entities").len() >= 2,
        "the selected family is there: {data}",
    );

    // The control: the same tree, asked in full, does have the calls. Without
    // this the test above would pass against an engine that found none.
    let (_, full) = analyze(&dir, &[]);
    assert!(
        !full["data"]["call_edges"]
            .as_array()
            .expect("call_edges")
            .is_empty(),
        "the tree really does make a call: {}",
        full["data"]["call_edges"],
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_view_carries_the_snapshot_it_was_cut_from() {
    let dir = tree();
    let (_, full) = analyze(&dir, &[]);
    let id = full["data"]["snapshot_id"].as_str().expect("an id");
    let (_, view) = analyze(&dir, &["--fields", "calls"]);
    assert_eq!(
        view["data"]["view"]["of"], id,
        "a claim in a view has to lead back to a verifiable report: {view}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_cut_collection_says_what_it_kept_and_what_there_was() {
    let dir = tree();
    let (ok, out) = analyze(&dir, &["--fields", "entities", "--max-items", "1"]);
    assert!(ok, "{out}");
    assert_eq!(
        out["data"]["entities"].as_array().expect("entities").len(),
        1
    );
    let truncated = &out["data"]["view"]["truncated"][0];
    assert_eq!(truncated["field"], "entities");
    assert_eq!(truncated["kept"], 1);
    assert!(
        truncated["total"].as_u64().expect("total") >= 2,
        "the cut names the whole it came from: {out}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_view_still_says_what_the_analysis_could_not_do() {
    let dir = scratch("skipped");
    std::fs::write(dir.join("m.py"), "def f():\n    return 1\n").unwrap();
    // A file the walk admits and the parse cannot read: it must appear in
    // every view, whatever was selected.
    std::fs::write(dir.join("broken.py"), [0xff, 0xfe, 0x00, 0x41]).unwrap();

    for fields in ["entities", "calls", "metadata"] {
        let (_, out) = analyze(&dir, &["--fields", fields, "--max-items", "0"]);
        assert!(
            !out["data"]["skipped_files"]
                .as_array()
                .expect("skipped_files")
                .is_empty(),
            "a view dropped the one thing it may never drop ({fields}): {out}",
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_misspelled_family_is_refused_before_the_walk() {
    let dir = tree();
    let (ok, out) = analyze(&dir, &["--fields", "callers"]);
    assert!(!ok, "a name that is not a family is a refusal: {out}");
    assert_eq!(out["reason"], "invalid_request", "{out}");
    assert!(
        out["error"].as_str().expect("error").contains("calls"),
        "the refusal lists what exists: {out}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn max_items_without_fields_is_refused() {
    let dir = tree();
    let (ok, out) = analyze(&dir, &["--max-items", "5"]);
    assert!(
        !ok,
        "a cut with nothing to cut would silently shorten the full report: {out}",
    );
    assert_eq!(out["reason"], "invalid_request", "{out}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_default_answer_is_still_the_whole_report() {
    let dir = tree();
    let (ok, out) = analyze(&dir, &[]);
    assert!(ok);
    assert!(
        out["data"].get("view").is_none(),
        "a report is not a view, and must not grow a declaration: {out}",
    );
    assert!(out["data"]["call_edges"].is_array());
    let _ = std::fs::remove_dir_all(&dir);
}
