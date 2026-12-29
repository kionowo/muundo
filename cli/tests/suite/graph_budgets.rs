//! `analyze --graph` takes its budgets from the environment, like every other
//! limit of muundo, and answers with the levels beside the entities.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU32, Ordering};

const BIN: &str = env!("CARGO_BIN_EXE_muundo");

/// A throwaway directory that belongs to exactly this call.
fn scratch(tag: &str) -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-graph-budget-{tag}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// A tree of one unit with five functions, calls among them and two routes.
fn tree() -> PathBuf {
    let dir = scratch("tree");
    std::fs::write(
        dir.join("m.py"),
        "from flask import Flask\n\napp = Flask(__name__)\n\n\n@app.get(\"/ping\")\ndef ping():\n    return run()\n\n\n@app.post(\"/pong\")\ndef pong():\n    return other()\n\n\ndef helper():\n    return 1\n\n\ndef other():\n    return 2\n\n\ndef run():\n    helper()\n    other()\n    return helper()\n",
    )
    .unwrap();
    dir
}

/// Run `analyze --graph` on `root` with environment variables set.
fn graph(root: &Path, envs: &[(&str, &str)]) -> Output {
    let mut command = Command::new(BIN);
    command.args(["analyze", "--root"]).arg(root).args([
        "--graph",
        "--boundary-contracts",
        "--output",
        "json",
    ]);
    for (key, value) in envs {
        command.env(key, value);
    }
    command.output().expect("run analyze --graph")
}

/// The `data.graph` of a successful run.
fn graph_of(root: &Path, envs: &[(&str, &str)]) -> serde_json::Value {
    let out = graph(root, envs);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mut envelope: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json");
    envelope["data"]["graph"].take()
}

/// How many of a graph's nodes are entities.
fn entity_nodes(graph: &serde_json::Value) -> usize {
    graph["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|n| n["kind"].as_str().unwrap().starts_with("entity:"))
        .count()
}

/// With no variable the caps are the ones the graph has always had, and the
/// levels are there beside them.
#[test]
fn without_a_variable_the_budgets_are_the_defaults() {
    let dir = tree();
    let graph = graph_of(&dir, &[]);
    let attributes = &graph["provenance"]["attributes"];
    assert_eq!(attributes["shownCallEdgeLimit"], 2000);
    assert_eq!(attributes["shownEntityCount"], attributes["entityCount"]);
    let ids: Vec<&str> = graph["levels"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["unit", "file", "entity"]);
    assert_eq!(graph["levels"][1]["nodes"][0]["parentId"], "unit:.");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Each variable cuts its own budget, and the cut is counted, not hidden.
#[test]
fn each_variable_sets_its_own_budget() {
    let dir = tree();

    let entities = graph_of(&dir, &[("MUUNDO_GRAPH_MAX_ENTITIES", "2")]);
    assert_eq!(entity_nodes(&entities), 2);
    assert_eq!(entities["levels"][2]["partial"]["shown"], 2);
    assert!(entities["levels"][2]["partial"]["total"].as_u64().unwrap() > 2);
    assert_eq!(
        entities["levels"][1]["partial"]["shown"], 1,
        "the file level is whole"
    );

    let calls = graph_of(&dir, &[("MUUNDO_GRAPH_MAX_CALLS", "1")]);
    assert_eq!(calls["edges"].as_array().unwrap().len(), 1);
    assert!(
        calls["provenance"]["attributes"]["callCoverage"]["excludedByEdgeCap"]
            .as_u64()
            .unwrap()
            >= 1
    );

    let all = graph_of(&dir, &[]);
    let contracts = |graph: &serde_json::Value| {
        graph["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|n| n["kind"].as_str().unwrap().starts_with("boundary:"))
            .count()
    };
    assert_eq!(contracts(&all), 2, "both routes are contracts");
    let none = graph_of(&dir, &[("MUUNDO_GRAPH_MAX_CONTRACTS", "1")]);
    assert_eq!(contracts(&none), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A variable that is not a positive integer is a wrong request: exit 2, naming
/// the variable, before any analysis.
#[test]
fn a_budget_that_is_not_a_positive_integer_is_refused_with_exit_2() {
    let dir = tree();
    for key in [
        "MUUNDO_GRAPH_MAX_ENTITIES",
        "MUUNDO_GRAPH_MAX_CALLS",
        "MUUNDO_GRAPH_MAX_CONTRACTS",
    ] {
        for bad in ["abc", "0", "-3", "1.5", ""] {
            let out = graph(&dir, &[(key, bad)]);
            assert_eq!(out.status.code(), Some(2), "{key}={bad:?}");
            let text = String::from_utf8_lossy(&out.stderr).to_string()
                + &String::from_utf8_lossy(&out.stdout);
            assert!(text.contains(key), "the refusal names {key}: {text}");
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// The budgets are the graph's: a run that asks for no graph does not read them.
#[test]
fn a_budget_is_not_read_when_no_graph_is_asked_for() {
    let dir = tree();
    let out = Command::new(BIN)
        .args(["analyze", "--root"])
        .arg(&dir)
        .env("MUUNDO_GRAPH_MAX_ENTITIES", "abc")
        .output()
        .unwrap();
    assert!(out.status.success());
    let _ = std::fs::remove_dir_all(&dir);
}
