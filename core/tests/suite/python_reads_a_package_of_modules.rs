//! Python calls into a package of modules, as marshmallow's own test suite
//! makes them — each case a call muundo missed or sent out of the tree.
//!
//! `from pkg import fields` reaches the module even where the package imports
//! it itself. `import email.utils` binds `email`, not `utils`. `Str = String`
//! makes `fields.Str()` a `String`. A class written inside a test function is
//! the one its calls mean, among its namesakes. Calling an instance runs its
//! class's `__call__`. A class attribute holding a class is the tree's.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A tree of files, analysed: `(file, line, callee, resolution)` per edge.
fn answers(files: &[(&str, &str)]) -> Vec<(String, u32, String, String)> {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir: PathBuf = std::env::temp_dir().join(format!(
        "muundo-python-package-{}-{}",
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

/// A `src/` package whose initializer imports its own `fields` module, with
/// an alias at the bottom of that module and a stray `import email.utils`.
const PACKAGE: &[(&str, &str)] = &[
    ("pyproject.toml", "[project]\nname = \"pkg\"\n"),
    (
        "src/pkg/__init__.py",
        "from pkg.schema import Schema\nfrom . import fields\n",
    ),
    (
        "src/pkg/fields.py",
        "import email.utils\nfrom pkg import utils\n\n\nclass String:\n    def go(self):\n        return utils.helper()\n\n\nStr = String\n",
    ),
    ("src/pkg/utils.py", "def helper():\n    return 1\n"),
    (
        "src/pkg/schema.py",
        "class Schema:\n    def load(self, data):\n        return data\n",
    ),
    (
        "src/pkg/validate.py",
        "class Validator:\n    pass\n\n\nclass Range(Validator):\n    def __init__(self, low):\n        self.low = low\n\n    def __call__(self, value):\n        return value\n",
    ),
];

/// `from pkg import fields` is the module `fields.py`, though `__init__.py`
/// writes `from . import fields`; and `fields.Str()` builds the `String` that
/// `Str = String` names.
#[test]
fn a_module_the_package_imports_itself_is_still_that_module() {
    let test = "from pkg import fields\n\n\ndef test_x():\n    fields.String()\n    fields.Str()\n";
    let found = answers(&[PACKAGE, &[("tests/test_a.py", test)]].concat());
    for line in [5, 6] {
        assert_eq!(
            on(&found, "tests/test_a.py", line),
            vec!["src/pkg/fields.py::String [Some(InTree)]".to_string()],
            "line {line}"
        );
    }
}

/// `import email.utils` binds `email`: the `utils.helper()` below is the
/// package's own `utils`, which `from pkg import utils` binds.
#[test]
fn a_dotted_import_binds_its_head_only() {
    let found = answers(PACKAGE);
    assert_eq!(
        on(&found, "src/pkg/fields.py", 7),
        vec!["src/pkg/utils.py::helper [Some(InTree)]".to_string()]
    );
}

/// Two test functions each write `class MySchema(Schema)`: `MySchema().load()`
/// and `s.load()` mean the one around the call, and `Schema.load` it inherits.
#[test]
fn a_class_written_in_a_function_is_the_one_its_calls_mean() {
    let test = "from pkg import Schema\n\n\ndef test_one():\n    class MySchema(Schema):\n        pass\n\n    MySchema().load({})\n    s = MySchema()\n    s.load({})\n\n\ndef test_two():\n    class MySchema(Schema):\n        pass\n\n    MySchema().load({})\n";
    let found = answers(&[PACKAGE, &[("tests/test_b.py", test)]].concat());
    for line in [8, 10, 17] {
        assert!(
            on(&found, "tests/test_b.py", line)
                .contains(&"src/pkg/schema.py::Schema::load [Some(InTree)]".to_string()),
            "line {line}: {:?}",
            on(&found, "tests/test_b.py", line)
        );
    }
}

/// `validate.Range(1)(2)` and `v = Range(1); v(3)` call the instance, which
/// runs `Range.__call__`.
#[test]
fn calling_an_instance_runs_its_classs_call() {
    let test = "from pkg import validate\nfrom pkg.validate import Range\n\n\ndef test_c():\n    validate.Range(1)(2)\n    v = Range(1)\n    v(3)\n";
    let found = answers(&[PACKAGE, &[("tests/test_c.py", test)]].concat());
    let called = "src/pkg/validate.py::Range::__call__ [Some(InTree)]".to_string();
    assert!(on(&found, "tests/test_c.py", 6).contains(&called));
    assert!(on(&found, "tests/test_c.py", 8).contains(&called));
}

/// `OPTIONS_CLASS: type = Opts` in a class body, then
/// `klass.OPTIONS_CLASS(meta)`: a member the tree writes, not proof of
/// leaving it.
#[test]
fn a_class_attribute_holding_a_class_is_not_outside() {
    let found = answers(&[(
        "pkg/schema.py",
        "class Opts:\n    def __init__(self, meta):\n        self.meta = meta\n\n\nclass Schema:\n    OPTIONS_CLASS: type = Opts\n\n\ndef build(klass, meta):\n    return klass.OPTIONS_CLASS(meta)\n",
    )]);
    let line = on(&found, "pkg/schema.py", 11);
    assert!(
        line.iter().all(|edge| !edge.contains("Outside")),
        "{line:?}"
    );
}
