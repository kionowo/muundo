//! Five calls the reference projects of the architecture check left
//! unplaced, and the guards each answer needs — every one checked against
//! what the compiler binds (Roslyn for C#, `callgraph` for Go):
//!
//! - a C# `partial` class is one type: its construction, a call on it, and a
//!   call from one half to a member of the other;
//! - a C# extension method on a type the tree declares whole — but not on a
//!   type whose own members are not here, where the type's method comes first;
//! - a member inherited by name is not the answer when it cannot take the call;
//! - a Go composite literal names its receiver's type, in the package written;
//! - a Go dot import binds the package's exported names, not the others.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-pieces-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// The callee every call on `line` of `file` was placed at.
fn placed(files: &[(&str, &str)], file: &str, line: u32) -> Vec<String> {
    let dir = scratch();
    for (path, body) in files {
        let at = dir.join(path);
        std::fs::create_dir_all(at.parent().expect("parent")).expect("dirs");
        std::fs::write(at, body).expect("write");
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
        .filter(|e| e.file_path == file && e.line_number == line)
        .map(|e| format!("{} {:?}", e.callee, e.resolution))
        .collect();
    found.sort();
    found
}

const PAGE: (&str, &str) = (
    "Web/Page.cs",
    "namespace Shop.Web\n{\n    public partial class Page\n    {\n        public string Title() => \"Shop\";\n    }\n}\n",
);
const FOOTER: (&str, &str) = (
    "Web/Page.Footer.cs",
    "namespace Shop.Web\n{\n    public partial class Page\n    {\n        public string Footer() => Title();\n    }\n}\n",
);

#[test]
fn a_partial_class_is_one_type() {
    let job = (
        "Batch/Job.cs",
        "using Shop.Web;\n\nnamespace Shop.Batch\n{\n    public class Job\n    {\n        public string Heading() => new Page().Title();\n    }\n}\n",
    );
    let got = placed(&[PAGE, FOOTER, job], "Batch/Job.cs", 7);
    assert_eq!(
        got,
        [
            "Web/Page.Footer.cs::Page Some(InTree)",
            "Web/Page.cs::Page::Title Some(InTree)"
        ]
    );
    let got = placed(&[PAGE, FOOTER], "Web/Page.Footer.cs", 5);
    assert_eq!(got, ["Web/Page.cs::Page::Title Some(InTree)"]);
}

#[test]
fn the_half_that_declares_the_constructor_is_the_type() {
    let writer = (
        "Writer.cs",
        "namespace J\n{\n    public partial class Writer\n    {\n        public Writer(int n) { }\n    }\n}\n",
    );
    let writer_async = (
        "Writer.Async.cs",
        "namespace J\n{\n    public partial class Writer\n    {\n        public void Flush() { }\n    }\n}\n",
    );
    let user = (
        "User.cs",
        "namespace J\n{\n    public class User\n    {\n        public void Go() { new Writer(1).Flush(); }\n    }\n}\n",
    );
    let got = placed(&[writer, writer_async, user], "User.cs", 5);
    assert!(
        got.iter()
            .all(|c| !c.starts_with("Writer.Async.cs::Writer ")),
        "the construction is not the half without constructors: {got:?}"
    );
    assert!(
        got.contains(&"Writer.Async.cs::Writer::Flush Some(InTree)".to_string()),
        "{got:?}"
    );
}

const ORDER: (&str, &str) = (
    "Store/Order.cs",
    "namespace Shop.Store\n{\n    public class Order { public long Cents; }\n\n    public static class OrderExtensions\n    {\n        public static long Total(this Order order) => order.Cents;\n        public static string Shout(this string s) => s;\n    }\n}\n",
);
const REPORT: (&str, &str) = (
    "Web/Report.cs",
    "namespace Shop.Web\n{\n    public class Report\n    {\n        public long Total() => 0;\n        public string Trim() => \"\";\n    }\n}\n",
);

#[test]
fn an_extension_on_a_type_the_tree_knows_whole_is_the_call() {
    let totals = (
        "Web/Totals.cs",
        "using Shop.Store;\n\nnamespace Shop.Web\n{\n    public class Totals\n    {\n        public long Of(Order order) { return order.Total(); }\n    }\n}\n",
    );
    let got = placed(&[ORDER, REPORT, totals], "Web/Totals.cs", 7);
    assert_eq!(got, ["Store/Order.cs::OrderExtensions::Total Some(InTree)"]);
}

#[test]
fn an_extension_is_not_seen_from_a_namespace_that_does_not_import_it() {
    let blind = (
        "Other/Blind.cs",
        "namespace Elsewhere\n{\n    public class Blind\n    {\n        public long Of(Shop.Store.Order order) { return order.Total(); }\n    }\n}\n",
    );
    let got = placed(&[ORDER, REPORT, blind], "Other/Blind.cs", 5);
    assert!(
        got.iter().all(|c| !c.contains("OrderExtensions::Total")),
        "no `using Shop.Store`: {got:?}"
    );
}

#[test]
fn on_a_type_whose_members_are_not_here_the_name_must_be_unique() {
    // `s.Trim()` on a `string`: the framework's `Trim` comes before any
    // extension, and two declarations of `Trim` in the tree claim nothing.
    let caller = (
        "Web/Caller.cs",
        "using Shop.Store;\n\nnamespace Shop.Web\n{\n    public class Caller\n    {\n        public string Go(string s) { return s.Trim(); }\n    }\n}\n",
    );
    let trim_extension = (
        "Store/Trim.cs",
        "namespace Shop.Store\n{\n    public static class Trims\n    {\n        public static string Trim(this string s) => s;\n    }\n}\n",
    );
    let got = placed(&[ORDER, REPORT, trim_extension, caller], "Web/Caller.cs", 7);
    assert!(got.iter().all(|c| !c.contains("Trims::Trim")), "{got:?}");
}

#[test]
fn an_inherited_member_that_cannot_take_the_call_is_not_it() {
    let token = (
        "Token.cs",
        "namespace J\n{\n    public class Token\n    {\n        private static string GetType(Token t) => \"\";\n    }\n\n    public class Value : Token\n    {\n        public string Name() => this.GetType().Name;\n    }\n}\n",
    );
    let got = placed(&[token], "Token.cs", 10);
    assert!(
        got.iter()
            .all(|c| !c.starts_with("Token.cs::Token::GetType")),
        "`GetType()` with no argument is object's: {got:?}"
    );
}

const GO_MOD: (&str, &str) = ("go.mod", "module example.com/depot\n\ngo 1.21\n");
const STORE: (&str, &str) = (
    "service/store/store.go",
    "package store\n\ntype OrderStore struct{}\n\nfunc (s OrderStore) All() string { return \"\" }\n\nfunc Count() int { return 0 }\n\nfunc hidden() int { return 0 }\n",
);
const OTHER_STORE: (&str, &str) = (
    "other/store/store.go",
    "package store\n\ntype OrderStore struct{}\n\nfunc (s OrderStore) All() string { return \"\" }\n",
);

#[test]
fn a_composite_literal_names_its_type_in_the_package_written() {
    let admin = (
        "web/admin.go",
        "package web\n\nimport \"example.com/depot/service/store\"\n\nfunc A() string { return store.OrderStore{}.All() }\n\nfunc B() string { return (&store.OrderStore{}).All() }\n",
    );
    for line in [5, 7] {
        let got = placed(&[GO_MOD, STORE, OTHER_STORE, admin], "web/admin.go", line);
        assert_eq!(
            got,
            ["service/store/store.go::OrderStore::All Some(InTree)"],
            "line {line}"
        );
    }
}

#[test]
fn a_dot_import_binds_the_exported_names_only() {
    let dot = (
        "web/dot.go",
        "package web\n\nimport . \"example.com/depot/service/store\"\n\nfunc Seen() int { return Count() }\n\nfunc Not() int { return hidden() }\n",
    );
    let got = placed(&[GO_MOD, STORE, dot], "web/dot.go", 5);
    assert_eq!(got, ["service/store/store.go::Count Some(InTree)"]);
    let got = placed(&[GO_MOD, STORE, dot], "web/dot.go", 7);
    assert!(
        got.iter().all(|c| !c.contains("store.go::hidden")),
        "an unexported name is not imported: {got:?}"
    );
}
