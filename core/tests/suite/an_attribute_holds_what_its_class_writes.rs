//! `self.handler = self.on_click` in `__init__`, then `self.handler()` in
//! another method — and `self.client = Client()`, then `self.client.send()`.
//!
//! Python declares no field. What an instance attribute holds is what the
//! class writes into it, and that is the only evidence there is for a call on
//! it. Every write the instance could have seen is read — the caller's class,
//! the classes it inherits from, the classes that inherit from it — and they
//! must all agree. A write this reader does not follow, or a write on anything
//! but `self`, leaves the call without an answer rather than with a guess.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-python-attribute-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// What the call on `line` of `main.py` reached, and whether in the tree:
/// `(callee, in the tree)`.
fn at_line(source: &str, line: u32) -> (String, bool) {
    let (callee, resolution) = answered_at(source, line);
    (
        callee,
        resolution == Some(muundo_core::models::CallResolution::InTree),
    )
}

/// What the call on `line` of `main.py` reached, and the answer given for it.
fn answered_at(source: &str, line: u32) -> (String, Option<muundo_core::models::CallResolution>) {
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
    (found[0].callee.clone(), found[0].resolution)
}

/// Two classes and a factory every test below writes into.
const DECLARED: &str = "\
class A:
    def func(self):
        pass

class C:
    def func(self):
        pass

def handler():
    pass

def make():
    return handler
";

/// Lines of `DECLARED`, so a test's own lines are counted from after it.
const BELOW: u32 = 13;

#[test]
fn a_bound_method_written_in_init_is_what_the_attribute_calls() {
    let source = format!(
        "{DECLARED}\
class B:
    def __init__(self):
        self.cb = self.helper
    def helper(self):
        pass
    def run(self):
        self.cb()
"
    );
    assert_eq!(
        at_line(&source, BELOW + 7),
        ("main.py::B::helper".to_string(), true)
    );
}

#[test]
fn a_construction_says_which_class_a_method_on_the_attribute_is_on() {
    let source = format!(
        "{DECLARED}\
class B:
    def __init__(self):
        self.a = None
    def start(self):
        self.a = A()
    def run(self):
        self.a.func()
"
    );
    // `None` first: calling it would raise, so the call that runs reached A.
    assert_eq!(
        at_line(&source, BELOW + 7),
        ("main.py::A::func".to_string(), true)
    );
}

#[test]
fn a_factory_written_into_the_attribute_hands_back_its_function() {
    let source = format!(
        "{DECLARED}\
class B:
    def __init__(self):
        self.h = make()
    def run(self):
        self.h()
"
    );
    assert_eq!(
        at_line(&source, BELOW + 5),
        ("main.py::handler".to_string(), true)
    );
}

#[test]
fn two_writes_that_disagree_leave_the_call_unanswered() {
    let source = format!(
        "{DECLARED}\
class B:
    def __init__(self, flag):
        if flag:
            self.x = A()
        else:
            self.x = C()
    def run(self):
        self.x.func()
"
    );
    assert!(!at_line(&source, BELOW + 8).1);
}

#[test]
fn a_parameter_written_into_the_attribute_is_not_read() {
    let source = format!(
        "{DECLARED}\
class B:
    def __init__(self, x):
        self.x = x
    def run(self):
        self.x.func()
"
    );
    assert!(!at_line(&source, BELOW + 5).1);
}

#[test]
fn a_write_from_outside_the_class_refuses_the_answer() {
    let source = format!(
        "{DECLARED}\
class B:
    def __init__(self):
        self.y = A()
    def run(self):
        self.y.func()

b = B()
b.y = C()
"
    );
    assert!(!at_line(&source, BELOW + 5).1);
}

#[test]
fn a_subclass_writing_something_else_refuses_the_base_its_answer() {
    let source = format!(
        "{DECLARED}\
class Base:
    def __init__(self):
        self.z = A()
    def run(self):
        self.z.func()

class Sub(Base):
    def __init__(self):
        self.z = C()
"
    );
    assert!(!at_line(&source, BELOW + 5).1);
}

#[test]
fn a_sibling_class_is_not_the_self_of_another() {
    // `Sub` writes `C()`, but an instance of `Sub` never runs `Other.go`.
    let source = format!(
        "{DECLARED}\
class Base:
    def __init__(self):
        self.z = A()

class Sub(Base):
    def __init__(self):
        self.z = C()

class Other(Base):
    def go(self):
        self.z.func()
"
    );
    assert_eq!(
        at_line(&source, BELOW + 11),
        ("main.py::A::func".to_string(), true)
    );
}

