//! A graph groups files into units, and units and files count the calls between
//! them.
//!
//! The unit of a file is the nearest directory above it that holds a manifest of
//! the build, else the first segment of its path. Every tree below is written
//! for the test: no manifest or source in it belongs to anything else.

use muundo_core::viz::graph::{project_with_options, Graph, ProjectionOptions};
use serde_json::Value;
use std::path::{Path, PathBuf};

/// A throwaway directory that belongs to exactly this call.
fn scratch(tag: &str) -> PathBuf {
    static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-units-{tag}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("a scratch dir");
    dir
}

/// Write `files` (path, text) under `root`, creating the directories.
fn write_tree(root: &Path, files: &[(&str, &str)]) {
    for (path, text) in files {
        let target = root.join(path);
        std::fs::create_dir_all(target.parent().expect("a parent")).unwrap();
        std::fs::write(target, text).unwrap();
    }
}

/// Analyse `root` and project it with units found in it, under `options`.
fn graph_of(root: &Path, options: ProjectionOptions) -> Graph {
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: root.to_path_buf(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    project_with_options(&report, &options)
}

/// The graph of a tree, units found under its root.
fn graph_in(root: &Path) -> Value {
    let options = ProjectionOptions {
        root: Some(root.to_path_buf()),
        ..ProjectionOptions::default()
    };
    serde_json::to_value(graph_of(root, options)).unwrap()
}

/// The level of a serialised graph with this id.
fn level<'a>(graph: &'a Value, id: &str) -> &'a Value {
    graph["levels"]
        .as_array()
        .expect("levels")
        .iter()
        .find(|level| level["id"] == id)
        .unwrap_or_else(|| panic!("a level named {id}"))
}

