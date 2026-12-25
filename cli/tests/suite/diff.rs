//! `muundo diff` — what changed between two reports, and what to re-check.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

const BIN: &str = env!("CARGO_BIN_EXE_muundo");

/// A throwaway directory that belongs to exactly this call.
fn scratch(tag: &str) -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-cli-diff-{tag}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// Analyse `root` into `<dir>/<name>.json` and return the path.
fn analyze_to(dir: &Path, name: &str, root: &Path) -> PathBuf {
    let out = Command::new(BIN)
        .args(["analyze", "--root"])
        .arg(root)
        .args(["--output", "json"])
        .output()
        .expect("run analyze");
    assert!(out.status.success(), "analyze failed: {out:?}");
    let path = dir.join(format!("{name}.json"));
    std::fs::write(&path, out.stdout).unwrap();
    path
}

/// Run diff and return (exit_ok, envelope).
fn diff(before: &Path, after: &Path, extra: &[&str]) -> (bool, serde_json::Value) {
    let out = Command::new(BIN)
        .args(["diff", "--before"])
        .arg(before)
        .arg("--after")
        .arg(after)
        .args(extra)
        .output()
        .expect("run diff");
    let envelope = serde_json::from_slice(&out.stdout)
        .or_else(|_| serde_json::from_slice(&out.stderr))
        .unwrap_or(serde_json::json!({}));
    (out.status.success(), envelope)
}

