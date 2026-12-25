//! What Newtonsoft.Json taught the C# reader, each a false edge until it was
//! written down.
//!
//! `params T[] x` is one variadic parameter, not a type and a name. The
//! `this` receiver of an extension method is never passed. A call that
//! writes type arguments reaches a generic declaration. An explicit
//! interface implementation is reached through the interface alone. An
//! array argument is an array. An enum member passed as an argument has the
//! enum's type. A class whose only member of the name cannot take the call
//! is not the answer: the base class's member that can is.

use muundo_core::models::CallResolution;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-newtonsoft-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// The one edge at a line whose callee ends with the leaf: `(callee,
/// resolution, declaration line)`.
fn edge(
    report: &muundo_core::models::AnalysisReport,
    file: &str,
    line: u32,
    leaf: &str,
) -> Option<(String, Option<CallResolution>, Option<u32>)> {
    report
        .call_edges
        .iter()
        .filter(|e| e.file_path == file && e.line_number == line)
        .find(|e| e.callee.ends_with(leaf))
        .map(|e| (e.callee.clone(), e.resolution, e.declaration_line))
}

const SOURCE: &str = "namespace N\n\
{\n\
    public enum Formatting { None = 0, Indented = 1 }\n\
    public abstract class JsonConverter { }\n\
    public class IsoDateTimeConverter : JsonConverter { }\n\
    public class PersonConverter : JsonConverter { }\n\
    public static class JsonConvert\n\
    {\n\
        public static string SerializeObject(object? value, params JsonConverter[] converters) { return \"\"; }\n\
        public static string SerializeObject(object? value, Formatting formatting, params JsonConverter[] converters) { return \"\"; }\n\
        public static object? DeserializeObject(string value, params JsonConverter[] converters) { return null; }\n\
        public static T? DeserializeObject<T>(string value, params JsonConverter[] converters) { return default; }\n\
        public static string ToString(double value) { return \"\"; }\n\
        public static string ToString(decimal value) { return \"\"; }\n\
    }\n\
    public abstract class QueryExpression\n\
    {\n\
        public bool IsMatch(JToken root, JToken t) { return IsMatch(root, t, null); }\n\
        public abstract bool IsMatch(JToken root, JToken t, JsonSelectSettings? settings);\n\
    }\n\
    public class CompositeExpression : QueryExpression\n\
    {\n\
        public CompositeExpression(int op) { }\n\
        public override bool IsMatch(JToken root, JToken t, JsonSelectSettings? settings) { return true; }\n\
    }\n\
    public static class StringUtils\n\
    {\n\
        public static string FormatWith(this string format, IFormatProvider provider, object? arg0) { return format; }\n\
        public static string FormatWith(this string format, IFormatProvider provider, object? arg0, object? arg1) { return format; }\n\
        public static string Trim(this string s, int start, int length) { return s; }\n\
    }\n\
    public class JContainer : ICollection<JToken>\n\
    {\n\
        public virtual void Add(object? content) { }\n\
        void ICollection<JToken>.Add(JToken item) { }\n\
    }\n\
    public class BsonWriter\n\
    {\n\
        public void WriteValue(byte value) { }\n\
        public void WriteValue(byte[] value) { }\n\
    }\n\
    public class Tests\n\
    {\n\
        public void Go(JToken o1, string date, string json, JContainer c, BsonWriter writer, byte[] data, object ds)\n\
        {\n\
            CompositeExpression compositeExpression = new CompositeExpression(1);\n\
            compositeExpression.IsMatch(o1, o1);\n\
            string m = \"line {0}, position {1}\".FormatWith(CultureInfo.InvariantCulture, 1, 2);\n\
            string t = date.Trim('\"');\n\
            var people = JsonConvert.DeserializeObject<List<IPerson>>(json, new PersonConverter());\n\
            c.Add(null);\n\
            writer.WriteValue(data);\n\
            string json1 = JsonConvert.SerializeObject(ds, Formatting.Indented, new IsoDateTimeConverter());\n\
            string json2 = JsonConvert.SerializeObject(ds, new IsoDateTimeConverter());\n\
            string s = JsonConvert.ToString(1.1m);\n\
        }\n\
    }\n\
}\n";

