//! `export { renderApp as render };` — a file publishing a local name as another.
//!
//! An importer asks the file for `render`, the file declares no such thing, and
//! the call reached nothing. excalidraw's test helper is exported that way and it
//! is called 266 times: TSX coverage 85.5 % -> 87.1 %.
//!
//! Only a clause with NO `from`. `export { a as b } from "./c"` re-exports another
//! file's name, which the import path already follows.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-renaming-export-{}-{}",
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

/// A call through the renamed export reaches the local declaration.
#[test]
fn an_import_of_a_renamed_export_reaches_the_local_name() {
    let dir = scratch();
    // THE FILE IMPORTS NOTHING. That is the case that was lost: a file whose only
    // binding is what it PUBLISHES was left out of the index entirely.
    put(
        &dir,
        "lib.ts",
        "type Fn = (a: string) => Promise<void>;\n\
         \n\
         const renderApp: Fn = async (a: string) => {\n\
         \x20 return;\n\
         };\n\
         \n\
         const plain = (a: string) => {\n\
         \x20 return a;\n\
         };\n\
         \n\
         export { renderApp as render, plain };\n",
    );
    put(
        &dir,
        "use.ts",
        "import { render, plain } from './lib';\n\
         \n\
         export async function go(): Promise<void> {\n\
         \x20 await render('a');\n\
         \x20 plain('b');\n\
         }\n",
    );

    let found = calls(&dir);
    assert!(
        reached(&found, "lib.ts::renderApp"),
        "the renamed export reaches the local declaration: {found:?}",
    );
    // AND THE UNRENAMED ONE IS UNTOUCHED, so the alias map cannot hijack a plain
    // export of the same clause.
    assert!(
        reached(&found, "lib.ts::plain"),
        "a plain export still resolves: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `export { a as b } from "./c"` is NOT a local alias.
///
/// It republishes another file's name, and the declaration is over there. Reading
/// it as local would look for `a` in the wrong file.
#[test]
fn a_reexport_with_a_source_is_not_a_local_alias() {
    let dir = scratch();
    put(
        &dir,
        "deep.ts",
        "export const work = (a: string) => {\n  return a;\n};\n",
    );
    put(
        &dir,
        "gate.ts",
        "export { work as doWork } from './deep';\n",
    );
    put(
        &dir,
        "use.ts",
        "import { doWork } from './gate';\n\
         \n\
         export function go(): void {\n\
         \x20 doWork('a');\n\
         }\n",
    );

    let found = calls(&dir);
    assert!(
        reached(&found, "deep.ts::work"),
        "the call reaches the file that declares it: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}
