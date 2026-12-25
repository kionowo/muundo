//! C# calls the way YamlDotNet, scriban and Newtonsoft.Json write them — each
//! case a call muundo missed, or misplaced, against Roslyn.
//!
//! A generic type is a type (`Func<object>` names `Func`). A delegate held by
//! a property is called like a method and proves no call left the tree. An
//! extension method runs on a `string` where `string` has no member of that
//! name, and never where it has one. A builder's base returning its type
//! parameter returns the builder. A call without `new` constructs nothing.
//! `: base(…)` reaches the base's constructor. The namespaces around a file
//! come before its `using`s. A member of the class comes before a type of the
//! same name. A `var` initialised by a literal has the literal's type.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A tree of files, analysed: `(file, line, callee, resolution)` per edge.
fn answers(files: &[(&str, &str)]) -> Vec<(String, u32, String, String)> {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir: PathBuf = std::env::temp_dir().join(format!(
        "muundo-csharp-names-{}-{}",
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
        )
    })
    .collect()
}

/// The answers on one line of one file.
fn on(found: &[(String, u32, String, String)], file: &str, line: u32) -> Vec<String> {
    let mut named: Vec<String> = found
        .iter()
        .filter(|(f, l, _, _)| f == file && *l == line)
        .map(|(_, _, c, r)| format!("{c} [{r}]"))
        .collect();
    named.sort();
    named
}

/// `contract.DefaultCreator()` invokes a `Func<object>` property, and
/// `reflectionObject.Creator!(…)` a delegate the tree declares in another
/// file: neither is a call that left the tree.
#[test]
fn a_delegate_a_member_holds_is_no_proof_of_leaving() {
    let found = answers(&[
        (
            "Constructor.cs",
            "namespace Y { public delegate object ObjectConstructor<T>(params object[] args); }\n",
        ),
        (
            "Contract.cs",
            "using System;\nnamespace Y\n{\n    public class JsonContract\n    {\n        public Func<object>? DefaultCreator { get; set; }\n        public ObjectConstructor<object>? Creator { get; }\n    }\n    public class Use\n    {\n        public object Run(JsonContract contract)\n        {\n            contract.Creator!(1);\n            return contract.DefaultCreator();\n        }\n    }\n}\n",
        ),
    ]);
    for line in [13, 14] {
        let answers = on(&found, "Contract.cs", line);
        assert!(
            answers.iter().all(|a| !a.contains("Outside")),
            "line {line}: {answers:?}"
        );
    }
}

/// `yaml.NormalizeNewLines()` on a `string` is the tree's extension;
/// `s.StartsWith("x")` is `string`'s own, though the tree declares a
/// `StartsWith` extension too.
#[test]
fn an_extension_runs_where_the_type_has_no_member_of_its_name() {
    let found = answers(&[
        (
            "StringExtensions.cs",
            "namespace Y\n{\n    public static class StringExtensions\n    {\n        public static string NormalizeNewLines(this string value) { return value; }\n        public static bool StartsWith(this string value, char c) { return true; }\n    }\n}\n",
        ),
        (
            "Use.cs",
            "namespace Y\n{\n    public class Use\n    {\n        public void Run(string yaml)\n        {\n            yaml.NormalizeNewLines();\n            yaml.StartsWith(\"x\");\n        }\n    }\n}\n",
        ),
    ]);
    assert_eq!(
        on(&found, "Use.cs", 7),
        vec!["StringExtensions.cs::StringExtensions::NormalizeNewLines [Some(InTree)]".to_string()]
    );
    let answers = on(&found, "Use.cs", 8);
    assert!(answers.iter().all(|a| !a.contains("InTree")), "{answers:?}");
}

/// `new SerializerBuilder().WithTypeConverter("x").Build()`: the base
/// `BuilderSkeleton<TBuilder>` returns `TBuilder`, which `SerializerBuilder`
/// binds to itself.
#[test]
fn a_generic_base_returns_the_builder_that_binds_it() {
    let found = answers(&[(
        "Builder.cs",
        "namespace Y\n{\n    public abstract class BuilderSkeleton<TBuilder> where TBuilder : BuilderSkeleton<TBuilder>\n    {\n        public TBuilder WithTypeConverter(string c) { return Self; }\n        protected abstract TBuilder Self { get; }\n    }\n    public sealed class SerializerBuilder : BuilderSkeleton<SerializerBuilder>\n    {\n        protected override SerializerBuilder Self { get { return this; } }\n        public string Build() { return \"\"; }\n    }\n    public class Use\n    {\n        public void Run() { var s = new SerializerBuilder().WithTypeConverter(\"x\").Build(); }\n    }\n}\n",
    )]);
    assert!(
        on(&found, "Builder.cs", 15)
            .contains(&"Builder.cs::SerializerBuilder::Build [Some(InTree)]".to_string()),
        "{:?}",
        on(&found, "Builder.cs", 15)
    );
}

