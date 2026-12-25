//! `auto operator()(T value) -> bool { … }` is a declaration.
//!
//! It is how fmt writes every visitor and how any C++ tree writes an iterator,
//! and muundo declared **none** of them: the node naming one is an
//! `operator_name`, which the declarator unwrap walked straight past, so the
//! whole definition became no entity at all.
//!
//! What that cost is not coverage but the MODEL. 417 of the source positions
//! fmt's compiler names as a call target had nothing declared there, so no
//! resolution rule could ever have answered for them — and every operator a
//! class defines looked dead to reachability. fmt's measured ceiling moved from
//! 80.2 % to 94.9 % on this one change, with its coverage untouched.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-cpp-operator-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// Write one file, making the directories it needs.
fn put(dir: &Path, name: &str, body: &str) {
    let path = dir.join(name);
    std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
    std::fs::write(path, body).expect("write");
}

/// Every declaration muundo reports, as `qualified name` and its line.
fn declared(dir: &Path) -> Vec<(String, u32)> {
    muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.to_path_buf(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds")
    .entities
    .iter()
    .map(|e| (e.qualified_name.clone(), e.line_number))
    .collect()
}

/// Is there a declaration whose qualified name ends this way?
fn has(found: &[(String, u32)], wanted: &str) -> bool {
    found.iter().any(|(qn, _)| qn.ends_with(wanted))
}

/// Every operator a class defines is a declaration of its own.
#[test]
fn every_overloaded_operator_is_declared() {
    let dir = scratch();
    put(
        &dir,
        "iter.h",
        "struct Cursor {\n\
         \x20 int at;\n\
         \n\
         \x20 auto operator*() -> int { return at; }\n\
         \x20 auto operator++() -> Cursor& { return *this; }\n\
         \x20 auto operator++(int) -> Cursor { return *this; }\n\
         \x20 auto operator==(const Cursor& other) -> bool { return at == other.at; }\n\
         \x20 auto operator[](int n) -> int { return at + n; }\n\
         \x20 auto operator()(int n) -> int { return at * n; }\n\
         };\n",
    );

    let found = declared(&dir);
    for member in [
        "Cursor::operator*",
        "Cursor::operator++",
        "Cursor::operator==",
        "Cursor::operator[]",
        "Cursor::operator()",
    ] {
        assert!(has(&found, member), "no {member}: {found:?}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// The two `operator++` are two declarations, on their own lines.
///
/// Prefix and postfix are different functions, and a report that folded them
/// into one would count their callers together.
#[test]
fn prefix_and_postfix_are_two_declarations() {
    let dir = scratch();
    put(
        &dir,
        "iter.h",
        "struct Cursor {\n\
         \x20 auto operator++() -> Cursor& { return *this; }\n\
         \x20 auto operator++(int) -> Cursor { return *this; }\n\
         };\n",
    );

    let found = declared(&dir);
    let lines: Vec<u32> = found
        .iter()
        .filter(|(qn, _)| qn.ends_with("operator++"))
        .map(|(_, line)| *line)
        .collect();
    assert_eq!(lines.len(), 2, "two declarations: {found:?}");
    assert!(lines.contains(&2) && lines.contains(&3), "{found:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A free operator, written outside any class, is declared too.
#[test]
fn a_free_operator_is_declared() {
    let dir = scratch();
    put(
        &dir,
        "pt.h",
        "struct Point {\n\
         \x20 int x;\n\
         };\n\
         \n\
         auto operator+(const Point& a, const Point& b) -> Point {\n\
         \x20 return Point{a.x + b.x};\n\
         }\n",
    );

    let found = declared(&dir);
    assert!(has(&found, "pt.h::operator+"), "{found:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A CONVERSION operator is deliberately left out.
///
/// `operator basic_string_view<Char>() const` is an `operator_cast`, whose own
/// text carries its parameter list and qualifiers — naming a declaration after
/// that would put brackets and a `const` in the name. Six positions in fmt, and
/// they stay undeclared rather than carry a name like that.
#[test]
fn a_conversion_operator_is_left_out() {
    let dir = scratch();
    put(
        &dir,
        "conv.h",
        "struct Wrapper {\n\
         \x20 int held;\n\
         \x20 constexpr operator int() const { return held; }\n\
         };\n",
    );

    let found = declared(&dir);
    assert!(
        !found.iter().any(|(qn, _)| qn.contains("operator int")),
        "no name with a type in it: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// An operator used as SYNTAX is a call, when a class overloads it.
///
/// `*it`, `++it` and `a[i]` are `operator*`, `operator++` and `operator[]`. The
/// reader only ever turned a `call_expression` into an edge, so 357 of the
/// positions fmt's compiler names as a call target had no edge written towards
/// them at all — while tree-sitter had given every one of those nodes.
#[test]
fn an_operator_used_as_syntax_is_a_call() {
    let dir = scratch();
    put(
        &dir,
        "main.cc",
        "struct Cursor {\n\
         \x20 int at;\n\
         \x20 auto operator*() -> int { return at; }\n\
         \x20 auto operator++() -> Cursor& { return *this; }\n\
         \x20 auto operator[](int n) -> int { return at + n; }\n\
         };\n\
         \n\
         int walk(Cursor c) {\n\
         \x20 int a = *c;\n\
         \x20 ++c;\n\
         \x20 return a + c[2];\n\
         }\n",
    );

    let reached: Vec<String> = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.to_path_buf(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds")
    .call_edges
    .iter()
    .filter(|e| format!("{:?}", e.resolution) == "Some(InTree)")
    .map(|e| e.callee.clone())
    .collect();
    for member in [
        "Cursor::operator*",
        "Cursor::operator++",
        "Cursor::operator[]",
    ] {
        assert!(
            reached.iter().any(|qn| qn.ends_with(member)),
            "no call to {member}: {reached:?}",
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// An operator nothing overloads is NOT a call.
///
/// `*raw` on a raw pointer and `i++` on an int are what the language does, not
/// calls. Left in, they would claim every dereference in a C++ tree reaches
/// something outside it.
#[test]
fn a_builtin_operator_is_not_a_call() {
    let dir = scratch();
    put(
        &dir,
        "main.cc",
        "int walk(int* raw, int n) {\n\
         \x20 int a = *raw;\n\
         \x20 n++;\n\
         \x20 return a + raw[2] + n;\n\
         }\n",
    );

    let edges = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.to_path_buf(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds")
    .call_edges;
    assert!(
        edges.is_empty(),
        "nothing here is a call: {:?}",
        edges.iter().map(|e| &e.callee).collect::<Vec<_>>(),
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// An out-of-line member is filed under the type its declarator names.
///
/// `void ns::Foo::bar() {}` is how C++ writes a method in a `.cc` file, and the
/// qualifier is read off the declarator's `scope` fields rather than by stripping
/// the leaf name out of the text.
#[test]
fn an_out_of_line_member_is_filed_under_its_type() {
    let dir = scratch();
    put(
        &dir,
        "impl.cc",
        "namespace ns {\n\
         struct Foo {\n\
         \x20 void bar();\n\
         };\n\
         }\n\
         \n\
         void ns::Foo::bar() {}\n\
         \n\
         void plain() {}\n",
    );

    let found = declared(&dir);
    assert!(
        has(&found, "ns::Foo::bar"),
        "the two scopes are both on it: {found:?}",
    );
    assert!(
        found.iter().any(|(qn, _)| qn == "impl.cc::plain"),
        "and a free function keeps none: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A name qualified by the GLOBAL scope has no qualifier.
///
/// `::bar` carries no `scope` node at all, which is a qualified name with nothing
/// to file it under.
#[test]
fn the_global_scope_is_not_a_qualifier() {
    let dir = scratch();
    put(&dir, "g.cc", "void bar();\n\nvoid ::bar() {}\n");

    let found = declared(&dir);
    assert!(
        found.iter().any(|(qn, _)| qn == "g.cc::bar"),
        "filed at the top level: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}
