//! Phase P4 of the closures plan, for Go, Rust and C++: a function literal,
//! a closure and a lambda are entities, and the calls written in them are
//! their own. One called where it is written — `go func() { … }()`, `(|| …)()`,
//! `[] { … }()` — is the callee of that call. P2 reads the rest: `this` and
//! the receiver through the function around them, a captured local through
//! the function that binds it, a parameter of their own before either.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A tree of files, analysed.
fn analysed(files: &[(&str, &str)]) -> muundo_core::AnalysisReport {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir: PathBuf = std::env::temp_dir().join(format!(
        "muundo-sys-closures-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    for (path, body) in files {
        let at = Path::new(&dir).join(path);
        std::fs::create_dir_all(at.parent().expect("a parent")).expect("dir");
        std::fs::write(at, body).expect("write");
    }
    muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir,
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds")
}

/// The edges of one line naming `callee`, with their callers and answers.
fn on(report: &muundo_core::AnalysisReport, line: u32, callee: &str) -> Vec<String> {
    let mut found: Vec<String> = report
        .call_edges
        .iter()
        .filter(|e| e.line_number == line && e.callee.ends_with(callee))
        .map(|e| format!("{} -> {} [{:?}]", e.caller, e.callee, e.resolution))
        .collect();
    found.sort();
    found
}

/// The anonymous entities of a report, by qualified name, with their kind.
fn anonymous(report: &muundo_core::AnalysisReport) -> Vec<(String, muundo_core::EntityKind)> {
    let mut found: Vec<(String, muundo_core::EntityKind)> = report
        .entities
        .iter()
        .filter(|e| e.metadata.get("anonymous") == Some(&serde_json::Value::Bool(true)))
        .map(|e| (e.qualified_name.clone(), e.entity_type.clone()))
        .collect();
    found.sort_by(|a, b| a.0.cmp(&b.0));
    found
}

/// Whether the entity of that name is test code.
fn test_code(report: &muundo_core::AnalysisReport, qn: &str) -> bool {
    report
        .entities
        .iter()
        .find(|e| e.qualified_name == qn)
        .unwrap_or_else(|| panic!("no entity {qn}"))
        .non_production
        .is_some()
}

const GO: &str = "package main

type B struct{}

func (b *B) Go() {}

type A struct{}

func (a *A) helper() {}
func (a *A) outer(x bool) {
\tif x {
\t\treturn
\t}
\tf := func() {
\t\ta.helper()
\t\tif x {
\t\t\treturn
\t\t}
\t}
\tgo func() { a.helper() }()
\tdefer func() { a.helper() }()
\tg := func(a *B) { a.Go() }
\tf()
\tg(nil)
}

var top = func() { helper2() }

func helper2() {}
";

const GO_TEST: &str = "package main

import \"testing\"

func TestTop(t *testing.T) {
\tt.Run(\"x\", func(t *testing.T) { helper2() })
}
";

/// A Go function literal in a method is a method, named after it, with its
/// own calls and complexity; `go` and `defer` call the literal they write,
/// which is the callee. Its own parameter hides the receiver it shadows. At
/// package level the literal is the file's; in a test file, test code.
#[test]
fn a_go_function_literal_owns_its_calls() {
    let report = analysed(&[("a.go", GO), ("a_test.go", GO_TEST)]);
    let outer = "a.go::A::outer";
    assert_eq!(
        on(&report, 15, "helper"),
        vec![format!(
            "{outer}::<closure#1> -> a.go::A::helper [Some(InTree)]"
        )]
    );
    assert_eq!(
        on(&report, 20, ""),
        vec![
            format!("{outer} -> {outer}::<closure#2> [Some(InTree)]"),
            format!("{outer}::<closure#2> -> a.go::A::helper [Some(InTree)]"),
        ]
    );
    assert_eq!(
        on(&report, 21, ""),
        vec![
            format!("{outer} -> {outer}::<closure#3> [Some(InTree)]"),
            format!("{outer}::<closure#3> -> a.go::A::helper [Some(InTree)]"),
        ]
    );
    // Its own `a` hides the receiver: not `A`'s, and nothing says it is a `B`.
    assert_eq!(
        on(&report, 22, "Go"),
        vec![format!("{outer}::<closure#4> -> a.Go [Some(Undetermined)]")]
    );
    assert_eq!(
        on(&report, 27, "helper2"),
        vec!["a.go::<closure#1> -> a.go::helper2 [Some(InTree)]"]
    );
    let method = muundo_core::EntityKind::Method;
    let function = muundo_core::EntityKind::Function;
    assert_eq!(
        anonymous(&report),
        [
            ("a.go::<closure#1>".to_string(), function.clone()),
            (format!("{outer}::<closure#1>"), method.clone()),
            (format!("{outer}::<closure#2>"), method.clone()),
            (format!("{outer}::<closure#3>"), method.clone()),
            (format!("{outer}::<closure#4>"), method),
            ("a_test.go::TestTop::<closure#1>".to_string(), function),
        ]
    );
    let cc = |qn: &str| report.metrics_by_entity[qn].cyclomatic_complexity;
    assert_eq!(cc(&format!("{outer}::<closure#1>")), 2);
    assert!(test_code(&report, "a_test.go::TestTop::<closure#1>"));
    assert!(!test_code(&report, "a.go::<closure#1>"));
}

const RUST: &str = "struct B;
impl B {
    fn go(&self) {}
}
struct A;
impl A {
    fn helper(&self) {}
    fn outer(&self, x: bool) {
        if x {
            return;
        }
        let f = || {
            self.helper();
            if x {
                return;
            }
        };
        (|| self.helper())();
        let g = move |s: &B| s.go();
        f();
        g(&B);
        let _later = async { self.helper() };
    }
}
static TOP: fn() = || free();
fn free() {}
#[cfg(test)]
mod tests {
    #[test]
    fn t() {
        let h = || super::free();
        h();
    }
}
";

/// A Rust closure in a method is a method with its own calls and
/// complexity; `(|| …)()` calls the closure it writes. An `async` block is
/// no entity: its calls stay the function's. In a `static` the closure is
/// the file's; in a `#[test]`, test code.
#[test]
fn a_rust_closure_owns_its_calls() {
    let report = analysed(&[("src/lib.rs", RUST)]);
    let outer = "src/lib.rs::A::outer";
    assert_eq!(
        on(&report, 13, "helper"),
        vec![format!(
            "{outer}::<closure#1> -> src/lib.rs::A::helper [Some(InTree)]"
        )]
    );
    assert_eq!(
        on(&report, 18, ""),
        vec![
            format!("{outer} -> {outer}::<closure#2> [Some(InTree)]"),
            format!("{outer}::<closure#2> -> src/lib.rs::A::helper [Some(InTree)]"),
        ]
    );
    assert_eq!(
        on(&report, 19, "go"),
        vec![format!(
            "{outer}::<closure#3> -> src/lib.rs::B::go [Some(InTree)]"
        )]
    );
    assert_eq!(
        on(&report, 22, "helper"),
        vec![format!("{outer} -> src/lib.rs::A::helper [Some(InTree)]")]
    );
    assert_eq!(
        on(&report, 25, "free"),
        vec!["src/lib.rs::<closure#1> -> src/lib.rs::free [Some(InTree)]"]
    );
    let method = muundo_core::EntityKind::Method;
    let function = muundo_core::EntityKind::Function;
    assert_eq!(
        anonymous(&report),
        [
            ("src/lib.rs::<closure#1>".to_string(), function.clone()),
            (format!("{outer}::<closure#1>"), method.clone()),
            (format!("{outer}::<closure#2>"), method.clone()),
            (format!("{outer}::<closure#3>"), method),
            ("src/lib.rs::t::<closure#1>".to_string(), function),
        ]
    );
    let cc = |qn: &str| report.metrics_by_entity[qn].cyclomatic_complexity;
    assert_eq!((cc(outer), cc(&format!("{outer}::<closure#1>"))), (2, 2));
    assert!(test_code(&report, "src/lib.rs::t::<closure#1>"));
    assert!(!test_code(&report, "src/lib.rs::<closure#1>"));
}

/// The edges of one line naming `callee`, with how each was placed.
fn placed(report: &muundo_core::AnalysisReport, line: u32, callee: &str) -> Vec<String> {
    let mut found: Vec<String> = report
        .call_edges
        .iter()
        .filter(|e| e.line_number == line && e.callee.ends_with(callee))
        .map(|e| format!("{} -> {} [{:?}]", e.caller, e.callee, e.placed_by))
        .collect();
    found.sort();
    found
}

const RUST_SCOPES: &str = "struct T;
impl T {
    fn test(&self) {}
}
struct R;
impl R {
    fn make() -> R {
        R
    }
    fn test(&self, test: &T) {
        let f = || test.test();
        let g = || R::make();
        f();
        g();
    }
}
";

/// A Rust closure reads the scope of the function it is written in: `R::`
/// names the `impl` around `R::test`, and `test.test()` the local `test`,
/// not the scope `test` the closure is named under.
#[test]
fn a_rust_closure_reads_the_scope_of_its_function() {
    let report = analysed(&[("src/lib.rs", RUST_SCOPES)]);
    let closure = "src/lib.rs::R::test::<closure#";
    assert_eq!(
        placed(&report, 11, "test"),
        vec![format!(
            "{closure}1> -> src/lib.rs::T::test [Some(WrittenType)]"
        )]
    );
    assert_eq!(
        placed(&report, 12, "make"),
        vec![format!(
            "{closure}2> -> src/lib.rs::R::make [Some(SelfReceiver)]"
        )]
    );
}

const RUST_ELEMENTS: &str = "struct T;
impl T {
    fn test(&self) {}
}
struct R {
    held: Vec<(T, bool)>,
}
impl R {
    fn each(&self) {
        self.held.iter().for_each(|a| a.0.test());
    }
}
";

/// `self` in a closure is its method's: `a` takes the elements of
/// `self.held`, and `a.0` the `T` each holds first.
#[test]
fn a_rust_closure_reads_self_as_its_method_does() {
    let report = analysed(&[("src/lib.rs", RUST_ELEMENTS)]);
    assert_eq!(
        placed(&report, 10, "test"),
        vec!["src/lib.rs::R::each::<closure#1> -> src/lib.rs::T::test [Some(ReturnType)]"]
    );
}

const CPP_SCOPES: &str = "namespace ns {
void helper2(int a) {}
struct S {
  void m();
  void own() {}
};
void S::m() {
  auto f = [this](int v) {
    helper2(v);
    own();
  };
}
}
";

/// A C++ lambda reads the scope of the function it is written in: the
/// namespace function beside `S::m`, and the member of `S`.
#[test]
fn a_cpp_lambda_reads_the_scope_of_its_function() {
    let report = analysed(&[("a.cc", CPP_SCOPES)]);
    let closure = "a.cc::ns::S::m::<closure#1>";
    assert_eq!(
        placed(&report, 9, "helper2"),
        vec![format!(
            "{closure} -> a.cc::ns::helper2 [Some(CallersFile)]"
        )]
    );
    assert_eq!(
        placed(&report, 10, "own"),
        vec![format!(
            "{closure} -> a.cc::ns::S::own [Some(SelfReceiver)]"
        )]
    );
}

const CPP_INIT_CAPTURE: &str = "void v() {
  auto f = [q = [] { return 1; }()]() { return q; };
}
";

