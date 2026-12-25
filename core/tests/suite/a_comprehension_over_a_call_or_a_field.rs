//! `[x.save() for x in parse(text)]` where `parse` is declared `-> list[Item]`,
//! and `[x.save() for x in self.items]` where the class writes `items:
//! list[Item]`: inside the comprehension, `x` is an `Item`.

use muundo_core::models::CallResolution;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-python-comprehension-source-{}-{}",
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

const SAVE: Option<&str> = Some("main.py::Item::save");

/// `Item` and `Other`, both with `save` and `get`, then `Store` on line 13.
const CLASSES: &str = "\
class Item:
    def save(self):
        pass


class Other:
    def save(self):
        pass

    def get(self):
        pass

";

#[test]
fn a_comprehension_over_a_call_types_its_variable() {
    let source = format!(
        "{CLASSES}\
def parse(text) -> list[Item]:
    return []

def run(text):
    return [x.save() for x in parse(text)]
"
    );
    assert_eq!(reached(&source, 17).as_deref(), SAVE);
}

#[test]
fn a_comprehension_over_a_method_types_its_variable() {
    let source = format!(
        "{CLASSES}\
class Store:
    def load(self) -> list[Item]:
        return []

    def run(self):
        return [x.save() for x in self.load()]
"
    );
    assert_eq!(reached(&source, 18).as_deref(), SAVE);
}

#[test]
fn a_comprehension_over_a_field_types_its_variable() {
    let source = format!(
        "{CLASSES}\
class Store:
    items: list[Item]

    def run(self):
        return any(x.save() for x in self.items)
"
    );
    assert_eq!(reached(&source, 17).as_deref(), SAVE);
}

#[test]
fn a_field_of_dicts_leaves_the_tree() {
    let source = format!(
        "{CLASSES}\
class Store:
    items: list[dict]

    def run(self):
        return [x.get(\"k\") for x in self.items]
"
    );
    assert_eq!(called(&source, 17, "get").1, Some(CallResolution::Outside));
}

#[test]
fn a_call_returning_one_item_types_nothing() {
    let source = format!(
        "{CLASSES}\
def parse(text) -> Item:
    return Item()

def run(text):
    return [x.save() for x in parse(text)]
"
    );
    assert_eq!(reached(&source, 17), None);
}

#[test]
fn a_variable_bound_again_inside_types_nothing() {
    let source = format!(
        "{CLASSES}\
class Store:
    items: list[Item]

    def run(self):
        return [(lambda x: x.save())(x) for x in self.items]
"
    );
    assert_eq!(reached(&source, 17), None);
}
