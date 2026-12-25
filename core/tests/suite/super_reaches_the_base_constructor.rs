//! `super(…)` reaches the BASE class's constructor.
//!
//! It is a bare call named `super`, and nothing declares `super`: every rule for
//! a bare name looked for one and found nothing, so a constructor delegation
//! carried no answer at all. `super.method()` was already handled — the receiver
//! names this tree — but `super(…)` names no member, only the base.
//!
//! The constructor's spelling is per language, which is why it is a table and not
//! a name: TypeScript writes `constructor`, Python `__init__`, and the JVM, C# and
//! C++ repeat the type's own name.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch(tag: &str) -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-super-ctor-{tag}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// Analyse one file and return every callee with its answer.
fn calls(dir: &Path, name: &str, body: &str) -> Vec<(String, String)> {
    std::fs::write(dir.join(name), body).expect("write");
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

/// TypeScript spells it `constructor`.
#[test]
fn typescript_super_reaches_the_base_constructor() {
    let dir = scratch("ts");
    let found = calls(
        &dir,
        "a.ts",
        "export class Base {\n\
         \x20 constructor(mode: number) {\n\
         \x20 }\n\
         }\n\
         \n\
         export class Child extends Base {\n\
         \x20 constructor() {\n\
         \x20   super(2);\n\
         \x20 }\n\
         }\n",
    );
    assert!(
        reached(&found, "Base::constructor"),
        "super(2) reaches the base: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Java repeats the type's own name.
#[test]
fn java_super_reaches_the_base_constructor() {
    let dir = scratch("java");
    let found = calls(
        &dir,
        "Child.java",
        "class Base {\n\
         \x20   Base(int mode) {\n\
         \x20   }\n\
         }\n\
         \n\
         class Child extends Base {\n\
         \x20   Child() {\n\
         \x20       super(2);\n\
         \x20   }\n\
         }\n",
    );
    assert!(
        reached(&found, "Base::Base"),
        "super(2) reaches the base: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A class with no base claims nothing.
///
/// `super` outside a hierarchy is not a call this analysis can place, and naming
/// something would be inventing a target.
#[test]
fn a_class_with_no_base_claims_nothing() {
    let dir = scratch("nobase");
    let found = calls(
        &dir,
        "b.ts",
        "export class Alone {\n\
         \x20 build(): number {\n\
         \x20   return 1;\n\
         \x20 }\n\
         }\n\
         \n\
         export class Other {\n\
         \x20 constructor() {\n\
         \x20   build();\n\
         \x20 }\n\
         }\n",
    );
    assert!(
        !found.iter().any(|(callee, _)| callee.ends_with("::super")),
        "nothing is named `super`: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}
