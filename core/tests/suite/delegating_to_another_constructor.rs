//! `this(…)` and `super(…)` are calls, in the three languages that write them.
//!
//! javac names the constructor they reach; muundo emitted nothing. That is 65
//! of gson's 23 291 call sites, and every `super(message)` an exception class
//! writes — the edge that says which base a type is built on top of.
//!
//! A constructor is named after its class, so the callee is spelled
//! `this.<Class>` or `super.<Base>` and the receiver rules already in the
//! resolver reach it: `this` is the caller's own type, `super` is what the
//! file's `extends` clause names.
//!
//! Kotlin needed one thing more: it writes `constructor(…)` with no name, so
//! the constructor was not a declaration at all and the call inside it was
//! attributed to the file. Its SECONDARY constructors are declarations now.
//! The PRIMARY one is not — it is the class's own header, so an entity for it
//! would be a second declaration sharing the class's first line, and its
//! parameters are already reported as the class's fields.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use muundo_core::models::CallResolution;

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-ctor-chain-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

#[test]
fn java_csharp_and_kotlin_all_reach_the_constructor_they_delegate_to() {
    let dir = scratch();
    std::fs::write(
        dir.join("A.java"),
        "class Base { Base(String s) {} }\n\
         public class Sub extends Base {\n\
         \x20   Sub() { this(\"x\"); }\n\
         \x20   Sub(String s) { super(s); }\n\
         }\n",
    )
    .expect("write");
    std::fs::write(
        dir.join("b.cs"),
        "namespace N;\npublic class Base2 { public Base2(string s) {} }\n\
         public class Sub2 : Base2 {\n\
         \x20   public Sub2() : this(\"x\") {}\n\
         \x20   public Sub2(string s) : base(s) {}\n\
         }\n",
    )
    .expect("write");
    std::fs::write(
        dir.join("C.kt"),
        "package p\n\nopen class Base3 {\n    constructor(s: String)\n}\n\n\
         class Sub3 : Base3 {\n\
         \x20   constructor() : this(\"x\")\n\
         \x20   constructor(s: String) : super(s)\n\
         }\n",
    )
    .expect("write");

    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");

    for (file, own, base) in [
        ("A.java", "A.java::Sub::Sub", "A.java::Base::Base"),
        ("b.cs", "b.cs::Sub2::Sub2", "b.cs::Base2::Base2"),
        ("C.kt", "C.kt::Sub3::Sub3", "C.kt::Base3::Base3"),
    ] {
        let here: Vec<&str> = report
            .call_edges
            .iter()
            .filter(|e| e.file_path == file && e.resolution == Some(CallResolution::InTree))
            .map(|e| e.callee.as_str())
            .collect();
        assert!(
            here.contains(&own),
            "{file}: `this(…)` must reach this class's other constructor: {here:?}"
        );
        assert!(
            here.contains(&base),
            "{file}: `super(…)` must reach the base class's constructor: {here:?}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A Kotlin PRIMARY constructor stays part of its class, and nothing else.
#[test]
fn a_kotlin_primary_constructor_is_not_a_second_declaration() {
    let dir = scratch();
    std::fs::write(
        dir.join("D.kt"),
        "package p\n\nclass Crc32(private val table: IntArray) {\n    fun reset() {}\n}\n",
    )
    .expect("write");

    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");

    let named: Vec<&str> = report
        .entities
        .iter()
        .map(|e| e.qualified_name.as_str())
        .collect();
    assert!(named.contains(&"D.kt::Crc32"), "the class: {named:?}");
    assert!(
        !named.contains(&"D.kt::Crc32::Crc32"),
        "the class header is not a second declaration on the same line: {named:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
