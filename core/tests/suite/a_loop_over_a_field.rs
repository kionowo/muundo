//! `for x in self.items:` where the class writes `items: list[Item]`: inside
//! the loop, `x` is an `Item`, and `x.save()` reaches `Item.save`.

use muundo_core::models::CallResolution;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-python-loop-field-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// The `member` call on `line` of `main.py`: what it reached, and how.
fn called(source: &str, line: u32, member: &str) -> (String, Option<CallResolution>) {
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
        .filter(|e| e.line_number == line && e.callee.ends_with(member))
        .collect();
    assert_eq!(
        found.len(),
        1,
        "one `{member}` call on line {line}: {found:?}"
    );
    (found[0].callee.clone(), found[0].resolution)
}

/// What the `save` call on `line` reached in the tree, if anything.
fn reached(source: &str, line: u32) -> Option<String> {
    let (callee, resolution) = called(source, line, "save");
    (resolution == Some(CallResolution::InTree)).then_some(callee)
}

/// `Item`, then a class `Store` from line 6 with `declared` as its first
/// lines, and a method whose loop calls `save` on line 14.
fn store(declared: &str) -> String {
    format!(
        "class Item:\n    def save(self):\n        pass\n\n\n\
class Store:\n{declared}\n    def run(self):\n        for x in self.items:\n            x.save()\n"
    )
}

const SAVE: Option<&str> = Some("main.py::Item::save");

const IN_INIT: &str = "    def __init__(self):\n        self.items: list[Item] = []\n\n\n";

#[test]
fn a_field_annotated_in_init_types_the_loop_variable() {
    assert_eq!(reached(&store(IN_INIT), 14).as_deref(), SAVE);
}

#[test]
fn a_field_annotated_in_the_class_body_types_it_too() {
    let source = store("    items: list[Item]\n\n\n\n");
    assert_eq!(reached(&source, 14).as_deref(), SAVE);
}

#[test]
fn two_annotations_that_disagree_type_nothing() {
    let source = format!(
        "class Other:\n    def save(self):\n        pass\n\n{}",
        store(
            "    items: list[Item]\n    def reset(self):\n        self.items: list[Other] = []\n\n"
        )
    );
    assert_eq!(reached(&source, 18), None);
}

#[test]
fn a_field_of_another_class_types_nothing() {
    let source = format!(
        "{}\n\nclass Elsewhere:\n    items: list[Item]\n",
        store("    def __init__(self):\n        self.items = []\n\n\n")
    );
    assert_eq!(reached(&source, 14), None);
}

#[test]
fn a_field_of_another_object_types_nothing() {
    let source = "\
class Item:
    def save(self):
        pass


class Store:
    items: list[Item]

    def run(self, other):
        for x in other.items:
            x.save()
";
    assert_eq!(reached(source, 11), None);
}

#[test]
fn an_element_of_a_foreign_type_leaves_the_tree() {
    let source = format!(
        "{}\n\nclass Other:\n    def get(self):\n        pass\n",
        store("    items: list[dict]\n\n\n\n").replace("x.save()", "x.get(\"k\")")
    );
    assert_eq!(called(&source, 14, "get").1, Some(CallResolution::Outside));
}

#[test]
fn a_loop_variable_called_is_still_a_local() {
    let source = "\
class Store:
    def __init__(self):
        self.callbacks = []

    def run(self, alert):
        for callback in self.callbacks:
            callback(alert)
        for made in make():
            made(alert)
";
    assert_eq!(called(source, 7, "callback").1, Some(CallResolution::Local));
    assert_eq!(called(source, 9, "made").1, Some(CallResolution::Local));
}
