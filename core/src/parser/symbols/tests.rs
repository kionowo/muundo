//! The table, checked on snippets: what a name is at a position, and what it
//! holds there.

use super::build::build;
use super::{BindingKind, FileSymbols, Holds, Pos, Value};
use crate::parser::Language;

/// The table of one snippet.
fn table(language: Language, source: &str) -> FileSymbols {
    let mut parser = tree_sitter::Parser::new();
    parser.set_language(language.grammar()).unwrap();
    let tree = parser.parse(source, None).unwrap();
    build(&tree, source, language)
}

/// The position of the `n`th occurrence (1-based) of `needle` in `source`.
fn at(source: &str, needle: &str, nth: usize) -> Pos {
    let mut from = 0;
    let mut found = 0;
    for _ in 0..nth {
        found = source[from..].find(needle).expect("needle present") + from;
        from = found + needle.len();
    }
    let line = source[..found].matches('\n').count() as u32 + 1;
    let column = (found - source[..found].rfind('\n').map(|i| i + 1).unwrap_or(0)) as u32 + 1;
    Pos { line, column }
}

/// The name a needle starts with: `utils();` asks about `utils`.
fn name_of(needle: &str) -> &str {
    let end = needle
        .find(|c: char| !(c.is_alphanumeric() || c == '_'))
        .unwrap_or(needle.len());
    &needle[..end]
}

/// What kind of binding the needle's name is at its `nth` occurrence.
fn kind_at(t: &FileSymbols, source: &str, needle: &str, nth: usize) -> Option<BindingKind> {
    t.lookup(name_of(needle), at(source, needle, nth))
        .map(|id| t.binding(id).kind)
}

/// What the needle's name holds at its `nth` occurrence.
fn holds_at(t: &FileSymbols, source: &str, needle: &str, nth: usize) -> Holds {
    let name = name_of(needle);
    let pos = at(source, needle, nth);
    let id = t.lookup(name, pos).expect("bound");
    t.holds(id, pos)
}

#[test]
fn a_parameter_shadows_the_function_of_the_same_name() {
    let src = "function utils() {}\nfunction f(utils) { utils(); }\nutils();\n";
    let t = table(Language::JavaScript, src);
    assert_eq!(
        kind_at(&t, src, "utils();", 1),
        Some(BindingKind::Parameter)
    );
    assert_eq!(kind_at(&t, src, "utils();", 2), Some(BindingKind::Function));
}

#[test]
fn a_require_is_an_import_and_a_destructured_one_names_its_member() {
    let src = "const utils = require('./utils');\nconst { etag, fresh: f } = require('./u2');\nutils.etag(); etag(); f();\n";
    let t = table(Language::JavaScript, src);
    let (b, h) = t.resolve("utils", at(src, "utils.etag", 1)).unwrap();
    assert_eq!(b.kind, BindingKind::Local);
    assert_eq!(
        h,
        Holds::Known(Value::Import {
            module: "./utils".into(),
            name: crate::parser::DEFAULT_EXPORT_SENTINEL.into()
        })
    );
    let (_, h) = t.resolve("f", at(src, "f();", 1)).unwrap();
    assert_eq!(
        h,
        Holds::Known(Value::Import {
            module: "./u2".into(),
            name: "fresh".into()
        })
    );
}

#[test]
fn an_es_import_binds_its_alias_and_is_visible_before_its_line() {
    let src = "g();\nimport a, { b as c } from './m';\nimport * as n from './n';\nfunction g() { a(); c(); n.x(); }\n";
    let t = table(Language::TypeScript, src);
    let (b, _) = t.resolve("c", at(src, "c();", 1)).unwrap();
    assert_eq!(
        b.value,
        Value::Import {
            module: "./m".into(),
            name: "b".into()
        }
    );
    assert_eq!(kind_at(&t, src, "g();", 1), Some(BindingKind::Function));
    assert_eq!(kind_at(&t, src, "n.x", 1), Some(BindingKind::Import));
}

