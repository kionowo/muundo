//! `muundo/graph@1` only ever grows: what a consumer read before it still reads.
//!
//! The golden below was written by the build that shipped before the graph
//! gained its levels. A graph read today, with the additions taken out, has to
//! be that document again — `id`, `nodes`, `edges` and `provenance`, value for
//! value. The additions are named once here and nowhere else: `parentId` on an
//! entity node, `levels` on the graph, and `levels` among the provenance
//! attributes.

use muundo_core::viz::graph::project;
use serde_json::Value;

/// The fixture: two files, one resolved call, one call that leaves the tree.
fn write_fixture(root: &std::path::Path) {
    std::fs::create_dir_all(root.join("app")).unwrap();
    std::fs::write(
        root.join("app/util.py"),
        "def helper():\n    return 1\n\n\ndef unused():\n    return 2\n",
    )
    .unwrap();
    std::fs::write(
        root.join("app/main.py"),
        "from app.util import helper\n\n\ndef entry():\n    print(1)\n    return helper()\n",
    )
    .unwrap();
}

/// What a run changes from one build or hour to the next: the clock, the
/// engine's version and the snapshot digest that names the engine.
fn without_the_volatile(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for key in ["extractedAt", "reportVersion", "snapshotId"] {
                if let Some(slot) = map.get_mut(key) {
                    *slot = Value::String("<volatile>".into());
                }
            }
            map.values_mut().for_each(without_the_volatile);
        }
        Value::Array(items) => items.iter_mut().for_each(without_the_volatile),
        _ => {}
    }
}

/// Take out the provenance addition: `levels` among the attributes, which
/// are the objects that carry the schema version.
fn without_the_levels_attribute(value: &mut Value) {
    match value {
        Value::Object(map) => {
            if map.contains_key("schemaVersion") {
                map.remove("levels");
            }
            map.values_mut().for_each(without_the_levels_attribute);
        }
        Value::Array(items) => items.iter_mut().for_each(without_the_levels_attribute),
        _ => {}
    }
}

/// Take out the three additions, wherever they sit.
fn without_the_additions(graph: &mut Value) {
    let root = graph.as_object_mut().expect("a graph is an object");
    root.remove("levels");
    for node in root["nodes"].as_array_mut().expect("nodes").iter_mut() {
        node.as_object_mut().expect("a node").remove("parentId");
    }
    without_the_levels_attribute(graph);
}

/// The graph of the fixture, as the build before the levels wrote it.
#[test]
fn the_unchanged_parts_of_the_graph_are_the_ones_it_always_had() {
    let parent = std::env::temp_dir().join(format!("muundo-graph-golden-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&parent);
    let root = parent.join("demo");
    write_fixture(&root);
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: root.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    let mut graph = serde_json::to_value(project(&report)).unwrap();
    let _ = std::fs::remove_dir_all(&parent);

    without_the_additions(&mut graph);
    graph["id"] = Value::String("<volatile>".into());
    without_the_volatile(&mut graph);

    // Through text and back, so a float is the one a reader of the document
    // gets, not the one the process held.
    let graph: Value =
        serde_json::from_str(&serde_json::to_string_pretty(&graph).unwrap()).unwrap();
    let golden_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/graph_before_levels.json");
    let golden: Value =
        serde_json::from_str(&std::fs::read_to_string(&golden_path).expect("the golden exists"))
            .unwrap();
    assert!(
        graph == golden,
        "the graph no longer reads as it did before the levels"
    );
}
