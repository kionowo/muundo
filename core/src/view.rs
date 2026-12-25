//! A bounded view of a report, which says what it left out.
//!
//! A full analysis of muundo's own `core/` is 10.1 MB. A reviewer asking "what
//! does this file declare" and a CI gate asking "did anything get skipped" both
//! pay for the whole graph, and an agent cannot pay for it at all.
//!
//! # The one rule this type exists for
//!
//! **An absent fact and an absent answer must not look alike.** A view that
//! simply dropped `call_edges` would answer `[]` — the same `[]` a tree with no
//! calls answers, and the same `[]` a truncated list answers. Three different
//! statements, one shape, and the reader cannot tell which they were handed.
//!
//! So a view is a DIFFERENT DOCUMENT from a report, and it carries a
//! [`ViewDeclaration`]:
//!
//! * `of` — the snapshot it was cut from, so any claim can be taken back to a
//!   full, verifiable report;
//! * `selected` — the families it carries;
//! * `omitted` — the families it does not, by name;
//! * `truncated` — every collection that was cut, with what it kept and what
//!   there was.
//!
//! A field that was not selected is ABSENT from the JSON, never empty. An empty
//! collection in a view means what it means in a report: there were none.
//!
//! # What a view may never drop
//!
//! What the analysis could not do. `skipped_files` and `partial_analysis` ride
//! in every view, whatever was selected, along with the provenance and the
//! snapshot id. A projection is allowed to cost the reader facts; it is not
//! allowed to cost them the knowledge that facts are missing.

use serde::Serialize;

use crate::models::{
    AnalysisReport, AnalyzerProvenance, BoundaryContract, BridgeNode, CallEdge, ConfigInput,
    ConfigSelection, Dependency, Entity, FragilityScore, GraphMetrics, Hotspot,
    PartialAnalysisNote, ProductionScores, RiskIndex, SkippedFile, StateFlowPoint, UseDefChain,
};
use std::collections::{BTreeMap, BTreeSet};

/// A group of report fields a caller can ask for, or leave out.
///
/// Families, not fields: `dependencies` without `dependency_cycles` would be a
/// view whose cycles are absent because nobody thought to ask, which is the
/// silence this module exists to prevent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum FieldFamily {
    /// `entities`, without their bodies.
    Entities,
    /// The bodies inside `entities`: `source_snippet` and `body_features`.
    /// 3.6 MB of the 5.9 MB `core/`'s entities weigh, and what a reader asking
    /// "what is declared here" never opens.
    EntityBodies,
    /// `dependencies` and `dependency_cycles`.
    Dependencies,
    /// `call_edges`.
    Calls,
    /// `metrics_by_entity`.
    Metrics,
    /// `fragility`, `hotspots`, `bridge_nodes`, `risk_index`, `doc_coverage`
    /// and `production` — what the engine scored rather than found.
    Scores,
    /// `reachable_from_entry` and `module_use_def_chains`.
    Reachability,
    /// `state_flow_points` and `advisory_points`.
    StateFlow,
    /// `boundary_contracts`.
    Contracts,
    /// `file_hashes`, `config_inputs`, `config_selections`,
    /// `module_selections` and `composer_selections` — what a
    /// verifier needs. A view carrying them can be checked against a tree;
    /// one without them can only be read.
    Manifest,
    /// `metadata`.
    Metadata,
}

/// The published name of each [`FieldFamily`], in the order the variants are
/// declared: a variant's discriminant is its index here. The length follows the
/// last variant, so a variant inserted before it without a line here stops the
/// build.
const FAMILY_CODES: [&str; FieldFamily::Metadata as usize + 1] = [
    "entities",      // Entities
    "entity_bodies", // EntityBodies
    "dependencies",  // Dependencies
    "calls",         // Calls
    "metrics",       // Metrics
    "scores",        // Scores
    "reachability",  // Reachability
    "state_flow",    // StateFlow
    "contracts",     // Contracts
    "manifest",      // Manifest
    "metadata",      // Metadata
];

