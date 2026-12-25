//! `for x in parse(text):` where `parse` is declared `-> list[Item]`: inside
//! the loop, `x` is an `Item`, and `x.save()` reaches `Item.save`.

use muundo_core::models::CallResolution;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-python-loop-call-{}-{}",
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

/// `Item`, then `parse` declared with `returns` on line 6, then a loop
/// over its result whose body calls `save` on line 11.
fn looping(returns: &str, body: &str) -> String {
    format!(
        "from typing import Generator, Iterator\n\
class Item:\n    def save(self):\n        pass\n\n\
def parse(text) -> {returns}:\n    return []\n\n\
def run(text):\n    for x in parse(text):\n{body}        x.save()\n"
    )
}

const SAVE: Option<&str> = Some("main.py::Item::save");

#[test]
fn a_function_returning_a_list_types_the_loop_variable() {
    assert_eq!(reached(&looping("list[Item]", ""), 11).as_deref(), SAVE);
}

#[test]
fn a_generator_types_it_by_what_it_yields() {
    let source = looping("Generator[Item, None, None]", "");
    assert_eq!(reached(&source, 11).as_deref(), SAVE);
}

#[test]
fn an_iterator_of_a_forward_reference_types_it_too() {
    assert_eq!(
        reached(&looping("Iterator[\"Item\"]", ""), 11).as_deref(),
        SAVE
    );
}

#[test]
fn a_method_returning_a_list_types_it_too() {
    let source = "\
class Item:
    def save(self):
        pass

class Store:
    def load(self) -> list[Item]:
        return []

    def run(self):
        for x in self.load():
            x.save()
";
    assert_eq!(reached(source, 11).as_deref(), SAVE);
}

#[test]
fn a_function_returning_one_item_types_nothing() {
    assert_eq!(reached(&looping("Item", ""), 11), None);
}

#[test]
fn a_mapping_types_nothing() {
    assert_eq!(reached(&looping("dict[str, Item]", ""), 11), None);
}

#[test]
fn a_loop_variable_assigned_again_is_not_typed() {
    let source = looping("list[Item]", "        x = make()\n");
    assert_eq!(reached(&source, 12), None);
}

#[test]
fn an_element_of_a_foreign_type_leaves_the_tree() {
    let source = format!(
        "{}\n\nclass Other:\n    def get(self):\n        pass\n",
        looping("list[dict]", "        x.get(\"k\")\n")
    );
    assert_eq!(
        called(&source, 11, "get").1,
        Some(CallResolution::Outside),
        "a `dict` method, though the tree declares a `get`",
    );
}