/// `(id, label)` of every unit of the graph, in the order the graph gives.
fn units(graph: &Value) -> Vec<(String, String)> {
    level(graph, "unit")["nodes"]
        .as_array()
        .expect("unit nodes")
        .iter()
        .map(|n| {
            (
                n["attributes"]["path"].as_str().unwrap().to_owned(),
                n["label"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

/// The `parentId` of the file node for `path`.
fn unit_of_file(graph: &Value, path: &str) -> String {
    let id = format!("file:{path}");
    level(graph, "file")["nodes"]
        .as_array()
        .expect("file nodes")
        .iter()
        .find(|n| n["id"] == id.as_str())
        .unwrap_or_else(|| panic!("a file node for {path}"))["parentId"]
        .as_str()
        .expect("a file has a unit")
        .to_owned()
}

fn pair(id: &str, label: &str) -> (String, String) {
    (id.to_owned(), label.to_owned())
}

/// A Cargo workspace: each member is a unit, named by its `[package]`.
#[test]
fn a_cargo_workspace_is_one_unit_per_member() {
    let dir = scratch("cargo");
    write_tree(
        &dir,
        &[
            ("Cargo.toml", "[workspace]\nmembers = [\"crates/*\"]\n"),
            (
                "crates/alpha/Cargo.toml",
                "[package]\nname = \"alpha-core\"\nversion = \"0.1.0\"\n",
            ),
            ("crates/alpha/src/lib.rs", "pub fn first() -> u32 { 1 }\n"),
            (
                "crates/beta/Cargo.toml",
                "[package]\nname = \"beta\"\nversion = \"0.1.0\"\n",
            ),
            (
                "crates/beta/src/deep/mod.rs",
                "pub fn second() -> u32 { 2 }\n",
            ),
        ],
    );
    let graph = graph_in(&dir);
    assert_eq!(
        units(&graph),
        vec![
            pair("crates/alpha", "alpha-core"),
            pair("crates/beta", "beta")
        ]
    );
    assert_eq!(
        unit_of_file(&graph, "crates/beta/src/deep/mod.rs"),
        "unit:crates/beta"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// npm workspaces: each package is a unit, named by its `"name"`; a file under
/// the root manifest alone belongs to the root unit.
#[test]
fn npm_workspaces_are_one_unit_per_package() {
    let dir = scratch("npm");
    write_tree(
        &dir,
        &[
            (
                "package.json",
                "{\"name\": \"demo\", \"workspaces\": [\"packages/*\"]}",
            ),
            ("packages/web/package.json", "{\"name\": \"@demo/web\"}"),
            (
                "packages/web/src/index.ts",
                "export function render(): number { return 1; }\n",
            ),
            ("packages/api/package.json", "{\"name\": \"@demo/api\"}"),
            (
                "packages/api/server.ts",
                "export function serve(): number { return 2; }\n",
            ),
            (
                "scripts/build.ts",
                "export function build(): number { return 3; }\n",
            ),
        ],
    );
    let graph = graph_in(&dir);
    let found = units(&graph);
    assert!(
        found.contains(&pair("packages/web", "@demo/web")),
        "{found:?}"
    );
    assert!(
        found.contains(&pair("packages/api", "@demo/api")),
        "{found:?}"
    );
    assert_eq!(unit_of_file(&graph, "scripts/build.ts"), "unit:.");
    assert!(found.contains(&pair(".", "demo")), "{found:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Go: a module is a unit, named by its `module` line.
#[test]
fn a_go_module_is_a_unit_named_by_its_module_line() {
    let dir = scratch("go");
    write_tree(
        &dir,
        &[
            ("svc/go.mod", "module example.com/svc\n\ngo 1.21\n"),
            (
                "svc/main.go",
                "package main\n\nfunc Run() int { return 1 }\n",
            ),
            ("lib/go.mod", "module example.com/lib\n"),
            (
                "lib/util/util.go",
                "package util\n\nfunc Help() int { return 2 }\n",
            ),
        ],
    );
    let graph = graph_in(&dir);
    assert_eq!(
        units(&graph),
        vec![
            pair("lib", "example.com/lib"),
            pair("svc", "example.com/svc")
        ]
    );
    assert_eq!(unit_of_file(&graph, "lib/util/util.go"), "unit:lib");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Python: a `pyproject.toml` makes a unit, named by `[project] name`.
#[test]
fn a_python_project_is_a_unit_named_by_its_pyproject() {
    let dir = scratch("python");
    write_tree(
        &dir,
        &[
            (
                "libs/core/pyproject.toml",
                "[project]\nname = \"core-lib\"\n",
            ),
            ("libs/core/core/mod.py", "def one():\n    return 1\n"),
            (
                "apps/cli/pyproject.toml",
                "[tool.poetry]\nname = \"cli-app\"\n",
            ),
            ("apps/cli/main.py", "def two():\n    return 2\n"),
        ],
    );
    let graph = graph_in(&dir);
    assert_eq!(
        units(&graph),
        vec![pair("apps/cli", "cli-app"), pair("libs/core", "core-lib")]
    );
    assert_eq!(
        unit_of_file(&graph, "libs/core/core/mod.py"),
        "unit:libs/core"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// With no manifest anywhere, a file's unit is the first segment of its path,
/// named for the directory; a file at the root is in the root unit, named for
/// the repository.
#[test]
fn without_a_manifest_the_unit_is_the_first_directory() {
    let dir = scratch("fallback");
    write_tree(
        &dir,
        &[
            ("alpha/deep/a.py", "def a():\n    return 1\n"),
            ("beta/b.py", "def b():\n    return 2\n"),
            ("top.py", "def t():\n    return 3\n"),
        ],
    );
    let graph = graph_in(&dir);
    let name = dir.file_name().unwrap().to_str().unwrap().to_owned();
    assert_eq!(
        units(&graph),
        vec![
            pair(".", &name),
            pair("alpha", "alpha"),
            pair("beta", "beta")
        ]
    );
    assert_eq!(unit_of_file(&graph, "alpha/deep/a.py"), "unit:alpha");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A graph projected without the tree it came from has no manifest to read, so
/// it falls back to the first segment even where a manifest exists.
#[test]
fn without_the_root_there_is_no_manifest_to_find() {
    let dir = scratch("noroot");
    write_tree(
        &dir,
        &[
            ("crates/alpha/Cargo.toml", "[package]\nname = \"alpha\"\n"),
            ("crates/alpha/src/lib.rs", "pub fn one() -> u32 { 1 }\n"),
        ],
    );
    let graph = serde_json::to_value(graph_of(&dir, ProjectionOptions::default())).unwrap();
    assert_eq!(
        unit_of_file(&graph, "crates/alpha/src/lib.rs"),
        "unit:crates"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Source of the aggregation tree: five calls cross a file, two of them cross a
/// unit, and the rest stay where they began.
fn call_tree(root: &Path) {
    write_tree(
        root,
        &[
            (
                "a/one.py",
                "from a.two import g1, g2\nfrom b.three import h1\n\n\ndef local():\n    return 0\n\n\ndef f1():\n    local()\n    g1()\n    g2()\n    return h1()\n\n\ndef f2():\n    print(1)\n    f1()\n    g1()\n    return h1()\n",
            ),
            (
                "a/two.py",
                "def g1():\n    return 1\n\n\ndef g2():\n    return 2\n",
            ),
            ("b/three.py", "def h1():\n    return 3\n"),
        ],
    );
}

/// The edge of a level from `from` to `to`, or none.
fn edge<'a>(graph: &'a Value, level_id: &str, from: &str, to: &str) -> Option<&'a Value> {
    let prefix = if level_id == "unit" { "unit" } else { "file" };
    level(graph, level_id)["edges"]
        .as_array()?
        .iter()
        .find(|e| {
            e["source"] == format!("{prefix}:{from}") && e["target"] == format!("{prefix}:{to}")
        })
}

/// An edge between groups weighs the calls it stands for, and a call inside a
/// group is no edge at all.
#[test]
fn an_aggregated_edge_weighs_its_calls_and_a_group_has_no_edge_to_itself() {
    let dir = scratch("weights");
    call_tree(&dir);
    let graph = graph_in(&dir);

    let file_weight =
        |from, to| edge(&graph, "file", from, to).map(|e| e["weight"].as_u64().unwrap());
    assert_eq!(file_weight("a/one.py", "a/two.py"), Some(3));
    assert_eq!(file_weight("a/one.py", "b/three.py"), Some(2));
    assert_eq!(file_weight("a/one.py", "a/one.py"), None);
    assert_eq!(
        level(&graph, "file")["edges"].as_array().unwrap().len(),
        2,
        "the calls inside one.py and the call that leaves the tree add nothing"
    );

    let unit_weight =
        |from, to| edge(&graph, "unit", from, to).map(|e| e["weight"].as_u64().unwrap());
    assert_eq!(unit_weight("a", "b"), Some(2));
    assert_eq!(unit_weight("a", "a"), None);
    assert_eq!(level(&graph, "unit")["edges"].as_array().unwrap().len(), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The levels say what they hold, whole, while the entity level keeps its cut;
/// and every entity names the file that holds it.
#[test]
fn the_levels_are_whole_where_the_entities_are_cut() {
    let dir = scratch("cut");
    call_tree(&dir);
    let options = ProjectionOptions {
        max_entities: 2,
        root: Some(dir.clone()),
        ..ProjectionOptions::default()
    };
    let graph = serde_json::to_value(graph_of(&dir, options)).unwrap();

    assert_eq!(graph["nodes"].as_array().unwrap().len(), 2);
    assert_eq!(
        level(&graph, "unit")["partial"],
        serde_json::json!({"shown": 2, "total": 2})
    );
    assert_eq!(
        level(&graph, "file")["partial"],
        serde_json::json!({"shown": 3, "total": 3})
    );
    let entity = level(&graph, "entity");
    assert_eq!(
        entity["partial"],
        serde_json::json!({"shown": 2, "total": 6})
    );
    assert!(entity.get("nodes").is_none() && entity.get("edges").is_none());
    for node in graph["nodes"].as_array().unwrap() {
        let file = node["attributes"]["filePath"].as_str().unwrap();
        assert_eq!(node["parentId"], format!("file:{file}"));
    }
    let summary = &graph["provenance"]["attributes"]["levels"];
    let ids: Vec<&str> = summary
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["unit", "file", "entity"]);
    assert_eq!(summary[0]["count"], 2);
    assert_eq!(summary[1]["count"], 3);
    assert_eq!(summary[2]["count"], 2);
    let _ = std::fs::remove_dir_all(&dir);
}
