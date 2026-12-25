//! Python calls the way more-itertools, jinja and tomlkit write them — each
//! case a call muundo missed or sent out of the tree against their own test
//! suites, run.
//!
//! A package republishing its modules with `from .more import *`; a function
//! two Pythons define differently; a decorator made at run time; a visitor
//! finding its method with `getattr`; annotations written as a path, in
//! quotes, or under `Optional`; `@overload`s told apart by the literal a call
//! passes; a fixture handing back a function; an instance whose class names
//! its attributes at run time.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A tree of files, analysed: `(file, line, callee, resolution)` per edge.
fn answers(files: &[(&str, &str)]) -> Vec<(String, u32, String, String)> {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir: PathBuf = std::env::temp_dir().join(format!(
        "muundo-python-libraries-{}-{}",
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
    .call_edges
    .iter()
    .map(|e| {
        (
            e.file_path.clone(),
            e.line_number,
            e.callee.clone(),
            format!("{:?}", e.resolution),
        )
    })
    .collect()
}

/// The callees on one line of one file.
fn on(found: &[(String, u32, String, String)], file: &str, line: u32) -> Vec<String> {
    let mut named: Vec<String> = found
        .iter()
        .filter(|(f, l, _, _)| f == file && *l == line)
        .map(|(_, _, callee, answer)| format!("{callee} [{answer}]"))
        .collect();
    named.sort();
    named
}

/// `import mi` then `mi.take(…)`, where `mi/__init__.py` writes only `from
/// .more import *`: the `take` that `more.py` makes public.
#[test]
fn a_star_import_republishes_a_module() {
    let found = answers(&[
        ("mi/__init__.py", "from .more import *  # noqa\n"),
        (
            "mi/more.py",
            "__all__ = [\"take\"]\n\n\ndef take(n, it):\n    return list(it)[:n]\n",
        ),
        (
            "tests/test_a.py",
            "import mi\n\n\ndef test_a():\n    mi.take(1, [1])\n",
        ),
    ]);
    assert_eq!(
        on(&found, "tests/test_a.py", 5),
        vec!["mi/more.py::take [Some(InTree)]".to_string()]
    );
}

/// `def batched` on one Python, `batched = _batched` on another: which one a
/// call reaches is decided when the program runs. A function decorated by
/// what a call made at run time is a wrapper, not the function written.
#[test]
fn a_name_bound_two_ways_is_left_open() {
    let found = answers(&[(
        "lib.py",
        "import sys\n\n\ndef _batched(it, n):\n    return it\n\n\nif sys.version_info >= (3, 13):\n    def batched(it, n):\n        return it\nelse:\n    batched = _batched\n\n\ndef use():\n    return batched([1], 1)\n\n\ndef decorated(make):\n    slicer = make(1)\n\n    @slicer(2)\n    def inner(x):\n        return x\n\n    return inner(3)\n",
    )]);
    let line = on(&found, "lib.py", 17);
    assert!(line.iter().all(|edge| !edge.contains("InTree")), "{line:?}");
    let line = on(&found, "lib.py", 27);
    assert!(line.iter().all(|edge| !edge.contains("InTree")), "{line:?}");
}

/// `f = self.get_visitor(node)` then `f(node)`, where `get_visitor` returns
/// `getattr(self, f"visit_{…}")`: the one `visit_…` method of the class and
/// of the classes deriving from it, where there is one. Where there are two
/// the node picks, and the source does not: the call is left open.
#[test]
fn a_method_found_by_getattr_is_named_only_where_it_is_the_one() {
    let visitor = "class NodeVisitor:\n    def get_visitor(self, node):\n        return getattr(self, f\"visit_{type(node).__name__}\", None)\n\n    def visit(self, node):\n        f = self.get_visitor(node)\n        if f is not None:\n            return f(node)\n        return None\n\n\nclass Printer(NodeVisitor):\n    def visit_Name(self, node):\n        return node\n";
    let one = answers(&[("visit.py", visitor)]);
    assert_eq!(
        on(&one, "visit.py", 8),
        vec!["visit.py::Printer::visit_Name [Some(InTree)]".to_string()]
    );
    let two = format!("{visitor}\n    def visit_Call(self, node):\n        return node\n");
    let two = answers(&[("visit.py", two.as_str())]);
    let line = on(&two, "visit.py", 8);
    assert!(line.iter().all(|edge| !edge.contains("InTree")), "{line:?}");
}

/// `node: nodes.Expr`, `environment: "Environment"` and `loader:
/// t.Optional["Loader"]` name a class as surely as a bare name does.
#[test]
fn an_annotation_names_its_class_through_a_path_a_quote_or_optional() {
    let found = answers(&[
        ("pkg/__init__.py", ""),
        (
            "pkg/nodes.py",
            "class Expr:\n    def as_const(self):\n        return 1\n\n\nclass Loader:\n    def load(self):\n        return 2\n",
        ),
        (
            "pkg/compiler.py",
            "import typing as t\n\nfrom . import nodes\n\nif t.TYPE_CHECKING:\n    from .nodes import Loader\n\n\ndef first(node: nodes.Expr):\n    return node.as_const()\n\n\ndef second(node: \"nodes.Expr\", loader: t.Optional[\"Loader\"] = None):\n    loader.load()\n    return node.as_const()\n",
        ),
    ]);
    let file = "pkg/compiler.py";
    let as_const = "pkg/nodes.py::Expr::as_const [Some(InTree)]".to_string();
    assert!(on(&found, file, 10).contains(&as_const));
    assert!(on(&found, file, 15).contains(&as_const));
    assert!(on(&found, file, 14).contains(&"pkg/nodes.py::Loader::load [Some(InTree)]".to_string()));
}

/// `i = item(34)` is the `item(value: int) -> Integer` overload; a list of
/// dicts is the `Sequence[dict…]` one, and `i = i.replace(…)` reads the `i`
/// bound above the line.
#[test]
fn an_overload_is_picked_by_the_literal_passed_first() {
    let found = answers(&[
        (
            "items.py",
            "from typing import Any, Sequence, overload\n\n\nclass Integer:\n    def as_string(self):\n        return \"\"\n\n    def replace(self) -> \"Integer\":\n        return self\n\n\nclass AoT:\n    def as_string(self):\n        return \"\"\n\n\nclass Array:\n    def as_string(self):\n        return \"\"\n\n\n@overload\ndef item(value: int) -> Integer: ...\n\n\n@overload\ndef item(value: Sequence[dict[str, Any]]) -> AoT: ...\n\n\n@overload\ndef item(value: Sequence[Any]) -> Array: ...\n\n\ndef item(value):\n    return value\n",
        ),
        (
            "test_items.py",
            "from items import item\n\n\ndef test_a():\n    i = item(34)\n    i.as_string()\n    i = i.replace()\n    a = item([{\"a\": 1}])\n    a.as_string()\n    b = item([1, 2])\n    b.as_string()\n    c = item([{\"a\": 1}, \"s\"])\n    c.as_string()\n",
        ),
    ]);
    let file = "test_items.py";
    assert!(
        on(&found, file, 6).contains(&"items.py::Integer::as_string [Some(InTree)]".to_string())
    );
    assert!(on(&found, file, 7).contains(&"items.py::Integer::replace [Some(InTree)]".to_string()));
    assert!(on(&found, file, 9).contains(&"items.py::AoT::as_string [Some(InTree)]".to_string()));
    assert!(on(&found, file, 11).contains(&"items.py::Array::as_string [Some(InTree)]".to_string()));
    // A list that is not all dicts is the plain `Sequence[Any]` overload.
    assert!(on(&found, file, 13).contains(&"items.py::Array::as_string [Some(InTree)]".to_string()));
}

/// A fixture writing `def _example(name)` and returning it: `example("x")`
/// in a test calls `_example`. A fixture building `env = Environment()` and
/// returning `env` hands over an `Environment`, and its inherited methods
/// are found.
#[test]
fn a_fixture_hands_back_a_function_or_what_a_name_holds() {
    let found = answers(&[
        (
            "tests/conftest.py",
            "import pytest\n\n\nclass Base:\n    def from_string(self, s):\n        return s\n\n\nclass Environment(Base):\n    pass\n\n\n@pytest.fixture\ndef example():\n    def _example(name):\n        return name\n\n    return _example\n\n\n@pytest.fixture\ndef env():\n    env = Environment()\n    return env\n",
        ),
        (
            "tests/test_a.py",
            "def test_a(example, env):\n    example(\"x\")\n    env.from_string(\"y\")\n",
        ),
    ]);
    let file = "tests/test_a.py";
    assert!(on(&found, file, 2)
        .contains(&"tests/conftest.py::example::_example [Some(InTree)]".to_string()));
    assert!(on(&found, file, 3)
        .contains(&"tests/conftest.py::Base::from_string [Some(InTree)]".to_string()));
}

/// A tree whose class writes `setattr(self, key, value)` gives its
/// instances any member: a call on a value whose type was not read is no
/// proof of leaving the tree.
#[test]
fn attributes_named_at_run_time_leave_unknown_calls_open() {
    let found = answers(&[(
        "env.py",
        "class Environment:\n    def extend(self, **attributes):\n        for key, value in attributes.items():\n            setattr(self, key, value)\n\n\ndef use(env):\n    env.install_gettext_callables()\n",
    )]);
    let line = on(&found, "env.py", 8);
    assert!(
        line.iter().all(|edge| !edge.contains("Outside")),
        "{line:?}"
    );
}

/// `self.load_bytecode(bucket)` in `BytecodeCache` names the method the
/// class declares, and only it: which subclass `self` is, the source does
/// not say, and naming every override — jinja's `FileSystemBytecodeCache`
/// and `MemcachedBytecodeCache` — named calls that do not run. A run that
/// starts an override counts it as the call to the method it overrides.
#[test]
fn a_call_on_self_names_the_method_declared_and_not_its_overrides() {
    let found = answers(&[(
        "cache.py",
        "class BytecodeCache:\n    def load_bytecode(self, bucket):\n        raise NotImplementedError()\n\n    def get_bucket(self, bucket):\n        self.load_bytecode(bucket)\n\n\nclass FileSystemCache(BytecodeCache):\n    def load_bytecode(self, bucket):\n        return 1\n\n\nclass MemcachedCache(BytecodeCache):\n    def load_bytecode(self, bucket):\n        return 2\n",
    )]);
    assert_eq!(
        on(&found, "cache.py", 6),
        vec!["cache.py::BytecodeCache::load_bytecode [Some(InTree)]".to_string()]
    );
}

/// A `map` is lazy: `list(map(describe, xs))` calls `describe` on its line,
/// and `selected = chain(pad, map(predicate, xs), pad)` calls nothing there
/// — `predicate` runs where `selected` is read, and is a reference here.
/// So is a `map` handed back, and one whose `join(` is on the line above.
#[test]
fn a_function_a_lazy_map_takes_is_called_only_where_the_map_is_iterated() {
    let found = answers(&[(
        "lazy.py",
        "from itertools import chain\n\n\ndef describe(x):\n    return x\n\n\ndef eager(xs):\n    return list(map(describe, xs))\n\n\ndef lazy(xs):\n    selected = chain([], map(describe, xs), [])\n    return selected\n\n\ndef handed_back(xs):\n    return map(describe, xs)\n\n\ndef looped(xs):\n    for x in filter(describe, xs):\n        print(x)\n\n\ndef above(xs):\n    return \" or \".join(\n        map(repr, map(describe, xs))\n    )\n",
    )]);
    let describe = "lazy.py::describe [Some(InTree)]".to_string();
    assert!(
        on(&found, "lazy.py", 9).contains(&describe),
        "{:?}",
        on(&found, "lazy.py", 9)
    );
    assert!(
        on(&found, "lazy.py", 22).contains(&describe),
        "{:?}",
        on(&found, "lazy.py", 22)
    );
    for line in [13, 18, 28] {
        assert!(
            !on(&found, "lazy.py", line).contains(&describe),
            "{line}: {:?}",
            on(&found, "lazy.py", line)
        );
    }
}

/// A lazy `map` holds its function and calls it nowhere on its line — no call
/// edge — yet the function runs where the `map` is read: reachability still
/// reaches it. A generator expression over a `map` is as lazy.
#[test]
fn a_function_a_lazy_map_holds_is_reached_but_not_called() {
    let dir = std::env::temp_dir().join(format!("muundo-lazy-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("dir");
    std::fs::write(
        dir.join("app.py"),
        "from itertools import chain\n\n\ndef predicate(x):\n    return x\n\n\ndef gen_pred(x):\n    return x\n\n\ndef lazy(xs):\n    selected = chain([], map(predicate, xs), [])\n    for s in selected:\n        print(s)\n\n\ndef gen(xs):\n    g = (x for x in map(gen_pred, xs))\n    return g\n\n\ndef main():\n    lazy([1])\n    gen([1])\n",
    )
    .expect("write");
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    for f in ["app.py::predicate", "app.py::gen_pred"] {
        assert!(
            !report.call_edges.iter().any(|e| e.callee == f),
            "{f} is called nowhere"
        );
        assert!(
            report.reachable_from_entry.contains(f),
            "{f} runs where the map is read: {:?}",
            report.reachable_from_entry
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// `class CustomGroup(click.Group)` written with its module: `group.command`
/// on a `CustomGroup` is the `command` it inherits from `Group`, and the call
/// on what that returns is no departure from the tree.
#[test]
fn a_base_written_with_its_module_still_lends_its_members() {
    let found = answers(&[
        ("click/__init__.py", "from .core import Group\n"),
        (
            "click/core.py",
            "class Group:\n    def command(self, cls=None):\n        def decorator(f):\n            return f\n        return decorator\n",
        ),
        (
            "test_it.py",
            "import click\n\n\ndef test_it():\n    class CustomGroup(click.Group):\n        pass\n\n    group = CustomGroup()\n    group.command(cls=None)(lambda: None)\n",
        ),
    ]);
    let at = on(&found, "test_it.py", 9);
    assert!(
        at.contains(&"click/core.py::Group::command [Some(InTree)]".to_string()),
        "{at:?}"
    );
    assert!(at.iter().all(|a| !a.contains("Outside")), "{at:?}");
}
