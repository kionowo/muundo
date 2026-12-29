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
use std::collections::{BTreeMap, BTreeSet, HashMap};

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

/// The sections that describe an element of a graph, named by the identifier
/// its node or edge carries: `entity:…`, `file:…`, `unit:…`, an aggregated
/// edge `file-edge:…` and `unit-edge:…`, or a call `call:…`.
///
/// An identifier the report does not know gives no sections. `options.root`
/// is how units are found, as in the projection. To describe many elements,
/// build one [`Describer`] instead.
pub fn describe(
    report: &AnalysisReport,
    element_ref: &str,
    options: &ProjectionOptions,
) -> Vec<EvidenceSection> {
    Describer::new(report, options).describe(element_ref)
}

/// Calls, by their index in the report, grouped under a name.
type Calls<K> = HashMap<K, Vec<usize>>;

/// What a report says of its elements, indexed once so that describing every
/// element of a graph does not read the whole report for each.
pub struct Describer<'a> {
    report: &'a AnalysisReport,
    entities: HashMap<String, &'a Entity>,
    by_caller: Calls<&'a str>,
    by_callee: Calls<&'a str>,
    files: Groups<'a>,
    units: Groups<'a>,
}

/// The entities and calls of every file, or of every unit.
#[derive(Default)]
struct Groups<'a> {
    held: HashMap<String, Vec<&'a Entity>>,
    outgoing: Calls<String>,
    incoming: Calls<String>,
    between: Calls<(String, String)>,
}

impl<'a> Groups<'a> {
    /// Files a call under the group it leaves and, where known, the one it
    /// reaches; an in-tree call also under the pair.
    fn add_call(&mut self, index: usize, from: &str, to: Option<&str>, in_tree: bool) {
        self.outgoing
            .entry(from.to_owned())
            .or_default()
            .push(index);
        let Some(to) = to else {
            return;
        };
        self.incoming.entry(to.to_owned()).or_default().push(index);
        if in_tree {
            let pair = (from.to_owned(), to.to_owned());
            self.between.entry(pair).or_default().push(index);
        }
    }
}

impl<'a> Describer<'a> {
    /// Indexes a report; `options.root` is how units are found.
    pub fn new(report: &'a AnalysisReport, options: &ProjectionOptions) -> Self {
        let placement = Placement::new(report, options.root.as_deref());
        let mut describer = Describer {
            report,
            entities: HashMap::new(),
            by_caller: HashMap::new(),
            by_callee: HashMap::new(),
            files: Groups::default(),
            units: Groups::default(),
        };
        describer.index_entities(&placement);
        describer.index_calls(&placement);
        describer
    }

    /// Entities by identity, by file and by unit.
    fn index_entities(&mut self, placement: &Placement) {
        for entity in &self.report.entities {
            self.entities.entry(entity_key(entity)).or_insert(entity);
            let file = entity.file_path.as_str();
            let unit = placement.unit_of(file);
            self.files
                .held
                .entry(file.to_owned())
                .or_default()
                .push(entity);
            self.units
                .held
                .entry(unit.to_owned())
                .or_default()
                .push(entity);
        }
    }

    /// Calls by their ends, and by the files and units they cross.
    fn index_calls(&mut self, placement: &Placement) {
        for (index, call) in self.report.call_edges.iter().enumerate() {
            self.by_caller.entry(&call.caller).or_default().push(index);
            self.by_callee.entry(&call.callee).or_default().push(index);
            let from = placement.caller_file(call);
            let to = placement.callee_file(call);
            let in_tree = is_in_tree(call);
            self.files.add_call(index, from, to, in_tree);
            let to_unit = to.map(|file| placement.unit_of(file));
            self.units
                .add_call(index, placement.unit_of(from), to_unit, in_tree);
        }
    }

