//! Phase P4 of the closures plan, for Python: a call written in a lambda is
//! the lambda's, where it was the function's around it. P2 reads the rest:
//! `self` through the class around the lambda, a captured local through the
//! function that binds it. A comprehension is no function a user names, and
//! its calls stay its function's.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A tree of files, analysed.
fn analysed(files: &[(&str, &str)]) -> muundo_core::AnalysisReport {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir: PathBuf = std::env::temp_dir().join(format!(
        "muundo-python-lambdas-{}-{}",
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

const IN_A_METHOD: &str = "class Store:
    def get(self):
        return 1


class C:
    def m(self):
        return 1

    def outer(self):
        s = Store()
        f = lambda: self.m()
        g = lambda: s.get()
        h = lambda: (lambda: self.m())()
        return [self.m() for _ in range(3)]

    @classmethod
    def make(cls):
        return (lambda: cls())()


class K:
    def m(self):
        return 1

    key = lambda self: self.m()
";

/// Each lambda owns what it calls, a lambda in a lambda included: `self`
/// is read through the class around it, `s` through `outer`, which binds
/// it. The comprehension's call is `outer`'s, and no comprehension is an
/// entity. A RESOLUTION MAY CHANGE TOO: a lambda in a class body was the
/// module's code, its `self.m()` undetermined; it is `K`'s, and reaches
/// `K::m`.
#[test]
fn a_call_in_a_lambda_is_the_lambdas() {
    let report = analysed(&[("c.py", IN_A_METHOD)]);
    assert_eq!(
        on(&report, 12, "m"),
        vec!["c.py::C::outer::<lambda1> -> c.py::C::m [Some(InTree)]"]
    );
    assert_eq!(
        on(&report, 13, "get"),
        vec!["c.py::C::outer::<lambda2> -> c.py::Store::get [Some(InTree)]"]
    );
    assert_eq!(
        on(&report, 14, "m"),
        vec!["c.py::C::outer::<lambda4> -> c.py::C::m [Some(InTree)]"]
    );
    assert_eq!(
        on(&report, 15, "m"),
        vec!["c.py::C::outer -> c.py::C::m [Some(InTree)]"]
    );
    assert_eq!(
        on(&report, 19, "cls"),
        vec!["c.py::C::make::<lambda5> -> cls [Some(Undetermined)]"]
    );
    assert_eq!(
        on(&report, 26, "m"),
        vec!["c.py::K::<lambda6> -> c.py::K::m [Some(InTree)]"]
    );
    let anonymous: Vec<&str> = report
        .entities
        .iter()
        .filter(|e| e.name.starts_with('<'))
        .map(|e| e.name.as_str())
        .collect();
    assert_eq!(
        anonymous,
        [
            "<lambda1>",
            "<lambda2>",
            "<lambda3>",
            "<lambda4>",
            "<lambda5>",
            "<lambda6>"
        ]
    );
}

const HIDDEN: &str = "class Store:
    def get(self):
        return 1


class Other:
    def get(self):
        return 2


def outer():
    s = Store()
    f = lambda s: s.get()
    g = lambda o=Other(): o.get()
    return f, g
";

/// A lambda's parameter hides the local of the function around it: its `s`
/// is what it is passed, not `outer`'s `Store`. Its default is evaluated
/// where the lambda is written, so `Other()` is `outer`'s call.
#[test]
fn a_lambdas_parameter_hides_and_its_default_is_its_definers() {
    let report = analysed(&[("h.py", HIDDEN)]);
    assert_eq!(
        on(&report, 13, "get"),
        vec!["h.py::outer::<lambda1> -> s.get [Some(Undetermined)]"]
    );
    assert_eq!(
        on(&report, 14, "Other"),
        vec!["h.py::outer -> h.py::Other [Some(InTree)]"]
    );
}

const PASSED: &str = "def apply(f):
    return f()


def g():
    return 1


def run():
    a = lambda: 0
    return apply(lambda: g())
";

/// The lambda a call passes is named as its entity is — second of the
/// file, after the one `a` holds — so `f()` in `apply` reaches it, and
/// what it calls is its own, not `run`'s.
#[test]
fn a_lambda_passed_is_the_entity_that_calls() {
    let report = analysed(&[("s.py", PASSED)]);
    assert_eq!(
        on(&report, 2, "lambda2>"),
        vec!["s.py::apply -> s.py::run::<lambda2> [Some(InTree)]"]
    );
    assert_eq!(
        on(&report, 11, "g"),
        vec!["s.py::run::<lambda2> -> s.py::g [Some(InTree)]"]
    );
}

/// A named function takes no lambda's name on the line they share: in a
/// one-line `def f(x): return lambda: 1 if x else 2` the `def`, met first in
/// the cyclomatic pass, took `f::<lambda1>` and the lambda's `if` with it,
/// as the C++ one-liner of phase P4 did.
#[test]
fn a_one_line_def_keeps_its_own_complexity() {
    let report = analysed(&[("c.py", "def f(x): return lambda: 1 if x else 2\n")]);
    let cc = |qn: &str| report.metrics_by_entity[qn].cyclomatic_complexity;
    assert_eq!((cc("c.py::f"), cc("c.py::f::<lambda1>")), (1, 2));
}
