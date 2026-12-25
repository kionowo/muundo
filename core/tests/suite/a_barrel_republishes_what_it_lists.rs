//! `export { getNormalizedZoom } from "./normalize";` — a barrel.
//!
//! A folder's `index.ts` that publishes its neighbours' names so importers write
//! one path instead of five. Two spellings were not followed:
//!
//! * a listed name with NO `as`. The clause was read only for its alias, so
//!   `export { work as doWork } from './deep'` was followed and
//!   `export { work } from './deep'` was not — the ordinary form, and the one
//!   excalidraw's `scene/index.ts` uses for eleven names;
//! * `export * from "./normalize"`, which lists no name at all. Which file holds
//!   the declaration is then only knowable by looking, so each republished file
//!   is asked, and only one that really declares the name answers.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-barrel-{}-{}",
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

/// Every callee muundo named, with the answer it carries.
fn calls(dir: &Path) -> Vec<(String, String)> {
    muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.to_path_buf(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds")
    .call_edges
    .iter()
    .map(|e| (e.callee.clone(), format!("{:?}", e.resolution)))
    .collect()
}

/// Was this target reached in the tree?
fn reached(found: &[(String, String)], wanted: &str) -> bool {
    found
        .iter()
        .any(|(callee, answer)| callee.ends_with(wanted) && answer == "Some(InTree)")
}

/// The caller, written once, for each barrel under test.
const USE: &str = "import { getNormalizedZoom } from './scene';\n\
                   \n\
                   export const go = (): number => getNormalizedZoom(1);\n";

/// The declaration, written once.
const NORMALIZE: &str = "export const getNormalizedZoom = (z: number): number => z;\n";

/// A listed name with no alias is followed to the file that declares it.
#[test]
fn a_listed_name_without_an_alias_is_followed() {
    let dir = scratch();
    put(&dir, "scene/normalize.ts", NORMALIZE);
    put(
        &dir,
        "scene/index.ts",
        "export { getNormalizedZoom } from './normalize';\n",
    );
    put(&dir, "use.ts", USE);

    let found = calls(&dir);
    assert!(
        reached(&found, "scene/normalize.ts::getNormalizedZoom"),
        "the call reaches the file that declares it: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `export * from` is followed to whichever republished file declares the name.
#[test]
fn a_star_export_is_followed_to_the_file_that_declares_it() {
    let dir = scratch();
    put(&dir, "scene/normalize.ts", NORMALIZE);
    // A DECOY REPUBLISHED FIRST. The barrel gives no clue which of its modules
    // holds the name, so each one is asked and only the one that declares it
    // answers.
    put(
        &dir,
        "scene/scrollbars.ts",
        "export const getScrollbars = (): number => 0;\n",
    );
    put(
        &dir,
        "scene/index.ts",
        "export * from './scrollbars';\nexport * from './normalize';\n",
    );
    put(&dir, "use.ts", USE);

    let found = calls(&dir);
    assert!(
        reached(&found, "scene/normalize.ts::getNormalizedZoom"),
        "the call reaches the file that declares it: {found:?}",
    );
    assert!(
        !reached(&found, "scene/scrollbars.ts::getNormalizedZoom"),
        "and never the one republished beside it: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A barrel that republishes nothing holding the name answers nothing.
#[test]
fn a_barrel_that_does_not_hold_it_answers_nothing() {
    let dir = scratch();
    put(
        &dir,
        "scene/scrollbars.ts",
        "export const getScrollbars = (): number => 0;\n",
    );
    put(&dir, "scene/index.ts", "export * from './scrollbars';\n");
    put(&dir, "use.ts", USE);

    let found = calls(&dir);
    assert!(
        !found
            .iter()
            .any(|(callee, answer)| callee.contains("getScrollbars") && answer == "Some(InTree)"),
        "a name nothing declares reaches nothing: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}
