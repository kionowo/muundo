//! `v.append(x)` where `v = []`, `xs.append(x)` where `xs: list[str]`,
//! `Path(p).resolve()`: a call on a value whose type Python or its standard
//! library fixes leaves the tree, whatever a class of another file calls its
//! own methods — and stays open wherever the value may be something else.

use muundo_core::models::CallResolution;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-python-fixed-type-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// The resolution of the call to `name` on `line` of `main.py`, after
/// writing `files` (path, source) under a fresh root.
fn answer(files: &[(&str, &str)], line: u32, name: &str) -> Option<CallResolution> {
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
    edge.resolution
}

/// A class of another file whose methods share every name called below.
const A_BAG: (&str, &str) = (
    "bag.py",
    "class Bag:\n    def append(self, x):\n        pass\n\n    def add(self, x):\n        pass\n\n    def get(self, k):\n        pass\n\n    def split(self, s):\n        pass\n\n    def __iter__(self):\n        pass\n\n    def search(self, s):\n        pass\n\n    def group(self, n):\n        pass\n\n    def resolve(self):\n        pass\n\n    def info(self, m):\n        pass\n\n    def strip(self):\n        pass\n\n    def read_text(self):\n        pass\n",
);

fn outside(main: &str, line: u32, name: &str) -> Option<CallResolution> {
    answer(&[A_BAG, ("main.py", main)], line, name)
}

// Literals, and what the built-ins make.

#[test]
fn a_list_literal_is_outside() {
    let main = "def f(xs):\n    v = []\n    v.append(1)\n";
    assert_eq!(outside(main, 3, "append"), Some(CallResolution::Outside));
}

#[test]
fn a_dict_literal_is_outside() {
    let main = "def f(k):\n    d = {\"a\": 1}\n    return d.get(k)\n";
    assert_eq!(outside(main, 3, "get"), Some(CallResolution::Outside));
}

#[test]
fn what_a_built_in_makes_is_outside() {
    let main = "def f(xs):\n    seen = set(xs)\n    seen.add(1)\n";
    assert_eq!(outside(main, 3, "add"), Some(CallResolution::Outside));
}

#[test]
fn a_loop_over_a_literal_is_outside() {
    let main = "def f():\n    v = [1, 2]\n    for a in v:\n        pass\n";
    assert_eq!(outside(main, 3, "__iter__"), Some(CallResolution::Outside));
}

#[test]
fn a_loop_over_what_sorted_made_is_outside() {
    let main = "def f(xs):\n    for a in sorted(xs):\n        pass\n";
    assert_eq!(outside(main, 2, "__iter__"), Some(CallResolution::Outside));
}

#[test]
fn a_string_written_as_the_receiver_is_outside() {
    let main = "def f():\n    return \"a,b\".split(\",\")\n";
    assert_eq!(outside(main, 2, "split"), Some(CallResolution::Outside));
}

#[test]
fn an_alias_of_a_literal_is_outside() {
    let main = "def f():\n    v = []\n    w = v\n    w.append(1)\n";
    assert_eq!(outside(main, 4, "append"), Some(CallResolution::Outside));
}

#[test]
fn a_literal_the_module_binds_once_is_outside() {
    let main = "SEEN = set()\n\ndef f():\n    SEEN.add(1)\n";
    assert_eq!(outside(main, 4, "add"), Some(CallResolution::Outside));
}

#[test]
fn a_name_rebound_to_one_of_ours_keeps_the_answer_open() {
    let main = "from bag import Bag\n\ndef f():\n    v = []\n    v = Bag()\n    v.append(1)\n";
    assert_ne!(outside(main, 6, "append"), Some(CallResolution::Outside));
}

#[test]
fn a_loop_that_rebinds_the_name_keeps_the_answer_open() {
    let main = "from bag import Bag\n\ndef f(xs):\n    v = []\n    for a in xs:\n        v.append(a)\n        v = Bag()\n";
    assert_ne!(outside(main, 6, "append"), Some(CallResolution::Outside));
}

