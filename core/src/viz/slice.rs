//! One unit of a graph, drawn down to its entities.
//!
//! The entity level of a graph is cut at a budget, so a large tree shows a
//! fraction of its entities. A slice is the other way to look: every entity of
//! one unit, the calls between them, and at the edge the entities of other
//! units those calls reach or come from. It reads the report and nothing else.

use super::graph::{
    call_coverage, call_edge, call_stats, entity_node, graph_id, provenance, Edge, Graph, Node,
    ProjectionOptions,
};
use super::identity::{distinct_entities, entity_key};
use super::levels::{is_in_tree, Placement};
use crate::{AnalysisReport, Entity};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

/// The entities of the unit `unit_id`, the calls among them, and the entities
/// of other units on the other end of a call that crosses its edge.
///
/// A boundary entity carries `attributes.boundary = true`; an entity of the
/// unit carries `false`. Only calls with an end inside the unit are edges, so
/// two entities of other units are never joined by a slice. The caps of
/// `options` apply to the unit's entities, to its boundary entities and to the
/// edges, and `provenance.attributes.slice` says what they left out. A unit the
/// report does not have gives an empty graph that says so.
pub fn project_entity_slice(
    report: &AnalysisReport,
    unit_id: &str,
    options: &ProjectionOptions,
) -> Graph {
    let placement = Placement::new(report, options.root.as_deref());
    let by_key: BTreeMap<String, &Entity> = report
        .entities
        .iter()
        .map(|entity| (entity_key(entity), entity))
        .collect();
    let inside = unit_entities(report, &placement, unit_id);
    let shown_inside: Vec<&Entity> = inside.iter().copied().take(options.max_entities).collect();
    let inside_keys: BTreeSet<String> = shown_inside.iter().map(|e| entity_key(e)).collect();
    let boundary = boundary_keys(report, &inside_keys, &by_key, options.max_entities);
    let selected: BTreeSet<String> = inside_keys.union(&boundary).cloned().collect();

    let mut coverage = call_coverage(report, &selected, options);
    let edge_calls = slice_calls(report, &inside_keys, &selected, options.max_call_edges);
    coverage.drawn = edge_calls.len();
    let mut provenance = provenance(report, options, &coverage, None);
    provenance.attributes["slice"] = json!({
        "unit": unit_id,
        "found": !inside.is_empty(),
        "entityCount": inside.len(),
        "shownEntityCount": shown_inside.len(),
        "boundaryEntityCount": boundary.len(),
    });

    let stats = call_stats(report);
    let nodes = selected
        .iter()
        .filter_map(|key| by_key.get(key).map(|entity| (key, *entity)))
        .map(|(key, entity)| {
            let mut node = entity_node(entity, report, &provenance, stats.get(key));
            node.attributes["boundary"] = json!(!inside_keys.contains(key));
            node
        })
        .collect::<Vec<Node>>();
    let edges = edge_calls
        .into_iter()
        .map(|(index, call)| {
            let (source, target) = (
                format!("entity:{}", call.caller),
                format!("entity:{}", call.callee),
            );
            call_edge(index, call, source, target, &provenance)
        })
        .collect::<Vec<Edge>>();

    Graph {
        id: format!("{}#unit:{unit_id}", graph_id(report)),
        nodes,
        edges,
        provenance,
        levels: Vec::new(),
    }
}

/// Every entity of the report whose file is in the unit.
fn unit_entities<'a>(
    report: &'a AnalysisReport,
    placement: &Placement,
    unit_id: &str,
) -> Vec<&'a Entity> {
    distinct_entities(report)
        .into_iter()
        .filter(|entity| placement.unit_of(&entity.file_path) == unit_id)
        .collect()
}

/// The entities outside the unit that a resolved call joins to one inside it,
/// by identity, up to `max`.
fn boundary_keys(
    report: &AnalysisReport,
    inside: &BTreeSet<String>,
    by_key: &BTreeMap<String, &Entity>,
    max: usize,
) -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    for call in report.call_edges.iter().filter(|call| is_in_tree(call)) {
        let (caller_in, callee_in) = (inside.contains(&call.caller), inside.contains(&call.callee));
        let other = match (caller_in, callee_in) {
            (true, false) => &call.callee,
            (false, true) => &call.caller,
            _ => continue,
        };
        if by_key.contains_key(other) {
            keys.insert(other.clone());
        }
    }
    keys.into_iter().take(max).collect()
}

/// The calls the slice draws, each with its index in the report: resolved, with
/// both ends selected and at least one inside the unit.
fn slice_calls<'a>(
    report: &'a AnalysisReport,
    inside: &BTreeSet<String>,
    selected: &BTreeSet<String>,
    max: usize,
) -> Vec<(usize, &'a crate::CallEdge)> {
    report
        .call_edges
        .iter()
        .enumerate()
        .filter(|(_, call)| is_in_tree(call))
        .filter(|(_, call)| selected.contains(&call.caller) && selected.contains(&call.callee))
        .filter(|(_, call)| inside.contains(&call.caller) || inside.contains(&call.callee))
        .take(max)
        .collect()
}
