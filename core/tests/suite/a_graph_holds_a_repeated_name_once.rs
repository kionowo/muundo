//! A name defined twice in a file is one identity: the graph, its levels, its
//! counts and a slice of it hold it once.

use muundo_core::viz::graph::project_with_options;
use muundo_core::viz::graph::ProjectionOptions;
use muundo_core::viz::slice::project_entity_slice;
use muundo_core::AnalysisReport;
use std::collections::BTreeSet;

fn report() -> AnalysisReport {
    let entity = |name: &str, line: usize| {
        serde_json::json!({
            "name": name, "qualified_name": format!("a.py::{name}"), "file_path": "a.py",
            "line_number": line, "type": "function", "visibility": "public",
        })
    };
    serde_json::from_value(serde_json::json!({
        "repository_name": "demo", "version": "test", "extracted_at": "2026-09-25T00:00:00Z",
        "entities": [entity("again", 1), entity("again", 5), entity("other", 9)],
        "call_edges": [], "dependencies": [], "metrics_by_entity": {}, "hotspots": [],
        "fragility": {"score": 0.0, "level": "low", "risk_factors": []},
        "boundary_contracts": [], "metadata": {}, "file_hashes": {},
    }))
    .expect("a report")
}

#[test]
fn a_repeated_name_is_one_node_and_is_counted_once() {
    let graph = project_with_options(&report(), &ProjectionOptions::default());
    let ids: BTreeSet<&str> = graph.nodes.iter().map(|node| node.id.as_str()).collect();
    assert_eq!(ids.len(), graph.nodes.len());
    assert_eq!(graph.nodes.len(), 2);

    let json = serde_json::to_value(&graph).expect("serializes");
    let facts = &json["provenance"]["attributes"];
    assert_eq!(facts["shownEntityCount"], 2);
    assert_eq!(facts["repeatedEntityCount"], 1);
    assert_eq!(json["levels"][2]["partial"]["shown"], 2);
    assert_eq!(json["levels"][2]["partial"]["total"], 2);
    assert_eq!(
        json["levels"][1]["nodes"][0]["attributes"]["entityCount"],
        2
    );

    let slice = project_entity_slice(&report(), ".", &ProjectionOptions::default());
    assert_eq!(slice.nodes.len(), 2);
}

/// The budget is spent on distinct entities, not on their repetitions.
#[test]
fn a_repetition_does_not_use_up_the_budget() {
    let options = ProjectionOptions {
        max_entities: 2,
        ..ProjectionOptions::default()
    };
    let graph = project_with_options(&report(), &options);
    assert_eq!(graph.nodes.len(), 2);
}
