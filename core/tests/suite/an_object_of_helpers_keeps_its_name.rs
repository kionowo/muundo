//! `const Regex = { build: (s) => …, join: (…) => … }` — a module of helpers
//! written as an object instead of a class.
//!
//! The callables inside it were named after their key alone, so the entity was
//! `textWrapping.ts::build` while every call writes `Regex.build(…)`. The
//! receiver `Regex` scoped nothing of that name and 66 calls in one excalidraw
//! file reached nothing.
//!
//! The decision was already taken for nested keys — `{ tenants: { list: … } }`
//! is `tenants::list`, so two `list`s are two names. This is the same walk
//! carried one step further, to the name the whole object is bound to.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-object-helpers-{}-{}",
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

/// A call on the object reaches the property that holds the function.
#[test]
fn a_call_on_the_object_reaches_its_property() {
    let dir = scratch();
    put(
        &dir,
        "helpers.ts",
        "const Regex = {\n\
         \x20 build: (regex: string): RegExp => new RegExp(regex, 'u'),\n\
         \x20 join: (...parts: string[]): string => parts.join(''),\n\
         };\n\
         \n\
         export const go = (): RegExp => Regex.build(Regex.join('a', 'b'));\n",
    );

    let found = calls(&dir);
    assert!(
        reached(&found, "helpers.ts::Regex::build"),
        "the property is reached under the name the object is bound to: {found:?}",
    );
    assert!(
        reached(&found, "helpers.ts::Regex::join"),
        "and so is its sibling: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Two objects may hold a property of the same name, and they stay two.
#[test]
fn two_objects_holding_the_same_key_stay_apart() {
    let dir = scratch();
    put(
        &dir,
        "two.ts",
        "const Left = { run: (): number => 1 };\n\
         const Right = { run: (): number => 2 };\n\
         \n\
         export const go = (): number => Left.run() + Right.run();\n",
    );

    let found = calls(&dir);
    assert!(
        reached(&found, "two.ts::Left::run"),
        "the left one: {found:?}",
    );
    assert!(
        reached(&found, "two.ts::Right::run"),
        "the right one: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A bare call still cannot reach a property of an object.
///
/// It needs the receiver, in the source, exactly as a class member does — and
/// the name now says which object it belongs to, which is what makes the
/// difference visible in the report.
#[test]
fn a_bare_call_does_not_reach_a_property() {
    let dir = scratch();
    put(
        &dir,
        "bare.ts",
        "function build(what: string): string {\n\
         \x20 return what;\n\
         }\n\
         \n\
         const Holder = { build: (what: string): string => what };\n\
         \n\
         export function go(): string {\n\
         \x20 return build('x');\n\
         }\n",
    );

    let found = calls(&dir);
    assert!(
        reached(&found, "bare.ts::build"),
        "the bare call reaches the function declaration: {found:?}",
    );
    assert!(
        !reached(&found, "bare.ts::Holder::build"),
        "and never the property, which needs `Holder.`: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A property ASSIGNED a function is under the object too.
///
/// `Module.abort = function () {}` in a file that also declares
/// `function abort(what)`: both carried the qualified name `…::abort`, one name
/// over two declarations, so a bare `abort(…)` could choose neither. 99 calls in
/// excalidraw's bundled woff2 decoder, which is generated code and writes every
/// export that way.
#[test]
fn a_property_assigned_a_function_is_under_its_object() {
    let dir = scratch();
    put(
        &dir,
        "bindings.ts",
        "const Module: any = {};\n\
         \n\
         function abort(what: string) {\n\
         \x20 return what;\n\
         }\n\
         \n\
         Module.abort = function () {\n\
         \x20 return abort('inner');\n\
         };\n\
         \n\
         export function go() {\n\
         \x20 return abort('x');\n\
         }\n",
    );

    let found = calls(&dir);
    assert!(
        reached(&found, "bindings.ts::abort"),
        "the bare call reaches the function declaration: {found:?}",
    );
    assert!(
        found
            .iter()
            .any(|(callee, _)| callee == "bindings.ts::abort"),
        "and the two declarations no longer share one name: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}