/// A REVIEWER'S QUESTION, ANSWERED IN ONE SMALL DOCUMENT.
///
/// One function edited: the file, the declaration, who calls it, and — the part
/// that is muundo's own — whether that list of callers can be trusted.
#[test]
fn an_edited_function_yields_a_small_document_that_names_its_callers() {
    let dir = scratch("edit");
    let tree = dir.join("tree");
    std::fs::create_dir_all(&tree).unwrap();
    std::fs::write(
        tree.join("m.py"),
        "def helper():\n    return 1\n\n\ndef run():\n    return helper()\n",
    )
    .unwrap();
    let before = analyze_to(&dir, "before", &tree);
    std::fs::write(
        tree.join("m.py"),
        "def helper():\n    return 2\n\n\ndef run():\n    return helper()\n",
    )
    .unwrap();
    let after = analyze_to(&dir, "after", &tree);

    let (ok, out) = diff(&before, &after, &[]);
    assert!(ok, "a diff is an answer: {out}");
    let d = &out["data"];

    assert_eq!(d["files"]["changed"], serde_json::json!(["m.py"]), "{d}");
    assert!(
        d["entities"]["changed"]
            .as_array()
            .expect("changed")
            .iter()
            .any(|c| c["qualified_name"]
                .as_str()
                .unwrap_or("")
                .ends_with("helper")),
        "the edited declaration is named: {d}",
    );
    assert!(
        d["revalidate"]["entities"]
            .as_array()
            .expect("entities")
            .iter()
            .any(|e| e.as_str().unwrap_or("").ends_with("run")),
        "and so is what calls it: {d}",
    );
    assert!(
        d["unexplained_fields"]
            .as_array()
            .expect("unexplained")
            .is_empty(),
        "every difference is accounted for: {d}",
    );

    // AND IT IS SMALL. The reason this exists: the two documents it compares
    // are not something a reviewer or a CI job can read.
    let diff_bytes = serde_json::to_vec(d).unwrap().len();
    let report_bytes = std::fs::metadata(&after).unwrap().len() as usize;
    assert!(
        diff_bytes * 4 < report_bytes,
        "the diff ({diff_bytes} bytes) must be a fraction of the report ({report_bytes})",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Two identical trees differ in nothing, and say so without qualification.
#[test]
fn an_unchanged_tree_yields_an_empty_diff() {
    let dir = scratch("same");
    let tree = dir.join("tree");
    std::fs::create_dir_all(&tree).unwrap();
    std::fs::write(tree.join("m.py"), "def f():\n    return 1\n").unwrap();
    let before = analyze_to(&dir, "before", &tree);
    let after = analyze_to(&dir, "after", &tree);

    let (ok, out) = diff(&before, &after, &[]);
    assert!(ok, "{out}");
    let d = &out["data"];
    assert_eq!(d["before"], d["after"], "the same snapshot: {d}");
    assert!(d["entities"]["changed"].as_array().unwrap().is_empty());
    assert!(d["files"]["changed"].as_array().unwrap().is_empty());
    assert!(d["unexplained_fields"].as_array().unwrap().is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

/// `--max-items` bounds every list, and each cut is named with what it kept
/// and what there was.
#[test]
fn a_bounded_diff_declares_every_cut() {
    let dir = scratch("cut");
    let tree = dir.join("tree");
    std::fs::create_dir_all(&tree).unwrap();
    std::fs::write(tree.join("m.py"), "def a():\n    return 1\n").unwrap();
    let before = analyze_to(&dir, "before", &tree);
    std::fs::write(
        tree.join("m.py"),
        "def a():\n    return 1\n\n\ndef b():\n    return 2\n\n\ndef c():\n    return 3\n",
    )
    .unwrap();
    let after = analyze_to(&dir, "after", &tree);

    let (ok, out) = diff(&before, &after, &["--max-items", "1"]);
    assert!(ok, "{out}");
    let d = &out["data"];
    assert_eq!(d["entities"]["added"].as_array().unwrap().len(), 1);
    assert!(
        d["truncated"]
            .as_array()
            .expect("truncated")
            .iter()
            .any(|t| t["field"] == "entities.added" && t["kept"] == 1 && t["total"] == 2),
        "a cut nobody declared is a list that reads as complete: {d}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A document that is not a report is refused with the published code, the
/// same one `verify` answers.
#[test]
fn a_document_that_is_not_a_report_is_refused() {
    let dir = scratch("bad");
    let tree = dir.join("tree");
    std::fs::create_dir_all(&tree).unwrap();
    std::fs::write(tree.join("m.py"), "def f():\n    return 1\n").unwrap();
    let good = analyze_to(&dir, "good", &tree);
    let bad = dir.join("bad.json");
    std::fs::write(&bad, "{\"not\": \"a report\"}").unwrap();

    let (ok, out) = diff(&good, &bad, &[]);
    assert!(!ok, "{out}");
    assert_eq!(out["reason"], "invalid_report", "{out}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Two trees that differ in many declarations, analysed to two reports.
fn many_changes(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
    let dir = scratch(tag);
    let tree = dir.join("tree");
    std::fs::create_dir_all(&tree).unwrap();
    let module = |value: u32| -> String {
        (0..40)
            .map(|i| format!("def f{i}():\n    return {value}\n\n\n"))
            .collect()
    };
    std::fs::write(tree.join("m.py"), module(1)).unwrap();
    let before = analyze_to(&dir, "before", &tree);
    std::fs::write(tree.join("m.py"), module(2)).unwrap();
    let after = analyze_to(&dir, "after", &tree);
    (dir, before, after)
}

/// `--max-bytes` keeps the answer within the bound by cutting every list to
/// the largest `--max-items` that fits, says which, and declares each cut.
#[test]
fn an_answer_is_kept_within_the_bytes_asked() {
    let (dir, before, after) = many_changes("bytes");
    let (_, whole) = diff(&before, &after, &[]);
    let whole_size = serde_json::to_string_pretty(&whole).unwrap().len();
    let limit = whole_size / 3;

    let out = Command::new(BIN)
        .args(["diff", "--before"])
        .arg(&before)
        .arg("--after")
        .arg(&after)
        .args(["--max-bytes", &limit.to_string()])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(
        out.stdout.len() <= limit,
        "{} bytes against {limit}",
        out.stdout.len()
    );
    let d = &serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()["data"];
    let kept = d["fitted_to_bytes"]["max_items"]
        .as_u64()
        .expect("the bound chosen is said");
    assert_eq!(d["fitted_to_bytes"]["limit"], serde_json::json!(limit));
    let cut = d["truncated"].as_array().unwrap();
    assert!(
        cut.iter()
            .any(|t| t["field"] == "entities.changed" && t["kept"] == kept && t["total"] == 40),
        "{cut:?}"
    );

    let (ok, refused) = diff(&before, &after, &["--max-bytes", "100"]);
    assert!(!ok);
    assert_eq!(refused["reason"], "answer_too_large", "{refused}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// `--before - --after -` reads both reports from standard input, the earlier
/// first, and answers as the two files would; a third document is refused.
#[test]
fn two_reports_are_read_from_standard_input() {
    use std::io::Write;
    let (dir, before, after) = many_changes("stdin");
    let (_, from_files) = diff(&before, &after, &[]);
    let run = |documents: &[&Path]| {
        let mut child = Command::new(BIN)
            .args(["diff", "--before", "-", "--after", "-"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        for document in documents {
            // A refusal may come before the last document is read, and the
            // write then meets a closed pipe: the answer is what is checked.
            let _ = stdin.write_all(&std::fs::read(document).unwrap());
        }
        drop(stdin);
        let out = child.wait_with_output().unwrap();
        let envelope: serde_json::Value = serde_json::from_slice(&out.stdout)
            .or_else(|_| serde_json::from_slice(&out.stderr))
            .unwrap();
        (out.status.success(), envelope)
    };
    let (ok, from_stdin) = run(&[&before, &after]);
    assert!(ok, "{from_stdin}");
    assert_eq!(from_stdin, from_files);
    let (ok, refused) = run(&[&before, &after, &after]);
    assert!(!ok);
    assert_eq!(refused["reason"], "invalid_request", "{refused}");
    let _ = std::fs::remove_dir_all(&dir);
}
