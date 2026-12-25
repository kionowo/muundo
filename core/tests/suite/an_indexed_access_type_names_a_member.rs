//! `renderAction: ActionManager["renderAction"]` — the source naming a
//! declaration, not a type.
//!
//! TypeScript's indexed access type is how a method is handed to a component
//! that must not know the object it came from. It writes the type AND the member,
//! so there is nothing to infer — and 77 of excalidraw's calls are one, written
//! as a destructured prop:
//!
//!     const LayersFieldset = ({ renderAction }: {
//!       renderAction: ActionManager["renderAction"];
//!     }) => <fieldset>{renderAction("sendToBack")}</fieldset>;
//!
//! A destructured parameter needed reading at all: its annotation is one object
//! type covering several names, so read as a single type it had none, and every
//! name it binds had none either.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-indexed-access-{}-{}",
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

/// The class the annotations point at, written once.
const MANAGER: &str = "export class ActionManager {\n\
                       \x20 renderAction(name: string) {\n\
                       \x20   return name;\n\
                       \x20 }\n\
                       }\n";

/// A destructured prop annotated with an indexed access reaches the method.
#[test]
fn a_destructured_prop_reaches_the_member_its_type_names() {
    let dir = scratch();
    put(&dir, "mgr.ts", MANAGER);
    put(
        &dir,
        "panel.tsx",
        "import { ActionManager } from './mgr';\n\
         \n\
         export const Panel = ({\n\
         \x20 renderAction,\n\
         }: {\n\
         \x20 renderAction: ActionManager['renderAction'];\n\
         }) => {\n\
         \x20 return renderAction('sendToBack');\n\
         };\n",
    );

    let found = calls(&dir);
    assert!(
        reached(&found, "mgr.ts::ActionManager::renderAction"),
        "the annotation names the declaration: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A plain parameter annotated the same way reaches it too.
#[test]
fn a_plain_parameter_reaches_it_as_well() {
    let dir = scratch();
    put(&dir, "mgr.ts", MANAGER);
    put(
        &dir,
        "plain.ts",
        "import { ActionManager } from './mgr';\n\
         \n\
         export function run(render: ActionManager['renderAction']): string {\n\
         \x20 return render('sendToBack');\n\
         }\n",
    );

    let found = calls(&dir);
    assert!(
        reached(&found, "mgr.ts::ActionManager::renderAction"),
        "the parameter's own name does not matter, the type does: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A name the annotation does not mention gets nothing, not its neighbour's type.
#[test]
fn a_name_the_annotation_skips_gets_nothing() {
    let dir = scratch();
    put(&dir, "mgr.ts", MANAGER);
    put(
        &dir,
        "partial.tsx",
        "import { ActionManager } from './mgr';\n\
         \n\
         export const Panel = ({\n\
         \x20 renderAction,\n\
         \x20 other,\n\
         }: {\n\
         \x20 renderAction: ActionManager['renderAction'];\n\
         \x20 other: () => string;\n\
         }) => {\n\
         \x20 return other();\n\
         };\n",
    );

    let found = calls(&dir);
    assert!(
        !reached(&found, "mgr.ts::ActionManager::renderAction"),
        "`other()` must not take its neighbour's type: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A computed index names no single member and is refused.
#[test]
fn a_computed_index_names_nothing() {
    let dir = scratch();
    put(&dir, "mgr.ts", MANAGER);
    put(
        &dir,
        "computed.ts",
        "import { ActionManager } from './mgr';\n\
         \n\
         export function run(pick: ActionManager[keyof ActionManager]): unknown {\n\
         \x20 return (pick as () => string)();\n\
         }\n",
    );

    let found = calls(&dir);
    assert!(
        !reached(&found, "mgr.ts::ActionManager::renderAction"),
        "`T[keyof T]` names no one member: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `T | null` is still `T`.
///
/// A nullable union is how TypeScript writes "this may be absent", and it says
/// the type as plainly as the bare form. Read as "no type at all", every call on
/// such a name was lost — 596 annotations in excalidraw are one.
#[test]
fn a_nullable_union_is_still_the_type() {
    let dir = scratch();
    put(&dir, "mgr.ts", MANAGER);
    put(
        &dir,
        "maybe.ts",
        "import { ActionManager } from './mgr';\n\
         \n\
         export function run(m: ActionManager | null): string | null {\n\
         \x20 return m ? m.renderAction('x') : null;\n\
         }\n",
    );

    let found = calls(&dir);
    assert!(
        reached(&found, "mgr.ts::ActionManager::renderAction"),
        "the union names one type and it decides: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Two real members name two declarations, and that is refused.
#[test]
fn a_union_of_two_real_types_names_neither() {
    let dir = scratch();
    put(&dir, "mgr.ts", MANAGER);
    put(
        &dir,
        "other.ts",
        "export class OtherManager {\n\
         \x20 renderAction(name: string) {\n\
         \x20   return name;\n\
         \x20 }\n\
         }\n",
    );
    put(
        &dir,
        "either.ts",
        "import { ActionManager } from './mgr';\n\
         import { OtherManager } from './other';\n\
         \n\
         export function run(m: ActionManager | OtherManager): string {\n\
         \x20 return m.renderAction('x');\n\
         }\n",
    );

    let found = calls(&dir);
    assert!(
        !reached(&found, "mgr.ts::ActionManager::renderAction"),
        "neither member may be picked: {found:?}",
    );
    assert!(
        !reached(&found, "other.ts::OtherManager::renderAction"),
        "and not the other one either: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The head of a receiver path may BE the type.
///
/// `LocalData.fileStorage.getFiles(…)` starts at a class and walks its static
/// field. No name in the calling file has a written type, because there is no
/// name — the class itself is the receiver, and the walk had nowhere to start.
#[test]
fn a_path_may_start_at_a_class() {
    let dir = scratch();
    put(
        &dir,
        "files.ts",
        "export class FileManager {\n\
         \x20 getFiles(ids: string[]) {\n\
         \x20   return ids;\n\
         \x20 }\n\
         }\n",
    );
    put(
        &dir,
        "local.ts",
        "import { FileManager } from './files';\n\
         \n\
         export class LocalData {\n\
         \x20 static fileStorage = new FileManager();\n\
         \x20 static flush() {\n\
         \x20   return 1;\n\
         \x20 }\n\
         }\n",
    );
    put(
        &dir,
        "use.ts",
        "import { LocalData } from './local';\n\
         \n\
         export const go = (ids: string[]) => LocalData.fileStorage.getFiles(ids);\n",
    );

    let found = calls(&dir);
    assert!(
        reached(&found, "files.ts::FileManager::getFiles"),
        "the static field's type decides: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}
