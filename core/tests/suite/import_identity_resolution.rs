//! Imports must resolve to the file they name, whatever the walk order.
//!
//! `file_paths` are report IDENTITIES — each one relative to the analysis
//! anchor — while import resolution walks real directories. Every place that
//! crosses between the two has to join the anchor back on, and three did not:
//!
//!   * the suffix rule in `lookup_abs` matched an identity against the end of a
//!     resolved path, so `x.ts` matched `<root>/zsub/x.ts`;
//!   * `rust_module_dirs` took an identity as a location, so `super::` from a
//!     top-level module anchored at `""`;
//!   * `FileIndexes::build` canonicalised a relative identity, which resolves
//!     against the process's working directory.
//!
//! In each case the wrong file was picked from the same-basename bucket in
//! FILE-LIST order, so the answer depended on the order the directory walk
//! happened to yield. That is what the several directory names below are for:
//! with one name the defect produced the right answer by luck, and a single
//! fixture would have been a passing test over broken code.
//!
//! These go through `analyze` — the public entry — on purpose. The resolver's
//! own unit tests build their file lists by hand, in the absolute spelling the
//! analyzer stopped using, and every one of them passed while both defects were
//! live.

use muundo_core::{analyze, AnalyzeOptions};

fn edges(root: &std::path::Path) -> Vec<(String, String)> {
    let report = analyze(&AnalyzeOptions {
        root: root.to_path_buf(),
        ..AnalyzeOptions::default()
    })
    .expect("analysis");
    let mut v: Vec<(String, String)> = report
        .call_edges
        .iter()
        .map(|e| (e.caller.clone(), e.callee.clone()))
        .collect();
    v.sort();
    v
}

/// A relative import must reach the sibling, not the same-named file above it.
#[test]
fn a_relative_import_resolves_beside_the_importer_not_above_it() {
    // Names chosen to land on both sides of the root entry in a walk: the
    // defect returned the FIRST same-basename file the list held, so a name
    // sorting after `x.ts` hid it.
    for dir in ["zsub", "aaa", "deep", "src"] {
        let root =
            std::env::temp_dir().join(format!("muundo-relimport-{}-{dir}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(dir)).unwrap();
        // Same basename, same exported name, two different files.
        std::fs::write(
            root.join("x.ts"),
            "export function srcX(): number { return 1; }\n",
        )
        .unwrap();
        std::fs::write(
            root.join(dir).join("x.ts"),
            "export function srcX(): number { return 2; }\n",
        )
        .unwrap();
        std::fs::write(
            root.join(dir).join("a.ts"),
            "import { srcX } from './x';\nexport function useIt(): number { return srcX(); }\n",
        )
        .unwrap();

        assert_eq!(
            edges(&root),
            vec![(format!("{dir}/a.ts::useIt"), format!("{dir}/x.ts::srcX"))],
            "`./x` from {dir}/a.ts names the sibling {dir}/x.ts, never the root x.ts",
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}

/// `use super::helper` from a top-level module must reach the crate-level file.
#[test]
fn a_super_import_from_a_top_level_module_resolves_at_the_root() {
    for other in ["deep", "aaa", "zzz"] {
        let root =
            std::env::temp_dir().join(format!("muundo-superimport-{}-{other}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("a")).unwrap();
        std::fs::create_dir_all(root.join(other)).unwrap();
        std::fs::write(root.join("helper.rs"), "pub fn go() -> i32 { 1 }\n").unwrap();
        std::fs::write(
            root.join(other).join("helper.rs"),
            "pub fn go() -> i32 { 2 }\n",
        )
        .unwrap();
        std::fs::write(
            root.join("a/mod.rs"),
            "use super::helper;\npub fn use_it() -> i32 { helper::go() }\n",
        )
        .unwrap();

        assert_eq!(
            edges(&root),
            vec![("a/mod.rs::use_it".to_string(), "helper.rs::go".to_string())],
            "`super::helper` from a/mod.rs is the crate-level helper.rs, \
             never {other}/helper.rs",
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
