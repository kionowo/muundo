//! Which declaration a Python name means, read the way Python reads it.
//!
//! Each case was a wrong answer against click's own test suite, run: a
//! function-local import, a module's attribute, `super()` and a generic base.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A tree of files, analysed: `(file, line, callee, resolution)` per edge.
fn answers(files: &[(&str, &str)]) -> Vec<(String, u32, String, String)> {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir: PathBuf = std::env::temp_dir().join(format!(
        "muundo-python-binds-{}-{}",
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

/// `from .impl import pager` inside `def pager` hides the module's own
/// `pager` for the rest of that function, and only there.
#[test]
fn an_import_inside_a_function_hides_the_modules_own_function() {
    let found = answers(&[
        ("pkg/__init__.py", ""),
        ("pkg/impl.py", "def pager(color=None):\n    return color\n"),
        (
            "pkg/ui.py",
            "def pager(color=None):\n    from .impl import pager\n\n    return pager(color=color)\n\n\ndef other():\n    return pager()\n",
        ),
    ]);
    assert_eq!(
        on(&found, "pkg/ui.py", 4),
        ["pkg/impl.py::pager [Some(InTree)]"]
    );
    assert_eq!(
        on(&found, "pkg/ui.py", 8),
        ["pkg/ui.py::pager [Some(InTree)]"]
    );
}

/// `sys.stdout` is the module's attribute: a class of the tree annotating
/// a field `stdout: Copy` says nothing of it.
#[test]
fn a_modules_attribute_is_not_a_field_of_the_same_name() {
    let found = answers(&[(
        "m.py",
        "import io\nimport sys\n\n\nclass Copy(io.BytesIO):\n    def write(self, b) -> int:\n        return 0\n\n\nclass Mixer:\n    stdout: Copy\n\n\ndef run():\n    sys.stdout.write(\"x\")\n",
    )]);
    let line = on(&found, "m.py", 15);
    assert!(
        line.iter().all(|edge| !edge.contains("Copy::write")),
        "{line:?}"
    );
}

/// `super()` builds the proxy and runs no constructor: `super().run()` calls
/// the base's `run`, and nothing calls `A.__init__`.
#[test]
fn super_calls_no_constructor_in_python() {
    let found = answers(&[(
        "m.py",
        "class A:\n    def __init__(self):\n        pass\n\n    def run(self):\n        return 1\n\n\nclass B(A):\n    def run(self):\n        return super().run()\n",
    )]);
    assert_eq!(
        on(&found, "m.py", 11),
        ["m.py::A::run [Some(InTree)]", "super [Some(Outside)]"],
    );
}

/// `class Flag(Base[bool])` extends `Base`: the brackets name its type
/// parameters, and `self.fail(…)` is the `fail` it inherits.
#[test]
fn a_generic_base_is_the_class_before_its_brackets() {
    let found = answers(&[(
        "m.py",
        "import typing as t\n\nV = t.TypeVar(\"V\")\n\n\nclass Base(t.Generic[V]):\n    def fail(self, msg):\n        raise ValueError(msg)\n\n\nclass Flag(Base[bool]):\n    def convert(self, v):\n        self.fail(\"x\")\n",
    )]);
    assert_eq!(on(&found, "m.py", 13), ["m.py::Base::fail [Some(InTree)]"]);
}
