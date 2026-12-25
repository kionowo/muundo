//! A qualified name does not always identify a declaration.
//!
//! This was the last measured defect in muundo. The diff kept a map keyed by
//! qualified name, so when several declarations shared one, the map kept
//! whichever came last:
//!
//! * three nested `cmd` functions in one `click` test share a name, and two of
//!   them were simply not there;
//! * `ky` adding two more `fetch` under an existing name was neither added nor
//!   changed;
//! * which sibling the diff compared came down to the order the entities
//!   happened to be in, which is how a false positive appears in `fmt`.
//!
//! The declarations are paired now: identical bodies first, by their content
//! digest, then what is left in source order.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use muundo_core::diff::{diff, DiffSpec};

/// A throwaway directory that belongs to exactly this call.
fn scratch(tag: &str) -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-onename-{tag}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// The entries of one list that name `cmd` — the enclosing function changes
/// too, and correctly so: its body is where the siblings live.
fn only_cmd(names: &[String]) -> Vec<&String> {
    names.iter().filter(|n| n.ends_with("::cmd")).collect()
}

/// Analyse one file, twice, and compare the two reports.
fn diff_of(tag: &str, before: &str, after: &str) -> muundo_core::diff::ReportDiff {
    let dir = scratch(tag);
    let analyse = |source: &str| {
        std::fs::write(dir.join("m.py"), source).unwrap();
        muundo_core::analyze(&muundo_core::AnalyzeOptions {
            root: dir.clone(),
            ..muundo_core::AnalyzeOptions::default()
        })
        .expect("analysis succeeds")
    };
    let (was, now) = (analyse(before), analyse(after));
    let out = diff(&was, &now, &DiffSpec::default());
    let _ = std::fs::remove_dir_all(&dir);
    out
}

/// Three declarations of one name, and the second one edited.
#[test]
fn the_sibling_that_changed_is_the_one_reported() {
    let three = |second: &str| {
        format!(
            "def outer():\n    def cmd():\n        return 1\n    def cmd():\n        return {second}\n    def cmd():\n        return 3\n",
        )
    };
    let out = diff_of("siblings", &three("2"), &three("22"));

    let changed: Vec<_> = out
        .entities
        .changed
        .iter()
        .filter(|c| c.qualified_name.ends_with("::cmd"))
        .collect();
    assert_eq!(
        changed.len(),
        1,
        "exactly one of the three changed: {:?}",
        out.entities.changed,
    );
    assert_eq!(
        changed[0].line_number, 4,
        "and the LINE says which of the three it was — the name cannot: {:?}",
        changed[0],
    );
    assert!(
        only_cmd(&out.entities.added).is_empty(),
        "{:?}",
        out.entities.added
    );
    assert!(
        only_cmd(&out.entities.removed).is_empty(),
        "{:?}",
        out.entities.removed
    );
}

/// A second declaration under a name that already existed IS an addition.
#[test]
fn a_new_sibling_under_an_existing_name_is_added() {
    let out = diff_of(
        "added",
        "def outer():\n    def cmd():\n        return 1\n",
        "def outer():\n    def cmd():\n        return 1\n    def cmd():\n        return 2\n",
    );
    assert_eq!(
        only_cmd(&out.entities.added).len(),
        1,
        "the second `cmd` appeared, and a name being present already does not \
         make it invisible: {:?}",
        out.entities,
    );
    assert!(
        !out.entities
            .changed
            .iter()
            .any(|c| c.qualified_name.ends_with("::cmd")),
        "and the first one did not change: {:?}",
        out.entities.changed,
    );
}

/// Removing one of two siblings removes exactly one.
#[test]
fn removing_one_sibling_leaves_the_other_alone() {
    let out = diff_of(
        "removed",
        "def outer():\n    def cmd():\n        return 1\n    def cmd():\n        return 2\n",
        "def outer():\n    def cmd():\n        return 1\n",
    );
    assert_eq!(
        only_cmd(&out.entities.removed).len(),
        1,
        "{:?}",
        out.entities
    );
    assert!(
        only_cmd(&out.entities.added).is_empty(),
        "{:?}",
        out.entities.added
    );
    assert!(
        !out.entities
            .changed
            .iter()
            .any(|c| c.qualified_name.ends_with("::cmd")),
        "the survivor is untouched: {:?}",
        out.entities.changed,
    );
}

/// A synthetic name's NUMBER is a position, and a position is not a change.
#[test]
fn inserting_a_handler_renumbers_the_rest_without_changing_them() {
    // `<route_handler#N>` is numbered by where it sits, so adding one above the
    // others renumbers every one below. Compared by name, one `ky` commit
    // reported 37 untouched handlers as changed with `qualified_name` as the
    // only differing field — the renumbering itself, dressed as a change.
    let dir = scratch("renumber");
    let route = |path: &str, body: &str| {
        format!("app.get('{path}', (request, response) => {{ response.send('{body}'); }});\n")
    };
    let analyse = |source: String| {
        std::fs::write(dir.join("routes.ts"), source).unwrap();
        muundo_core::analyze(&muundo_core::AnalyzeOptions {
            root: dir.clone(),
            ..muundo_core::AnalyzeOptions::default()
        })
        .expect("analysis succeeds")
    };
    let tail = format!("{}{}", route("/b", "b"), route("/c", "c"));
    let was = analyse(format!("const app = express();\n{tail}"));
    let now = analyse(format!(
        "const app = express();\n{}{tail}",
        route("/a", "a")
    ));

    let handlers: Vec<&muundo_core::models::Entity> = was
        .entities
        .iter()
        .filter(|e| e.qualified_name.contains("route_handler"))
        .collect();
    assert_eq!(
        handlers.len(),
        2,
        "the fixture must produce synthetic names"
    );

    let out = diff(&was, &now, &DiffSpec::default());
    let renamed: Vec<_> = out
        .entities
        .changed
        .iter()
        .filter(|c| c.qualified_name.contains("route_handler"))
        .collect();
    assert!(
        renamed.is_empty(),
        "the two existing handlers only moved down: {renamed:?}",
    );
    assert_eq!(
        out.entities
            .added
            .iter()
            .filter(|n| n.contains("route_handler"))
            .count(),
        1,
        "and exactly one handler appeared: {:?}",
        out.entities,
    );
    let _ = std::fs::remove_dir_all(&dir);
}
