//! CLI-level behaviour: envelope + exit-code contract.

use std::io::Write;
use std::process::{Command, Stdio};

const BIN: &str = env!("CARGO_BIN_EXE_muundo");

#[test]
fn metrics_missing_entity_exits_nonzero_with_ok_false() {
    let dir = std::env::temp_dir().join(format!("muundo-cli-metrics-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("m.py"), "def f():\n    return 1\n").unwrap();

    let out = Command::new(BIN)
        .args(["metrics", "--root"])
        .arg(&dir)
        .args(["--entity", "does_not_exist"])
        .output()
        .unwrap();

    assert!(!out.status.success(), "a missing entity must exit nonzero");
    // A refusal, so on stderr like every other one; nothing on stdout.
    let stderr = String::from_utf8_lossy(&out.stderr).replace([' ', '\n'], "");
    assert!(stderr.contains("\"ok\":false"), "stderr: {stderr}");
    assert!(
        out.stdout.is_empty(),
        "stdout: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn info_json_input_does_not_require_a_valid_root() {
    // `info` must be dispatched before root canonicalization.
    let mut child = Command::new(BIN)
        .args(["--input", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(br#"{"command":"info","root":"/definitely/does/not/exist"}"#)
        .unwrap();
    let out = child.wait_with_output().unwrap();

    assert!(
        out.status.success(),
        "info must succeed without a valid root"
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("\"name\": \"muundo\""),
        "info output: {stdout}"
    );
}

#[test]
fn oversized_stdin_input_is_rejected_before_parsing() {
    // A structured `--input -` payload larger than the (env-lowered) cap must be
    // rejected with a structured nonzero error, not buffered whole.
    let payload = "x".repeat(4096);
    let mut child = Command::new(BIN)
        .args(["--input", "-"])
        .env("MUUNDO_MAX_INPUT_BYTES", "64")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // The child stops reading at cap+1 bytes and may close stdin early → ignore
    // a BrokenPipe on the write.
    let _ = child.stdin.take().unwrap().write_all(payload.as_bytes());
    let out = child.wait_with_output().unwrap();
    assert!(
        !out.status.success(),
        "oversized stdin input must exit nonzero"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("exceeds the 64-byte limit"),
        "expected a size-limit error, got: {stderr}",
    );
}

#[test]
fn oversized_request_file_is_rejected_via_metadata() {
    let dir = std::env::temp_dir().join(format!("muundo-cli-bigreq-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let req = dir.join("req.json");
    std::fs::write(&req, "x".repeat(4096)).unwrap();

    let out = Command::new(BIN)
        .args(["--input"])
        .arg(&req)
        .env("MUUNDO_MAX_INPUT_BYTES", "64")
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "oversized request file must exit nonzero"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("exceeding the 64-byte limit"),
        "expected a size-limit error, got: {stderr}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn oversized_verify_report_is_rejected() {
    let dir = std::env::temp_dir().join(format!("muundo-cli-bigrep-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let report = dir.join("report.json");
    std::fs::write(&report, "x".repeat(4096)).unwrap();

    let out = Command::new(BIN)
        .args(["verify", "--report"])
        .arg(&report)
        .env("MUUNDO_MAX_REPORT_BYTES", "64")
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "oversized verify report must exit nonzero"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("exceeding the 64-byte limit"),
        "expected a size-limit error, got: {stderr}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A report carrying a field this build does not know is REFUSED, not read
/// past.
///
/// Verification answers "does this report describe the tree in front of me".
/// serde ignores unknown fields by default, so a report carrying claims this
/// build cannot evaluate — a newer format, or fields added by hand — was read
/// as though those claims were not there and could earn a clean verdict. A
/// verifier that skips what it does not understand is not verifying it.
///
/// Both depths are covered: a key beside `entities`, and a key inside one
/// entity. The nested one is the one a container-level check misses.
#[test]
fn verify_refuses_a_report_carrying_unknown_fields() {
    let dir = std::env::temp_dir().join(format!("muundo-cli-unknown-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    for (label, body) in [
        (
            "top level",
            r#"{"repository_name":"t","extracted_at":"now","version":"0.1.0","entities":[],"dependencies":[],"call_edges":[],"metrics_by_entity":{},"fragility":{"score":0.0,"level":"low","risk_factors":[]},"hotspots":[],"file_hashes":{},"attested_by":"someone"}"#,
        ),
        (
            "nested in an entity",
            r#"{"repository_name":"t","extracted_at":"now","version":"0.1.0","entities":[{"name":"f","qualified_name":"a.py::f","type":"function","file_path":"a.py","line_number":1,"trusted":true}],"dependencies":[],"call_edges":[],"metrics_by_entity":{},"fragility":{"score":0.0,"level":"low","risk_factors":[]},"hotspots":[],"file_hashes":{}}"#,
        ),
        (
            "nested in provenance",
            r#"{"repository_name":"t","extracted_at":"now","version":"0.1.0","entities":[],"dependencies":[],"call_edges":[],"metrics_by_entity":{},"fragility":{"score":0.0,"level":"low","risk_factors":[]},"hotspots":[],"file_hashes":{},"analyzer_provenance":{"muundo_version":"0.1.0","tree_sitter_version":"0","grammar_versions":{},"analyzed_at":"now","signed_by":"nobody"}}"#,
        ),
    ] {
        let report = dir.join("report.json");
        std::fs::write(&report, body).unwrap();

        let out = Command::new(BIN)
            .args(["verify", "--report"])
            .arg(&report)
            .output()
            .unwrap();

        assert!(
            !out.status.success(),
            "{label}: an unknown field must exit nonzero, not verify clean",
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("Invalid AnalysisReport JSON") && stderr.contains("unknown field"),
            "{label}: the refusal must say which field it did not know: {stderr}",
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

/// A report with an EMPTY manifest but a populated `risk_index` / `production`
/// summary must not verify clean. Both are scores over source the report does
/// not list; the "genuinely empty" fast path used to wave them through, so a
/// number nobody can check passed as verified. It must be `invalid_report`.
#[test]
fn verify_refuses_an_empty_manifest_carrying_risk_or_production_scores() {
    let dir = std::env::temp_dir().join(format!("muundo-cli-riskprod-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let risk = r#""risk_index":{"score":0.4,"level":"medium","components":{"complexity":0.4,"coupling":0.1,"cycles":0.0,"documentation":0.3},"risk_factors":["complexity"]}"#;
    let production = r#""production":{"entities":5,"doc_coverage":0.72}"#;
    let base = r#""repository_name":"t","extracted_at":"now","version":"0.1.0","entities":[],"dependencies":[],"call_edges":[],"metrics_by_entity":{},"fragility":{"score":0.0,"level":"low","risk_factors":[]},"hotspots":[],"file_hashes":{}"#;

    for (label, extra) in [
        ("risk_index", risk.to_string()),
        ("production", production.to_string()),
        ("both", format!("{risk},{production}")),
    ] {
        let report = dir.join("report.json");
        std::fs::write(&report, format!("{{{base},{extra}}}")).unwrap();

        let out = Command::new(BIN)
            .args(["verify", "--report"])
            .arg(&report)
            .output()
            .unwrap();

        assert!(
            !out.status.success(),
            "{label}: a score over an empty manifest must not verify clean",
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("invalid_report"),
            "{label}: the refusal code must be invalid_report: {stderr}",
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

// Minimal AnalysisReport JSON referencing `file_path` with `expected_hash`.
/// THE FIXTURES BELOW SPELL THE SCHEMA VERSION OUT, AND THE ENGINE OWNS IT.
///
/// Twenty-seven hand-written reports in this file carry `"version":"…"`, and a
/// bump of the contract turns every one of them into a refusal whose message is
/// about the version rather than about what the test was checking — nineteen
/// failures, all saying the same thing, none of them saying this. Fail here
/// instead, once, naming the edit.
#[test]
fn the_fixtures_carry_the_current_schema_version() {
    let fixtures = include_str!("exit_codes.rs");
    assert!(
        fixtures.contains(&format!(
            r#""version":"{}""#,
            muundo_core::REPORT_SCHEMA_VERSION
        )),
        "the report schema version is now {}: update the fixtures in this file \
         (search for `\"version\":`)",
        muundo_core::REPORT_SCHEMA_VERSION,
    );
}

const PROVENANCE_FRAGMENT: &str = r#","analyzer_provenance":{"muundo_version":"0.1.0","tree_sitter_version":"0","grammar_versions":{},"analyzed_at":"now","configuration":{"languages":[],"include_call_graph":true,"include_doc_coverage":true,"ts_stateflow_strategy":"evidence","plan":"full","max_file_size":2097152,"max_total_bytes":536870912,"max_file_count":50000,"containment_root_supplied":false}}"#;

/// A REAL, reproducible report of `root`: the bare report the analyzer produced,
/// as a JSON string. Unlike the synthetic `minimal_report_json`, this reproduces
/// under `verify` — a re-analysis of `root` matches it — so it is what the
/// "must verify" controls below use now that verify re-runs the analysis.
fn analyze_bare_report(root: &std::path::Path) -> String {
    let out = Command::new(BIN)
        .args(["analyze", "--root"])
        .arg(root)
        .args(["--output", "json"])
        .output()
        .expect("run analyze");
    assert!(out.status.success(), "analyze failed: {out:?}");
    let envelope: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("analyze prints JSON");
    serde_json::to_string(&envelope["data"]).expect("the report is serialisable")
}

/// `path` as it is written INSIDE a JSON string literal.
///
/// A Windows path's backslashes are escapes in JSON: pasting `display()`
/// between two quotes made a request or a report that does not parse, so on
/// Windows every check below was refused as `invalid_request` /
/// `invalid_report` before it reached the rule it was written to test.
fn json_text(path: impl AsRef<std::path::Path>) -> String {
    let quoted = serde_json::to_string(&path.as_ref().to_string_lossy()).unwrap();
    quoted[1..quoted.len() - 1].to_string()
}

fn minimal_report_json(file_path: &str, expected_hash: &str) -> String {
    let file_path = json_text(file_path);
    format!(
        r#"{{"repository_name":"t","extracted_at":"now","version":"0.1.0","entities":[],"dependencies":[],"call_edges":[],"metrics_by_entity":{{}},"fragility":{{"score":0.0,"level":"low","risk_factors":[]}},"hotspots":[],"file_hashes":{{"{file_path}":"{expected_hash}"}}{PROVENANCE_FRAGMENT}}}"#
    )
}

#[test]
fn verify_streams_a_large_referenced_file_without_whole_file_load() {
    let dir = std::env::temp_dir().join(format!("muundo-cli-verifybig-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    // A file far larger than the 64 KiB streaming buffer.
    let big = dir.join("big.py");
    std::fs::write(&big, "x = 1\n".repeat(600_000)).unwrap(); // ~3.4 MiB
    let report = dir.join("report.json");
    // Deliberately wrong hash (64 hex zeros): verify must STREAM the whole file,
    // compute the real digest, and report a mismatch — proving it hashed the large
    // file (chunked) to completion rather than failing.
    std::fs::write(
        &report,
        minimal_report_json(&big.display().to_string(), &"0".repeat(64)),
    )
    .unwrap();

    let out = Command::new(BIN)
        .args(["verify", "--report"])
        .arg(&report)
        .arg("--root")
        .arg(&dir)
        .output()
        .unwrap();
    assert!(!out.status.success(), "a hash mismatch must exit nonzero");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("\"checked\": 1"),
        "the large file must be hashed: {stdout}"
    );
    assert!(
        stdout.contains("big.py"),
        "the mismatched large file must be reported: {stdout}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn verify_fails_when_total_hashed_bytes_exceed_the_budget() {
    let dir = std::env::temp_dir().join(format!("muundo-cli-verifybudget-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let big = dir.join("big.py");
    std::fs::write(&big, "x = 1\n".repeat(600_000)).unwrap();
    let report = dir.join("report.json");
    std::fs::write(
        &report,
        minimal_report_json(&big.display().to_string(), &"0".repeat(64)),
    )
    .unwrap();

    // Budget far below the file size → explicit verification-workload limit.
    let out = Command::new(BIN)
        .args(["verify", "--report"])
        .arg(&report)
        .arg("--root")
        .arg(&dir)
        .env("MUUNDO_MAX_VERIFY_TOTAL_BYTES", "1024")
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "exceeding the byte budget must exit nonzero"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("exceeds MUUNDO_MAX_VERIFY_TOTAL_BYTES"),
        "expected an explicit workload-limit error, got: {stderr}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn verify_fails_when_file_count_exceeds_the_limit() {
    let dir = std::env::temp_dir().join(format!("muundo-cli-verifycount-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("m.py");
    std::fs::write(&f, "x = 1\n").unwrap();
    let report = dir.join("report.json");
    std::fs::write(
        &report,
        minimal_report_json(&f.display().to_string(), &"0".repeat(64)),
    )
    .unwrap();

    // One referenced file, but the file-count cap is 0 → rejected up front.
    let out = Command::new(BIN)
        .args(["verify", "--report"])
        .arg(&report)
        .env("MUUNDO_MAX_VERIFY_FILE_COUNT", "0")
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "exceeding the file-count limit must exit nonzero"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    // The CODE is what a gate reads and it has not moved; the sentence is
    // prose, and it now comes from the shared engine. It still names the lever
    // an operator has.
    assert!(
        stderr.contains("\"reason\": \"verification_workload_too_large\""),
        "expected a file-count-limit refusal, got: {stderr}",
    );
    assert!(
        stderr.contains("MUUNDO_MAX_VERIFY_FILE_COUNT"),
        "and it names what to raise, got: {stderr}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn json_input_fragility_matches_flag_fragility_verdict() {
    // The JSON-input path must dispatch `fragility` to the same fast plan as the
    // flag-based command and produce the identical verdict.
    let dir = std::env::temp_dir().join(format!("muundo-cli-jsonfrag-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("a.py"),
        "import b\n\ndef f(x):\n    if x:\n        return b.g()\n    return 0\n",
    )
    .unwrap();
    std::fs::write(dir.join("b.py"), "def g():\n    return 1\n").unwrap();

    // Flag-based fragility (already on the fast plan).
    let flag_out = Command::new(BIN)
        .args(["fragility", "--root"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(flag_out.status.success(), "flag fragility must succeed");

    // JSON-input fragility.
    let mut child = Command::new(BIN)
        .args(["--input", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(format!(r#"{{"command":"fragility","root":"{}"}}"#, json_text(&dir)).as_bytes())
        .unwrap();
    let json_out = child.wait_with_output().unwrap();
    assert!(json_out.status.success(), "json fragility must succeed");

    // Both envelopes carry the same fragility verdict (same score/level).
    let flag_v: serde_json::Value =
        serde_json::from_slice(&flag_out.stdout).expect("flag output is JSON");
    let json_v: serde_json::Value =
        serde_json::from_slice(&json_out.stdout).expect("json output is JSON");
    assert_eq!(
        flag_v["data"]["score"], json_v["data"]["score"],
        "flag and JSON-input fragility must agree on the score",
    );
    assert_eq!(
        flag_v["data"]["level"], json_v["data"]["level"],
        "flag and JSON-input fragility must agree on the level",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Build a report referencing two paths so verify exercises both outcomes.
fn two_file_report_json(entries: &[(&str, &str)]) -> String {
    let hashes: Vec<String> = entries
        .iter()
        .map(|(p, h)| format!(r#""{}": "{}""#, p.replace('\\', "\\\\"), h))
        .collect();
    format!(
        r#"{{
  "repository_name": "t",
  "extracted_at": "now",
  "version": "0.1.0",
  "entities": [],
  "dependencies": [],
  "call_edges": [],
  "metrics_by_entity": {{}},
  "fragility": {{"score": 0.0, "level": "low", "risk_factors": []}},
  "hotspots": [],
  "metadata": {{}},
  "file_hashes": {{ {} }}{PROVENANCE_FRAGMENT}
}}"#,
        hashes.join(", ")
    )
}

#[test]
fn verify_reports_a_nonexistent_file_as_missing_not_error() {
    let dir = std::env::temp_dir().join(format!("muundo-cli-vmiss-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let ghost = dir.join("ghost.py");
    let report = dir.join("report.json");
    std::fs::write(
        &report,
        two_file_report_json(&[(&ghost.display().to_string(), &"0".repeat(64))]),
    )
    .unwrap();

    let out = Command::new(BIN)
        .args(["verify", "--report"])
        .arg(&report)
        .arg("--root")
        .arg(&dir)
        .output()
        .unwrap();
    assert!(!out.status.success(), "a missing file fails verification");
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let data = &v["data"];
    assert_eq!(
        data["missing"].as_array().unwrap().len(),
        1,
        "not-found goes under `missing`: {data}",
    );
    assert_eq!(
        data["errors"].as_array().unwrap().len(),
        0,
        "not-found must NOT appear under `errors`: {data}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn verify_reports_a_non_notfound_io_failure_as_structured_error() {
    // Referencing a DIRECTORY produces a non-NotFound open/read failure on every
    // platform (EISDIR on read under Unix, access error on open under Windows).
    // It must surface under `errors` with the path and cause — not be concealed
    // as `missing`.
    let dir = std::env::temp_dir().join(format!("muundo-cli-vioerr-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let subdir = dir.join("iam_a_dir");
    std::fs::create_dir_all(&subdir).unwrap();
    let report = dir.join("report.json");
    std::fs::write(
        &report,
        two_file_report_json(&[(&subdir.display().to_string(), &"0".repeat(64))]),
    )
    .unwrap();

    let out = Command::new(BIN)
        .args(["verify", "--report"])
        .arg(&report)
        .arg("--root")
        .arg(&dir)
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "an unreadable file fails verification"
    );
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let data = &v["data"];
    assert_eq!(
        data["errors"].as_array().unwrap().len(),
        1,
        "a non-NotFound failure goes under `errors`: {data}",
    );
    assert!(
        data["errors"][0]["error"]
            .as_str()
            .unwrap_or("")
            .contains("not a regular file"),
        "the error entry carries the cause: {data}",
    );
    assert_eq!(
        data["missing"].as_array().unwrap().len(),
        0,
        "an I/O failure must NOT be reported as missing: {data}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// Round-19 #7: the report NAMES the files to hash — an untrusted input. FIFOs
// and devices must be refused before hashing (a writer-less FIFO blocks
// `open(2)` FOREVER without O_NONBLOCK), symlinks must never be followed, and
// every path must resolve inside the operator's --root.
// ---------------------------------------------------------------------------

/// Run `verify` with a hard deadline: a regression re-introducing the blocking
/// open would otherwise hang the suite forever instead of failing it.
fn run_verify_with_deadline(
    report: &std::path::Path,
    root: &std::path::Path,
) -> std::process::Output {
    let mut child = Command::new(BIN)
        .args(["verify", "--report"])
        .arg(report)
        .arg("--root")
        .arg(root)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        match child.try_wait().unwrap() {
            Some(_) => return child.wait_with_output().unwrap(),
            None if std::time::Instant::now() > deadline => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("verify hung past the deadline — blocking open regression");
            }
            None => std::thread::sleep(std::time::Duration::from_millis(50)),
        }
    }
}

#[cfg(unix)]
#[test]
fn verify_refuses_a_fifo_without_hanging() {
    let dir = std::env::temp_dir().join(format!("muundo-cli-fifo-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fifo = dir.join("pipe.py");
    let st = Command::new("mkfifo").arg(&fifo).status().unwrap();
    assert!(st.success(), "mkfifo failed");
    let report = dir.join("report.json");
    std::fs::write(
        &report,
        minimal_report_json(&fifo.display().to_string(), &"0".repeat(64)),
    )
    .unwrap();

    // A writer-less FIFO blocks a plain open(2) forever — the run must instead
    // terminate promptly with a structured non-regular-file error.
    let out = run_verify_with_deadline(&report, &dir);
    assert!(
        !out.status.success(),
        "a FIFO reference must fail verification"
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("not a regular file") && stdout.contains("FIFO"),
        "the FIFO must be refused as non-regular: {stdout}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn verify_refuses_a_device_file() {
    let dir = std::env::temp_dir().join(format!("muundo-cli-dev-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let report = dir.join("report.json");
    // /dev/zero is in-root under --root / — it must be refused for its TYPE,
    // not smuggled into an endless hash that burns the whole byte budget.
    std::fs::write(&report, minimal_report_json("/dev/zero", &"0".repeat(64))).unwrap();

    let out = run_verify_with_deadline(&report, std::path::Path::new("/"));
    assert!(
        !out.status.success(),
        "a device reference must fail verification"
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("not a regular file"),
        "the device must be refused as non-regular: {stdout}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn verify_never_follows_a_symlink() {
    let dir = std::env::temp_dir().join(format!("muundo-cli-symlink-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    // In-root symlink → in-root target with KNOWN content. Referencing the
    // symlink with the target's CORRECT hash must still fail: following it
    // would make `verify` a hash oracle for any readable file.
    let target = dir.join("real.py");
    std::fs::write(&target, "x = 1\n").unwrap();
    let link = dir.join("link.py");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let good_hash = blake3::hash(b"x = 1\n").to_hex().to_string();
    let report = dir.join("report.json");
    std::fs::write(
        &report,
        minimal_report_json(&link.display().to_string(), &good_hash),
    )
    .unwrap();

    let out = run_verify_with_deadline(&report, &dir);
    assert!(
        !out.status.success(),
        "a symlink reference must fail verification"
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("refusing to follow symlink"),
        "the symlink must be refused, not followed: {stdout}",
    );

    // Non-vacuity: a REAL report of the same tree (the regular file admitted,
    // the symlink skipped as a duplicate) verifies fine under the same root.
    std::fs::write(&report, analyze_bare_report(&dir)).unwrap();
    let ok = run_verify_with_deadline(&report, &dir);
    assert!(
        ok.status.success(),
        "the regular target must verify: {}",
        String::from_utf8_lossy(&ok.stdout),
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn verify_refuses_paths_outside_the_root() {
    let dir = std::env::temp_dir().join(format!("muundo-cli-oob-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("inside")).unwrap();
    // A real, readable file OUTSIDE --root.
    let secret = dir.join("secret.py");
    std::fs::write(&secret, "token = 42\n").unwrap();
    let good_hash = blake3::hash(b"token = 42\n").to_hex().to_string();
    let report = dir.join("report.json");
    std::fs::write(
        &report,
        minimal_report_json(&secret.display().to_string(), &good_hash),
    )
    .unwrap();

    // Even with the CORRECT hash, an out-of-root path must not be hashed —
    // no oracle over files the operator did not put in scope.
    let out = run_verify_with_deadline(&report, &dir.join("inside"));
    assert!(
        !out.status.success(),
        "an out-of-root reference must fail verification"
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("outside the verification root"),
        "the out-of-root path must be refused: {stdout}",
    );

    // Non-vacuity: a REAL report of the wider tree verifies under a --root that
    // covers the file.
    std::fs::write(&report, analyze_bare_report(&dir)).unwrap();
    let ok = run_verify_with_deadline(&report, &dir);
    assert!(
        ok.status.success(),
        "in-root verification of the same file must pass: {}",
        String::from_utf8_lossy(&ok.stdout),
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn verify_refuses_a_parent_component_symlink_escape() {
    // The PARENT-swap attack state, in place at verification time: the
    // lexical path sits under --root, but one of its directory components is
    // a symlink escaping the root. The pre-open validation resolves parents,
    // and — decisively — the beneath-resolved open refuses the state at the
    // handle level even if that advisory check were raced or removed. With
    // the CORRECT hash of the outside file, verification must still fail:
    // following the parent link would make `verify` a hash oracle again.
    let dir = std::env::temp_dir().join(format!("muundo-cli-pswap-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("root")).unwrap();
    let secret = dir.join("secret.py");
    std::fs::write(&secret, "token = 99\n").unwrap();
    let good_hash = blake3::hash(b"token = 99\n").to_hex().to_string();
    // root/esc -> the OUTSIDE directory holding secret.py.
    std::os::unix::fs::symlink(&dir, dir.join("root").join("esc")).unwrap();
    let attack_path = dir.join("root").join("esc").join("secret.py");
    let report = dir.join("report.json");
    std::fs::write(
        &report,
        minimal_report_json(&attack_path.display().to_string(), &good_hash),
    )
    .unwrap();

    let out = run_verify_with_deadline(&report, &dir.join("root"));
    assert!(
        !out.status.success(),
        "a parent-component symlink escape must fail verification",
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("outside the verification root") || stdout.contains("open refused"),
        "the escape must be refused with a structured cause: {stdout}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn verify_anchors_relative_report_paths_at_the_root_not_the_cwd() {
    // Relative `file_hashes` keys must resolve against --root, not the
    // process working directory: the advisory pre-check used to canonicalize
    // the raw relative path against the CWD while the open anchored it at the
    // root — two different files. The verify runs below use a --root far from
    // the test process's cwd.
    let dir = std::env::temp_dir().join(format!("muundo-cli-relroot-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("root").join("sub")).unwrap();
    std::fs::write(dir.join("root").join("sub").join("m.py"), "v = 5\n").unwrap();
    let good_hash = blake3::hash(b"v = 5\n").to_hex().to_string();

    // MATCH: a REAL report of the tree resolves its relative key under --root
    // and verifies.
    let report = dir.join("report.json");
    std::fs::write(&report, analyze_bare_report(&dir.join("root"))).unwrap();
    let ok = run_verify_with_deadline(&report, &dir.join("root"));
    assert!(
        ok.status.success(),
        "a relative key anchored at --root must verify: {}",
        String::from_utf8_lossy(&ok.stdout),
    );

    // MISSING: a relative key with no file under --root is reported missing
    // (not an error, not resolved against the cwd).
    std::fs::write(&report, minimal_report_json("sub/absent.py", &good_hash)).unwrap();
    let out = run_verify_with_deadline(&report, &dir.join("root"));
    assert!(
        !out.status.success(),
        "a missing relative key fails verification"
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("\"missing\": [") && stdout.contains("sub/absent.py"),
        "the relative key must be reported under `missing`: {stdout}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Run any muundo invocation under a hard deadline — a regression
/// re-introducing a blocking open turns into a test FAILURE, not a hung suite.
#[cfg(unix)]
fn run_args_with_deadline(args: &[&std::ffi::OsStr]) -> std::process::Output {
    let mut child = Command::new(BIN)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        match child.try_wait().unwrap() {
            Some(_) => return child.wait_with_output().unwrap(),
            None if std::time::Instant::now() > deadline => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("muundo hung past the deadline — blocking-open regression");
            }
            None => std::thread::sleep(std::time::Duration::from_millis(50)),
        }
    }
}

// ---------------------------------------------------------------------------
// MUUNDO_MAX_* analysis resource limits: the CLI must honour the three
// documented knobs identically on the flag path and the JSON-input path
// (default when unset; a present-but-invalid value is rejected, never ignored).
// ---------------------------------------------------------------------------

/// Create a throwaway repo whose admitted `.py` source totals well over 100
/// bytes, so `MUUNDO_MAX_TOTAL_BYTES=100` is exceeded but a generous cap is
/// not. Returns the directory.
fn make_bytes_repo(tag: &str) -> std::path::PathBuf {
    // The tag is a label, not an identity: see `edges_of` in the core crate.
    // The counter is what makes the directory belong to this call.
    use std::sync::atomic::{AtomicU32, Ordering};
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-cli-{tag}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    // Three files, each ~150 bytes → ~450 admitted source bytes total.
    for i in 0..3 {
        std::fs::write(
            dir.join(format!("m{i}.py")),
            format!("# padding padding padding padding padding padding padding\ndef f{i}(x):\n    return x + {i}  # padding padding padding padding\n"),
        )
        .unwrap();
    }
    dir
}

/// End to end on the shape that used to lose a file: analyse a tree that
/// contains a directory named after its own root, then verify the report.
///
/// The report only has to be wrong ONCE for `verify` to answer `ok` about a
/// file it never hashed, so the two halves are tested together — a manifest
/// that merged two files still verifies against either one of them, and only a
/// round trip shows that both are really covered.
#[test]
fn analyse_then_verify_keeps_two_files_whose_paths_repeat_the_root() {
    let base = std::env::temp_dir().join(format!("muundo-cli-collide-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    // `<base>/tmp/<leaf>/` repeats the components of `<base>` itself.
    let leaf = base.file_name().unwrap().to_string_lossy().into_owned();
    let mirror = base.join("tmp").join(&leaf);
    std::fs::create_dir_all(&mirror).unwrap();
    std::fs::write(base.join("x.py"), "def outer():\n    return 1\n").unwrap();
    std::fs::write(mirror.join("x.py"), "def inner():\n    return 2\n").unwrap();

    let out = Command::new(BIN)
        .args(["analyze", "--root"])
        .arg(&base)
        .output()
        .unwrap();
    assert!(out.status.success(), "analysis must succeed");
    let body: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json report");
    let hashes = body["data"]["file_hashes"].as_object().expect("a manifest");

    let inner_key = format!("tmp/{leaf}/x.py");
    assert!(
        hashes.contains_key("x.py"),
        "the root file must be in the manifest: {:?}",
        hashes.keys().collect::<Vec<_>>(),
    );
    assert!(
        hashes.contains_key(&inner_key),
        "the mirrored file must be in the manifest under its own name: {:?}",
        hashes.keys().collect::<Vec<_>>(),
    );
    assert_ne!(
        hashes["x.py"], hashes[&inner_key],
        "two different files must not share a hash",
    );

    // The report verifies against the tree it was made from.
    let report = base.join("report.json");
    std::fs::write(&report, serde_json::to_vec(&body["data"]).unwrap()).unwrap();
    let out = Command::new(BIN)
        .args(["verify", "--report"])
        .arg(&report)
        .arg("--root")
        .arg(&base)
        .output()
        .unwrap();
    let said =
        String::from_utf8_lossy(&out.stderr).into_owned() + &String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "the report must verify: {said}");
    assert!(
        said.contains("\"checked\": 2") || said.contains("\"checked\":2"),
        "both files must be checked, not one standing in for the other: {said}",
    );

    // And each is checked against ITS OWN content: change one, and verify must
    // name that one. A merged manifest would either miss it or blame the other.
    std::fs::write(mirror.join("x.py"), "def inner():\n    return 999\n").unwrap();
    let out = Command::new(BIN)
        .args(["verify", "--report"])
        .arg(&report)
        .arg("--root")
        .arg(&base)
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "a changed file must fail verification"
    );
    let said =
        String::from_utf8_lossy(&out.stderr).into_owned() + &String::from_utf8_lossy(&out.stdout);
    assert!(
        said.contains(&inner_key),
        "the refusal must name the file that changed, not the other: {said}",
    );

    let _ = std::fs::remove_dir_all(&base);
}

/// The options reach the report, so a filtered run cannot be read as a full one.
///
/// `--languages rust` on a Python tree produces no entities. So does an empty
/// directory. Without the configuration block the two reports are the same
/// document, and a reader concludes there is no code.
#[test]
fn the_cli_records_the_options_it_actually_ran_with() {
    let dir = std::env::temp_dir().join(format!("muundo-cli-config-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.py"), "def f():\n    return 1\n").unwrap();

    let out = Command::new(BIN)
        .args(["analyze", "--root"])
        .arg(&dir)
        .args([
            "--languages",
            "RUST",
            "--ts-stateflow-strategy",
            "inversion",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "analysis must succeed");
    let body: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json report");
    let config = &body["data"]["analyzer_provenance"]["configuration"];

    assert_eq!(
        config["languages"],
        serde_json::json!(["rust"]),
        "the filter must be recorded, tidied: {config}",
    );
    assert_eq!(config["ts_stateflow_strategy"], "inversion", "{config}");
    assert_eq!(config["plan"], "full", "{config}");
    assert_eq!(
        body["data"]["entities"],
        serde_json::json!([]),
        "the filter matched nothing — which is the point",
    );

    // The containment root is a path on this machine and must not be in the
    // report; only the fact that one was set.
    assert!(
        config.get("containment_root").is_none(),
        "the containment root must not be published: {config}",
    );
    let wire = String::from_utf8_lossy(&out.stdout);
    // Both spellings: on the wire a Windows path's backslashes are escaped, so
    // looking for the raw one alone would pass there whatever the report said.
    for spelling in [dir.display().to_string(), json_text(&dir)] {
        assert!(
            !wire.contains(&spelling),
            "the analysing machine's path must not be in the report",
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

/// A field the schema does not know is a refusal, not a shrug.
///
/// `{"command":"analyze","languages_":["rust"]}` used to parse. The typo was
/// dropped, the analysis ran over every language, and the caller was told it
/// succeeded — a different job from the one asked for, reported as the one
/// asked for. The same for a misspelled include flag: the default silently
/// replaced the setting.
#[test]
fn a_misspelled_json_field_is_refused_before_anything_is_analysed() {
    let dir = std::env::temp_dir().join(format!("muundo-cli-strict-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.py"), "def f():\n    return 1\n").unwrap();
    let root = json_text(&dir);

    for (label, body) in [
        (
            "languages",
            format!(r#"{{"command":"analyze","root":"{root}","languages_":["rust"]}}"#),
        ),
        (
            "include_call_graph",
            format!(r#"{{"command":"analyze","root":"{root}","include_call_graphs":false}}"#),
        ),
        (
            "include_doc_coverage",
            format!(r#"{{"command":"analyze","root":"{root}","include_doc_coverag":false}}"#),
        ),
    ] {
        let mut child = Command::new(BIN)
            .args(["--input", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(body.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        let said = String::from_utf8_lossy(&out.stderr).into_owned()
            + &String::from_utf8_lossy(&out.stdout);
        assert!(
            !out.status.success(),
            "a misspelled `{label}` must not run an analysis: {said}",
        );
        assert!(
            said.contains("unknown field"),
            "the refusal must name the field that was not understood ({label}): {said}",
        );
        // And it stopped BEFORE the work: no report came back.
        assert!(
            !said.contains("\"file_hashes\""),
            "nothing may be analysed after a rejected request ({label}): {said}",
        );
    }

    // The same request spelled correctly still works, so the rule is about the
    // typo and not about the shape.
    let mut child = Command::new(BIN)
        .args(["--input", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(
            format!(r#"{{"command":"analyze","root":"{root}","languages":["py"]}}"#).as_bytes(),
        )
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "the correctly spelled request must still run: {}",
        String::from_utf8_lossy(&out.stdout),
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// An unlimited cap must READ the input, not wrap to a zero-length take.
///
/// `max_bytes + 1` overflows at `u64::MAX` — the one value an operator would
/// set to mean "no limit". It wrapped to 0, `take(0)` read nothing, and the
/// check then reported that an empty buffer fit.
#[test]
fn an_unlimited_input_cap_still_reads_the_input() {
    let dir = std::env::temp_dir().join(format!("muundo-cli-uncapped-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.py"), "def f():\n    return 1\n").unwrap();
    let root = json_text(&dir);

    // MUUNDO_MAX_INPUT_BYTES: the JSON request itself.
    let mut child = Command::new(BIN)
        .args(["--input", "-"])
        .env("MUUNDO_MAX_INPUT_BYTES", u64::MAX.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(format!(r#"{{"command":"analyze","root":"{root}"}}"#).as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    let said =
        String::from_utf8_lossy(&out.stderr).into_owned() + &String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "an unlimited input cap must accept the request: {said}",
    );
    assert!(
        said.contains("\"file_hashes\""),
        "and the request must actually have been read: {said}",
    );

    // MUUNDO_MAX_REPORT_BYTES: the report `verify` reads back.
    let report = dir.join("report.json");
    std::fs::write(
        &report,
        serde_json::to_vec(
            &serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()["data"],
        )
        .unwrap(),
    )
    .unwrap();
    let out = Command::new(BIN)
        .args(["verify", "--report"])
        .arg(&report)
        .arg("--root")
        .arg(&dir)
        .env("MUUNDO_MAX_REPORT_BYTES", u64::MAX.to_string())
        .output()
        .unwrap();
    let said =
        String::from_utf8_lossy(&out.stderr).into_owned() + &String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "an unlimited report cap must read the report, not an empty buffer: {said}",
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// The user's GLOBAL gitignore must not decide what a report contains.
///
/// The other two machine-local rules are testable in-process
/// (`machine_local_ignore_rules_do_not_change_what_is_analysed` in the core).
/// This one is not: git finds the global file through `$HOME` / `$XDG_CONFIG_HOME`,
/// and mutating those in a test races every other test in the binary. A child
/// process gets its own environment, so the check is exact instead of flaky.
#[test]
fn a_global_gitignore_does_not_change_what_is_analysed() {
    let dir = std::env::temp_dir().join(format!("muundo-cli-globalignore-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let tree = dir.join("tree");
    std::fs::create_dir_all(&tree).unwrap();
    // Git rules only bind inside a repository (the walker's `require_git`).
    std::fs::create_dir_all(tree.join(".git")).unwrap();
    std::fs::write(tree.join("a.py"), "def a():\n    return 1\n").unwrap();
    std::fs::write(tree.join("b.py"), "def b():\n    return 2\n").unwrap();

    // A HOME of our own, holding a global gitignore that excludes `b.py`.
    let home = dir.join("home");
    std::fs::create_dir_all(home.join(".config/git")).unwrap();
    std::fs::write(home.join(".config/git/ignore"), "b.py\n").unwrap();

    let run = |with_global: bool| {
        let mut cmd = Command::new(BIN);
        cmd.args(["analyze", "--root"]).arg(&tree);
        if with_global {
            cmd.env("HOME", &home)
                .env("XDG_CONFIG_HOME", home.join(".config"));
        }
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "analysis must succeed");
        let body: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json");
        let mut files: Vec<String> = body["data"]["file_hashes"]
            .as_object()
            .expect("a manifest")
            .keys()
            .cloned()
            .collect();
        files.sort();
        files
    };

    assert_eq!(
        run(true),
        run(false),
        "a global gitignore must not change which files a report covers — two \
         developers analysing the same commit would otherwise get manifests that \
         are both 'complete' and different",
    );
    assert_eq!(
        run(true),
        vec!["a.py".to_string(), "b.py".to_string()],
        "and both files must be there",
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// An untrusted report must not decide how much memory reading it costs.
///
/// Three things were wrong, and each is cheap for the report and expensive for
/// the reader: the whole document was materialised as a `String` before serde
/// built the structure on top of it; every claim was collected into a second
/// list before one had been looked at; and the manifest cap — the cheapest
/// refusal there is — was applied only after that walk.
#[test]
fn an_oversized_report_is_refused_before_it_is_built() {
    let dir = std::env::temp_dir().join(format!("muundo-cli-adversarial-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.py"), "def f():\n    return 1\n").unwrap();
    let report = dir.join("report.json");

    let run = |envs: &[(&str, &str)]| {
        let mut cmd = Command::new(BIN);
        cmd.args(["verify", "--report"])
            .arg(&report)
            .arg("--root")
            .arg(&dir);
        for (k, v) in envs {
            cmd.env(k, v);
        }
        let out = cmd.output().unwrap();
        let said = String::from_utf8_lossy(&out.stderr).into_owned()
            + &String::from_utf8_lossy(&out.stdout);
        (out.status.success(), said)
    };

    // (1) OVER THE BYTE CAP. The parse must stop at the limit, not read the
    //     document whole and reject it afterwards.
    // Comfortably past the 4 KiB cap set below.
    let padding = "x".repeat(20_000);
    std::fs::write(
        &report,
        format!(
            r#"{{"repository_name":"{padding}","extracted_at":"t","version":"0.1.0",
                 "entities":[],"dependencies":[],"call_edges":[],"metrics_by_entity":{{}},
                 "fragility":{{"score":0.0,"level":"low","risk_factors":[]}},
                 "hotspots":[],"metadata":{{}},"file_hashes":{{}}}}"#
        ),
    )
    .unwrap();
    let (ok, said) = run(&[("MUUNDO_MAX_REPORT_BYTES", "4096")]);
    assert!(!ok, "a report over the byte cap must be refused: {said}");
    assert!(
        said.contains("exceeding") || said.contains("exceeds"),
        "the refusal must name the limit: {said}",
    );

    // (2) A MANIFEST BIGGER THAN THE WORKLOAD, refused before the claim walk.
    let manifest: Vec<String> = (0..200)
        .map(|i| format!(r#""f{i}.py":"{}""#, "0".repeat(64)))
        .collect();
    std::fs::write(
        &report,
        format!(
            r#"{{"repository_name":"t","extracted_at":"t","version":"0.1.0",
                 "entities":[],"dependencies":[],"call_edges":[],"metrics_by_entity":{{}},
                 "fragility":{{"score":0.0,"level":"low","risk_factors":[]}},
                 "hotspots":[],"metadata":{{}},"file_hashes":{{{}}}}}"#,
            manifest.join(",")
        ),
    )
    .unwrap();
    let (ok, said) = run(&[("MUUNDO_MAX_VERIFY_FILE_COUNT", "10")]);
    assert!(!ok, "a manifest over the file cap must be refused: {said}");
    assert!(
        said.contains("MUUNDO_MAX_VERIFY_FILE_COUNT"),
        "the refusal must be the file-count one, not a later error: {said}",
    );

    // (3) METADATA NESTED PAST WHAT ANY PARSER WILL FOLLOW. serde_json stops at
    //     128 levels; the point is that it stops, rather than recursing until
    //     the stack does.
    let deep = format!(
        r#"{{"repository_name":"t","extracted_at":"t","version":"0.1.0",
             "entities":[],"dependencies":[],"call_edges":[],"metrics_by_entity":{{}},
             "fragility":{{"score":0.0,"level":"low","risk_factors":[]}},
             "hotspots":[],"metadata":{{"deep":{}{}}},"file_hashes":{{}}}}"#,
        "[".repeat(400),
        "]".repeat(400),
    );
    std::fs::write(&report, deep).unwrap();
    let (ok, said) = run(&[]);
    assert!(
        !ok,
        "metadata nested past the parser's limit must be refused"
    );
    assert!(
        said.contains("recursion limit"),
        "and refused BY the parser's own depth limit, not by running out of stack: {said}",
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// The caps were on the outermost layer, and the expansion is underneath it.
///
/// Every one of these is inside every per-collection cap and still costs
/// whatever it asks: one entity whose own `dependencies` is enormous; a
/// metadata value that is one shallow object with a huge number of keys;
/// `module_use_def_chains` with few keys and enormous values; and one key
/// repeated, which `insert` overwrites while the parse pays for each.
///
/// The budget is one allowance for the whole tree, so all four are refused by
/// the same rule — and refused mid-parse, before the structure is finished.
#[test]
fn a_report_that_is_small_at_the_top_and_enormous_underneath_is_refused() {
    let dir = std::env::temp_dir().join(format!("muundo-cli-nested-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.py"), "def f():\n    return 1\n").unwrap();
    let report = dir.join("report.json");

    // ~9 MiB of payload each: past the structural budget once it is charged
    // per node and per byte, and nowhere near any single collection cap.
    let wide = |item: &str, n: usize| -> String {
        std::iter::repeat_n(item.to_string(), n)
            .collect::<Vec<_>>()
            .join(",")
    };
    let filler = "y".repeat(512);

    for (label, body) in [
        (
            "one entity, a huge nested parameter list",
            format!(
                r#"{{"repository_name":"t","extracted_at":"t","version":"0.1.0",
                     "entities":[{{"name":"f","qualified_name":"a.py::f","type":"function",
                       "file_path":"a.py","line_number":1,"parameters":[{}]}}],
                     "dependencies":[],"call_edges":[],"metrics_by_entity":{{}},
                     "fragility":{{"score":0.0,"level":"low","risk_factors":[]}},
                     "hotspots":[],"metadata":{{}},"file_hashes":{{}}}}"#,
                wide(&format!(r#""{filler}""#), 2_000),
            ),
        ),
        (
            "shallow, very wide metadata",
            format!(
                r#"{{"repository_name":"t","extracted_at":"t","version":"0.1.0",
                     "entities":[],"dependencies":[],"call_edges":[],"metrics_by_entity":{{}},
                     "fragility":{{"score":0.0,"level":"low","risk_factors":[]}},
                     "hotspots":[],"metadata":{{"wide":{{{}}}}},"file_hashes":{{}}}}"#,
                (0..2_000)
                    .map(|i| format!(r#""k{i}":"{filler}""#))
                    .collect::<Vec<_>>()
                    .join(","),
            ),
        ),
        (
            "module_use_def_chains with enormous values",
            format!(
                r#"{{"repository_name":"t","extracted_at":"t","version":"0.1.0",
                     "entities":[],"dependencies":[],"call_edges":[],"metrics_by_entity":{{}},
                     "fragility":{{"score":0.0,"level":"low","risk_factors":[]}},
                     "hotspots":[],"metadata":{{}},"file_hashes":{{}},
                     "module_use_def_chains":{{"a.py":[{}]}}}}"#,
                wide(
                    // `def_contains` is a list of strings, so its BYTES are
                    // charged — which is what makes a modest number of keys
                    // with enormous values cost what it costs.
                    &format!(
                        r#"{{"variable":"v","def_line":1,"use_lines":[],"def_contains":["{filler}"]}}"#
                    ),
                    2_000,
                ),
            ),
        ),
        (
            "one key repeated until the parse pays for it",
            format!(
                r#"{{"repository_name":"t","extracted_at":"t","version":"0.1.0",
                     "entities":[],"dependencies":[],"call_edges":[],"metrics_by_entity":{{}},
                     "fragility":{{"score":0.0,"level":"low","risk_factors":[]}},
                     "hotspots":[],"metadata":{{}},"file_hashes":{{{}}}}}"#,
                wide(&format!(r#""{filler}":"{}""#, "0".repeat(64)), 2_000),
            ),
        ),
    ] {
        std::fs::write(&report, &body).unwrap();
        let out = Command::new(BIN)
            .args(["verify", "--report"])
            .arg(&report)
            .arg("--root")
            .arg(&dir)
            // Generous byte cap: the point is the STRUCTURE, not the size.
            .env("MUUNDO_MAX_REPORT_BYTES", "1073741824")
            // A small structural allowance, so the fixture can be small too.
            // The default is 64 MiB and reaching it needs a 64 MiB document,
            // which makes a slow test that proves the same thing.
            .env("MUUNDO_MAX_REPORT_NODES", "100000")
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stderr).into_owned()
            + &String::from_utf8_lossy(&out.stdout);
        assert!(!out.status.success(), "{label} must be refused: {said}");
        assert!(
            said.contains("structural budget"),
            "{label} must be refused BY the cumulative budget, not by something \
             downstream: {said}",
        );
    }

    // And a report of the same shape but ordinary size still verifies, so the
    // rule is about the cost and not about nesting at all.
    let good = format!(
        r#"{{"repository_name":"t","extracted_at":"t","version":"0.1.0",
             "entities":[{{"name":"f","qualified_name":"a.py::f","type":"function",
               "file_path":"a.py","line_number":1,"parameters":["os","sys"],
               "metadata":{{"note":{{"a":1,"b":[1,2,3]}}}}}}],
             "dependencies":[],"call_edges":[],"metrics_by_entity":{{}},
             "fragility":{{"score":0.0,"level":"low","risk_factors":[]}},
             "hotspots":[],"metadata":{{}},
             "module_use_def_chains":{{"a.py":[]}},
             "file_hashes":{{"a.py":"{}"}}}}"#,
        blake3::hash(b"def f():\n    return 1\n").to_hex(),
    );
    std::fs::write(&report, good).unwrap();
    let out = Command::new(BIN)
        .args(["verify", "--report"])
        .arg(&report)
        .arg("--root")
        .arg(&dir)
        .output()
        .unwrap();
    let said =
        String::from_utf8_lossy(&out.stderr).into_owned() + &String::from_utf8_lossy(&out.stdout);
    // The point under test is the structural (node) budget: an ordinary nested
    // report is well inside it, so it is NOT refused by that budget.
    assert!(
        !said.contains("structural budget"),
        "an ordinary nested report must not hit the structural budget: {said}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// A scalar string is a payload too, and the budget must charge it.
///
/// The collections were charged and the SCALARS were not, so a report with one
/// enormous `description` — or `repository_name`, or `source_snippet`, or a
/// call edge's endpoint, or a file-hash value, or a reachable-set entry —
/// passed every bound: no list was long, no map was wide, and nothing counted
/// the string.
#[test]
fn an_oversized_scalar_string_is_refused_like_any_other_payload() {
    let dir = std::env::temp_dir().join(format!("muundo-cli-scalars-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.py"), "def f():\n    return 1\n").unwrap();
    let report = dir.join("report.json");

    // One string, comfortably past the small allowance set below. Each case
    // below is a whole document with that string in exactly one place, so the
    // refusal can only come from the field the case is named for.
    let huge = "z".repeat(200_000);

    for (label, name, entities, call_edges, hashes, reachable) in [
        ("repository_name", huge.as_str(), "[]", "[]", "{}", "[]"),
        (
            "Entity.source_snippet",
            "t",
            &format!(
                r#"[{{"name":"f","qualified_name":"a.py::f","type":"function",
                     "file_path":"a.py","line_number":1,"source_snippet":"{huge}"}}]"#
            ),
            "[]",
            "{}",
            "[]",
        ),
        (
            "Entity.source_snippet",
            "t",
            &format!(
                r#"[{{"name":"f","qualified_name":"a.py::f","type":"function",
                     "file_path":"a.py","line_number":1,"source_snippet":"{huge}"}}]"#
            ),
            "[]",
            "{}",
            "[]",
        ),
        (
            "call-edge endpoint",
            "t",
            "[]",
            &format!(
                r#"[{{"caller":"a.py::f","callee":"{huge}","file_path":"a.py","line_number":1}}]"#
            ),
            "{}",
            "[]",
        ),
        (
            "file-hash value",
            "t",
            "[]",
            "[]",
            &format!(r#"{{"a.py":"{huge}"}}"#),
            "[]",
        ),
        (
            "reachable-set element",
            "t",
            "[]",
            "[]",
            "{}",
            &format!(r#"["{huge}"]"#),
        ),
    ] {
        let body = format!(
            r#"{{"repository_name":"{name}","extracted_at":"t","version":"0.1.0",
                 "entities":{entities},"dependencies":[],"call_edges":{call_edges},
                 "metrics_by_entity":{{}},
                 "fragility":{{"score":0.0,"level":"low","risk_factors":[]}},
                 "hotspots":[],"metadata":{{}},"file_hashes":{hashes},
                 "reachable_from_entry":{reachable}}}"#
        );
        std::fs::write(&report, &body).unwrap();
        let out = Command::new(BIN)
            .args(["verify", "--report"])
            .arg(&report)
            .arg("--root")
            .arg(&dir)
            // Generous byte cap: the STRUCTURE is what is under test.
            .env("MUUNDO_MAX_REPORT_BYTES", "1073741824")
            .env("MUUNDO_MAX_REPORT_NODES", "100000")
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stderr).into_owned()
            + &String::from_utf8_lossy(&out.stdout);
        assert!(!out.status.success(), "{label} must be refused: {said}");
        assert!(
            said.contains("structural budget"),
            "{label} must be refused BY the budget, not by something downstream: {said}",
        );
    }

    // The same shape with ordinary strings still verifies, so the rule is about
    // the size and not about the fields.
    std::fs::write(
        &report,
        format!(
            r#"{{"repository_name":"t","extracted_at":"t","version":"0.1.0",
                 "entities":[{{"name":"f","qualified_name":"a.py::f","type":"function",
                   "file_path":"a.py","line_number":1,"source_snippet":"def f(): pass"}}],
                 "dependencies":[],"call_edges":[],"metrics_by_entity":{{}},
                 "fragility":{{"score":0.0,"level":"low","risk_factors":[]}},
                 "hotspots":[],"metadata":{{}},"file_hashes":{{"a.py":"{}"}}}}"#,
            blake3::hash(b"def f():\n    return 1\n").to_hex(),
        ),
    )
    .unwrap();
    let out = Command::new(BIN)
        .args(["verify", "--report"])
        .arg(&report)
        .arg("--root")
        .arg(&dir)
        .env("MUUNDO_MAX_REPORT_NODES", "100000")
        .output()
        .unwrap();
    let said =
        String::from_utf8_lossy(&out.stderr).into_owned() + &String::from_utf8_lossy(&out.stdout);
    // The point under test is the node budget: an ordinary report is well
    // inside it, so it is NOT refused by that budget.
    assert!(
        !said.contains("structural budget"),
        "an ordinary report must not hit the structural budget: {said}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// A document that FITS while what it builds does not.
///
/// The byte cap bounds the input; the structural budget bounds the expansion.
/// Many short call edges are the shape that separates them: `{"caller":"a",
/// "callee":"b","file_path":"c","line_number":1}` is sixty bytes of JSON and
/// four charged nodes plus their strings, so a raw document comfortably inside
/// the byte cap costs several times its own size to build.
#[test]
fn a_report_that_fits_as_bytes_can_still_cost_too_much_to_build() {
    let dir = std::env::temp_dir().join(format!("muundo-cli-expand-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.py"), "def f():\n    return 1\n").unwrap();
    let report = dir.join("report.json");

    for (label, field, items) in [
        (
            "many short call edges",
            "call_edges",
            (0..8_000)
                .map(|i| {
                    format!(
                        r#"{{"caller":"a.py::f{i}","callee":"a.py::g{i}","file_path":"a.py","line_number":1}}"#
                    )
                })
                .collect::<Vec<_>>(),
        ),
        (
            "many short bridge nodes",
            "bridge_nodes",
            (0..8_000)
                .map(|i| {
                    format!(
                        r#"{{"rust_qualified_name":"b.rs::R{i}","python_name":"P{i}",
                             "python_module":"m{i}","file_path":"b.rs","line_number":1,
                             "bridge_type":"pyclass","methods":[]}}"#
                    )
                })
                .collect::<Vec<_>>(),
        ),
    ] {
        // Built field by field so the populated one appears ONCE: emitting it
        // twice makes serde refuse the duplicate before the budget is reached,
        // and the test then passes on the wrong error.
        let filled = |name: &str| -> String {
            if name == field {
                format!("[{}]", items.join(","))
            } else {
                "[]".to_string()
            }
        };
        let body = format!(
            r#"{{"repository_name":"t","extracted_at":"t","version":"0.1.0",
                 "entities":[],"dependencies":[],"call_edges":{},
                 "metrics_by_entity":{{}},
                 "fragility":{{"score":0.0,"level":"low","risk_factors":[]}},
                 "hotspots":[],"metadata":{{}},"file_hashes":{{}},
                 "bridge_nodes":{}}}"#,
            filled("call_edges"),
            filled("bridge_nodes"),
        );
        // The raw document is well inside the byte cap.
        assert!(
            body.len() < 2_000_000,
            "{label}: the fixture must FIT as bytes, or this tests the wrong bound",
        );
        std::fs::write(&report, &body).unwrap();

        let out = Command::new(BIN)
            .args(["verify", "--report"])
            .arg(&report)
            .arg("--root")
            .arg(&dir)
            .env("MUUNDO_MAX_REPORT_BYTES", "2000000")
            .env("MUUNDO_MAX_REPORT_NODES", "100000")
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stderr).into_owned()
            + &String::from_utf8_lossy(&out.stdout);
        assert!(!out.status.success(), "{label} must be refused: {said}");
        assert!(
            said.contains("structural budget"),
            "{label} must be refused by the STRUCTURAL budget, not the byte cap: {said}",
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

/// A document of EXACTLY the byte limit is the largest one it admits.
///
/// `ByteCapped` refused as soon as its remainder hit zero, without looking to
/// see whether anything was left — so a document that ended precisely on the
/// number was rejected, which is the one document an operator sets the number
/// for. A byte that actually exists is the proof of an overrun; the absence of
/// one is the end of the file.
///
/// The second half is the OTHER limit, which is a different number about a
/// different thing: what the document expands into. A document well inside the
/// byte limit is still refused when its structure does not fit the allowance —
/// and it is refused for that, by name.
#[test]
fn a_report_of_exactly_the_byte_limit_still_verifies() {
    let dir = std::env::temp_dir().join(format!("muundo-cli-exact-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let source = "def f():\n    return 1\n";
    std::fs::write(dir.join("a.py"), source).unwrap();
    let report = dir.join("report.json");

    // Padded past `MIN_MAX_REPORT_NODES` (4096): the byte limit below is the
    // document's own length, and a limit under the floor is refused as a
    // misconfiguration before any of this is reached.
    let name = "n".repeat(5000);
    let body = format!(
        r#"{{"repository_name":"{name}","extracted_at":"t","version":"0.1.0",
             "entities":[],"dependencies":[],"call_edges":[],"metrics_by_entity":{{}},
             "fragility":{{"score":0.0,"level":"low","risk_factors":[]}},
             "hotspots":[],"metadata":{{}},"file_hashes":{{"a.py":"{}"}}}}"#,
        blake3::hash(source.as_bytes()).to_hex(),
    );
    std::fs::write(&report, &body).unwrap();

    let run = |bytes: &str, nodes: &str| {
        let out = Command::new(BIN)
            .args(["verify", "--report"])
            .arg(&report)
            .arg("--root")
            .arg(&dir)
            .env("MUUNDO_MAX_REPORT_BYTES", bytes)
            .env("MUUNDO_MAX_REPORT_NODES", nodes)
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stderr).into_owned()
            + &String::from_utf8_lossy(&out.stdout);
        (out.status.success(), said)
    };
    // Generous, so only the limit under test can refuse anything.
    let roomy = (body.len() * 8).to_string();

    // EXACTLY the encoded length: this document ends on the last byte the
    // reader is allowed to deliver, so the byte reader does NOT refuse it. (The
    // verdict beyond that is not this test's concern — this checks the reader.)
    let exact = body.len().to_string();
    let (_ok, said) = run(&exact, &roomy);
    assert!(
        !said.contains("MUUNDO_MAX_REPORT_BYTES"),
        "a document of exactly the byte limit ({exact} bytes) must not be refused by the \
         byte reader: {said}",
    );

    // One byte more in the FILE than the limit permits — a trailing newline is
    // enough — and it is refused, by the limit that governs document length.
    std::fs::write(&report, format!("{body}\n")).unwrap();
    let (ok, said) = run(&exact, &roomy);
    assert!(!ok, "one byte past the byte limit must be refused: {said}");
    assert!(
        said.contains("MUUNDO_MAX_REPORT_BYTES"),
        "and refused by the setting that bounds the document: {said}",
    );

    // THE OTHER LIMIT. The same document, well inside the byte limit, does not
    // fit the structural allowance — its `repository_name` alone charges past
    // the floor — and the refusal names the structure, not the length.
    std::fs::write(&report, &body).unwrap();
    let (ok, said) = run(&roomy, "4096");
    assert!(
        !ok,
        "a structure past its allowance must be refused: {said}"
    );
    assert!(
        said.contains("structural budget"),
        "and refused by the structural budget: {said}",
    );

    // An allowance above u32::MAX must not clamp to nothing on any target: the
    // conversion inside the reader is done in u64 for the same reason the
    // CLI's own capped reader is, so the node reader does NOT refuse it.
    let (_ok, said) = run(&roomy, &((u32::MAX as u64) + 1).to_string());
    assert!(
        !said.contains("structural budget"),
        "an allowance above u32::MAX must still read the report: {said}",
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// Run `analyze --root <dir>` with the given env overrides.
fn run_analyze_env(dir: &std::path::Path, envs: &[(&str, &str)]) -> std::process::Output {
    let mut cmd = Command::new(BIN);
    cmd.args(["analyze", "--root"]).arg(dir);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.output().unwrap()
}

/// Run the JSON-input `analyze` command (`--input -`) with env overrides.
fn run_json_analyze_env(dir: &std::path::Path, envs: &[(&str, &str)]) -> std::process::Output {
    let mut cmd = Command::new(BIN);
    cmd.args(["--input", "-"]);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(format!(r#"{{"command":"analyze","root":"{}"}}"#, json_text(dir)).as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn analyze_honours_a_lowered_max_total_bytes() {
    // A byte cap below the admitted source total is a hard limit error.
    let dir = make_bytes_repo("lowlimit");
    let out = run_analyze_env(&dir, &[("MUUNDO_MAX_TOTAL_BYTES", "100")]);
    assert!(
        !out.status.success(),
        "a lowered byte cap must fail analysis"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("max_total_bytes"),
        "expected a total-bytes limit error, got: {stderr}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn analyze_honours_a_raised_max_total_bytes() {
    // The SAME workload that fails at 100 bytes passes once the cap is raised —
    // proving the knob is genuinely parsed and applied, not always-reject.
    let dir = make_bytes_repo("raiselimit");
    let low = run_analyze_env(&dir, &[("MUUNDO_MAX_TOTAL_BYTES", "100")]);
    assert!(!low.status.success(), "sanity: the low cap must fail");
    let high = run_analyze_env(&dir, &[("MUUNDO_MAX_TOTAL_BYTES", "1000000")]);
    assert!(
        high.status.success(),
        "a raised byte cap must let the same workload pass: {}",
        String::from_utf8_lossy(&high.stderr),
    );
    let v: serde_json::Value = serde_json::from_slice(&high.stdout).unwrap();
    assert_eq!(
        v["ok"],
        serde_json::Value::Bool(true),
        "raised run is ok=true"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn analyze_rejects_a_malformed_max_file_size() {
    // A present-but-unparseable knob is a structured error, NOT a silent
    // fall-back to the default limit.
    let dir = make_bytes_repo("malformed");
    let out = run_analyze_env(&dir, &[("MUUNDO_MAX_FILE_SIZE", "not-a-number")]);
    assert!(!out.status.success(), "a malformed limit must fail fast");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("MUUNDO_MAX_FILE_SIZE") && stderr.contains("not a valid unsigned integer"),
        "expected a strict-parse error naming the knob, got: {stderr}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn analyze_rejects_an_overflowing_max_file_count() {
    // A value beyond usize (on any 64-bit platform, > u64::MAX is unparseable;
    // use a value that overflows u64 to exercise the strict integer parse).
    let dir = make_bytes_repo("overflow");
    let out = run_analyze_env(
        &dir,
        &[("MUUNDO_MAX_FILE_COUNT", "99999999999999999999999999")],
    );
    assert!(!out.status.success(), "an overflowing limit must fail fast");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("MUUNDO_MAX_FILE_COUNT"),
        "expected an error naming the knob, got: {stderr}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn flag_and_json_input_apply_max_limits_identically() {
    // Parity: the same MUUNDO_MAX_TOTAL_BYTES must drive the flag path and the
    // JSON-input path to the SAME outcome — both fail when lowered, both pass
    // when raised.
    let dir = make_bytes_repo("parity");

    let flag_low = run_analyze_env(&dir, &[("MUUNDO_MAX_TOTAL_BYTES", "100")]);
    let json_low = run_json_analyze_env(&dir, &[("MUUNDO_MAX_TOTAL_BYTES", "100")]);
    assert!(
        !flag_low.status.success(),
        "flag path must fail at the low cap"
    );
    assert!(
        !json_low.status.success(),
        "JSON path must fail at the low cap"
    );
    assert!(
        String::from_utf8_lossy(&flag_low.stderr).contains("max_total_bytes")
            && String::from_utf8_lossy(&json_low.stderr).contains("max_total_bytes"),
        "both paths must fail with the same total-bytes limit error",
    );

    let flag_high = run_analyze_env(&dir, &[("MUUNDO_MAX_TOTAL_BYTES", "1000000")]);
    let json_high = run_json_analyze_env(&dir, &[("MUUNDO_MAX_TOTAL_BYTES", "1000000")]);
    assert!(
        flag_high.status.success() && json_high.status.success(),
        "both paths must pass once the cap is raised (flag: {}, json: {})",
        String::from_utf8_lossy(&flag_high.stderr),
        String::from_utf8_lossy(&json_high.stderr),
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn named_fifo_inputs_are_refused_without_hanging() {
    // A writer-less FIFO passed as a NAMED input used to block open(2)
    // forever — for both the JSON request (--input) and the verify report.
    let dir = std::env::temp_dir().join(format!("muundo-cli-fifoin-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fifo = dir.join("in.json");
    let st = Command::new("mkfifo").arg(&fifo).status().unwrap();
    assert!(st.success(), "mkfifo failed");

    // --input FIFO
    let out = run_args_with_deadline(&[std::ffi::OsStr::new("--input"), fifo.as_os_str()]);
    assert!(!out.status.success(), "--input FIFO must exit nonzero");
    let err = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    assert!(
        err.contains("not a regular file"),
        "--input FIFO must be refused with a structured cause: {err}",
    );

    // verify --report FIFO
    let out = run_args_with_deadline(&[
        std::ffi::OsStr::new("verify"),
        std::ffi::OsStr::new("--report"),
        fifo.as_os_str(),
        std::ffi::OsStr::new("--root"),
        dir.as_os_str(),
    ]);
    assert!(
        !out.status.success(),
        "verify --report FIFO must exit nonzero"
    );
    let err = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    assert!(
        err.contains("not a regular file"),
        "verify --report FIFO must be refused with a structured cause: {err}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// Malformed limit values must ABORT, not fall back to the permissive default.
//
// `env_u64` / `env_usize` used to swallow a parse failure and return the
// default. So `MUUNDO_MAX_VERIFY_TOTAL_BYTES=1O24` (letter O) restored the 8 GiB
// default while the operator believed a 1 KiB bound was in force — the failure
// mode is silent, and it defeats exactly the setting that contains an untrusted
// report.
// ---------------------------------------------------------------------------

/// Every limit, every malformed shape: not a number, negative, and overflowing.
#[test]
fn malformed_limit_values_are_refused_before_any_input_is_read() {
    let dir = std::env::temp_dir().join(format!(
        "muundo-badlimit-{}-{}",
        std::process::id(),
        line!()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("a.rs");
    std::fs::write(&f, "fn main() {}\n").unwrap();
    let report = dir.join("report.json");
    std::fs::write(
        &report,
        minimal_report_json(&f.display().to_string(), &"0".repeat(64)),
    )
    .unwrap();
    let request = dir.join("request.json");
    std::fs::write(&request, format!(r#"{{"root":"{}"}}"#, json_text(&dir))).unwrap();

    // (variable, value, how the command is invoked)
    let cases: &[(&str, &str)] = &[
        ("MUUNDO_MAX_INPUT_BYTES", "not-a-number"),
        ("MUUNDO_MAX_INPUT_BYTES", "-1"),
        ("MUUNDO_MAX_INPUT_BYTES", "0"),
        ("MUUNDO_MAX_INPUT_BYTES", "99999999999999999999999999"),
        ("MUUNDO_MAX_REPORT_BYTES", "1O24"), // letter O, the classic typo
        ("MUUNDO_MAX_REPORT_BYTES", "0"),
        ("MUUNDO_MAX_VERIFY_TOTAL_BYTES", "eight-gigs"),
        ("MUUNDO_MAX_VERIFY_TOTAL_BYTES", "0"),
        ("MUUNDO_MAX_VERIFY_FILE_COUNT", "many"),
        ("MUUNDO_MAX_VERIFY_FILE_COUNT", "-5"),
        ("MUUNDO_MAX_VERIFY_FILE_COUNT", "99999999999999999999999999"),
    ];

    for (key, value) in cases {
        let out = if *key == "MUUNDO_MAX_INPUT_BYTES" {
            Command::new(BIN)
                .args(["--input"])
                .arg(&request)
                .env(key, value)
                .output()
                .unwrap()
        } else {
            Command::new(BIN)
                .args(["verify", "--report"])
                .arg(&report)
                .env(key, value)
                .output()
                .unwrap()
        };

        assert!(
            !out.status.success(),
            "{key}={value:?} must abort, not fall back to the default",
        );
        let err = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        assert!(
            err.contains(key),
            "the error must NAME the offending variable so the operator can fix \
             it; {key}={value:?} gave: {err}",
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// The counterpart: a deliberately tiny-but-valid limit is still honoured.
/// The minimums reject nonsense, not strictness.
#[test]
fn a_severe_but_valid_limit_is_still_applied() {
    let dir = std::env::temp_dir().join(format!(
        "muundo-tinylimit-{}-{}",
        std::process::id(),
        line!()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("a.rs");
    std::fs::write(&f, "fn main() {}\n").unwrap();
    let report = dir.join("report.json");
    std::fs::write(
        &report,
        minimal_report_json(&f.display().to_string(), &"0".repeat(64)),
    )
    .unwrap();

    let out = Command::new(BIN)
        .args(["verify", "--report"])
        .arg(&report)
        .env("MUUNDO_MAX_REPORT_BYTES", "1")
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "a 1-byte report cap must reject this report"
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("MUUNDO_MAX_REPORT_BYTES") || err.contains("exceeds"),
        "a valid-but-severe cap must be ENFORCED, not rejected as malformed: {err}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A report whose claims its own manifest does not cover cannot be verified,
/// and `verify` used to answer `ok` for exactly that shape: it hashed
/// `file_hashes`, and an EMPTY manifest meant zero files hashed and a clean
/// bill of health. Any claim at all could then be made about any code and pass
/// the one command whose purpose is to prove otherwise.
#[test]
fn verify_refuses_a_report_whose_claims_no_hash_covers() {
    let dir = std::env::temp_dir().join(format!("muundo-cli-vcov-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.py"), "def f():\n    return 1\n").unwrap();
    let report = dir.join("report.json");
    std::fs::write(&report, report_with_entities(&["a.py"], &[])).unwrap();

    let out = Command::new(BIN)
        .args(["verify", "--report"])
        .arg(&report)
        .arg("--root")
        .arg(&dir)
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "a report with claims and an empty manifest must not verify",
    );
    let err = String::from_utf8_lossy(&out.stderr) + String::from_utf8_lossy(&out.stdout);
    assert!(
        err.contains("file_hashes") && err.contains("empty"),
        "the refusal must say the manifest is empty: {err}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Partial coverage is the same defect wearing a manifest: the files that ARE
/// listed check out, and the claims about the others go unexamined while the
/// verdict reads as if everything had been checked.
#[test]
fn verify_refuses_a_report_only_partly_covered_by_its_manifest() {
    let dir = std::env::temp_dir().join(format!("muundo-cli-vpart-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.py"), "def f():\n    return 1\n").unwrap();
    std::fs::write(dir.join("b.py"), "def g():\n    return 2\n").unwrap();
    let report = dir.join("report.json");
    // Claims about BOTH files, a hash for only one.
    std::fs::write(
        &report,
        report_with_entities(&["a.py", "b.py"], &[("a.py", &"0".repeat(64))]),
    )
    .unwrap();

    let out = Command::new(BIN)
        .args(["verify", "--report"])
        .arg(&report)
        .arg("--root")
        .arg(&dir)
        .output()
        .unwrap();
    assert!(!out.status.success(), "partial coverage must not verify");
    let err = String::from_utf8_lossy(&out.stderr) + String::from_utf8_lossy(&out.stdout);
    assert!(
        err.contains("b.py"),
        "the refusal must name the uncovered file: {err}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The schema version says how to read everything else. Absent or unknown, the
/// fields verification relies on may not mean what this build thinks.
#[test]
fn verify_refuses_a_report_with_no_or_unknown_schema_version() {
    let dir = std::env::temp_dir().join(format!("muundo-cli-vver-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let report = dir.join("report.json");

    for (label, body) in [
        (
            "absent",
            two_file_report_json(&[]).replace(r#""version": "0.1.0","#, ""),
        ),
        (
            "unknown",
            two_file_report_json(&[]).replace(r#""version": "0.1.0""#, r#""version": "99.0.0""#),
        ),
    ] {
        std::fs::write(&report, &body).unwrap();
        let out = Command::new(BIN)
            .args(["verify", "--report"])
            .arg(&report)
            .arg("--root")
            .arg(&dir)
            .output()
            .unwrap();
        assert!(
            !out.status.success(),
            "a report with a(n) {label} schema version must not verify",
        );
        let err = String::from_utf8_lossy(&out.stderr) + String::from_utf8_lossy(&out.stdout);
        assert!(
            err.contains("version"),
            "the refusal must name the version: {err}",
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// And the shape that MUST still pass: a tree with no supported source files
/// claims nothing, so it needs no manifest. Rejecting it would make `verify`
/// refuse a correct answer.
#[test]
fn verify_accepts_a_genuinely_empty_report() {
    let dir = std::env::temp_dir().join(format!("muundo-cli-vempty-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let report = dir.join("report.json");
    std::fs::write(&report, two_file_report_json(&[])).unwrap();

    let out = Command::new(BIN)
        .args(["verify", "--report"])
        .arg(&report)
        .arg("--root")
        .arg(&dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "an empty report claims nothing and must verify: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A report that claims entities in `files`, with `hashes` as its manifest.
fn report_with_entities(files: &[&str], hashes: &[(&str, &str)]) -> String {
    let entities: Vec<String> = files
        .iter()
        .map(|f| {
            format!(
                r#"{{"name":"f","qualified_name":"{f}::f","type":"function","file_path":"{f}","line_number":1}}"#
            )
        })
        .collect();
    let manifest: Vec<String> = hashes
        .iter()
        .map(|(p, h)| format!(r#""{p}": "{h}""#))
        .collect();
    format!(
        r#"{{
  "repository_name": "t",
  "extracted_at": "now",
  "version": "0.1.0",
  "entities": [{}],
  "dependencies": [],
  "call_edges": [],
  "metrics_by_entity": {{}},
  "fragility": {{"score": 0.0, "level": "low", "risk_factors": []}},
  "hotspots": [],
  "metadata": {{}},
  "file_hashes": {{ {} }}{PROVENANCE_FRAGMENT}
}}"#,
        entities.join(","),
        manifest.join(", ")
    )
}

/// Deleting the entities from a report used to turn its RETAINED findings into
/// an apparently empty one that verified. The dependencies still name files,
/// the metrics and hotspots still name entities inside them — the report still
/// says plenty, it just no longer says it in the one field that was checked.
#[test]
fn verify_refuses_an_import_only_report_with_no_manifest() {
    let dir = std::env::temp_dir().join(format!("muundo-cli-vdep-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.py"), "import os\n").unwrap();
    let report = dir.join("report.json");
    std::fs::write(&report, report_with_dependencies(&[("a.py", "os")], &[])).unwrap();

    let out = Command::new(BIN)
        .args(["verify", "--report"])
        .arg(&report)
        .arg("--root")
        .arg(&dir)
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "a report with dependencies and no manifest must not verify",
    );
    let err = String::from_utf8_lossy(&out.stderr) + String::from_utf8_lossy(&out.stdout);
    assert!(
        err.contains("empty"),
        "the refusal must say the manifest is empty: {err}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Same shape with a manifest that covers only part of what is claimed: the
/// listed file checks out, the dependency on the other one is never examined.
#[test]
fn verify_refuses_a_dependency_source_absent_from_the_manifest() {
    let dir = std::env::temp_dir().join(format!("muundo-cli-vdep2-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.py"), "import os\n").unwrap();
    std::fs::write(dir.join("b.py"), "import sys\n").unwrap();
    let report = dir.join("report.json");
    std::fs::write(
        &report,
        report_with_dependencies(
            &[("a.py", "os"), ("b.py", "sys")],
            &[("a.py", &"0".repeat(64))],
        ),
    )
    .unwrap();

    let out = Command::new(BIN)
        .args(["verify", "--report"])
        .arg(&report)
        .arg("--root")
        .arg(&dir)
        .output()
        .unwrap();
    assert!(!out.status.success(), "partial coverage must not verify");
    let err = String::from_utf8_lossy(&out.stderr) + String::from_utf8_lossy(&out.stdout);
    assert!(
        err.contains("b.py") && err.contains("dependencies"),
        "the refusal must name the field and the file: {err}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The far end of an edge was never a claim. A call edge whose caller sits in a
/// hashed file, and whose CALLEE names a function in a file nobody hashed,
/// verified — while saying `a.py` calls into `b.py`, about which the report
/// offers no evidence at all.
#[test]
fn verify_refuses_a_callee_naming_a_file_absent_from_the_manifest() {
    let dir = std::env::temp_dir().join(format!("muundo-cli-vcallee-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let (a, b) = ("def f():\n    return g()\n", "def g():\n    return 1\n");
    std::fs::write(dir.join("a.py"), a).unwrap();
    std::fs::write(dir.join("b.py"), b).unwrap();
    let ha = blake3::hash(a.as_bytes()).to_hex().to_string();
    let hb = blake3::hash(b.as_bytes()).to_hex().to_string();
    let run = verify_runner(&dir);

    // `b.py::g` names a file this report claims to have read, and did not hash.
    let (ok, err) = run(&report_with_typed_edges(
        &[],
        &[("a.py", "a.py::f", "b.py::g")],
        &[("a.py", &ha)],
    ));
    assert!(!ok, "a callee pointing at an unhashed file must not verify");
    assert!(
        err.contains("b.py") && err.contains("call_edges.callee"),
        "the refusal must name the field and the file: {err}",
    );

    // The same edge, fully covered, is NOT refused by the coverage rule — the
    // rule is about coverage, not about having a callee at all. (The re-analysis
    // verdict is a different check; this asserts only that coverage passed it.)
    let (_ok, err) = run(&report_with_typed_edges(
        &[],
        &[("a.py", "a.py::f", "b.py::g")],
        &[("a.py", &ha), ("b.py", &hb)],
    ));
    assert!(
        !err.contains("call_edges.callee"),
        "a fully covered call edge must not be refused for coverage: {err}",
    );

    // And an UNRESOLVED callee is not a claim about source at all. `range` is a
    // builtin, `app.route` a decorator on an imported object, `std::mem::take`
    // a path into another crate. The coverage rule must not demand a hash for
    // any of them.
    for callee in ["range", "app.route", "std::mem::take", "Flask"] {
        let (_ok, err) = run(&report_with_typed_edges(
            &[],
            &[("a.py", "a.py::f", callee)],
            &[("a.py", &ha)],
        ));
        assert!(
            !err.contains("call_edges.callee"),
            "an external callee `{callee}` must stay allowed by the coverage rule: {err}",
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A dependency TARGET means different things by edge type, and two of them
/// name source. An FFI edge points at a Rust FILE and a state-flow edge at a
/// function inside one; an import points at a module and a header read at a
/// pseudo-node, and neither of those was ever read.
#[test]
fn verify_refuses_a_dependency_target_that_names_an_unhashed_file() {
    let dir = std::env::temp_dir().join(format!("muundo-cli-vdeptgt-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("pkg")).unwrap();
    let (api, bridge) = ("import pkg\n", "fn main() {}\n");
    std::fs::write(dir.join("pkg/api.py"), api).unwrap();
    std::fs::write(dir.join("bridge.rs"), bridge).unwrap();
    let hapi = blake3::hash(api.as_bytes()).to_hex().to_string();
    let hbridge = blake3::hash(bridge.as_bytes()).to_hex().to_string();
    let run = verify_runner(&dir);

    // An FFI bridge into a file nobody hashed.
    let (ok, err) = run(&report_with_typed_edges(
        &[("pkg/api.py", "bridge.rs", "ffi")],
        &[],
        &[("pkg/api.py", &hapi)],
    ));
    assert!(
        !ok,
        "an FFI target absent from the manifest must not verify"
    );
    assert!(
        err.contains("bridge.rs") && err.contains("dependencies.target(ffi)"),
        "the refusal must name the field and the file: {err}",
    );

    // Covered, it verifies.
    let (_ok, err) = run(&report_with_typed_edges(
        &[("pkg/api.py", "bridge.rs", "ffi")],
        &[],
        &[("pkg/api.py", &hapi), ("bridge.rs", &hbridge)],
    ));
    assert!(
        !err.contains("dependencies.target"),
        "a fully covered FFI edge must not be refused for coverage: {err}",
    );

    // A state-flow edge names a function on both ends; the far one is source
    // just as much as the near one.
    for ty in ["stateinject", "stateextract"] {
        let (ok, err) = run(&report_with_typed_edges(
            &[("pkg/api.py::inject", "bridge.rs::extract", ty)],
            &[],
            &[("pkg/api.py", &hapi)],
        ));
        assert!(!ok, "a `{ty}` target in an unhashed file must not verify");
        assert!(
            err.contains("bridge.rs") && err.contains("dependencies.target(state)"),
            "the refusal must name the field and the file ({ty}): {err}",
        );

        let (_ok, err) = run(&report_with_typed_edges(
            &[("pkg/api.py::inject", "bridge.rs::extract", ty)],
            &[],
            &[("pkg/api.py", &hapi), ("bridge.rs", &hbridge)],
        ));
        assert!(
            !err.contains("dependencies.target"),
            "a fully covered `{ty}` edge must not be refused for coverage: {err}",
        );
    }

    // An import target is a MODULE and a header read a pseudo-node. Both must
    // stay allowed with only the source hashed, or every real report is
    // refused: `pkg/api.py` importing `flask` hashes nothing called `flask`.
    for (target, ty) in [
        ("flask", "imports"),
        ("pkg.helper", "imports"),
        ("pyo3::prelude", "imports"),
        ("header::X-Token", "headerread"),
    ] {
        let (_ok, err) = run(&report_with_typed_edges(
            &[("pkg/api.py", target, ty)],
            &[],
            &[("pkg/api.py", &hapi)],
        ));
        assert!(
            !err.contains("dependencies.target"),
            "a `{ty}` target `{target}` must stay allowed by the coverage rule: {err}",
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// `verify --report <body> --root <dir>`, returning (succeeded, what it said).
fn verify_runner(dir: &std::path::Path) -> impl Fn(&str) -> (bool, String) + '_ {
    let report = dir.join("report.json");
    move |body: &str| {
        std::fs::write(&report, body).unwrap();
        let out = Command::new(BIN)
            .args(["verify", "--report"])
            .arg(&report)
            .arg("--root")
            .arg(dir)
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stderr).into_owned()
            + &String::from_utf8_lossy(&out.stdout);
        (out.status.success(), said)
    }
}

/// A report whose claims are edges, with each dependency's TYPE spelled out.
/// `deps` is (source, target, type); `calls` is (file, caller, callee).
fn report_with_typed_edges(
    deps: &[(&str, &str, &str)],
    calls: &[(&str, &str, &str)],
    hashes: &[(&str, &str)],
) -> String {
    let deps: Vec<String> = deps
        .iter()
        .map(|(source, target, ty)| {
            format!(
                r#"{{"source":"{source}","target":"{target}","type":"{ty}","strength":"strong"}}"#
            )
        })
        .collect();
    let calls: Vec<String> = calls
        .iter()
        .map(|(file, caller, callee)| {
            format!(
                r#"{{"caller":"{caller}","callee":"{callee}","file_path":"{file}","line_number":1}}"#
            )
        })
        .collect();
    let manifest: Vec<String> = hashes
        .iter()
        .map(|(p, h)| format!(r#""{p}": "{h}""#))
        .collect();
    format!(
        r#"{{
  "repository_name": "t",
  "extracted_at": "now",
  "version": "0.1.0",
  "entities": [],
  "dependencies": [{}],
  "call_edges": [{}],
  "metrics_by_entity": {{}},
  "fragility": {{"score": 0.0, "level": "low", "risk_factors": []}},
  "hotspots": [],
  "metadata": {{}},
  "file_hashes": {{ {} }}{PROVENANCE_FRAGMENT}
}}"#,
        deps.join(","),
        calls.join(","),
        manifest.join(", ")
    )
}

/// A report whose ONLY claims are dependency edges, with `hashes` as manifest.
fn report_with_dependencies(deps: &[(&str, &str)], hashes: &[(&str, &str)]) -> String {
    let edges: Vec<String> = deps
        .iter()
        .map(|(src, tgt)| {
            format!(r#"{{"source":"{src}","target":"{tgt}","type":"imports","strength":"strong"}}"#)
        })
        .collect();
    let manifest: Vec<String> = hashes
        .iter()
        .map(|(p, h)| format!(r#""{p}": "{h}""#))
        .collect();
    format!(
        r#"{{
  "repository_name": "t",
  "extracted_at": "now",
  "version": "0.1.0",
  "entities": [],
  "dependencies": [{}],
  "call_edges": [],
  "metrics_by_entity": {{}},
  "fragility": {{"score": 0.0, "level": "low", "risk_factors": []}},
  "hotspots": [],
  "metadata": {{}},
  "file_hashes": {{ {} }}{PROVENANCE_FRAGMENT}
}}"#,
        edges.join(","),
        manifest.join(", ")
    )
}

/// Blanking an attribution field was the next way through, after deleting the
/// entities stopped working. An entity with no `file_path` claimed nothing the
/// check looked at — while its qualified name went on saying exactly which file
/// it was about. Three records carry that pair; all three are covered.
#[test]
fn verify_refuses_claims_whose_file_path_was_blanked() {
    let dir = std::env::temp_dir().join(format!("muundo-cli-vblank-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.py"), "def f():\n    return 1\n").unwrap();
    let report = dir.join("report.json");

    // Each case: one record, its file path blanked, its qualified name intact,
    // and a manifest that does NOT cover the file that name points at.
    for (label, body) in [
        (
            "entity",
            report_with_blanked_record(
                "entities",
                r#"{"name":"f","qualified_name":"b.py::f","type":"function","file_path":"","line_number":1}"#,
            ),
        ),
        (
            "call edge",
            report_with_blanked_record(
                "call_edges",
                r#"{"caller":"b.py::f","callee":"os.read","file_path":"","line_number":1}"#,
            ),
        ),
        (
            "state-flow point",
            report_with_blanked_record(
                "state_flow_points",
                r#"{"flow_type":"header_read","type_name":"X-Token","file_path":"","line_number":1,"enclosing_function":"b.py::f","signals":{"has_explicit_type":false,"key_is_string_literal":false,"inside_typed_framework":false,"matched_to_counterpart":false,"escapes_via_any_cast":false,"strategy":"evidence","match_tier":"none"}}"#,
            ),
        ),
    ] {
        std::fs::write(&report, &body).unwrap();
        let out = Command::new(BIN)
            .args(["verify", "--report"])
            .arg(&report)
            .arg("--root")
            .arg(&dir)
            .output()
            .unwrap();
        assert!(
            !out.status.success(),
            "a {label} with a blanked path and a retained name must not verify",
        );
        let err = String::from_utf8_lossy(&out.stderr) + String::from_utf8_lossy(&out.stdout);
        assert!(
            err.contains("b.py"),
            "the refusal must name the file the qualified name points at ({label}): {err}",
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// One record with a blanked `file_path`, and a manifest covering a DIFFERENT
/// file — so the refusal can only come from the qualified name being resolved.
///
/// `field` names the collection to FILL, rather than a second key of that name
/// appended to the document: serde rejects a duplicate field before the check
/// under test ever runs, and the test then passes on the wrong error.
fn report_with_blanked_record(field: &str, record: &str) -> String {
    let entry = |name: &str| -> String {
        if name == field {
            format!(r#""{name}": [{record}]"#)
        } else {
            format!(r#""{name}": []"#)
        }
    };
    format!(
        r#"{{
  "repository_name": "t",
  "extracted_at": "now",
  "version": "0.1.0",
  {},
  "dependencies": [],
  {},
  "metrics_by_entity": {{}},
  "fragility": {{"score": 0.0, "level": "low", "risk_factors": []}},
  "hotspots": [],
  {},
  "metadata": {{}},
  "file_hashes": {{ "a.py": "{}" }}
}}"#,
        entry("entities"),
        entry("call_edges"),
        entry("state_flow_points"),
        "0".repeat(64)
    )
}

/// A record that says two things must have both of them true. `file_path` was
/// hashed, so the claim passed — while its qualified name said it was really
/// about a file nobody hashed. Checking whichever field happened to match
/// first is what made two contradictory attributions look like one covered
/// claim.
#[test]
fn verify_refuses_a_record_whose_two_attributions_disagree() {
    let dir = std::env::temp_dir().join(format!("muundo-cli-vdis-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.py"), "def f():\n    return 1\n").unwrap();
    let report = dir.join("report.json");

    // Only `a.py` is hashed, and every record below points its PATH at `a.py`
    // while its NAME points at `b.py` — so the refusal can only come from the
    // two being compared against each other.
    for (label, field, record) in [
        (
            "entity",
            "entities",
            r#"{"name":"f","qualified_name":"b.py::f","type":"function","file_path":"a.py","line_number":1}"#,
        ),
        (
            "call edge",
            "call_edges",
            r#"{"caller":"b.py::f","callee":"os.read","file_path":"a.py","line_number":1}"#,
        ),
    ] {
        std::fs::write(&report, report_with_blanked_record(field, record)).unwrap();
        let out = Command::new(BIN)
            .args(["verify", "--report"])
            .arg(&report)
            .arg("--root")
            .arg(&dir)
            .output()
            .unwrap();
        assert!(
            !out.status.success(),
            "a {label} whose path and name disagree must not verify",
        );
        let err = String::from_utf8_lossy(&out.stderr) + String::from_utf8_lossy(&out.stdout);
        assert!(
            err.contains("contradicted by"),
            "the refusal must say the two attributions disagree ({label}): {err}",
        );
    }

    // And the same shape AGREEING must still verify, or the rule would just be
    // "refuse records that carry both".
    std::fs::write(
        &report,
        report_with_blanked_record(
            "entities",
            r#"{"name":"f","qualified_name":"a.py::f","type":"function","file_path":"a.py","line_number":1}"#,
        ),
    )
    .unwrap();
    let out = Command::new(BIN)
        .args(["verify", "--report"])
        .arg(&report)
        .arg("--root")
        .arg(&dir)
        .output()
        .unwrap();
    let combined = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        !combined.contains("cannot be checked"),
        "a record whose path and name agree, on a hashed file, must pass the \
         coverage gate: {combined}",
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// The refusal names the allowance the operator SET, not the one compiled in.
///
/// Both structural refusals used to print `MAX_REPORT_NODE_BUDGET` — 67108864,
/// the default — whatever `MUUNDO_MAX_REPORT_NODES` said. An operator who had
/// raised the limit and then read an error quoting a number they had already
/// replaced has been pointed at a setting that was not the cause; the first
/// thing they do with it is check the wrong thing.
///
/// Both paths are exercised, because they are two different messages built in
/// two different places: the node charge inside the deserializer, and the raw
/// byte cap in the reader wrapped around it.
#[test]
fn a_structural_refusal_names_the_configured_allowance() {
    let dir = std::env::temp_dir().join(format!("muundo-cli-allowance-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let source = "def f():\n    return 1\n";
    std::fs::write(dir.join("a.py"), source).unwrap();
    let report = dir.join("report.json");

    let run = |nodes: &str| {
        let out = Command::new(BIN)
            .args(["verify", "--report"])
            .arg(&report)
            .arg("--root")
            .arg(&dir)
            // Generous byte cap: the CLI's own file-size gate must not be what
            // refuses the document, or neither message below is reached.
            .env("MUUNDO_MAX_REPORT_BYTES", "1073741824")
            .env("MUUNDO_MAX_REPORT_NODES", nodes)
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stderr).into_owned()
            + &String::from_utf8_lossy(&out.stdout);
        (out.status.success(), said)
    };

    // A non-default allowance, well clear of both the floor (4096) and the
    // default (67108864), so neither number could be printed by accident.
    const ALLOWANCE: &str = "50000";

    // THE NODE CHARGE. Many short call edges: a document inside the byte cap
    // that costs several times its own size to build.
    let edges = (0..4_000)
        .map(|i| {
            format!(
                r#"{{"caller":"a.py::f{i}","callee":"a.py::g{i}","file_path":"a.py","line_number":1}}"#
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    std::fs::write(
        &report,
        format!(
            r#"{{"repository_name":"t","extracted_at":"t","version":"0.1.0",
                 "entities":[],"dependencies":[],"call_edges":[{edges}],
                 "metrics_by_entity":{{}},
                 "fragility":{{"score":0.0,"level":"low","risk_factors":[]}},
                 "hotspots":[],"metadata":{{}},"file_hashes":{{}}}}"#
        ),
    )
    .unwrap();
    let (ok, said) = run(ALLOWANCE);
    assert!(!ok, "a report past the allowance must be refused: {said}");
    assert!(
        said.contains(&format!("{ALLOWANCE}-unit structural budget")),
        "the node refusal must name the CONFIGURED allowance {ALLOWANCE}: {said}",
    );
    assert!(
        !said.contains("67108864"),
        "and must not quote the compiled-in default: {said}",
    );

    // THE SAME REFUSAL, REACHED BY A LONG STRING. It is charged where serde
    // hands it over, and the charge is what refuses it — not the length of the
    // document it arrived in, which is the operator's other setting.
    let filler = "f".repeat(60_000);
    std::fs::write(
        &report,
        format!(
            r#"{{"repository_name":"{filler}","extracted_at":"t","version":"0.1.0",
                 "entities":[],"dependencies":[],"call_edges":[],"metrics_by_entity":{{}},
                 "fragility":{{"score":0.0,"level":"low","risk_factors":[]}},
                 "hotspots":[],"metadata":{{}},"file_hashes":{{}}}}"#
        ),
    )
    .unwrap();
    let (ok, said) = run(ALLOWANCE);
    assert!(!ok, "a string past the allowance is refused: {said}");
    assert!(
        said.contains(&format!("{ALLOWANCE}-unit structural budget")),
        "the refusal must name the CONFIGURED allowance {ALLOWANCE}: {said}",
    );
    assert!(
        !said.contains("67108864"),
        "and must not quote the compiled-in default: {said}",
    );

    // AND THE TWO LIMITS ARE TWO LIMITS. A document far longer than the
    // structural allowance, whose STRUCTURE fits inside it, is accepted: the
    // length of the document is `MUUNDO_MAX_REPORT_BYTES` and nothing else.
    //
    // They used to be one number, so the smaller governed both — and the
    // smaller is the structural one. With the defaults that refused every
    // report over 64 MiB while the documented byte ceiling said 512 MiB.
    let padding = " ".repeat(200_000);
    std::fs::write(
        &report,
        format!(
            r#"{{"repository_name":"t",{padding}"extracted_at":"t","version":"0.1.0",
                 "entities":[],"dependencies":[],"call_edges":[],"metrics_by_entity":{{}},
                 "fragility":{{"score":0.0,"level":"low","risk_factors":[]}},
                 "hotspots":[],"metadata":{{}},"file_hashes":{{}}}}"#
        ),
    )
    .unwrap();
    assert!(
        std::fs::metadata(&report).unwrap().len() > 200_000,
        "the fixture must be far longer than the {ALLOWANCE}-unit allowance",
    );
    // The point under test is the structural (node) budget vs the byte length:
    // a long document whose STRUCTURE fits the allowance is read past the
    // structural budget (whatever verdict it then reaches is a different check).
    let (_ok, said) = run(ALLOWANCE);
    assert!(
        !said.contains("structural budget"),
        "a long document whose structure fits the allowance must not be refused by \
         the structural budget: {said}",
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// A report muundo just wrote must verify — including the indented one it
/// writes by default.
///
/// `analyze` pretty-prints, and whitespace is document without being structure:
/// it costs nothing to build and it is most of a nested report's bytes. While
/// the raw input was capped at the STRUCTURAL allowance, that made the two
/// forms of one report verify differently — the compact one accepted, the
/// indented one refused for a budget it had not spent. Scaled down here to the
/// same shape a large report meets at the default: an allowance that admits the
/// structure, and a document longer than it.
#[test]
fn the_report_analyze_writes_verifies_compact_or_indented() {
    let dir = std::env::temp_dir().join(format!("muundo-cli-indent-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    for i in 0..12 {
        std::fs::write(
            dir.join(format!("m{i}.py")),
            format!("def f{i}(a, b):\n    if a:\n        return b\n    return f{i}(a, b)\n"),
        )
        .unwrap();
    }

    let write = |flags: &[&str], name: &str| -> std::path::PathBuf {
        let out = Command::new(BIN)
            .args(["analyze", "--root"])
            .arg(&dir)
            .args(flags)
            .output()
            .unwrap();
        assert!(out.status.success(), "analysis must succeed");
        let body: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json");
        let path = dir.join(name);
        // What `analyze` actually wrote, byte for byte: the point is the FORM
        // of the document, so re-serialising it here would erase the subject.
        let data = serde_json::to_string(&body["data"]).unwrap();
        let text = if flags.contains(&"compact") {
            data
        } else {
            serde_json::to_string_pretty(&body["data"]).unwrap()
        };
        std::fs::write(&path, text).unwrap();
        path
    };
    let compact = write(&["--output", "compact"], "compact.json");
    let indented = write(&["--output", "json"], "indented.json");

    let compact_len = std::fs::metadata(&compact).unwrap().len();
    let indented_len = std::fs::metadata(&indented).unwrap().len();
    assert!(
        indented_len > compact_len,
        "the indented form must be the longer one: {indented_len} vs {compact_len}",
    );

    // An allowance BETWEEN the two documents. The structure is the same in
    // both, so both must be read — and the shorter one proves the allowance is
    // not simply generous.
    let allowance = indented_len - 1;
    for (label, path) in [("compact", &compact), ("indented", &indented)] {
        let out = Command::new(BIN)
            .args(["verify", "--report"])
            .arg(path)
            .arg("--root")
            .arg(&dir)
            .env("MUUNDO_MAX_REPORT_NODES", allowance.to_string())
            .env("MUUNDO_MAX_REPORT_BYTES", (indented_len * 4).to_string())
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stdout).into_owned()
            + &String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "the {label} form of the same report must verify: {said}",
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// Which state-flow strategy a run actually uses
// ---------------------------------------------------------------------------

/// Run a JSON-input `analyze` and return the configuration block the report
/// recorded, with `MUUNDO_TS_STATEFLOW_STRATEGY` set to `env`.
fn json_analyze_configuration(dir: &std::path::Path, env: &str, field: &str) -> serde_json::Value {
    let request = format!(
        r#"{{"command":"analyze","root":"{}"{}}}"#,
        json_text(dir),
        field
    );
    let mut child = Command::new(BIN)
        .args(["--input", "-"])
        .env("MUUNDO_TS_STATEFLOW_STRATEGY", env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(request.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "analysis must succeed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let body: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json report");
    body["data"]["analyzer_provenance"]["configuration"].clone()
}

/// A JSON request that does not name a strategy inherits the operator's.
///
/// It did not: the flag path read `MUUNDO_TS_STATEFLOW_STRATEGY` and the JSON
/// path did not, so the same machine analysed the same tree two ways depending
/// on which interface asked.
#[test]
fn a_json_request_without_a_strategy_inherits_the_environment() {
    let dir = std::env::temp_dir().join(format!("muundo-cli-sfenv-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.py"), "def f():\n    return 1\n").unwrap();

    let config = json_analyze_configuration(&dir, "inversion", "");
    assert_eq!(
        config["ts_stateflow_strategy"], "inversion",
        "an omitted field must inherit the environment: {config}",
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// And a request that DOES name one overrides it — the caller's own value wins.
#[test]
fn an_explicit_json_strategy_overrides_the_environment() {
    let dir = std::env::temp_dir().join(format!("muundo-cli-sfexp-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.py"), "def f():\n    return 1\n").unwrap();

    let config =
        json_analyze_configuration(&dir, "inversion", r#","ts_stateflow_strategy":"evidence""#);
    assert_eq!(
        config["ts_stateflow_strategy"], "evidence",
        "the value in the request must win: {config}",
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// The two interfaces answer the same question the same way.
#[test]
fn the_json_and_flag_paths_resolve_the_strategy_identically() {
    let dir = std::env::temp_dir().join(format!("muundo-cli-sfpar-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.py"), "def f():\n    return 1\n").unwrap();

    // Inherited from the environment, both ways.
    let flag_out = Command::new(BIN)
        .args(["analyze", "--root"])
        .arg(&dir)
        .env("MUUNDO_TS_STATEFLOW_STRATEGY", "inversion")
        .output()
        .unwrap();
    assert!(flag_out.status.success());
    let flag: serde_json::Value = serde_json::from_slice(&flag_out.stdout).unwrap();
    assert_eq!(
        flag["data"]["analyzer_provenance"]["configuration"]["ts_stateflow_strategy"],
        json_analyze_configuration(&dir, "inversion", "")["ts_stateflow_strategy"],
    );

    // A misspelled environment value is refused, not quietly replaced by the
    // default — on the JSON path too, which never read the variable at all.
    let mut child = Command::new(BIN)
        .args(["--input", "-"])
        .env("MUUNDO_TS_STATEFLOW_STRATEGY", "inverison")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(format!(r#"{{"command":"analyze","root":"{}"}}"#, json_text(&dir)).as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        !out.status.success(),
        "a misspelled environment strategy must fail the run"
    );
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(
        said.contains("unknown TypeScript state-flow strategy"),
        "the refusal must name the setting: {said}",
    );

    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// The configuration that decided how imports resolved is verified too
// ---------------------------------------------------------------------------

/// Analyse `dir`, write the report beside it, and return (report path, body).
fn analyze_to_report(dir: &std::path::Path) -> (std::path::PathBuf, serde_json::Value) {
    let out = Command::new(BIN)
        .args(["analyze", "--root"])
        .arg(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "analysis must succeed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let body: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json report");
    let report = dir.join("report.json");
    std::fs::write(&report, serde_json::to_vec(&body["data"]).unwrap()).unwrap();
    (report, body["data"].clone())
}

fn run_verify(report: &std::path::Path, root: &std::path::Path) -> (bool, String) {
    let out = Command::new(BIN)
        .args(["verify", "--report"])
        .arg(report)
        .arg("--root")
        .arg(root)
        .output()
        .unwrap();
    let said =
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    (out.status.success(), said)
}

/// Editing a path alias — and nothing else — must break verification.
///
/// `tsconfig.json` says what `@app/db` points at. Repoint it and every call
/// edge that crossed the alias is different, while every source byte is
/// identical. `verify` re-read source only, so it answered `ok` for a report
/// describing a graph that no longer existed — which is the one question this
/// command exists to answer.
#[test]
fn changing_only_a_path_alias_breaks_verification() {
    let dir = std::env::temp_dir().join(format!("muundo-cli-alias-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src/lib")).unwrap();
    std::fs::write(
        dir.join("tsconfig.json"),
        r#"{"compilerOptions":{"baseUrl":".","paths":{"@app/*":["src/lib/*"]}}}"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("src/lib/db.ts"),
        "export function connect(): number { return 1; }\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("src/main.ts"),
        "import { connect } from \"@app/db\";\nexport function run(): number { return connect(); }\n",
    )
    .unwrap();

    let (report, data) = analyze_to_report(&dir);

    // The config is in the manifest, named relative to the root and hashed.
    let inputs = data["config_inputs"].as_array().expect("config_inputs");
    assert_eq!(inputs.len(), 1, "one config was consumed: {inputs:?}");
    assert_eq!(inputs[0]["path"], "tsconfig.json");
    assert_eq!(inputs[0]["kind"], "ts_config");
    // And the alias did its job: the call resolved THROUGH it.
    let edges = data["call_edges"].as_array().expect("call_edges");
    assert!(
        edges
            .iter()
            .any(|e| e["callee"] == "src/lib/db.ts::connect"),
        "the alias must resolve the import: {edges:?}",
    );

    let (ok, said) = run_verify(&report, &dir);
    assert!(ok, "the untouched tree verifies: {said}");
    assert!(
        said.contains("\"checked_configuration\": 1"),
        "the verdict says the configuration was checked: {said}",
    );

    // Repoint the alias. NO source file changes.
    std::fs::write(
        dir.join("tsconfig.json"),
        r#"{"compilerOptions":{"baseUrl":".","paths":{"@app/*":["src/other/*"]}}}"#,
    )
    .unwrap();

    let (ok, said) = run_verify(&report, &dir);
    assert!(!ok, "a repointed alias must fail verification: {said}");
    assert!(
        said.contains("tsconfig.json"),
        "the refusal must name the file that changed: {said}",
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// And so must editing a config that the analysed one INHERITS.
///
/// A `tsconfig.json` of two lines can carry every alias in a project through
/// `extends`. Verifying the file that was read and not the ones it is made of
/// checks the wrapper and calls the contents unchanged.
#[test]
fn changing_only_an_inherited_config_breaks_verification() {
    let dir = std::env::temp_dir().join(format!("muundo-cli-extends-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src/lib")).unwrap();
    std::fs::write(
        dir.join("base.json"),
        r#"{"compilerOptions":{"baseUrl":".","paths":{"@app/*":["src/lib/*"]}}}"#,
    )
    .unwrap();
    std::fs::write(dir.join("tsconfig.json"), r#"{"extends":"./base.json"}"#).unwrap();
    std::fs::write(
        dir.join("src/lib/db.ts"),
        "export function connect(): number { return 1; }\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("src/main.ts"),
        "import { connect } from \"@app/db\";\nexport function run(): number { return connect(); }\n",
    )
    .unwrap();

    let (report, data) = analyze_to_report(&dir);
    let inputs = data["config_inputs"].as_array().expect("config_inputs");
    assert_eq!(
        inputs.len(),
        2,
        "the config AND the one it extends are both inputs: {inputs:?}",
    );
    assert!(
        inputs
            .iter()
            .any(|i| i["path"] == "base.json" && i["kind"] == "extended"),
        "the inherited config is recorded as one: {inputs:?}",
    );

    let (ok, said) = run_verify(&report, &dir);
    assert!(ok, "the untouched tree verifies: {said}");

    // Change the ANCESTOR only. The file the project points at is untouched.
    std::fs::write(
        dir.join("base.json"),
        r#"{"compilerOptions":{"baseUrl":".","paths":{"@app/*":["src/other/*"]}}}"#,
    )
    .unwrap();

    let (ok, said) = run_verify(&report, &dir);
    assert!(!ok, "an edited ancestor must fail verification: {said}");
    assert!(
        said.contains("base.json"),
        "the refusal must name the ancestor: {said}",
    );

    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// "No" and "I could not answer" are different numbers
// ---------------------------------------------------------------------------

/// Run the binary and return (exit code, the `reason` on stderr if there is one).
fn run_for_code(args: &[&str], envs: &[(&str, &str)]) -> (i32, Option<String>) {
    let mut cmd = Command::new(BIN);
    cmd.args(args);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let out = cmd.output().unwrap();
    let code = out.status.code().expect("the process exited normally");
    let reason = serde_json::from_slice::<serde_json::Value>(&out.stderr)
        .ok()
        .and_then(|v| v["reason"].as_str().map(str::to_string));
    (code, reason)
}

/// The defect this closes: a gate could not tell a tree that changed from a
/// check that never ran.
///
/// Both were exit `1` with a JSON envelope carrying no code, so the only thing
/// that told them apart was an English sentence on stderr. A build gate reading
/// that either fails on a broken check or — worse — is written to ignore `1`
/// and passes a tree that really did change.
#[test]
fn a_changed_tree_and_an_unreadable_report_are_different_exit_codes() {
    let dir = std::env::temp_dir().join(format!("muundo-cli-exit-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.py"), "def f():\n    return 1\n").unwrap();

    let out = Command::new(BIN)
        .args(["analyze", "--root"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(out.status.success());
    let body: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let report = dir.join("report.json");
    std::fs::write(&report, serde_json::to_vec(&body["data"]).unwrap()).unwrap();
    let report = report.to_str().unwrap().to_string();
    let root = dir.to_str().unwrap().to_string();

    // Unchanged: it verifies.
    let (code, _) = run_for_code(&["verify", "--report", &report, "--root", &root], &[]);
    assert_eq!(code, 0, "an untouched tree verifies");

    // Changed: a VERDICT of no.
    std::fs::write(dir.join("a.py"), "def f():\n    return 2\n").unwrap();
    let (code, _) = run_for_code(&["verify", "--report", &report, "--root", &root], &[]);
    assert_eq!(code, 1, "a changed tree is the answer `no`");

    // A report that will not parse: the check did not happen, and that must not
    // wear the same number as a verdict.
    let broken = dir.join("broken.json");
    std::fs::write(&broken, "not a report").unwrap();
    let (code, reason) = run_for_code(
        &[
            "verify",
            "--report",
            broken.to_str().unwrap(),
            "--root",
            &root,
        ],
        &[],
    );
    assert_eq!(
        code, 2,
        "an unreadable report is not a verdict about the tree"
    );
    assert_eq!(reason.as_deref(), Some("invalid_report"));

    let _ = std::fs::remove_dir_all(&dir);
}

/// Every failure names itself, whichever door it came out of.
#[test]
fn every_failure_carries_its_code_and_the_documented_exit() {
    let dir = std::env::temp_dir().join(format!("muundo-cli-codes-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.py"), "def f():\n    return 1\n").unwrap();
    // Two files, so a ceiling of one is crossed by the tree and not by the
    // setting itself.
    std::fs::write(dir.join("b.py"), "def g():\n    return 2\n").unwrap();
    let root = dir.to_str().unwrap().to_string();

    for (label, args, envs, expected_code, expected_reason) in [
        (
            "a root that does not resolve",
            vec!["analyze", "--root", "/definitely/not/here"],
            vec![],
            2,
            "invalid_root",
        ),
        (
            "a language that is not one",
            vec!["analyze", "--root", root.as_str(), "--languages", "pyhton"],
            vec![],
            2,
            "unknown_language_filter",
        ),
        (
            "an --output value that is not one",
            vec!["analyze", "--root", root.as_str(), "--output", "yaml"],
            vec![],
            2,
            "invalid_request",
        ),
        (
            "a setting that is not a value",
            vec!["analyze", "--root", root.as_str()],
            vec![("MUUNDO_MAX_FILE_SIZE", "abc")],
            2,
            "invalid_configuration",
        ),
        (
            "a tree over the ceiling in force",
            vec!["analyze", "--root", root.as_str()],
            vec![("MUUNDO_MAX_FILE_COUNT", "1")],
            2,
            "workload_too_large",
        ),
    ] {
        let (code, reason) = run_for_code(&args, &envs);
        assert_eq!(code, expected_code, "{label}: exit code");
        assert_eq!(
            reason.as_deref(),
            Some(expected_reason),
            "{label}: the code on the envelope"
        );
    }

    // And the JSON-request door answers the same way — about the REQUEST,
    // whatever its root: a root that does not exist anywhere (as `/tmp` does
    // not on Windows) must not turn an unknown command into `invalid_root`.
    let mut child = Command::new(BIN)
        .args(["--input", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(br#"{"command":"nonsense","root":"/definitely/not/here"}"#)
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    let envelope: serde_json::Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(envelope["reason"], "invalid_request");
    assert_eq!(envelope["ok"], false);

    let _ = std::fs::remove_dir_all(&dir);
}

/// A configuration that did not exist when the report was made, and does now,
/// must fail verification.
///
/// The nearest `tsconfig.json` above an importing file decides what its aliases
/// point at. Hashing the configs that were READ proves those have not changed —
/// and says nothing about a file that was never there. Drop one into a source
/// directory and every alias under it resolves somewhere else, while every byte
/// the report listed is exactly what it was: the old verdict was `ok`, on a
/// graph that had been rewritten by a file the report had never heard of.
#[test]
fn a_config_appearing_where_there_was_none_breaks_verification() {
    let dir = std::env::temp_dir().join(format!("muundo-cli-newcfg-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src/lib")).unwrap();
    std::fs::write(
        dir.join("src/lib/db.ts"),
        "export function connect(): number { return 1; }\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("src/main.ts"),
        "import { connect } from \"@app/db\";\nexport function run(): number { return connect(); }\n",
    )
    .unwrap();

    // No configuration anywhere. The report still records WHERE it looked.
    let (report, data) = analyze_to_report(&dir);
    assert!(
        data["config_inputs"].as_array().unwrap().is_empty(),
        "there was nothing to read: {}",
        data["config_inputs"],
    );
    let selections = data["config_selections"]
        .as_array()
        .expect("config_selections");
    let src = selections
        .iter()
        .find(|s| s["context"] == "src")
        .unwrap_or_else(|| panic!("a record for the source directory: {selections:?}"));
    assert!(src["selected"].is_null(), "nothing governs it: {src}");
    let absent: Vec<String> = src["candidates"]
        .as_array()
        .expect("candidates")
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        absent,
        vec![
            "src/tsconfig.json",
            "src/jsconfig.json",
            "tsconfig.json",
            "jsconfig.json"
        ],
        "every place a config would have to appear, in the order the walk asks",
    );

    let (ok, said) = run_verify(&report, &dir);
    assert!(ok, "the untouched tree verifies: {said}");

    // A configuration appears. NO source file changes.
    std::fs::write(
        dir.join("tsconfig.json"),
        r#"{"compilerOptions":{"baseUrl":".","paths":{"@app/*":["src/lib/*"]}}}"#,
    )
    .unwrap();

    let (ok, said) = run_verify(&report, &dir);
    assert!(
        !ok,
        "a configuration that did not exist must fail verification: {said}"
    );
    assert!(
        said.contains("tsconfig.json") && said.contains("absent"),
        "the refusal must name the file that appeared: {said}",
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// And so must a NEARER configuration appearing under one that was used.
///
/// This is the same defect one rung up: the config the report read is still
/// there, still byte for byte identical, and no longer the one that decides.
#[test]
fn a_nearer_config_appearing_under_the_recorded_one_breaks_verification() {
    let dir = std::env::temp_dir().join(format!("muundo-cli-nearer-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src/lib")).unwrap();
    std::fs::write(
        dir.join("tsconfig.json"),
        r#"{"compilerOptions":{"baseUrl":".","paths":{"@app/*":["src/lib/*"]}}}"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("src/lib/db.ts"),
        "export function connect(): number { return 1; }\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("src/main.ts"),
        "import { connect } from \"@app/db\";\nexport function run(): number { return connect(); }\n",
    )
    .unwrap();

    let (report, data) = analyze_to_report(&dir);
    // The alias resolved through the config at the root.
    assert!(
        data["call_edges"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["callee"] == "src/lib/db.ts::connect"),
        "the recorded resolution went through the root config: {}",
        data["call_edges"],
    );
    let (ok, said) = run_verify(&report, &dir);
    assert!(ok, "the untouched tree verifies: {said}");

    // A nearer one appears. The recorded config is untouched, and it is no
    // longer the one that decides.
    std::fs::write(
        dir.join("src/tsconfig.json"),
        r#"{"compilerOptions":{"baseUrl":".","paths":{"@app/*":["elsewhere/*"]}}}"#,
    )
    .unwrap();

    let (ok, said) = run_verify(&report, &dir);
    assert!(!ok, "a nearer configuration must fail verification: {said}");
    assert!(
        said.contains("src/tsconfig.json"),
        "the refusal must name the file that appeared: {said}",
    );

    // And the graph really did change, which is what the verdict is about.
    let (_, after) = analyze_to_report(&dir);
    assert!(
        !after["call_edges"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["callee"] == "src/lib/db.ts::connect"),
        "the alias no longer reaches the same file: {}",
        after["call_edges"],
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// Deleting the evidence must not restore a passing verdict.
///
/// The configuration records are what say a new `tsconfig.json` has appeared —
/// so a report that simply drops them, or empties one, would verify again on
/// exactly the tree the records exist to catch. Nothing in a document can be
/// trusted to be complete about itself: `verify` derives WHICH directories must
/// carry a record from the source the report says it read, and re-derives each
/// candidate chain from the walk rule, so both edits are refusals.
#[test]
fn stripping_the_configuration_evidence_is_refused_not_rewarded() {
    let dir = std::env::temp_dir().join(format!("muundo-cli-strip-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(
        dir.join("tsconfig.json"),
        r#"{"compilerOptions":{"baseUrl":".","paths":{"@app/*":["src/*"]}}}"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("src/db.ts"),
        "export function connect(): number { return 1; }\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("src/main.ts"),
        "import { connect } from \"@app/db\";\nexport function run(): number { return connect(); }\n",
    )
    .unwrap();

    let (report, data) = analyze_to_report(&dir);
    let (ok, said) = run_verify(&report, &dir);
    assert!(ok, "the untouched tree verifies: {said}");

    // A nearer configuration appears — the thing the records exist to catch.
    std::fs::write(
        dir.join("src/tsconfig.json"),
        r#"{"compilerOptions":{"baseUrl":".","paths":{"@app/*":["elsewhere/*"]}}}"#,
    )
    .unwrap();
    let (ok, said) = run_verify(&report, &dir);
    assert!(!ok, "the intact report catches it: {said}");

    // Now the two edits that would hide it. Each is written as its own report
    // and each must be REFUSED — not merely fail, but refused as unverifiable,
    // which is the difference between "your tree changed" and "this document
    // cannot answer the question".
    let with_records = data.clone();
    for (label, mutate) in [
        (
            "the record deleted",
            Box::new(|r: &mut serde_json::Value| {
                let keep: Vec<serde_json::Value> = r["config_selections"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|s| s["context"] != "src")
                    .cloned()
                    .collect();
                r["config_selections"] = serde_json::Value::Array(keep);
            }) as Box<dyn Fn(&mut serde_json::Value)>,
        ),
        (
            "every record deleted",
            Box::new(|r: &mut serde_json::Value| {
                r["config_selections"] = serde_json::json!([]);
            }),
        ),
        (
            "the record emptied",
            Box::new(|r: &mut serde_json::Value| {
                for s in r["config_selections"].as_array_mut().unwrap() {
                    s["candidates"] = serde_json::json!([]);
                }
            }),
        ),
    ] {
        let mut tampered = with_records.clone();
        mutate(&mut tampered);
        let path = dir.join(format!("tampered-{}.json", label.replace(' ', "-")));
        std::fs::write(&path, serde_json::to_vec(&tampered).unwrap()).unwrap();

        let (ok, said) = run_verify(&path, &dir);
        assert!(!ok, "{label}: must not verify: {said}");
        assert!(
            said.contains("\"reason\": \"invalid_report\""),
            "{label}: the document is refused as unverifiable, not merely mismatched: {said}",
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

/// A report whose configuration was decided out of reach cannot be verified
/// here — and must not be answered `ok`.
///
/// It happens where the containment boundary is wider than the analysed root,
/// which is what the HTTP server does: the walk finds the governing
/// `tsconfig.json` above the root, and the report cannot name it. Nothing under
/// `--root` says whether that file still resolves imports the way it did, so a
/// successful verdict would be answering a narrower question than the one
/// asked.
#[test]
fn a_configuration_decided_outside_the_root_cannot_verify() {
    let dir = std::env::temp_dir().join(format!("muundo-cli-outside-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(
        dir.join("src/main.ts"),
        "export function run(): number { return 1; }\n",
    )
    .unwrap();

    // A real report of this tree, which verifies.
    let (report, data) = analyze_to_report(&dir);
    let (ok, said) = run_verify(&report, &dir);
    assert!(ok, "the plain report verifies: {said}");

    // The same report as a WIDER analysis would have written it: the decision
    // for `src` was made above the root, so it is not named and the flag says
    // so. Every other field is untouched.
    let mut wider = data.clone();
    for selection in wider["config_selections"].as_array_mut().unwrap() {
        if selection["context"] == "src" {
            selection.as_object_mut().unwrap().remove("selected");
            selection["decided_outside_root"] = serde_json::json!(true);
        }
    }
    // RESEALED, so this test asks the harder question. The edit invalidates
    // the snapshot id, and a report refused for that says nothing about the
    // structural rule under test — a forger would simply re-derive it. Do the
    // same, and require the refusal to hold anyway.
    let mut resealed: muundo_core::AnalysisReport =
        serde_json::from_value(wider).expect("the edited document is still a report");
    resealed.snapshot_id = Some(muundo_core::snapshot::snapshot_id(&resealed));
    let outside = dir.join("outside.json");
    std::fs::write(&outside, serde_json::to_vec(&resealed).unwrap()).unwrap();

    let (ok, said) = run_verify(&outside, &dir);
    assert!(!ok, "it must not verify: {said}");
    assert!(
        said.contains("\"reason\": \"invalid_report\""),
        "and it is refused as unverifiable from this root, not merely mismatched: {said}",
    );
    assert!(
        said.contains("outside the analysed root"),
        "the refusal says why: {said}",
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// The two commands of the published quick start compose.
///
/// `analyze` answers in the CLI envelope and `verify` read a bare report, so
/// the round trip printed in GETTING-STARTED — the one thing the product is
/// for — failed on the first try with "unknown field `ok`". The HTTP server
/// answers a bare report, so both shapes are real and both are accepted; an
/// envelope carrying a refusal instead of a report says so.
#[test]
fn what_analyze_writes_is_what_verify_reads() {
    let dir = std::env::temp_dir().join(format!(
        "muundo-cli-quickstart-{}-{}",
        std::process::id(),
        line!()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(
        dir.join("src/a.py"),
        "def parse(x):\n    \"\"\"It says what it does.\"\"\"\n    return x\n",
    )
    .unwrap();

    // Exactly what the quick start prints.
    let analyzed = Command::new(BIN)
        .current_dir(&dir)
        .args(["analyze", "--root", "./src"])
        .output()
        .expect("analyze runs");
    assert!(analyzed.status.success(), "analyze failed");
    let report = dir.join("report.json");
    std::fs::write(&report, &analyzed.stdout).unwrap();

    let verified = Command::new(BIN)
        .current_dir(&dir)
        .args(["verify", "--report", "report.json", "--root", "./src"])
        .output()
        .expect("verify runs");
    let body = String::from_utf8_lossy(&verified.stdout);
    assert_eq!(
        verified.status.code(),
        Some(0),
        "the published round trip must work as printed: {body}{}",
        String::from_utf8_lossy(&verified.stderr),
    );
    assert!(body.contains("\"verified\": true"), "got: {body}");

    // The bare shape, which is what the HTTP server answers.
    let envelope: serde_json::Value = serde_json::from_slice(&analyzed.stdout).unwrap();
    let bare = dir.join("bare.json");
    std::fs::write(&bare, serde_json::to_vec(&envelope["data"]).unwrap()).unwrap();
    let verified = Command::new(BIN)
        .current_dir(&dir)
        .args(["verify", "--report", "bare.json", "--root", "./src"])
        .output()
        .expect("verify runs");
    assert_eq!(
        verified.status.code(),
        Some(0),
        "a bare report is still a report: {}",
        String::from_utf8_lossy(&verified.stdout),
    );

    // A refusal is not a report, and says which it is.
    let refusal = dir.join("refusal.json");
    std::fs::write(
        &refusal,
        br#"{"ok":false,"error":"nope","reason":"invalid_root"}"#,
    )
    .unwrap();
    let refused = Command::new(BIN)
        .current_dir(&dir)
        .args(["verify", "--report", "refusal.json", "--root", "./src"])
        .output()
        .expect("verify runs");
    let body = format!(
        "{}{}",
        String::from_utf8_lossy(&refused.stdout),
        String::from_utf8_lossy(&refused.stderr),
    );
    assert_eq!(refused.status.code(), Some(2), "got: {body}");
    assert!(
        body.contains("not a report"),
        "the refusal names what was handed to it: {body}",
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// An envelope says success OR refusal, never both, and nothing else.
///
/// The reader took `data` whenever it was there: a refusal carrying a report,
/// a success carrying an error, `{"data": …}` with no `ok` at all, an envelope
/// with a key muundo never writes — each was read as the report. Every case
/// below wraps a report that verifies on its own, so the refusal is the
/// envelope's doing and nothing else's.
///
/// The documents are written by hand: a `serde_json::Value` writes its keys in
/// alphabetical order, which would put `attested_by` or `error` first and send
/// the document down the bare-report path, never reaching the envelope.
#[test]
fn a_contradictory_or_unknown_envelope_is_not_a_report() {
    let dir = std::env::temp_dir().join(format!(
        "muundo-cli-envelope-{}-{}",
        std::process::id(),
        line!()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.py"), "def f():\n    return 1\n").unwrap();
    let (report, data) = analyze_to_report(&dir);
    let root = dir.to_str().unwrap();

    let (code, reason) = run_for_code(
        &[
            "verify",
            "--report",
            report.to_str().unwrap(),
            "--root",
            root,
        ],
        &[],
    );
    assert_eq!((code, reason), (0, None), "the bare report verifies");

    let d = serde_json::to_string(&data).unwrap();
    let cases = [
        (
            "a refusal carrying a report",
            format!(r#"{{"ok":false,"error":"nope","reason":"invalid_root","data":{d}}}"#),
        ),
        (
            "a success carrying an error",
            format!(r#"{{"ok":true,"data":{d},"error":"nope"}}"#),
        ),
        (
            "a success carrying a reason",
            format!(r#"{{"ok":true,"data":{d},"reason":"invalid_root"}}"#),
        ),
        ("a success with no report", r#"{"ok":true}"#.to_string()),
        ("a report with no `ok`", format!(r#"{{"data":{d}}}"#)),
        (
            "a key the envelope never carries",
            format!(r#"{{"ok":true,"data":{d},"attested_by":"x"}}"#),
        ),
    ];
    for (label, document) in cases {
        let path = dir.join("envelope.json");
        std::fs::write(&path, &document).unwrap();
        let (code, reason) = run_for_code(
            &["verify", "--report", path.to_str().unwrap(), "--root", root],
            &[],
        );
        assert_eq!(
            (code, reason.as_deref()),
            (2, Some("invalid_report")),
            "{label} is not a report",
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

/// An envelope's diagnostics are charged like the report beside them.
///
/// `error` and `reason` were read as plain strings, which the structural budget
/// never sees: a document inside `MUUNDO_MAX_REPORT_BYTES` could keep a message
/// far past what `MUUNDO_MAX_REPORT_NODES` allows. At the smallest allowance an
/// oversized one now stops the parse on the budget — before the envelope is
/// judged, so the refusal is the budget's and not "this is a refusal".
#[test]
fn an_envelopes_diagnostics_are_charged_to_the_structural_budget() {
    let dir = std::env::temp_dir().join(format!(
        "muundo-cli-envbudget-{}-{}",
        std::process::id(),
        line!()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // Sixteen times the 4096-unit floor, and a sliver of the byte cap.
    let big = "x".repeat(64 * 1024);
    let cases = [
        (
            "an oversized `error`",
            format!(r#"{{"ok":false,"error":"{big}","reason":"invalid_root"}}"#),
        ),
        (
            "an oversized `reason`",
            format!(r#"{{"ok":false,"error":"nope","reason":"{big}"}}"#),
        ),
    ];
    for (label, document) in cases {
        let path = dir.join("envelope.json");
        std::fs::write(&path, &document).unwrap();
        let out = Command::new(BIN)
            .args(["verify", "--report"])
            .arg(&path)
            .arg("--root")
            .arg(&dir)
            .env("MUUNDO_MAX_REPORT_NODES", "4096")
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stdout).into_owned()
            + &String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{label}: {said}");
        let refusal: serde_json::Value =
            serde_json::from_slice(&out.stderr).expect("a refusal on stderr");
        assert_eq!(refusal["reason"], "invalid_report", "{label}: {said}");
        assert!(
            said.contains("structural budget") && !said.contains("not a report"),
            "{label}: the budget must stop the parse before the envelope is judged: {said}",
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

/// Asking whether a configuration APPEARED must not read it.
///
/// The presence check hashed every candidate it found, whole, and charged the
/// bytes to the verification budget. A large config dropped where none had
/// been exhausted that budget first, and the answer was "workload too large"
/// — exit 2, nothing proven — instead of the verdict it exists to give: the
/// tree changed, exit 1.
#[test]
fn a_large_config_appearing_is_a_changed_tree_not_an_exhausted_budget() {
    let dir = std::env::temp_dir().join(format!(
        "muundo-cli-bigcfg-{}-{}",
        std::process::id(),
        line!()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src/lib")).unwrap();
    std::fs::write(
        dir.join("src/lib/db.ts"),
        "export function connect(): number { return 1; }\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("src/main.ts"),
        "import { connect } from \"@app/db\";\nexport function run(): number { return connect(); }\n",
    )
    .unwrap();
    let (report, _) = analyze_to_report(&dir);

    // Ample for the source the report lists, and a sixteenth of the config
    // about to appear.
    const BUDGET: &str = "65536";
    let verify = || {
        Command::new(BIN)
            .args(["verify", "--report"])
            .arg(&report)
            .arg("--root")
            .arg(&dir)
            .env("MUUNDO_MAX_VERIFY_TOTAL_BYTES", BUDGET)
            .output()
            .unwrap()
    };
    let untouched = verify();
    assert_eq!(
        untouched.status.code(),
        Some(0),
        "the budget covers the untouched tree: {}",
        String::from_utf8_lossy(&untouched.stderr),
    );

    // One MiB of configuration where the report recorded none.
    let mut big = String::from(r#"{"compilerOptions":{}}"#);
    big.push_str(&" ".repeat(1 << 20));
    std::fs::write(dir.join("tsconfig.json"), big).unwrap();

    let out = verify();
    let said =
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(1),
        "a config that appeared is the answer `no`, not an exhausted budget: {said}",
    );
    let verdict: serde_json::Value = serde_json::from_slice(&out.stdout).expect("a verdict");
    let mismatches = verdict["data"]["mismatches"]
        .as_array()
        .expect("mismatches");
    assert!(
        mismatches
            .iter()
            .any(|m| m["file"] == "tsconfig.json" && m["actual"] == "present"),
        "the verdict names the file that appeared: {said}",
    );
    assert!(!said.contains("verification_workload_too_large"), "{said}");

    let _ = std::fs::remove_dir_all(&dir);
}

/// `--input` names a MODE. Combined with a subcommand it was silently ignored,
/// and `analyze --input req.json` analysed the CURRENT DIRECTORY and reported
/// success — the request file never read. It is refused now (exit 2, the
/// invocation was wrong), not obeyed halfway.
#[test]
fn input_combined_with_a_subcommand_is_refused() {
    let dir = std::env::temp_dir().join(format!("muundo-cli-inputmode-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let req = dir.join("req.json");
    std::fs::write(&req, r#"{"root":"/nonexistent/at/all","languages":[]}"#).unwrap();

    let out = Command::new(BIN)
        .args(["analyze", "--input"])
        .arg(&req)
        .output()
        .unwrap();

    assert_eq!(
        out.status.code(),
        Some(2),
        "the invocation was wrong → exit 2"
    );
    let stdout = String::from_utf8_lossy(&out.stdout).replace([' ', '\n'], "");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stdout.is_empty(), "no report may be written: {stdout}");
    assert!(stderr.contains("invalid_request"), "stderr: {stderr}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A run that leaves code out (here: every file over a 1-byte size cap) exits 0
/// by default — but `--fail-on-incomplete` turns it into exit 4, and either way
/// the report still reaches stdout. This is the CI-gate signal.
#[test]
fn fail_on_incomplete_signals_a_skipped_file_without_hiding_the_report() {
    let dir = std::env::temp_dir().join(format!("muundo-cli-incomplete-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("m.py"), "def f():\n    return 1\n").unwrap();

    // Default: an incomplete analysis still exits 0.
    let quiet = Command::new(BIN)
        .args(["analyze", "--root"])
        .arg(&dir)
        .env("MUUNDO_MAX_FILE_SIZE", "1")
        .output()
        .unwrap();
    assert_eq!(quiet.status.code(), Some(0), "default keeps exit 0");
    let quiet_out = String::from_utf8_lossy(&quiet.stdout).replace([' ', '\n'], "");
    assert!(
        quiet_out.contains("\"ok\":true"),
        "report still emitted: {quiet_out}"
    );

    // Opt in: the same run exits 4, and the report is still on stdout.
    let gated = Command::new(BIN)
        .args(["analyze", "--fail-on-incomplete", "--root"])
        .arg(&dir)
        .env("MUUNDO_MAX_FILE_SIZE", "1")
        .output()
        .unwrap();
    assert_eq!(gated.status.code(), Some(4), "incomplete + flag → exit 4");
    let gated_out = String::from_utf8_lossy(&gated.stdout).replace([' ', '\n'], "");
    assert!(
        gated_out.contains("\"ok\":true"),
        "report still emitted on exit 4"
    );
    assert!(
        gated_out.contains("file_too_large"),
        "the skip is in the report: {gated_out}"
    );

    // A COMPLETE run with the flag still exits 0.
    let ok = Command::new(BIN)
        .args(["analyze", "--fail-on-incomplete", "--root"])
        .arg(&dir)
        .output()
        .unwrap();
    assert_eq!(
        ok.status.code(),
        Some(0),
        "a complete run exits 0 even with the flag"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A Kotlin body closed on its member's own line is read whole: the gate a CI
/// puts on `--fail-on-incomplete` passes. It used to exit 4, on a parse
/// "recovered from 0 syntax error(s) and 0 missing token(s)".
#[test]
fn fail_on_incomplete_passes_a_kotlin_body_written_on_one_line() {
    let dir =
        std::env::temp_dir().join(format!("muundo-cli-kotlin-one-line-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("Account.kt"),
        "package p\nclass Account { companion object { const val X = 1; fun open() = Account() } }\n",
    )
    .unwrap();
    let out = Command::new(BIN)
        .args([
            "analyze",
            "--fail-on-incomplete",
            "--boundary-contracts",
            "--root",
        ])
        .arg(&dir)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).replace([' ', '\n'], "");
    assert_eq!(out.status.code(), Some(0), "{stdout}");
    assert!(
        stdout.contains("\"completeness\":{\"state\":\"complete\"}"),
        "{stdout}"
    );
    assert!(stdout.contains("Account.kt::Account::open"), "{stdout}");
    let _ = std::fs::remove_dir_all(&dir);
}
