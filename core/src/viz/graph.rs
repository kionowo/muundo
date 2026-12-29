//! Renderer-neutral graph projection of a Muundo analysis report.
//!
//! The projection exposes facts already present in a report. It does not run
//! analysis, choose a layout, or turn unresolved calls into relationships.

use super::identity::{distinct_entities, entity_key, enum_text};
use super::levels::{self, GraphLevel, Placement};
use crate::{AnalysisReport, BoundaryContract, CallEdge, Entity};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

const PRODUCER: &str = "muundo";
const SCHEMA_VERSION: &str = "muundo/graph@1";

/// Limits applied while projecting a report for an interactive visualization.
#[derive(Debug, Clone)]
pub struct ProjectionOptions {
    /// Maximum number of report entities emitted as graph nodes.
    pub max_entities: usize,
    /// Maximum number of resolved calls emitted as graph edges.
    pub max_call_edges: usize,
    /// Maximum number of boundary contracts emitted as graph nodes.
    pub max_boundary_contracts: usize,
    /// The tree the report was made from. Its manifests name the units the
    /// graph groups files into; without it every file falls back to the first
    /// segment of its path.
    pub root: Option<PathBuf>,
}

impl Default for ProjectionOptions {
    /// Caps chosen so the graph stays one a person can move around in: 500
    /// entities, 2 000 calls, 500 contracts. What they left out is counted in
    /// [`Provenance`], so a reader can see that the picture is partial.
    fn default() -> Self {
        Self {
            max_entities: 500,
            max_call_edges: 2_000,
            max_boundary_contracts: 500,
            root: None,
        }
    }
}

/// Renderer-neutral graph derived from one Muundo analysis report.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Graph {
    /// Stable identifier derived from the report snapshot or repository.
    pub id: String,
    /// Entity and boundary-contract nodes selected from the report.
    pub nodes: Vec<Node>,
    /// Resolved call relationships whose endpoints are present in the graph nodes.
    pub edges: Vec<Edge>,
    /// Evidence describing the report and projection that produced this graph.
    pub provenance: Provenance,
    /// The unit, file and entity levels, coarse to fine. The entity level
    /// carries only its cut: its nodes and edges are `nodes` and `edges` above.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub levels: Vec<GraphLevel>,
}

/// A graph node representing a reported entity or boundary contract.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Node {
    /// Stable graph-local node identifier.
    pub id: String,
    /// Graph node kind, including the originating Muundo entity or contract kind.
    pub kind: String,
    /// Human-readable text for labels and accessible renderers.
    pub label: String,
    /// Source facts preserved from the analysis report.
    pub attributes: Value,
    /// Evidence shared by this node and the graph that contains it.
    pub provenance: Provenance,
    /// The file node that holds this entity. Absent on a contract.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
}

/// A graph edge representing a resolved call reported by Muundo.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Edge {
    /// Stable graph-local edge identifier.
    pub id: String,
    /// Identifier of the caller node.
    pub source: String,
    /// Identifier of the callee node.
    pub target: String,
    /// Relationship kind; currently calls.
    pub kind: String,
    /// Source facts about the call resolution.
    pub attributes: Value,
    /// Evidence shared by this edge and the graph that contains it.
    pub provenance: Provenance,
}

/// Evidence that lets consumers assess a projected graph's origin and limits.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Provenance {
    /// Tool that produced the projection.
    pub producer: &'static str,
    /// Optional immutable identifier of the source analysis snapshot.
    pub snapshot_id: Option<String>,
    /// Source repository named by the analysis report.
    pub source: String,
    /// Completeness, counts, limits, and report-level risk facts.
    pub attributes: Value,
}

/// Projects the report with conservative, interactive defaults.
pub fn project(report: &AnalysisReport) -> Graph {
    project_with_options(report, &ProjectionOptions::default())
}

/// Projects the report into the JSON graph shape.
///
/// Only calls whose two endpoints are selected report entities become edges.
/// An unresolved or external callee therefore never becomes a fabricated node.
pub fn project_with_options(report: &AnalysisReport, options: &ProjectionOptions) -> Graph {
    let distinct = distinct_entities(report);
    let selected: Vec<&Entity> = distinct
        .iter()
        .copied()
        .take(options.max_entities)
        .collect();
    let selected_names: BTreeSet<String> =
        selected.iter().map(|entity| entity_key(entity)).collect();
    let call_coverage = call_coverage(report, &selected_names, options);
    let call_stats = call_stats(report);
    let placement = Placement::new(report, options.root.as_deref());
    let levels = levels::build(&placement, report, selected.len());
    let provenance = provenance(
        report,
        options,
        &call_coverage,
        Some(levels::summary(&levels, call_coverage.drawn)),
    );
    let mut nodes: Vec<Node> = selected
        .iter()
        .map(|entity| {
            entity_node(
                entity,
                report,
                &provenance,
                call_stats.get(&entity_key(entity)),
            )
        })
        .collect();
    let edges = call_edges(report, &selected_names, options, &provenance);
    nodes.extend(contract_nodes(report, options, &provenance));

    Graph {
        id: graph_id(report),
        nodes,
        edges,
        provenance,
        levels,
    }
}

