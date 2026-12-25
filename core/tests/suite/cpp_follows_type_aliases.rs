//! C++ type aliases, followed to the type they name — nlohmann/json writes
//! `using json = basic_json<>;` and then `json j; j.dump();` everywhere.
//!
//! A name typed with an alias is of the type it names; a construction or a
//! static call written with the alias reaches that type; and an alias two
//! declarations disagree on, or one naming a type the tree does not declare,
//! is left as written.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A tree of files, analysed: `(file, line, callee, resolution, declaration
/// line)` per edge.
fn answers(files: &[(&str, &str)]) -> Vec<(String, u32, String, String, Option<u32>)> {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir: PathBuf = std::env::temp_dir().join(format!(
        "muundo-cpp-aliases-{}-{}",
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
            e.declaration_line,
        )
    })
    .collect()
}

/// The answers on one line of one file.
fn on(found: &[(String, u32, String, String, Option<u32>)], file: &str, line: u32) -> Vec<String> {
    let mut named: Vec<String> = found
        .iter()
        .filter(|(f, l, _, _, _)| f == file && *l == line)
        .map(|(_, _, c, r, d)| format!("{c} [{r}] @{d:?}"))
        .collect();
    named.sort();
    named
}

const JSON_HPP: &str = "namespace nlohmann {
template<typename T = int>
class basic_json {
 public:
  int dump(int indent = -1) const { return 0; }
  static basic_json parse(const char* s) { return basic_json(); }
  bool is_null() const { return true; }
};
using json = basic_json<>;
}
";

const USE_CPP: &str = "#include \"j.hpp\"
using nlohmann::json;
void f() {
  json j;
  j.dump();
  json k = json::parse(\"{}\");
  k.is_null();
  nlohmann::json m;
  m.dump(2);
}
";

/// Every call through `json` reaches `basic_json`, the construction
/// `nlohmann::json m;` included — it read as leaving the tree.
#[test]
fn a_call_through_an_alias_reaches_the_type_it_names() {
    let found = answers(&[("j.hpp", JSON_HPP), ("t.cpp", USE_CPP)]);
    let at = |line| on(&found, "t.cpp", line);
    assert!(
        at(4)
            .iter()
            .any(|a| a.starts_with("j.hpp::nlohmann::basic_json [Some(InTree)]")),
        "{:?}",
        at(4)
    );
    assert!(
        at(5)
            .iter()
            .any(|a| a.starts_with("j.hpp::nlohmann::basic_json::dump [Some(InTree)]")),
        "{:?}",
        at(5)
    );
    assert!(
        at(6)
            .iter()
            .any(|a| a.starts_with("j.hpp::nlohmann::basic_json::parse [Some(InTree)]")),
        "{:?}",
        at(6)
    );
    assert!(
        at(7)
            .iter()
            .any(|a| a.starts_with("j.hpp::nlohmann::basic_json::is_null [Some(InTree)]")),
        "{:?}",
        at(7)
    );
    assert!(at(8).iter().all(|a| !a.contains("Outside")), "{:?}", at(8));
    assert!(
        at(9)
            .iter()
            .any(|a| a.starts_with("j.hpp::nlohmann::basic_json::dump [Some(InTree)]")),
        "{:?}",
        at(9)
    );
}

const TWO_MEANINGS: &str = "struct A { void run() {} };
struct B { void run() {} };
namespace one { using value_type = A; }
namespace two { using value_type = B; }
using text = std::string;
void use(one::value_type v, text t) {
  v.run();
  t.size();
}
";

/// `value_type` names `A` in one place and `B` in another: neither is
/// chosen. `text` names `std::string`, a type the tree does not declare:
/// the call on it is not drawn into the tree.
#[test]
fn an_alias_of_two_types_or_of_none_in_the_tree_is_left_as_written() {
    let found = answers(&[("two.cpp", TWO_MEANINGS)]);
    let at = |line| on(&found, "two.cpp", line);
    assert!(
        at(7).iter().all(|a| !a.contains("::run [Some(InTree)]")),
        "{:?}",
        at(7)
    );
    assert!(at(8).iter().all(|a| !a.contains("InTree")), "{:?}", at(8));
}

const LIB_A: &str =
    "namespace lib {\nclass Widget {\n public:\n  int size() const { return 0; }\n};\n}\n";
const LIB_B: &str = "namespace lib {\ninline int helper() { return 1; }\n}\n";
const LIB_C: &str = "namespace lib {\ninline int other() { return 2; }\n}\n";
const AMALGAMATED: &str = "// #include <lib/a.hpp>\nnamespace lib {\nclass Widget {\n public:\n  int size() const { return 0; }\n};\n}\n// #include <lib/b.hpp>\nnamespace lib {\ninline int helper() { return 1; }\n}\n// #include <lib/c.hpp>\nnamespace lib {\ninline int other() { return 2; }\n}\n";
const USES_THE_LIB: &str = "#include <lib/a.hpp>\n#include <lib/b.hpp>\nvoid use() {\n  lib::Widget w;\n  w.size();\n  lib::helper();\n}\n";

/// `single/lib.hpp` copies the three headers the tree holds, as its
/// `// #include` lines say: a call is placed on the header, not on two
/// declarations of the same thing.
#[test]
fn an_amalgamation_is_not_where_a_call_is_placed() {
    let found = answers(&[
        ("include/lib/a.hpp", LIB_A),
        ("include/lib/b.hpp", LIB_B),
        ("include/lib/c.hpp", LIB_C),
        ("single/lib.hpp", AMALGAMATED),
        ("use.cpp", USES_THE_LIB),
    ]);
    let at = |line| on(&found, "use.cpp", line);
    assert!(
        at(5)
            .iter()
            .any(|a| a.starts_with("include/lib/a.hpp::lib::Widget::size [Some(InTree)]")),
        "{:?}",
        at(5)
    );
    assert!(
        at(6)
            .iter()
            .any(|a| a.starts_with("include/lib/b.hpp::lib::helper [Some(InTree)]")),
        "{:?}",
        at(6)
    );
}

const MACRO_LINES: &str = "LIB_NAMESPACE_BEGIN
LIB_TEMPLATE_DECLARATION
class Value {
  LIB_PRIVATE_UNLESS_TESTED:
    int hidden() { return 0; }
  public:
    int shown() { return hidden(); }
};
LIB_NAMESPACE_END
void use(Value v) {
  v.shown();
}
";

/// Lines holding nothing but macros — a namespace opened by one, a template
/// header, an access specifier — leave the class whole: `shown` and
/// `hidden` are its members, and the calls reach them.
#[test]
fn lines_of_macros_alone_leave_the_class_whole() {
    let found = answers(&[("value.hpp", MACRO_LINES)]);
    let at = |line| on(&found, "value.hpp", line);
    assert!(
        at(7)
            .iter()
            .any(|a| a.starts_with("value.hpp::Value::hidden [Some(InTree)]")),
        "{:?}",
        at(7)
    );
    assert!(
        at(11)
            .iter()
            .any(|a| a.starts_with("value.hpp::Value::shown [Some(InTree)]")),
        "{:?}",
        at(11)
    );
}
