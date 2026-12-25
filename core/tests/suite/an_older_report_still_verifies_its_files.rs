//! A report written by an older muundo still says which code it was taken of.
//!
//! Reports travel in evidence bundles that outlive the build that wrote them.
//! `verify` reads its own schema and every older one: each file is hashed as
//! before, and the replay, which a newer schema would make differ whatever the
//! code, is not attempted and says why. A newer schema is refused.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use muundo_core::verify::{verify, VerifyLimits};
use muundo_core::{AnalysisReport, AnalyzeOptions, CancellationToken};

/// A counter so that no two calls share a directory.
static NEXT: AtomicU32 = AtomicU32::new(0);

/// A fresh directory holding one Python file.
fn tree(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "muundo-older-schema-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("a directory");
    std::fs::write(
        root.join("m.py"),
        "def f():\n    return g()\n\n\ndef g():\n    return 1\n",
    )
    .expect("a file");
    root.canonicalize().expect("canonical")
}

/// The report of `root`, as if written in schema `version`, its id taken again
/// the way that build would have taken it.
fn written_in(root: &Path, version: &str) -> AnalysisReport {
    let options = AnalyzeOptions {
        root: root.to_path_buf(),
        ..AnalyzeOptions::default()
    };
    let mut report = muundo_core::analyze(&options).expect("analysed");
    report.version = version.to_string();
    report.snapshot_id = Some(muundo_core::snapshot::snapshot_id(&report));
    report
}

/// Verify `report` against `root`.
fn verified(
    report: &AnalysisReport,
    root: &Path,
) -> Result<muundo_core::verify::Verdict, muundo_core::verify::VerifyRefusal> {
    verify(
        report,
        root,
        None,
        VerifyLimits::default(),
        &CancellationToken::new(),
    )
}

#[test]
fn an_older_report_checks_every_file_and_says_why_it_is_not_replayed() {
    let root = tree("older");
    let report = written_in(&root, "0.0.1");

    let verdict = verified(&report, &root).expect("an older schema is read");
    assert_eq!(verdict.checked_source, 1);
    assert!(verdict.mismatches.is_empty() && verdict.missing.is_empty());
    assert_eq!(
        (verdict.reproduction.state, verdict.reproduction.reason),
        ("not_attempted", "older_schema")
    );
    assert!(
        !verdict.verified,
        "nothing was replayed, so nothing is fully verified"
    );

    std::fs::write(root.join("m.py"), "def f():\n    return 2\n").expect("an edit");
    let moved = verified(&report, &root).expect("still read");
    assert_eq!(
        moved.mismatches.len(),
        1,
        "the edit is seen: {:?}",
        moved.mismatches
    );
    assert_eq!(moved.reproduction.reason, "claims_already_failed");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_newer_or_unreadable_schema_is_refused() {
    let root = tree("newer");
    for version in ["99.0.0", "0.9.0", "0.10.0", "zero"] {
        let refused = verified(&written_in(&root, version), &root).expect_err(version);
        assert_eq!(refused.code(), "invalid_report", "{version}");
        assert!(
            refused.message().contains("not one this build reads"),
            "{version}: {}",
            refused.message()
        );
    }
    let _ = std::fs::remove_dir_all(&root);
}
