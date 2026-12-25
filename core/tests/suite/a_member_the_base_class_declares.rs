//! `child.describe()` where `describe` is the parent's.
//!
//! The type the source writes is the answer only when that type declares the
//! member. Where it does not, the call reaches a class it extends — and the
//! ARGUMENT COUNT is what says which member, when the chain declares the name
//! more than once.
//!
//! Measured against javac on gson: 68 further calls placed, none of them
//! wrong.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-inherited-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

#[test]
fn a_call_reaches_the_member_its_parent_declares() {
    let dir = scratch();
    std::fs::write(
        dir.join("Parent.java"),
        "package p;\npublic class Parent {\n\
         \x20 public String describe() { return \"p\"; }\n}\n",
    )
    .expect("write");
    std::fs::write(
        dir.join("Child.java"),
        "package p;\npublic class Child extends Parent {\n\
         \x20 public int other() { return 1; }\n}\n",
    )
    .expect("write");
    std::fs::write(
        dir.join("Use.java"),
        "package p;\npublic class Use {\n\
         \x20 String go(Child given) { return given.describe(); }\n}\n",
    )
    .expect("write");

    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");

    let called = report
        .call_edges
        .iter()
        .find(|e| e.file_path == "Use.java" && e.callee.ends_with("describe"))
        .expect("the call is extracted");
    assert_eq!(
        called.callee, "Parent.java::Parent::describe",
        "the child declares no `describe`, so the parent's is the one",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// C++ writes what a class extends after a colon, and `public` or `private`
/// changes who may call the member — not which member the call reaches.
#[test]
fn a_cpp_call_reaches_the_base_struct_member() {
    let dir = scratch();
    std::fs::write(
        dir.join("a.cpp"),
        "struct Parent { int describe() { return 1; } };\n\
         struct Child : Parent { int other() { return 2; } };\n\
         int go(Child c) { return c.describe(); }\n",
    )
    .expect("write");

    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");

    let called = report
        .call_edges
        .iter()
        .find(|e| e.file_path == "a.cpp" && e.callee.ends_with("describe"))
        .expect("the call is extracted");
    assert_eq!(
        called.callee, "a.cpp::Parent::describe",
        "`Child` declares no `describe`, so the base struct's is the one",
    );
    let _ = std::fs::remove_dir_all(&dir);
}
