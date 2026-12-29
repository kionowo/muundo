//! A unit can be drawn down to its entities, and any element of a graph can be
//! described, from the report alone.
//!
//! The tree is the one the aggregation tests use: unit `a` holds three
//! functions that call each other and two that it calls, and reaches `h1` in
//! unit `b`; two of `a`'s functions call `h1`.

use muundo_core::viz::describe::{describe, EvidenceSection, MAX_LISTED_CALLS};
use muundo_core::viz::graph::ProjectionOptions;
use muundo_core::viz::slice::project_entity_slice;
use muundo_core::AnalysisReport;
use serde_json::Value;
use std::path::{Path, PathBuf};

/// A throwaway directory that belongs to exactly this call.
fn scratch(tag: &str) -> PathBuf {
    static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-slice-{tag}-{}-{}",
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

/// The tree: calls inside a file, across files, across units, and out of the tree.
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

/// The report of `root`, and the options that find its units.
fn analysed(root: &Path) -> (AnalysisReport, ProjectionOptions) {
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: root.to_path_buf(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    let options = ProjectionOptions {
        root: Some(root.to_path_buf()),
        ..ProjectionOptions::default()
    };
    (report, options)
}

/// A node of a serialised graph, by id.
fn node<'a>(graph: &'a Value, id: &str) -> &'a Value {
    graph["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["id"] == id)
        .unwrap_or_else(|| panic!("a node {id}"))
}

/// The ids of a graph's nodes, sorted.
fn node_ids(graph: &Value) -> Vec<String> {
    let mut ids: Vec<String> = graph["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["id"].as_str().unwrap().to_owned())
        .collect();
    ids.sort();
    ids
}

/// The edges of a graph as `source -> target`, sorted.
fn edge_pairs(graph: &Value) -> Vec<String> {
    let mut pairs: Vec<String> = graph["edges"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            format!(
                "{} -> {}",
                e["source"].as_str().unwrap().rsplit("::").next().unwrap(),
                e["target"].as_str().unwrap().rsplit("::").next().unwrap(),
            )
        })
        .collect();
    pairs.sort();
    pairs
}

/// A unit's slice holds its own entities, their calls, and the entities across
/// its edge that those calls reach, marked.
#[test]
fn a_slice_is_a_unit_with_its_boundary_marked() {
    let dir = scratch("slice");
    call_tree(&dir);
    let (report, options) = analysed(&dir);
    let slice = serde_json::to_value(project_entity_slice(&report, "a", &options)).unwrap();

    assert_eq!(
        node_ids(&slice),
        [
            "entity:a/one.py::f1",
            "entity:a/one.py::f2",
            "entity:a/one.py::local",
            "entity:a/two.py::g1",
            "entity:a/two.py::g2",
            "entity:b/three.py::h1",
        ]
    );
    for inside in ["a/one.py::f1", "a/two.py::g2"] {
        let n = node(&slice, &format!("entity:{inside}"));
        assert_eq!(n["attributes"]["boundary"], false, "{inside}");
    }
    let across = node(&slice, "entity:b/three.py::h1");
    assert_eq!(across["attributes"]["boundary"], true);
    assert_eq!(across["parentId"], "file:b/three.py");
    assert_eq!(
        edge_pairs(&slice),
        [
            "f1 -> g1",
            "f1 -> g2",
            "f1 -> h1",
            "f1 -> local",
            "f2 -> f1",
            "f2 -> g1",
            "f2 -> h1"
        ]
    );
    assert_eq!(
        slice["provenance"]["attributes"]["slice"]["boundaryEntityCount"],
        1
    );
    assert!(slice.get("levels").is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Seen from the other side, the unit is one entity and the boundary is the
/// callers; two entities across the edge are never joined to each other.
#[test]
fn a_slice_never_joins_two_boundary_entities() {
    let dir = scratch("other-side");
    call_tree(&dir);
    let (report, options) = analysed(&dir);
    let slice = serde_json::to_value(project_entity_slice(&report, "b", &options)).unwrap();

    assert_eq!(
        node_ids(&slice),
        [
            "entity:a/one.py::f1",
            "entity:a/one.py::f2",
            "entity:b/three.py::h1"
        ]
    );
    assert_eq!(
        node(&slice, "entity:a/one.py::f2")["attributes"]["boundary"],
        true
    );
    assert_eq!(
        edge_pairs(&slice),
        ["f1 -> h1", "f2 -> h1"],
        "f2 -> f1 joins two boundary entities"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A unit the report does not have is an empty graph that says why.
#[test]
fn a_slice_of_a_unit_that_is_not_there_says_so() {
    let dir = scratch("absent");
    call_tree(&dir);
    let (report, options) = analysed(&dir);
    let slice = serde_json::to_value(project_entity_slice(&report, "missing", &options)).unwrap();
    assert_eq!(slice["nodes"].as_array().unwrap().len(), 0);
    assert_eq!(slice["provenance"]["attributes"]["slice"]["found"], false);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The value of a row of a section, by label.
fn value<'a>(sections: &'a [EvidenceSection], section: &str, label: &str) -> &'a str {
    let found = sections
        .iter()
        .find(|s| s.id == section)
        .unwrap_or_else(|| panic!("a section {section}"));
    &found
        .rows
        .iter()
        .find(|r| r.label == label)
        .unwrap_or_else(|| panic!("a row {label} in {section}: {:?}", found.rows))
        .value
}

/// An entity: where it is, what it is, its metrics, its calls by resolution,
/// and the excerpt the report kept.
#[test]
fn an_entity_is_described_from_its_report_entry() {
    let dir = scratch("entity");
    call_tree(&dir);
    let (report, options) = analysed(&dir);
    let sections = describe(&report, "entity:a/one.py::f1", &options);

    let ids: Vec<&str> = sections.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, ["identity", "metrics", "calls", "snippet"]);
    assert_eq!(value(&sections, "identity", "Location"), "a/one.py:9-13");
    assert_eq!(value(&sections, "identity", "Kind"), "function");
    assert_eq!(value(&sections, "identity", "Visibility"), "public");
    assert_eq!(value(&sections, "metrics", "Fan-out"), "4");
    assert_eq!(value(&sections, "calls", "Outgoing in_tree"), "4");
    assert_eq!(value(&sections, "calls", "Incoming in_tree"), "1");
    assert!(value(&sections, "snippet", "Source").starts_with("def f1():"));
    let _ = std::fs::remove_dir_all(&dir);
}

/// A file and a unit: how many entities and files, and their calls by resolution.
#[test]
fn a_file_and_a_unit_are_described_by_what_they_hold_and_call() {
    let dir = scratch("groups");
    call_tree(&dir);
    let (report, options) = analysed(&dir);

    let file = describe(&report, "file:a/one.py", &options);
    assert_eq!(value(&file, "contents", "Entities"), "3");
    assert_eq!(value(&file, "contents", "Files"), "1");
    assert_eq!(value(&file, "calls", "Outgoing in_tree"), "7");
    assert_eq!(value(&file, "calls", "Outgoing outside"), "1");
    assert_eq!(value(&file, "calls", "Incoming in_tree"), "2");

    let unit = describe(&report, "unit:a", &options);
    assert_eq!(value(&unit, "contents", "Entities"), "5");
    assert_eq!(value(&unit, "contents", "Files"), "2");
    assert_eq!(value(&unit, "calls", "Outgoing in_tree"), "7");
    let _ = std::fs::remove_dir_all(&dir);
}

/// An aggregated edge lists the calls under it, each with its place.
#[test]
fn an_aggregated_edge_lists_the_calls_it_counts() {
    let dir = scratch("edge");
    call_tree(&dir);
    let (report, options) = analysed(&dir);

    let sections = describe(&report, "file-edge:file:a/one.py->file:a/two.py", &options);
    assert_eq!(sections.len(), 1);
    assert_eq!(sections[0].id, "underlying-calls");
    assert_eq!(sections[0].total, 3);
    let mut rows: Vec<(&str, &str)> = sections[0]
        .rows
        .iter()
        .map(|r| (r.label.as_str(), r.value.as_str()))
        .collect();
    rows.sort_unstable();
    assert_eq!(
        rows,
        [
            ("a/one.py::f1 -> a/two.py::g1", "a/one.py:11"),
            ("a/one.py::f1 -> a/two.py::g2", "a/one.py:12"),
            ("a/one.py::f2 -> a/two.py::g1", "a/one.py:19"),
        ]
    );

    let units = describe(&report, "unit-edge:unit:a->unit:b", &options);
    assert_eq!(units[0].total, 2);
    let _ = std::fs::remove_dir_all(&dir);
}

/// An edge of many calls lists a bounded number and keeps the total.
#[test]
fn a_long_list_of_calls_is_bounded_and_counted() {
    let dir = scratch("bounded");
    let mut caller = String::from("from a.two import g1\n\n\n");
    for index in 0..(MAX_LISTED_CALLS + 10) {
        caller.push_str(&format!("def c{index}():\n    return g1()\n\n\n"));
    }
    write_tree(
        &dir,
        &[
            ("a/one.py", caller.as_str()),
            ("a/two.py", "def g1():\n    return 1\n"),
        ],
    );
    let (report, options) = analysed(&dir);
    let sections = describe(&report, "file-edge:file:a/one.py->file:a/two.py", &options);
    assert_eq!(sections[0].rows.len(), MAX_LISTED_CALLS);
    assert_eq!(sections[0].total, MAX_LISTED_CALLS + 10);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A reference the report does not know describes nothing, and a made-up edge
/// lists no calls.
#[test]
fn an_unknown_element_has_no_description() {
    let dir = scratch("unknown");
    call_tree(&dir);
    let (report, options) = analysed(&dir);
    for reference in [
        "entity:a/one.py::nope",
        "file:nope.py",
        "unit:nope",
        "file-edge:file:a/two.py->file:a/one.py",
        "contract:0",
        "nonsense",
    ] {
        assert!(
            describe(&report, reference, &options).is_empty(),
            "{reference}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}