/// The graph's identity: the snapshot of the report, else its repository.
pub(super) fn graph_id(report: &AnalysisReport) -> String {
    format!(
        "muundo:{}",
        report
            .snapshot_id
            .as_deref()
            .unwrap_or(&report.repository_name)
    )
}

/// The resolved calls whose two ends are selected entities, up to the cap.
fn call_edges(
    report: &AnalysisReport,
    selected_names: &BTreeSet<String>,
    options: &ProjectionOptions,
    provenance: &Provenance,
) -> Vec<Edge> {
    let mut edges = Vec::new();
    for (index, call) in report.call_edges.iter().enumerate() {
        if edges.len() >= options.max_call_edges {
            break;
        }
        let source = format!("entity:{}", call.caller);
        let target = format!("entity:{}", call.callee);
        if selected_names.contains(&call.caller) && selected_names.contains(&call.callee) {
            edges.push(call_edge(index, call, source, target, provenance));
        }
    }
    edges
}

/// The boundary contracts that fit the cap, one node each.
fn contract_nodes(
    report: &AnalysisReport,
    options: &ProjectionOptions,
    provenance: &Provenance,
) -> Vec<Node> {
    report
        .boundary_contracts
        .iter()
        .take(options.max_boundary_contracts)
        .enumerate()
        .map(|(index, contract)| contract_node(index, contract, provenance))
        .collect()
}

/// The evidence block every node and edge carries.
///
/// The counts are the report's OWN totals, beside the limits this projection
/// applied — `entityCount` against `shownEntityCount`. A graph that shows 500
/// of 4 000 entities says so, rather than looking complete.
///
/// `levels` says what each level of the graph shows of what the report has;
/// a graph with no levels leaves it out.
pub(super) fn provenance(
    report: &AnalysisReport,
    options: &ProjectionOptions,
    call_coverage: &CallCoverage,
    levels: Option<Value>,
) -> Provenance {
    let mut attributes = json!({
            "schemaVersion": SCHEMA_VERSION,
            "reportVersion": report.version,
            "extractedAt": report.extracted_at,
            "complete": report.is_complete(),
            "entityCount": report.entities.len(),
            "callEdgeCount": report.call_edges.len(),
            "callCoverage": {
                "drawn": call_coverage.drawn,
                "inTree": call_coverage.in_tree,
                "outside": call_coverage.outside,
                "undetermined": call_coverage.undetermined,
                "unresolved": call_coverage.unresolved,
                "excludedByEntityCap": call_coverage.excluded_by_entity_cap,
                "excludedByEdgeCap": call_coverage.excluded_by_edge_cap,
            },
            "boundaryContractCount": report.boundary_contracts.len(),
            "shownEntityCount": distinct_entities(report).len().min(options.max_entities),
            "shownCallEdgeLimit": options.max_call_edges,
            "shownBoundaryContractCount": report.boundary_contracts.len().min(options.max_boundary_contracts),
            "skippedFileCount": report.skipped_files.len(),
            "partialAnalysisCount": report.partial_analysis.len(),
            "fragility": report.fragility,
            "riskIndex": report.risk_index,
            "production": report.production,
    });
    // Said only where it happens: the picture then holds fewer entities than
    // the report lists, without having cut any.
    let repeated = report.entities.len() - distinct_entities(report).len();
    if repeated > 0 {
        attributes["repeatedEntityCount"] = json!(repeated);
    }
    if let (Some(levels), Some(map)) = (levels, attributes.as_object_mut()) {
        map.insert("levels".into(), levels);
    }
    Provenance {
        producer: PRODUCER,
        snapshot_id: report.snapshot_id.clone(),
        source: report.repository_name.clone(),
        attributes,
    }
}

/// Counts calls by their resolution and by whether this projection can draw them.
/// What became of every call in the report, and how many the picture draws.
#[derive(Default)]
pub(super) struct CallCoverage {
    /// Calls the graph draws as edges.
    pub(super) drawn: usize,
    in_tree: usize,
    outside: usize,
    undetermined: usize,
    unresolved: usize,
    excluded_by_entity_cap: usize,
    excluded_by_edge_cap: usize,
}

