//! Where an answer goes. A refusal is one JSON object on stderr with a
//! `reason`; an answer, a NO included, is on stdout. A script reads the
//! stream and the exit code, and both have to say the same thing on every
//! command.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

const BIN: &str = env!("CARGO_BIN_EXE_muundo");

/// A throwaway tree that belongs to exactly this call, with one function.
fn tree(tag: &str) -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-cli-refusals-{tag}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    std::fs::write(dir.join("a.py"), "def f():\n    return 1\n").expect("write");
    dir
}

/// Exit code, stdout and stderr of one run.
fn run(args: &[&str], cwd: &Path) -> (i32, String, String) {
    let out = Command::new(BIN)
        .args(args)
        .current_dir(cwd)
        .output()
        .expect("run muundo");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// The one refusal object on stderr.
fn refusal(stderr: &str) -> serde_json::Value {
    serde_json::from_str(stderr.trim()).unwrap_or_else(|e| panic!("{e}: {stderr}"))
}

#[test]
fn metrics_refuses_an_unknown_entity_on_stderr() {
    let dir = tree("metrics");
    let root = dir.to_str().expect("utf-8");
    let (code, stdout, stderr) = run(&["metrics", "--root", root, "--entity", "nothere"], &dir);
    assert_eq!(code, 1, "{stdout}{stderr}");
    assert!(stdout.trim().is_empty(), "a refusal on stdout: {stdout}");
    let refused = refusal(&stderr);
    assert_eq!(refused["ok"], false);
    assert_eq!(refused["reason"], "entity_not_found");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_json_request_for_an_unknown_entity_is_refused_the_same_way() {
    let dir = tree("json");
    let request = dir.join("request.json");
    std::fs::write(
        &request,
        serde_json::json!({ "command": "metrics", "root": dir, "entity": "nothere" }).to_string(),
    )
    .expect("write request");
    let (code, stdout, stderr) = run(&["--input", request.to_str().expect("utf-8")], &dir);
    assert_eq!(code, 1, "{stdout}{stderr}");
    assert!(stdout.trim().is_empty(), "a refusal on stdout: {stdout}");
    assert_eq!(refusal(&stderr)["reason"], "entity_not_found");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_report_that_no_longer_matches_is_an_answer_of_no_not_a_refusal() {
    let dir = tree("verify");
    let root = dir.to_str().expect("utf-8");
    let (code, report, stderr) = run(&["analyze", "--root", root], &dir);
    assert_eq!(code, 0, "{stderr}");
    let path = dir.join("report.json");
    std::fs::write(&path, report).expect("keep the report");
    std::fs::write(dir.join("a.py"), "def f():\n    return 2\n").expect("change the tree");
    let (code, stdout, stderr) = run(
        &[
            "verify",
            "--root",
            root,
            "--report",
            path.to_str().expect("utf-8"),
        ],
        &dir,
    );
    assert_eq!(code, 1, "{stdout}{stderr}");
    assert!(
        stderr.trim().is_empty(),
        "a verdict is not a refusal: {stderr}"
    );
    let answer: serde_json::Value = serde_json::from_str(&stdout).expect("json");
    assert_eq!(answer["ok"], true);
    assert_eq!(answer["data"]["verified"], false);
    assert!(answer.get("reason").is_none_or(|r| r.is_null()), "{answer}");
    let _ = std::fs::remove_dir_all(&dir);
}
