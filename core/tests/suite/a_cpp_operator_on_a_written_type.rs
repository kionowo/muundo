//! C++ operators written on a variable whose type the source writes.
//!
//! `a(3)`, `a + b`, `a == b`, `p1 < p2`: each is a call to the class's
//! `operator…`, and clang records it at the definition. Placed only where the
//! left operand's type is WRITTEN (not `auto`), is no template's, and one
//! declaration is the answer.

use muundo_core::models::CallResolution;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-cpp-operators-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

const HEADER: &str =
    "struct Adder {\n  int operator()(int x) const;\n  int operator[](int i) const;\n\
  Adder operator+(const Adder& o) const;\n  bool operator==(const Adder& o) const;\n};\n\
struct Dup {\n  int operator+(int a) const;\n  int operator+(double a) const;\n};\n\
struct Plain { int v; };\nbool operator<(const Plain& a, const Plain& b);\n";

const DEFINITIONS: &str = "#include \"ops.h\"\n\
int Adder::operator()(int x) const { return x; }\n\
int Adder::operator[](int i) const { return i; }\n\
Adder Adder::operator+(const Adder& o) const { return o; }\n\
bool Adder::operator==(const Adder& o) const { return true; }\n\
int Dup::operator+(int a) const { return a; }\n\
int Dup::operator+(double a) const { return 1; }\n\
bool operator<(const Plain& a, const Plain& b) { return a.v < b.v; }\n";

/// What the call at `line` of `use.cc` reaches: its callee and whether it is
/// in the tree, `None` where the analysis wrote no edge.
fn at(body: &str, line: u32) -> Option<(String, Option<CallResolution>)> {
    let dir = scratch();
    std::fs::write(dir.join("ops.h"), HEADER).unwrap();
    std::fs::write(dir.join("ops.cc"), DEFINITIONS).unwrap();
    std::fs::write(dir.join("use.cc"), format!("#include \"ops.h\"\n{body}")).unwrap();
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir,
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    report
        .call_edges
        .iter()
        .find(|e| e.file_path == "use.cc" && e.line_number == line && e.callee.contains("operator"))
        .map(|e| (e.callee.clone(), e.resolution))
}

/// fmt's `ctx(…)`-style functors: `a(3)` on `Adder a;` was a `local`, a place
/// and no call, where clang names `Adder::operator()`.
#[test]
fn a_call_on_a_local_of_a_class_with_one_call_operator_reaches_it() {
    let (callee, resolution) = at("void f() {\n  Adder a;\n  int r = a(3);\n}\n", 4).expect("edge");
    assert_eq!(callee, "ops.cc::Adder::operator()");
    assert_eq!(resolution, Some(CallResolution::InTree));
}

/// leveldb's `iter_[i]`: a subscript on a FIELD of written type. Already
/// placed, and kept so.
#[test]
fn a_subscript_on_a_field_of_a_written_type_reaches_the_operator() {
    let body = "struct Holder {\n  Adder field_;\n  int get() { return field_[1]; }\n};\n";
    let (callee, _) = at(body, 4).expect("edge");
    assert_eq!(callee, "ops.cc::Adder::operator[]");
}

/// `a + b` on `Adder a, b;`: `Adder::operator+`, where the class declares one.
#[test]
fn a_binary_operator_on_a_written_type_reaches_the_member() {
    let body = "void f() {\n  Adder a;\n  Adder b;\n  Adder c = a + b;\n}\n";
    let (callee, resolution) = at(body, 5).expect("edge");
    assert_eq!(callee, "ops.cc::Adder::operator+");
    assert_eq!(resolution, Some(CallResolution::InTree));
}

/// `p1 < p2` on `Plain`, which has no member `operator<` and one free
/// `operator<(const Plain&, const Plain&)`: that function's definition.
#[test]
fn a_free_operator_taking_the_written_type_first_is_the_one_called() {
    let body = "void f() {\n  Plain p1;\n  Plain p2;\n  bool l = p1 < p2;\n}\n";
    let (callee, _) = at(body, 5).expect("edge");
    assert_eq!(callee, "ops.cc::operator<");
}

/// A template's operands are the instantiation's: `t + u` on `T` is no call
/// of any one class, and `a + b` inside a template is left open too.
#[test]
fn an_operator_in_a_template_is_left_open() {
    let body = "template <typename T> int g(T t, T u) { return t + u; }\n\
                template <typename T> struct W {\n  Adder a;\n  Adder h(const Adder& b) { return a + b; }\n};\n";
    assert_eq!(at(body, 2), None);
    assert_eq!(at(body, 5), None);
}

/// Two `operator+` on one class are chosen by the argument's type, which the
/// analysis does not infer: left open.
#[test]
fn two_overloads_of_the_operator_are_left_open() {
    let body = "void f() {\n  Dup d;\n  int m = d + 2;\n}\n";
    assert_eq!(at(body, 4), None);
}

/// `auto z = a; z + b`: the source never writes `z`'s type.
#[test]
fn an_operand_declared_auto_is_left_open() {
    let body = "void f() {\n  Adder a;\n  Adder b;\n  auto z = a;\n  Adder y = z + b;\n}\n";
    assert_eq!(at(body, 6), None);
}

/// nlohmann's `CHECK(it == j.end());`: doctest takes the expression apart and
/// compares in its own template, so clang records doctest's `operator==` at the
/// line and no call of `iter_impl::operator==`. An operator written in a
/// macro's arguments is left open.
#[test]
fn an_operator_in_a_macros_arguments_is_left_open() {
    let body = "void f() {\n  Adder a;\n  Adder b;\n  CHECK(a == b);\n}\n";
    assert_eq!(at(body, 5), None);
}
