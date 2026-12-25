//! Which of several declarations sharing one qualified name a call reaches.
//!
//! `qualified_name` does not tell overloads apart, by design: the metric
//! graph keys on it and so does every consumer. What the edge gains is
//! `declaration_line`, the line of the ONE overload the call fits — decided
//! from the count of arguments, then from the types the source writes for
//! them against the types written for the parameters. A literal has a type,
//! a construction names one, a plain name has the type its declaration
//! wrote; anything else refuses no candidate, and two class types never
//! refuse each other, because one may extend the other and the spelling does
//! not say. Where more than one candidate survives, the field stays absent.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-overload-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// The in-tree edge at a line calling `leaf`, and the declaration line it names.
fn declared_at(
    report: &muundo_core::models::AnalysisReport,
    file: &str,
    line: u32,
    leaf: &str,
) -> (String, Option<u32>) {
    let edge = report
        .call_edges
        .iter()
        .find(|e| e.file_path == file && e.line_number == line && e.callee.ends_with(leaf))
        .unwrap_or_else(|| panic!("no edge calling {leaf} at {file}:{line}"));
    (edge.callee.clone(), edge.declaration_line)
}

#[test]
fn java_overloads_are_told_apart_by_count_then_by_written_type() {
    let dir = scratch();
    std::fs::write(
        dir.join("Over.java"),
        "class Over {\n\
         \x20 void f(int x) {}\n\
         \x20 void f(String s) {}\n\
         \x20 void f(int a, int b) {}\n\
         \x20 void g(Base b) {}\n\
         \x20 void g(Sub s) {}\n\
         \x20 void g(String s) {}\n\
         \x20 void run(String word, Sub sub) {\n\
         \x20   f(1);\n\
         \x20   f(\"s\");\n\
         \x20   f(1, 2);\n\
         \x20   f(word);\n\
         \x20   g(word);\n\
         \x20   g(sub);\n\
         \x20 }\n\
         }\n\
         class Base {}\n\
         class Sub extends Base {}\n",
    )
    .unwrap();
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    let f = "Over.java::Over::f";
    assert_eq!(
        declared_at(&report, "Over.java", 9, "f"),
        (f.into(), Some(2)),
        "an int literal"
    );
    assert_eq!(
        declared_at(&report, "Over.java", 10, "f"),
        (f.into(), Some(3)),
        "a string literal"
    );
    assert_eq!(
        declared_at(&report, "Over.java", 11, "f"),
        (f.into(), Some(4)),
        "two arguments"
    );
    assert_eq!(
        declared_at(&report, "Over.java", 12, "f"),
        (f.into(), Some(3)),
        "a parameter whose type the declaration wrote"
    );
    // `String` is closed: a `String` refuses `Base` and `Sub`, and one survives.
    assert_eq!(
        declared_at(&report, "Over.java", 13, "g"),
        ("Over.java::Over::g".into(), Some(7)),
        "a closed type refuses every class parameter"
    );
    // `Sub extends Base` is written in this tree: a `Sub` fits both, and the
    // MOST SPECIFIC of the two is the one the language picks.
    assert_eq!(
        declared_at(&report, "Over.java", 14, "g"),
        ("Over.java::Over::g".into(), Some(6)),
        "the written hierarchy picks the most specific overload"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_rust_string_literal_is_a_str_and_a_catch_clause_is_not_a_parameter_list() {
    let dir = scratch();
    std::fs::write(
        dir.join("s.rs"),
        "pub struct Str;\n\
         impl From<String> for Str {\n    fn from(name: String) -> Self { Str }\n}\n\
         impl From<&'static str> for Str {\n    fn from(name: &'static str) -> Self { Str }\n}\n\
         fn use_it() -> Str {\n    Str::from(\"Commands\")\n}\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("Catch.java"),
        "class Catch {\n\
         \x20 String read(java.io.Reader r, Object t) {\n\
         \x20   try { return \"\"; } catch (RuntimeException e) { return null; }\n\
         \x20 }\n\
         \x20 String read(String s, Object t) { return s; }\n\
         \x20 void run(java.io.Reader reader) { read(reader, null); }\n\
         }\n",
    )
    .unwrap();
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    // A Rust string literal is a `&str`, never a `String`: the `fn from` of
    // the second `impl`, on line 6.
    assert_eq!(declared_at(&report, "s.rs", 9, "from").1, Some(6));
    // The handler's `(RuntimeException e)` is not `read`'s parameter list; the
    // call with a `Reader` reaches the first overload.
    assert_eq!(declared_at(&report, "Catch.java", 6, "read").1, Some(2));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn java_overloads_are_told_by_the_hierarchy_the_most_specific_and_what_a_call_returns() {
    let dir = scratch();
    std::fs::write(
        dir.join("Gson.java"),
        "public abstract class JsonElement {}\n\
         class JsonObject extends JsonElement {}\n\
         class JsonNull extends JsonElement { static final JsonNull INSTANCE = new JsonNull(); }\n\
         class TypeToken<T> {}\n\
         class Gson {\n\
         \x20 public String toJson(Object src) { return \"\"; }\n\
         \x20 public String toJson(JsonElement e) { return \"\"; }\n\
         \x20 public <T> T fromJson(String json, Class<T> c) { return null; }\n\
         \x20 public <T> T fromJson(String json, java.lang.reflect.Type t) { return null; }\n\
         \x20 public <T> T fromJson(String json, TypeToken<T> t) { return null; }\n\
         \x20 public JsonElement toJsonTree(Object src) { return null; }\n\
         }\n\
         class Point {}\n\
         class Use {\n\
         \x20 static class A { A(String s) {} }\n\
         \x20 static <T> T same(T t) { return t; }\n\
         \x20 void run(Gson gson, Point point, Object obj, JsonObject jo, Runnable r) {\n\
         \x20   gson.toJson(new A(\"bar\"));\n\
         \x20   gson.toJson(point);\n\
         \x20   gson.toJson(obj);\n\
         \x20   gson.toJson(jo);\n\
         \x20   gson.fromJson(\"{}\", Point.class);\n\
         \x20   gson.toJson(gson.toJsonTree(point));\n\
         \x20   gson.toJson(JsonNull.INSTANCE);\n\
         \x20   gson.toJson(this);\n\
         \x20   gson.fromJson(\"{}\", same(Point.class));\n\
         \x20   gson.toJson(() -> {});\n\
         \x20 }\n\
         }\n",
    )
    .unwrap();
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    let line = |l: u32, leaf: &str| declared_at(&report, "Gson.java", l, leaf).1;
    // A declared class whose ancestry stays in the tree is not a `JsonElement`.
    assert_eq!(line(18, "toJson"), Some(6), "a nested class with no bases");
    assert_eq!(
        line(19, "toJson"),
        Some(6),
        "a declared class with no bases"
    );
    // An `Object` fits only `Object`.
    assert_eq!(line(20, "toJson"), Some(6), "an Object");
    // A declared subclass fits both, and the most specific is named.
    assert_eq!(
        line(21, "toJson"),
        Some(7),
        "a JsonObject is the more specific JsonElement"
    );
    // `Point.class` is a `Class`, which is a `Type`; `Class<T>` is the more
    // specific of the two, and never a `TypeToken`.
    assert_eq!(line(22, "fromJson"), Some(8), "a class literal");
    // What a call returns: `toJsonTree` is declared to return a JsonElement.
    assert_eq!(line(23, "toJson"), Some(7), "an argument that is a call");
    // A static field of a declared type carries the type the field wrote.
    assert_eq!(line(24, "toJson"), Some(7), "a static field");
    // `this` is a `Use`, which is no JsonElement.
    assert_eq!(line(25, "toJson"), Some(6), "this");
    // `<T> T same(T)` returns whatever it was given: nothing is known, and
    // the two that fit are not told apart.
    assert_eq!(
        line(26, "fromJson"),
        None,
        "a call returning a type variable"
    );
    // A lambda is no `Object` and no `JsonElement` — nothing fits, nothing is named.
    assert_eq!(line(27, "toJson"), None, "a lambda");
    let _ = std::fs::remove_dir_all(&dir);
}
