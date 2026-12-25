//! Asking the code without knowing its exact names, and without keeping a
//! snapshot by hand:
//!
//! - a member is named the way a person writes it — `Catalog.rank`,
//!   `Catalog::rank` — and two declarations of one name are refused by name;
//! - `search` lists every declaration whose name holds the words, unranked;
//! - a snapshot is asked for by its label;
//! - `current` answers about the tree as it is: the stored snapshot while
//!   every file is the same, a new analysis the moment one is not.

use muundo_core::index::{self, NameError, QuerySpec};
use muundo_core::store::Store;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch(tag: &str) -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-asking-{tag}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// Write a tree.
fn tree(root: &Path, files: &[(&str, &str)]) {
    for (path, text) in files {
        std::fs::create_dir_all(root.join(path).parent().expect("dir")).expect("dir");
        std::fs::write(root.join(path), text).expect("source");
    }
}

const CATALOG: (&str, &str) = (
    "lottery/catalog.py",
    "class PrizeRankCatalog:\n    def rank(self):\n        return 1\n\n\ndef load_go_mod():\n    return 2\n",
);
const OTHER: (&str, &str) = (
    "lottery/other.py",
    "class Ranking:\n    def rank(self):\n        return 3\n",
);

/// The index of an analysis of `root`.
fn indexed(root: &Path) -> index::SnapshotIndex {
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: root.to_path_buf(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis");
    index::SnapshotIndex::build(&report)
}

#[test]
fn a_member_is_named_the_way_a_person_writes_it() {
    let dir = scratch("names");
    tree(&dir, &[CATALOG, OTHER]);
    let index = indexed(&dir);
    let rank = "lottery/catalog.py::PrizeRankCatalog::rank".to_string();
    for spelled in [
        "lottery/catalog.py::PrizeRankCatalog::rank",
        "PrizeRankCatalog::rank",
        "PrizeRankCatalog.rank",
    ] {
        assert_eq!(
            index::resolve_name(&index, spelled),
            Ok(rank.clone()),
            "{spelled}"
        );
    }
    assert_eq!(
        index::resolve_name(&index, "rank"),
        Err(NameError::Ambiguous(
            vec![rank.clone(), "lottery/other.py::Ranking::rank".to_string()],
            2
        ))
    );
    assert_eq!(
        index::resolve_name(&index, "Missing.rank"),
        Err(NameError::NotFound)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn search_lists_every_name_that_holds_the_words_and_ranks_nothing() {
    let dir = scratch("search");
    tree(&dir, &[CATALOG, OTHER]);
    let index = indexed(&dir);
    let found = |words: &str, max: Option<usize>| {
        let answer = index::search(
            &index,
            &[words.to_string()],
            &QuerySpec {
                depth: 1,
                max_items: max,
                offset: 0,
            },
        );
        let names: Vec<(String, &str)> = answer
            .result
            .iter()
            .map(|f| (f.entity.qualified_name.clone(), f.matched_in))
            .collect();
        (names, answer.limits.truncated.len())
    };
    // Case, `_` and `-` do not matter; every word must be there.
    assert_eq!(
        found("load go mod", None).0,
        [("lottery/catalog.py::load_go_mod".to_string(), "name")]
    );
    assert_eq!(
        found("rank catalog", None).0,
        [
            ("lottery/catalog.py::PrizeRankCatalog".to_string(), "name"),
            (
                "lottery/catalog.py::PrizeRankCatalog::rank".to_string(),
                "path"
            ),
        ]
    );
    // Every `rank`: the names first, then those the path completes.
    let (all, cut) = found("RANK", None);
    assert_eq!(all.len(), 4, "{all:?}");
    assert!(all.iter().take(4).all(|(_, m)| *m == "name"));
    assert_eq!(cut, 0);
    let (some, cut) = found("rank", Some(1));
    assert_eq!((some.len(), cut), (1, 1), "a cut list says it was cut");
    assert!(found("nothing here", None).0.is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_snapshot_is_asked_for_by_its_label() {
    let dir = scratch("label");
    let store_dir = scratch("label-store");
    tree(&dir, &[CATALOG]);
    let store = Store::open(&store_dir).expect("store");
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis");
    let saved = store
        .save(&report, &dir, Some("before-the-release".to_string()), None)
        .expect("saved");
    assert_eq!(
        store.resolve("before-the-release").expect("by label"),
        saved.id
    );
    assert_eq!(store.resolve(&saved.id).expect("by id"), saved.id);

    tree(&dir, &[OTHER]);
    let second = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis");
    store
        .save(&second, &dir, Some("before-the-release".to_string()), None)
        .expect("saved");
    let refused = store
        .resolve("before-the-release")
        .expect_err("two carry it");
    assert_eq!(refused.code(), "snapshot_ambiguous");
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&store_dir);
}

#[test]
fn the_tree_as_it_is_reuses_a_snapshot_until_a_file_moves() {
    let dir = scratch("current");
    let store_dir = scratch("current-store");
    tree(&dir, &[CATALOG]);
    let store = Store::open(&store_dir).expect("store");
    let options = muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    };
    let ask = || {
        store
            .current(
                &dir,
                &options,
                muundo_core::verify::VerifyLimits::default(),
                &muundo_core::CancellationToken::new(),
                || muundo_core::analyze(&options),
            )
            .expect("current")
    };
    let first = ask();
    assert!(first.refreshed, "nothing stored yet: analysed");
    let again = ask();
    assert_eq!(
        (again.id.as_str(), again.refreshed),
        (first.id.as_str(), false)
    );

    // A file edited: analysed again.
    tree(
        &dir,
        &[("lottery/catalog.py", "def other():\n    return 0\n")],
    );
    let edited = ask();
    assert!(edited.refreshed && edited.id != first.id);
    // A file added, every other one the same: analysed again too.
    tree(&dir, &[OTHER]);
    let added = ask();
    assert!(added.refreshed && added.id != edited.id);
    assert!(!ask().refreshed);
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&store_dir);
}
