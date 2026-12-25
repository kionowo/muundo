//! `muundo verify` reproduces the report, not just re-hashes its manifest.
//!
//! Each test tampers in a way that leaves the LISTED file hashes matching the
//! files on disk — the case a hash-only verifier passes — and asserts that a
//! fresh re-analysis still refuses it. A control proves an untouched tree
//! verifies.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

const BIN: &str = env!("CARGO_BIN_EXE_muundo");

/// A throwaway directory that belongs to exactly this call.
fn scratch(tag: &str) -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-verify-{tag}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// Analyse `root` and return the report envelope as a JSON value.
fn analyze(root: &Path) -> serde_json::Value {
    let out = Command::new(BIN)
        .args(["analyze", "--root"])
        .arg(root)
        .args(["--output", "json"])
        .output()
        .expect("run analyze");
    assert!(out.status.success(), "analyze failed: {out:?}");
    serde_json::from_slice(&out.stdout).expect("analyze prints JSON")
}

/// Write `report` to `<dir>/report.json` and return the path.
///
/// RESEALED on the way out. Most tests here tamper with a real report and then
/// require a specific refusal; an edit also invalidates the snapshot id, and a
/// refusal about the id would say nothing about the rule under test — a forger
/// re-derives the id, so this does too. An untouched report reseals to the id
/// it already had. [`write_report_unsealed`] is for the one test that wants
/// the id to be wrong.
fn write_report(dir: &Path, report: &serde_json::Value) -> PathBuf {
    let mut sealed = report.clone();
    let body = if sealed.get("data").is_some() {
        &mut sealed["data"]
    } else {
        &mut sealed
    };
    let mut parsed: muundo_core::AnalysisReport =
        serde_json::from_value(body.clone()).expect("the edited document is still a report");
    parsed.snapshot_id = Some(muundo_core::snapshot::snapshot_id(&parsed));
    *body = serde_json::to_value(&parsed).expect("a report serializes");
    write_report_unsealed(dir, &sealed)
}

/// Write the document exactly as given, id and all.
fn write_report_unsealed(dir: &Path, report: &serde_json::Value) -> PathBuf {
    let path = dir.join("report.json");
    std::fs::write(&path, serde_json::to_vec(report).unwrap()).unwrap();
    path
}

