//! The closures plan's phase P3: a PHP closure is an entity, the calls
//! written in it are its own, and a closed holder's closures are reached
//! from the function calling what it hands back.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A tree of files, analysed.
fn analysed(files: &[(&str, &str)]) -> muundo_core::AnalysisReport {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir: PathBuf = std::env::temp_dir().join(format!(
        "muundo-php-closures-{}-{}",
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

/// The edges of one line, with their answers.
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

/// Whether the analysis reached a declaration.
fn reached(report: &muundo_core::AnalysisReport, qualified: &str) -> bool {
    report.reachable_from_entry.iter().any(|r| r == qualified)
}

/// Whether the report declares an entity of this name.
fn declared(report: &muundo_core::AnalysisReport, qualified: &str) -> bool {
    report
        .entities
        .iter()
        .any(|e| e.qualified_name == qualified)
}

const IN_A_METHOD: &str = "<?php
class B { public function go() {} }
class A {
    public function helper() {}
    public function outer($a) {
        if ($a) { return null; }
        $b = new B();
        $f = function ($x) use ($b) {
            $this->helper();
            $b->go();
            if ($x) { return 1; }
            return 2;
        };
        $g = static fn ($y) => $y ? 1 : 2;
        function named_inside() { return 3; }
        return $f;
    }
}
";

/// A closure in a method is a method of its class, named after the method,
/// with its own calls — `$this` is the class's, a captured `$b` is what the
/// method put there — and its own complexity, out of the method's. A
/// function declared inside keeps the name the source wrote.
#[test]
fn a_php_closure_is_an_entity_that_holds_its_calls_and_its_complexity() {
    let report = analysed(&[("a.php", IN_A_METHOD)]);
    let closure = "a.php::A::outer::<closure#1>";
    assert_eq!(
        on(&report, 9),
        vec![format!("{closure} -> a.php::A::helper [Some(InTree)]")]
    );
    assert_eq!(
        on(&report, 10),
        vec![format!("{closure} -> a.php::B::go [Some(InTree)]")]
    );
    let entity = report
        .entities
        .iter()
        .find(|e| e.qualified_name == closure)
        .expect("the closure is an entity");
    assert_eq!(entity.entity_type, muundo_core::EntityKind::Method);
    assert_eq!(
        entity.metadata.get("anonymous"),
        Some(&serde_json::Value::Bool(true))
    );
    assert!(declared(&report, "a.php::A::outer::<closure#2>"));
    assert!(declared(&report, "a.php::A::outer::named_inside"));
    let cc = |qn: &str| report.metrics_by_entity[qn].cyclomatic_complexity;
    assert_eq!(
        (
            cc("a.php::A::outer"),
            cc(closure),
            cc("a.php::A::outer::<closure#2>")
        ),
        (2, 2, 2)
    );
}

const AT_THE_TOP: &str = "<?php
function format() { return 1; }
function outer() {
    return fn () => $this->format();
}
$run = function () { return format(); };
";

/// A closure outside any function is the file's; `$this` in a closure of a
/// free function is no class's, and is never the file's `format`.
#[test]
fn a_closure_at_the_top_is_the_files_and_its_this_is_no_class() {
    let report = analysed(&[("t.php", AT_THE_TOP)]);
    assert_eq!(
        on(&report, 6),
        vec!["t.php::<closure#1> -> t.php::format [Some(InTree)]".to_string()]
    );
    let line_4 = on(&report, 4);
    assert_eq!(line_4.len(), 1);
    assert!(line_4[0].starts_with("t.php::outer::<closure#1> -> "));
    assert!(!line_4[0].contains("-> t.php::format "), "{line_4:?}");
}

const ANONYMOUS_FORMATTER: &str = "<?php
class T {
    public function test() {
        $inner = new class {
            public function format($r) { return $r; }
            public function formatBatch(array $rs) {
                return array_map(fn ($r) => $this->format($r), $rs);
            }
        };
        return $inner;
    }
}
";

/// monolog's `RedactingFormatterTest`: an arrow function in a method of an
/// anonymous class calls the `format` beside that method.
#[test]
fn this_in_a_closure_is_the_one_of_the_method_defining_it() {
    let report = analysed(&[("t.php", ANONYMOUS_FORMATTER)]);
    let found = on(&report, 7);
    assert!(
        found.contains(
            &"t.php::T::test::formatBatch::<closure#1> -> t.php::T::test::format [Some(InTree)]"
                .to_string()
        ),
        "{found:?}"
    );
}

/// PHP-Parser's parser: a closure per rule kept in a property, run by the
/// base class's `parse` through a local copy and one element of it.
fn parser_with(writer: &str, elsewhere: &str) -> String {
    format!(
        "<?php
abstract class Base {{
    protected array $callbacks;
    public function parse($rule) {{
        $callbacks = $this->callbacks;
        $callback = $callbacks[$rule];
        return $callback($this, $rule);
    }}
}}
class One extends Base {{
    protected function init() {{
        {writer}
    }}
}}
class Node {{ public function __construct() {{}} }}
{elsewhere}
"
    )
}

const CLOSURES: &str =
    "$this->callbacks = [0 => null, 1 => static function ($self, $rule) { return new Node(); }];";

/// Every write of the holder is a literal of closures the tree declares:
/// reaching `parse` reaches each closure it may run, and what that builds,
/// though nothing calls the `init` writing them. No call edge is added.
#[test]
fn a_closed_holder_reaches_every_closure_it_is_written_with() {
    // A closure bound to read the holder writes nothing: PHP-Parser's
    // `NodeTraverserTest` reads `visitors` so.
    // Nor can `NodeTraverser`'s `$node->$name = …` write a protected one.
    let peek = "function peek($o) { return (function () { return $this->callbacks; })->bindTo($o, Base::class); }
class Walker { public function walk($node, $name) { $node->$name = null; } }";
    let report = analysed(&[("src/P.php", &parser_with(CLOSURES, peek))]);
    assert!(reached(&report, "src/P.php::Base::parse"));
    assert!(!reached(&report, "src/P.php::One::init"));
    assert!(reached(&report, "src/P.php::One::init::<closure#1>"));
    assert!(reached(&report, "src/P.php::Node::__construct"));
    assert!(!on(&report, 7).iter().any(|edge| edge.contains("<closure#")));
}

/// A holder written otherwise even once is open, and its closures are not
/// reached from the site: merged, given a parameter, holding a string
/// callable, written through another object, written in a closure that
/// `Closure::bind` gives another `$this`, or public and written under a
/// computed name elsewhere.
#[test]
fn a_holder_written_otherwise_even_once_is_open() {
    let open = [
        (
            CLOSURES.to_string(),
            "class Two extends Base { public function add($f) { $this->callbacks = array_merge($this->callbacks, [$f]); } }",
        ),
        (
            CLOSURES.to_string(),
            "class Two extends Base { public function set(array $given) { $this->callbacks = $given; } }",
        ),
        (
            "$this->callbacks = [1 => static function ($self, $rule) { return new Node(); }, 2 => 'strlen'];".to_string(),
            "",
        ),
        (
            CLOSURES.to_string(),
            "function poke(Base $b) { $b->callbacks = []; }",
        ),
        (
            CLOSURES.to_string(),
            "function rebind($o) { return Closure::bind(function () { $this->callbacks = []; }, $o, Base::class); }",
        ),
        (
            CLOSURES.to_string(),
            "class Walker { public function walk($node, $name) { $node->$name = null; } } // public",
        ),
        // Redeclared `public` below the declaring class, then written from
        // outside: the review's f1.
        (
            CLOSURES.to_string(),
            "class Pub extends Base { public array $callbacks; }
class Evil { public function f(Pub $p) { $p->callbacks = [[new Node, 'run']]; } }",
        ),
        (
            CLOSURES.to_string(),
            "class Pub extends Base { public function __construct(public array $callbacks) {} }",
        ),
        // A default value is a write: f4.
        (CLOSURES.to_string(), "// default"),
        // `extract()` in the site's function: f7.
        (CLOSURES.to_string(), "// extract"),
        // A capture by reference writes the local.
        (CLOSURES.to_string(), "// use-ref"),
    ];
    for (writer, elsewhere) in open {
        let mut tree = parser_with(&writer, elsewhere);
        if elsewhere.ends_with("// public") {
            tree = tree.replace("protected array $callbacks", "public array $callbacks");
        }
        if elsewhere == "// default" {
            tree = tree.replace(
                "protected array $callbacks;",
                "protected array $callbacks = ['Node::make'];",
            );
        }
        if elsewhere == "// extract" {
            tree = tree.replace(
                "$callback = $callbacks[$rule];",
                "$callback = $callbacks[$rule]; extract($_GET);",
            );
        }
        if elsewhere == "// use-ref" {
            tree = tree.replace(
                "$callback = $callbacks[$rule];",
                "$callback = $callbacks[$rule]; $f = function () use (&$callback) { $callback = 'strlen'; }; $f();",
            );
        }
        let report = analysed(&[("src/P.php", &tree)]);
        assert!(reached(&report, "src/P.php::Base::parse"));
        assert!(declared(&report, "src/P.php::One::init::<closure#1>"));
        assert!(
            !reached(&report, "src/P.php::One::init::<closure#1>"),
            "{writer} {elsewhere}"
        );
    }
}

const SIBLING: &str = "<?php
abstract class Base { protected array $callbacks; }
class Node { public function __construct() {} public static function make() { return 2; } }
class One extends Base {
    public function init() { $this->callbacks = [static function ($s, $r) { return new Node(); }]; }
    public function parse($rule) { $callbacks = $this->callbacks; $callback = $callbacks[$rule]; return $callback($this, $rule); }
}
class Two extends Base { public function f(One $o) { $o->callbacks = ['Node::make']; } }
";

/// A protected property is open to every class below the one DECLARING it,
/// not only to the site's: `Two`, beside the site's `One`, writes
/// `$o->callbacks` on a `One` (the review's f3).
#[test]
fn a_sibling_below_the_declaring_class_may_write_the_holder() {
    let report = analysed(&[("src/P.php", SIBLING)]);
    assert!(reached(&report, "src/P.php::One::parse"));
    assert!(declared(&report, "src/P.php::One::init::<closure#1>"));
    assert!(!reached(&report, "src/P.php::One::init::<closure#1>"));
}

/// Impact and a diff follow the closed holder too, from the snapshot alone:
/// a change to a closure `callbacks` is written with reaches the callers of
/// `parse`, which runs it — PHP-Parser's `$reduceCallbacks` closures reach
/// whoever calls `doParse` — though no call edge names the closure and
/// nothing calls the `init` defining it.
#[test]
fn a_changed_closure_of_a_closed_holder_reaches_the_callers_of_its_site() {
    let caller = "function main(Base $b) { return $b->parse(1); }";
    let before = analysed(&[("src/P.php", &parser_with(CLOSURES, caller))]);
    let closure = "src/P.php::One::init::<closure#1>";
    let index = muundo_core::index::SnapshotIndex::build(&before);
    let spec = muundo_core::index::QuerySpec {
        depth: 2,
        max_items: None,
        offset: 0,
    };
    let callers: Vec<String> = muundo_core::impact::impact(&index, closure, &spec)
        .expect("an answer")
        .result
        .callers
        .into_iter()
        .map(|c| c.entity)
        .collect();
    assert!(
        callers.iter().any(|c| c == "src/P.php::main"),
        "the impact of {closure} misses main: {callers:?}"
    );
    let changed = "$this->callbacks = [0 => null, 1 => static function ($self, $rule) { $n = new Node(); return $n; }];";
    let after = analysed(&[("src/P.php", &parser_with(changed, caller))]);
    let out = muundo_core::diff::diff(
        &before,
        &after,
        &muundo_core::diff::DiffSpec {
            depth: 2,
            max_items: None,
        },
    );
    assert!(
        out.revalidate
            .entities
            .iter()
            .any(|e| e == "src/P.php::main"),
        "the diff's revalidation misses main: {:?}",
        out.revalidate.entities
    );
}