#[test]
fn csharp_overloads_extensions_and_explicit_implementations_resolve_as_the_source_writes() {
    let dir = scratch();
    std::fs::write(dir.join("N.cs"), SOURCE).unwrap();
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    let one = |line: u32, leaf: &str| edge(&report, "N.cs", line, leaf).expect(leaf);
    let in_tree = Some(CallResolution::InTree);

    // The class's only `IsMatch` takes three: the base's two-parameter one.
    assert_eq!(
        one(47, "IsMatch"),
        ("N.cs::QueryExpression::IsMatch".into(), in_tree, Some(18))
    );
    // The `this` receiver is not an argument: three arguments name the
    // overload with `arg0` and `arg1`.
    assert_eq!(one(48, "FormatWith").2, Some(29));
    // An extension that cannot take the call is not claimed.
    assert_ne!(one(49, "Trim").1, in_tree);
    // Type arguments written reach the generic declaration.
    assert_eq!(one(50, "DeserializeObject").2, Some(12));
    // The explicit `ICollection<JToken>.Add` is not what `c.Add` calls.
    assert_eq!(one(51, "Add").2, Some(34));
    // A `byte[]` is not a `byte`.
    assert_eq!(one(52, "WriteValue").2, Some(40));
    // `params JsonConverter[]` is one parameter; `Formatting.Indented` is a
    // `Formatting`; the fixed-arity overloads come first.
    assert_eq!(one(53, "SerializeObject").2, Some(10));
    assert_eq!(one(54, "SerializeObject").2, Some(9));
    // `1.1m` is a decimal.
    assert_eq!(one(55, "ToString").2, Some(14));
}

/// `writer.WriteValue((uint)value)` where `JsonWriter` declares
/// `WriteValue(uint)`, `WriteValue(uint?)` and `WriteValue(object?)`: all
/// three take a `uint`, and C# names the first — an identity conversion is
/// better than a nullable one. A `uint?` argument names the `uint?` overload.
#[test]
fn a_value_type_names_its_own_overload_before_its_nullable_one() {
    let source = "namespace N\n\
{\n\
    public class JsonWriter\n\
    {\n\
        public virtual void WriteValue(uint value) { }\n\
        public virtual void WriteValue(uint? value) { }\n\
        public virtual void WriteValue(object? value) { }\n\
        public virtual void WriteValue(string? value) { }\n\
    }\n\
    public class Tests\n\
    {\n\
        public void Go(JsonWriter writer, object value, uint? maybe)\n\
        {\n\
            writer.WriteValue((uint)value);\n\
            writer.WriteValue(maybe);\n\
            writer.WriteValue(\"test\");\n\
        }\n\
    }\n\
}\n";
    let dir = scratch();
    std::fs::write(dir.join("W.cs"), source).unwrap();
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    let _ = std::fs::remove_dir_all(&dir);
    let exact = edge(&report, "W.cs", 14, "WriteValue").expect("line 14");
    assert_eq!(exact.2, Some(5), "uint, not uint?: {exact:?}");
    let nullable = edge(&report, "W.cs", 15, "WriteValue").expect("line 15");
    assert_eq!(nullable.2, Some(6), "uint? for a uint?: {nullable:?}");
    let text = edge(&report, "W.cs", 16, "WriteValue").expect("line 16");
    assert_eq!(text.2, Some(8), "string over object: {text:?}");
}

/// A `uint` where only `WriteValue(long)` and `WriteValue(object)` exist:
/// C# converts it to `long` implicitly, and that is the overload.
#[test]
fn a_uint_widens_to_long_before_object() {
    let source = "namespace N\n\
{\n\
    public class W\n\
    {\n\
        public void Put(long value) { }\n\
        public void Put(object? value) { }\n\
        public void Go(object v) { Put((uint)v); }\n\
        public void Big(long value) { }\n\
        public void Big(ulong value) { }\n\
        public void Lit() { Big(9UL); }\n\
    }\n\
}\n";
    let dir = scratch();
    std::fs::write(dir.join("W.cs"), source).unwrap();
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    let _ = std::fs::remove_dir_all(&dir);
    let widened = edge(&report, "W.cs", 7, "Put").expect("line 7");
    assert_eq!(widened.2, Some(5), "long, not object: {widened:?}");
    let unsigned = edge(&report, "W.cs", 10, "Big").expect("line 10");
    assert_eq!(unsigned.2, Some(9), "9UL is a ulong: {unsigned:?}");
}