#[test]
fn the_last_write_above_the_use_wins_and_a_branch_proves_nothing() {
    let src = "function f(x) {\n  let h = a;\n  h = b;\n  h();\n  if (x) { h = c; }\n  h();\n  if (x) { h = d; } else { h = d; }\n  h();\n}\n";
    let t = table(Language::JavaScript, src);
    assert_eq!(
        holds_at(&t, src, "h();", 1),
        Holds::Known(Value::Name("b".into()))
    );
    assert_eq!(holds_at(&t, src, "h();", 2), Holds::Unknown);
    // Both arms agree, and the use is after the whole `if`: known.
    assert_eq!(
        holds_at(&t, src, "h();", 3),
        Holds::Known(Value::Name("d".into()))
    );
}

#[test]
fn a_write_later_in_a_loop_reaches_an_earlier_use() {
    let src = "def f(xs):\n    h = a\n    for x in xs:\n        h()\n        h = b\n    h()\n";
    let t = table(Language::Python, src);
    assert_eq!(holds_at(&t, src, "h()", 1), Holds::Unknown);
    // After the loop: the body may or may not have run.
    assert_eq!(holds_at(&t, src, "h()", 2), Holds::Unknown);
}

#[test]
fn a_closure_that_rewrites_a_name_makes_it_unknown_and_a_var_is_function_wide() {
    let src = "function f() {\n  let h = a;\n  function g() { h = b; }\n  h();\n  if (true) { var v = c; }\n  v();\n}\n";
    let t = table(Language::JavaScript, src);
    assert_eq!(holds_at(&t, src, "h();", 1), Holds::Unknown);
    assert_eq!(kind_at(&t, src, "v();", 1), Some(BindingKind::Local));
    assert_eq!(holds_at(&t, src, "v();", 1), Holds::Unknown);
}

#[test]
fn python_binds_by_assignment_in_its_function_and_sees_the_module_below() {
    let src = "def f():\n    q = make()\n    q()\n    return later()\n\ndef later():\n    pass\n\nq = other\n";
    let t = table(Language::Python, src);
    let (b, h) = t.resolve("q", at(src, "q()", 1)).unwrap();
    assert_eq!(b.kind, BindingKind::Local);
    assert_eq!(h, Holds::Known(Value::call("make")));
    assert_eq!(kind_at(&t, src, "later()", 1), Some(BindingKind::Function));
    // The module-level `q` is another binding, in the file scope.
    assert_ne!(
        t.lookup("q", at(src, "q()", 1)),
        t.lookup("q", at(src, "q = other", 1))
    );
}

#[test]
fn python_pairs_a_tuple_assignment_and_reads_imports() {
    let src =
        "import os.path\nfrom m import a as b, c\na, d = f1, f2\na()\nd()\nb()\nos.path.join()\n";
    let t = table(Language::Python, src);
    assert_eq!(
        holds_at(&t, src, "a()", 1),
        Holds::Known(Value::Name("f1".into()))
    );
    assert_eq!(
        holds_at(&t, src, "d()", 1),
        Holds::Known(Value::Name("f2".into()))
    );
    assert_eq!(
        holds_at(&t, src, "b()", 1),
        Holds::Known(Value::Import {
            module: "m".into(),
            name: "a".into()
        })
    );
    assert_eq!(kind_at(&t, src, "os.path", 1), Some(BindingKind::Import));
}

#[test]
fn a_mutated_or_escaped_receiver_is_disturbed_and_an_untouched_one_is_not() {
    let src = "const utils = require('./utils');\nconst other = require('./other');\nutils.etag = mine;\nconsume(other);\nconst clean = require('./clean');\nclean.run(other.x);\nfunction g(clean) { clean.p = 1; }\n";
    let t = table(Language::JavaScript, src);
    let utils = t.lookup("utils", at(src, "utils.etag =", 1)).unwrap();
    let other = t.lookup("other", at(src, "other);", 1)).unwrap();
    let clean = t.lookup("clean", at(src, "clean.run", 1)).unwrap();
    assert!(t.disturbed(utils));
    assert!(t.disturbed(other));
    // The parameter `clean` in `g` is another binding: mutating it says
    // nothing about the module-level one.
    assert!(!t.disturbed(clean));
}