    /// The sections of one element; see [`describe`].
    pub fn describe(&self, element_ref: &str) -> Vec<EvidenceSection> {
        match element_ref.split_once(':') {
            Some(("entity", key)) => self.entity_sections(key),
            Some(("file", path)) => self.group_sections(&self.files, path),
            Some(("unit", unit)) => self.group_sections(&self.units, unit),
            Some(("file-edge", ends)) => edge_sections(self, &self.files, "file", ends),
            Some(("unit-edge", ends)) => edge_sections(self, &self.units, "unit", ends),
            Some(("call", index)) => self.call_sections(index),
            _ => Vec::new(),
        }
    }

    /// An entity: where it is, what it is, how it measures, how it is called,
    /// and the excerpt the report kept.
    fn entity_sections(&self, key: &str) -> Vec<EvidenceSection> {
        let Some(entity) = self.entities.get(key) else {
            return Vec::new();
        };
        let mut sections = vec![identity_section(entity)];
        sections.extend(metrics_section(self.report, key));
        let outgoing = self.count(self.by_caller.get(key));
        let incoming = self.count(self.by_callee.get(key));
        let rows = resolution_rows(&outgoing, &incoming);
        sections.push(section("calls", "Calls", rows));
        sections.extend(snippet_section(entity));
        sections
    }

    /// A file or a unit: what it holds and the calls that cross its entities.
    fn group_sections(&self, groups: &Groups, name: &str) -> Vec<EvidenceSection> {
        let Some(held) = groups.held.get(name) else {
            return Vec::new();
        };
        let files: BTreeSet<&str> = held.iter().map(|e| e.file_path.as_str()).collect();
        let contents = section(
            "contents",
            "Contents",
            vec![
                row("Entities", held.len().to_string()),
                row("Files", files.len().to_string()),
            ],
        );
        let outgoing = self.count(groups.outgoing.get(name));
        let incoming = self.count(groups.incoming.get(name));
        let rows = resolution_rows(&outgoing, &incoming);
        vec![contents, section("calls", "Calls", rows)]
    }

    /// One call of the report: where it is and how it was resolved.
    fn call_sections(&self, index: &str) -> Vec<EvidenceSection> {
        let call = index
            .parse()
            .ok()
            .and_then(|i: usize| self.report.call_edges.get(i));
        let Some(call) = call else {
            return Vec::new();
        };
        let rows = vec![
            row(
                "Location",
                format!("{}:{}", call.file_path, call.line_number),
            ),
            row("Caller", &call.caller),
            row("Callee", &call.callee),
            row("Resolution", enum_text(&call.resolution)),
        ];
        vec![section("identity", "Call", rows)]
    }

    /// How many of these calls each resolution answers for.
    fn count(&self, calls: Option<&Vec<usize>>) -> BTreeMap<String, usize> {
        count_by_resolution(
            calls
                .into_iter()
                .flatten()
                .map(|&i| &self.report.call_edges[i]),
        )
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

/// An aggregated edge: the calls it counts, each with its caller, callee and
/// place, bounded, with the total.
fn edge_sections(
    describer: &Describer,
    groups: &Groups,
    prefix: &str,
    ends: &str,
) -> Vec<EvidenceSection> {
    let Some((from, to)) = ends.split_once("->") else {
        return Vec::new();
    };
    let (Some(from), Some(to)) = (edge_end(from, prefix), edge_end(to, prefix)) else {
        return Vec::new();
    };
    let Some(calls) = groups.between.get(&(from.to_owned(), to.to_owned())) else {
        return Vec::new();
    };
    let listed = calls
        .iter()
        .take(MAX_LISTED_CALLS)
        .map(|&index| {
            let call = &describer.report.call_edges[index];
            row(
                format!("{} -> {}", call.caller, call.callee),
                format!("{}:{}", call.file_path, call.line_number),
            )
        })
        .collect();
    vec![EvidenceSection {
        id: "underlying-calls".into(),
        title: "Underlying calls".into(),
        rows: listed,
        total: calls.len(),
    }]
}

/// What follows `prefix:` in one end of an edge identifier.
fn edge_end<'a>(end: &'a str, prefix: &str) -> Option<&'a str> {
    end.strip_prefix(prefix)?.strip_prefix(':')
}
