//! `completeness`: the two gap lists, read for a program.

use muundo_core::models::CompletenessState;

/// A throwaway directory that belongs to exactly this call.
fn scratch(tag: &str) -> std::path::PathBuf {
    static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-whole-{tag}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("a scratch dir");
    dir
}

fn analysed(dir: &std::path::Path, max_file_size: u64) -> muundo_core::AnalysisReport {
    muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.to_path_buf(),
        max_file_size,
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds")
}

/// A tree read whole says so, with nothing counted.
#[test]
fn a_whole_analysis_is_complete_and_counts_nothing() {
    let dir = scratch("whole");
    std::fs::write(dir.join("m.py"), "def f():\n    return 1\n").unwrap();
    let report = analysed(&dir, muundo_core::AnalyzeOptions::default().max_file_size);
    let summary = report
        .completeness
        .clone()
        .expect("every report carries one");
    assert_eq!(summary.state, CompletenessState::Complete);
    assert!(summary.skipped_files.is_empty() && summary.partial_analysis.is_empty());
    let json = serde_json::to_value(&report).unwrap();
    assert_eq!(
        json["completeness"],
        serde_json::json!({ "state": "complete" })
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A file left out is counted under the code a program branches on.
#[test]
fn a_skipped_file_is_counted_under_its_code() {
    let dir = scratch("skipped");
    std::fs::write(dir.join("small.py"), "def f():\n    return 1\n").unwrap();
    std::fs::write(dir.join("big.py"), "x = 1\n".repeat(200)).unwrap();
    let report = analysed(&dir, 100);
    let summary = report.completeness.clone().expect("a summary");
    assert_eq!(summary.state, CompletenessState::Incomplete);
    assert_eq!(
        summary.skipped_files.get("file_too_large"),
        Some(&1),
        "{summary:?}"
    );
    assert!(!report.is_complete(), "the two answers agree");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A file nested past the limit is left out under its own code; one nested
/// deep, but within it, is still read.
#[test]
fn a_file_nested_past_the_limit_is_counted_under_its_code() {
    let dir = scratch("deep");
    let nested = |levels: usize| format!("x = {}1{}\n", "(".repeat(levels), ")".repeat(levels));
    std::fs::write(dir.join("deep.py"), nested(10_001)).unwrap();
    std::fs::write(dir.join("within.py"), nested(2_000)).unwrap();
    let report = analysed(&dir, muundo_core::AnalyzeOptions::default().max_file_size);
    let summary = report.completeness.clone().expect("a summary");
    assert_eq!(
        summary.skipped_files.get("nested_too_deep"),
        Some(&1),
        "{summary:?}"
    );
    assert_eq!(summary.skipped_files.len(), 1, "{summary:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Code nested inside a Rust macro counts too: the file's own tree holds the
/// macro's arguments as one flat list, and they only nest once read as code.
#[test]
fn code_nested_inside_a_macro_past_the_limit_is_counted_under_its_code() {
    let dir = scratch("deep-macro");
    let chained = |links: usize| format!("fn f() {{\n    log!(x{});\n}}\n", "()".repeat(links));
    std::fs::write(dir.join("deep.rs"), chained(10_001)).unwrap();
    std::fs::write(dir.join("within.rs"), chained(2_000)).unwrap();
    let report = analysed(&dir, muundo_core::AnalyzeOptions::default().max_file_size);
    let summary = report.completeness.clone().expect("a summary");
    assert_eq!(
        summary.skipped_files.get("nested_too_deep"),
        Some(&1),
        "{summary:?}"
    );
    assert_eq!(summary.skipped_files.len(), 1, "{summary:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A SUMMARY THAT LIES IS REFUSED. `complete` over a skipped file is the one
/// claim a CI gate would believe without looking.
#[test]
fn a_summary_the_lists_contradict_is_refused() {
    let dir = scratch("forged");
    std::fs::write(dir.join("small.py"), "def f():\n    return 1\n").unwrap();
    std::fs::write(dir.join("big.py"), "x = 1\n".repeat(200)).unwrap();
    let mut report = analysed(&dir, 100);
    report
        .check_verifiable()
        .expect("the honest report is checkable");
    report.completeness = Some(muundo_core::models::Completeness::of(&[], &[]));
    let refused = report.check_verifiable().expect_err("the forged summary");
    assert!(refused.contains("completeness"), "{refused}");
    let _ = std::fs::remove_dir_all(&dir);
}
