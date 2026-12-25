//! `Console.WriteLine(…)` is not something muundo could not decide about.
//!
//! Neither `Console` nor `WriteLine` is declared in this tree, so the call
//! left it. Answering `undetermined` made a real gap and an external call read
//! the same, and a reader asking what leaves the codebase got nothing.
//!
//! ONLY WHERE THE CALL WRITES A RECEIVER. A bare name may reach anything the
//! language makes visible without writing it down — a base class's member, a
//! `use`d package, an overload set — so an unknown bare name says only that
//! this analysis did not find it. Read as `outside` it cost fmt 76 wrong
//! answers, every one of them a bare call.
//!
//! Measured against tsc on ky: 3 643 more calls answered, precision 0.994 ->
//! 0.998. Against Roslyn on Newtonsoft.Json: 1 126 more.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use muundo_core::models::CallResolution;

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-left-tree-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

#[test]
fn a_receiver_and_a_name_this_tree_never_declares_is_outside() {
    let dir = scratch();
    std::fs::write(
        dir.join("Use.cs"),
        "namespace N {\n  public class Use {\n\
         \x20   public void Go(string text) {\n\
         \x20     System.Console.WriteLine(text);\n\
         \x20     Helper();\n\
         \x20   }\n\
         \x20 }\n}\n",
    )
    .expect("write");

    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    let said = |name: &str| -> Option<CallResolution> {
        report
            .call_edges
            .iter()
            .find(|e| e.callee.ends_with(name))
            .unwrap_or_else(|| panic!("an edge for {name}: {:?}", report.call_edges))
            .resolution
    };
    assert_eq!(
        said("WriteLine"),
        Some(CallResolution::Outside),
        "the receiver is written and this tree declares neither half",
    );
    assert_eq!(
        said("Helper"),
        Some(CallResolution::Undetermined),
        "a BARE name may be a member this analysis did not find",
    );
    let _ = std::fs::remove_dir_all(&dir);
}
