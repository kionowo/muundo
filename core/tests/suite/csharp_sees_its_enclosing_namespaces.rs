//! C# finds a type through the namespaces that ENCLOSE the caller's own.
//!
//! A file whose namespace is `Acme.Json.Tests.Serialization` sees
//! `Acme.Json.JsonConvert` with no `using` at all, because `Acme.Json` is an
//! ancestor of its own namespace. Newtonsoft.Json's tests are written that way
//! throughout: the file holding 1 246 calls into `JsonConvert.cs` imports
//! `Newtonsoft.Json.Linq`, `.Converters`, `.Serialization` and `.Utilities` — and
//! never `Newtonsoft.Json` itself. It does not have to. Coverage against Roslyn:
//! 71.9 % -> 85.5 %.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-csharp-namespaces-{}-{}",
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

/// Every callee muundo named, with the answer it carries.
fn answers(dir: &Path) -> Vec<(String, String)> {
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.to_path_buf(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    report
        .call_edges
        .iter()
        .map(|e| (e.callee.clone(), format!("{:?}", e.resolution)))
        .collect()
}

/// Was this target reached in the tree?
fn reached(found: &[(String, String)], wanted: &str) -> bool {
    found
        .iter()
        .any(|(callee, answer)| callee.ends_with(wanted) && answer == "Some(InTree)")
}

/// An ancestor namespace is visible without a `using`.
#[test]
fn a_type_of_an_ancestor_namespace_needs_no_using() {
    let dir = scratch();
    put(
        &dir,
        "lib/Convert.cs",
        "namespace Acme.Json\n\
         {\n\
         \x20   public class JsonConvert\n\
         \x20   {\n\
         \x20       public static string Serialize(object value)\n\
         \x20       {\n\
         \x20           return \"x\";\n\
         \x20       }\n\
         \x20   }\n\
         }\n",
    );
    // NO `using Acme.Json;` — and none is needed, because the caller's own
    // namespace is a child of it.
    put(
        &dir,
        "tests/Use.cs",
        "using System;\n\
         \n\
         namespace Acme.Json.Tests.Serialization\n\
         {\n\
         \x20   public class UseIt\n\
         \x20   {\n\
         \x20       public string Go()\n\
         \x20       {\n\
         \x20           return JsonConvert.Serialize(this);\n\
         \x20       }\n\
         \x20   }\n\
         }\n",
    );

    let found = answers(&dir);
    assert!(
        reached(&found, "JsonConvert::Serialize"),
        "an ancestor namespace is in scope: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A namespace that is NOT an ancestor still needs one.
///
/// The walk goes outward from the caller's own namespace and nowhere else. A
/// sibling is not an ancestor, and reading it as one would answer from a
/// namespace the compiler never looks in.
#[test]
fn a_sibling_namespace_is_not_in_scope() {
    let dir = scratch();
    put(
        &dir,
        "lib/Other.cs",
        "namespace Acme.Elsewhere\n\
         {\n\
         \x20   public class Helper\n\
         \x20   {\n\
         \x20       public static string Work()\n\
         \x20       {\n\
         \x20           return \"x\";\n\
         \x20       }\n\
         \x20   }\n\
         }\n",
    );
    put(
        &dir,
        "tests/Use.cs",
        "namespace Acme.Json.Tests\n\
         {\n\
         \x20   public class UseIt\n\
         \x20   {\n\
         \x20       public string Go()\n\
         \x20       {\n\
         \x20           return Helper.Work();\n\
         \x20       }\n\
         \x20   }\n\
         }\n",
    );

    let found = answers(&dir);
    assert!(
        !reached(&found, "Helper::Work"),
        "a sibling namespace is not walked: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A PARTIAL class puts one member name in two files, and the count the call
/// passes says which half it reaches.
///
/// Two files declaring `Thing::Read` are two different qualified names under one
/// scope, so asking for a single candidate refused between them. Newtonsoft.Json
/// splits its readers and writers into a synchronous and an async half that way.
#[test]
fn a_partial_class_is_disambiguated_by_what_the_call_passes() {
    let dir = scratch();
    put(
        &dir,
        "lib/Thing.cs",
        "namespace Acme.Lib\n\
         {\n\
         \x20   public partial class Thing\n\
         \x20   {\n\
         \x20       public int Read(string one)\n\
         \x20       {\n\
         \x20           return 1;\n\
         \x20       }\n\
         \x20   }\n\
         }\n",
    );
    put(
        &dir,
        "lib/Thing.Async.cs",
        "namespace Acme.Lib\n\
         {\n\
         \x20   public partial class Thing\n\
         \x20   {\n\
         \x20       public int Read(string one, string two)\n\
         \x20       {\n\
         \x20           return 2;\n\
         \x20       }\n\
         \x20   }\n\
         }\n",
    );
    put(
        &dir,
        "lib/Use.cs",
        "namespace Acme.Lib\n\
         {\n\
         \x20   public class UseIt\n\
         \x20   {\n\
         \x20       public int Go(Thing t)\n\
         \x20       {\n\
         \x20           return t.Read(\"a\", \"b\");\n\
         \x20       }\n\
         \x20   }\n\
         }\n",
    );

    let found = answers(&dir);
    assert!(
        reached(&found, "Thing.Async.cs::Thing::Read"),
        "two arguments name the half that takes two: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}
