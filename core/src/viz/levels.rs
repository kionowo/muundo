//! The levels of a graph above its entities: units, then files.
//!
//! Both are read from the report and are whole: a unit or a file is not cut by
//! the entity budget, because a group is the way a reader finds the entities the
//! budget left out. What is drawn between two groups is the count of the calls
//! the report resolved inside the tree, so a call that left the tree adds
//! nothing here, as it adds nothing to the entity level.

use super::identity::{distinct_entities, entity_key};
use super::units::UnitIndex;
use crate::models::CallResolution;
use crate::{AnalysisReport, CallEdge};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::Path;

/// What a level shows of what the report holds.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Partial {
    /// How many of the level's elements are in the graph.
    pub shown: usize,
    /// How many the report has.
    pub total: usize,
}

/// A node of a level above the entities.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LevelNode {
    /// Stable identifier: `unit:<path>` or `file:<path>`.
    pub id: String,
    /// `unit` or `file`.
    pub kind: String,
    /// Human-readable text: a unit's name, a file's path.
    pub label: String,
    /// Facts about the group: its path and what it holds.
    pub attributes: Value,
    /// The node one level up that holds this one; a unit has none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
}

/// Calls between two groups, counted.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LevelEdge {
    /// Stable identifier built from both ends.
    pub id: String,
    /// Identifier of the calling group.
    pub source: String,
    /// Identifier of the called group.
    pub target: String,
    /// Relationship kind; calls.
    pub kind: String,
    /// How many resolved calls the edge stands for.
    pub weight: u64,
    /// Where the number comes from.
    pub attributes: Value,
}

/// One level of a graph, coarse to fine.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphLevel {
    /// `unit`, `file` or `entity`.
    pub id: String,
    /// Human-readable name of the level.
    pub label: String,
    /// The level's nodes. Absent on `entity`, whose nodes are the graph's own.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nodes: Option<Vec<LevelNode>>,
    /// The level's edges. Absent on `entity`, whose edges are the graph's own.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub edges: Option<Vec<LevelEdge>>,
    /// What this level left out of what the report holds.
    pub partial: Partial,
}

/// Where each entity and each call of a report sits: its file, its unit.
pub(super) struct Placement<'a> {
    /// The file of every entity, by its identity in the graph.
    entity_files: BTreeMap<String, &'a str>,
    /// The unit of every file the report names.
    units: UnitIndex,
}

impl<'a> Placement<'a> {
    /// Place the report's entities and files. `root` is where manifests are
    /// looked for; without one, units are the first path segment.
    pub(super) fn new(report: &'a AnalysisReport, root: Option<&Path>) -> Self {
        let entity_files = report
            .entities
            .iter()
            .map(|entity| (entity_key(entity), entity.file_path.as_str()))
            .collect();
        let files = report
            .entities
            .iter()
            .map(|entity| entity.file_path.as_str())
            .chain(report.call_edges.iter().map(|call| call.file_path.as_str()));
        let units = UnitIndex::new(files, root, &report.repository_name);
        Self {
            entity_files,
            units,
        }
    }

    /// The file a call is made from: its caller's, else where it is written.
    pub(super) fn caller_file<'c>(&'c self, call: &'c CallEdge) -> &'c str {
        self.entity_files
            .get(call.caller.as_str())
            .copied()
            .unwrap_or(call.file_path.as_str())
    }

    /// The file a call reaches, when its callee is an entity of the report.
    pub(super) fn callee_file<'c>(&'c self, call: &CallEdge) -> Option<&'c str> {
        self.entity_files.get(call.callee.as_str()).copied()
    }

    /// The unit of a file; the root unit for a file the report does not name.
    pub(super) fn unit_of(&self, file: &str) -> &str {
        self.units.unit_of(file).unwrap_or(".")
    }

    /// The display name of a unit.
    pub(super) fn unit_label<'b>(&'b self, unit: &'b str) -> &'b str {
        self.units.label(unit)
    }
}

/// Whether a call ended on an entity of the tree.
pub(super) fn is_in_tree(call: &CallEdge) -> bool {
    matches!(call.resolution, Some(CallResolution::InTree))
}

/// The calls between two different files, counted by the pair they join.
fn file_calls<'a>(
    placement: &'a Placement<'a>,
    report: &'a AnalysisReport,
) -> BTreeMap<(&'a str, &'a str), u64> {
    let mut totals = BTreeMap::new();
    for call in report.call_edges.iter().filter(|call| is_in_tree(call)) {
        let Some(to) = placement.callee_file(call) else {
            continue;
        };
        let from = placement.caller_file(call);
        if from != to {
            *totals.entry((from, to)).or_insert(0) += 1;
        }
    }
    totals
}

