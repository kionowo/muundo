//! Dispatch in the graph layer: a call names the method the source decides —
//! the base's, the trait's, the interface's — and reachability, impact and a
//! diff's revalidation follow it on to every override or implementation a
//! type deriving from it writes. The call edges themselves never name them.
//!
//! One tree per language family: Python, Rust, PHP and Java.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use muundo_core::index::{QuerySpec, SnapshotIndex};
use muundo_core::models::AnalysisReport;

/// A tree of files, analysed.
fn analysed(files: &[(&str, &str)]) -> AnalysisReport {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir: PathBuf = std::env::temp_dir().join(format!(
        "muundo-dispatch-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    for (path, body) in files {
        let at = Path::new(&dir).join(path);
        std::fs::create_dir_all(at.parent().expect("a parent")).expect("dir");
        std::fs::write(at, body).expect("write");
    }
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    let _ = std::fs::remove_dir_all(&dir);
    report
}

/// Whether some reachable entity ends with `tail`.
fn reached(report: &AnalysisReport, tail: &str) -> bool {
    report
        .reachable_from_entry
        .iter()
        .any(|q| q.ends_with(tail))
}

/// Whether some call edge names an entity ending with `tail`.
fn an_edge_names(report: &AnalysisReport, tail: &str) -> bool {
    report.call_edges.iter().any(|e| e.callee.ends_with(tail))
}

/// The callers impact lists for the entity ending with `tail`, two hops up.
fn impact_callers(report: &AnalysisReport, tail: &str) -> Vec<String> {
    let index = SnapshotIndex::build(report);
    let asked = report
        .entities
        .iter()
        .find(|e| e.qualified_name.ends_with(tail))
        .unwrap_or_else(|| panic!("no entity ending in {tail}"))
        .qualified_name
        .clone();
    let spec = QuerySpec {
        depth: 2,
        max_items: None,
        offset: 0,
    };
    muundo_core::impact::impact(&index, &asked, &spec)
        .expect("an answer")
        .result
        .callers
        .into_iter()
        .map(|c| c.entity)
        .collect()
}

/// Both halves for one tree: the implementation is reached and its impact
/// reaches the declared method's caller, while no call edge names it.
fn holds(report: &AnalysisReport, implementation: &str, caller: &str) {
    assert!(
        !an_edge_names(report, implementation),
        "a call edge names {implementation}: the source does not decide it"
    );
    assert!(
        reached(report, implementation),
        "{implementation} unreached: {:?}",
        report.reachable_from_entry
    );
    let callers = impact_callers(report, implementation);
    assert!(
        callers.iter().any(|c| c.ends_with(caller)),
        "the impact of {implementation} misses {caller}: {callers:?}"
    );
}

/// Python: `self.fetch_one()` in `Cache` names `Cache.fetch_one`, and the
/// `FileCache.fetch_one` overriding it is reached, and reaches back.
#[test]
fn a_python_override_is_reached_through_the_method_it_overrides() {
    let report = analysed(&[(
        "app.py",
        "class Cache:\n    def fetch_one(self):\n        raise NotImplementedError()\n\n    def get(self):\n        return self.fetch_one()\n\n\nclass FileCache(Cache):\n    def fetch_one(self):\n        return 1\n\n\ndef main():\n    Cache().get()\n",
    )]);
    holds(&report, "FileCache::fetch_one", "Cache::get");
}

/// Rust: `h.finish()` on `H: Hook`, two hooks: the call names `Hook::finish`,
/// and each hook's `finish` is reached.
#[test]
fn a_rust_implementation_is_reached_through_its_trait_method() {
    let report = analysed(&[
        (
            "Cargo.toml",
            "[package]\nname = \"d\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        (
            "src/main.rs",
            "pub trait Hook {\n    fn finish(&mut self);\n}\npub struct A;\npub struct B;\nimpl Hook for A {\n    fn finish(&mut self) {}\n}\nimpl Hook for B {\n    fn finish(&mut self) {}\n}\npub fn run<H: Hook>(h: &mut H) {\n    h.finish();\n}\nfn main() {\n    run(&mut A);\n    run(&mut B);\n}\n",
        ),
    ]);
    assert!(
        an_edge_names(&report, "Hook::finish"),
        "{:?}",
        report.call_edges
    );
    holds(&report, "A::finish", "run");
    holds(&report, "B::finish", "run");
}

/// PHP: `$this->initReduceCallbacks()` in the abstract `ParserAbstract` names
/// its abstract method; `Php8`'s is reached, as PHP-Parser's is.
#[test]
fn a_php_implementation_is_reached_through_the_abstract_method() {
    let report = analysed(&[(
        "src/Parser.php",
        "<?php\nnamespace Acme;\n\nabstract class ParserAbstract\n{\n    abstract protected function initReduceCallbacks(): void;\n\n    public function parse(): void\n    {\n        $this->initReduceCallbacks();\n    }\n}\n\nclass Php8 extends ParserAbstract\n{\n    protected function initReduceCallbacks(): void\n    {\n    }\n}\n\nfunction main(): void\n{\n    $p = new Php8();\n    $p->parse();\n}\n",
    )]);
    holds(
        &report,
        "Php8::initReduceCallbacks",
        "ParserAbstract::parse",
    );
}

/// Java: `s.area()` on a `Shape` names the interface's method; `Square`'s
/// is reached.
#[test]
fn a_java_implementation_is_reached_through_the_interface_method() {
    let report = analysed(&[
        ("src/Shape.java", "public interface Shape {\n    int area();\n}\n"),
        (
            "src/Square.java",
            "public class Square implements Shape {\n    public int area() {\n        return 1;\n    }\n}\n",
        ),
        (
            "src/App.java",
            "public class App {\n    static int measure(Shape s) {\n        return s.area();\n    }\n\n    public static void main(String[] args) {\n        measure(new Square());\n    }\n}\n",
        ),
    ]);
    holds(&report, "Square::area", "App::measure");
}

/// `new Php8()` where `Php8` writes no constructor runs the one it inherits,
/// `ParserAbstract::__construct`, which calls the abstract
/// `initReduceCallbacks`: `Php8`'s is reached through both relations.
#[test]
fn an_inherited_constructor_is_reached_by_a_construction() {
    let report = analysed(&[(
        "src/Parser.php",
        "<?php\nnamespace Acme;\n\nabstract class ParserAbstract\n{\n    public function __construct()\n    {\n        $this->initReduceCallbacks();\n    }\n\n    abstract protected function initReduceCallbacks(): void;\n}\n\nclass Php8 extends ParserAbstract\n{\n    protected function initReduceCallbacks(): void\n    {\n    }\n}\n\nfunction main(): void\n{\n    new Php8();\n}\n",
    )]);
    assert!(
        reached(&report, "ParserAbstract::__construct"),
        "{:?}",
        report.reachable_from_entry
    );
    holds(
        &report,
        "Php8::initReduceCallbacks",
        "ParserAbstract::__construct",
    );
}

/// An instance method reached means an instance was built: its class's
/// constructor is reached too, though no reached code writes the
/// construction — PHP-Parser's `new Php8(…)` sits in a factory nothing
/// reaches. Not in the call edges.
fn built(report: &AnalysisReport, method: &str, constructor: &str, called: &str) {
    assert!(
        reached(report, method),
        "{method} unreached: {:?}",
        report.reachable_from_entry
    );
    assert!(
        reached(report, constructor),
        "{constructor} unreached: {:?}",
        report.reachable_from_entry
    );
    assert!(
        reached(report, called),
        "{called} unreached: {:?}",
        report.reachable_from_entry
    );
    assert!(
        !report
            .call_edges
            .iter()
            .any(|e| e.callee.ends_with(constructor)),
        "no call edge names {constructor}"
    );
}

/// PHP: `$p->parse()` on a `ParserAbstract` parameter reaches its
/// `__construct`, which calls the `initReduceCallbacks` `Php8` writes.
#[test]
fn a_php_instance_method_reached_reaches_its_constructor() {
    let report = analysed(&[(
        "src/Parser.php",
        "<?php\nnamespace Acme;\n\nabstract class ParserAbstract\n{\n    public function __construct()\n    {\n        $this->initReduceCallbacks();\n    }\n\n    abstract protected function initReduceCallbacks(): void;\n\n    public function emit(): void\n    {\n    }\n}\n\nclass Php8 extends ParserAbstract\n{\n    protected function initReduceCallbacks(): void\n    {\n    }\n}\n\nfunction main(ParserAbstract $p): void\n{\n    $p->emit();\n}\n",
    )]);
    built(
        &report,
        "ParserAbstract::emit",
        "ParserAbstract::__construct",
        "Php8::initReduceCallbacks",
    );
}

/// Python: `c.get()` on a `Cache` parameter reaches `Cache.__init__`, and
/// what it calls.
#[test]
fn a_python_instance_method_reached_reaches_its_constructor() {
    let report = analysed(&[(
        "app.py",
        "class Cache:\n    def __init__(self):\n        self.prepare()\n\n    def prepare(self):\n        return 1\n\n    def get(self):\n        return 2\n\n\ndef main(c: Cache):\n    c.get()\n",
    )]);
    built(&report, "Cache::get", "Cache::__init__", "Cache::prepare");
}

/// Java: `c.count()` on a `Counter` parameter reaches `Counter`'s
/// constructor, and what it calls. A static method builds nothing.
#[test]
fn a_java_instance_method_reached_reaches_its_constructor() {
    let report = analysed(&[(
        "src/App.java",
        "class Counter {\n    Counter() {\n        prepare();\n    }\n\n    void prepare() {\n    }\n\n    int count() {\n        return 1;\n    }\n}\n\nclass Tools {\n    Tools() {\n        setUp();\n    }\n\n    void setUp() {\n    }\n\n    static int zero() {\n        return 0;\n    }\n}\n\npublic class App {\n    static int use(Counter c) {\n        return c.count() + Tools.zero();\n    }\n\n    public static void main(String[] args) {\n        use(null);\n    }\n}\n",
    )]);
    built(
        &report,
        "Counter::count",
        "Counter::Counter",
        "Counter::prepare",
    );
    assert!(
        reached(&report, "Tools::zero"),
        "{:?}",
        report.reachable_from_entry
    );
    assert!(
        !reached(&report, "Tools::setUp"),
        "a static method builds no instance: {:?}",
        report.reachable_from_entry
    );
}

/// The fixture's own files, analysed.
fn the_fixture(files: &[(&str, &str)]) -> AnalysisReport {
    analysed(files)
}

/// `class C(A, B)` writing no `__init__` runs `A`'s — the bases left to
/// right — on every analysis, never `B`'s.
#[test]
fn an_inherited_constructor_is_the_first_base_s_on_every_run() {
    let files = [(
        "app.py",
        "class A:\n    def __init__(self):\n        a_only()\n\n\nclass B:\n    def __init__(self):\n        b_only()\n\n\ndef a_only():\n    pass\n\n\ndef b_only():\n    pass\n\n\nclass C(A, B):\n    pass\n\n\ndef main():\n    C()\n",
    )];
    for _ in 0..6 {
        let report = the_fixture(&files);
        assert!(
            reached(&report, "app.py::a_only"),
            "{:?}",
            report.reachable_from_entry
        );
        assert!(
            !reached(&report, "app.py::b_only"),
            "{:?}",
            report.reachable_from_entry
        );
    }
}

/// A constructor and a `static` method are dispatched to no subclass:
/// `new Base()` and `Base::create()` reach none of `Sub`'s, and a sibling's
/// constructor is not reached through the base's.
#[test]
fn a_constructor_or_a_static_method_reaches_no_override() {
    let report = the_fixture(&[(
        "src/A.php",
        "<?php\nnamespace Acme;\n\nclass Base\n{\n    public function __construct()\n    {\n    }\n\n    public static function create(): void\n    {\n    }\n}\n\nclass Sub extends Base\n{\n    public function __construct()\n    {\n        subOnly();\n    }\n\n    public static function create(): void\n    {\n        subOnly();\n    }\n}\n\nclass Two extends Base\n{\n    public function __construct()\n    {\n        parent::__construct();\n    }\n}\n\nfunction subOnly(): void\n{\n}\n\nfunction main(): void\n{\n    new Base();\n    Base::create();\n    new Two();\n}\n",
    )]);
    assert!(
        reached(&report, "Base::__construct"),
        "{:?}",
        report.reachable_from_entry
    );
    assert!(
        !reached(&report, "Sub::__construct"),
        "{:?}",
        report.reachable_from_entry
    );
    assert!(
        !reached(&report, "Sub::create"),
        "{:?}",
        report.reachable_from_entry
    );
    assert!(
        !reached(&report, "subOnly"),
        "{:?}",
        report.reachable_from_entry
    );
}

/// `impl Hook for A` written in `imp.rs`, the struct in `main.rs`: the impl's
/// `finish` is filed under `imp.rs`, and reached all the same.
#[test]
fn a_rust_impl_in_another_file_than_its_struct_is_reached() {
    let report = the_fixture(&[
        (
            "Cargo.toml",
            "[package]\nname = \"d\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        (
            "src/imp.rs",
            "use crate::{Hook, A};\nimpl Hook for A {\n    fn finish(&mut self) {\n        helper();\n    }\n}\nfn helper() {}\n",
        ),
        (
            "src/main.rs",
            "mod imp;\npub trait Hook {\n    fn finish(&mut self);\n}\npub struct A;\npub struct B;\nimpl Hook for B {\n    fn finish(&mut self) {}\n}\npub fn run<H: Hook>(h: &mut H) {\n    h.finish();\n}\nfn main() {\n    run(&mut A);\n    run(&mut B);\n}\n",
        ),
    ]);
    assert!(
        reached(&report, "src/imp.rs::A::finish"),
        "{:?}",
        report.reachable_from_entry
    );
    assert!(
        reached(&report, "src/imp.rs::helper"),
        "{:?}",
        report.reachable_from_entry
    );
}

/// `class Worker(threading.Thread)` derives from the standard library's
/// `Thread`, not from the `Thread` a module of the tree declares: its `run`
/// is no override of that one.
#[test]
fn a_base_written_qualified_must_lead_to_the_tree_s_class() {
    let report = the_fixture(&[
        (
            "mylib/core.py",
            "class Thread:\n    def run(self):\n        pass\n\n\ndef main():\n    t = Thread()\n    t.run()\n",
        ),
        ("mylib/__init__.py", ""),
        (
            "worker.py",
            "import threading\n\n\nclass Worker(threading.Thread):\n    def run(self):\n        only_worker()\n\n\ndef only_worker():\n    pass\n",
        ),
    ]);
    assert!(
        reached(&report, "mylib/core.py::Thread::run"),
        "{:?}",
        report.reachable_from_entry
    );
    assert!(
        !reached(&report, "worker.py::Worker::run"),
        "{:?}",
        report.reachable_from_entry
    );
    assert!(
        !reached(&report, "worker.py::only_worker"),
        "{:?}",
        report.reachable_from_entry
    );
}

/// leveldb's `class Handler : public WriteBatch::Handler`: the base written
/// qualified is the nested class, never the deriving `Handler` itself, and
/// `h->Put(1)` on the base reaches the override.
#[test]
fn a_class_named_like_its_base_derives_from_the_base() {
    let report = the_fixture(&[
        (
            "batch.h",
            "namespace ns {\nclass WriteBatch {\n public:\n  class Handler {\n   public:\n    virtual ~Handler();\n    virtual void Put(int k) = 0;\n  };\n  void Iterate(Handler* h) const;\n};\n}  // namespace ns\n",
        ),
        (
            "batch.cc",
            "#include \"batch.h\"\nnamespace ns {\nvoid WriteBatch::Iterate(Handler* h) const { h->Put(1); }\n}  // namespace ns\n",
        ),
        (
            "model.cc",
            "#include \"batch.h\"\nnamespace ns {\nvoid helper() {}\nclass Handler : public WriteBatch::Handler {\n public:\n  void Put(int k) override { helper(); }\n};\nint main() {\n  Handler h;\n  WriteBatch b;\n  b.Iterate(&h);\n  return 0;\n}\n}  // namespace ns\n",
        ),
    ]);
    assert!(
        reached(&report, "model.cc::ns::helper"),
        "{:?}",
        report.reachable_from_entry
    );
}
