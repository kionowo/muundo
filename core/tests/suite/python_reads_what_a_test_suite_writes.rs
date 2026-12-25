//! What a Python project writes about its values, beyond annotations on the
//! call's own receiver.
//!
//! Measured against click's own test suite, run (`scripts/corpus_python.py`):
//! a fixture fills a test's parameter by name, `import click.utils` binds
//! `click`, a constructor stores what it was given, and an `@overload` stub
//! never runs. Each of these left a call on a receiver muundo knew nothing
//! about; 41.6 % of click's calls placed became 51.7 %.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-python-suite-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// A tree of files, analysed.
fn analysed(dir: &Path, files: &[(&str, &str)]) -> muundo_core::models::AnalysisReport {
    for (path, body) in files {
        let at = dir.join(path);
        std::fs::create_dir_all(at.parent().expect("a parent")).expect("dir");
        std::fs::write(at, body).expect("write");
    }
    muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.to_path_buf(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds")
}

/// Every callee muundo named on one line of one file.
fn at(report: &muundo_core::models::AnalysisReport, file: &str, line: u32) -> String {
    report
        .call_edges
        .iter()
        .filter(|e| e.file_path == file && e.line_number == line)
        .map(|e| format!("{} [{:?}]", e.callee, e.resolution))
        .collect::<Vec<_>>()
        .join(",")
}

const PROJECT: &str = "[project]\nname = \"pkg\"\n";
const CORE: &str = "\
class Runner:
    def invoke(self, args):
        return args


def make():
    return Runner()
";

/// A test's parameter holds what the fixture of its name provides, from the
/// nearest `conftest.py` — and an unannotated factory returns what it builds.
#[test]
fn a_fixture_fills_the_parameter_of_its_name() {
    let dir = scratch();
    let report = analysed(
        &dir,
        &[
            ("pyproject.toml", PROJECT),
            ("src/pkg/__init__.py", ""),
            ("src/pkg/core.py", CORE),
            (
                "tests/conftest.py",
                "import pytest\nfrom pkg.core import Runner\n\n\n@pytest.fixture(scope=\"function\")\ndef runner():\n    return Runner()\n",
            ),
            (
                "tests/test_a.py",
                "from pkg.core import make\n\n\ndef test_x(runner):\n    runner.invoke([])\n\n\ndef test_y():\n    made = make()\n    made.invoke([])\n",
            ),
        ],
    );
    assert!(
        at(&report, "tests/test_a.py", 5).contains("Runner::invoke [Some(InTree)]"),
        "the fixture provides a `Runner`: {}",
        at(&report, "tests/test_a.py", 5),
    );
    assert!(
        at(&report, "tests/test_a.py", 10).contains("Runner::invoke [Some(InTree)]"),
        "`make()` returns the `Runner` it builds: {}",
        at(&report, "tests/test_a.py", 10),
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `import pkg.core` binds `pkg`, so `pkg.helper()` is the package's.
#[test]
fn a_dotted_import_binds_its_head() {
    let dir = scratch();
    let report = analysed(
        &dir,
        &[
            ("pyproject.toml", PROJECT),
            ("src/pkg/__init__.py", "def helper():\n    return 1\n"),
            ("src/pkg/core.py", CORE),
            (
                "tests/test_b.py",
                "import pkg.core\n\n\ndef test_z():\n    pkg.helper()\n",
            ),
        ],
    );
    assert!(
        at(&report, "tests/test_b.py", 5).contains("src/pkg/__init__.py::helper [Some(InTree)]"),
        "`pkg` is the package: {}",
        at(&report, "tests/test_b.py", 5),
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `self._stats = stats or Stats()` where `stats: Stats | None`: every
/// method's `self._stats` is a `Stats`.
#[test]
fn a_constructor_stores_the_type_it_was_given() {
    let dir = scratch();
    let report = analysed(
        &dir,
        &[(
            "svc.py",
            "class Stats:\n    def simple(self):\n        return 1\n\n\nclass Service:\n    def __init__(self, stats: Stats | None = None) -> None:\n        self._stats = stats or Stats()\n\n    def run(self):\n        return self._stats.simple()\n",
        )],
    );
    assert!(
        at(&report, "svc.py", 11).contains("Stats::simple [Some(InTree)]"),
        "the field holds what the parameter was: {}",
        at(&report, "svc.py", 11),
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Of `@overload` stubs and the implementation, the call reaches the one
/// that runs.
#[test]
fn an_overload_stub_is_not_what_runs() {
    let dir = scratch();
    let report = analysed(
        &dir,
        &[(
            "ctx.py",
            "import typing as t\n\n\nclass Context:\n    @t.overload\n    def invoke(self, x: int) -> int: ...\n\n    @t.overload\n    def invoke(self, x: str) -> str: ...\n\n    def invoke(self, x):\n        return x\n\n\ndef go(ctx: Context):\n    return ctx.invoke(1)\n",
        )],
    );
    let edge = report
        .call_edges
        .iter()
        .find(|e| e.line_number == 16 && e.callee.ends_with("Context::invoke"))
        .expect("the call is placed");
    assert_eq!(
        edge.declaration_line,
        Some(11),
        "the implementation, not a stub"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// What a library built is the library's, where the source says so — the
/// shapes of a real application's check that kept a call "possibly anyone's".
const LIBRARY_VALUES: &str = "\
import asyncio
from collections.abc import Mapping
from somelib import Base, Registry

_CAPACITY = asyncio.Semaphore(16)


class Repo:
    def create(self, request):
        return list(request.numbers)

    async def list(self):
        return []

    def get(self, key):
        return key

    def acquire(self):
        return 1


def field(value: object, name: str):
    if isinstance(value, Mapping):
        return value.get(name)
    return None


async def guarded():
    await _CAPACITY.acquire()


class Service(Base):
    def __init__(self):
        super().__init__(x=1)


class Holder:
    def __init__(self):
        self._registry = Registry()

    def find(self, code):
        return self._registry.get(code)
";

/// Each shape leaves the tree, and says so.
#[test]
fn what_a_library_built_is_the_librarys() {
    let dir = scratch();
    let report = analysed(&dir, &[("m.py", LIBRARY_VALUES)]);
    for (line, what) in [
        (
            10,
            "a method of the class is not in a method's scope: `list` is the built-in",
        ),
        (
            24,
            "inside `isinstance(value, Mapping)`, `value` is a `Mapping`",
        ),
        (29, "a module value built by `asyncio` once"),
        (34, "every base of the class is a library's"),
        (42, "an attribute built from a library class"),
    ] {
        let answered = at(&report, "m.py", line);
        assert!(
            answered.contains("Some(Outside)") && !answered.contains("InTree"),
            "{what}: {answered}",
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// `self.assertEqual(…)` in a `unittest.TestCase` runs the library's: the
/// class climbs to a base the tree declares nothing of, and no declaration of
/// the tree has the member's name. A name the tree declares anywhere — a
/// mixin another class combines with this one — leaves the call open.
#[test]
fn a_member_only_a_library_base_can_answer_for_leaves_the_tree() {
    let dir = scratch();
    let report = analysed(
        &dir,
        &[
            ("pyproject.toml", PROJECT),
            (
                "tests/test_a.py",
                "import unittest


class Helper:
    def check(self):
        return True


class ATest(unittest.TestCase):
    def test_it(self):
        self.assertEqual(1, 1)
        self.check()
",
            ),
        ],
    );
    let file = "tests/test_a.py";
    assert!(
        at(&report, file, 11).contains("Some(Outside)"),
        "{}",
        at(&report, file, 11)
    );
    assert!(
        !at(&report, file, 12).contains("Some(Outside)"),
        "{}",
        at(&report, file, 12)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A tree that sets attributes by a computed name may give any instance any
/// member, so nothing about `self` proves the call left.
#[test]
fn setattr_anywhere_leaves_a_member_of_self_open() {
    let dir = scratch();
    let report = analysed(
        &dir,
        &[
            ("pyproject.toml", PROJECT),
            (
                "tests/test_a.py",
                "import unittest


class ATest(unittest.TestCase):
    def setUp(self):
        for key in KEYS:
            setattr(self, key, print)

    def test_it(self):
        self.assertEqual(1, 1)
",
            ),
        ],
    );
    let line = at(&report, "tests/test_a.py", 10);
    assert!(
        line.contains("assertEqual") && !line.contains("Some(Outside)"),
        "{line}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
