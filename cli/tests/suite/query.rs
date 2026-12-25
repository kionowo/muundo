//! `muundo query` — one question, answered from a stored snapshot.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

const BIN: &str = env!("CARGO_BIN_EXE_muundo");

/// A throwaway directory that belongs to exactly this call.
fn scratch(tag: &str) -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-cli-query-{tag}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// A tree where `helper` is called twice and calls once, saved as `head`.
fn stored(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
    let dir = scratch(tag);
    let store = dir.join("store");
    let root = dir.join("tree");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join("m.py"),
        "def leaf():\n    return 0\n\n\n\
         def helper():\n    return leaf()\n\n\n\
         def one():\n    return helper()\n\n\n\
         def two():\n    return helper()\n",
    )
    .unwrap();
    let out = Command::new(BIN)
        .args(["snapshot", "save", "--root"])
        .arg(&root)
        .args(["--ref", "head", "--store"])
        .arg(&store)
        .output()
        .expect("run save");
    assert!(out.status.success(), "save failed: {out:?}");
    (dir, store, root)
}

/// Ask a query; return (exit_ok, envelope).
fn query(store: &Path, args: &[&str]) -> (bool, serde_json::Value) {
    let out = Command::new(BIN)
        .arg("query")
        .args(args)
        .arg("--store")
        .arg(store)
        .output()
        .expect("run query");
    let envelope = serde_json::from_slice(&out.stdout)
        .or_else(|_| serde_json::from_slice(&out.stderr))
        .unwrap_or(serde_json::json!({}));
    (out.status.success(), envelope)
}

