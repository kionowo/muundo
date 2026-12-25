//! `for x in items:` where the function writes `items: list[Item]`: inside the
//! loop, `x` is an `Item`, and `x.save()` reaches `Item.save`.
//!
//! Only a plain name, annotated in the function that holds the loop with one
//! container of one named type, and a loop variable the body does not assign.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-python-list-loop-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// What the call on `line` of `main.py` reached in the tree, if anything.
fn reached(source: &str, line: u32) -> Option<String> {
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
        .filter(|e| e.line_number == line && e.callee.ends_with("save"))
        .collect();
    assert_eq!(found.len(), 1, "one `save` call on line {line}: {found:?}");
    (found[0].resolution == Some(muundo_core::models::CallResolution::InTree))
        .then(|| found[0].callee.clone())
}

/// The class every loop iterates; five lines, then the function on line 6.
const ITEM: &str = "\
from typing import List, Sequence

class Item:
    def save(self):
        pass
";

/// `ITEM`, then a function whose loop calls `save` on line 8.
fn looping(signature: &str, before: &str, body: &str) -> String {
    format!("{ITEM}def run({signature}):\n{before}    for x in items:\n{body}        x.save()\n")
}

const SAVE: Option<&str> = Some("main.py::Item::save");

#[test]
fn a_parameter_annotated_as_a_list_types_its_elements() {
    let source = looping("items: list[Item]", "", "");
    assert_eq!(reached(&source, 8).as_deref(), SAVE);
}

#[test]
fn a_forward_reference_names_the_element_too() {
    let source = looping("items: List[\"Item\"]", "", "");
    assert_eq!(reached(&source, 8).as_deref(), SAVE);
}

#[test]
fn a_tuple_of_any_length_types_its_elements() {
    let source = looping("items: tuple[Item, ...]", "", "");
    assert_eq!(reached(&source, 8).as_deref(), SAVE);
}

#[test]
fn an_annotated_local_types_its_elements() {
    let source = looping("other", "    items: Sequence[Item] = other\n", "");
    assert_eq!(reached(&source, 9).as_deref(), SAVE);
}

#[test]
fn a_loop_variable_assigned_again_is_not_typed() {
    let source = looping("items: list[Item]", "", "        x = make()\n");
    assert_eq!(reached(&source, 9), None);
}

#[test]
fn two_annotations_that_disagree_type_nothing() {
    let source = format!(
        "{ITEM}\
class Other:
    def save(self):
        pass

def run(items: list[Item]):
    items: list[Other] = []
    for x in items:
        x.save()
"
    );
    assert_eq!(reached(&source, 13), None);
}

#[test]
fn a_nested_container_types_nothing() {
    let source = looping("items: list[list[Item]]", "", "");
    assert_eq!(reached(&source, 8), None);
}

#[test]
fn a_heterogeneous_tuple_types_nothing() {
    let source = looping("items: tuple[Item, int]", "", "");
    assert_eq!(reached(&source, 8), None);
}
