//! `r["k"].save()` where the function writes `r: Item` is a call on what
//! `r["k"]` holds, not on `r`. Python records the type of the name itself, so
//! reading the call without its subscript proves nothing about the element.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-python-subscript-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// What the `save` call on `line` of `main.py` reached in the tree, if anything.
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

/// A class with `save`, and a function on line 6 typing `r` as one.
const TYPED: &str = "\
class Item:
    def save(self):
        pass


def run(r: Item):
    r[\"k\"].save()
    r[0].save()
    r.save()
";

#[test]
fn a_keyed_element_is_not_the_typed_name() {
    assert_eq!(reached(TYPED, 7), None);
}

#[test]
fn an_indexed_element_is_not_the_typed_name() {
    assert_eq!(reached(TYPED, 8), None);
}

#[test]
fn the_typed_name_itself_still_reaches_its_method() {
    assert_eq!(reached(TYPED, 9).as_deref(), Some("main.py::Item::save"));
}

/// A slice of a typed `str`, then a method nothing here declares: the call
/// left, whatever the slice holds.
#[test]
fn a_method_nothing_declares_leaves_through_a_subscript_too() {
    let source = "\
class Item:
    def save(self):
        pass


def run(ws: list[str]):
    return [w[:1].upper() for w in ws]
";
    let dir = scratch();
    std::fs::write(dir.join("main.py"), source).expect("write");
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    let _ = std::fs::remove_dir_all(&dir);
    let upper: Vec<_> = report
        .call_edges
        .iter()
        .filter(|e| e.line_number == 7 && e.callee.ends_with("upper"))
        .collect();
    assert_eq!(upper.len(), 1, "one `upper` call: {upper:?}");
    assert_eq!(
        upper[0].resolution,
        Some(muundo_core::models::CallResolution::Outside),
        "{upper:?}"
    );
}
