//! Calls Python makes without writing them, or writes through a value: the
//! constructions a `raise` makes, a decorator written as a call, a call on a
//! call's result, a generator's yield, a lambda handed on, an instance passed
//! or held, a dispatch table nested, sliced or keyed by a constant, a function
//! a built-in calls, and a submodule imported by name.

use muundo_core::models::CallResolution;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-python-pycg-batch-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// Every in-tree callee reached from `line` of `main.py`, after writing
/// `files` (path, source) under a fresh root.
fn reached_from(files: &[(&str, &str)], line: u32) -> Vec<String> {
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
    let mut found: Vec<String> = report
        .call_edges
        .iter()
        .filter(|e| e.file_path == "main.py" && e.line_number == line)
        .filter(|e| e.resolution == Some(CallResolution::InTree))
        .map(|e| e.callee.clone())
        .collect();
    found.sort();
    found
}

/// [`reached_from`] for one file.
fn reached(source: &str, line: u32) -> Vec<String> {
    reached_from(&[("main.py", source)], line)
}

#[test]
fn raising_a_class_constructs_it() {
    let source = "class A(Exception):\n    def __init__(self):\n        pass\n\nraise A\n";
    assert_eq!(reached(source, 5), ["main.py::A"]);
}

#[test]
fn raising_an_instance_calls_nothing() {
    let source = "\
class A(Exception):
    pass

def run():
    err = A()
    raise err
";
    assert!(reached(source, 6).is_empty());
}

#[test]
fn a_decorator_written_as_a_call_calls_what_it_returns() {
    let source = "\
def func1():
    def dec(f):
        return f
    return dec

@func1()
def func2():
    pass
";
    assert_eq!(
        reached(source, 6),
        ["main.py::func1", "main.py::func1::dec"]
    );
}

#[test]
fn a_returned_local_alias_is_what_the_call_hands_back() {
    let source = "\
def return_func():
    pass

def func():
    a = return_func
    return a

func()()
";
    assert_eq!(
        reached(source, 8),
        ["main.py::func", "main.py::return_func"]
    );
}

#[test]
fn a_returned_parameter_is_what_the_call_passed() {
    let source = "\
def func():
    pass

def func2(a):
    return a

func2(func)()
";
    assert_eq!(reached(source, 7), ["main.py::func", "main.py::func2"]);
}

#[test]
fn a_loop_over_a_generator_calls_what_it_yields() {
    let source = "\
def func2():
    pass

def func1():
    yield func2

for i in func1():
    i()
";
    assert_eq!(reached(source, 8), ["main.py::func2"]);
}

#[test]
fn a_returned_lambda_is_what_the_call_hands_back() {
    let source = "def func():\n    return (lambda x: x + 1)\n\ny = func()\ny()\n";
    assert_eq!(reached(source, 5), ["main.py::func::<lambda1>"]);
}

#[test]
fn a_lambda_passed_is_what_the_parameter_holds() {
    let source = "def func(a):\n    a()\n\ny = lambda x: x + 1\n\nfunc(y)\n";
    assert_eq!(reached(source, 2), ["main.py::<lambda1>"]);
}

#[test]
fn a_method_on_a_parameter_is_the_passed_class_method() {
    let source = "\
def func(c):
    c.run()

class Cls:
    def run(self):
        pass

func(Cls())
";
    assert_eq!(reached(source, 2), ["main.py::Cls::run"]);
}

#[test]
fn an_attribute_passed_on_holds_the_class_it_was_built_with() {
    let source = "\
class C:
    def func(self):
        pass

class B:
    def __init__(self, c):
        self.c = c

    def func(self):
        self.c.func()

class A:
    def __init__(self):
        self.c = C()

    def func(self):
        B(self.c).func()
";
    assert_eq!(reached(source, 10), ["main.py::C::func"]);
}

#[test]
fn a_bound_method_on_an_instance_is_the_instance_class_method() {
    let source = "\
class B:
    def funcb(self):
        self.smth = self.func

    def func(self):
        pass

class A(B):
    def func(self):
        pass

a = A()
a.funcb()
a.smth()
";
    assert_eq!(reached(source, 14), ["main.py::A::func"]);
}

