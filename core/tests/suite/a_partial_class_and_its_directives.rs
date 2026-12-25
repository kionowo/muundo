//! Three things C# writes that used to cost it its own structure.
//!
//! A `#if` inside a method body, a class written across two files, and `var`
//! standing in for a type the same line then constructs. Each is ordinary C#,
//! and each left calls unplaced or placed wrong.
//!
//! Measured against Roslyn on Newtonsoft.Json: the calls muundo places go from
//! 10 013 to 11 853 of 27 444, at the same precision (0.982).

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use muundo_core::models::CallResolution;

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-csharp-shape-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// The analysed report for one throwaway tree.
fn report_of(dir: &std::path::Path) -> muundo_core::models::AnalysisReport {
    muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.to_path_buf(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds")
}

/// A `#if` written inside a method body ended the class node, and every
/// declaration after it in the file was read as a free function.
#[test]
fn a_directive_inside_a_method_does_not_end_the_class() {
    let dir = scratch();
    std::fs::write(
        dir.join("Reader.cs"),
        "namespace N {\n  public class Reader {\n\
         \x20   void Early() {\n#if HAVE_IT\n      var x = 1;\n#endif\n    }\n\
         \x20   public int Read() { return 1; }\n  }\n}\n",
    )
    .expect("write");

    let report = report_of(&dir);
    let read = report
        .entities
        .iter()
        .find(|e| e.name == "Read")
        .expect("the method after the directive is extracted");
    assert_eq!(
        read.qualified_name, "Reader.cs::Reader::Read",
        "the method belongs to the class the file declares",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `partial class` is one type written in two files, and a construction lands
/// in the half that declares the constructor.
#[test]
fn a_construction_finds_the_half_that_declares_it() {
    let dir = scratch();
    std::fs::write(
        dir.join("Value.cs"),
        "namespace N {\n  public partial class Value {\n\
         \x20   public Value(int v) { }\n  }\n}\n",
    )
    .expect("write");
    std::fs::write(
        dir.join("Value.Async.cs"),
        "namespace N {\n  public partial class Value {\n\
         \x20   public int LaterAsync() { return 1; }\n  }\n}\n",
    )
    .expect("write");
    std::fs::write(
        dir.join("Use.cs"),
        "using N;\nnamespace Other {\n  public class Use {\n\
         \x20   public void Go() { var made = new Value(1); }\n  }\n}\n",
    )
    .expect("write");

    let report = report_of(&dir);
    let built = report
        .call_edges
        .iter()
        .find(|e| e.file_path == "Use.cs" && e.callee.ends_with("Value"))
        .expect("the construction is extracted");
    assert_eq!(
        built.callee, "Value.cs::Value",
        "the half with the constructor, not the other one",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `var made = new Value(1)` writes its type on the right of the `=`.
#[test]
fn var_reads_the_type_the_construction_names() {
    let dir = scratch();
    std::fs::write(
        dir.join("Writer.cs"),
        "namespace N {\n  public class Writer { public int Value(int v) { return 1; } }\n}\n",
    )
    .expect("write");
    std::fs::write(
        dir.join("Reader.cs"),
        "namespace N {\n  public class Reader { public int Value(int v) { return 2; } }\n}\n",
    )
    .expect("write");
    std::fs::write(
        dir.join("Use.cs"),
        "namespace N {\n  public class Use {\n\
         \x20   public int Go() { var made = new Reader(); return made.Value(1); }\n  }\n}\n",
    )
    .expect("write");

    let report = report_of(&dir);
    let called = report
        .call_edges
        .iter()
        .find(|e| e.file_path == "Use.cs" && e.callee.ends_with("Value"))
        .expect("the call is extracted");
    assert_eq!(
        called.callee, "Reader.cs::Reader::Value",
        "the type the construction names, not the other one",
    );
    assert_eq!(called.resolution, Some(CallResolution::InTree));
    let _ = std::fs::remove_dir_all(&dir);
}
