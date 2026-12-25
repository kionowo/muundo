//! What a Java import binds, and which `this` a qualified one names.
//!
//! Both were found by measuring gson against javac's own resolver — the first
//! Java call-edge measurement there has ever been here.
//!
//! * An import may name a NESTED type, and the file is named after the
//!   outermost one. `import p.Outer.Inner;` had to find `p/Outer.java`;
//!   asking for `p/Outer/Inner` found nothing, and every use of the class
//!   arrived `outside` through an import pointing squarely at this tree.
//! * `Outer.this.m()` names the ENCLOSING instance, which is the whole reason
//!   anybody writes it: the inner class overrides `m`, and `this.m()` would
//!   be that override. muundo resolved it to the override — the call that
//!   does not happen.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use muundo_core::models::CallResolution;

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-java-imports-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// Every call edge of a tree written from `(path, source)` pairs.
fn edges_of(files: &[(&str, &str)]) -> (PathBuf, Vec<muundo_core::models::CallEdge>) {
    let dir = scratch();
    for (path, source) in files {
        let at = dir.join(path);
        std::fs::create_dir_all(at.parent().expect("a parent")).expect("mkdir");
        std::fs::write(at, source).expect("write");
    }
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    (dir, report.call_edges)
}

#[test]
fn an_import_of_a_nested_type_finds_the_file_of_the_outer_one() {
    let (dir, edges) = edges_of(&[
        (
            "p/Outer.java",
            "package p;\n\npublic class Outer {\n\
             \x20   public abstract static class Inner {\n\
             \x20       Inner(String s) {}\n\
             \x20   }\n}\n",
        ),
        (
            "p/Use.java",
            "package p;\n\nimport p.Outer.Inner;\n\n\
             public class Use {\n    Inner make() { return new Inner(\"x\") {}; }\n}\n",
        ),
    ]);

    let built = edges
        .iter()
        .find(|e| e.file_path == "p/Use.java")
        .unwrap_or_else(|| panic!("no edge in Use.java: {edges:?}"));
    assert_eq!(
        built.resolution,
        Some(CallResolution::InTree),
        "the nested type is in this tree: {} {:?}",
        built.callee,
        built.resolution
    );
    assert!(
        built.callee.ends_with("Outer::Inner"),
        "the import must name the class, not its constructor: {}",
        built.callee
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn outer_this_names_the_enclosing_type_and_not_the_override() {
    let (dir, edges) = edges_of(&[(
        "T.java",
        "public abstract class T {\n\
         \x20   public abstract void write(int x);\n\n\
         \x20   private final class Wrapper extends T {\n\
         \x20       @Override\n\
         \x20       public void write(int x) {\n\
         \x20           T.this.write(x);\n\
         \x20       }\n\
         \x20   }\n}\n",
    )]);

    let call = edges
        .iter()
        .find(|e| e.line_number == 7)
        .unwrap_or_else(|| panic!("no call on line 7: {edges:?}"));
    assert_eq!(
        call.callee, "T.java::T::write",
        "`T.this.write` must reach T's own method, not the override that wraps it"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