#[test]
fn a_closure_over_a_name_rebound_later_keeps_the_answer_open() {
    let main = "from bag import Bag\n\ndef f():\n    v = []\n    def g():\n        v.append(1)\n    v = Bag()\n    return g\n";
    assert_ne!(outside(main, 6, "append"), Some(CallResolution::Outside));
}

#[test]
fn a_module_name_bound_twice_keeps_the_answer_open() {
    let main = "from bag import Bag\n\nSEEN = set()\nSEEN = Bag()\n\ndef f():\n    SEEN.add(1)\n";
    assert_ne!(outside(main, 7, "add"), Some(CallResolution::Outside));
}

#[test]
fn a_module_name_a_function_declares_global_keeps_the_answer_open() {
    let main = "from bag import Bag\n\nSEEN = set()\n\ndef reset():\n    global SEEN\n    SEEN = Bag()\n\ndef f():\n    SEEN.add(1)\n";
    assert_ne!(outside(main, 10, "add"), Some(CallResolution::Outside));
}

#[test]
fn what_str_hands_back_keeps_the_answer_open() {
    let main = "def f(x):\n    s = str(x)\n    return s.get(1)\n";
    assert_ne!(outside(main, 3, "get"), Some(CallResolution::Outside));
}

#[test]
fn a_parenthesised_alternative_is_not_a_literal() {
    let main = "def f(xs):\n    return (xs or {}).get(1)\n";
    assert_ne!(outside(main, 2, "get"), Some(CallResolution::Outside));
}

#[test]
fn an_element_of_a_list_literal_is_not_the_list() {
    let main = "def f(x):\n    return [x][0].get(1)\n";
    assert_ne!(outside(main, 2, "get"), Some(CallResolution::Outside));
}

// The types an annotation names.

#[test]
fn a_built_in_type_is_not_a_function_of_another_file() {
    let files = [
        A_BAG,
        ("commands.py", "def list():\n    pass\n"),
        (
            "main.py",
            "import os\n\ndef f(xs: list[str]):\n    xs.append(1)\n",
        ),
    ];
    assert_eq!(answer(&files, 4, "append"), Some(CallResolution::Outside));
}

#[test]
fn a_built_in_type_the_file_declares_keeps_the_answer_open() {
    let main = "import os\n\ndef list():\n    pass\n\ndef f(xs: list[str]):\n    xs.append(1)\n";
    assert_ne!(outside(main, 7, "append"), Some(CallResolution::Outside));
}

// The standard library's.

#[test]
fn a_match_of_a_compiled_pattern_is_outside() {
    let main = "import re\n\nWORD = re.compile(\"w+\")\n\ndef f(s):\n    m = WORD.search(s)\n    return m.group(0)\n";
    assert_eq!(outside(main, 6, "search"), Some(CallResolution::Outside));
    assert_eq!(outside(main, 7, "group"), Some(CallResolution::Outside));
}

#[test]
fn a_path_is_outside() {
    let main = "from pathlib import Path\n\ndef f(p):\n    return Path(p).resolve()\n";
    assert_eq!(outside(main, 4, "resolve"), Some(CallResolution::Outside));
}

#[test]
fn a_path_member_the_tree_assigns_keeps_the_answer_open() {
    let files = [
        A_BAG,
        (
            "patch.py",
            "import pathlib\n\npathlib.Path.resolve = lambda self: self\n",
        ),
        (
            "main.py",
            "from pathlib import Path\n\ndef f(p):\n    return Path(p).resolve()\n",
        ),
    ];
    assert_ne!(answer(&files, 4, "resolve"), Some(CallResolution::Outside));
}

#[test]
fn a_module_of_the_tree_named_like_the_library_is_not_outside() {
    let files = [
        A_BAG,
        (
            "pathlib.py",
            "class Path:\n    def __init__(self, p):\n        pass\n\n    def resolve(self):\n        pass\n",
        ),
        (
            "main.py",
            "from pathlib import Path\n\ndef f(p):\n    return Path(p).resolve()\n",
        ),
    ];
    assert_ne!(answer(&files, 4, "resolve"), Some(CallResolution::Outside));
}

// Loggers, where the module binds one.

