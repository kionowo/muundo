//! An edge says WHICH RULE placed it, so a reader can weigh the answer.
//!
//! `resolution` says what became of a callee. It does not say how that was
//! decided, and the second question is what tells a reader whether to trust the
//! first: `in_tree` read off an `import` the file writes is not the same
//! evidence as `in_tree` chosen because the name happened to be unique.
//!
//! Each family's measured precision, against each language's own compiler, is
//! in `docs/MEASUREMENTS.md` — and it is not uniform. On Newtonsoft.Json the
//! written-type rule answers 3 554 times at 0.957 while the import rule answers
//! 3 691 times at 0.997. A consumer who needs certainty can now tell them
//! apart; before this field, it could not.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use muundo_core::models::{CallResolution, Placement};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-placed-by-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

#[test]
fn each_family_names_itself_on_the_edge_it_placed() {
    let dir = scratch();
    std::fs::write(
        dir.join("Inner.java"),
        "package p;\npublic class Inner {\n  public int deep() { return 1; }\n}\n",
    )
    .expect("write");
    std::fs::write(
        dir.join("Outer.java"),
        "package p;\npublic class Outer {\n  public Inner make() { return new Inner(); }\n}\n",
    )
    .expect("write");
    std::fs::write(
        dir.join("Use.java"),
        "package p;\npublic class Use {\n\
         \x20 int near() { return 1; }\n\
         \x20 int viaSelf() { return this.near(); }\n\
         \x20 int viaType(Outer o) { return o.make(); }\n\
         \x20 int viaChain(Outer o) { return o.make().deep(); }\n\
         \x20 int viaOutside(String s) { return s.length(); }\n}\n",
    )
    .expect("write");

    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    let at = |line: u32| -> Option<Placement> {
        report
            .call_edges
            .iter()
            .filter(|e| e.file_path == "Use.java" && e.line_number == line)
            .find_map(|e| e.placed_by)
    };
    assert_eq!(at(4), Some(Placement::SelfReceiver), "`this.near()`");
    assert_eq!(at(5), Some(Placement::WrittenType), "the parameter's type");
    assert_eq!(
        at(7),
        Some(Placement::NothingDeclaresIt),
        "`s.length()` — this tree declares neither half",
    );

    // AND THE CHAIN, which needs its own family: what `make()` returns.
    let chain = report
        .call_edges
        .iter()
        .find(|e| e.file_path == "Use.java" && e.line_number == 6 && e.callee.ends_with("deep"))
        .expect("the second link is extracted");
    assert_eq!(chain.placed_by, Some(Placement::ReturnType));

    // EVERY placed edge names a family, and no unplaced edge claims one.
    for edge in &report.call_edges {
        match edge.resolution {
            Some(CallResolution::Undetermined) => assert_eq!(
                edge.placed_by, None,
                "nothing placed it, so nothing may claim it: {edge:?}",
            ),
            _ => assert!(
                edge.placed_by.is_some() || edge.resolved_by.is_some(),
                "a decided edge says how: {edge:?}",
            ),
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// The wire spelling is the field's contract: a metric label, a JSON key and a
/// shell comparison all read it, so it is never reworded.
#[test]
fn the_wire_spellings_are_the_published_ones() {
    for (family, code) in [
        (Placement::CallersFile, "callers_file"),
        (Placement::LocalScope, "local_scope"),
        (Placement::Import, "import"),
        (Placement::Package, "package"),
        (Placement::SelfReceiver, "self_receiver"),
        (Placement::Inheritance, "inheritance"),
        (Placement::WrittenType, "written_type"),
        (Placement::ReturnType, "return_type"),
        (Placement::VisibleUnique, "visible_unique"),
        (Placement::UniqueName, "unique_name"),
        (Placement::BareName, "bare_name"),
        (Placement::NothingDeclaresIt, "nothing_declares_it"),
        (Placement::Argument, "argument"),
        (Placement::Parameter, "parameter"),
        (Placement::Local, "local"),
        (Placement::Linked, "linked"),
    ] {
        assert_eq!(family.code(), code);
        assert_eq!(
            serde_json::to_string(&family).expect("serialises"),
            format!("\"{code}\""),
        );
    }
}
