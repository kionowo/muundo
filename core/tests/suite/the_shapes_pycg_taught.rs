//! Four shapes PyCG's micro-benchmark holds and this engine did not read:
//! a call on what a call returned (`func()()`), a method the class inherits
//! in C3 order (`D(B, C)` over `B(A)`, `C(A)` reaches `C.func`), a keyword
//! argument filling a parameter (`func(c=func4)`), and a lambda bound to a
//! name or passed as an argument, which is the entity `<lambdaN>`.

use muundo_core::models::CallResolution;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-pycg-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// The in-tree callees at a line.
fn reached(report: &muundo_core::models::AnalysisReport, line: u32) -> Vec<String> {
    let mut found: Vec<String> = report
        .call_edges
        .iter()
        .filter(|e| e.line_number == line && e.resolution == Some(CallResolution::InTree))
        .map(|e| e.callee.clone())
        .collect();
    found.sort();
    found
}

#[test]
fn a_call_of_a_call_the_c3_order_a_keyword_and_a_lambda() {
    let dir = scratch();
    std::fs::write(
        dir.join("main.py"),
        "def return_func():\n\
         \x20   def nested():\n\
         \x20       pass\n\
         \x20   return nested\n\
         \n\
         def func():\n\
         \x20   return return_func\n\
         \n\
         func()()\n\
         func()()()\n\
         \n\
         class A:\n\
         \x20   def m(self):\n\
         \x20       pass\n\
         class B(A):\n\
         \x20   pass\n\
         class C(A):\n\
         \x20   def m(self):\n\
         \x20       pass\n\
         class D(B, C):\n\
         \x20   pass\n\
         d = D()\n\
         d.m()\n\
         \n\
         def f4():\n\
         \x20   pass\n\
         def take(a, b, c):\n\
         \x20   c()\n\
         take(1, c=f4, b=2)\n\
         \n\
         x = lambda n: n + 1\n\
         x(1)\n\
         def run(g):\n\
         \x20   g(2)\n\
         run(lambda n: n * 2)\n",
    )
    .unwrap();
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    assert_eq!(
        reached(&report, 9),
        vec!["main.py::func", "main.py::return_func"]
    );
    assert_eq!(
        reached(&report, 10),
        vec![
            "main.py::func",
            "main.py::return_func",
            "main.py::return_func::nested"
        ]
    );
    assert_eq!(
        reached(&report, 23),
        vec!["main.py::C::m"],
        "C before the shared A"
    );
    assert_eq!(
        reached(&report, 28),
        vec!["main.py::f4"],
        "a keyword fills c"
    );
    assert_eq!(reached(&report, 32), vec!["main.py::<lambda1>"]);
    assert_eq!(
        reached(&report, 34),
        vec!["main.py::<lambda2>"],
        "a lambda passed to g"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A parameter holds what its callers pass, in three more spellings: a call
/// that hands a function back by name (`func(func2())`), a name bound to a
/// function (`b = param_func; c(b)`), and a method of an instance whose class
/// is constructed on the line that bound it (`a.func1(a.func2)`). Two callers
/// passing two functions still say nothing.
#[test]
fn a_parameter_holds_a_returned_an_aliased_or_a_bound_function() {
    let dir = scratch();
    std::fs::write(
        dir.join("main.py"),
        "def func(a):\n\
         \x20   a()\n\
         def func2():\n\
         \x20   return func3\n\
         def func3():\n\
         \x20   pass\n\
         func(func2())\n\
         \n\
         def nested_func():\n\
         \x20   pass\n\
         def param_func(p):\n\
         \x20   p()\n\
         def outer(q):\n\
         \x20   q(nested_func)\n\
         b = param_func\n\
         c = outer\n\
         c(b)\n\
         \n\
         class MyClass:\n\
         \x20   def m3(self):\n\
         \x20       pass\n\
         \x20   def m2(self, r):\n\
         \x20       r()\n\
         \x20   def m1(self, s, t):\n\
         \x20       s(t)\n\
         i = MyClass()\n\
         i.m1(i.m2, i.m3)\n\
         \n\
         def two(u):\n\
         \x20   u()\n\
         two(func2)\n\
         two(func3)\n",
    )
    .unwrap();
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    assert_eq!(reached(&report, 2), vec!["main.py::func3"], "returned");
    assert_eq!(reached(&report, 14), vec!["main.py::param_func"], "aliased");
    assert_eq!(
        reached(&report, 12),
        vec!["main.py::nested_func"],
        "one level on"
    );
    assert_eq!(reached(&report, 25), vec!["main.py::MyClass::m2"], "bound");
    assert_eq!(
        reached(&report, 23),
        vec!["main.py::MyClass::m3"],
        "bound, one level on"
    );
    assert!(
        reached(&report, 30).is_empty(),
        "two callers, two functions, neither named"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `from M import *` binds M's public top-level names — or those its literal
/// `__all__` lists — and the last star import that binds a name wins.
#[test]
fn a_star_import_binds_what_the_module_publishes() {
    let dir = scratch();
    std::fs::create_dir_all(dir.join("pkg")).unwrap();
    std::fs::write(dir.join("pkg/__init__.py"), "").unwrap();
    std::fs::write(
        dir.join("first.py"),
        "def shared():\n    pass\n\ndef _hidden():\n    pass\n\ndef only_first():\n    pass\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("pkg/second.py"),
        "__all__ = ['shared']\n\ndef shared():\n    pass\n\ndef unlisted():\n    pass\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("main.py"),
        "from first import *\n\
         from pkg.second import *\n\
         \n\
         shared()\n\
         only_first()\n\
         _hidden()\n\
         unlisted()\n",
    )
    .unwrap();
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(
        reached(&report, 4),
        vec!["pkg/second.py::shared"],
        "the last one wins"
    );
    assert_eq!(reached(&report, 5), vec!["first.py::only_first"]);
    assert_eq!(
        reached(&report, 6),
        Vec::<String>::new(),
        "a private name is not imported"
    );
    assert_eq!(
        reached(&report, 7),
        Vec::<String>::new(),
        "__all__ does not list it"
    );
}
