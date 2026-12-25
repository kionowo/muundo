//! `d = {"a": func1}` then `d["a"]()` — a dispatch table.
//!
//! How Python writes dispatch when it does not write a class: a dict or a list
//! of functions, read back by a literal key. The extractor keeps the container's
//! name and drops the subscript, so every one of those calls arrived as the bare
//! word `d` and reached nothing — two whole categories of the PyCG corpus.
//!
//! What the rule refuses is as important as what it answers: a computed key names
//! no slot, and a container something called a method on may have had that slot
//! rewritten by code this reader does not follow.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-python-dispatch-{}-{}",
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

/// Every callee muundo named, with the line it was called on.
fn calls(dir: &Path) -> Vec<(u32, String, String)> {
    muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.to_path_buf(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds")
    .call_edges
    .iter()
    .map(|e| {
        (
            e.line_number,
            e.callee.clone(),
            format!("{:?}", e.resolution),
        )
    })
    .collect()
}

/// What muundo named for the call on that line.
fn on_line(found: &[(u32, String, String)], line: u32) -> Vec<&str> {
    found
        .iter()
        .filter(|(at, _, answer)| *at == line && answer == "Some(InTree)")
        .map(|(_, callee, _)| callee.as_str())
        .collect()
}

/// Two functions, written once.
const TWO: &str = "def func1():\n\
                   \x20   pass\n\
                   \n\
                   def func2():\n\
                   \x20   pass\n\
                   \n";

/// A dict literal read by a literal key, and a string key is not an int one.
#[test]
fn a_dict_literal_is_read_by_its_key() {
    let dir = scratch();
    put(
        &dir,
        "main.py",
        &format!(
            "{TWO}d = {{1: func1, \"1\": func2}}\n\
             d[1]()\n\
             d[\"1\"]()\n"
        ),
    );

    let found = calls(&dir);
    assert_eq!(
        on_line(&found, 8),
        vec!["main.py::func1"],
        "`d[1]` is the integer key: {found:?}",
    );
    assert_eq!(
        on_line(&found, 9),
        vec!["main.py::func2"],
        "and `d[\"1\"]` the string one: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A list literal is read by position.
#[test]
fn a_list_literal_is_read_by_position() {
    let dir = scratch();
    put(
        &dir,
        "main.py",
        &format!(
            "{TWO}a = [func1, func2]\n\
             a[0]()\n\
             a[1]()\n"
        ),
    );

    let found = calls(&dir);
    assert_eq!(on_line(&found, 8), vec!["main.py::func1"], "{found:?}");
    assert_eq!(on_line(&found, 9), vec!["main.py::func2"], "{found:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A later write to one slot is what the call after it reads.
#[test]
fn the_call_reads_the_nearest_write_to_that_slot() {
    let dir = scratch();
    put(
        &dir,
        "main.py",
        &format!(
            "{TWO}d = {{\"a\": func1}}\n\
             d[\"a\"]()\n\
             d[\"a\"] = func2\n\
             d[\"a\"]()\n"
        ),
    );

    let found = calls(&dir);
    assert_eq!(
        on_line(&found, 8),
        vec!["main.py::func1"],
        "before the second write: {found:?}",
    );
    assert_eq!(
        on_line(&found, 10),
        vec!["main.py::func2"],
        "after it: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A method call on the container stops the answer.
///
/// `d.pop("a")` takes the slot away, and a method this reader does not know may
/// put anything there. Knowing that SOMETHING happened is enough to stop
/// answering with what was last written down.
#[test]
fn a_method_on_the_container_stops_the_answer() {
    let dir = scratch();
    put(
        &dir,
        "main.py",
        &format!(
            "{TWO}d = {{\"a\": func1}}\n\
             d.pop(\"a\")\n\
             d[\"a\"]()\n"
        ),
    );

    let found = calls(&dir);
    assert!(
        on_line(&found, 9).is_empty(),
        "the slot's contents are no longer written down: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `update` with a literal writes the slots it names, and only those.
#[test]
fn an_update_with_a_literal_writes_its_slots() {
    let dir = scratch();
    put(
        &dir,
        "main.py",
        &format!(
            "{TWO}d = {{\"a\": func1, \"b\": func1}}\n\
             d.update({{\"a\": func2}})\n\
             d[\"a\"]()\n\
             d[\"b\"]()\n\
             d.update(b=func2)\n\
             d[\"b\"]()\n\
             d.update(other)\n\
             d[\"b\"]()\n"
        ),
    );

    let found = calls(&dir);
    assert_eq!(on_line(&found, 9), vec!["main.py::func2"], "{found:?}");
    assert_eq!(on_line(&found, 10), vec!["main.py::func1"], "{found:?}");
    assert_eq!(on_line(&found, 12), vec!["main.py::func2"], "{found:?}");
    assert!(
        on_line(&found, 14).is_empty(),
        "an update from something not written here proves nothing: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A computed key names no slot.
#[test]
fn a_computed_key_names_no_slot() {
    let dir = scratch();
    put(
        &dir,
        "main.py",
        &format!(
            "{TWO}d = {{\"a\": func1}}\n\
             which = \"A\".lower()\n\
             d[which]()\n"
        ),
    );

    let found = calls(&dir);
    assert!(
        on_line(&found, 9).is_empty(),
        "which slot `d[which]` reads is not written down: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A key held by a module constant — assigned once, to a literal — is that
/// literal.
#[test]
fn a_constant_key_names_its_slot() {
    let dir = scratch();
    put(
        &dir,
        "main.py",
        &format!(
            "{TWO}d = {{\"a\": func1, \"b\": func2}}\n\
             which = \"b\"\n\
             d[which]()\n"
        ),
    );

    let found = calls(&dir);
    assert_eq!(on_line(&found, 9), vec!["main.py::func2"], "{found:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A slot filled with a call's RESULT is not a function.
#[test]
fn a_slot_filled_by_a_call_is_not_answered() {
    let dir = scratch();
    put(
        &dir,
        "main.py",
        &format!(
            "{TWO}d = {{\"a\": func1()}}\n\
             d[\"a\"]()\n"
        ),
    );

    let found = calls(&dir);
    assert!(
        on_line(&found, 8).is_empty(),
        "the slot holds what `func1` returned, not `func1`: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}
