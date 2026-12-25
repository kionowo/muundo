//! `store: any` then `store.all()`: `any` is declared nowhere in the tree,
//! and a written type the tree does not declare is proof that a call left it
//! — except a type that may hold anything, the tree's own objects included.
//! The members of `any`, of TypeScript's utility types and of Python's `Any`
//! are not theirs to answer for; `Optional[X]` and `X | None` are an `X`.

use muundo_core::models::CallResolution;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-anything-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// Every resolution given to a call named `name` in `main.<ext>`.
fn resolutions(store: (&str, &str), main: (&str, &str), name: &str) -> Vec<Option<CallResolution>> {
    let dir = scratch();
    std::fs::write(dir.join(store.0), store.1).expect("write");
    std::fs::write(dir.join(main.0), main.1).expect("write");
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    let _ = std::fs::remove_dir_all(&dir);
    report
        .call_edges
        .iter()
        .filter(|e| e.file_path == main.0 && e.callee.ends_with(name))
        .map(|e| e.resolution)
        .collect()
}

const TS_STORE: (&str, &str) = (
    "store.ts",
    "export class NoteStore {\n  all(): string {\n    return \"x\";\n  }\n}\n",
);

/// A TypeScript function whose parameter is written `ty`, calling `all` on it.
fn ts(ty: &str) -> Vec<Option<CallResolution>> {
    let main = format!(
        "import {{ NoteStore }} from \"./store\";\nexport function f(store: {ty}) {{\n  return store.all();\n}}\n"
    );
    resolutions(TS_STORE, ("main.ts", &main), "all")
}

#[test]
fn a_call_on_any_has_not_left_the_tree() {
    assert_eq!(ts("any"), vec![Some(CallResolution::Undetermined)]);
}

#[test]
fn a_call_on_a_utility_type_has_not_left_the_tree() {
    for ty in [
        "Partial<NoteStore>",
        "Readonly<NoteStore>",
        "Record<string, any>",
    ] {
        let got = ts(ty);
        assert!(
            !got.contains(&Some(CallResolution::Outside)),
            "{ty}: {got:?}"
        );
    }
}

#[test]
fn a_call_on_a_foreign_type_still_leaves() {
    // `Map` is declared nowhere here, and holds only what `Map` holds.
    assert_eq!(
        ts("Map<string, string>"),
        vec![Some(CallResolution::Outside)]
    );
}

const PY_STORE: (&str, &str) = (
    "store.py",
    "class NoteStore:\n    def all(self):\n        return 1\n",
);

#[test]
fn a_call_on_python_any_or_optional_has_not_left_the_tree() {
    for ty in ["Any", "object"] {
        let main = format!(
            "from typing import Any, Optional\nfrom store import NoteStore\n\n\ndef f(store: {ty}):\n    return store.all()\n"
        );
        let got = resolutions(PY_STORE, ("main.py", &main), "all");
        assert!(
            !got.contains(&Some(CallResolution::Outside)),
            "{ty}: {got:?}"
        );
    }
}

#[test]
fn an_optional_is_the_type_it_wraps() {
    // `Optional[dict]`: the call is `dict.get`, and leaves.
    let main = "from typing import Optional\n\n\ndef f(context: Optional[dict]):\n    return context.get(1)\n";
    let got = resolutions(PY_STORE, ("main.py", main), "get");
    assert_eq!(got, vec![Some(CallResolution::Outside)]);
    // `NoteStore | None`: a type of the tree; never `outside`.
    for ty in ["NoteStore | None", "Optional[NoteStore]"] {
        let main = format!(
            "from typing import Optional\nfrom store import NoteStore\n\n\ndef f(store: {ty}):\n    return store.all()\n"
        );
        let got = resolutions(PY_STORE, ("main.py", &main), "all");
        assert!(
            !got.contains(&Some(CallResolution::Outside)),
            "{ty}: {got:?}"
        );
    }
}
