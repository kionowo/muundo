//! `"{0}".FormatWith(provider, arg)` — a method declared nowhere near its receiver.
//!
//! A C# extension method is `static T Method(this Receiver r, …)` in a static
//! class, so no rule that looks inside the receiver's type can find it.
//! Newtonsoft.Json calls one of them 333 times; placed on the right method, its
//! method-level reach goes 92.1 % -> 94.3 %.
//!
//! BOTH HALVES OR NOTHING. The tree says which names are extensions — the `this`
//! on a first parameter — and the receiver's TYPE says which of them a call can
//! reach. Matching the name alone sent 378 calls to the wrong declaration for 138
//! right ones, because that corpus reimplements LINQ: `ToList` and `Select` are
//! declared there and nearly every call to them reaches the framework.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-csharp-extension-{}-{}",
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
fn calls(dir: &Path) -> Vec<(String, String)> {
    muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.to_path_buf(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds")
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

/// On a string LITERAL and on a typed name, the extension is reached.
#[test]
fn an_extension_on_a_matching_receiver_is_reached() {
    let dir = scratch();
    put(
        &dir,
        "Utils.cs",
        "namespace Acme.Util\n\
         {\n\
         \x20   internal static class StringUtils\n\
         \x20   {\n\
         \x20       public static string FormatWith(this string format, object arg)\n\
         \x20       {\n\
         \x20           return format;\n\
         \x20       }\n\
         \x20   }\n\
         }\n",
    );
    put(
        &dir,
        "Use.cs",
        "namespace Acme.Util.Inner\n\
         {\n\
         \x20   internal class UseIt\n\
         \x20   {\n\
         \x20       public string OnALiteral()\n\
         \x20       {\n\
         \x20           return \"state: {0}\".FormatWith(1);\n\
         \x20       }\n\
         \x20       public string OnATypedName(string text)\n\
         \x20       {\n\
         \x20           return text.FormatWith(2);\n\
         \x20       }\n\
         \x20   }\n\
         }\n",
    );

    let found = calls(&dir);
    let landed = found
        .iter()
        .filter(|(callee, answer)| {
            callee.ends_with("StringUtils::FormatWith") && answer == "Some(InTree)"
        })
        .count();
    assert_eq!(
        landed, 2,
        "the literal and the typed name both reach it: {found:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A receiver of ANOTHER type does not reach it.
///
/// This is the half that keeps a reimplemented framework method from swallowing
/// every call of that name: the `this` parameter says which receiver it extends.
#[test]
fn an_extension_for_another_type_is_not_reached() {
    let dir = scratch();
    put(
        &dir,
        "Bridge.cs",
        "namespace Acme.Bridge\n\
         {\n\
         \x20   internal static class LinqBridge\n\
         \x20   {\n\
         \x20       public static int ToCount(this Basket source)\n\
         \x20       {\n\
         \x20           return 0;\n\
         \x20       }\n\
         \x20   }\n\
         \x20   internal class Basket\n\
         \x20   {\n\
         \x20   }\n\
         }\n",
    );
    put(
        &dir,
        "Other.cs",
        "namespace Acme.Bridge.Inner\n\
         {\n\
         \x20   internal class UseIt\n\
         \x20   {\n\
         \x20       public int OnAString(string text)\n\
         \x20       {\n\
         \x20           return text.ToCount();\n\
         \x20       }\n\
         \x20   }\n\
         }\n",
    );

    let found = calls(&dir);
    assert!(
        !reached(&found, "LinqBridge::ToCount"),
        "it extends a Basket, not a string: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}
