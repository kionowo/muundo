//! `this`, `self` and captured locals, on the entities that are already nested
//! today: Java's and Kotlin's anonymous `run` (`A::outer::run`), the method
//! of a JavaScript object literal (`outer::obj::k`), Python's lambda
//! (`C::outer::<lambda1>`). A call written in one is in the class around it,
//! the function around it defines it, and an anonymous one has its own
//! complexity, out of its parent's.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A tree of files, analysed.
fn analysed(files: &[(&str, &str)]) -> muundo_core::AnalysisReport {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir: PathBuf = std::env::temp_dir().join(format!(
        "muundo-caller-three-ways-{}-{}",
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

/// The callees of one line, with their answers.
fn on(report: &muundo_core::AnalysisReport, line: u32) -> Vec<String> {
    let mut found: Vec<String> = report
        .call_edges
        .iter()
        .filter(|e| e.line_number == line)
        .map(|e| format!("{} -> {} [{:?}]", e.caller, e.callee, e.resolution))
        .collect();
    found.sort();
    found
}

const JAVA: &str = "class B {
    void go() {}
}
class A {
    private B b;
    void helper() {}
    public static void main(String[] args) {
        new A().outer();
    }
    void outer() {
        Runnable r = new Runnable() {
            public void run() {
                helper();
                b.go();
            }
        };
        r.run();
    }
}
";

/// In Java's anonymous `run`, a bare `helper()` and a field `b` are `A`'s,
/// the class around `A::outer`; and `run`, which no call names, is reached
/// with the `outer` that defines it, and so is what it calls.
#[test]
fn a_java_anonymous_method_is_in_the_class_around_it_and_reached_with_its_definer() {
    let report = analysed(&[("A.java", JAVA)]);
    assert_eq!(
        on(&report, 13),
        vec!["A.java::A::outer::run -> A.java::A::helper [Some(InTree)]".to_string()]
    );
    assert_eq!(
        on(&report, 14),
        vec!["A.java::A::outer::run -> A.java::B::go [Some(InTree)]".to_string()]
    );
    let reached = &report.reachable_from_entry;
    for qn in [
        "A.java::A::outer::run",
        "A.java::A::helper",
        "A.java::B::go",
    ] {
        assert!(reached.iter().any(|r| r == qn), "{qn} not in {reached:?}");
    }
}

const KOTLIN: &str = "class A {
    fun helper() {}
    fun outer() {
        val r = object : Runnable {
            override fun run() {
                helper()
            }
        }
        r.run()
    }
}
";

/// Kotlin's `object : Runnable` writes the same nesting, and the same class.
#[test]
fn a_kotlin_object_method_is_in_the_class_around_it() {
    let report = analysed(&[("A.kt", KOTLIN)]);
    assert_eq!(
        on(&report, 6),
        vec!["A.kt::A::outer::run -> A.kt::A::helper [Some(InTree)]".to_string()]
    );
}

const JAVASCRIPT: &str = "function z() {}
function outer() {
  const obj = {
    k() {
      z();
    },
  };
  return obj;
}
outer();
";

/// The method of an object literal is in no class; the function around it
/// defines it, so reaching `outer` reaches `k` and what `k` calls.
#[test]
fn a_javascript_literal_method_is_defined_by_the_function_around_it() {
    let report = analysed(&[("ky.js", JAVASCRIPT)]);
    assert_eq!(
        on(&report, 5),
        vec!["ky.js::outer::k -> ky.js::z [Some(InTree)]".to_string()]
    );
}

const PYTHON: &str = "class C:
    def m(self):
        return 1

    def outer(self):
        def inner():
            return self.m()
        return inner()

    def test_sorts(self):
        return sorted([1], key=lambda r: r if r else -r)
";

/// A nested `def` reads `self` as the method around it does; a lambda is
/// marked anonymous, measured on its own — its `if` is its own, not
/// `test_sorts`'s — and left out of the documentation's count.
#[test]
fn a_python_lambda_has_its_own_complexity_and_nothing_to_document() {
    let report = analysed(&[("c.py", PYTHON)]);
    assert_eq!(
        on(&report, 7),
        vec!["c.py::C::outer::inner -> c.py::C::m [Some(InTree)]".to_string()]
    );
    let cc = |qn: &str| report.metrics_by_entity[qn].cyclomatic_complexity;
    assert_eq!(cc("c.py::C::test_sorts"), 1);
    assert_eq!(cc("c.py::C::test_sorts::<lambda1>"), 2);
    let lambda = report
        .entities
        .iter()
        .find(|e| e.qualified_name == "c.py::C::test_sorts::<lambda1>")
        .expect("the lambda is an entity");
    assert_eq!(
        lambda.metadata.get("anonymous"),
        Some(&serde_json::Value::Bool(true))
    );
    assert_eq!(lambda.documented, None);
}

const IN_A_LAMBDA: &str = "def f(xs):\n    return sorted(xs, key=lambda r: r.v0 and r.v1 and r.v2 and r.v3 and r.v4 and r.v5 and r.v6 and r.v7 and r.v8 and r.v9 and r.v10)\n";

const IN_THE_FUNCTION: &str = "def f(r):\n    return r.v0 and r.v1 and r.v2 and r.v3 and r.v4 and r.v5 and r.v6 and r.v7 and r.v8 and r.v9 and r.v10\n";

/// Eleven conditions in a lambda are one complex function, as they are in
/// the function itself: pruning takes them out of `f`, and the risk still
/// counts them among the difficult ones and as the worst — the lambda is
/// left out of how many functions there are, not of how complex they are.
#[test]
fn a_complex_lambda_is_still_a_complex_function_to_the_risk() {
    let complexity = |source: &str| {
        analysed(&[("s.py", source)])
            .risk_index
            .expect("a risk index")
            .components
            .complexity
    };
    assert_eq!(complexity(IN_A_LAMBDA), complexity(IN_THE_FUNCTION));
}
