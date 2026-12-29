//! What the report says of one element of a graph, in sections a person reads.
//!
//! Everything here is read from the report that is already in hand. Nothing is
//! analysed again, and a source file is never opened: the excerpt of an entity
//! is the one the report kept.

use super::graph::ProjectionOptions;
use super::identity::{entity_key, enum_text};
use super::levels::{is_in_tree, Placement};
use crate::{AnalysisReport, CallEdge, Entity};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

/// The most underlying calls an aggregated edge lists. The section still says
/// how many there are.
pub const MAX_LISTED_CALLS: usize = 50;

/// One fact about an element: what it is and what the report says of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EvidenceRow {
    /// What the fact is about.
    pub label: String,
    /// What the report says.
    pub value: String,
}

/// A titled group of facts about one element.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EvidenceSection {
    /// Stable name of the section: `identity`, `metrics`, `calls`, `snippet`,
    /// `contents` or `underlying-calls`.
    pub id: String,
    /// Human-readable title.
    pub title: String,
    /// The facts, bounded.
    pub rows: Vec<EvidenceRow>,
    /// How many facts the section stands for before it was bounded.
    pub total: usize,
}

/// A group of entities a node of the file or unit level stands for.
enum Group<'a> {
    /// The entities of one file.
    File(&'a str),
    /// The entities of one unit.
    Unit(&'a str),
}

impl Group<'_> {
    /// Whether a file belongs to the group.
    fn holds(&self, placement: &Placement, file: &str) -> bool {
        match self {
            Group::File(path) => file == *path,
            Group::Unit(unit) => placement.unit_of(file) == *unit,
        }
    }
}

/// The sections that describe an element of a graph, named by the identifier
/// its node or edge carries: `entity:…`, `file:…`, `unit:…`, or an aggregated
/// edge `file-edge:…` and `unit-edge:…`.
///
/// An identifier the report does not know gives no sections. `options.root`
/// is how units are found, as in the projection.
pub fn describe(
    report: &AnalysisReport,
    element_ref: &str,
    options: &ProjectionOptions,
) -> Vec<EvidenceSection> {
    let placement = Placement::new(report, options.root.as_deref());
    match element_ref.split_once(':') {
        Some(("entity", key)) => entity_sections(report, key),
        Some(("file", path)) => group_sections(report, &placement, &Group::File(path)),
        Some(("unit", unit)) => group_sections(report, &placement, &Group::Unit(unit)),
        Some((kind @ ("file-edge" | "unit-edge"), ends)) => {
            edge_sections(report, &placement, kind, ends)
        }
        _ => Vec::new(),
    }
}

/// A section from its rows; the total is the rows' count.
fn section(id: &str, title: &str, rows: Vec<EvidenceRow>) -> EvidenceSection {
    let total = rows.len();
    EvidenceSection {
        id: id.into(),
        title: title.into(),
        rows,
        total,
    }
}

/// One row.
fn row(label: impl Into<String>, value: impl Into<String>) -> EvidenceRow {
    EvidenceRow {
        label: label.into(),
        value: value.into(),
    }
}

/// An entity: where it is, what it is, how it measures, how it is called, and
/// the excerpt the report kept.
fn entity_sections(report: &AnalysisReport, key: &str) -> Vec<EvidenceSection> {
    let Some(entity) = report.entities.iter().find(|e| entity_key(e) == key) else {
        return Vec::new();
    };
    let mut sections = vec![identity_section(entity)];
    sections.extend(metrics_section(report, key));
    sections.push(entity_calls_section(report, key));
    sections.extend(snippet_section(entity));
    sections
}

/// File and line, kind and visibility.
fn identity_section(entity: &Entity) -> EvidenceSection {
    let span = match entity.end_line {
        Some(end) if end != entity.line_number => format!("{}-{end}", entity.line_number),
        _ => entity.line_number.to_string(),
    };
    section(
        "identity",
        "Identity",
        vec![
            row("Location", format!("{}:{span}", entity.file_path)),
            row("Kind", enum_text(&entity.entity_type)),
            row("Visibility", enum_text(&entity.visibility)),
        ],
    )
}

/// Fan-in, fan-out, cyclomatic complexity and depth, where the report has them.
fn metrics_section(report: &AnalysisReport, key: &str) -> Option<EvidenceSection> {
    let metrics = report.metrics_by_entity.get(key)?;
    Some(section(
        "metrics",
        "Metrics",
        vec![
            row("Fan-in", metrics.fan_in.to_string()),
            row("Fan-out", metrics.fan_out.to_string()),
            row(
                "Cyclomatic complexity",
                metrics.cyclomatic_complexity.to_string(),
            ),
            row("Depth", metrics.depth.to_string()),
        ],
    ))
}

