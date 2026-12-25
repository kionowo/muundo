//! C# calls the way scriban writes them — each case a call muundo missed, or
//! misplaced, against the Roslyn checker.
//!
//! `new X()` of a type the tree never declares has left it. Two types under
//! one name told apart by their type parameters are told apart by the type
//! arguments a call writes, or by its receiver's written type. A `partial`
//! type's overloads are read in every half. A property of the caller's class
//! types an argument, and hides a namespace of its name. An indexed receiver
//! and an `as` say what the collection's type and the cast-from type do not.
//! A call through a value of a delegate type runs that delegate. An extension
//! is told by the receiver's type, and is reached when no member of the type
//! takes the call.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A tree of files, analysed: `(file, line, callee, resolution, declaration
/// line)` per edge.
fn answers(files: &[(&str, &str)]) -> Vec<(String, u32, String, String, Option<u32>)> {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir: PathBuf = std::env::temp_dir().join(format!(
        "muundo-csharp-twins-{}-{}",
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

/// `new ArgumentNullException(…)` is outside; `new Box<int>()` is the
/// generic `Box<T>`, `new Box()` the `Box` beside it.
#[test]
fn a_construction_names_its_type_by_its_type_arguments() {
    let found = answers(&[(
        "src/Box.cs",
        "using System;\nnamespace P {\n    class Box<T> { public Box() {} }\n    class Box : Box<object> { public Box() {} }\n    class Use {\n        void M() {\n            var a = new Box<int>();\n            var b = new Box();\n            throw new ArgumentNullException(\"x\");\n        }\n    }\n}\n",
    )]);
    assert!(
        on(&found, "src/Box.cs", 7)
            .iter()
            .any(|a| a.ends_with("@Some(3)")),
        "{:?}",
        on(&found, "src/Box.cs", 7)
    );
    assert!(
        on(&found, "src/Box.cs", 8)
            .iter()
            .any(|a| a.ends_with("@Some(4)")),
        "{:?}",
        on(&found, "src/Box.cs", 8)
    );
    assert_eq!(
        on(&found, "src/Box.cs", 9),
        vec!["ArgumentNullException [Some(Outside)] @None".to_string()]
    );
}

/// `_delegate(1)` through a field typed with a delegate the class declares
/// is that delegate.
#[test]
fn a_call_through_a_delegate_value_is_the_delegate() {
    let found = answers(&[(
        "src/F.cs",
        "namespace P {\n    class F {\n        private delegate bool Inner(int a);\n        private readonly Inner _delegate;\n        bool Run() {\n            return _delegate(1);\n        }\n    }\n}\n",
    )]);
    assert_eq!(
        on(&found, "src/F.cs", 6),
        vec!["src/F.cs::F::Inner [Some(InTree)] @None".to_string()]
    );
}

/// `o.TryGetValue("k")` on an `IStore` whose own `TryGetValue` takes three
/// is the extension on `IStore`; `o.Set("k")` is the `IStore` overload of
/// two extensions; `Text.ToString()` with a `Text` property is no call into
/// `System.Text`; `var f = o as IStore` types `f`.
#[test]
fn an_extension_a_property_and_a_cast_are_read_as_the_compiler_does() {
    let found = answers(&[
        (
            "src/Store.cs",
            "namespace P {\n    public interface IStore { bool TryGetValue(int a, int b, string k); }\n    public class Store : IStore { public bool TryGetValue(int a, int b, string k) => true; }\n    public static class StoreExtensions {\n        public static bool TryGetValue(this IStore s, string k) => true;\n        public static void Set(this Store s, string k) {}\n        public static void Set(this IStore s, string k) {}\n    }\n}\n",
        ),
        (
            "src/Use.cs",
            "using System.Text;\nnamespace P {\n    class Slice { public override string ToString() => \"\"; }\n    class Use {\n        private IStore _store;\n        public Slice Text { get; }\n        string M(object o) {\n            _store.TryGetValue(\"k\");\n            _store.Set(\"k\");\n            var f = o as IStore;\n            f.Set(\"k\");\n            return Text.ToString();\n        }\n    }\n}\n",
        ),
    ]);
    assert_eq!(
        on(&found, "src/Use.cs", 8),
        vec!["src/Store.cs::StoreExtensions::TryGetValue [Some(InTree)] @Some(5)".to_string()]
    );
    assert_eq!(
        on(&found, "src/Use.cs", 9),
        vec!["src/Store.cs::StoreExtensions::Set [Some(InTree)] @Some(7)".to_string()]
    );
    assert!(
        on(&found, "src/Use.cs", 11)
            .iter()
            .all(|a| !a.contains("Outside")),
        "{:?}",
        on(&found, "src/Use.cs", 11)
    );
    assert!(
        on(&found, "src/Use.cs", 12)
            .iter()
            .all(|a| !a.contains("Outside")),
        "{:?}",
        on(&found, "src/Use.cs", 12)
    );
}

/// `printer.Write(Function)` where the caller's class declares `Node
/// Function`: the `Write(Node)` overload. `visitor.Visit(this)` on a
/// `Visitor<T>` is the generic twin's `Visit`, declared in another half of
/// the partial type.
#[test]
fn a_property_and_a_twin_receiver_name_the_overload() {
    let found = answers(&[
        (
            "src/Printer.cs",
            "namespace P {\n    public class Node {}\n    public class Printer {\n        public Printer Write(Node node) => this;\n        public Printer Write(string text) => this;\n    }\n}\n",
        ),
        (
            "src/Visitor.cs",
            "namespace P {\n    public abstract partial class Visitor {\n        public virtual void Visit(Node node) {}\n    }\n    public abstract partial class Visitor<T> {\n        public virtual T Visit(Node node) => default;\n    }\n}\n",
        ),
        (
            "src/Visitor.Generated.cs",
            "namespace P {\n    public abstract partial class Visitor {\n        public virtual void Visit(Leaf node) {}\n    }\n    public abstract partial class Visitor<T> {\n        public virtual T Visit(Leaf node) => default;\n    }\n}\n",
        ),
        (
            "src/Leaf.cs",
            "namespace P {\n    public class Leaf : Node {\n        public Node Function { get; }\n        void Print(Printer printer) {\n            printer.Write(Function);\n        }\n        public T Accept<T>(Visitor<T> visitor) => visitor.Visit(this);\n    }\n}\n",
        ),
    ]);
    assert!(
        on(&found, "src/Leaf.cs", 5)
            .iter()
            .any(|a| a.ends_with("@Some(4)")),
        "{:?}",
        on(&found, "src/Leaf.cs", 5)
    );
    assert!(
        on(&found, "src/Leaf.cs", 7).iter().any(|a| a
            .starts_with("src/Visitor.Generated.cs::Visitor::Visit")
            && a.ends_with("@Some(6)")),
        "{:?}",
        on(&found, "src/Leaf.cs", 7)
    );
}
