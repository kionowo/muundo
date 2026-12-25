//! `muundo snapshot` — an analysis that survives the question that made it.
//!
//! Every test drives the store through its own `--store` directory, so none of
//! them can touch the store this machine uses.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

const BIN: &str = env!("CARGO_BIN_EXE_muundo");

/// A throwaway directory that belongs to exactly this call.
fn scratch(tag: &str) -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-cli-snap-{tag}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// Run a snapshot subcommand against `store`, returning (exit_ok, envelope).
fn snapshot(store: &Path, args: &[&str]) -> (bool, serde_json::Value) {
    let out = Command::new(BIN)
        .arg("snapshot")
        .args(args)
        .arg("--store")
        .arg(store)
        .output()
        .expect("run snapshot");
    let envelope = serde_json::from_slice(&out.stdout)
        .or_else(|_| serde_json::from_slice(&out.stderr))
        .unwrap_or(serde_json::json!({}));
    (out.status.success(), envelope)
}

/// A tree with one function in it.
fn tree(dir: &Path, body: &str) -> PathBuf {
    let tree = dir.join("tree");
    std::fs::create_dir_all(&tree).unwrap();
    std::fs::write(tree.join("m.py"), body).unwrap();
    tree
}

/// THE WHOLE POINT: the base still exists after the code moved on.
///
/// Without a store there is nothing to compare against — the earlier tree is
/// gone, and re-analysing gives you the new one. This is the test that says
/// the product can answer "what changed" at all.
#[test]
fn a_named_base_survives_the_change_and_answers_what_moved() {
    let dir = scratch("base");
    let store = dir.join("store");
    let root = tree(
        &dir,
        "def helper():\n    return 1\n\n\ndef run():\n    return helper()\n",
    );

    let (ok, saved) = snapshot(
        &store,
        &["save", "--root", root.to_str().unwrap(), "--ref", "base"],
    );
    assert!(ok, "{saved}");
    assert_eq!(saved["data"]["ref"], "base");
    assert_eq!(saved["data"]["reused"], false);

    // The code moves on. The earlier tree no longer exists anywhere on disk.
    std::fs::write(
        root.join("m.py"),
        "def helper():\n    return 1\n\n\ndef run():\n    return helper()\n\n\ndef added():\n    return 2\n",
    )
    .unwrap();
    let (ok, now) = snapshot(
        &store,
        &["save", "--root", root.to_str().unwrap(), "--ref", "head"],
    );
    assert!(ok, "{now}");
    assert_ne!(saved["data"]["id"], now["data"]["id"], "a new snapshot");

    let out = Command::new(BIN)
        .args(["diff", "--before", "@base", "--after", "@head", "--store"])
        .arg(&store)
        .output()
        .expect("run diff");
    assert!(out.status.success(), "{out:?}");
    let d: serde_json::Value = serde_json::from_slice(&out.stdout).expect("JSON");
    assert!(
        d["data"]["entities"]["added"]
            .as_array()
            .expect("added")
            .iter()
            .any(|e| e.as_str().unwrap_or("").ends_with("added")),
        "the base answered what changed: {}",
        d["data"]["entities"],
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The same analysis stored twice is stored once.
#[test]
fn saving_an_unchanged_tree_reuses_the_snapshot() {
    let dir = scratch("reuse");
    let store = dir.join("store");
    let root = tree(&dir, "def f():\n    return 1\n");

    let (_, first) = snapshot(&store, &["save", "--root", root.to_str().unwrap()]);
    let (_, second) = snapshot(&store, &["save", "--root", root.to_str().unwrap()]);
    assert_eq!(first["data"]["id"], second["data"]["id"]);
    assert_eq!(second["data"]["reused"], true, "{second}");

    let (_, listed) = snapshot(&store, &["list"]);
    assert_eq!(
        listed["data"]["snapshots"].as_array().expect("list").len(),
        1,
        "{listed}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A PINNED BASE IS NEVER COLLECTED, whatever the retention policy says.
#[test]
fn prune_keeps_what_a_name_points_at() {
    let dir = scratch("prune");
    let store = dir.join("store");
    let root = tree(&dir, "def f():\n    return 0\n");

    let (_, base) = snapshot(
        &store,
        &["save", "--root", root.to_str().unwrap(), "--ref", "base"],
    );
    for n in 1..4 {
        std::fs::write(root.join("m.py"), format!("def f():\n    return {n}\n")).unwrap();
        snapshot(&store, &["save", "--root", root.to_str().unwrap()]);
    }

    let (ok, pruned) = snapshot(&store, &["prune", "--keep", "1"]);
    assert!(ok, "{pruned}");
    assert!(
        pruned["data"]["kept_pinned"]
            .as_array()
            .expect("kept_pinned")
            .contains(&base["data"]["id"]),
        "the base was collected: {pruned}",
    );
    // And it is still readable, which is what "kept" has to mean.
    let (ok, shown) = snapshot(&store, &["show", "base"]);
    assert!(ok && shown["data"]["id"] == base["data"]["id"], "{shown}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A name that is a path is not a name.
#[test]
fn a_reference_that_is_a_path_is_refused() {
    let dir = scratch("names");
    let store = dir.join("store");
    let root = tree(&dir, "def f():\n    return 1\n");
    let (_, saved) = snapshot(&store, &["save", "--root", root.to_str().unwrap()]);
    let id = saved["data"]["id"].as_str().expect("an id");

    let (ok, refused) = snapshot(&store, &["ref", "../escape", id]);
    assert!(!ok, "{refused}");
    // The store's own code, the one HTTP and MCP answer for the same name.
    assert_eq!(
        refused["reason"],
        muundo_core::store::StoreErrorKind::InvalidName.code(),
        "{refused}"
    );
    assert!(
        !dir.join("escape").exists(),
        "and nothing was written outside the store",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A snapshot nobody stored is a refusal with the published code, not an
/// empty answer.
#[test]
fn an_unknown_reference_is_refused_by_name() {
    let dir = scratch("missing");
    let store = dir.join("store");
    let (ok, refused) = snapshot(&store, &["show", "nothing-here"]);
    assert!(!ok, "{refused}");
    assert_eq!(refused["reason"], "snapshot_not_found", "{refused}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// `@` is the whole rule: without it, the argument is a file path.
#[test]
fn diff_reads_a_file_without_the_prefix_and_the_store_with_it() {
    let dir = scratch("prefix");
    let store = dir.join("store");
    let root = tree(&dir, "def f():\n    return 1\n");
    snapshot(
        &store,
        &["save", "--root", root.to_str().unwrap(), "--ref", "base"],
    );

    // A file that does not exist stays a file that does not exist, even
    // though the store holds something called `base`.
    let out = Command::new(BIN)
        .args(["diff", "--before", "base", "--after", "base", "--store"])
        .arg(&store)
        .output()
        .expect("run diff");
    assert!(!out.status.success(), "a bare name is a path: {out:?}");

    let out = Command::new(BIN)
        .args(["diff", "--before", "@base", "--after", "@base", "--store"])
        .arg(&store)
        .output()
        .expect("run diff");
    assert!(out.status.success(), "with the prefix it is the store");
    let _ = std::fs::remove_dir_all(&dir);
}
