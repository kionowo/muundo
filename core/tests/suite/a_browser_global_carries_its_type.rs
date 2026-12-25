//! `declare global { interface Window { h: { app: InstanceType<typeof App> } } }`
//!
//! How a TypeScript project declares a browser global. excalidraw's tests reach
//! the running editor through one — `const { h } = window;` then
//! `h.app.actionManager.executeAction(action)` — and 214 of its calls were that
//! shape. Three things were missing, and the chain needed all three:
//!
//! * a member of `interface Window` is a global, so `h` has a type at all;
//! * an inline object type has no name, so it is given the path of the member
//!   that holds it — `Window::h`, and `app` is a member of THAT, not of `Window`;
//! * `InstanceType<typeof App>` is `App`, where the generic walk answered
//!   `InstanceType`, a name nothing declares.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-browser-global-{}-{}",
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

/// The editor and the global that publishes it, written once.
const APP: &str = "export class ActionManager {\n\
                   \x20 executeAction(name: string) {\n\
                   \x20   return name;\n\
                   \x20 }\n\
                   }\n\
                   \n\
                   class App {\n\
                   \x20 actionManager: ActionManager;\n\
                   \n\
                   \x20 constructor() {\n\
                   \x20   this.actionManager = new ActionManager();\n\
                   \x20 }\n\
                   \n\
                   \x20 refreshEditorInterface() {\n\
                   \x20   return 1;\n\
                   \x20 }\n\
                   }\n\
                   \n\
                   declare global {\n\
                   \x20 interface Window {\n\
                   \x20   h: {\n\
                   \x20     app: InstanceType<typeof App>;\n\
                   \x20     count: number;\n\
                   \x20   };\n\
                   \x20 }\n\
                   }\n\
                   \n\
                   export default App;\n";

/// One field: `h.app.refreshEditorInterface()`.
#[test]
fn a_call_through_the_global_reaches_the_class() {
    let dir = scratch();
    put(&dir, "app.tsx", APP);
    put(
        &dir,
        "one.test.tsx",
        "const { h } = window;\n\
         \n\
         export const go = () => h.app.refreshEditorInterface();\n",
    );

    let found = calls(&dir);
    assert!(
        reached(&found, "app.tsx::App::refreshEditorInterface"),
        "the global's member type decides: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Two fields: `h.app.actionManager.executeAction(…)`.
#[test]
fn the_walk_continues_through_a_second_field() {
    let dir = scratch();
    put(&dir, "app.tsx", APP);
    put(
        &dir,
        "two.test.tsx",
        "const { h } = window;\n\
         \n\
         export const go = () => h.app.actionManager.executeAction('undo');\n",
    );

    let found = calls(&dir);
    assert!(
        reached(&found, "app.tsx::ActionManager::executeAction"),
        "each segment is a declared field of the type before it: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The inline type's members belong to it, not to `Window`.
///
/// Reading them as members of `Window` would answer `window.app` — a name the
/// source never wrote — as readily as `h.app`.
#[test]
fn the_inline_types_members_are_not_the_interfaces() {
    let dir = scratch();
    put(&dir, "app.tsx", APP);
    // `app` is written nowhere as a global; only `h` is.
    put(
        &dir,
        "wrong.test.tsx",
        "declare const app: unknown;\n\
         \n\
         export const go = () => (app as { refreshEditorInterface(): number })\n\
         \x20 .refreshEditorInterface();\n",
    );

    let found = calls(&dir);
    assert!(
        !reached(&found, "app.tsx::App::refreshEditorInterface"),
        "a bare `app` is not the global's member: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `InstanceType<typeof X>` for an X the tree does not declare answers nothing.
///
/// The utility type is read by its own name, so the guard that matters is what
/// happens when the class it names is somebody else's.
#[test]
fn an_instance_of_a_class_we_do_not_declare_answers_nothing() {
    let dir = scratch();
    put(
        &dir,
        "outside.tsx",
        "declare global {\n\
         \x20 interface Window {\n\
         \x20   g: {\n\
         \x20     widget: InstanceType<typeof ThirdParty>;\n\
         \x20   };\n\
         \x20 }\n\
         }\n\
         \n\
         export const nothing = 1;\n",
    );
    put(
        &dir,
        "use.test.tsx",
        "const { g } = window;\n\
         \n\
         export const go = () => g.widget.render();\n",
    );

    let found = calls(&dir);
    assert!(
        found.iter().all(|(_, answer)| answer != "Some(InTree)"),
        "a class this tree does not declare reaches nothing in it: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}