/// `JsonConvert.DeserializeObject(json)` writes no type argument, and C#
/// infers type arguments from the arguments alone: `DeserializeObject<T>(string)`,
/// whose `T` only the return mentions, is not a candidate, and the
/// non-generic `DeserializeObject(string)` is the overload.
#[test]
fn a_call_without_type_arguments_does_not_reach_an_uninferable_generic() {
    let source = "namespace N\n\
{\n\
    public class JsonConverter { }\n\
    public class JsonSerializerSettings { }\n\
    public class JObject { }\n\
    public static class JsonConvert\n\
    {\n\
        public static object? DeserializeObject(string value) { return null; }\n\
        public static object? DeserializeObject(string value, JsonSerializerSettings settings) { return null; }\n\
        public static T? DeserializeObject<T>(string value) { return default; }\n\
        public static T? DeserializeObject<T>(string value, params JsonConverter[] converters) { return default; }\n\
        public static T? DeserializeObject<T>(string value, JsonSerializerSettings? settings) { return default; }\n\
        public static T Pair<T>(T value) { return value; }\n\
        public static int Pair(int a, int b) { return a; }\n\
    }\n\
    public class Tests\n\
    {\n\
        public void Go(string json, JsonSerializerSettings s)\n\
        {\n\
            var a = JsonConvert.DeserializeObject<JObject>(json);\n\
            object b = JsonConvert.DeserializeObject(string.Empty);\n\
            object c = JsonConvert.DeserializeObject(json);\n\
            object d = JsonConvert.DeserializeObject(json, s);\n\
            var w = JsonConvert.Pair(json);\n\
        }\n\
    }\n\
}\n\
";
    let dir = scratch();
    std::fs::write(dir.join("J.cs"), source).unwrap();
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    let _ = std::fs::remove_dir_all(&dir);
    let line = |n: u32| edge(&report, "J.cs", n, "DeserializeObject").map(|e| e.2);
    assert_eq!(
        line(20),
        Some(Some(10)),
        "explicit type argument: the generic one"
    );
    assert_eq!(
        line(21),
        Some(Some(8)),
        "no type argument: the non-generic one"
    );
    assert_eq!(line(22), Some(Some(8)));
    assert_eq!(line(23), Some(Some(9)));
}

/// `Assert.AreEqual(…)` with xUnit's `Assert`: nothing of the tree is named
/// `Assert`, so the type is a library's and so is the member, though the tree
/// declares an `AreEqual` of its own. A property named like a type —
/// `Store` — may be the receiver, and leaves the call open.
#[test]
fn a_type_the_tree_never_declares_owns_the_member_whatever_its_name() {
    let source = "using Xunit;\n\
namespace N\n\
{\n\
    public static class Check { public static void AreEqual(int a, int b) { } }\n\
    public class Shelf { public void Add(int x) { } }\n\
    public class T\n\
    {\n\
        public Shelf Store { get; } = new Shelf();\n\
        public void Go() {\n\
            Assert.AreEqual(1, 1);\n\
            Store.Add(1);\n\
        }\n\
    }\n\
}\n";
    let dir = scratch();
    std::fs::write(dir.join("T.cs"), source).unwrap();
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    let _ = std::fs::remove_dir_all(&dir);
    let assert = edge(&report, "T.cs", 10, "AreEqual").expect("line 10");
    assert_eq!(assert.1, Some(CallResolution::Outside), "{assert:?}");
    let store = edge(&report, "T.cs", 11, "Add").expect("line 11");
    assert_ne!(store.1, Some(CallResolution::Outside), "{store:?}");
}