/// `PlainScalar("test")` in a test two bases below `EventsHelper` is that
/// helper's method, though a class `PlainScalar` and another helper's
/// method share the name; `: base(start, end)` reaches `Token(int, int)`.
#[test]
fn a_call_without_new_is_a_method_and_base_is_the_bases_constructor() {
    let found = answers(&[
        ("PlainScalar.cs", "namespace Y.Core { public class PlainScalar { public PlainScalar(string v) {} } }\n"),
        (
            "EventsHelper.cs",
            "namespace Y.Test { public class EventsHelper { protected string PlainScalar(string t) { return t; } } }\n",
        ),
        (
            "EmitterTestsHelper.cs",
            "namespace Y.Test { public class EmitterTestsHelper : EventsHelper { } }\n",
        ),
        (
            "Other.cs",
            "namespace Y.Other { public class TokenHelper { protected string PlainScalar(string t) { return t; } } }\n",
        ),
        (
            "EmitterTests.cs",
            "namespace Y.Test { public class EmitterTests : EmitterTestsHelper { public void Run() { PlainScalar(\"test\"); } } }\n",
        ),
        (
            "Token.cs",
            "namespace Y\n{\n    public abstract class Token\n    {\n        protected Token(int start, int end) { }\n    }\n    public class StreamEnd : Token\n    {\n        public StreamEnd(int start, int end) : base(start, end) { }\n    }\n}\n",
        ),
    ]);
    assert_eq!(
        on(&found, "EmitterTests.cs", 1),
        vec!["EventsHelper.cs::EventsHelper::PlainScalar [Some(InTree)]".to_string()]
    );
    assert_eq!(
        on(&found, "Token.cs", 9),
        vec!["Token.cs::Token::Token [Some(InTree)]".to_string()]
    );
}

/// `new EmitterState()` in `Y.RepresentationModel` is that namespace's,
/// though `using Y.Core;` brings in another; `new Events.Comment()` in
/// `Y.Core` is `Y.Core.Events.Comment`.
#[test]
fn the_namespaces_around_a_file_come_before_its_usings() {
    let found = answers(&[
        ("Core/EmitterState.cs", "namespace Y.Core { public class EmitterState { } }\n"),
        ("Core/Tokens/Comment.cs", "namespace Y.Core.Tokens { public class Comment { } }\n"),
        ("Core/Events/Comment.cs", "namespace Y.Core.Events { public class Comment { } }\n"),
        (
            "Model/EmitterState.cs",
            "namespace Y.RepresentationModel { public class EmitterState { } }\n",
        ),
        (
            "Model/Document.cs",
            "using Y.Core;\nnamespace Y.RepresentationModel\n{\n    public class Document\n    {\n        public void Save() { var s = new EmitterState(); }\n    }\n}\n",
        ),
        (
            "Core/Parser.cs",
            "using Y.Core.Tokens;\nnamespace Y.Core\n{\n    public class Parser\n    {\n        public object Next() { return new Events.Comment(); }\n    }\n}\n",
        ),
    ]);
    assert!(
        on(&found, "Model/Document.cs", 6)
            .iter()
            .any(|a| a.starts_with("Model/EmitterState.cs::EmitterState")),
        "{:?}",
        on(&found, "Model/Document.cs", 6)
    );
    assert!(
        on(&found, "Core/Parser.cs", 6)
            .iter()
            .any(|a| a.starts_with("Core/Events/Comment.cs::Comment")),
        "{:?}",
        on(&found, "Core/Parser.cs", 6)
    );
}

/// `Deserializer.Deserialize(…)` where a base class declares `protected
/// IDeserializer Deserializer`: the property's type, not the class
/// `Deserializer`.
#[test]
fn a_member_comes_before_a_type_of_its_name() {
    let found = answers(&[
        (
            "Serialization.cs",
            "namespace Y.Serialization\n{\n    public interface IDeserializer { object Deserialize(string input); }\n    public class Deserializer : IDeserializer { public object Deserialize(string input) { return input; } }\n}\n",
        ),
        (
            "Tests.cs",
            "using Y.Serialization;\nnamespace Y.Test\n{\n    public class Helper { protected IDeserializer Deserializer { get; } = new Deserializer(); }\n    public class Tests : Helper\n    {\n        public void Run() { Deserializer.Deserialize(\"a\"); }\n    }\n}\n",
        ),
    ]);
    assert_eq!(
        on(&found, "Tests.cs", 7),
        vec!["Serialization.cs::IDeserializer::Deserialize [Some(InTree)]".to_string()]
    );
}