/// AN EDITED REPORT NO LONGER MATCHES ITS OWN ID, AND THAT IS REFUSED FIRST.
///
/// The id is derived from the manifest, the configurations read, the absences
/// recorded and the provenance — all of them inside the document. So the
/// disagreement is free to detect: no file is opened, no analysis is run, and
/// the refusal names what stopped it.
#[test]
fn a_report_edited_after_it_was_written_is_refused_by_its_own_id() {
    let dir = scratch("resealed");
    std::fs::write(dir.join("m.py"), "def f():\n    return 1\n").unwrap();
    let mut report = analyze(&dir);

    // One byte of the manifest, left inconsistent with the id beside it.
    let hashes = report["data"]["file_hashes"].as_object_mut().unwrap();
    let key = hashes.keys().next().unwrap().clone();
    hashes[&key] = serde_json::json!("0".repeat(64));

    let path = write_report_unsealed(&dir, &report);
    let (ok, out) = verify_with(&path, &dir, &[]);
    assert!(!ok, "an edited manifest is refused: {out}");
    assert_eq!(out["reason"], "invalid_report", "{out}");
    assert!(
        out["error"]
            .as_str()
            .expect("an error")
            .contains("snapshot_id"),
        "and the refusal names what disagreed: {out}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Run `verify` and return `(exit_ok, verified)`. `verified` is the verdict's
/// `verified` flag when the command produced one, else `false` (a refusal).
fn verify(report: &Path, root: &Path) -> (bool, bool) {
    let out = Command::new(BIN)
        .args(["verify", "--report"])
        .arg(report)
        .arg("--root")
        .arg(root)
        .output()
        .expect("run verify");
    let stdout: serde_json::Value =
        serde_json::from_slice(&out.stdout).unwrap_or(serde_json::json!({}));
    let verified = stdout
        .get("data")
        .and_then(|d| d.get("verified"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    (out.status.success(), verified)
}

#[test]
fn an_untouched_tree_verifies() {
    let dir = scratch("control");
    std::fs::write(dir.join("m.py"), "def add(a, b):\n    return a + b\n").unwrap();
    let report = write_report(&dir, &analyze(&dir));
    let (ok, out) = verify_with(&report, &dir, &[]);
    assert!(
        ok && out["data"]["verified"] == true,
        "an unmodified tree must verify: {out}"
    );
    assert_eq!(
        out["data"]["reproduction"]["state"], "matched",
        "a fresh analysis ran and matched: {out}"
    );
    assert_eq!(out["data"]["reproduction"]["reason"], "reproduced_exactly");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A CHANGED FILE SKIPS THE REPLAY, AND THE VERDICT SAYS SO.
///
/// The replay is deliberately skipped once re-reading has already answered no,
/// which is the right call — it could only confirm it, at the cost of a whole
/// analysis. What was wrong is what the verdict then claimed: the divergence
/// list came back empty, and empty was read as "it reproduced". A consumer
/// branching on that field was told a fresh analysis had matched a report that
/// no analysis had been run against.
#[test]
fn a_skipped_replay_is_reported_as_not_attempted() {
    let dir = scratch("skipped");
    let file = dir.join("m.py");
    std::fs::write(&file, "def add(a, b):\n    return a + b\n").unwrap();
    let report = write_report(&dir, &analyze(&dir));
    // Change the bytes AFTER the report: re-reading fails on the hash, so the
    // replay never runs.
    std::fs::write(&file, "def add(a, b):\n    return a + b + 1\n").unwrap();

    let (ok, out) = verify_with(&report, &dir, &[]);
    assert!(!ok, "a changed file fails verification");
    assert_eq!(out["data"]["verified"], false, "the verdict is no: {out}");
    assert_eq!(
        out["data"]["reproduction"]["state"], "not_attempted",
        "no fresh analysis ran, and the verdict must not imply one did: {out}",
    );
    assert_eq!(
        out["data"]["reproduction"]["reason"], "claims_already_failed",
        "and it says why it did not run: {out}",
    );
    assert!(
        out["data"]["divergent_fields"]
            .as_array()
            .is_some_and(|f| f.is_empty()),
        "nothing was compared, so nothing can be named: {out}",
    );
    assert!(
        !out["data"]["mismatches"]
            .as_array()
            .expect("mismatches")
            .is_empty(),
        "the hash mismatch is what stopped it: {out}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_tampered_snippet_fails_verification() {
    // Edit a source-derived value in the report and leave every file byte-for-
    // byte the same: the manifest hashes still match, but a fresh analysis does
    // not produce the edited value.
    let dir = scratch("snippet");
    std::fs::write(dir.join("m.py"), "def add(a, b):\n    return a + b\n").unwrap();
    let mut report = analyze(&dir);
    let entity = &mut report["data"]["entities"][0]["source_snippet"];
    assert!(entity.is_string(), "there is a snippet to tamper");
    *entity = serde_json::json!("TAMPERED — not what the source says");
    let path = write_report(&dir, &report);
    let (ok, verified) = verify(&path, &dir);
    assert!(
        !ok && !verified,
        "a tampered snippet must fail verification"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_added_source_file_fails_verification() {
    // Add a new source file to the tree and leave the report — and so every
    // hash it lists — untouched. The new file is in NO manifest entry, so a
    // hash-only verifier never looks at it; the re-analysis finds it.
    let dir = scratch("added");
    std::fs::write(dir.join("m.py"), "def add(a, b):\n    return a + b\n").unwrap();
    let report = write_report(&dir, &analyze(&dir));
    std::fs::write(dir.join("sneaky.py"), "def back_door():\n    return 1\n").unwrap();
    let (ok, out) = verify_with(&report, &dir, &[]);
    assert!(
        !ok && out["data"]["verified"] == false,
        "a source file added since the report must fail verification: {out}",
    );
    assert_eq!(
        out["data"]["reproduction"]["state"], "diverged",
        "every listed hash still holds, so the replay RAN and is what caught it: {out}",
    );
    assert_eq!(out["data"]["reproduction"]["reason"], "fields_differ");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_removed_file_and_its_claims_fails_verification() {
    // A report describes two files; one is removed from the tree while the
    // report still carries its claims. Re-hashing catches it as missing — which
    // ends it: the replay is skipped, and the verdict says `not_attempted`
    // rather than claiming a re-analysis that never ran agreed with anything.
    let dir = scratch("removed");
    std::fs::write(dir.join("a.py"), "def add(a, b):\n    return a + b\n").unwrap();
    std::fs::write(dir.join("b.py"), "def gone():\n    return 1\n").unwrap();
    let report = write_report(&dir, &analyze(&dir));
    std::fs::remove_file(dir.join("b.py")).unwrap();
    let (ok, out) = verify_with(&report, &dir, &[]);
    assert!(
        !ok && out["data"]["verified"] == false,
        "a file removed while its claims remain must fail verification: {out}",
    );
    assert_eq!(
        out["data"]["reproduction"]["state"], "not_attempted",
        "the missing file ended it before any replay: {out}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Run verify with extra env, returning (exit_ok, parsed envelope). A verdict
/// prints on stdout; a refusal (`invalid_report`, `verification_workload_too_large`)
/// prints on stderr — so try stdout first, then stderr.
fn verify_with(report: &Path, root: &Path, envs: &[(&str, &str)]) -> (bool, serde_json::Value) {
    let mut cmd = Command::new(BIN);
    cmd.args(["verify", "--report"])
        .arg(report)
        .arg("--root")
        .arg(root);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("run verify");
    let envelope = serde_json::from_slice(&out.stdout)
        .or_else(|_| serde_json::from_slice(&out.stderr))
        .unwrap_or(serde_json::json!({}));
    (out.status.success(), envelope)
}

#[test]
fn a_provenance_free_empty_report_is_refused_against_any_root() {
    // An empty report with its provenance stripped: "I found nothing" that
    // cannot be reproduced. It must be refused whether the current root is empty
    // or full of code — the empty report must never verify against real code.
    let empty_dir = scratch("pf-empty");
    let mut report = analyze(&empty_dir); // an empty report, WITH configuration
    report["data"]
        .as_object_mut()
        .unwrap()
        .remove("analyzer_provenance");
    let path = write_report(&empty_dir, &report);

    for root_tag in ["pf-empty-root", "pf-code-root"] {
        let root = scratch(root_tag);
        if root_tag == "pf-code-root" {
            std::fs::write(root.join("real.py"), "def f():\n    return 1\n").unwrap();
        }
        let (ok, out) = verify_with(&path, &root, &[]);
        assert!(
            !ok,
            "a provenance-free empty report must be refused ({root_tag})"
        );
        assert_eq!(
            out["reason"], "invalid_report",
            "refused as invalid_report ({root_tag}): {out}",
        );
        let _ = std::fs::remove_dir_all(&root);
    }
    let _ = std::fs::remove_dir_all(&empty_dir);
}

#[test]
fn combined_hash_and_replay_bytes_respect_the_aggregate_ceiling() {
    // One ~200 KiB source file. Hashing it fits under a 300 KiB verify budget,
    // and a replay alone would fit too — but the two phases together read it
    // twice (~400 KiB), which crosses the ceiling. The replay must be refused
    // for the WORKLOAD, not blamed on the report.
    let dir = scratch("aggregate");
    let source = "x = 1\n".repeat(34_000); // ~204 KiB, valid Python
    std::fs::write(dir.join("big.py"), &source).unwrap();
    let report = write_report(&dir, &analyze(&dir));

    let budget = (source.len() + source.len() / 2).to_string(); // 1.5x: each phase fits, both don't
    let (ok, out) = verify_with(&report, &dir, &[("MUUNDO_MAX_VERIFY_TOTAL_BYTES", &budget)]);
    assert!(
        !ok,
        "the combined budget is exceeded, so verify must refuse"
    );
    assert_eq!(
        out["reason"], "verification_workload_too_large",
        "the aggregate ceiling refuses before crossing it, blaming the workload: {out}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_unknown_plan_in_the_config_is_refused() {
    let dir = scratch("badplan");
    std::fs::write(dir.join("m.py"), "def f():\n    return 1\n").unwrap();
    let mut report = analyze(&dir);
    report["data"]["analyzer_provenance"]["configuration"]["plan"] = serde_json::json!("bogus");
    let path = write_report(&dir, &report);
    let (ok, out) = verify_with(&path, &dir, &[]);
    assert!(!ok, "an unknown plan must be refused");
    assert_eq!(
        out["reason"], "invalid_report",
        "refused as invalid_report: {out}"
    );
    assert!(
        out["error"].as_str().unwrap_or("").contains("plan"),
        "the refusal names the plan: {out}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_unknown_stateflow_strategy_in_the_config_is_refused() {
    let dir = scratch("badstrat");
    std::fs::write(dir.join("m.py"), "def f():\n    return 1\n").unwrap();
    let mut report = analyze(&dir);
    report["data"]["analyzer_provenance"]["configuration"]["ts_stateflow_strategy"] =
        serde_json::json!("bogus");
    let path = write_report(&dir, &report);
    let (ok, out) = verify_with(&path, &dir, &[]);
    assert!(!ok, "an unknown strategy must be refused");
    assert_eq!(
        out["reason"], "invalid_report",
        "refused as invalid_report: {out}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_cross_filesystem_report_reproduces_unchanged() {
    // The recorded configuration carries `cross_filesystem`, so a report is
    // reproduced with the same setting and an unchanged tree verifies.
    let dir = scratch("xfs");
    std::fs::write(dir.join("m.py"), "def f():\n    return 1\n").unwrap();
    let report_value = analyze(&dir);
    assert!(
        report_value["data"]["analyzer_provenance"]["configuration"]
            .get("cross_filesystem")
            .is_some(),
        "the configuration records cross_filesystem: {}",
        report_value["data"]["analyzer_provenance"]["configuration"],
    );
    let path = write_report(&dir, &report_value);
    let (ok, verified) = verify(&path, &dir);
    assert!(
        ok && verified,
        "an unchanged cross-filesystem report verifies"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Run verify with an explicit `--workspace-base`, returning (exit_ok, envelope).
fn verify_with_base(report: &Path, root: &Path, base: &Path) -> (bool, serde_json::Value) {
    let out = Command::new(BIN)
        .args(["verify", "--report"])
        .arg(report)
        .arg("--root")
        .arg(root)
        .arg("--workspace-base")
        .arg(base)
        .output()
        .expect("run verify");
    let envelope = serde_json::from_slice(&out.stdout)
        .or_else(|_| serde_json::from_slice(&out.stderr))
        .unwrap_or(serde_json::json!({}));
    (out.status.success(), envelope)
}

#[test]
fn a_file_added_past_the_reports_recorded_file_count_is_a_divergence_not_exhaustion() {
    // The report ran with room for many files; pin its RECORDED cap to the two
    // it saw. A third file appearing crosses the REPORT's own ceiling, not the
    // verifier's — so it is a failed-verification verdict, not workload refusal.
    let dir = scratch("recfc");
    std::fs::write(dir.join("a.py"), "def f():\n    return 1\n").unwrap();
    std::fs::write(dir.join("b.py"), "def g():\n    return 2\n").unwrap();
    let mut report = analyze(&dir);
    report["data"]["analyzer_provenance"]["configuration"]["max_file_count"] = serde_json::json!(2);
    let path = write_report(&dir, &report);
    std::fs::write(dir.join("c.py"), "def h():\n    return 3\n").unwrap();

    let (ok, out) = verify_with(&path, &dir, &[]);
    assert!(!ok, "the tree grew past the report's recorded file count");
    assert_eq!(
        out["data"]["verified"], false,
        "a failed-verification verdict: {out}"
    );
    assert_ne!(
        out["reason"], "verification_workload_too_large",
        "the report's own ceiling is a divergence, not verifier exhaustion: {out}",
    );
    let names = out["data"]["divergent_fields"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(
        names.iter().any(|f| f == "source_file_count"),
        "the divergence names the grown dimension: {out}",
    );
    assert_eq!(
        out["data"]["reproduction"]["state"], "diverged",
        "a tree that outgrew its report diverged from it: {out}",
    );
    assert_eq!(
        out["data"]["reproduction"]["reason"], "source_workload_exceeds_report",
        "and the reason tells it from an ordinary field difference: {out}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn bytes_added_past_the_reports_recorded_total_bytes_is_a_divergence_not_exhaustion() {
    let dir = scratch("rectb");
    std::fs::write(dir.join("a.py"), "x = 1\n").unwrap();
    let mut report = analyze(&dir);
    let recorded_total = std::fs::metadata(dir.join("a.py")).unwrap().len();
    report["data"]["analyzer_provenance"]["configuration"]["max_total_bytes"] =
        serde_json::json!(recorded_total);
    let path = write_report(&dir, &report);
    std::fs::write(dir.join("b.py"), "y = 2\ny = 3\ny = 4\n").unwrap();

    let (ok, out) = verify_with(&path, &dir, &[]);
    assert!(!ok, "the tree grew past the report's recorded total bytes");
    assert_eq!(
        out["data"]["verified"], false,
        "a failed-verification verdict: {out}"
    );
    assert_ne!(
        out["reason"], "verification_workload_too_large",
        "the report's own ceiling is a divergence, not verifier exhaustion: {out}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_wider_containment_report_needs_and_accepts_the_workspace_base() {
    // Simulate a server-produced report (containment boundary WIDER than the
    // analysis root, as in the server's
    // `a_link_out_of_the_analysis_root_is_reported_not_refused`): its config
    // records `containment_root_supplied=true`, and the report never stores the
    // absolute boundary — so verification must be given it.
    let base = scratch("wsbase");
    let root = base.join("proj");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("m.py"), "def f():\n    return 1\n").unwrap();
    let mut report = analyze(&root);
    report["data"]["analyzer_provenance"]["configuration"]["containment_root_supplied"] =
        serde_json::json!(true);
    let path = write_report(&base, &report);

    // Missing --workspace-base: refused, naming the missing boundary.
    let (ok, out) = verify_with(&path, &root, &[]);
    assert!(!ok, "a wider-boundary report needs --workspace-base");
    assert_eq!(
        out["reason"], "invalid_root",
        "refused for the missing boundary: {out}"
    );

    // With the correct boundary (root is beneath it): verifies.
    let (ok, out) = verify_with_base(&path, &root, &base);
    assert!(
        ok && out["data"]["verified"] == true,
        "the report verifies with the same workspace boundary: {out}",
    );

    // An incompatible boundary (root NOT beneath it): refused.
    let other = scratch("wsother");
    let (ok, out) = verify_with_base(&path, &root, &other);
    assert!(!ok, "an incompatible boundary is refused");
    assert_eq!(
        out["reason"], "invalid_root",
        "refused for the incompatible boundary: {out}"
    );

    let _ = std::fs::remove_dir_all(&base);
    let _ = std::fs::remove_dir_all(&other);
}

/// A GO MODULE IS CONFIGURATION, and is verified as one.
///
/// `go.mod`'s module path is what makes `example.com/depot/store` a package
/// of this tree, so a report on Go source records the `go.mod` it read and
/// every directory where it looked and found none. An untouched tree
/// verifies; a `go.mod` dropped into a package — which would make it a module
/// of its own, every import of it now leaving the tree — fails; a report
/// whose record for a directory was deleted is refused before any replay.
fn a_go_module(tag: &str) -> PathBuf {
    let dir = scratch(tag);
    std::fs::create_dir_all(dir.join("store")).unwrap();
    std::fs::write(dir.join("go.mod"), "module example.com/depot\n\ngo 1.22\n").unwrap();
    std::fs::write(
        dir.join("store/store.go"),
        "package store\n\nfunc Count() int { return 0 }\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("main.go"),
        "package main\n\nimport \"example.com/depot/store\"\n\nfunc main() { store.Count() }\n",
    )
    .unwrap();
    dir
}

#[test]
fn a_go_module_is_read_recorded_and_verified() {
    let dir = a_go_module("gomod");
    let report = analyze(&dir);
    let data = &report["data"];
    assert_eq!(
        data["config_inputs"][0]["kind"], "go_mod",
        "{}",
        data["config_inputs"]
    );
    assert_eq!(data["config_inputs"][0]["path"], "go.mod");
    let records = data["module_selections"]
        .as_array()
        .expect("module_selections");
    assert_eq!(
        records.len(),
        2,
        "one per directory of Go source: {records:?}"
    );
    let store = records
        .iter()
        .find(|r| r["context"] == "store")
        .expect("store's record");
    assert_eq!(store["candidates"], serde_json::json!(["store/go.mod"]));
    assert_eq!(store["selected"], "go.mod");
    let import = data["dependencies"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["target"] == "example.com/depot/store")
        .expect("the import");
    assert_eq!(import["resolution"], "in_tree");
    assert_eq!(import["resolved_target"], "store/store.go");
    let call = data["call_edges"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["file_path"] == "main.go")
        .expect("the call");
    assert_eq!(call["callee"], "store/store.go::Count");
    let path = write_report(&dir, &report);
    assert_eq!(
        verify(&path, &dir),
        (true, true),
        "an untouched module verifies"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_go_mod_added_below_fails_verification() {
    let dir = a_go_module("gomod-added");
    let path = write_report(&dir, &analyze(&dir));
    std::fs::write(dir.join("store/go.mod"), "module example.com/store\n").unwrap();
    let (ok, out) = verify_with(&path, &dir, &[]);
    assert!(!ok && out["data"]["verified"] == false, "{out}");
    assert!(
        out["data"]["mismatches"]
            .as_array()
            .is_some_and(|m| m.iter().any(|x| x["file"] == "store/go.mod")),
        "and it names the go.mod that appeared: {out}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_report_without_its_go_mod_record_is_refused() {
    let dir = a_go_module("gomod-deleted");
    let mut report = analyze(&dir);
    report["data"]["module_selections"]
        .as_array_mut()
        .unwrap()
        .retain(|r| r["context"] != "store");
    let path = write_report(&dir, &report);
    let (ok, out) = verify_with(&path, &dir, &[]);
    assert!(!ok, "{out}");
    assert_eq!(out["reason"], "invalid_report", "{out}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A COMPOSER MANIFEST IS CONFIGURATION, and is verified as one.
///
/// Its PSR-4 map is what makes `Shop\Store\Count` the file `src/Store/Count.php`
/// rather than `legacy/Store/Count.php`, which ends the same way. A report on
/// PHP source records the `composer.json` it read and every directory where it
/// looked and found none. An untouched tree verifies; a `composer.json`
/// dropped below — which would govern that directory's class names — fails;
/// a report whose record for a directory was deleted is refused.
fn a_composer_project(tag: &str) -> PathBuf {
    let dir = scratch(tag);
    std::fs::create_dir_all(dir.join("src/Store")).unwrap();
    std::fs::create_dir_all(dir.join("legacy/Store")).unwrap();
    std::fs::write(
        dir.join("composer.json"),
        r#"{"autoload": {"psr-4": {"Shop\\": "src/"}}}"#,
    )
    .unwrap();
    let class = "<?php\nnamespace Shop\\Store;\n\nclass Count { public static function of(): int { return 0; } }\n";
    std::fs::write(dir.join("src/Store/Count.php"), class).unwrap();
    std::fs::write(dir.join("legacy/Store/Count.php"), class).unwrap();
    std::fs::write(
        dir.join("src/App.php"),
        "<?php\nnamespace Shop;\n\nuse Shop\\Store\\Count;\n\nfunction main() { return Count::of(); }\n",
    )
    .unwrap();
    dir
}

#[test]
fn a_composer_manifest_is_read_recorded_and_verified() {
    let dir = a_composer_project("composer");
    let report = analyze(&dir);
    let data = &report["data"];
    assert_eq!(
        data["config_inputs"][0]["kind"], "composer_json",
        "{}",
        data["config_inputs"]
    );
    assert_eq!(data["config_inputs"][0]["path"], "composer.json");
    let records = data["composer_selections"]
        .as_array()
        .expect("composer_selections");
    let store = records
        .iter()
        .find(|r| r["context"] == "src/Store")
        .expect("src/Store's record");
    assert_eq!(
        store["candidates"],
        serde_json::json!(["src/Store/composer.json", "src/composer.json"])
    );
    assert_eq!(store["selected"], "composer.json");
    let import = data["dependencies"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["target"] == "Shop.Store.Count")
        .expect("the import");
    assert_eq!(import["resolution"], "in_tree");
    assert_eq!(
        import["resolved_target"], "src/Store/Count.php",
        "the file the map names"
    );
    let path = write_report(&dir, &report);
    assert_eq!(
        verify(&path, &dir),
        (true, true),
        "an untouched project verifies"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_composer_manifest_added_below_fails_verification() {
    let dir = a_composer_project("composer-added");
    let path = write_report(&dir, &analyze(&dir));
    std::fs::write(dir.join("src/Store/composer.json"), "{}").unwrap();
    let (ok, out) = verify_with(&path, &dir, &[]);
    assert!(!ok && out["data"]["verified"] == false, "{out}");
    assert!(
        out["data"]["mismatches"]
            .as_array()
            .is_some_and(|m| m.iter().any(|x| x["file"] == "src/Store/composer.json")),
        "and it names the composer.json that appeared: {out}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_report_without_its_composer_record_is_refused() {
    let dir = a_composer_project("composer-deleted");
    let mut report = analyze(&dir);
    report["data"]["composer_selections"]
        .as_array_mut()
        .unwrap()
        .retain(|r| r["context"] != "src/Store");
    let path = write_report(&dir, &report);
    let (ok, out) = verify_with(&path, &dir, &[]);
    assert!(!ok, "{out}");
    assert_eq!(out["reason"], "invalid_report", "{out}");
    let _ = std::fs::remove_dir_all(&dir);
}