#[test]
fn a_nested_dispatch_table_is_read_through_its_keys() {
    let source = "\
def func1():
    pass

def func2():
    pass

d = {\"a\": {\"b\": func1}}
d[\"a\"][\"b\"] = func2
d[\"a\"][\"b\"]()
";
    assert_eq!(reached(source, 9), ["main.py::func2"]);
}

#[test]
fn a_slice_of_a_known_list_is_renumbered() {
    let source = "\
def func1():
    pass

def func2():
    pass

ls = [func1, func2]
ls2 = ls[1:]
ls2[0]()
";
    assert_eq!(reached(source, 9), ["main.py::func2"]);
}

#[test]
fn a_slot_holding_a_call_holds_what_it_hands_back() {
    let source = "\
def func2():
    pass

def func1():
    return func2

d = {\"a\": func1()}
d[\"a\"]()
";
    assert_eq!(reached(source, 8), ["main.py::func2"]);
}

#[test]
fn a_key_imported_as_a_constant_picks_its_slot() {
    let files = [
        ("ext.py", "key = \"b\"\n"),
        (
            "main.py",
            "from ext import key\n\ndef f1():\n    pass\n\ndef f2():\n    pass\n\nd = {\"a\": f1, \"b\": f2}\nd[key]()\n",
        ),
    ];
    assert_eq!(reached_from(&files, 10), ["main.py::f2"]);
}

#[test]
fn a_key_assigned_twice_picks_nothing() {
    let files = [
        ("ext.py", "key = \"b\"\nkey = \"a\"\n"),
        (
            "main.py",
            "from ext import key\n\ndef f1():\n    pass\n\ndef f2():\n    pass\n\nd = {\"a\": f1, \"b\": f2}\nd[key]()\n",
        ),
    ];
    assert!(reached_from(&files, 10).is_empty());
}

#[test]
fn map_calls_its_function() {
    let source = "def double(x):\n    return x * 2\n\nlist(map(double, [1, 2]))\n";
    assert_eq!(reached(source, 4), ["main.py::double"]);
}

#[test]
fn sorted_calls_its_key() {
    let source = "def k(x):\n    return x\n\nsorted([2, 1], key=k)\n";
    assert_eq!(reached(source, 4), ["main.py::k"]);
}

#[test]
fn a_map_of_the_files_own_calls_nothing_it_was_not_written_to() {
    let source = "\
def map(f, xs):
    return xs

def double(x):
    return x

map(double, [1])
";
    assert_eq!(reached(source, 7), ["main.py::map"]);
}

#[test]
fn a_submodule_imported_by_name_is_a_module() {
    let files = [
        ("nest/imported.py", "def func():\n    pass\n"),
        ("main.py", "from nest import imported\n\nimported.func()\n"),
    ];
    assert_eq!(reached_from(&files, 3), ["nest/imported.py::func"]);
}

#[test]
fn a_package_attribute_wins_over_its_submodule() {
    let files = [
        (
            "nest/__init__.py",
            "class imported:\n    @staticmethod\n    def other():\n        pass\n",
        ),
        ("nest/imported.py", "def func():\n    pass\n"),
        ("main.py", "from nest import imported\n\nimported.func()\n"),
    ];
    assert!(reached_from(&files, 3).is_empty());
}

#[test]
fn an_instance_handed_on_by_a_package_is_its_class() {
    let files = [
        ("nested/__init__.py", "from .nested import smth\n"),
        (
            "nested/nested.py",
            "class Smth:\n    def func(self):\n        pass\n\nsmth = Smth()\n",
        ),
        ("main.py", "from nested import smth\n\nsmth.func()\n"),
    ];
    assert_eq!(reached_from(&files, 3), ["nested/nested.py::Smth::func"]);
}

#[test]
fn an_alias_called_twice_calls_what_it_hands_back() {
    let source = "\
def return_func():
    pass

def func():
    return return_func

a = func
a()()
";
    assert_eq!(
        reached(source, 8),
        ["main.py::func", "main.py::return_func"]
    );
}
