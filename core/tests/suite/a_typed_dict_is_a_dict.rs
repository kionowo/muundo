//! `state.get("k")` where the function writes `state: State` and `State` is a
//! `TypedDict`: at run time `state` is a plain `dict`, and Python refuses a
//! method in a `TypedDict`'s body, so the call is a `dict` method — outside the
//! tree.

use muundo_core::models::CallResolution;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-python-typed-dict-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// How the `get` call on `line` of `main.py` was resolved.
fn resolution(source: &str, line: u32) -> Option<CallResolution> {
    let dir = scratch();
    std::fs::write(dir.join("main.py"), source).expect("write");
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    let _ = std::fs::remove_dir_all(&dir);
    let found: Vec<_> = report
        .call_edges
        .iter()
        .filter(|e| e.line_number == line && e.callee.ends_with("get"))
        .collect();
    assert_eq!(found.len(), 1, "one `get` call on line {line}: {found:?}");
    found[0].resolution
}

/// A class of the tree with its own `get`, so the name alone proves nothing;
/// then `State` on line 6 and a function from line 10.
fn with_state(declaration: &str, body: &str) -> String {
    format!(
        "from typing import TypedDict\n\
class Store:\n    def get(self, key):\n        pass\n\n\
{declaration}\n    count: int\n\n\n\
def run(state: State):\n{body}"
    )
}

#[test]
fn a_call_on_a_typed_dict_is_a_dict_method() {
    let source = with_state("class State(TypedDict):", "    state.get(\"count\")\n");
    assert_eq!(resolution(&source, 11), Some(CallResolution::Outside));
}

#[test]
fn a_typed_dict_written_with_its_module_is_one_too() {
    let source = with_state(
        "class State(typing.TypedDict, total=False):",
        "    state.get(\"count\")\n",
    );
    assert_eq!(resolution(&source, 11), Some(CallResolution::Outside));
}

#[test]
fn a_class_extending_a_typed_dict_is_one_too() {
    let source = with_state(
        "class Base(TypedDict):\n    pass\n\nclass State(Base):",
        "    state.get(\"count\")\n",
    );
    assert_eq!(resolution(&source, 14), Some(CallResolution::Outside));
}

#[test]
fn an_ordinary_class_is_not_one() {
    let source = with_state("class State(Base):", "    state.get(\"count\")\n");
    assert_ne!(resolution(&source, 11), Some(CallResolution::Outside));
}

#[test]
fn a_typed_dict_the_tree_declares_itself_proves_nothing() {
    let source = format!(
        "{}\n\nclass TypedDict:\n    pass\n",
        with_state("class State(TypedDict):", "    state.get(\"count\")\n")
    );
    assert_ne!(resolution(&source, 11), Some(CallResolution::Outside));
}

#[test]
fn an_element_of_a_typed_dict_is_not_the_dict() {
    let source = with_state("class State(TypedDict):", "    state[\"count\"].get()\n");
    assert_ne!(resolution(&source, 11), Some(CallResolution::Outside));
}