#[test]
fn an_augmented_write_is_one_this_reader_does_not_follow() {
    let source = format!(
        "{DECLARED}\
class B:
    def __init__(self):
        self.p = A()
        self.p += 1
    def run(self):
        self.p.func()
"
    );
    assert!(!at_line(&source, BELOW + 6).1);
}

#[test]
fn a_method_an_instance_attribute_hides_is_not_the_answer() {
    // After `self.w = self.other`, `self.w()` runs `other`; before it, `w`.
    let source = format!(
        "{DECLARED}\
class B:
    def __init__(self):
        self.w = self.other
    def w(self):
        pass
    def other(self):
        pass
    def run(self):
        self.w()
"
    );
    assert!(!at_line(&source, BELOW + 9).1);
}

#[test]
fn a_property_is_not_hidden_by_writing_its_name() {
    // Writing `self.size` goes through the property's setter.
    let source = format!(
        "{DECLARED}\
class B:
    def __init__(self):
        self.size = 3
    @property
    def size(self):
        return 1
    @size.setter
    def size(self, value):
        pass
    def run(self):
        self.size()
"
    );
    assert!(at_line(&source, BELOW + 11).1);
}

/// `self.repo = repo` in `__init__`, then a call on it, then constructions.
fn filled_by_constructions(constructions: &str) -> String {
    format!(
        "{DECLARED}\
class Service:
    def __init__(self, repo, on_done=None):
        self.repo = repo
        self.on_done = on_done
    def run(self):
        self.repo.func()
        self.on_done()

{constructions}"
    )
}

#[test]
fn a_parameter_holds_the_class_every_construction_passes() {
    let source =
        filled_by_constructions("a = A()\nService(a, on_done=handler)\nService(A(), handler)\n");
    assert_eq!(
        at_line(&source, BELOW + 6),
        ("main.py::A::func".to_string(), true)
    );
    assert_eq!(
        at_line(&source, BELOW + 7),
        ("main.py::handler".to_string(), true)
    );
}

#[test]
fn two_constructions_passing_different_classes_settle_nothing() {
    let source = filled_by_constructions("Service(A(), handler)\nService(C(), handler)\n");
    assert!(!at_line(&source, BELOW + 6).1);
}

#[test]
fn a_subclass_constructs_through_the_same_init_and_is_refused() {
    let source = filled_by_constructions(
        "class Sub(Service):\n    pass\n\nService(A(), handler)\nSub(C(), handler)\n",
    );
    assert!(!at_line(&source, BELOW + 6).1);
}

#[test]
fn a_member_some_class_writes_is_not_said_to_leave_the_tree() {
    let source = format!(
        "{DECLARED}\
class B:
    def __init__(self):
        self.smth = self.func
    def func(self):
        pass

def run(b):
    b.smth()
"
    );
    // `b` may be a `B`, and then the call reaches `B.func`: "nothing
    // declares it" would be false.
    assert_eq!(
        answered_at(&source, BELOW + 8).1,
        Some(muundo_core::models::CallResolution::Undetermined)
    );
}

#[test]
fn a_slot_written_with_a_member_in_its_key_writes_no_attribute() {
    let source = format!(
        "{DECLARED}\
d = {{}}
d[handler.lower()] = 1

def run(s):
    s.lower()
"
    );
    assert_eq!(
        answered_at(&source, BELOW + 5).1,
        Some(muundo_core::models::CallResolution::Outside)
    );
}

#[test]
fn a_literal_or_a_typed_parameter_written_into_the_attribute_cannot_be_called() {
    let source = format!(
        "{DECLARED}\
from typing import Optional

class Result:
    def __init__(self, error: Optional[str] = None):
        self.error = error
        self.fmt = \"x\"

def run(log):
    log.error()
    log.fmt()
"
    );
    for line in [BELOW + 9, BELOW + 10] {
        assert_eq!(
            answered_at(&source, line).1,
            Some(muundo_core::models::CallResolution::Outside)
        );
    }
}

#[test]
fn a_literal_written_first_is_skipped_like_none() {
    let source = format!(
        "{DECLARED}\
class B:
    def __init__(self):
        self.cb = []
    def start(self):
        self.cb = self.helper
    def helper(self):
        pass
    def run(self):
        self.cb()
"
    );
    assert_eq!(
        at_line(&source, BELOW + 9),
        ("main.py::B::helper".to_string(), true)
    );
}
