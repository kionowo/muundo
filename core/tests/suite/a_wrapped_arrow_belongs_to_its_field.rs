//! `private beforeUnload = withBatchedUpdates(() => { this.load(); });`
//!
//! The arrow is an ARGUMENT of a call, and the call is the field's value — so
//! nothing above the arrow is a function and the walk for the enclosing callable
//! ran out. Every call in there came back owned by `<module>`: `this.load()` could
//! not find its class, AND fan-out and the hotspot scores counted the work against
//! the file instead of against `beforeUnload`.
//!
//! It is the wrapper idiom — `throttle`, `debounce`, `withBatchedUpdates` — and
//! class-based React is built out of it. excalidraw: 87.1 % -> 87.5 %.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-wrapped-arrow-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// Analyse one file: every edge as `(caller, callee, answer)`.
fn edges(dir: &Path, name: &str, body: &str) -> Vec<(String, String, String)> {
    std::fs::write(dir.join(name), body).expect("write");
    muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.to_path_buf(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds")
    .call_edges
    .iter()
    .map(|e| {
        (
            e.caller.clone(),
            e.callee.clone(),
            format!("{:?}", e.resolution),
        )
    })
    .collect()
}

/// The call belongs to the field, and `this.m()` finds the class.
#[test]
fn a_call_inside_a_wrapped_arrow_belongs_to_the_field() {
    let dir = scratch();
    let found = edges(
        &dir,
        "a.ts",
        "declare function withBatched<T>(f: T): T;\n\
         \n\
         export class Collab {\n\
         \x20 private beforeUnload = withBatched(() => {\n\
         \x20   this.load();\n\
         \x20 });\n\
         \n\
         \x20 private load() {\n\
         \x20 }\n\
         }\n",
    );
    let reached = found
        .iter()
        .find(|(_, callee, answer)| callee.ends_with("Collab::load") && answer == "Some(InTree)");
    let (caller, ..) = reached.unwrap_or_else(|| panic!("`this.load()` is placed: {found:?}"));
    assert!(
        caller.ends_with("Collab::beforeUnload"),
        "and it is owned by the field, not by the module: {caller}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A LOCAL binding borrows nothing, because it may hold no function.
///
/// `const owned = new Set(files.map((f) => resolve(f)))` holds a Set. Filing
/// `resolve` under `owned` put a caller in the call graph that names no
/// declaration, which `self_audit` refuses — and rightly: fan-in and every score
/// keyed on the caller would count against something nobody declared.
#[test]
fn a_local_const_is_not_borrowed_as_a_caller() {
    let dir = scratch();
    let found = edges(
        &dir,
        "b.ts",
        "declare function resolve(f: string): string;\n\
         \n\
         const files: string[] = [];\n\
         const owned = new Set(files.map((f) => resolve(f)));\n\
         \n\
         export function use(): number {\n\
         \x20 return owned.size;\n\
         }\n",
    );
    assert!(
        !found.iter().any(|(caller, ..)| caller.ends_with("::owned")),
        "nothing is filed under a local that holds a Set: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// And a binding crossed by NO anonymous function borrows nothing either.
#[test]
fn a_binding_with_no_arrow_in_it_borrows_nothing() {
    let dir = scratch();
    let found = edges(
        &dir,
        "c.ts",
        "const skip = new Set([\"node_modules\"]);\n\
         \n\
         export function use(): boolean {\n\
         \x20 return skip.has(\"x\");\n\
         }\n",
    );
    assert!(
        !found.iter().any(|(caller, ..)| caller.ends_with("::skip")),
        "the construction is not filed under `skip`: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}
