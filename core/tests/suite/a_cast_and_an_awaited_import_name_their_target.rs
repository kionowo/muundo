//! `((BookStore) o).all()` calls `BookStore.all`, and after
//! `const m = await import("./notes")` the call `m.listNotes()` reaches the
//! module's `listNotes` — both found by the hand-labelled reference projects
//! of the architecture check, where each came back unplaced.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-cast-await-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// The callee every call on `line` of `file` was placed at.
fn placed(files: &[(&str, &str)], file: &str, line: u32) -> Vec<String> {
    let dir = scratch();
    for (path, body) in files {
        let at = dir.join(path);
        std::fs::create_dir_all(at.parent().expect("parent")).expect("dirs");
        std::fs::write(at, body).expect("write");
    }
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    let _ = std::fs::remove_dir_all(&dir);
    report
        .call_edges
        .iter()
        .filter(|e| e.file_path == file && e.line_number == line)
        .map(|e| format!("{} {:?}", e.callee, e.resolution))
        .collect()
}

const BOOK_STORE: (&str, &str) = (
    "com/lib/store/BookStore.java",
    "package com.lib.store;\n\npublic class BookStore {\n    public String all() {\n        return \"\";\n    }\n}\n",
);

#[test]
fn a_call_on_a_cast_is_a_call_on_the_type_it_writes() {
    let cast = (
        "com/lib/web/Cast.java",
        "package com.lib.web;\n\npublic class Cast {\n    public String peek(Object o) {\n        return ((com.lib.store.BookStore) o).all();\n    }\n}\n",
    );
    let got = placed(&[BOOK_STORE, cast], "com/lib/web/Cast.java", 5);
    assert_eq!(
        got,
        vec!["com/lib/store/BookStore.java::BookStore::all Some(InTree)".to_string()]
    );
}

#[test]
fn a_cast_to_an_imported_simple_name_is_placed_too() {
    let cast = (
        "com/lib/web/Cast.java",
        "package com.lib.web;\n\nimport com.lib.store.BookStore;\n\npublic class Cast {\n    public String peek(Object o) {\n        return ((BookStore) o).all();\n    }\n}\n",
    );
    let got = placed(&[BOOK_STORE, cast], "com/lib/web/Cast.java", 7);
    assert_eq!(
        got,
        vec!["com/lib/store/BookStore.java::BookStore::all Some(InTree)".to_string()]
    );
}

const NOTES: (&str, &str) = (
    "src/notes.ts",
    "export function listNotes(): string {\n  return \"\";\n}\n",
);

#[test]
fn an_awaited_import_is_the_module_namespace() {
    let lazy = (
        "src/lazy.ts",
        "export async function later(): Promise<string> {\n  const m = await import(\"./notes\");\n  return m.listNotes();\n}\n",
    );
    let got = placed(&[NOTES, lazy], "src/lazy.ts", 3);
    assert_eq!(
        got,
        vec!["src/notes.ts::listNotes Some(InTree)".to_string()]
    );
}

#[test]
fn a_name_bound_twice_is_not_read_as_the_module() {
    // A second `m` — here a parameter — makes `m.listNotes()` in `other` a
    // call on whatever was passed, not on the module.
    let lazy = (
        "src/lazy.ts",
        "export async function later(): Promise<string> {\n  const m = await import(\"./notes\");\n  return m.listNotes();\n}\n\nexport function other(m: any): string {\n  return m.listNotes();\n}\n",
    );
    let got = placed(&[NOTES, lazy], "src/lazy.ts", 7);
    assert!(got.iter().all(|c| !c.contains("InTree")), "{got:?}");
}