/// The declaration line a call reached, for an overload.
fn declared_at(files: &[(&str, &str)], file: &str, line: u32) -> Vec<(String, Option<u32>)> {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir: PathBuf = std::env::temp_dir().join(format!(
        "muundo-csharp-overloads-{}-{}",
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
        root: dir,
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    report
        .call_edges
        .iter()
        .filter(|e| e.file_path == file && e.line_number == line)
        .map(|e| (e.callee.clone(), e.declaration_line))
        .collect()
}

/// `visitor.Visit(this)` is the overload taking the caller's own class;
/// `: this(start, end, message, null)` the constructor taking four.
#[test]
fn this_and_an_initialiser_pick_their_overload() {
    let files = [(
        "E.cs",
        "namespace Y\n{\n    public interface IVisitor\n    {\n        void Visit(AnchorAlias e);\n        void Visit(Comment e);\n    }\n    public sealed class AnchorAlias { public void Accept(IVisitor visitor) { visitor.Visit(this); } }\n    public sealed class Comment { public void Accept(IVisitor visitor) => visitor.Visit(this); }\n    public class YamlException : System.Exception\n    {\n        public YamlException(int start, int end, string message) : this(start, end, message, null) { }\n        public YamlException(int start, int end, string message, System.Exception inner) { }\n    }\n}\n",
    )];
    assert_eq!(
        declared_at(&files, "E.cs", 8),
        vec![("E.cs::IVisitor::Visit".to_string(), Some(5))]
    );
    assert_eq!(
        declared_at(&files, "E.cs", 9),
        vec![("E.cs::IVisitor::Visit".to_string(), Some(6))]
    );
    assert_eq!(
        declared_at(&files, "E.cs", 12),
        vec![("E.cs::YamlException::YamlException".to_string(), Some(13))]
    );
}

/// `Visit(…)` in the generated half of a partial class is the override its
/// other half declares; `hash.Import(obj)` on a class implementing
/// `IScriptObject` is the extension written on the interface;
/// `this.children.Add(c)` on a field written `Helpers.OrderedDictionary<K,
/// V>` is that type's `Add`.
#[test]
fn partial_halves_interfaces_and_qualified_generics_are_read() {
    let found = answers(&[
        (
            "Syntax/ScriptVisitor.cs",
            "namespace Y.Syntax { public abstract class ScriptVisitor { public virtual object Visit(object node) { return node; } } }\n",
        ),
        (
            "Syntax/ScriptRewriter.cs",
            "namespace Y.Syntax { public abstract partial class ScriptRewriter : ScriptVisitor { public override object Visit(object node) { return node; } } }\n",
        ),
        (
            "Generated.cs",
            "namespace Y.Syntax { public abstract partial class ScriptRewriter { public object Rewrite(object node) { return Visit(node); } } }\n",
        ),
        (
            "Runtime.cs",
            "namespace Y.Runtime\n{\n    public interface IScriptObject { }\n    public class ScriptObject : IScriptObject { }\n    public static class ScriptObjectExtensions { public static void Import(this IScriptObject script, object obj) { } }\n    public class Use { public void Run(ScriptObject hash) { hash.Import(1); } }\n}\n",
        ),
        (
            "Helpers/OrderedDictionary.cs",
            "namespace Y.Helpers { public class OrderedDictionary<K, V> { public void Add(K key, V value) { } } }\n",
        ),
        (
            "Node.cs",
            "namespace Y\n{\n    public class Node\n    {\n        private readonly Helpers.OrderedDictionary<string, string> children = new Helpers.OrderedDictionary<string, string>();\n        public void Add(string k) { this.children.Add(k, k); }\n    }\n}\n",
        ),
    ]);
    assert_eq!(
        on(&found, "Generated.cs", 1),
        vec!["Syntax/ScriptRewriter.cs::ScriptRewriter::Visit [Some(InTree)]".to_string()]
    );
    assert!(
        on(&found, "Runtime.cs", 6)
            .contains(&"Runtime.cs::ScriptObjectExtensions::Import [Some(InTree)]".to_string()),
        "{:?}",
        on(&found, "Runtime.cs", 6)
    );
    assert!(
        on(&found, "Node.cs", 6).contains(
            &"Helpers/OrderedDictionary.cs::OrderedDictionary::Add [Some(InTree)]".to_string()
        ),
        "{:?}",
        on(&found, "Node.cs", 6)
    );
}