/// The same calls, counted by the pair of units they join.
fn unit_calls<'a>(
    placement: &'a Placement<'a>,
    files: &BTreeMap<(&str, &str), u64>,
) -> BTreeMap<(&'a str, &'a str), u64> {
    let mut totals = BTreeMap::new();
    for ((from, to), weight) in files {
        let (from, to) = (placement.unit_of(from), placement.unit_of(to));
        if from != to {
            *totals.entry((from, to)).or_insert(0) += weight;
        }
    }
    totals
}

/// How many entities each file holds, with the files a call joins even when no
/// entity of the report is in them.
fn entity_counts<'a>(
    report: &'a AnalysisReport,
    files: &BTreeMap<(&'a str, &'a str), u64>,
) -> BTreeMap<&'a str, usize> {
    let mut counts = BTreeMap::new();
    for entity in distinct_entities(report) {
        *counts.entry(entity.file_path.as_str()).or_insert(0) += 1;
    }
    for (from, to) in files.keys() {
        counts.entry(*from).or_insert(0);
        counts.entry(*to).or_insert(0);
    }
    counts
}

/// The edges between groups, in the order of the pairs they join.
fn level_edges(prefix: &str, totals: &BTreeMap<(&str, &str), u64>) -> Vec<LevelEdge> {
    totals
        .iter()
        .map(|((from, to), weight)| LevelEdge {
            id: format!("{prefix}-edge:{prefix}:{from}->{prefix}:{to}"),
            source: format!("{prefix}:{from}"),
            target: format!("{prefix}:{to}"),
            kind: "calls".into(),
            weight: *weight,
            attributes: json!({ "aggregates": "calls", "resolution": "in_tree" }),
        })
        .collect()
}

/// A node per file, held by its unit.
fn file_nodes(placement: &Placement, counts: &BTreeMap<&str, usize>) -> Vec<LevelNode> {
    counts
        .iter()
        .map(|(file, entities)| LevelNode {
            id: format!("file:{file}"),
            kind: "file".into(),
            label: (*file).to_owned(),
            attributes: json!({
                "filePath": file,
                "entityCount": entities,
                "unit": placement.unit_of(file),
            }),
            parent_id: Some(format!("unit:{}", placement.unit_of(file))),
        })
        .collect()
}

/// A node per unit, with what its files hold.
fn unit_nodes(placement: &Placement, counts: &BTreeMap<&str, usize>) -> Vec<LevelNode> {
    let mut held: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
    for (file, entities) in counts {
        let slot = held.entry(placement.unit_of(file)).or_default();
        slot.0 += 1;
        slot.1 += entities;
    }
    held.into_iter()
        .map(|(unit, (files, entities))| LevelNode {
            id: format!("unit:{unit}"),
            kind: "unit".into(),
            label: placement.unit_label(unit).to_owned(),
            attributes: json!({
                "path": unit,
                "fileCount": files,
                "entityCount": entities,
            }),
            parent_id: None,
        })
        .collect()
}

/// One whole level: every node and edge it has, none cut.
fn whole_level(id: &str, label: &str, nodes: Vec<LevelNode>, edges: Vec<LevelEdge>) -> GraphLevel {
    let count = nodes.len();
    GraphLevel {
        id: id.into(),
        label: label.into(),
        nodes: Some(nodes),
        edges: Some(edges),
        partial: Partial {
            shown: count,
            total: count,
        },
    }
}

/// The three levels of the graph, coarse to fine. The entity level carries its
/// cut and nothing else: its nodes are the graph's own.
pub(super) fn build(
    placement: &Placement,
    report: &AnalysisReport,
    shown_entities: usize,
) -> Vec<GraphLevel> {
    let files = file_calls(placement, report);
    let counts = entity_counts(report, &files);
    let units = unit_calls(placement, &files);
    vec![
        whole_level(
            "unit",
            "Units",
            unit_nodes(placement, &counts),
            level_edges("unit", &units),
        ),
        whole_level(
            "file",
            "Files",
            file_nodes(placement, &counts),
            level_edges("file", &files),
        ),
        GraphLevel {
            id: "entity".into(),
            label: "Entities".into(),
            nodes: None,
            edges: None,
            partial: Partial {
                shown: shown_entities,
                total: distinct_entities(report).len(),
            },
        },
    ]
}

/// What `provenance.attributes.levels` says of the levels: their ids, how many
/// elements each shows of how many, and how many edges join them.
pub(super) fn summary(levels: &[GraphLevel], drawn_calls: usize) -> Value {
    levels
        .iter()
        .map(|level| {
            json!({
                "id": level.id,
                "count": level.partial.shown,
                "total": level.partial.total,
                "edgeCount": level.edges.as_ref().map_or(drawn_calls, Vec::len),
            })
        })
        .collect()
}