/// Count the report's calls once, by answer and by whether the graph draws it.
pub(super) fn call_coverage(
    report: &AnalysisReport,
    selected_names: &BTreeSet<String>,
    options: &ProjectionOptions,
) -> CallCoverage {
    let mut coverage = CallCoverage::default();

    for call in &report.call_edges {
        let resolution = enum_text(&call.resolution);
        count_resolution(&mut coverage, &resolution);
        count_drawn_call(&mut coverage, call, &resolution, selected_names, options);
    }

    coverage
}

/// One call, added to the tally for the answer it carries.
fn count_resolution(coverage: &mut CallCoverage, resolution: &str) {
    match resolution {
        "in_tree" => coverage.in_tree += 1,
        "outside" => coverage.outside += 1,
        "undetermined" => coverage.undetermined += 1,
        "unresolved" => coverage.unresolved += 1,
        _ => {}
    }
}

/// Whether this call reaches the picture, and if not, which cap kept it out.
///
/// Only a call that ends inside the tree can be drawn: an edge to `String::new`
/// would have to invent a node for it. Of those, one whose caller or callee the
/// entity cap left out cannot be drawn either, and past `max_call_edges` the
/// rest are counted and dropped.
fn count_drawn_call(
    coverage: &mut CallCoverage,
    call: &CallEdge,
    resolution: &str,
    selected_names: &BTreeSet<String>,
    options: &ProjectionOptions,
) {
    if resolution != "in_tree" {
        return;
    }

    if !selected_names.contains(&call.caller) || !selected_names.contains(&call.callee) {
        coverage.excluded_by_entity_cap += 1;
    } else if coverage.drawn < options.max_call_edges {
        coverage.drawn += 1;
    } else {
        coverage.excluded_by_edge_cap += 1;
    }
}

/// How many calls reach one entity and leave it, split by the answer each
/// carries.
#[derive(Default)]
pub(super) struct CallStats {
    incoming: usize,
    outgoing: usize,
    incoming_by_resolution: BTreeMap<String, usize>,
    outgoing_by_resolution: BTreeMap<String, usize>,
}

/// The in and out counts for every entity the report names, keyed by its
/// qualified name.
pub(super) fn call_stats(report: &AnalysisReport) -> BTreeMap<String, CallStats> {
    let mut stats = BTreeMap::<String, CallStats>::new();

    for call in &report.call_edges {
        let resolution = enum_text(&call.resolution);
        let outgoing = stats.entry(call.caller.clone()).or_default();
        outgoing.outgoing += 1;
        *outgoing
            .outgoing_by_resolution
            .entry(resolution.clone())
            .or_default() += 1;

        let incoming = stats.entry(call.callee.clone()).or_default();
        incoming.incoming += 1;
        *incoming
            .incoming_by_resolution
            .entry(resolution)
            .or_default() += 1;
    }

    stats
}

/// One reported entity as a node, labelled by its qualified name - or by its
/// bare name where it has none.
pub(super) fn entity_node(
    entity: &Entity,
    report: &AnalysisReport,
    provenance: &Provenance,
    calls: Option<&CallStats>,
) -> Node {
    let key = entity_key(entity);
    Node {
        id: format!("entity:{key}"),
        kind: format!("entity:{}", enum_text(&entity.entity_type)),
        label: if entity.qualified_name.is_empty() {
            entity.name.clone()
        } else {
            entity.qualified_name.clone()
        },
        attributes: json!({
            "name": entity.name,
            "qualifiedName": entity.qualified_name,
            "filePath": entity.file_path,
            "lineNumber": entity.line_number,
            "endLine": entity.end_line,
            "visibility": entity.visibility,
            "documented": entity.documented,
            "nonProduction": entity.non_production,
            "entryPoint": entity.entry_point,
            "contentDigest": entity.content_digest,
            "sourceSnippet": entity.source_snippet,
            "inputs": entity.parameters,
            "returnedInputs": entity.returns_args.iter().filter_map(|index| entity.parameters.get(*index as usize)).collect::<Vec<_>>(),
            "calls": calls.map(|calls| json!({
                "incoming": calls.incoming,
                "outgoing": calls.outgoing,
                "incomingByResolution": calls.incoming_by_resolution,
                "outgoingByResolution": calls.outgoing_by_resolution,
            })).unwrap_or_else(|| json!({
                "incoming": 0,
                "outgoing": 0,
                "incomingByResolution": {},
                "outgoingByResolution": {},
            })),
            "metrics": report.metrics_by_entity.get(&key),
            "hotspot": report.hotspots.iter().find(|hotspot| hotspot.entity == key),
            "reachableFromEntry": report.reachable_from_entry.contains(&key),
            "metadata": entity.metadata,
        }),
        provenance: provenance.clone(),
        parent_id: Some(format!("file:{}", entity.file_path)),
    }
}

