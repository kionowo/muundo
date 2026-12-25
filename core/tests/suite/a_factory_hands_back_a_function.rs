//! `def make(): return handler` then `a = make()` and `a()`.
//!
//! The name holds the RESULT of a call, and the result is a function because the
//! one it called hands one back BY NAME. Python writes a factory that way and
//! declares no type that says so, so nothing in the calling file said what `a`
//! was.
//!
//! The rule runs where the call that FILLED the name has already been placed,
//! which is what lets it work for a method — `b = a.func1()` reaches a
//! declaration no bare name could — and for a `for` loop's variable, filled by
//! the `__next__` the loop calls.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-python-factory-{}-{}",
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

/// A factory in the same file.
#[test]
fn a_factory_hands_back_the_function_it_names() {
    let dir = scratch();
    put(
        &dir,
        "main.py",
        "def handler():\n\
         \x20   pass\n\
         \n\
         def make():\n\
         \x20   return handler\n\
         \n\
         a = make()\n\
         a()\n",
    );

    let found = calls(&dir);
    assert!(reached(&found, "main.py::handler"), "{found:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The name is looked for where the FACTORY is, not where the call is.
#[test]
fn the_returned_name_is_looked_for_in_the_factorys_file() {
    let dir = scratch();
    put(
        &dir,
        "lib.py",
        "def handler():\n\
         \x20   pass\n\
         \n\
         def make():\n\
         \x20   return handler\n",
    );
    put(
        &dir,
        "main.py",
        "from lib import make\n\
         \n\
         a = make()\n\
         a()\n",
    );

    let found = calls(&dir);
    assert!(reached(&found, "lib.py::handler"), "{found:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A method may be the factory, and `return self.other` may be what it hands
/// back.
#[test]
fn a_method_may_be_the_factory() {
    let dir = scratch();
    put(
        &dir,
        "main.py",
        "class MyClass:\n\
         \x20   def func2(self):\n\
         \x20       pass\n\
         \n\
         \x20   def func1(self):\n\
         \x20       return self.func2\n\
         \n\
         a = MyClass()\n\
         b = a.func1()\n\
         b()\n",
    );

    let found = calls(&dir);
    assert!(reached(&found, "main.py::MyClass::func2"), "{found:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// And a `for` loop's variable holds what `__next__` handed back.
#[test]
fn a_loop_variable_holds_what_next_handed_back() {
    let dir = scratch();
    put(
        &dir,
        "main.py",
        "def handler():\n\
         \x20   pass\n\
         \n\
         class Cls:\n\
         \x20   def __iter__(self):\n\
         \x20       return self\n\
         \n\
         \x20   def __next__(self):\n\
         \x20       return handler\n\
         \n\
         for i in Cls():\n\
         \x20   i()\n",
    );

    let found = calls(&dir);
    assert!(reached(&found, "main.py::handler"), "{found:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A return that is not a plain name hands back a value, not a function.
#[test]
fn a_returned_expression_names_nothing() {
    let dir = scratch();
    put(
        &dir,
        "main.py",
        "def handler():\n\
         \x20   pass\n\
         \n\
         def make():\n\
         \x20   return handler()\n\
         \n\
         a = make()\n\
         a()\n",
    );

    let found = calls(&dir);
    // `make` reaches `handler`, and `a()` reaches nothing: what `handler`
    // returned is not written down anywhere.
    assert_eq!(
        found
            .iter()
            .filter(|(callee, answer)| callee.ends_with("::handler") && answer == "Some(InTree)")
            .count(),
        1,
        "only the call inside `make` reaches it: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}