impl FieldFamily {
    /// Every family, in declaration order.
    pub fn all() -> [FieldFamily; FAMILY_CODES.len()] {
        [
            FieldFamily::Entities,
            FieldFamily::EntityBodies,
            FieldFamily::Dependencies,
            FieldFamily::Calls,
            FieldFamily::Metrics,
            FieldFamily::Scores,
            FieldFamily::Reachability,
            FieldFamily::StateFlow,
            FieldFamily::Contracts,
            FieldFamily::Manifest,
            FieldFamily::Metadata,
        ]
    }

    /// The name a caller writes and a view publishes.
    pub const fn code(self) -> &'static str {
        FAMILY_CODES[self as usize]
    }

    /// The family a caller named, or the list of the ones that exist.
    pub fn from_code(code: &str) -> Result<FieldFamily, String> {
        FieldFamily::all()
            .into_iter()
            .find(|f| f.code() == code)
            .ok_or_else(|| {
                format!(
                    "unknown field family `{code}`; this build has: {}",
                    FAMILY_CODES.join(", "),
                )
            })
    }
}

/// What a caller asked a view to carry.
#[derive(Debug, Clone, Default)]
pub struct ViewSpec {
    /// The families to keep. Everything else is left out and named.
    pub families: BTreeSet<FieldFamily>,
    /// At most this many items in each selected collection. `None` keeps them
    /// whole. A cut is always declared.
    pub max_items: Option<usize>,
}

impl ViewSpec {
    /// Parse a comma-separated list of family names.
    ///
    /// An unknown name is refused rather than ignored: a caller who typed
    /// `callers` and received a view with no calls, and no complaint, would
    /// read the silence as "this tree has none".
    pub fn parse(spec: &str, max_items: Option<usize>) -> Result<ViewSpec, String> {
        let mut families = BTreeSet::new();
        for token in spec.split(',').map(str::trim).filter(|t| !t.is_empty()) {
            families.insert(FieldFamily::from_code(token)?);
        }
        if families.is_empty() {
            return Err(format!(
                "name at least one field family: {}",
                FAMILY_CODES.join(", "),
            ));
        }
        if families.contains(&FieldFamily::EntityBodies)
            && !families.contains(&FieldFamily::Entities)
        {
            return Err(
                "`entity_bodies` is the body of an entity, so it needs `entities` beside it"
                    .to_string(),
            );
        }
        Ok(ViewSpec {
            families,
            max_items,
        })
    }
}

/// One collection that was cut, and by how much.
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct Truncation {
    /// The report field, spelled as the report spells it.
    pub field: String,
    /// How many items this view carries.
    pub kept: usize,
    /// How many the report had.
    pub total: usize,
    /// How many items before these were passed over, when the caller asked
    /// to start further in.
    #[serde(skip_serializing_if = "is_zero")]
    pub offset: usize,
    /// Where the next page starts, when items remain after these: ask again
    /// with this as `offset`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<usize>,
}

/// Whether a count is nothing, so a field that says nothing is left out.
fn is_zero(n: &usize) -> bool {
    *n == 0
}

/// What this view is, and what it is not.
#[derive(Debug, Clone, Serialize)]
pub struct ViewDeclaration {
    /// The snapshot this was cut from — the id of everything that decided the
    /// report. `None` when the report carried none, which is a report a claim
    /// cannot be taken back to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub of: Option<String>,
    /// The families this view carries.
    pub selected: Vec<String>,
    /// The families it does not. Named, because their fields are absent and an
    /// absence has to be attributable.
    pub omitted: Vec<String>,
    /// Every collection that was cut short.
    pub truncated: Vec<Truncation>,
}

/// A report, cut down, saying what was cut.
#[derive(Debug, Clone, Serialize)]
pub struct ReportView {
    /// What this document is. First, because it governs how everything under
    /// it reads.
    pub view: ViewDeclaration,