const A_LOG_MODULE: (&str, &str) = (
    "log.py",
    "import logging\n\nlogger = logging.getLogger(__name__)\n",
);

#[test]
fn a_logger_imported_from_a_module_of_the_tree_is_outside() {
    let files = [
        A_BAG,
        A_LOG_MODULE,
        (
            "main.py",
            "from log import logger\n\ndef run():\n    logger.info(\"x\")\n",
        ),
    ];
    assert_eq!(answer(&files, 4, "info"), Some(CallResolution::Outside));
}

#[test]
fn a_logger_the_module_binds_twice_keeps_the_answer_open() {
    let files = [
        A_BAG,
        (
            "log.py",
            "import logging\nfrom bag import Bag\n\nlogger = logging.getLogger(__name__)\nlogger = Bag()\n",
        ),
        ("main.py", "from log import logger\n\ndef run():\n    logger.info(\"x\")\n"),
    ];
    assert_ne!(answer(&files, 4, "info"), Some(CallResolution::Outside));
}

#[test]
fn a_logger_written_onto_its_module_keeps_the_answer_open() {
    let files = [
        A_BAG,
        A_LOG_MODULE,
        (
            "patch.py",
            "import log\nfrom bag import Bag\n\nlog.logger = Bag()\n",
        ),
        (
            "main.py",
            "from log import logger\n\ndef run():\n    logger.info(\"x\")\n",
        ),
    ];
    assert_ne!(answer(&files, 4, "info"), Some(CallResolution::Outside));
}

#[test]
fn a_parameter_of_another_function_does_not_hide_the_module_logger() {
    let main = "import logging\n\nlogger = logging.getLogger(__name__)\n\ndef helper(logger):\n    pass\n\ndef run():\n    logger.info(\"x\")\n";
    assert_eq!(outside(main, 9, "info"), Some(CallResolution::Outside));
}

#[test]
fn a_member_a_method_writes_on_self_does_not_hide_the_logger() {
    let files = [
        A_BAG,
        (
            "state.py",
            "class State:\n    def __init__(self):\n        self.info = None\n",
        ),
        (
            "main.py",
            "import logging\n\nlogger = logging.getLogger(__name__)\n\ndef run():\n    logger.info(\"x\")\n",
        ),
    ];
    assert_eq!(answer(&files, 6, "info"), Some(CallResolution::Outside));
}

// What the standard library's values hand back.

#[test]
fn a_line_of_an_annotated_string_is_a_string() {
    let main = "import os\n\ndef f(text: str):\n    for line in text.splitlines():\n        line.strip()\n";
    assert_eq!(outside(main, 5, "strip"), Some(CallResolution::Outside));
}

#[test]
fn a_string_class_of_the_tree_keeps_the_annotation_open() {
    let files = [
        A_BAG,
        ("mine.py", "class Mine(str):\n    def splitlines(self):\n        pass\n"),
        (
            "main.py",
            "import os\n\ndef f(text: str):\n    for line in text.splitlines():\n        line.strip()\n",
        ),
    ];
    assert_ne!(answer(&files, 5, "strip"), Some(CallResolution::Outside));
}

#[test]
fn a_parameter_assigned_again_keeps_its_annotation_open() {
    let main = "from bag import Bag\n\ndef f(text: str):\n    text = Bag()\n    for line in text.splitlines():\n        line.strip()\n";
    assert_ne!(outside(main, 6, "strip"), Some(CallResolution::Outside));
}

#[test]
fn a_file_a_glob_finds_is_a_path() {
    let main = "from pathlib import Path\n\ndef f(root: Path):\n    for p in root.rglob(\"*.py\"):\n        p.read_text()\n";
    assert_eq!(outside(main, 5, "read_text"), Some(CallResolution::Outside));
}

#[test]
fn a_path_class_of_the_tree_keeps_the_annotation_open() {
    let files = [
        A_BAG,
        (
            "mine.py",
            "from pathlib import Path\n\nclass Mine(Path):\n    def rglob(self, p):\n        pass\n",
        ),
        (
            "main.py",
            "from pathlib import Path\n\ndef f(root: Path):\n    for p in root.rglob(\"*.py\"):\n        p.read_text()\n",
        ),
    ];
    assert_ne!(
        answer(&files, 5, "read_text"),
        Some(CallResolution::Outside)
    );
}

