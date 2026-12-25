//! Phase P4 of the closures plan, for JavaScript and TypeScript: an arrow or
//! a `function () {}` that no name is bound to is an entity,
//! `parent::<closure#N>`, and the calls written in it are its own. One
//! called where it is written — `(() => …)()`, `(function () {…})()` — is
//! the callee of that call. A callable bound to a name keeps it, an inline
//! route callback keeps its `<route_handler#N>`, and a callback at the top
//! of a file — `describe('…', () => …)` — is the file's.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A tree of files, analysed.
fn analysed(files: &[(&str, &str)]) -> muundo_core::AnalysisReport {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir: PathBuf = std::env::temp_dir().join(format!(
        "muundo-js-closures-{}-{}",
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

/// The edges of one line of `file` naming `callee`, with their callers and
/// answers.
fn on(report: &muundo_core::AnalysisReport, file: &str, line: u32, callee: &str) -> Vec<String> {
    let mut found: Vec<String> = report
        .call_edges
        .iter()
        .filter(|e| e.file_path == file && e.line_number == line && e.callee.ends_with(callee))
        .map(|e| format!("{} -> {} [{:?}]", e.caller, e.callee, e.resolution))
        .collect();
    found.sort();
    found
}

/// The anonymous entities of one file, by qualified name, with their kind.
fn anonymous(
    report: &muundo_core::AnalysisReport,
    file: &str,
) -> Vec<(String, muundo_core::EntityKind)> {
    let mut found: Vec<(String, muundo_core::EntityKind)> = report
        .entities
        .iter()
        .filter(|e| e.file_path == file)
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

const JS: &str = "class A {
  helper() {}
  outer(x) {
    [1].forEach((v) => {
      this.helper();
      if (x) { return; }
    });
    [2].map(function () { return 1; });
    (() => { this.helper(); })();
    (function () { other(); })();
    const named = () => this.helper();
    named();
  }
}
function other() {}
describe('x', () => {
  it('y', () => { other(); });
});
app.get('/r', (req, res) => { other(); });
class B {
  k() {}
  make() {
    const api = { m: function () { this.k(); } };
    return api;
  }
}
";

/// An arrow or a `function () {}` no name is bound to is the closure of the
/// function around it, a method in a class, with its own calls and
/// complexity; one called where it is written is the callee. A callable
/// bound to a name keeps it; a top-level callback is the file's; an inline
/// route callback is its `<route_handler#N>` and nothing else.
#[test]
fn a_javascript_closure_owns_its_calls() {
    let report = analysed(&[("app.js", JS)]);
    let outer = "app.js::A::outer";
    assert_eq!(
        on(&report, "app.js", 5, "helper"),
        vec![format!(
            "{outer}::<closure#1> -> app.js::A::helper [Some(InTree)]"
        )]
    );
    assert_eq!(
        on(&report, "app.js", 9, ""),
        vec![
            format!("{outer} -> {outer}::<closure#3> [Some(InTree)]"),
            format!("{outer}::<closure#3> -> app.js::A::helper [Some(InTree)]"),
        ]
    );
    assert_eq!(
        on(&report, "app.js", 10, ""),
        vec![
            format!("{outer} -> {outer}::<closure#4> [Some(InTree)]"),
            format!("{outer}::<closure#4> -> app.js::other [Some(InTree)]"),
        ]
    );
    // Bound to a name, it keeps it.
    assert_eq!(
        on(&report, "app.js", 11, "helper"),
        vec![format!(
            "{outer}::named -> app.js::A::helper [Some(InTree)]"
        )]
    );
    // At the top of the file, the file's; in it, its own.
    assert_eq!(
        on(&report, "app.js", 17, "other"),
        vec!["app.js::<closure#1>::<closure#1> -> app.js::other [Some(InTree)]"]
    );
    assert_eq!(
        on(&report, "app.js", 17, "it")
            .iter()
            .map(|e| e.split(" -> ").next().unwrap_or_default().to_string())
            .collect::<Vec<_>>(),
        vec!["app.js::<closure#1>"]
    );
    // The inline route callback is one entity, `<route_handler#1>`.
    assert_eq!(
        on(&report, "app.js", 19, "other"),
        vec!["app.js::<route_handler#1> -> app.js::other [Some(InTree)]"]
    );
    let method = muundo_core::EntityKind::Method;
    let function = muundo_core::EntityKind::Function;
    assert_eq!(
        anonymous(&report, "app.js"),
        [
            ("app.js::<closure#1>".to_string(), function.clone()),
            (
                "app.js::<closure#1>::<closure#1>".to_string(),
                function.clone()
            ),
            ("app.js::<route_handler#1>".to_string(), function),
            (format!("{outer}::<closure#1>"), method.clone()),
            (format!("{outer}::<closure#2>"), method.clone()),
            (format!("{outer}::<closure#3>"), method.clone()),
            (format!("{outer}::<closure#4>"), method),
        ]
    );
    let cc = |qn: &str| report.metrics_by_entity[qn].cyclomatic_complexity;
    assert_eq!(cc(&format!("{outer}::<closure#1>")), 2);
    assert_eq!(cc(outer), 1);
}

/// `m: function () {}` in an object literal: its `this` is the object, not
/// the class whose method writes the literal (the P2 leftover).
#[test]
fn a_function_in_an_object_literal_has_no_class_for_this() {
    let report = analysed(&[("app.js", JS)]);
    let found = on(&report, "app.js", 23, "k");
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(
        found[0].starts_with("app.js::B::make::api::m -> "),
        "{found:?}"
    );
    assert!(!found[0].contains("app.js::B::k"), "{found:?}");
}

const ONE_LINE: &str = "const f = (a) => { if (a) { return 0; } return [1].map((x) => x); };\n";

/// A named arrow on its closure's line takes no name of the closure's, nor
/// its complexity: `f`'s `if` is not the callback's.
#[test]
fn a_named_arrow_takes_no_closures_name_on_its_line() {
    let report = analysed(&[("one.js", ONE_LINE)]);
    let cc = |qn: &str| report.metrics_by_entity[qn].cyclomatic_complexity;
    assert_eq!(cc("one.js::f::<closure#1>"), 1);
}

const THIS: &str = "class A {
  k() {}
  field = () => { this.k(); };
  ffield = function () { this.k(); };
  m() {
    [1].forEach((v) => { this.k(); });
    [1].forEach(function () { this.k(); });
    [1].forEach(function () { this.k(); }.bind(this));
    (function () { this.k(); }).call(this);
    function inner() { this.k(); }
    var v = function () { this.k(); };
    const obj = { a() { this.k(); }, b: function () { this.k(); }, c: () => { this.k(); } };
    [1].forEach(function () { [2].map(() => this.k()); });
  }
  get g() { [1].map(() => this.k()); return 1; }
  *gen() { yield [1].map(() => this.k()); }
}
function k() {}
describe('x', function* () { k(); });
";

/// `this` is bound where the source binds it: an arrow reads its definer's,
/// a class field its instance's, a `function` handed `this` that one; a
/// `function` declared or bound to a name inside a method, or handed to
/// someone, its caller's, which nothing names; a member of an object
/// literal, shorthand or not, the literal's — no class in any of those.
#[test]
fn this_is_bound_where_the_source_binds_it() {
    let report = analysed(&[("this.js", THIS)]);
    let bound = |line: u32| {
        report
            .call_edges
            .iter()
            .filter(|e| e.line_number == line && e.callee == "this.js::A::k")
            .count()
    };
    let lines: Vec<(u32, usize)> = (3..=16).map(|line| (line, bound(line))).collect();
    assert_eq!(
        lines,
        vec![
            (3, 1),
            (4, 1),
            (5, 0),
            (6, 1),
            (7, 0),
            (8, 1),
            (9, 1),
            (10, 0),
            (11, 0),
            (12, 1),
            (13, 0),
            (14, 0),
            (15, 1),
            (16, 1),
        ]
    );
    // A generator handed to `describe` is the file's closure.
    assert_eq!(
        on(&report, "this.js", 19, "k"),
        vec!["this.js::<closure#1> -> this.js::k [Some(InTree)]"]
    );
}

const RUST_B: &str = "fn main() {\n    let b = String::new();\n    let _ = b.to_owned();\n}\n";

/// A name a JavaScript file declares says nothing of a Rust call: pulldown-
/// cmark's bundled `commonmark.min.js` declares a `b`, and `b.to_owned()`
/// in `strings.rs` was no longer said to leave the tree.
#[test]
fn a_name_declared_in_another_language_decides_nothing() {
    let alone = analysed(&[("s.rs", RUST_B)]);
    let beside = analysed(&[("s.rs", RUST_B), ("m.js", "var b = function () {};\n")]);
    let answer = |report: &muundo_core::AnalysisReport| {
        report
            .call_edges
            .iter()
            .filter(|e| e.callee.ends_with("to_owned"))
            .map(|e| format!("{:?} {:?}", e.resolution, e.placed_by))
            .collect::<Vec<_>>()
    };
    assert_eq!(answer(&alone), answer(&beside));
}

const JS_TEST: &str = "function helper() {}
describe('suite', () => {
  it('works', () => { helper(); });
});
";

/// A top-level callback of a test file is test code, as the file is.
#[test]
fn a_top_level_callback_of_a_test_is_test_code() {
    let report = analysed(&[("lib.test.js", JS_TEST)]);
    assert_eq!(
        on(&report, "lib.test.js", 3, "helper"),
        vec!["lib.test.js::<closure#1>::<closure#1> -> lib.test.js::helper [Some(InTree)]"]
    );
    assert!(test_code(&report, "lib.test.js::<closure#1>"));
    assert!(test_code(&report, "lib.test.js::<closure#1>::<closure#1>"));
}

const TS: &str = "export class Store {
  private save(): void {}
  load(items: number[]): void {
    items.forEach((n) => {
      this.save();
    });
    (() => this.save())();
  }
}
";

/// The same in TypeScript, whose extractor reads the JavaScript one's shapes.
#[test]
fn a_typescript_closure_owns_its_calls() {
    let report = analysed(&[("store.ts", TS)]);
    let load = "store.ts::Store::load";
    assert_eq!(
        on(&report, "store.ts", 5, "save"),
        vec![format!(
            "{load}::<closure#1> -> store.ts::Store::save [Some(InTree)]"
        )]
    );
    assert_eq!(
        on(&report, "store.ts", 7, ""),
        vec![
            format!("{load} -> {load}::<closure#2> [Some(InTree)]"),
            format!("{load}::<closure#2> -> store.ts::Store::save [Some(InTree)]"),
        ]
    );
    let method = muundo_core::EntityKind::Method;
    assert_eq!(
        anonymous(&report, "store.ts"),
        [
            (format!("{load}::<closure#1>"), method.clone()),
            (format!("{load}::<closure#2>"), method),
        ]
    );
}