#[test]
fn rust_shadows_with_let_and_reads_a_use_tree() {
    let src = "use a::b::{c as d, e};\nuse x::y;\nfn f(p: u32, (q, r): (u8, u8)) {\n    let h = make();\n    let h = other;\n    h();\n    if let Some(v) = opt { v(); }\n    for i in xs { i(); }\n    match p { 1 => { let w = 2; } _ => {} }\n}\n";
    let t = table(Language::Rust, src);
    assert_eq!(
        holds_at(&t, src, "h();", 1),
        Holds::Known(Value::Name("other".into()))
    );
    assert_eq!(kind_at(&t, src, "v();", 1), Some(BindingKind::Local));
    assert_eq!(kind_at(&t, src, "i();", 1), Some(BindingKind::Local));
    let d = t.binding(t.lookup("d", at(src, "fn f", 1)).unwrap());
    assert_eq!(
        d.value,
        Value::Import {
            module: "a::b".into(),
            name: "c".into()
        }
    );
    let y = t.binding(t.lookup("y", at(src, "fn f", 1)).unwrap());
    assert_eq!(
        y.value,
        Value::Import {
            module: "x".into(),
            name: "y".into()
        }
    );
    // `p` is a parameter; `q` and `r` come out of a tuple pattern.
    assert_eq!(kind_at(&t, src, "p {", 1), Some(BindingKind::Parameter));
    assert_eq!(
        t.lookup("r", at(src, "let h", 1))
            .map(|id| t.binding(id).kind),
        Some(BindingKind::Parameter)
    );
}

#[test]
fn go_declares_with_short_var_and_pairs_its_sides() {
    let src = "package p\nimport ( \"fmt\"; x \"a/b\" )\nfunc f(a, b int) {\n\tq, r := g(), h\n\tq()\n\tr()\n\tfor i, v := range xs { v() }\n\tfmt.Println()\n\tx.Y()\n}\n";
    let t = table(Language::Go, src);
    assert_eq!(holds_at(&t, src, "q()", 1), Holds::Known(Value::call("g")));
    assert_eq!(
        holds_at(&t, src, "r()", 1),
        Holds::Known(Value::Name("h".into()))
    );
    assert_eq!(kind_at(&t, src, "v()", 1), Some(BindingKind::Local));
    assert_eq!(kind_at(&t, src, "a, b", 1), Some(BindingKind::Parameter));
    assert_eq!(kind_at(&t, src, "x.Y", 1), Some(BindingKind::Import));
    let fmt = t.binding(t.lookup("fmt", at(src, "fmt.Println", 1)).unwrap());
    assert_eq!(fmt.kind, BindingKind::Import);
}

#[test]
fn java_sees_members_throughout_and_locals_from_their_line() {
    let src = "import a.b.C;\nclass A {\n  void m(int x) { q(); int q = g(); helper(x); C.run(); for (int i : xs) { i.run(); } try { } catch (E e) { e.run(); } }\n  void helper(int y) {}\n  int field = 1;\n}\n";
    let t = table(Language::Java, src);
    // `q()` is written before `int q`, so the name is not a local there.
    assert_eq!(kind_at(&t, src, "q();", 1), None);
    assert_eq!(
        kind_at(&t, src, "helper(x)", 1),
        Some(BindingKind::Function)
    );
    assert_eq!(kind_at(&t, src, "C.run", 1), Some(BindingKind::Import));
    assert_eq!(kind_at(&t, src, "i.run", 1), Some(BindingKind::Local));
    assert_eq!(kind_at(&t, src, "e.run", 1), Some(BindingKind::Local));
    assert_eq!(kind_at(&t, src, "x)", 1), Some(BindingKind::Parameter));
}