/// One boundary contract as a node. The index is its identity: a contract has
/// no name of its own.
fn contract_node(index: usize, contract: &BoundaryContract, provenance: &Provenance) -> Node {
    Node {
        id: format!("contract:{index}"),
        kind: format!("boundary:{}", enum_text(&contract.kind)),
        label: contract_label(contract),
        attributes: json!({
            "kind": contract.kind,
            "method": contract.method,
            "value": contract.value,
            "filePath": contract.file_path,
            "lineNumber": contract.line_number,
        }),
        provenance: provenance.clone(),
        parent_id: None,
    }
}

/// One resolved call as an edge, carrying how it was resolved: its
/// `resolution`, the rule that placed it, the server that proved it where one
/// did, and the name the source wrote where resolution replaced it.
pub(super) fn call_edge(
    index: usize,
    call: &CallEdge,
    source: String,
    target: String,
    provenance: &Provenance,
) -> Edge {
    Edge {
        id: format!("call:{index}"),
        source,
        target,
        kind: "calls".into(),
        attributes: json!({
            "filePath": call.file_path,
            "lineNumber": call.line_number,
            "resolution": call.resolution,
            "resolvedBy": call.resolved_by,
            "placedBy": call.placed_by,
            "wrote": call.wrote,
        }),
        provenance: provenance.clone(),
    }
}

/// What a contract node is labelled with: its method and value together where
/// it has a method — `GET /users` — and the value alone where it has none.
fn contract_label(contract: &BoundaryContract) -> String {
    match &contract.method {
        Some(method) => format!("{method} {}", contract.value),
        None => contract.value.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn report() -> AnalysisReport {
        serde_json::from_value(json!({
            "repository_name": "demo",
            "version": "test",
            "snapshot_id": "snapshot-1",
            "extracted_at": "2026-09-25T00:00:00Z",
            "entities": [
                {"name": "entry", "qualified_name": "src/lib.rs::entry", "type": "function", "file_path": "src/lib.rs", "line_number": 1},
                {"name": "helper", "qualified_name": "src/lib.rs::helper", "type": "function", "file_path": "src/lib.rs", "line_number": 2}
            ],
            "dependencies": [],
            "call_edges": [
                {"caller": "src/lib.rs::entry", "callee": "src/lib.rs::helper", "file_path": "src/lib.rs", "line_number": 1, "resolution": "in_tree"},
                {"caller": "src/lib.rs::entry", "callee": "external::missing", "file_path": "src/lib.rs", "line_number": 1, "resolution": "undetermined"},
                {"caller": "src/lib.rs::entry", "callee": "std::io::stdout", "file_path": "src/lib.rs", "line_number": 2, "resolution": "outside"},
                {"caller": "src/lib.rs::entry", "callee": "crate::unknown", "file_path": "src/lib.rs", "line_number": 3, "resolution": "unresolved"}
            ],
            "metrics_by_entity": {},
            "fragility": {"score": 0.0, "level": "low", "risk_factors": []},
            "hotspots": [],
            "boundary_contracts": [
                {"kind": "http_route", "method": "GET", "value": "/orders/{}", "file_path": "src/lib.rs", "line_number": 1}
            ],
            "metadata": {},
            "file_hashes": {}
        }))
        .expect("test report parses")
    }

    #[test]
    fn preserves_selected_facts_without_inventing_external_call_nodes() {
        let graph = project(&report());
        assert_eq!(
            graph
                .nodes
                .iter()
                .filter(|node| node.kind == "entity:function")
                .count(),
            2
        );
        assert!(graph
            .nodes
            .iter()
            .any(|node| node.kind == "boundary:http_route" && node.label == "GET /orders/{}"));
        assert_eq!(graph.edges.len(), 1);
        assert_eq!(
            graph.provenance.attributes["callCoverage"],
            json!({
                "drawn": 1,
                "inTree": 1,
                "outside": 1,
                "undetermined": 1,
                "unresolved": 1,
                "excludedByEntityCap": 0,
                "excludedByEdgeCap": 0,
            })
        );
        assert_eq!(graph.edges[0].source, "entity:src/lib.rs::entry");
        assert_eq!(graph.provenance.snapshot_id.as_deref(), Some("snapshot-1"));
        assert_eq!(graph.provenance.attributes["entityCount"], 2);
        let entry = graph
            .nodes
            .iter()
            .find(|node| node.id == "entity:src/lib.rs::entry")
            .expect("entry node exists");
        assert_eq!(entry.attributes["calls"]["outgoing"], 4);
        assert_eq!(
            entry.attributes["calls"]["outgoingByResolution"]["outside"],
            1
        );
        assert_eq!(entry.attributes["reachableFromEntry"], false);
        assert!(entry.attributes["metrics"].is_null());
        assert!(entry.attributes["hotspot"].is_null());
    }
}
