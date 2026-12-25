//! `func1(d)` then `d["a"]()` inside `func1`, and `b = make()` then
//! `b["a"]()` where `make` returns the table.
//!
//! What a slot holds is proved in the scope that wrote it. Passed to a
//! function, it is read at each call site; returned by one, at each `return`.
//! Every site and every return must prove the slot and agree on it, and the
//! scope that reads must not have written that slot in a way it cannot name.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-python-dispatch-call-{}-{}",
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
        .filter(|e| e.line_number == line)
        .collect();
    assert_eq!(found.len(), 1, "one call on line {line}: {found:?}");
    (found[0].resolution == Some(muundo_core::models::CallResolution::InTree))
        .then(|| found[0].callee.clone())
}

/// Two functions every test calls through a table; six lines.
const TWO: &str = "\
def func1():
    pass

def func2():
    pass

";

#[test]
fn a_table_passed_to_a_function_is_read_there() {
    let source = format!(
        "{TWO}\
def run(d):
    d[\"a\"]()

d = {{\"a\": func2}}
run(d)
"
    );
    assert_eq!(reached(&source, 8), Some("main.py::func2".to_string()));
}

#[test]
fn two_callers_passing_different_tables_settle_nothing() {
    let source = format!(
        "{TWO}\
def run(d):
    d[\"a\"]()

run({{\"a\": func1}})
d = {{\"a\": func2}}
run(d)
e = {{\"a\": func1}}
run(e)
"
    );
    assert_eq!(reached(&source, 8), None);
}

#[test]
fn a_caller_passing_something_unproved_settles_nothing() {
    let source = format!(
        "{TWO}\
def run(d):
    d[\"a\"]()

d = {{\"a\": func2}}
run(d)
run(load())
"
    );
    assert_eq!(reached(&source, 8), None);
}

#[test]
fn a_slot_the_function_writes_is_its_own() {
    let source = format!(
        "{TWO}\
def run(d):
    d[\"a\"] = func1
    d[\"a\"]()
    d[\"b\"] = load()
    d[\"b\"]()

d = {{\"a\": func2, \"b\": func2}}
run(d)
"
    );
    assert_eq!(reached(&source, 9), Some("main.py::func1".to_string()));
    // Written with what this reader cannot name: not the caller's either.
    assert_eq!(reached(&source, 11), None);
}

#[test]
fn a_slot_written_on_one_path_is_not_the_callers() {
    let source = format!(
        "{TWO}\
def run(d, flag):
    if flag:
        d[\"a\"] = load()
    d[\"a\"]()

d = {{\"a\": func2}}
run(d, True)
"
    );
    assert_eq!(reached(&source, 10), None);
}

#[test]
fn a_table_a_function_returns_is_read_by_its_caller() {
    let source = format!(
        "{TWO}\
def make():
    d = {{\"a\": func2}}
    return d

b = make()
b[\"a\"]()
"
    );
    assert_eq!(reached(&source, 12), Some("main.py::func2".to_string()));
}

#[test]
fn two_returns_that_disagree_settle_nothing() {
    let source = format!(
        "{TWO}\
def make(flag):
    if flag:
        return {{\"a\": func1}}
    d = {{\"a\": func2}}
    return d

b = make(True)
b[\"a\"]()
"
    );
    // The first return hands back a literal this reader does not follow.
    assert_eq!(reached(&source, 14), None);
}

#[test]
fn a_returned_table_that_escaped_proves_nothing() {
    let source = format!(
        "{TWO}\
def make():
    d = {{\"a\": func2}}
    keep(d)
    return d

b = make()
b[\"a\"]()
"
    );
    assert_eq!(reached(&source, 13), None);
}

#[test]
fn a_nested_function_using_the_table_still_stops_the_answer() {
    let source = format!(
        "{TWO}\
d = {{\"a\": func2}}

def later():
    d[\"a\"] = func1

d[\"a\"]()
"
    );
    assert_eq!(reached(&source, 12), None);
}
