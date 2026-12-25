//! `import { AppCursor } from "./App.cursor"` — a module specifier with a dot
//! in its file name.
//!
//! excalidraw splits its 14 000-line component across `App.cursor.ts`,
//! `App.viewport.ts`, `App.pan.ts` and a dozen more, and holds `App.tsx` beside
//! them. Two readers took the `.cursor` for a file extension:
//!
//! * the import resolver REPLACED it, so `./App.cursor` reached `App.tsx` — a
//!   real file, two lines away, and the wrong one;
//! * the import index SPLIT it, registering `cursor` as a module this file
//!   imports. `this.cursor.set(…)` then looked like a call on that module, and
//!   the rule that reads the field's declared type never ran.
//!
//! Both are the same mistake: a file path is one name, and its dots belong to
//! it. A dotted MODULE path — `os.path`, `java.util.List`, Ada's `Util.Log` —
//! is still split, because there the dots separate.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-dotted-file-{}-{}",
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

/// The specifier reaches the dotted file, and not the shorter one beside it.
#[test]
fn a_dotted_specifier_reaches_the_dotted_file() {
    let dir = scratch();
    // THE DECOY IS THE POINT. `App.ts` exists, exports a name of its own, and
    // is what replacing `.cursor` with `.ts` lands on.
    put(
        &dir,
        "App.ts",
        "export class AppCursor {\n  set(kind: string) { return kind; }\n}\n",
    );
    put(
        &dir,
        "App.cursor.ts",
        "export class AppCursor {\n  set(kind: string) { return kind; }\n}\n",
    );
    put(
        &dir,
        "use.ts",
        "import { AppCursor } from './App.cursor';\n\
         \n\
         export function go(): void {\n\
         \x20 new AppCursor();\n\
         }\n",
    );

    // The CONSTRUCTOR edge is the import: which of the two files answered.
    // Calling a method on the value would ask a second question — both files
    // declare a class of that name, so the receiver's type names two
    // declarations and muundo rightly says nothing.
    let found = calls(&dir);
    assert!(
        reached(&found, "App.cursor.ts::AppCursor"),
        "the import lands in the file the specifier names: {found:?}",
    );
    assert!(
        !reached(&found, "App.ts::AppCursor"),
        "and not in the file whose name is a prefix of it: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A field whose name matches the tail of an imported file name still resolves
/// through its declared type.
#[test]
fn a_field_named_like_a_file_tail_keeps_its_type() {
    let dir = scratch();
    put(
        &dir,
        "App.cursor.ts",
        "export class AppCursor {\n  set(kind: string) { return kind; }\n}\n",
    );
    // The field is called `cursor`, which is exactly what splitting
    // `./App.cursor` on the dot produced.
    put(
        &dir,
        "App.ts",
        "import { AppCursor } from './App.cursor';\n\
         \n\
         export class App {\n\
         \x20 public cursor: AppCursor = new AppCursor();\n\
         \x20 run(): void {\n\
         \x20   this.cursor.set('pointer');\n\
         \x20 }\n\
         }\n",
    );

    let found = calls(&dir);
    assert!(
        reached(&found, "App.cursor.ts::AppCursor::set"),
        "the declared type of the field still decides: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A dotted MODULE path is still split on its dots.
///
/// Python writes `import xml.etree` and calls `etree.parse(…)`: `etree` is the
/// leaf, the dots separate, and nothing about that changed.
#[test]
fn a_dotted_module_path_is_still_split() {
    let dir = scratch();
    put(&dir, "pkg/__init__.py", "");
    put(
        &dir,
        "pkg/inner.py",
        "def work(a):\n    \"\"\"Do it.\"\"\"\n    return a\n",
    );
    put(
        &dir,
        "use.py",
        "import pkg.inner\n\
         \n\
         \n\
         def go():\n\
         \x20   \"\"\"Call through the dotted module path.\"\"\"\n\
         \x20   return pkg.inner.work(1)\n",
    );

    let found = calls(&dir);
    assert!(
        reached(&found, "pkg/inner.py::work"),
        "the dotted module still reaches its function: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}