    // ---- never omitted ----
    /// The analysed tree's own name.
    pub repository_name: String,
    /// The report schema this was cut from.
    pub version: String,
    /// When the report was extracted.
    pub extracted_at: String,
    /// The id of the analysis behind it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot_id: Option<String>,
    /// The engine, the grammars and the options.
    pub analyzer_provenance: AnalyzerProvenance,
    /// Files the analysis never read. Never omitted, whatever was selected.
    pub skipped_files: Vec<SkippedFile>,
    /// Stages that stopped early. Never omitted either.
    pub partial_analysis: Vec<PartialAnalysisNote>,
    /// The two lists above, counted for a program. Never omitted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completeness: Option<crate::models::Completeness>,

    // ---- selected ----
    /// Present when `entities` was selected.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entities: Option<Vec<Entity>>,
    /// Present when `dependencies` was selected.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dependencies: Option<Vec<Dependency>>,
    /// Present when `dependencies` was selected.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dependency_cycles: Option<Vec<Vec<String>>>,
    /// Present when `calls` was selected.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub call_edges: Option<Vec<CallEdge>>,
    /// Present when `metrics` was selected.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metrics_by_entity: Option<BTreeMap<String, GraphMetrics>>,
    /// Present when `scores` was selected.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fragility: Option<FragilityScore>,
    /// Present when `scores` was selected.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hotspots: Option<Vec<Hotspot>>,
    /// Present when `scores` was selected.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bridge_nodes: Option<Vec<BridgeNode>>,
    /// Present when `scores` was selected and the report carried one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub risk_index: Option<RiskIndex>,
    /// Present when `scores` was selected and the report carried one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doc_coverage: Option<f32>,
    /// Present when `scores` was selected and the report carried one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub production: Option<ProductionScores>,
    /// Present when `reachability` was selected.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reachable_from_entry: Option<BTreeSet<String>>,
    /// Present when `reachability` was selected.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub module_use_def_chains: Option<BTreeMap<String, Vec<UseDefChain>>>,
    /// Present when `state_flow` was selected.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_flow_points: Option<Vec<StateFlowPoint>>,
    /// Present when `state_flow` was selected.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub advisory_points: Option<Vec<StateFlowPoint>>,
    /// Present when `contracts` was selected.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub boundary_contracts: Option<Vec<BoundaryContract>>,
    /// Present when `manifest` was selected.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_hashes: Option<BTreeMap<String, String>>,
    /// Present when `manifest` was selected.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config_inputs: Option<Vec<ConfigInput>>,
    /// Present when `manifest` was selected.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config_selections: Option<Vec<ConfigSelection>>,
    /// Present when `manifest` was selected and the report read Go.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub module_selections: Option<Vec<ConfigSelection>>,
    /// Present when `manifest` was selected and the report read PHP.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub composer_selections: Option<Vec<ConfigSelection>>,
    /// Present when `metadata` was selected.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<BTreeMap<String, serde_json::Value>>,
}

/// Keep at most `max` items, and say so when that cuts the list.
///
/// ONE PLACE where a cut becomes a declaration, so a collection cannot be
/// shortened quietly anywhere in this module.
fn cut<T>(
    truncated: &mut Vec<Truncation>,
    max: Option<usize>,
    field: &str,
    mut items: Vec<T>,
) -> Vec<T> {
    if let Some(max) = max {
        if items.len() > max {
            truncated.push(Truncation {
                field: field.to_string(),
                kept: max,
                total: items.len(),
                ..Default::default()
            });
            items.truncate(max);
        }
    }
    items
}

/// The same, for a map: the first `max` keys in the map's own order.
fn cut_map<V>(
    truncated: &mut Vec<Truncation>,
    max: Option<usize>,
    field: &str,
    map: BTreeMap<String, V>,
) -> BTreeMap<String, V> {
    let total = map.len();
    match max {
        Some(max) if total > max => {
            truncated.push(Truncation {
                field: field.to_string(),
                kept: max,
                total,
                ..Default::default()
            });
            map.into_iter().take(max).collect()
        }
        _ => map,
    }
}