/// The calls that reach and leave one entity, counted by resolution.
fn entity_calls_section(report: &AnalysisReport, key: &str) -> EvidenceSection {
    let outgoing = count_by_resolution(report.call_edges.iter().filter(|c| c.caller == key));
    let incoming = count_by_resolution(report.call_edges.iter().filter(|c| c.callee == key));
    section("calls", "Calls", resolution_rows(&outgoing, &incoming))
}

/// The excerpt of an entity the report kept, where it kept one.
fn snippet_section(entity: &Entity) -> Option<EvidenceSection> {
    let snippet = entity.source_snippet.as_ref()?;
    Some(section("snippet", "Excerpt", vec![row("Source", snippet)]))
}

/// How many of these calls each resolution answers for.
fn count_by_resolution<'a>(calls: impl Iterator<Item = &'a CallEdge>) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    for call in calls {
        *counts.entry(enum_text(&call.resolution)).or_insert(0) += 1;
    }
    counts
}

/// Outgoing rows, then incoming rows, one per resolution, each with its count.
fn resolution_rows(
    outgoing: &BTreeMap<String, usize>,
    incoming: &BTreeMap<String, usize>,
) -> Vec<EvidenceRow> {
    let mut rows = Vec::new();
    for (direction, counts) in [("Outgoing", outgoing), ("Incoming", incoming)] {
        for (resolution, count) in counts {
            rows.push(row(format!("{direction} {resolution}"), count.to_string()));
        }
    }
    rows
}

/// A file or a unit: what it holds and the calls that cross its entities.
fn group_sections(
    report: &AnalysisReport,
    placement: &Placement,
    group: &Group,
) -> Vec<EvidenceSection> {
    let held: Vec<&Entity> = report
        .entities
        .iter()
        .filter(|entity| group.holds(placement, &entity.file_path))
        .collect();
    if held.is_empty() {
        return Vec::new();
    }
    let files: BTreeSet<&str> = held.iter().map(|e| e.file_path.as_str()).collect();
    let contents = section(
        "contents",
        "Contents",
        vec![
            row("Entities", held.len().to_string()),
            row("Files", files.len().to_string()),
        ],
    );
    vec![contents, group_calls_section(report, placement, group)]
}

/// The calls leaving and reaching a group, counted by resolution.
fn group_calls_section(
    report: &AnalysisReport,
    placement: &Placement,
    group: &Group,
) -> EvidenceSection {
    let outgoing = count_by_resolution(
        report
            .call_edges
            .iter()
            .filter(|call| group.holds(placement, placement.caller_file(call))),
    );
    let incoming = count_by_resolution(report.call_edges.iter().filter(|call| {
        placement
            .callee_file(call)
            .is_some_and(|file| group.holds(placement, file))
    }));
    section("calls", "Calls", resolution_rows(&outgoing, &incoming))
}

/// An aggregated edge: the calls it counts, each with its caller, callee and
/// place, bounded, with the total.
fn edge_sections(
    report: &AnalysisReport,
    placement: &Placement,
    kind: &str,
    ends: &str,
) -> Vec<EvidenceSection> {
    let prefix = kind.trim_end_matches("-edge");
    let Some((from, to)) = ends.split_once("->") else {
        return Vec::new();
    };
    let (Some(from), Some(to)) = (edge_end(from, prefix), edge_end(to, prefix)) else {
        return Vec::new();
    };
    let group_of = |file: &str| -> String {
        if prefix == "unit" {
            placement.unit_of(file).to_owned()
        } else {
            file.to_owned()
        }
    };
    let rows = underlying_calls(report, placement, |call, callee_file| {
        group_of(placement.caller_file(call)) == from && group_of(callee_file) == to
    });
    if rows.is_empty() {
        return Vec::new();
    }
    let total = rows.len();
    let listed: Vec<EvidenceRow> = rows.into_iter().take(MAX_LISTED_CALLS).collect();
    vec![EvidenceSection {
        id: "underlying-calls".into(),
        title: "Underlying calls".into(),
        rows: listed,
        total,
    }]
}

/// What follows `prefix:` in one end of an edge identifier.
fn edge_end<'a>(end: &'a str, prefix: &str) -> Option<&'a str> {
    end.strip_prefix(prefix)?.strip_prefix(':')
}

/// The resolved calls `joins` accepts, as rows of caller, callee and place.
fn underlying_calls(
    report: &AnalysisReport,
    placement: &Placement,
    joins: impl Fn(&CallEdge, &str) -> bool,
) -> Vec<EvidenceRow> {
    report
        .call_edges
        .iter()
        .filter(|call| is_in_tree(call))
        .filter_map(|call| {
            let callee_file = placement.callee_file(call)?;
            joins(call, callee_file).then(|| {
                row(
                    format!("{} -> {}", call.caller, call.callee),
                    format!("{}:{}", call.file_path, call.line_number),
                )
            })
        })
        .collect()
}
