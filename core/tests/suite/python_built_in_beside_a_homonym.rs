//! `set()` in a Python file is the built-in when nothing that file writes can
//! bind `set`, whatever a class of another file calls its own methods.

use muundo_core::models::CallResolution;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-python-built-in-homonym-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// The resolution and callee of the call to `name` on `line` of `main.py`,
/// after writing `files` (path, source) under a fresh root.
fn answer(files: &[(&str, &str)], line: u32, name: &str) -> (Option<CallResolution>, String) {
    let dir = scratch();
    for (path, source) in files {
        let at = dir.join(path);
        std::fs::create_dir_all(at.parent().unwrap_or(Path::new("."))).expect("dirs");
        std::fs::write(at, source).expect("write");
    }
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    let _ = std::fs::remove_dir_all(&dir);
    let edge = report
        .call_edges
        .iter()
        .find(|e| {
            e.file_path == "main.py"
                && e.line_number == line
                && e.callee.rsplit(['.', ':']).next() == Some(name)
        })
        .unwrap_or_else(|| panic!("a call to {name} on line {line}"));
    (edge.resolution, edge.callee.clone())
}

const A_CLASS_WITH_A_SET_METHOD: (&str, &str) = (
    "store.py",
    "class Store:\n    def set(self, k):\n        pass\n\n    def list(self):\n        pass\n",
);

#[test]
fn a_method_of_another_file_does_not_shadow_the_built_in() {
    let files = [
        A_CLASS_WITH_A_SET_METHOD,
        ("main.py", "def names():\n    return set()\n"),
    ];
    assert_eq!(answer(&files, 2, "set").0, Some(CallResolution::Outside));
}

#[test]
fn a_function_the_file_imports_is_the_one_called() {
    let files = [
        ("helpers.py", "def set():\n    pass\n"),
        (
            "main.py",
            "from helpers import set\n\ndef names():\n    return set()\n",
        ),
    ];
    assert_eq!(
        answer(&files, 4, "set"),
        (Some(CallResolution::InTree), "helpers.py::set".to_string())
    );
}

#[test]
fn a_star_import_from_the_tree_keeps_the_answer_open() {
    let files = [
        ("helpers.py", "def set():\n    pass\n"),
        (
            "main.py",
            "from helpers import *\n\ndef names():\n    return set()\n",
        ),
    ];
    assert_ne!(answer(&files, 4, "set").0, Some(CallResolution::Outside));
}

#[test]
fn a_module_name_assigned_below_the_function_is_not_the_built_in() {
    let files = [
        A_CLASS_WITH_A_SET_METHOD,
        (
            "main.py",
            "from store import Store\n\ndef names():\n    return list()\n\nlist = Store\n",
        ),
    ];
    assert_ne!(answer(&files, 4, "list").0, Some(CallResolution::Outside));
}

#[test]
fn a_comprehension_variable_is_not_the_built_in() {
    let files = [
        A_CLASS_WITH_A_SET_METHOD,
        (
            "main.py",
            "def build(makers):\n    return [list() for list in makers]\n",
        ),
    ];
    assert_ne!(answer(&files, 2, "list").0, Some(CallResolution::Outside));
}

#[test]
fn a_class_body_of_the_file_that_declares_the_name_keeps_it() {
    let files = [(
        "main.py",
        "class Box:\n    def set(self):\n        pass\n\n    made = set()\n",
    )];
    assert_ne!(answer(&files, 5, "set").0, Some(CallResolution::Outside));
}

// `os.environ.get()`: a member of what a module outside the tree holds.

const A_CLASS_WITH_A_GET_METHOD: (&str, &str) = (
    "store.py",
    "class Store:\n    def get(self, k):\n        pass\n",
);

#[test]
fn a_member_of_an_external_module_attribute_is_outside() {
    let files = [
        A_CLASS_WITH_A_GET_METHOD,
        (
            "main.py",
            "import os\n\ndef home():\n    return os.environ.get(\"HOME\")\n",
        ),
    ];
    assert_eq!(answer(&files, 4, "get").0, Some(CallResolution::Outside));
}