#[test]
fn a_match_a_pattern_finds_and_its_group_are_outside() {
    let main = "import re\n\nWORD = re.compile(\"w+\")\n\ndef f(s):\n    for m in WORD.finditer(s):\n        m.group(0).strip()\n";
    assert_eq!(outside(main, 7, "group"), Some(CallResolution::Outside));
    assert_eq!(outside(main, 7, "strip"), Some(CallResolution::Outside));
}

#[test]
fn what_json_reads_is_outside() {
    let main =
        "import json\n\ndef f(raw):\n    data = json.loads(raw)\n    return data.get(\"a\")\n";
    assert_eq!(outside(main, 5, "get"), Some(CallResolution::Outside));
}

#[test]
fn json_read_through_a_hook_keeps_the_answer_open() {
    let main = "import json\nfrom bag import Bag\n\ndef f(raw):\n    data = json.loads(raw, object_hook=Bag)\n    return data.get(\"a\")\n";
    assert_ne!(outside(main, 6, "get"), Some(CallResolution::Outside));
}

// What an assignment rebinds.

#[test]
fn filling_a_dict_by_key_keeps_it_a_dict() {
    let main = "def f(names):\n    seen = {}\n    for n in names:\n        seen[n] = 1\n    return seen.get(\"a\")\n";
    assert_eq!(outside(main, 5, "get"), Some(CallResolution::Outside));
}

#[test]
fn writing_an_attribute_of_the_same_name_rebinds_nothing() {
    let main = "def f(o):\n    s = \"x\"\n    o.s = 1\n    return s.strip()\n";
    assert_eq!(outside(main, 4, "strip"), Some(CallResolution::Outside));
}

#[test]
fn a_name_in_a_nested_unpacking_is_rebound() {
    let main = "from bag import Bag\n\ndef f():\n    a = []\n    (a, b), c = (Bag(), 1), 2\n    a.append(1)\n";
    assert_ne!(outside(main, 6, "append"), Some(CallResolution::Outside));
}

#[test]
fn a_name_starred_in_an_unpacking_is_rebound() {
    let main = "from bag import Bag\n\ndef f(pairs):\n    a = []\n    for x, *a in pairs:\n        pass\n    a.append(1)\n";
    assert_ne!(outside(main, 7, "append"), Some(CallResolution::Outside));
}

#[test]
fn every_arm_binding_a_list_settles_a_list() {
    let main = "def f(ws, flag):\n    if flag:\n        dirs = [p for p in ws]\n    else:\n        dirs = [ws]\n    dirs.append(1)\n";
    assert_eq!(outside(main, 6, "append"), Some(CallResolution::Outside));
}

#[test]
fn an_arm_binding_something_else_keeps_the_answer_open() {
    let main = "from bag import Bag\n\ndef f(ws, flag):\n    if flag:\n        dirs = []\n    else:\n        dirs = Bag()\n    dirs.append(1)\n";
    assert_ne!(outside(main, 8, "append"), Some(CallResolution::Outside));
}

#[test]
fn an_alternation_without_else_settles_nothing() {
    let main = "from bag import Bag\n\ndef f(ws, flag):\n    dirs = Bag()\n    if flag:\n        dirs = []\n    dirs.append(1)\n";
    assert_ne!(outside(main, 7, "append"), Some(CallResolution::Outside));
}

#[test]
fn an_element_of_a_list_is_not_the_list() {
    let main = "from bag import Bag\n\ndef f():\n    xs = [Bag()]\n    xs[0].append(2)\n";
    assert_ne!(outside(main, 5, "append"), Some(CallResolution::Outside));
}

#[test]
fn an_element_of_a_dict_is_not_the_dict() {
    let main =
        "from bag import Bag\n\ndef f():\n    d = {}\n    d[\"k\"] = Bag()\n    d[\"k\"].get(1)\n";
    assert_ne!(outside(main, 6, "get"), Some(CallResolution::Outside));
}