/// THE QUESTION THE PRODUCT IS ABOUT, asked of a stored analysis.
#[test]
fn callers_answers_from_the_snapshot_and_says_where_it_stops() {
    let (dir, store, _root) = stored("callers");
    let (ok, out) = query(&store, &["callers", "helper"]);
    assert!(ok, "{out}");
    let data = &out["data"];

    let names: Vec<&str> = data["result"]
        .as_array()
        .expect("result")
        .iter()
        .map(|c| c["entity"].as_str().unwrap_or(""))
        .collect();
    assert_eq!(names.len(), 2, "{data}");
    assert!(
        names.contains(&"m.py::one") && names.contains(&"m.py::two"),
        "{data}"
    );
    assert!(
        data["of"].as_str().expect("of").len() == 64,
        "the answer names the snapshot it came from: {data}",
    );
    assert!(data["limits"].is_object(), "and where it stops: {data}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The other direction, from the same index.
#[test]
fn callees_walks_the_other_way() {
    let (dir, store, _root) = stored("callees");
    let (ok, out) = query(&store, &["callees", "helper"]);
    assert!(ok, "{out}");
    assert_eq!(
        out["data"]["result"][0]["entity"], "m.py::leaf",
        "{}",
        out["data"],
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A file's API: what it declares, in source order, without the bodies.
#[test]
fn file_answers_with_declarations_and_no_bodies() {
    let (dir, store, _root) = stored("file");
    let (ok, out) = query(&store, &["file", "m.py"]);
    assert!(ok, "{out}");
    let declarations = out["data"]["result"]["declarations"]
        .as_array()
        .expect("declarations");
    assert_eq!(declarations.len(), 4, "{}", out["data"]);
    assert_eq!(
        declarations[0]["name"], "leaf",
        "source order: {}",
        out["data"]
    );
    assert!(
        declarations[0].get("source_snippet").is_none()
            && declarations[0].get("body_features").is_none(),
        "an API is not a body: {}",
        declarations[0],
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The tree from above, with the resolution split that says how much of the
/// graph the numbers rest on.
#[test]
fn summary_counts_the_tree_and_names_its_hubs() {
    let (dir, store, _root) = stored("summary");
    let (ok, out) = query(&store, &["summary", "--top", "2"]);
    assert!(ok, "{out}");
    let result = &out["data"]["result"];
    assert_eq!(result["totals"]["entities"], 4, "{result}");
    assert_eq!(result["hubs"][0]["entity"], "m.py::helper", "{result}");
    assert!(
        result["totals"]["calls_by_resolution"]["in_tree"]
            .as_u64()
            .unwrap_or(0)
            > 0,
        "the classification travels with the count: {result}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A name nothing answers to is a refusal with a code, not an empty list.
#[test]
fn an_unknown_name_is_refused_rather_than_answered_emptily() {
    let (dir, store, _root) = stored("missing");
    let (ok, out) = query(&store, &["entity", "nothing_here"]);
    assert!(!ok, "{out}");
    assert_eq!(out["reason"], "entity_not_found", "{out}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// FRESHNESS IS THE CHEAP HALF, AND SAYS SO EVERY TIME.
#[test]
fn freshness_answers_and_names_what_it_cannot_see() {
    let (dir, store, root) = stored("fresh");

    let out = Command::new(BIN)
        .args(["query", "freshness", "--root"])
        .arg(&root)
        .arg("--store")
        .arg(&store)
        .output()
        .expect("run freshness");
    assert!(out.status.success(), "an untouched tree is fresh: {out:?}");
    let answer: serde_json::Value = serde_json::from_slice(&out.stdout).expect("JSON");
    assert_eq!(answer["data"]["fresh"], true, "{answer}");
    assert!(
        answer["data"]["caveat"]
            .as_str()
            .expect("a caveat")
            .contains("ADDED"),
        "a cheap check that hides what it skipped is worse than none: {answer}",
    );

    // Change a file: stale, and the exit code says so without parsing.
    std::fs::write(root.join("m.py"), "def leaf():\n    return 1\n").unwrap();
    let out = Command::new(BIN)
        .args(["query", "freshness", "--root"])
        .arg(&root)
        .arg("--store")
        .arg(&store)
        .output()
        .expect("run freshness");
    assert!(!out.status.success(), "a changed tree is not fresh");
    let answer: serde_json::Value = serde_json::from_slice(&out.stdout).expect("JSON");
    assert_eq!(answer["data"]["fresh"], false, "{answer}");
    assert_eq!(
        answer["data"]["changed"],
        serde_json::json!(["m.py"]),
        "{answer}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A cut answer says what it kept, here as everywhere.
#[test]
fn a_bounded_answer_declares_its_cut() {
    let (dir, store, _root) = stored("cut");
    let (ok, out) = query(&store, &["callers", "helper", "--max-items", "1"]);
    assert!(ok, "{out}");
    assert_eq!(out["data"]["result"].as_array().expect("result").len(), 1);
    assert_eq!(
        out["data"]["limits"]["truncated"][0]["total"], 2,
        "{}",
        out["data"]["limits"],
    );
    assert_eq!(out["data"]["limits"]["complete"], false);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A snapshot stored before indexes existed still answers — it pays once.
#[test]
fn a_snapshot_without_an_index_is_indexed_on_demand() {
    let (dir, store, _root) = stored("rebuild");
    // Delete the index the save wrote, leaving the report.
    for entry in std::fs::read_dir(store.join("objects")).expect("objects") {
        let path = entry.expect("entry").path();
        if path.to_string_lossy().ends_with(".index.json") {
            std::fs::remove_file(&path).expect("removed");
        }
    }
    let (ok, out) = query(&store, &["summary"]);
    assert!(ok, "the report is enough to rebuild from: {out}");
    assert_eq!(out["data"]["result"]["totals"]["entities"], 4, "{out}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// WHAT A CHANGE REACHES, in one answer: who calls it, which file it lives
/// in, and the files to read again — as JSON and as text.
#[test]
fn impact_names_the_callers_and_the_files_to_read_again() {
    let (dir, store, _root) = stored("impact");
    let (ok, out) = query(&store, &["impact", "helper"]);
    assert!(ok, "{out}");
    let result = &out["data"]["result"];
    assert_eq!(result["asked"], "m.py::helper", "{out}");
    let callers: Vec<&str> = result["callers"]
        .as_array()
        .expect("callers")
        .iter()
        .map(|c| c["entity"].as_str().unwrap_or(""))
        .collect();
    assert!(
        callers.contains(&"m.py::one") && callers.contains(&"m.py::two"),
        "{out}"
    );
    assert_eq!(result["files_to_recheck"], serde_json::json!(["m.py"]));
    assert_eq!(out["data"]["limits"]["ambiguous_subtypes"], 0, "{out}");

    let text = Command::new(BIN)
        .args(["query", "impact", "m.py", "--format", "text", "--store"])
        .arg(&store)
        .output()
        .expect("run query");
    let text = String::from_utf8_lossy(&text.stdout);
    assert!(text.contains("files to re-check:\n  m.py"), "{text}");
    let _ = std::fs::remove_dir_all(&dir);
}