#[test]
fn an_attribute_the_tree_writes_keeps_the_answer_open() {
    let files = [
        A_CLASS_WITH_A_GET_METHOD,
        (
            "main.py",
            "import os\nfrom store import Store\n\nos.environ = Store()\n\ndef home():\n    return os.environ.get(\"HOME\")\n",
        ),
    ];
    assert_ne!(answer(&files, 7, "get").0, Some(CallResolution::Outside));
}

#[test]
fn a_module_name_the_file_reassigns_keeps_the_answer_open() {
    let files = [
        A_CLASS_WITH_A_GET_METHOD,
        (
            "main.py",
            "import os\n\ndef home():\n    return os.environ.get(\"HOME\")\n\nos = None\n",
        ),
    ];
    assert_ne!(answer(&files, 4, "get").0, Some(CallResolution::Outside));
}

#[test]
fn a_module_of_the_tree_is_not_outside() {
    let files = [
        A_CLASS_WITH_A_GET_METHOD,
        ("cfg.py", "from store import Store\n\nsettings = Store()\n"),
        (
            "main.py",
            "import cfg\n\ndef home():\n    return cfg.settings.get(\"HOME\")\n",
        ),
    ];
    assert_ne!(answer(&files, 4, "get").0, Some(CallResolution::Outside));
}

// `logger.info()` on what `logging.getLogger()` handed back.

const A_CLASS_WITH_AN_INFO_METHOD: (&str, &str) = (
    "report.py",
    "class Report:\n    def info(self):\n        pass\n",
);

const A_MODULE_LOGGER: &str =
    "import logging\n\nlogger = logging.getLogger(__name__)\n\ndef run():\n    logger.info(\"x\")\n";

#[test]
fn a_standard_logger_is_outside() {
    let files = [A_CLASS_WITH_AN_INFO_METHOD, ("main.py", A_MODULE_LOGGER)];
    assert_eq!(answer(&files, 6, "info").0, Some(CallResolution::Outside));
}

#[test]
fn a_logger_class_of_the_tree_keeps_the_answer_open() {
    let files = [
        A_CLASS_WITH_AN_INFO_METHOD,
        (
            "mylog.py",
            "import logging\n\nclass Mine(logging.Logger):\n    def info(self, m):\n        pass\n\nlogging.setLoggerClass(Mine)\n",
        ),
        ("main.py", A_MODULE_LOGGER),
    ];
    assert_ne!(answer(&files, 6, "info").0, Some(CallResolution::Outside));
}

#[test]
fn a_logger_the_function_rebinds_keeps_the_answer_open() {
    let files = [
        A_CLASS_WITH_AN_INFO_METHOD,
        (
            "main.py",
            "import logging\nfrom report import Report\n\nlogger = logging.getLogger(__name__)\n\ndef run():\n    logger = Report()\n    logger.info()\n",
        ),
    ];
    assert_ne!(answer(&files, 8, "info").0, Some(CallResolution::Outside));
}

#[test]
fn a_member_the_tree_writes_keeps_the_answer_open() {
    let files = [
        A_CLASS_WITH_AN_INFO_METHOD,
        (
            "main.py",
            "import logging\nfrom report import Report\n\nlogger = logging.getLogger(__name__)\nlogger.info = Report().info\n\ndef run():\n    logger.info(\"x\")\n",
        ),
    ];
    assert_ne!(answer(&files, 8, "info").0, Some(CallResolution::Outside));
}

#[test]
fn a_root_an_instance_of_the_tree_keeps_does_not_stop_the_answer() {
    let files = [
        A_CLASS_WITH_AN_INFO_METHOD,
        (
            "store.py",
            "class Store:\n    def __init__(self, root):\n        self.root = root\n",
        ),
        ("main.py", A_MODULE_LOGGER),
    ];
    assert_eq!(answer(&files, 6, "info").0, Some(CallResolution::Outside));
}

#[test]
fn a_root_written_on_the_logging_module_keeps_the_answer_open() {
    let files = [
        A_CLASS_WITH_AN_INFO_METHOD,
        (
            "patch.py",
            "import logging\nfrom report import Report\n\nlogging.root = Report()\n",
        ),
        ("main.py", A_MODULE_LOGGER),
    ];
    assert_ne!(answer(&files, 6, "info").0, Some(CallResolution::Outside));
}