/// The same, for a set.
fn cut_set(
    truncated: &mut Vec<Truncation>,
    max: Option<usize>,
    field: &str,
    set: BTreeSet<String>,
) -> BTreeSet<String> {
    let total = set.len();
    match max {
        Some(max) if total > max => {
            truncated.push(Truncation {
                field: field.to_string(),
                kept: max,
                total,
                ..Default::default()
            });
            set.into_iter().take(max).collect()
        }
        _ => set,
    }
}

/// Cut `report` down to what `spec` asked for.
///
/// The report is consumed: a view of a 10 MB report must not need 20 MB to
/// make.
pub fn project(report: AnalysisReport, spec: &ViewSpec) -> ReportView {
    let mut truncated: Vec<Truncation> = Vec::new();
    let max = spec.max_items;
    let has = |family: FieldFamily| spec.families.contains(&family);

    let entities = has(FieldFamily::Entities).then(|| {
        let keep_bodies = has(FieldFamily::EntityBodies);
        let mut entities = cut(&mut truncated, max, "entities", report.entities);
        if !keep_bodies {
            for entity in &mut entities {
                // Declared as `entity_bodies` in `omitted`. Without that line
                // this would be an entity that HAS no body, which is a
                // different and false statement.
                entity.source_snippet = None;
                entity.body_features = None;
            }
        }
        entities
    });

    let dependencies = has(FieldFamily::Dependencies)
        .then(|| cut(&mut truncated, max, "dependencies", report.dependencies));
    let dependency_cycles = has(FieldFamily::Dependencies).then(|| {
        cut(
            &mut truncated,
            max,
            "dependency_cycles",
            report.dependency_cycles,
        )
    });
    let call_edges =
        has(FieldFamily::Calls).then(|| cut(&mut truncated, max, "call_edges", report.call_edges));
    let hotspots =
        has(FieldFamily::Scores).then(|| cut(&mut truncated, max, "hotspots", report.hotspots));
    let bridge_nodes = has(FieldFamily::Scores)
        .then(|| cut(&mut truncated, max, "bridge_nodes", report.bridge_nodes));
    let state_flow_points = has(FieldFamily::StateFlow).then(|| {
        cut(
            &mut truncated,
            max,
            "state_flow_points",
            report.state_flow_points,
        )
    });
    let advisory_points = has(FieldFamily::StateFlow).then(|| {
        cut(
            &mut truncated,
            max,
            "advisory_points",
            report.advisory_points,
        )
    });
    let boundary_contracts = has(FieldFamily::Contracts).then(|| {
        cut(
            &mut truncated,
            max,
            "boundary_contracts",
            report.boundary_contracts,
        )
    });
    let config_inputs = has(FieldFamily::Manifest)
        .then(|| cut(&mut truncated, max, "config_inputs", report.config_inputs));
    let config_selections = has(FieldFamily::Manifest).then(|| {
        cut(
            &mut truncated,
            max,
            "config_selections",
            report.config_selections,
        )
    });
    let module_selections = (has(FieldFamily::Manifest) && !report.module_selections.is_empty())
        .then(|| {
            cut(
                &mut truncated,
                max,
                "module_selections",
                report.module_selections,
            )
        });
    let composer_selections =
        (has(FieldFamily::Manifest) && !report.composer_selections.is_empty()).then(|| {
            cut(
                &mut truncated,
                max,
                "composer_selections",
                report.composer_selections,
            )
        });
    let metrics_by_entity = has(FieldFamily::Metrics).then(|| {
        cut_map(
            &mut truncated,
            max,
            "metrics_by_entity",
            report.metrics_by_entity,
        )
    });
    let module_use_def_chains = has(FieldFamily::Reachability).then(|| {
        cut_map(
            &mut truncated,
            max,
            "module_use_def_chains",
            report.module_use_def_chains,
        )
    });
    let file_hashes = has(FieldFamily::Manifest)
        .then(|| cut_map(&mut truncated, max, "file_hashes", report.file_hashes));
    let reachable_from_entry = has(FieldFamily::Reachability).then(|| {
        cut_set(
            &mut truncated,
            max,
            "reachable_from_entry",
            report.reachable_from_entry,
        )
    });

    let selected: Vec<String> = spec.families.iter().map(|f| f.code().to_string()).collect();
    let omitted: Vec<String> = FieldFamily::all()
        .into_iter()
        .filter(|f| !spec.families.contains(f))
        .map(|f| f.code().to_string())
        .collect();

    ReportView {
        view: ViewDeclaration {
            of: report.snapshot_id.clone(),
            selected,
            omitted,
            truncated,
        },
        repository_name: report.repository_name,
        version: report.version,
        extracted_at: report.extracted_at,
        snapshot_id: report.snapshot_id,
        analyzer_provenance: report.analyzer_provenance,
        skipped_files: report.skipped_files,
        partial_analysis: report.partial_analysis,
        completeness: report.completeness,
        entities,
        dependencies,
        dependency_cycles,
        call_edges,
        metrics_by_entity,
        fragility: has(FieldFamily::Scores).then_some(report.fragility),
        hotspots,
        bridge_nodes,
        risk_index: has(FieldFamily::Scores)
            .then_some(report.risk_index)
            .flatten(),
        doc_coverage: has(FieldFamily::Scores)
            .then_some(report.doc_coverage)
            .flatten(),
        production: has(FieldFamily::Scores)
            .then_some(report.production)
            .flatten(),
        reachable_from_entry,
        module_use_def_chains,
        state_flow_points,
        advisory_points,
        boundary_contracts,
        file_hashes,
        config_inputs,
        config_selections,
        module_selections,
        composer_selections,
        metadata: has(FieldFamily::Metadata).then_some(report.metadata),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report() -> AnalysisReport {
        let document = format!(
            r#"{{"repository_name":"here","extracted_at":"t","version":"{}",
                 "entities":[
                   {{"name":"f","qualified_name":"a.py::f","type":"function",
                     "file_path":"a.py","line_number":1,"source_snippet":"def f(): pass"}},
                   {{"name":"g","qualified_name":"a.py::g","type":"function",
                     "file_path":"a.py","line_number":9,"source_snippet":"def g(): pass"}}],
                 "dependencies":[],"call_edges":[
                   {{"caller":"a.py::f","callee":"a.py::g","file_path":"a.py","line_number":2}}],
                 "metrics_by_entity":{{}},
                 "fragility":{{"score":0.0,"level":"low","risk_factors":[]}},
                 "hotspots":[],"metadata":{{}},"file_hashes":{{"a.py":"aaaa"}},
                 "skipped_files":[{{"path":"big.py","reason":"too large"}}],
                 "analyzer_provenance":{{"muundo_version":"1.0.0",
                   "tree_sitter_version":"0","grammar_versions":{{}},"analyzed_at":"t"}}}}"#,
            crate::REPORT_SCHEMA_VERSION,
        );
        let mut report: AnalysisReport =
            serde_json::from_str(&document).expect("the fixture is a report");
        report.snapshot_id = Some(crate::snapshot::snapshot_id(&report));
        report
    }

    fn json(view: &ReportView) -> serde_json::Value {
        serde_json::to_value(view).expect("a view serializes")
    }

    /// A FAMILY THAT WAS NOT ASKED FOR IS ABSENT, AND NAMED.
    ///
    /// This is the whole point of the type. `call_edges: []` would say "this
    /// tree makes no calls" — about a tree that makes one.
    #[test]
    fn an_omitted_family_is_absent_rather_than_empty() {
        let spec = ViewSpec::parse("entities", None).expect("a spec");
        let view = project(report(), &spec);
        let value = json(&view);

        assert!(
            value.get("call_edges").is_none(),
            "an omitted collection must not appear at all: {value}",
        );
        assert!(
            value["view"]["omitted"]
                .as_array()
                .expect("omitted")
                .iter()
                .any(|f| f == "calls"),
            "and the view names it: {value}",
        );
        assert_eq!(value["view"]["selected"], serde_json::json!(["entities"]));
    }

    /// An empty collection in a view still means "there were none" — the view
    /// carries it, and the declaration does not name it as omitted.
    #[test]
    fn a_selected_family_that_is_genuinely_empty_stays_empty() {
        let spec = ViewSpec::parse("dependencies", None).expect("a spec");
        let value = json(&project(report(), &spec));
        assert_eq!(value["dependencies"], serde_json::json!([]));
        assert!(!value["view"]["omitted"]
            .as_array()
            .expect("omitted")
            .iter()
            .any(|f| f == "dependencies"));
    }

    /// A cut list says what it kept and what there was.
    #[test]
    fn a_truncated_collection_declares_the_cut() {
        let spec = ViewSpec::parse("entities", Some(1)).expect("a spec");
        let value = json(&project(report(), &spec));
        assert_eq!(value["entities"].as_array().expect("entities").len(), 1);
        assert_eq!(
            value["view"]["truncated"],
            serde_json::json!([{"field": "entities", "kept": 1, "total": 2}]),
            "a cut nobody declared is a list that reads as complete: {value}",
        );
    }

    /// Bodies are the bulk of a report, and dropping them is a selection like
    /// any other — declared, not silent.
    #[test]
    fn dropping_bodies_is_declared() {
        let spec = ViewSpec::parse("entities", None).expect("a spec");
        let value = json(&project(report(), &spec));
        assert!(value["entities"][0]["source_snippet"].is_null());
        assert!(value["view"]["omitted"]
            .as_array()
            .expect("omitted")
            .iter()
            .any(|f| f == "entity_bodies"));

        let with_bodies = ViewSpec::parse("entities,entity_bodies", None).expect("a spec");
        let value = json(&project(report(), &with_bodies));
        assert_eq!(value["entities"][0]["source_snippet"], "def f(): pass");
    }

    /// WHAT THE ANALYSIS COULD NOT DO SURVIVES EVERY SELECTION.
    ///
    /// A view is allowed to cost the reader facts. It is not allowed to cost
    /// them the knowledge that facts are missing.
    #[test]
    fn a_view_always_carries_what_was_skipped() {
        for spec in ["entities", "calls", "metadata"] {
            let spec = ViewSpec::parse(spec, Some(0)).expect("a spec");
            let value = json(&project(report(), &spec));
            assert_eq!(
                value["skipped_files"].as_array().expect("skipped").len(),
                1,
                "a view dropped the one thing it may never drop: {value}",
            );
            assert!(value["analyzer_provenance"].is_object());
            assert!(value["snapshot_id"].is_string());
        }
    }

    /// Every claim in a view can be taken back to the report it was cut from.
    #[test]
    fn a_view_names_the_snapshot_it_was_cut_from() {
        let source = report();
        let id = source.snapshot_id.clone().expect("an id");
        let spec = ViewSpec::parse("calls", None).expect("a spec");
        let value = json(&project(source, &spec));
        assert_eq!(value["view"]["of"], serde_json::Value::String(id));
    }

    /// A misspelled family is refused. Ignored, it would hand back a view with
    /// nothing in it and no complaint.
    #[test]
    fn an_unknown_family_is_refused_by_name() {
        let error = ViewSpec::parse("callers", None).expect_err("refused");
        assert!(error.contains("callers"), "{error}");
        assert!(
            error.contains("calls"),
            "the refusal lists what exists: {error}"
        );

        let error = ViewSpec::parse("entity_bodies", None).expect_err("refused");
        assert!(error.contains("entities"), "{error}");
    }

    /// The family names are plain tokens, and each is spelled once.
    #[test]
    fn family_codes_are_comparable_tokens() {
        let mut seen = std::collections::HashSet::new();
        for family in FieldFamily::all() {
            assert!(family
                .code()
                .chars()
                .all(|c| c.is_ascii_lowercase() || c == '_'));
            assert!(seen.insert(family.code()), "{} twice", family.code());
            assert_eq!(FieldFamily::from_code(family.code()), Ok(family));
        }
    }
}