#[test]
fn csharp_kotlin_and_cpp_bind_their_parameters_and_locals() {
    let cs = "namespace N { class A { void M(int x) { var q = G(); q(); foreach (var i in xs) { i(); } } } }\n";
    let t = table(Language::CSharp, cs);
    assert_eq!(holds_at(&t, cs, "q();", 1), Holds::Known(Value::call("G")));
    assert_eq!(kind_at(&t, cs, "i();", 1), Some(BindingKind::Local));
    assert_eq!(kind_at(&t, cs, "x)", 1), Some(BindingKind::Parameter));

    let kt =
        "import a.b.C as D\nfun f(x: Int) { val q = g(); q(); for (i in xs) { i() }; D.run() }\n";
    let t = table(Language::Kotlin, kt);
    assert_eq!(holds_at(&t, kt, "q();", 1), Holds::Known(Value::call("g")));
    assert_eq!(kind_at(&t, kt, "i()", 1), Some(BindingKind::Local));
    assert_eq!(kind_at(&t, kt, "D.run", 1), Some(BindingKind::Import));

    let cpp = "int proto(int z);\nnamespace ns { struct A { void m(int x) { auto q = g(); q(); for (auto& i : xs) { i(); } } }; }\nint f(int p) { p(); return 0; }\n";
    let t = table(Language::Cpp, cpp);
    assert_eq!(holds_at(&t, cpp, "q();", 1), Holds::Known(Value::call("g")));
    assert_eq!(kind_at(&t, cpp, "i();", 1), Some(BindingKind::Local));
    assert_eq!(kind_at(&t, cpp, "p();", 1), Some(BindingKind::Parameter));
    // A prototype's parameter is not a binding anywhere.
    assert_eq!(t.lookup("z", at(cpp, "namespace", 1)), None);
    assert_eq!(
        kind_at(&t, cpp, "proto(int z)", 1),
        Some(BindingKind::Function)
    );
}

#[test]
fn a_class_body_hides_its_names_from_its_methods_where_the_language_does() {
    let py = "def helper():\n    pass\nclass A:\n    helper = other\n    def m(self):\n        helper()\n";
    let t = table(Language::Python, py);
    assert_eq!(kind_at(&t, py, "helper()", 1), Some(BindingKind::Function));
    let java = "class A {\n  int helper() { return 1; }\n  void m() { helper(); }\n}\n";
    let t = table(Language::Java, java);
    assert_eq!(
        kind_at(&t, java, "helper();", 1),
        Some(BindingKind::Function)
    );
}

#[test]
fn an_awaited_call_holds_nothing_readable_and_a_plain_one_holds_the_call() {
    let src = "async function f() {\n  const r = await ky.get(url);\n  r.text();\n  const p = ky.get(url);\n  p.text();\n}\n";
    let t = table(Language::TypeScript, src);
    assert_eq!(holds_at(&t, src, "r.text", 1), Holds::Known(Value::Opaque));
    assert_eq!(
        holds_at(&t, src, "p.text", 1),
        Holds::Known(Value::call("ky.get"))
    );
    // And the call value knows where its own name is: line 4, where
    // `.get` is written.
    let id = t.lookup("p", at(src, "p.text", 1)).unwrap();
    match t.holds_where(id, at(src, "p.text", 1)) {
        Some((_, Value::Call { at, .. })) => assert_eq!(at.line, 4),
        other => panic!("expected a call, got {other:?}"),
    }
}

#[test]
fn a_language_without_a_grammar_has_an_empty_table() {
    let t = table(Language::Yaml, "a: 1\n");
    assert!(t.is_empty());
    assert_eq!(t.lookup("a", Pos::line_start(1)), None);
}