/// A lambda written in an init-capture is evaluated by the function around
/// the lambda capturing it, and is named under that function, not under the
/// lambda whose body has not begun.
#[test]
fn a_lambda_in_an_init_capture_is_its_functions() {
    let report = analysed(&[("a.cc", CPP_INIT_CAPTURE)]);
    assert_eq!(
        on(&report, 2, "closure#2>"),
        vec!["a.cc::v -> a.cc::v::<closure#2> [Some(InTree)]"]
    );
    let function = muundo_core::EntityKind::Function;
    assert_eq!(
        anonymous(&report),
        [
            ("a.cc::v::<closure#1>".to_string(), function.clone()),
            ("a.cc::v::<closure#2>".to_string(), function),
        ]
    );
}

const CPP: &str = "int make() { return 1; }
void consume(int v) {}
struct B {
  void go() {}
};
struct A {
  void helper() {}
  void outer(bool x);
  void (*field)() = [] { make(); };
};
void A::outer(bool x) {
  if (x) {
    return;
  }
  auto f = [&]() {
    helper();
    if (x) {
      return;
    }
  };
  [this]() { helper(); }();
  auto g = [](B* b) { b->go(); };
  auto h = [v = make()]() { consume(v); };
  f();
}
void one() { auto k = [] { if (true) {} }; }
";

