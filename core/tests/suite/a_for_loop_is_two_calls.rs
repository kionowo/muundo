//! `for i in c:` runs `c.__iter__()` and then `c.__next__()` until it raises.
//!
//! The source writes neither, so muundo saw no call at all — and a class that
//! defines its own `__iter__`, reached by a loop and nothing else, looked dead to
//! every reachability question the report answers.
//!
//! The two calls are written as `<the iterable>.__iter__` and `.__next__`, which
//! means every rule that resolves a receiver already resolves them: a
//! construction, a name bound to one, a field whose type the source writes. No
//! new resolution rule, only a call the reader was not emitting.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-for-loop-{}-{}",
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

/// Every callee muundo named, with the answer it carries.
fn calls(dir: &Path) -> Vec<(String, String)> {
    muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.to_path_buf(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds")
    .call_edges
    .iter()
    .map(|e| (e.callee.clone(), format!("{:?}", e.resolution)))
    .collect()
}

/// Was this target reached in the tree?
fn reached(found: &[(String, String)], wanted: &str) -> bool {
    found
        .iter()
        .any(|(callee, answer)| callee.ends_with(wanted) && answer == "Some(InTree)")
}

/// A class with the iteration protocol on it, written once.
const CLS: &str = "class Cls:\n\
                   \x20   def __init__(self, top=0):\n\
                   \x20       self.top = top\n\
                   \n\
                   \x20   def __iter__(self):\n\
                   \x20       self.n = 0\n\
                   \x20       return self\n\
                   \n\
                   \x20   def __next__(self):\n\
                   \x20       raise StopIteration\n\
                   \n";

/// Iterating a construction reaches both members.
#[test]
fn iterating_a_construction_reaches_both_members() {
    let dir = scratch();
    put(
        &dir,
        "main.py",
        &format!("{CLS}for i in Cls(3):\n    pass\n"),
    );

    let found = calls(&dir);
    assert!(reached(&found, "main.py::Cls::__iter__"), "{found:?}");
    assert!(reached(&found, "main.py::Cls::__next__"), "{found:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// And so does iterating a name bound to one.
#[test]
fn iterating_a_bound_name_reaches_both_members() {
    let dir = scratch();
    put(
        &dir,
        "main.py",
        &format!("{CLS}c = Cls()\n\nfor i in c:\n    pass\n"),
    );

    let found = calls(&dir);
    assert!(reached(&found, "main.py::Cls::__iter__"), "{found:?}");
    assert!(reached(&found, "main.py::Cls::__next__"), "{found:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Inside a method, the loop's calls belong to that method.
#[test]
fn the_calls_belong_to_the_function_the_loop_is_in() {
    let dir = scratch();
    put(
        &dir,
        "main.py",
        &format!(
            "{CLS}def walk():\n\
             \x20   for i in Cls():\n\
             \x20       pass\n"
        ),
    );

    let callers: Vec<String> = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.to_path_buf(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds")
    .call_edges
    .iter()
    .filter(|e| e.callee.ends_with("__iter__"))
    .map(|e| e.caller.clone())
    .collect();
    assert_eq!(
        callers,
        vec!["main.py::walk".to_string()],
        "the loop's calls are the enclosing function's",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Iterating something this tree does not declare reaches nothing in it.
#[test]
fn iterating_a_list_reaches_nothing_of_ours() {
    let dir = scratch();
    put(
        &dir,
        "main.py",
        "def go(items):\n\
         \x20   for i in items:\n\
         \x20       pass\n",
    );

    let found = calls(&dir);
    assert!(
        found.iter().all(|(_, answer)| answer != "Some(InTree)"),
        "nothing here declares `__iter__`: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}
