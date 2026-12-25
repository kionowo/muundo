//! C++ macros that stand for syntax, the way fmt and nlohmann/json write
//! them — each case a call muundo missed against clang.
//!
//! `FMT_BEGIN_NAMESPACE` opens `namespace fmt`, as a header the file includes
//! defines it; an inline namespace adds nothing to a name; `FMT_TRY` and
//! `FMT_CATCH(...)` are `try` and `catch`, and the brace the grammar lost on
//! them closed the namespace around them; `class FMT_SO_VISIBILITY("default")
//! format_error` declares `format_error`. A field the class declares types its
//! receiver in a source file that types nothing else. An older copy of the
//! library, kept for ABI tests, is its own, and a call written
//! `Class::member` names the class the caller's includes reach.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use muundo_core::models::{AnalysisReport, CallResolution};

/// A tree of files, analysed.
fn analysed(files: &[(&str, &str)]) -> AnalysisReport {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir: PathBuf = std::env::temp_dir().join(format!(
        "muundo-cpp-syntax-macros-{}-{}",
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

/// Every entity's qualified name, sorted.
fn names(report: &AnalysisReport) -> Vec<&str> {
    let mut names: Vec<&str> = report
        .entities
        .iter()
        .map(|e| e.qualified_name.as_str())
        .collect();
    names.sort_unstable();
    names
}

/// The callee and resolution of the call written on `line` of `file`.
fn on(report: &AnalysisReport, file: &str, line: u32) -> Vec<(String, Option<CallResolution>)> {
    report
        .call_edges
        .iter()
        .filter(|e| e.file_path == file && e.line_number == line)
        .map(|e| (e.callee.clone(), e.resolution))
        .collect()
}

const BASE_H: &str = "#pragma once
#ifndef FMT_BEGIN_NAMESPACE
#  define FMT_BEGIN_NAMESPACE \\
    namespace fmt {           \\
    inline namespace v12 {
#  define FMT_END_NAMESPACE \\
    }                       \\
    }
#endif
#if FMT_USE_EXCEPTIONS
#  define FMT_TRY try
#  define FMT_CATCH(x) catch (x)
#else
#  define FMT_TRY if (true)
#  define FMT_CATCH(x) if (false)
#endif
";

const CHRONO_H: &str = "#include \"base.h\"
FMT_BEGIN_NAMESPACE
namespace detail {
int set_tm_zone(int t) { return t; }
}
int format(int x) { return x; }
FMT_END_NAMESPACE
";

const USE_CC: &str = "#include \"chrono.h\"
void go() {
  fmt::detail::set_tm_zone(1);
  fmt::format(2);
}
";

/// A namespace a macro of another header opens names what it holds, and a
/// call written through it reaches them.
#[test]
fn a_macro_another_header_defines_opens_its_namespace() {
    let report = analysed(&[
        ("base.h", BASE_H),
        ("chrono.h", CHRONO_H),
        ("use.cc", USE_CC),
    ]);
    assert_eq!(
        names(&report),
        vec![
            "chrono.h::fmt::detail::set_tm_zone",
            "chrono.h::fmt::format",
            "use.cc::go"
        ],
    );
    assert_eq!(
        on(&report, "use.cc", 3),
        vec![(
            "chrono.h::fmt::detail::set_tm_zone".to_string(),
            Some(CallResolution::InTree)
        )]
    );
    assert_eq!(
        on(&report, "use.cc", 4),
        vec![(
            "chrono.h::fmt::format".to_string(),
            Some(CallResolution::InTree)
        )]
    );
}

/// Without the line that closes it, a namespace macro is blanked as before:
/// the rest of the file is not read as one unclosed namespace.
#[test]
fn a_namespace_macro_without_its_closer_is_left_blank() {
    let base = "#define NS_OPEN_HERE namespace fmt {\n";
    let file = "#include \"base.h\"\nNS_OPEN_HERE\nint format(int x) { return x; }\n";
    let report = analysed(&[("base.h", base), ("a.h", file)]);
    assert_eq!(names(&report), vec!["a.h::format"]);
}

/// An inline namespace adds nothing to the names it holds.
#[test]
fn an_inline_namespace_is_part_of_the_one_around_it() {
    let report = analysed(&[
        (
            "a.h",
            "namespace fmt {\ninline namespace v12 {\nvoid g() {}\n}\n}\n",
        ),
        ("b.cc", "#include \"a.h\"\nvoid h() {\n  fmt::g();\n}\n"),
    ]);
    assert_eq!(names(&report), vec!["a.h::fmt::g", "b.cc::h"]);
    assert_eq!(
        on(&report, "b.cc", 3),
        vec![("a.h::fmt::g".to_string(), Some(CallResolution::InTree))]
    );
}

/// `api::v1::g` writes out the inline namespace that `api::g` leaves out, and
/// both name one function.
#[test]
fn an_inline_namespace_can_still_be_written() {
    let report = analysed(&[
        (
            "a.h",
            "namespace api {\ninline namespace v1 {\nvoid g() {}\n}\n}\n",
        ),
        (
            "b.cc",
            "#include \"a.h\"\nvoid h() {\n  api::g();\n  api::v1::g();\n  ::api::v1::g();\n}\n",
        ),
        (
            "c.cc",
            "#include \"a.h\"\nusing namespace api::v1;\nvoid i() {\n  g();\n}\n",
        ),
    ]);
    let the_call = vec![("a.h::api::g".to_string(), Some(CallResolution::InTree))];
    assert_eq!(on(&report, "b.cc", 3), the_call);
    assert_eq!(on(&report, "b.cc", 4), the_call);
    assert_eq!(on(&report, "b.cc", 5), the_call);
    assert_eq!(on(&report, "c.cc", 4), the_call);
}

/// Inside `api`, `v1::g` is written from where the caller stands.
#[test]
fn an_inline_namespace_written_from_inside_its_parent() {
    let report = analysed(&[
        (
            "a.h",
            "namespace api {\ninline namespace v1 {\nvoid g() {}\n}\n}\n",
        ),
        (
            "b.cc",
            "#include \"a.h\"\nnamespace api {\nvoid h() {\n  v1::g();\n}\n}\n",
        ),
    ]);
    assert_eq!(
        on(&report, "b.cc", 4),
        vec![("a.h::api::g".to_string(), Some(CallResolution::InTree))]
    );
}

/// `FMT_BEGIN_NAMESPACE` opens `v12` as well, which a call may write out.
#[test]
fn an_inline_namespace_a_macro_opens_can_be_written() {
    let report = analysed(&[
        ("base.h", BASE_H),
        (
            "format.h",
            "#include \"base.h\"\nFMT_BEGIN_NAMESPACE\nvoid x() {}\nFMT_END_NAMESPACE\n",
        ),
        (
            "b.cc",
            "#include \"format.h\"\nvoid h() {\n  fmt::v12::x();\n  fmt::x();\n}\n",
        ),
    ]);
    let the_call = vec![("format.h::fmt::x".to_string(), Some(CallResolution::InTree))];
    assert_eq!(on(&report, "b.cc", 3), the_call);
    assert_eq!(on(&report, "b.cc", 4), the_call);
}

/// `using namespace api::v1` brings in the members of `v1` and nothing else
/// of `api`: `helper()` is still the global `helper` the caller's file
/// declares, not the `api::helper` beside `v1`, and `g()` the `g` of `v1`.
#[test]
fn a_directive_naming_an_inline_namespace_brings_in_its_members_only() {
    let report = analysed(&[
        (
            "a.h",
            "namespace api {\ninline namespace v1 {\nvoid g() {}\n}\nvoid helper() {}\n}\n",
        ),
        (
            "c.cpp",
            "#include \"a.h\"\nvoid helper();\nusing namespace api::v1;\nvoid caller() {\n  helper();\n  g();\n}\n",
        ),
        ("d.cpp", "#include \"a.h\"\nvoid helper() {}\n"),
    ]);
    assert_eq!(
        on(&report, "c.cpp", 5),
        vec![("d.cpp::helper".to_string(), Some(CallResolution::InTree))]
    );
    assert_eq!(
        on(&report, "c.cpp", 6),
        vec![("a.h::api::g".to_string(), Some(CallResolution::InTree))]
    );
}

/// `using namespace fmt::v12` brings in what `FMT_BEGIN_NAMESPACE` declares.
#[test]
fn a_directive_naming_an_inline_namespace_a_macro_opens_brings_in_its_members() {
    let report = analysed(&[
        ("base.h", BASE_H),
        (
            "format.h",
            "#include \"base.h\"\nFMT_BEGIN_NAMESPACE\nvoid x() {}\nFMT_END_NAMESPACE\n",
        ),
        (
            "b.cc",
            "#include \"format.h\"\nusing namespace fmt::v12;\nvoid h() {\n  x();\n}\n",
        ),
    ]);
    assert_eq!(
        on(&report, "b.cc", 4),
        vec![("format.h::fmt::x".to_string(), Some(CallResolution::InTree))]
    );
}

/// A namespace that is not inline is still part of the name.
#[test]
fn a_plain_namespace_is_not_left_out() {
    let report = analysed(&[
        (
            "a.h",
            "namespace api {\ninline namespace v1 {\nvoid g() {}\n}\nnamespace v2 {\nvoid g() {}\n}\n}\n",
        ),
        (
            "b.cc",
            "#include \"a.h\"\nvoid h() {\n  api::v2::g();\n}\n",
        ),
    ]);
    assert_eq!(
        on(&report, "b.cc", 3),
        vec![("a.h::api::v2::g".to_string(), Some(CallResolution::InTree))]
    );
}

const LIB_MACROS_H: &str = "#define LIB_BEGIN_NAMESPACE namespace lib {
#define LIB_END_NAMESPACE }
";

/// `#undef` and a new `#define` are what the file reads, not the header's.
#[test]
fn a_macro_redefined_in_a_file_opens_what_the_file_says() {
    let report = analysed(&[
        ("macros.h", LIB_MACROS_H),
        (
            "a.cc",
            "#include \"macros.h\"
#undef LIB_BEGIN_NAMESPACE
#define LIB_BEGIN_NAMESPACE namespace custom {
LIB_BEGIN_NAMESPACE
void g() {}
LIB_END_NAMESPACE
",
        ),
        (
            "b.cc",
            "#include \"macros.h\"\nLIB_BEGIN_NAMESPACE\nvoid h() {}\nLIB_END_NAMESPACE\n",
        ),
    ]);
    assert_eq!(names(&report), vec!["a.cc::custom::g", "b.cc::lib::h"]);
}

/// A `.h` holding functions between macros has no C++ of its own to see.
#[test]
fn a_header_of_functions_between_macros_is_cpp() {
    let report = analysed(&[
        ("macros.h", LIB_MACROS_H),
        (
            "g.h",
            "#include \"macros.h\"\nLIB_BEGIN_NAMESPACE\nvoid g() {}\nLIB_END_NAMESPACE\n",
        ),
        ("b.cc", "#include \"g.h\"\nvoid h() {\n  lib::g();\n}\n"),
    ]);
    assert_eq!(names(&report), vec!["b.cc::h", "g.h::lib::g"]);
    assert_eq!(
        on(&report, "b.cc", 3),
        vec![("g.h::lib::g".to_string(), Some(CallResolution::InTree))]
    );
}

/// `FMT_TRY { … } FMT_CATCH(...) {}` is a `try` statement, and what follows
/// it stays in the namespaces around it.
#[test]
fn a_try_written_with_macros_keeps_the_scopes_around_it() {
    let buffer = "#include \"base.h\"
namespace fmt {
namespace detail {
class B {
  ~B() {
    FMT_TRY { flush(); }
    FMT_CATCH(...) {}
  }
  void flush() {}
};
void after() {}
}
void later() {}
}
";
    let report = analysed(&[("base.h", BASE_H), ("buffer.cc", buffer)]);
    assert_eq!(
        names(&report),
        vec![
            "buffer.cc::fmt::detail::B",
            "buffer.cc::fmt::detail::B::flush",
            "buffer.cc::fmt::detail::after",
            "buffer.cc::fmt::later"
        ],
    );
    let destructor = report
        .entities
        .iter()
        .find(|e| e.name == "B")
        .expect("the class");
    assert!(
        destructor
            .source_snippet
            .as_deref()
            .is_some_and(|s| s.contains("FMT_TRY { flush(); }")),
        "the report keeps the text as written: {:?}",
        destructor.source_snippet
    );
}

/// A visibility macro given arguments between `class` and the name is no
/// part of the declaration.
#[test]
fn a_visibility_macro_with_arguments_leaves_the_class() {
    let file = "namespace fmt {
class FMT_SO_VISIBILITY(\"default\") format_error : public std::runtime_error {
 public:
  using std::runtime_error::runtime_error;
};
void after() {}
}
";
    let report = analysed(&[("format.h", file)]);
    assert_eq!(
        names(&report),
        vec!["format.h::fmt::after", "format.h::fmt::format_error"]
    );
}

/// A field the header declares types its receiver in a method defined in a
/// source file that types no name of its own.
#[test]
fn a_field_types_its_receiver_where_the_file_types_nothing_else() {
    let report = analysed(&[
        (
            "impl.h",
            "namespace ldb {\nclass Status {\n public:\n  bool ok();\n};\nclass DBImpl {\n public:\n  void Work();\n private:\n  Status st_;\n};\n}\n",
        ),
        ("status.cc", "#include \"impl.h\"\nnamespace ldb {\nbool Status::ok() { return true; }\n}\n"),
        ("impl.cc", "#include \"impl.h\"\nnamespace ldb {\nvoid DBImpl::Work() {\n  st_.ok();\n}\n}\n"),
    ]);
    assert_eq!(
        on(&report, "impl.cc", 4),
        vec![(
            "status.cc::ldb::Status::ok".to_string(),
            Some(CallResolution::InTree)
        )]
    );
}

/// A library that keeps a copy of an older release for its ABI tests: a call
/// written `Class::member` names the class the caller's includes reach, and
/// the older copy, amalgamated like `single_include` but written otherwise,
/// keeps its own declarations for the calls it makes.
#[test]
fn an_older_copy_of_the_library_is_its_own() {
    let exceptions = "namespace nl {\nnamespace detail {\nclass type_error {\n public:\n  static type_error create(int id) { return type_error(); }\n};\n}\n}\n";
    let from_json = "#include \"exceptions.hpp\"\nnamespace nl {\nnamespace detail {\ntemplate <typename J> void from_json(const J& j) {\n  type_error::create(302);\n}\n}\n}\n";
    let older = "// #include <nl/detail/exceptions.hpp>\n// #include <nl/detail/from_json.hpp>\n// #include <nl/detail/serializer.hpp>\n\
                 namespace nl {\nnamespace detail {\nclass type_error {\n public:\n  static type_error create(int id, int extra) { return type_error(); }\n};\n\
                 class serializer {\n public:\n  void dump(int a) { dump(a - 1); }\n};\n}\n}\n";
    let serializer = "namespace nl {\nnamespace detail {\nclass serializer {\n public:\n  void dump(int a) {}\n};\n}\n}\n";
    let report = analysed(&[
        ("include/nl/detail/exceptions.hpp", exceptions),
        ("include/nl/detail/from_json.hpp", from_json),
        ("include/nl/detail/serializer.hpp", serializer),
        ("tests/abi/json_old.hpp", older),
    ]);
    assert_eq!(
        on(&report, "include/nl/detail/from_json.hpp", 5),
        vec![(
            "include/nl/detail/exceptions.hpp::nl::detail::type_error::create".to_string(),
            Some(CallResolution::InTree)
        )]
    );
    assert_eq!(
        on(&report, "tests/abi/json_old.hpp", 12),
        vec![(
            "tests/abi/json_old.hpp::nl::detail::serializer::dump".to_string(),
            Some(CallResolution::InTree)
        )]
    );
}
