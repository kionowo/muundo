//! Python writes no types, so what a name HOLDS is the only evidence there is.
//!
//! The Python parser filled no value bindings at all, while Rust, TypeScript and
//! Kotlin all did — so `a = MyClass()` then `a.func()`, the most ordinary pair of
//! lines in the language, reached nothing. Against the PyCG corpus: 35.2 % of the
//! calls it says land in the tree become 53.0 %.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-python-holds-{}-{}",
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
fn answers(dir: &Path) -> Vec<(String, String)> {
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.to_path_buf(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    report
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

/// `a = MyClass()` then `a.func()`.
#[test]
fn a_name_filled_by_a_construction_carries_that_type() {
    let dir = scratch();
    put(
        &dir,
        "main.py",
        "class MyClass:\n\
         \x20   def func(self):\n\
         \x20       pass\n\
         \n\
         \n\
         a = MyClass()\n\
         a.func()\n",
    );
    let found = answers(&dir);
    assert!(
        reached(&found, "MyClass::func"),
        "`a` holds a MyClass: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `a = b = func1` and `a, b = func1, func2` — the name IS the function.
#[test]
fn a_name_bound_to_a_function_calls_it() {
    let dir = scratch();
    put(
        &dir,
        "main.py",
        "def func1():\n    pass\n\n\ndef func2():\n    pass\n\n\ndef func3():\n    pass\n\n\n\
         a = b = func1\n\
         b()\n\
         c, d = func2, func3\n\
         c()\n\
         d()\n",
    );
    let found = answers(&dir);
    for wanted in ["::func1", "::func2", "::func3"] {
        assert!(reached(&found, wanted), "{wanted} is called: {found:?}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A parameter holds what every caller puts in it — and nothing when they
/// disagree.
#[test]
fn a_parameter_holds_what_its_callers_all_pass() {
    let dir = scratch();
    put(
        &dir,
        "agreed.py",
        "def target():\n    pass\n\n\n\
         def run(fn):\n\
         \x20   fn()\n\
         \n\
         \n\
         def first():\n\
         \x20   run(target)\n\
         \n\
         \n\
         def second():\n\
         \x20   run(target)\n",
    );
    put(
        &dir,
        "split.py",
        "def one():\n    pass\n\n\ndef two():\n    pass\n\n\n\
         def dispatch(fn):\n\
         \x20   fn()\n\
         \n\
         \n\
         def a():\n\
         \x20   dispatch(one)\n\
         \n\
         \n\
         def b():\n\
         \x20   dispatch(two)\n",
    );

    let found = answers(&dir);
    assert!(
        reached(&found, "agreed.py::target"),
        "both callers pass `target`: {found:?}",
    );
    // TWO DIFFERENT FUNCTIONS ARE NEITHER THE ANSWER. The parameter holds
    // either, depending on the caller, and the call site does not say which:
    // naming one would be wrong half the time, and naming both names a call
    // that does not run.
    assert!(
        !reached(&found, "split.py::one") && !reached(&found, "split.py::two"),
        "the callers pass two functions, and the call names neither: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// PyCG's `classes/assigned_self_call`: `a = self` then `a.func1()` reaches
/// the caller's own class — and a module-level `b = self`-shaped name outside
/// any class reaches nothing, rather than every class in the file.
#[test]
fn a_name_holding_self_holds_the_callers_class() {
    let dir = scratch();
    put(
        &dir,
        "main.py",
        "class MyClass:\n\
         \x20   def func1(self):\n\
         \x20       pass\n\
         \n\
         \x20   def func2(self):\n\
         \x20       a = self\n\
         \x20       a.func1()\n\
         \n\
         \n\
         class Other:\n\
         \x20   def func1(self):\n\
         \x20       pass\n\
         \n\
         \n\
         def free(self):\n\
         \x20   b = self\n\
         \x20   b.func1()\n",
    );
    let found = answers(&dir);
    assert!(
        reached(&found, "MyClass::func1"),
        "`a` is the MyClass the method runs on: {found:?}",
    );
    assert!(
        !reached(&found, "Other::func1"),
        "a `self` outside a class is no class of the file: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}
