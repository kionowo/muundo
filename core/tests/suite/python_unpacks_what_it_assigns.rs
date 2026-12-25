//! `a, (b, (c, d)) = func1, (func2, (func3, func4))` — Python unpacking.
//!
//! A dispatch table written as an assignment. The pairing read one flat
//! `pattern_list` against one flat `expression_list` and stopped there, so a
//! nested target bound nothing and a starred one bound the wrong values.
//!
//! Three things the pairing has to get right, each its own test below: NESTING,
//! a STARRED target (the names after it are counted from the end), and where an
//! assignment CHAIN ends — `f, b = c, e = g, h` puts an assignment on the right,
//! and what fills the outer targets is what fills the inner ones.
//!
//! And which write a call sees: a name bound twice in one scope holds what the
//! nearest line ABOVE the call put there.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-python-unpack-{}-{}",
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

/// Four functions, written once.
const FOUR: &str = "def func1():\n\
                    \x20   pass\n\
                    \n\
                    def func2():\n\
                    \x20   pass\n\
                    \n\
                    def func3():\n\
                    \x20   pass\n\
                    \n\
                    def func4():\n\
                    \x20   pass\n\
                    \n";

/// A nested target binds every name in it.
#[test]
fn a_nested_target_binds_every_name() {
    let dir = scratch();
    put(
        &dir,
        "main.py",
        &format!(
            "{FOUR}a, (b, (c, d)) = func1, (func2, (func3, func4))\n\
             a()\n\
             b()\n\
             c()\n\
             d()\n"
        ),
    );

    let found = calls(&dir);
    for (line, wanted) in [(14, "func1"), (15, "func2"), (16, "func3"), (17, "func4")] {
        assert_eq!(
            on_line(&found, line),
            vec![format!("main.py::{wanted}")],
            "line {line} holds {wanted}: {found:?}",
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// The names after a starred target are counted from the END.
#[test]
fn a_starred_target_leaves_the_last_name_last() {
    let dir = scratch();
    put(
        &dir,
        "main.py",
        &format!(
            "{FOUR}a, *rest, c = func1, func2, func3, func4\n\
             a()\n\
             c()\n"
        ),
    );

    let found = calls(&dir);
    assert_eq!(
        on_line(&found, 14),
        vec!["main.py::func1"],
        "the first name takes the first value: {found:?}",
    );
    assert_eq!(
        on_line(&found, 15),
        vec!["main.py::func4"],
        "and the last takes the LAST, not the second: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// An assignment chain fills both sets of targets.
#[test]
fn a_chain_fills_both_sets_of_targets() {
    let dir = scratch();
    put(
        &dir,
        "main.py",
        &format!(
            "{FOUR}f, g = c, d = func1, func2\n\
             f()\n\
             g()\n\
             c()\n\
             d()\n"
        ),
    );

    let found = calls(&dir);
    for (line, wanted) in [(14, "func1"), (15, "func2"), (16, "func1"), (17, "func2")] {
        assert_eq!(
            on_line(&found, line),
            vec![format!("main.py::{wanted}")],
            "line {line} holds {wanted}: {found:?}",
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// The call sees the nearest write ABOVE it.
#[test]
fn a_call_sees_the_nearest_write_above_it() {
    let dir = scratch();
    put(
        &dir,
        "main.py",
        &format!(
            "{FOUR}a = b = func1\n\
             b()\n\
             \n\
             a = b = func2\n\
             a()\n"
        ),
    );

    let found = calls(&dir);
    assert_eq!(
        on_line(&found, 14),
        vec!["main.py::func1"],
        "before the second write, the first one holds: {found:?}",
    );
    assert_eq!(
        on_line(&found, 17),
        vec!["main.py::func2"],
        "after it, the second: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A pattern that does not line up binds nothing.
///
/// Three names against two values is a program that raises at run time, and a
/// guess there would be an edge nobody wrote.
#[test]
fn a_pattern_that_does_not_line_up_binds_nothing() {
    let dir = scratch();
    put(
        &dir,
        "main.py",
        &format!(
            "{FOUR}a, b, c = func1, func2\n\
             a()\n"
        ),
    );

    let found = calls(&dir);
    assert!(
        on_line(&found, 14).is_empty(),
        "nothing is bound: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A name bound to a BOUND METHOD is the call on that method.
///
/// `b = a.func` is not a call, so nothing was placed on that line and no rule
/// that reads a receiver could see one. `a.func()` written out resolves already;
/// this is the same call given a name first.
#[test]
fn a_name_bound_to_a_bound_method_reaches_it() {
    let dir = scratch();
    put(
        &dir,
        "main.py",
        "class MyClass:\n\
         \x20   def func(self):\n\
         \x20       pass\n\
         \n\
         a = MyClass()\n\
         b = a.func\n\
         b()\n",
    );

    let found = calls(&dir);
    assert_eq!(
        on_line(&found, 7),
        vec!["main.py::MyClass::func"],
        "the alias reaches the method: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// And through unpacking, which is where the corpus writes it.
#[test]
fn bound_methods_survive_being_unpacked() {
    let dir = scratch();
    put(
        &dir,
        "main.py",
        "class MyClass:\n\
         \x20   def func1(self):\n\
         \x20       pass\n\
         \n\
         \x20   def func2(self):\n\
         \x20       pass\n\
         \n\
         a = MyClass()\n\
         c, (d, e) = a.func1, (a.func2, a.func1)\n\
         c()\n\
         d()\n",
    );

    let found = calls(&dir);
    assert_eq!(
        on_line(&found, 10),
        vec!["main.py::MyClass::func1"],
        "{found:?}",
    );
    assert_eq!(
        on_line(&found, 11),
        vec!["main.py::MyClass::func2"],
        "{found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// An object a call returns is followed where the function says what it
/// builds: `make()` returns the `MyClass` it constructs.
#[test]
fn an_object_a_factory_builds_is_followed() {
    let dir = scratch();
    put(
        &dir,
        "main.py",
        "class MyClass:\n\
         \x20   def func(self):\n\
         \x20       pass\n\
         \n\
         def make():\n\
         \x20   return MyClass()\n\
         \n\
         b = make().func\n\
         b()\n",
    );

    let found = calls(&dir);
    assert_eq!(
        on_line(&found, 9),
        vec!["main.py::MyClass::func"],
        "`make()` builds a `MyClass`: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}
