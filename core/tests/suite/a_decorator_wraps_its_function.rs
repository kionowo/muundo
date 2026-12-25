//! `@dec` above `def func` binds `func` to `dec(func)`. Where `dec` hands
//! back its nested `inner`, calling `func` calls `inner`, and the `f()`
//! inside `inner` calls the function `dec` was given.
//!
//! A decorator this tree does not declare, one written as a call, and one
//! handing back what it cannot name leave the call where it was.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-python-decorator-{}-{}",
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

/// A decorator handing back its nested `inner`; the call is on line 10 and
/// `inner` calls `f` on line 3.
const WRAPS: &str = "\
def dec(f):
    def inner():
        f()
    return inner

@dec
def func():
    pass

func()
";

#[test]
fn a_call_to_a_decorated_function_runs_what_the_decorator_hands_back() {
    assert_eq!(reached(WRAPS, 10), Some("main.py::dec::inner".to_string()));
}

#[test]
fn the_wrapper_calls_the_function_it_was_given() {
    assert_eq!(reached(WRAPS, 3), Some("main.py::func".to_string()));
}

#[test]
fn stacked_decorators_each_receive_what_the_one_below_made() {
    let source = "\
def dec1(f):
    def inner():
        return f()
    return inner

def dec2(f):
    def inner():
        return f()
    return inner

@dec1
@dec2
def func():
    pass

func()
";
    assert_eq!(
        reached(source, 16),
        Some("main.py::dec1::inner".to_string())
    );
    assert_eq!(reached(source, 3), Some("main.py::dec2::inner".to_string()));
    assert_eq!(reached(source, 8), Some("main.py::func".to_string()));
}

#[test]
fn a_decorator_handing_back_its_argument_leaves_the_function() {
    let source = "\
REGISTRY = []

def register(f):
    REGISTRY.append(f)
    return f

@register
def func():
    pass

func()
";
    assert_eq!(reached(source, 11), Some("main.py::func".to_string()));
}

#[test]
fn a_decorator_the_tree_does_not_declare_leaves_the_function() {
    let source = "\
import functools

@functools.cache
def func():
    pass

func()
";
    assert_eq!(reached(source, 7), Some("main.py::func".to_string()));
}

#[test]
fn a_decorator_written_as_a_call_leaves_the_function() {
    let source = "\
def make():
    def dec(f):
        return f
    return dec

@make()
def func():
    pass

func()
";
    assert_eq!(reached(source, 10), Some("main.py::func".to_string()));
}

#[test]
fn a_decorator_handing_back_an_expression_leaves_the_function() {
    let source = "\
def wrap(f):
    return f

def dec(f):
    return wrap(f)

@dec
def func():
    pass

func()
";
    assert_eq!(reached(source, 11), Some("main.py::func".to_string()));
}

#[test]
fn a_nested_def_s_own_parameter_hides_the_enclosing_one() {
    let source = "\
def dec(f):
    def inner(f):
        f()
    return inner

@dec
def func():
    pass

func()
";
    assert_eq!(reached(source, 3), None);
}