/// A C++ lambda owns its calls and its complexity, a method where its
/// definer is one — an out-of-line definer included — and `[…] { … }()`
/// calls the lambda it writes. An init-capture is evaluated by the function
/// around the lambda. In a member's initializer the class is the parent.
#[test]
fn a_cpp_lambda_owns_its_calls() {
    let report = analysed(&[("a.cc", CPP)]);
    let outer = "a.cc::A::outer";
    assert_eq!(
        on(&report, 9, "make"),
        vec!["a.cc::A::<closure#1> -> a.cc::make [Some(InTree)]"]
    );
    assert_eq!(
        on(&report, 16, "helper"),
        vec![format!(
            "{outer}::<closure#1> -> a.cc::A::helper [Some(InTree)]"
        )]
    );
    assert_eq!(
        on(&report, 21, ""),
        vec![
            format!("{outer} -> {outer}::<closure#2> [Some(InTree)]"),
            format!("{outer}::<closure#2> -> a.cc::A::helper [Some(InTree)]"),
        ]
    );
    assert_eq!(
        on(&report, 22, "go"),
        vec![format!(
            "{outer}::<closure#3> -> a.cc::B::go [Some(InTree)]"
        )]
    );
    assert_eq!(
        on(&report, 23, ""),
        vec![
            format!("{outer} -> a.cc::make [Some(InTree)]"),
            format!("{outer}::<closure#4> -> a.cc::consume [Some(InTree)]"),
        ]
    );
    let method = muundo_core::EntityKind::Method;
    let function = muundo_core::EntityKind::Function;
    assert_eq!(
        anonymous(&report),
        [
            ("a.cc::A::<closure#1>".to_string(), method.clone()),
            (format!("{outer}::<closure#1>"), method.clone()),
            (format!("{outer}::<closure#2>"), method.clone()),
            (format!("{outer}::<closure#3>"), method.clone()),
            (format!("{outer}::<closure#4>"), method),
            ("a.cc::one::<closure#1>".to_string(), function),
        ]
    );
    let cc = |qn: &str| report.metrics_by_entity[qn].cyclomatic_complexity;
    assert_eq!(
        (
            cc(outer),
            cc(&format!("{outer}::<closure#1>")),
            cc("a.cc::one"),
            cc("a.cc::one::<closure#1>"),
        ),
        (2, 2, 1, 2)
    );
}
