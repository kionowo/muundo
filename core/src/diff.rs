//! What changed between two snapshots, and what has to be looked at again.
//!
//! # Why this is not a generic differ
//!
//! Two reports can be compared with any JSON differ, and the answer is
//! thousands of lines nobody reads. What a reviewer needs after a change is
//! three things: which declarations moved, which calls into them exist, and
//! **how much of that answer is trustworthy**. The third is the one a generic
//! tool cannot give, because it does not know that a call edge can be
//! `undetermined` — and an impact claim built on edges that were never resolved
//! is a claim with a hole in it.
//!
//! So a diff here reports the change AND the boundary of its own knowledge.
//!
//! # It may not weaken a verification
//!
//! A diff is a bounded, structured explanation. Verification is an exhaustive
//! comparison: every source-derived field, whole. A bounded thing cannot stand
//! in for an exhaustive one — so this module runs BOTH, and any field that
//! differs without the structure accounting for it is named in
//! [`ReportDiff::unexplained_fields`]. Explained changes plus unexplained
//! fields cover every difference there is, which is what makes it safe to read
//! this instead of the whole document.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;

use crate::models::{AnalysisReport, CallResolution, Entity};
use crate::view::Truncation;

/// How much of a diff to compute.
#[derive(Debug, Clone)]
pub struct DiffSpec {
    /// How far back up the call graph to walk from a changed entity. `0` is
    /// the changed entities themselves.
    pub depth: usize,
    /// At most this many items in each list. Every cut is declared.
    pub max_items: Option<usize>,
}

impl Default for DiffSpec {
    /// One hop back, and no cut. A reviewer's first question is "who calls
    /// this", not "what is the whole cone".
    fn default() -> Self {
        Self {
            depth: 1,
            max_items: None,
        }
    }
}

/// Files that appeared, went, or changed bytes.
#[derive(Debug, Clone, Default, Serialize)]
pub struct FileChanges {
    /// In the later snapshot and not the earlier one.
    pub added: Vec<String>,
    /// In the earlier snapshot and not the later one.
    pub removed: Vec<String>,
    /// In both, hashing differently.
    pub changed: Vec<String>,
}

/// One declaration that is not what it was.
#[derive(Debug, Clone, Serialize)]
pub struct EntityChange {
    /// Its qualified name, which is the key both snapshots agree on.
    pub qualified_name: String,
    /// The file it is declared in, as the later snapshot spells it.
    pub file_path: String,
    /// The line it starts on in the later snapshot.
    ///
    /// A NAME DOES NOT ALWAYS IDENTIFY A DECLARATION. Three nested `cmd`
    /// functions in one click test share one qualified name, so the name alone
    /// cannot say which of them changed. The line can.
    pub line_number: u32,
    /// Which fields differ, by their report names.
    pub fields: Vec<String>,
}

/// Declarations that appeared, went, changed, or merely shifted down the file.
#[derive(Debug, Clone, Default, Serialize)]
pub struct EntityChanges {
    /// Declared in the later snapshot and not the earlier one.
    ///
    /// A NAME MAY APPEAR MORE THAN ONCE HERE. Two declarations sharing one
    /// qualified name are two declarations, and a commit that adds a second
    /// `fetch` beside an existing one added something — reporting the name
    /// once would say a name appeared, which is not what happened.
    pub added: Vec<String>,
    /// Declared in the earlier snapshot and not the later one. Same rule.
    pub removed: Vec<String>,
    /// Declared in both, and not the same declaration any more. Same rule, and
    /// each entry carries the line that tells the siblings apart.
    pub changed: Vec<EntityChange>,
    /// Declared in both, identical, at another position.
    ///
    /// COUNTED, NOT LISTED, for the same reason a call edge that only changed
    /// line is counted: inserting one function moves every declaration below
    /// it, and listing those buries the one that matters. Measured on a
    /// three-file change to muundo's own `core/`: 32 declarations differed and
    /// 31 of them had only moved.
    pub moved: usize,
}

/// Edges that appeared or went. A `moved` edge is the same edge at another
/// line: counted, not listed, because a line number is not a structural change
/// and listing it would bury the ones that are.
#[derive(Debug, Clone, Default, Serialize)]
pub struct EdgeChanges {
    /// In the later snapshot and not the earlier one, as `caller -> callee`.
    pub added: Vec<String>,
    /// In the earlier snapshot and not the later one.
    pub removed: Vec<String>,
    /// Present in both, at a different line.
    pub moved: usize,
    /// Existing dependency edges whose authored metadata changed. Separate
    /// from added/removed structural edges; absent for call-only diffs and
    /// when no dependency metadata changed.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub metadata_changed: Vec<String>,
}

/// A per-entity metric that moved.
#[derive(Debug, Clone, Serialize)]
pub struct MetricDelta {
    /// The entity, by qualified name.
    pub qualified_name: String,
    /// The metric, by its report name (`fan_in`, `cyclomatic_complexity`, …).
    pub metric: String,
    /// What it was.
    pub before: u32,
    /// What it is.
    pub after: u32,
}

/// A score that moved. What the engine computed ABOUT the tree, rather than
/// what it found in it.
#[derive(Debug, Clone, Serialize)]
pub struct ScoreChange {
    /// The score, by its report name (`fragility`, `doc_coverage`, …).
    pub score: String,
    /// What it was, as the report wrote it.
    pub before: serde_json::Value,
    /// What it is.
    pub after: serde_json::Value,
}

/// What the later analysis could not do that the earlier one could.
#[derive(Debug, Clone, Default, Serialize)]
pub struct CompletenessChange {
    /// Files skipped in the later snapshot and not the earlier one.
    pub newly_skipped: Vec<String>,
    /// Stages that stopped early in the later snapshot and not the earlier one.
    pub newly_partial: Vec<String>,
    /// True when the later snapshot left out code the earlier one read. Every
    /// other list here is then a statement about a smaller tree than the one
    /// that was asked about.
    pub later_snapshot_read_less: bool,
}

/// What a reviewer has to look at again, and how far that answer can be
/// trusted.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Revalidation {
    /// How many hops back up the call graph this walked.
    pub depth: usize,
    /// The entities that changed, plus everything that reaches them within
    /// `depth`, by qualified name.
    pub entities: Vec<String>,
    /// Calls this analysis could not place, whose callee is spelled like one of
    /// the entities above.
    ///
    /// EACH ONE MIGHT BE A CALLER NOBODY LISTED. The walk uses edges resolved
    /// to an entity of this report; an `undetermined` edge names a function
    /// whose home was never established, and if that home is one of these
    /// entities then a caller is missing from the set. The count is what turns
    /// "here is the blast radius" into "here is a lower bound on it".
    pub unresolved_candidates: usize,
    /// True only when the set above is complete: every edge that could reach a
    /// changed entity was resolved. False means a lower bound.
    pub complete: bool,
}

/// Where a changed declaration is reached from: the entry points and the
/// tests whose calls lead to it.
///
/// What a reviewer asks first of a change — "does this run on every request,
/// every login, at start-up?" and "which tests exercise it?" — answered from
/// the call graph of the later snapshot. The walk follows the edges this
/// analysis PLACED, as `revalidate` does, so it is a lower bound by the same
/// measure: `revalidate.unresolved_candidates` counts what it may have missed.
#[derive(Debug, Clone, Serialize)]
pub struct Reach {
    /// The declaration that changed, or was added, by qualified name.
    pub entity: String,
    /// The entry points that reach it, nearest first — at most ten.
    pub entry_points: Vec<EntryReach>,
    /// How many entry points reach it in all.
    pub entry_points_total: usize,
    /// The tests that reach it, nearest first — at most ten.
    pub tests: Vec<TestReach>,
    /// How many tests reach it in all.
    pub tests_total: usize,
    /// True when the walk stopped at its bound — [`REACH_BOUND`] callers —
    /// before it had read every one.
    pub bounded: bool,
}

/// An entry point a changed declaration is reached from.
#[derive(Debug, Clone, Serialize)]
pub struct EntryReach {
    /// What kind of entry it is: an HTTP route, a command, an event handler,
    /// a parser of external input.
    pub kind: crate::models::EntryPointKind,
    /// The entry point, by qualified name.
    pub entity: String,
    /// How many calls lie between it and the changed declaration.
    pub hops: usize,
    /// One shortest chain of calls, from the entry point to the change.
    pub path: Vec<String>,
}

/// A test a changed declaration is reached from.
#[derive(Debug, Clone, Serialize)]
pub struct TestReach {
    /// The test, by qualified name.
    pub entity: String,
    /// How many calls lie between it and the changed declaration.
    pub hops: usize,
}

/// How many callers one walk reads before it stops and says so.
pub const REACH_BOUND: usize = 5000;

/// How many entry points, and how many tests, each reach keeps.
const REACH_KEPT: usize = 10;

/// The engine itself changed between the two snapshots.
///
/// A DIFF BETWEEN TWO BUILDS IS NOT A DIFF OF THE CODE. A parser upgrade reads
/// the same bytes differently, so entities appear, edges resolve where they did
/// not, and metrics move — with nobody having touched the source. The snapshot
/// id already covers the engine, so the two can never be confused for one
/// another; what a reader needs is to be told, here, before they act on a list.
#[derive(Debug, Clone, Serialize)]
pub struct AnalyzerChange {
    /// The engine build behind the earlier snapshot.
    pub engine_before: String,
    /// The engine build behind the later one.
    pub engine_after: String,
    /// Grammars whose version differs, by language.
    pub grammars_changed: Vec<String>,
}

/// What changed between two snapshots.
#[derive(Debug, Clone, Serialize)]
pub struct ReportDiff {
    /// The snapshot compared FROM, by id. `None` when that report carried none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before: Option<String>,
    /// The snapshot compared TO.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
    /// Present only when the ENGINE differs between the two snapshots — read
    /// it before anything below it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub analyzer: Option<AnalyzerChange>,
    /// Files that appeared, went or changed bytes.
    pub files: FileChanges,
    /// Declarations that appeared, went or changed.
    pub entities: EntityChanges,
    /// Call edges that appeared or went.
    pub calls: EdgeChanges,
    /// Import and other dependency edges that appeared or went.
    pub dependencies: EdgeChanges,
    /// Per-entity metrics that moved.
    pub metrics: Vec<MetricDelta>,
    /// Whole-tree scores that moved.
    pub scores: Vec<ScoreChange>,
    /// Modules whose use/def chains differ — where a value is set and where it
    /// is read, per module. Named rather than reproduced: the chains are bulky,
    /// and what a reviewer needs from a diff is which modules to open.
    pub module_use_def_changed: Vec<String>,
    /// What the later analysis could not do that the earlier one could.
    pub completeness: CompletenessChange,
    /// What to look at again, and whether that list is complete.
    pub revalidate: Revalidation,
    /// Each changed or added declaration with the entry points and tests that
    /// reach it.
    pub reached_from: Vec<Reach>,
    /// Fields that differ and that nothing above accounts for.
    ///
    /// THE HONESTY VALVE. This diff models the fields a reviewer reads; a
    /// report holds more than that. Rather than let those differences pass in
    /// silence, the two documents are also compared whole, and anything the
    /// structure did not explain is named here. An empty list means the
    /// structured answer above IS the whole difference.
    pub unexplained_fields: Vec<String>,
    /// Every list that was cut short, with what it kept and what there was.
    pub truncated: Vec<Truncation>,
    /// What the change does to a declared architecture, when one was given:
    /// the edges it adds and takes away between elements, and the verdicts it
    /// moves. Filled by the caller, which holds the declaration.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub architecture: Option<crate::architecture::change::ArchitectureChange>,
}

/// Compare two reports.
///
/// `before` and `after` are ordinary reports — verify them separately; this
/// function trusts what it is given and only compares.
pub fn diff(before: &AnalysisReport, after: &AnalysisReport, spec: &DiffSpec) -> ReportDiff {
    let mut truncated = Vec::new();

    let files = diff_files(before, after);
    let entities = diff_entities(before, after);
    let calls = diff_calls(before, after);
    let dependencies = diff_dependencies(before, after);
    let metrics = diff_metrics(before, after);
    let scores = diff_scores(before, after);
    let module_use_def_changed =
        changed_keys(&before.module_use_def_chains, &after.module_use_def_chains);
    let completeness = diff_completeness(before, after);
    // ONE DISPATCH RELATION for both walks up the callers.
    let dispatch = crate::dispatch::of_report(after);
    let callers_of = callers_through_dispatch(after, &dispatch);
    let revalidate = revalidation(after, &callers_of, &entities, spec.depth);
    let reached_from = reached_from(after, &callers_of, &entities);
    let explained = Explained {
        files: &files,
        entities: &entities,
        calls: &calls,
        dependencies: &dependencies,
        metrics: &metrics,
        scores: &scores,
        module_use_def_changed: &module_use_def_changed,
        completeness: &completeness,
    };
    let unexplained_fields = unexplained(before, after, &explained);

    let mut out = ReportDiff {
        before: before.snapshot_id.clone(),
        after: after.snapshot_id.clone(),
        analyzer: analyzer_change(before, after),
        files,
        entities,
        calls,
        dependencies,
        metrics,
        scores,
        module_use_def_changed,
        completeness,
        revalidate,
        reached_from,
        unexplained_fields,
        truncated: Vec::new(),
        architecture: None,
    };
    if let Some(max) = spec.max_items {
        cut(&mut out, max, &mut truncated);
    }
    out.truncated = truncated;
    out
}

impl ReportDiff {
    /// This diff with at most `max` items in every list, each cut declared
    /// beside the ones already made.
    pub fn cut_to(&self, max: usize) -> ReportDiff {
        let mut out = self.clone();
        let mut truncated = std::mem::take(&mut out.truncated);
        cut(&mut out, max, &mut truncated);
        out.truncated = truncated;
        out
    }
}

/// Keep at most `max` items in every list, and declare each cut.
fn cut(out: &mut ReportDiff, max: usize, truncated: &mut Vec<Truncation>) {
    macro_rules! cut_list {
        ($list:expr, $name:literal) => {
            if $list.len() > max {
                truncated.push(Truncation {
                    field: $name.to_string(),
                    kept: max,
                    total: $list.len(),
                    ..Default::default()
                });
                $list.truncate(max);
            }
        };
    }
    cut_list!(out.files.added, "files.added");
    cut_list!(out.files.removed, "files.removed");
    cut_list!(out.files.changed, "files.changed");
    cut_list!(out.entities.added, "entities.added");
    cut_list!(out.entities.removed, "entities.removed");
    cut_list!(out.entities.changed, "entities.changed");
    cut_list!(out.calls.added, "calls.added");
    cut_list!(out.calls.removed, "calls.removed");
    cut_list!(out.dependencies.added, "dependencies.added");
    cut_list!(out.dependencies.removed, "dependencies.removed");
    cut_list!(
        out.dependencies.metadata_changed,
        "dependencies.metadata_changed"
    );
    cut_list!(out.metrics, "metrics");
    cut_list!(out.module_use_def_changed, "module_use_def_changed");
    cut_list!(out.revalidate.entities, "revalidate.entities");
    cut_list!(out.reached_from, "reached_from");
}

/// Did the engine change between the two snapshots?
fn analyzer_change(before: &AnalysisReport, after: &AnalysisReport) -> Option<AnalyzerChange> {
    let (old, new) = (&before.analyzer_provenance, &after.analyzer_provenance);
    let grammars_changed: Vec<String> = changed_keys(&old.grammar_versions, &new.grammar_versions);
    if old.muundo_version == new.muundo_version
        && old.tree_sitter_version == new.tree_sitter_version
        && grammars_changed.is_empty()
    {
        return None;
    }
    Some(AnalyzerChange {
        engine_before: format!(
            "{} / tree-sitter {}",
            old.muundo_version, old.tree_sitter_version
        ),
        engine_after: format!(
            "{} / tree-sitter {}",
            new.muundo_version, new.tree_sitter_version
        ),
        grammars_changed,
    })
}

/// Files by hash: the cheapest true statement about two trees.
fn diff_files(before: &AnalysisReport, after: &AnalysisReport) -> FileChanges {
    let mut changes = FileChanges::default();
    for (path, hash) in &after.file_hashes {
        match before.file_hashes.get(path) {
            None => changes.added.push(path.clone()),
            Some(was) if was != hash => changes.changed.push(path.clone()),
            Some(_) => {}
        }
    }
    for path in before.file_hashes.keys() {
        if !after.file_hashes.contains_key(path) {
            changes.removed.push(path.clone());
        }
    }
    changes
}

/// Declarations, keyed by qualified name.
fn diff_entities(before: &AnalysisReport, after: &AnalysisReport) -> EntityChanges {
    /// Declarations by qualified name — a LIST, because a name is not unique.
    ///
    /// This used to be a map, so a name that designates several declarations
    /// kept whichever came last. Three nested `cmd` functions in one click test
    /// share a qualified name and two of them were simply not there; `ky`
    /// adding two more `fetch` under an existing name was neither added nor
    /// changed; and which of the siblings the diff compared came down to the
    /// order the entities happened to be in. It was the only measured defect
    /// left in this tool.
    fn index(report: &AnalysisReport) -> BTreeMap<String, Vec<&Entity>> {
        let mut by_name: BTreeMap<String, Vec<&Entity>> = BTreeMap::new();
        for entity in &report.entities {
            by_name
                .entry(family(&entity.qualified_name))
                .or_default()
                .push(entity);
        }
        by_name
    }
    let (old, new) = (index(before), index(after));
    let mut changes = EntityChanges::default();
    let groups: BTreeSet<&String> = old.keys().chain(new.keys()).collect();
    for group in groups {
        let was = old.get(group).map(Vec::as_slice).unwrap_or(&[]);
        let now = new.get(group).map(Vec::as_slice).unwrap_or(&[]);
        let renumbered = group
            .split("::")
            .any(crate::synthetic::is_synthetic_segment);
        pair_up(was, now, renumbered, &mut changes);
    }
    changes
}

/// The group a declaration is compared in: its qualified name, with a
/// SYNTHETIC name's position dropped.
///
/// `<route_handler#10>` is numbered by where it sits, so inserting one
/// anonymous function renumbers every later one and the same spelling means a
/// different declaration on the two sides — 31 of `ky`'s declarations, which
/// no measurement could verify. Dropping the number groups the family, and the
/// pairing inside it goes by CONTENT, which is what survives an insertion. A
/// name that is not synthetic is its own group, so nothing else moves.
///
/// EVERY synthetic segment, not the last one only: a closure's
/// `f::<closure#2>::<lambda1>` moves with the closure around it, and
/// Python's `<lambda12>` is numbered as `<route_handler#10>` is. See
/// [`crate::synthetic::family`].
fn family(name: &str) -> String {
    crate::synthetic::family(name)
}

/// Line up the declarations that share one name, and say what became of each.
///
/// Identical bodies pair FIRST, by `content_digest`. Pairing in source order
/// alone would shift every later sibling by a place the moment one is inserted
/// above them, and report the lot as changed. What is left pairs in order, and
/// the surplus on either side appeared or went.
fn pair_up(was: &[&Entity], now: &[&Entity], renumbered: bool, changes: &mut EntityChanges) {
    let mut taken_old = vec![false; was.len()];
    let mut taken_new = vec![false; now.len()];
    for (j, after) in now.iter().enumerate() {
        if let Some(i) = same_body(was, &taken_old, after) {
            taken_old[i] = true;
            taken_new[j] = true;
            record(was[i], after, changes);
        }
    }
    let left_old: Vec<usize> = (0..was.len()).filter(|i| !taken_old[*i]).collect();
    let left_new: Vec<usize> = (0..now.len()).filter(|j| !taken_new[*j]).collect();
    // A RENUMBERED NAME IS NOT AN IDENTITY, so pairing what is left in source
    // order would be a guess: `<route_handler#10>` on one side and `#11` on the
    // other may be two different handlers. Pair them only when ONE remains on
    // each side, where there is nothing else they could be.
    if renumbered && !(left_old.len() == 1 && left_new.len() == 1) {
        part_ways(was, &left_old, now, &left_new, changes);
    } else {
        pair_in_order(was, left_old, now, left_new, changes);
    }
}

/// What is left appeared or went; nothing here is called a change.
fn part_ways(
    was: &[&Entity],
    left_old: &[usize],
    now: &[&Entity],
    left_new: &[usize],
    changes: &mut EntityChanges,
) {
    for &j in left_new {
        changes.added.push(now[j].qualified_name.clone());
    }
    for &i in left_old {
        changes.removed.push(was[i].qualified_name.clone());
    }
}

/// What is left pairs in source order, and the surplus appeared or went.
fn pair_in_order(
    was: &[&Entity],
    left_old: Vec<usize>,
    now: &[&Entity],
    left_new: Vec<usize>,
    changes: &mut EntityChanges,
) {
    let mut spare = left_old.into_iter();
    for j in left_new {
        match spare.next() {
            Some(i) => record(was[i], now[j], changes),
            None => changes.added.push(now[j].qualified_name.clone()),
        }
    }
    for i in spare {
        changes.removed.push(was[i].qualified_name.clone());
    }
}

/// The first unpaired earlier declaration whose bytes are this one's bytes.
fn same_body(was: &[&Entity], taken: &[bool], after: &Entity) -> Option<usize> {
    let digest = after.content_digest.as_deref()?;
    (0..was.len()).find(|i| !taken[*i] && was[*i].content_digest.as_deref() == Some(digest))
}

/// File one pair under changed, moved, or nothing at all.
fn record(before: &Entity, after: &Entity, changes: &mut EntityChanges) {
    let fields = differing_fields(before, after);
    if !fields.is_empty() {
        changes.changed.push(EntityChange {
            qualified_name: after.qualified_name.clone(),
            file_path: after.file_path.clone(),
            line_number: after.line_number,
            fields,
        });
    } else if moved(before, after) {
        changes.moved += 1;
    }
}

/// Which fields of one declaration differ — WHERE IT SITS NOT COUNTING.
///
/// A declaration three lines further down is the same declaration. Its
/// `line_number` and `end_line` move, and so do the line numbers inside
/// `body_features`, where every argument flow records the line it was seen on.
/// Comparing those verbatim reported 31 unchanged declarations as changed on a
/// three-file edit, which is a diff that buries its own answer.
fn differing_fields(before: &Entity, after: &Entity) -> Vec<String> {
    let (old, new) = (without_position(before), without_position(after));
    let mut keys: BTreeSet<&String> = old.keys().collect();
    keys.extend(new.keys());
    let mut fields: Vec<String> = keys
        .into_iter()
        .filter(|k| old.get(*k) != new.get(*k))
        .cloned()
        .collect();
    // HOW LONG IT IS, IS NOT WHERE IT IS. A declaration that grew or shrank
    // changed, and for a container that may be the only evidence there is: a
    // class keeps no body features and its snippet does not reach its methods,
    // so `click`'s `Option` gaining a method moved its end and nothing else.
    // Measured on that commit by the change corpus: without this, a real
    // change reads as a move.
    if extent(before) != extent(after) && !fields.iter().any(|f| f == "end_line") {
        fields.push("end_line".to_string());
        fields.sort();
    }
    fields
}

/// How many lines a declaration spans, when the extractor said where it ends.
fn extent(entity: &Entity) -> Option<u32> {
    entity
        .end_line
        .map(|end| end.saturating_sub(entity.line_number))
}

/// Did this declaration only move?
fn moved(before: &Entity, after: &Entity) -> bool {
    before.line_number != after.line_number || before.end_line != after.end_line
}

/// One declaration, rendered without anything that says WHERE it is.
fn without_position(entity: &Entity) -> serde_json::Map<String, serde_json::Value> {
    let mut value = serde_json::to_value(entity).unwrap_or(serde_json::Value::Null);
    if let Some(object) = value.as_object_mut() {
        object.remove("line_number");
        object.remove("end_line");
        // A SYNTHETIC NAME'S NUMBER IS A POSITION TOO. `<route_handler#4>`
        // becoming `<route_handler#5>` because three handlers were added above
        // it is the declaration moving, not changing. Compared verbatim, one
        // ky commit reported 37 untouched handlers as changed, with
        // `qualified_name` as the only differing field — the renumbering
        // itself, dressed as a change.
        object.insert(
            "qualified_name".to_string(),
            serde_json::Value::String(family(&entity.qualified_name)),
        );
        if let Some(features) = object.get_mut("body_features") {
            strip_positions(features);
        }
    }
    value.as_object().cloned().unwrap_or_default()
}

/// Take the POSITIONS out of a nested structure, and keep the substance.
///
/// Two shapes, and the difference matters. A key holding ONE line — `line`,
/// `def_line`, `start_line`, `end_line` — says only where something sits, so it
/// goes. A key holding a LIST of lines — `use_lines` — also says how MANY times
/// a variable is read, which is substance: replaced by its count, so a variable
/// read once before and once after compares equal, and one read twice does not.
///
/// The keys are `line`, anything ending `_line`, and anything ending `_lines`.
/// Measured against a real report, those are exactly the position-bearing keys
/// under `body_features` and no others: `loop_count`, `numeric_comparisons`,
/// `recursive`, `variable`, `callee` and the argument lists are untouched.
fn strip_positions(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            let keys: Vec<String> = map.keys().cloned().collect();
            for key in keys {
                if key == "line" || key.ends_with("_line") {
                    map.remove(&key);
                } else if key.ends_with("_lines") {
                    let count = map.get(&key).and_then(|v| v.as_array()).map_or(0, Vec::len);
                    map.insert(key, serde_json::Value::from(count));
                }
            }
            for nested in map.values_mut() {
                strip_positions(nested);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                strip_positions(item);
            }
        }
        _ => {}
    }
}

/// A call edge's identity: who calls what, in which file. The line is where it
/// sits, not what it is.
fn call_key(caller: &str, callee: &str, file: &str) -> String {
    format!("{file}\u{1f}{caller}\u{1f}{callee}")
}

/// How an edge reads in a diff.
fn edge_label(caller: &str, callee: &str) -> String {
    format!("{caller} -> {callee}")
}

/// Call edges, by identity, with a line-only move counted apart.
fn diff_calls(before: &AnalysisReport, after: &AnalysisReport) -> EdgeChanges {
    let index = |report: &AnalysisReport| -> BTreeMap<String, (String, u32)> {
        report
            .call_edges
            .iter()
            .map(|e| {
                (
                    call_key(&e.caller, &e.callee, &e.file_path),
                    (edge_label(&e.caller, &e.callee), e.line_number),
                )
            })
            .collect()
    };
    let (old, new) = (index(before), index(after));
    let mut changes = EdgeChanges::default();
    for (key, (label, line)) in &new {
        match old.get(key) {
            None => changes.added.push(label.clone()),
            Some((_, was)) if was != line => changes.moved += 1,
            Some(_) => {}
        }
    }
    for (key, (label, _)) in &old {
        if !new.contains_key(key) {
            changes.removed.push(label.clone());
        }
    }
    changes
}

/// Dependency edges, by source, target, kind and resolution. More than one
/// occurrence of an import can carry different evidence, so compare the set
/// of authored metadata records for each identity, not merely the last row.
fn diff_dependencies(before: &AnalysisReport, after: &AnalysisReport) -> EdgeChanges {
    let index = |report: &AnalysisReport| -> BTreeMap<String, (String, bool, BTreeSet<String>)> {
        let mut edges = BTreeMap::<String, (String, bool, BTreeSet<String>)>::new();
        for d in &report.dependencies {
            let kind = serde_json::to_string(&d.dep_type).unwrap_or_default();
            let resolution = d
                .resolution
                .map(|r| r.code().to_string())
                .unwrap_or_default();
            let key = format!(
                "{}\u{1f}{}\u{1f}{kind}\u{1f}{resolution}",
                d.source, d.target
            );
            let (_, has_empty, records) = edges
                .entry(key)
                .or_insert_with(|| (edge_label(&d.source, &d.target), false, BTreeSet::new()));
            // An empty row is still a possible occurrence of this edge. It
            // is not confused with a metadata-bearing occurrence.
            if d.metadata.is_empty() {
                *has_empty = true;
            } else {
                records.insert(serde_json::to_string(&d.metadata).unwrap_or_default());
            }
        }
        edges
    };
    let (old, new) = (index(before), index(after));
    let mut changes = EdgeChanges::default();
    for (key, (label, has_empty, evidence)) in &new {
        match old.get(key) {
            None => changes.added.push(label.clone()),
            Some((_, had_empty, was)) if has_empty != had_empty || was != evidence => {
                changes.metadata_changed.push(label.clone())
            }
            Some(_) => {}
        }
    }
    for (key, (label, _, _)) in &old {
        if !new.contains_key(key) {
            changes.removed.push(label.clone());
        }
    }
    changes
}

/// Per-entity metrics that moved, one row per metric.
fn diff_metrics(before: &AnalysisReport, after: &AnalysisReport) -> Vec<MetricDelta> {
    let mut deltas = Vec::new();
    for (name, new) in &after.metrics_by_entity {
        let Some(old) = before.metrics_by_entity.get(name) else {
            continue;
        };
        for (metric, was, now) in [
            ("fan_in", old.fan_in, new.fan_in),
            ("fan_out", old.fan_out, new.fan_out),
            (
                "cyclomatic_complexity",
                old.cyclomatic_complexity,
                new.cyclomatic_complexity,
            ),
            ("depth", old.depth, new.depth),
        ] {
            if was != now {
                deltas.push(MetricDelta {
                    qualified_name: name.clone(),
                    metric: metric.to_string(),
                    before: was,
                    after: now,
                });
            }
        }
    }
    deltas
}

/// The top ten of a hotspot list, by name and in order.
fn ranked(hotspots: &[crate::models::Hotspot]) -> Vec<String> {
    hotspots.iter().take(10).map(|h| h.entity.clone()).collect()
}

/// The keys of two maps that are not the same: added, removed or different.
fn changed_keys<V: PartialEq>(
    before: &BTreeMap<String, V>,
    after: &BTreeMap<String, V>,
) -> Vec<String> {
    let mut keys: BTreeSet<&String> = before.keys().collect();
    keys.extend(after.keys());
    keys.into_iter()
        .filter(|k| before.get(*k) != after.get(*k))
        .cloned()
        .collect()
}

/// Whole-tree scores, compared as the report writes them.
fn diff_scores(before: &AnalysisReport, after: &AnalysisReport) -> Vec<ScoreChange> {
    let pairs: [(&str, serde_json::Value, serde_json::Value); 5] = [
        (
            "fragility",
            serde_json::to_value(&before.fragility).unwrap_or_default(),
            serde_json::to_value(&after.fragility).unwrap_or_default(),
        ),
        (
            "doc_coverage",
            serde_json::to_value(before.doc_coverage).unwrap_or_default(),
            serde_json::to_value(after.doc_coverage).unwrap_or_default(),
        ),
        (
            "risk_index",
            serde_json::to_value(&before.risk_index).unwrap_or_default(),
            serde_json::to_value(&after.risk_index).unwrap_or_default(),
        ),
        (
            "production",
            serde_json::to_value(&before.production).unwrap_or_default(),
            serde_json::to_value(&after.production).unwrap_or_default(),
        ),
        // The RANKING, not the scores: who is in the riskiest ten and in what
        // order is what a reader acts on, and a float that moved in the fourth
        // decimal is not. Until this was modelled, every diff of a real commit
        // carried `hotspots` in `unexplained_fields` — the valve working, and
        // nobody acting on it.
        (
            "hotspots",
            serde_json::to_value(ranked(&before.hotspots)).unwrap_or_default(),
            serde_json::to_value(ranked(&after.hotspots)).unwrap_or_default(),
        ),
    ];
    pairs
        .into_iter()
        .filter(|(_, was, now)| was != now)
        .map(|(score, before, after)| ScoreChange {
            score: score.to_string(),
            before,
            after,
        })
        .collect()
}

/// What the later analysis could not do that the earlier one could.
fn diff_completeness(before: &AnalysisReport, after: &AnalysisReport) -> CompletenessChange {
    let was_skipped: BTreeSet<&str> = before
        .skipped_files
        .iter()
        .map(|s| s.path.as_str())
        .collect();
    let newly_skipped: Vec<String> = after
        .skipped_files
        .iter()
        .filter(|s| !was_skipped.contains(s.path.as_str()))
        .map(|s| s.path.clone())
        .collect();
    let was_partial: BTreeSet<String> = before
        .partial_analysis
        .iter()
        .map(|n| format!("{n:?}"))
        .collect();
    let newly_partial: Vec<String> = after
        .partial_analysis
        .iter()
        .map(|n| format!("{n:?}"))
        .filter(|n| !was_partial.contains(n))
        .collect();
    CompletenessChange {
        later_snapshot_read_less: !newly_skipped.is_empty() || !newly_partial.is_empty(),
        newly_skipped,
        newly_partial,
    }
}

/// Callee → its callers, from the edges the report PLACED in its own tree,
/// and an implementation → the declared methods it implements, by
/// [`crate::dispatch`]: a change to `FileSystemBytecodeCache::load_bytecode`
/// reaches whoever calls `BytecodeCache::load_bytecode`.
fn callers_through_dispatch<'r>(
    after: &'r AnalysisReport,
    dispatch: &'r crate::dispatch::Dispatch,
) -> BTreeMap<&'r str, Vec<&'r str>> {
    let mut callers_of: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for edge in after
        .call_edges
        .iter()
        .filter(|e| e.resolution == Some(CallResolution::InTree))
    {
        callers_of
            .entry(edge.callee.as_str())
            .or_default()
            .push(edge.caller.as_str());
    }
    for (implementation, declared) in crate::dispatch::implemented(dispatch) {
        callers_of
            .entry(implementation)
            .or_default()
            .extend(declared);
    }
    // AND THE FUNCTION DEFINING ONE: a change to a closure reaches whoever
    // calls the function it is declared in. See [`crate::defines`].
    // The WHOLE chain: `inner` in `k` in `outer` is reached by `outer`'s
    // callers, however many functions it sits in.
    let declared = crate::defines::of_entities(&after.entities);
    let definers = crate::defines::definers(&declared);
    for child in definers.keys() {
        callers_of
            .entry(child)
            .or_default()
            .extend(crate::defines::ancestors(&definers, child));
    }
    callers_of
}

/// Walk back up the call graph from what changed, and say how far the answer
/// can be trusted.
fn revalidation(
    after: &AnalysisReport,
    callers_of: &BTreeMap<&str, Vec<&str>>,
    entities: &EntityChanges,
    depth: usize,
) -> Revalidation {
    let mut seeds: BTreeSet<String> = entities
        .changed
        .iter()
        .map(|c| c.qualified_name.clone())
        .collect();
    seeds.extend(entities.removed.iter().cloned());
    seeds.extend(entities.added.iter().cloned());

    // Callers, from edges this report RESOLVED to an entity of its own tree.
    // An edge that was never placed cannot be walked, and pretending otherwise
    // is what makes an impact claim wrong rather than incomplete.

    let mut reached: BTreeSet<String> = seeds.clone();
    let mut frontier: Vec<String> = seeds.iter().cloned().collect();
    for _ in 0..depth {
        let mut next = Vec::new();
        for name in &frontier {
            for caller in callers_of.get(name.as_str()).into_iter().flatten() {
                if reached.insert((*caller).to_string()) {
                    next.push((*caller).to_string());
                }
            }
        }
        if next.is_empty() {
            break;
        }
        frontier = next;
    }

    // The hole, measured: an edge that was not placed, whose callee is spelled
    // like something in the set. Each one might be a caller nobody listed.
    let short_names: BTreeSet<&str> = reached.iter().map(|n| short_name(n)).collect();
    let unresolved_candidates = after
        .call_edges
        .iter()
        .filter(|e| e.resolution != Some(CallResolution::InTree))
        .filter(|e| short_names.contains(short_name(&e.callee)))
        .count();

    Revalidation {
        depth,
        entities: reached.into_iter().collect(),
        unresolved_candidates,
        complete: unresolved_candidates == 0,
    }
}

/// Each changed or added declaration of the later snapshot, with the entry
/// points and the tests whose placed calls reach it.
fn reached_from(
    after: &AnalysisReport,
    callers_of: &BTreeMap<&str, Vec<&str>>,
    entities: &EntityChanges,
) -> Vec<Reach> {
    let entries: BTreeMap<&str, crate::models::EntryPointKind> = after
        .entities
        .iter()
        .filter_map(|e| {
            e.entry_point
                .clone()
                .map(|kind| (e.qualified_name.as_str(), kind))
        })
        .collect();
    let tests: BTreeSet<&str> = after
        .entities
        .iter()
        .filter(|e| e.non_production.is_some())
        .map(|e| e.qualified_name.as_str())
        .collect();
    let seeds: BTreeSet<&str> = entities
        .changed
        .iter()
        .map(|c| c.qualified_name.as_str())
        .chain(entities.added.iter().map(String::as_str))
        .collect();
    seeds
        .into_iter()
        .map(|seed| one_reach(seed, callers_of, &entries, &tests))
        .collect()
}

/// One changed declaration's walk up its callers, nearest first.
fn one_reach(
    seed: &str,
    callers_of: &BTreeMap<&str, Vec<&str>>,
    entries: &BTreeMap<&str, crate::models::EntryPointKind>,
    tests: &BTreeSet<&str>,
) -> Reach {
    // `towards` holds, for each caller reached, the one it was reached from:
    // the next step of a shortest chain back to the change.
    let mut towards: BTreeMap<&str, (&str, usize)> = BTreeMap::new();
    let mut queue = std::collections::VecDeque::from([(seed, 0usize)]);
    towards.insert(seed, (seed, 0));
    let (mut found_entries, mut found_tests) = (Vec::new(), Vec::new());
    let mut bounded = false;
    while let Some((at, hops)) = queue.pop_front() {
        if let Some(kind) = entries.get(at) {
            found_entries.push(EntryReach {
                kind: kind.clone(),
                entity: at.to_string(),
                hops,
                path: chain_to(at, seed, &towards),
            });
        }
        if tests.contains(at) && at != seed {
            found_tests.push(TestReach {
                entity: at.to_string(),
                hops,
            });
        }
        for caller in callers_of.get(at).into_iter().flatten() {
            if towards.len() >= REACH_BOUND {
                bounded = true;
                break;
            }
            if !towards.contains_key(caller) {
                towards.insert(caller, (at, hops + 1));
                queue.push_back((caller, hops + 1));
            }
        }
    }
    let (entry_points_total, tests_total) = (found_entries.len(), found_tests.len());
    found_entries.truncate(REACH_KEPT);
    found_tests.truncate(REACH_KEPT);
    Reach {
        entity: seed.to_string(),
        entry_points: found_entries,
        entry_points_total,
        tests: found_tests,
        tests_total,
        bounded,
    }
}

/// The chain of calls from `from` down to `seed`, following `towards`.
fn chain_to(from: &str, seed: &str, towards: &BTreeMap<&str, (&str, usize)>) -> Vec<String> {
    let mut chain = vec![from.to_string()];
    let mut at = from;
    while at != seed {
        let Some((next, _)) = towards.get(at) else {
            break;
        };
        chain.push((*next).to_string());
        at = next;
    }
    chain
}

/// The last segment of a name, whichever separator the language writes.
///
/// A resolved entity is `src/db.ts::connect` or `m.py::helper`; a callee that
/// was never placed is the text the source wrote — `obj.helper`, `np.array`.
/// Comparing the two needs the same end of both, and the separators differ.
fn short_name(name: &str) -> &str {
    name.rsplit([':', '.']).next().unwrap_or(name)
}

/// Everything the structured answer reported, for deciding what it explains.
struct Explained<'a> {
    files: &'a FileChanges,
    entities: &'a EntityChanges,
    calls: &'a EdgeChanges,
    dependencies: &'a EdgeChanges,
    metrics: &'a [MetricDelta],
    scores: &'a [ScoreChange],
    module_use_def_changed: &'a [String],
    completeness: &'a CompletenessChange,
}

impl Explained<'_> {
    /// Every report field the structured answer actually spoke about.
    ///
    /// "I model this field" is not the test — "I said what changed in it" is.
    /// A field this diff models and found nothing in still differs for some
    /// reason nobody has stated, and that reason has to reach the reader.
    fn spoken_for(&self) -> BTreeSet<&'static str> {
        let entities_moved = self.entities.touched();
        [
            ("file_hashes", self.files.touched()),
            ("entities", entities_moved),
            ("call_edges", self.calls.touched()),
            ("dependencies", self.dependencies.touched()),
            // A row per entity: it also moves when an entity appears or goes,
            // which the entity lists have already said.
            (
                "metrics_by_entity",
                !self.metrics.is_empty() || entities_moved,
            ),
            (
                "module_use_def_chains",
                !self.module_use_def_changed.is_empty(),
            ),
            ("skipped_files", !self.completeness.newly_skipped.is_empty()),
            (
                "partial_analysis",
                !self.completeness.newly_partial.is_empty(),
            ),
        ]
        .into_iter()
        .filter(|(_, said)| *said)
        .map(|(field, _)| field)
        .collect()
    }

    /// Does the structured answer account for a difference in this field?
    ///
    /// A score names its own field, so the score list answers for those
    /// directly.
    fn covers(&self, spoken: &BTreeSet<&'static str>, field: &str) -> bool {
        spoken.contains(field) || self.scores.iter().any(|s| s.score == field)
    }
}

impl FileChanges {
    /// Did anything about the file set change?
    fn touched(&self) -> bool {
        !self.added.is_empty() || !self.removed.is_empty() || !self.changed.is_empty()
    }
}

impl EntityChanges {
    /// Did any declaration appear, go, change or move?
    fn touched(&self) -> bool {
        !self.added.is_empty()
            || !self.removed.is_empty()
            || !self.changed.is_empty()
            || self.moved > 0
    }
}

impl EdgeChanges {
    /// Did any edge appear, go or shift line?
    fn touched(&self) -> bool {
        !self.added.is_empty()
            || !self.removed.is_empty()
            || self.moved > 0
            || !self.metadata_changed.is_empty()
    }
}

/// Fields that differ and that the structure above did not account for.
///
/// The two reports are compared WHOLE, exactly as verification compares them,
/// and every field the structured answer actually spoke about is struck off.
/// What is left is named: a difference this module cannot express is still a
/// difference, and the one thing a diff may never do is answer "nothing
/// changed" about two documents that are not the same.
fn unexplained(
    before: &AnalysisReport,
    after: &AnalysisReport,
    explained: &Explained<'_>,
) -> Vec<String> {
    let render = |report: &AnalysisReport| -> serde_json::Map<String, serde_json::Value> {
        let mut value = serde_json::to_value(report).unwrap_or(serde_json::Value::Null);
        if let Some(object) = value.as_object_mut() {
            // Not derived from the source: the clock, the directory's name, the
            // tool's own provenance, and the id that covers them.
            object.remove("extracted_at");
            object.remove("repository_name");
            object.remove("analyzer_provenance");
            object.remove("snapshot_id");
            // The two gap lists counted: it moves only when they move, and
            // they are compared here themselves.
            object.remove("completeness");
        }
        value.as_object().cloned().unwrap_or_default()
    };
    let (old, new) = (render(before), render(after));
    let mut keys: BTreeSet<&String> = old.keys().collect();
    keys.extend(new.keys());
    let spoken = explained.spoken_for();
    keys.into_iter()
        .filter(|k| old.get(*k) != new.get(*k))
        .filter(|k| !explained.covers(&spoken, k))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn analyse(dir: &std::path::Path) -> AnalysisReport {
        crate::analyze(&crate::AnalyzeOptions {
            root: dir.to_path_buf(),
            ..crate::AnalyzeOptions::default()
        })
        .expect("analysis succeeds")
    }

    fn scratch(tag: &str) -> std::path::PathBuf {
        // A counter, not `line!()`: this helper sits on one line, so every
        // caller would get the same name and two tests would share a tree.
        static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "muundo-diff-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a tree");
        dir
    }

    /// An edited guard two calls below a route, and under a test: the diff
    /// says it runs on that route — with the chain of calls — and which test
    /// exercises it.
    #[test]
    fn a_change_names_the_routes_and_the_tests_that_reach_it() {
        let dir = scratch("reach");
        std::fs::create_dir_all(dir.join("tests")).unwrap();
        let app = |value: u8| {
            format!(
                "from flask import Flask\n\napp = Flask(__name__)\n\n\n@app.route(\"/login\")\ndef login():\n    return check()\n\n\ndef check():\n    return guard()\n\n\ndef guard():\n    return {value}\n"
            )
        };
        std::fs::write(dir.join("app.py"), app(1)).unwrap();
        std::fs::write(
            dir.join("tests/test_guard.py"),
            "from app import guard\n\n\ndef test_guard():\n    assert guard() == 1\n",
        )
        .unwrap();
        let before = analyse(&dir);
        std::fs::write(dir.join("app.py"), app(2)).unwrap();
        let after = analyse(&dir);

        let d = diff(&before, &after, &DiffSpec::default());
        let guard = d
            .reached_from
            .iter()
            .find(|r| r.entity.ends_with("guard"))
            .unwrap_or_else(|| panic!("the edited guard has a reach: {:?}", d.reached_from));
        let route = guard
            .entry_points
            .iter()
            .find(|e| e.entity.ends_with("login"))
            .unwrap_or_else(|| panic!("the route reaches it: {guard:?}"));
        assert_eq!(route.kind, crate::models::EntryPointKind::HttpRoute);
        assert_eq!(route.hops, 2);
        assert_eq!(
            route.path.iter().map(|p| short_name(p)).collect::<Vec<_>>(),
            vec!["login", "check", "guard"]
        );
        assert!(
            guard
                .tests
                .iter()
                .any(|t| t.entity.ends_with("test_guard") && t.hops == 1),
            "{guard:?}"
        );
        assert!(!guard.bounded);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A one-function edit, end to end: the file, the declaration, and who
    /// calls it.
    #[test]
    fn an_edited_function_names_itself_and_its_callers() {
        let dir = scratch("edit");
        std::fs::write(
            dir.join("m.py"),
            "def helper():\n    return 1\n\n\ndef run():\n    return helper()\n",
        )
        .unwrap();
        let before = analyse(&dir);
        std::fs::write(
            dir.join("m.py"),
            "def helper():\n    return 2\n\n\ndef run():\n    return helper()\n",
        )
        .unwrap();
        let after = analyse(&dir);

        let d = diff(&before, &after, &DiffSpec::default());
        assert_eq!(d.files.changed, vec!["m.py".to_string()], "{d:?}");
        assert!(
            d.entities
                .changed
                .iter()
                .any(|c| c.qualified_name.ends_with("helper")),
            "the edited declaration is named: {:?}",
            d.entities.changed,
        );
        assert!(
            d.revalidate.entities.iter().any(|e| e.ends_with("run")),
            "and so is what calls it: {:?}",
            d.revalidate,
        );
        assert!(
            d.unexplained_fields.is_empty(),
            "every difference is accounted for: {:?}",
            d.unexplained_fields,
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A DECLARATION THAT ONLY MOVED IS NOT A DECLARATION THAT CHANGED.
    ///
    /// Inserting one function shifts every declaration below it. Reported
    /// verbatim, a three-line insertion becomes a page of "changed" names with
    /// the real change somewhere inside it.
    #[test]
    fn a_declaration_pushed_down_the_file_is_counted_not_listed() {
        let dir = scratch("moved");
        std::fs::write(
            dir.join("m.py"),
            "def a():\n    return 1\n\n\ndef b():\n    return a()\n",
        )
        .unwrap();
        let before = analyse(&dir);
        // One new function at the TOP: everything below it moves, nothing
        // below it changes.
        std::fs::write(
            dir.join("m.py"),
            "def inserted():\n    return 0\n\n\ndef a():\n    return 1\n\n\ndef b():\n    return a()\n",
        )
        .unwrap();
        let after = analyse(&dir);

        let d = diff(&before, &after, &DiffSpec::default());
        assert_eq!(
            d.entities.added,
            vec!["m.py::inserted".to_string()],
            "the real change is the one name in the list: {:?}",
            d.entities,
        );
        assert!(
            d.entities.changed.is_empty(),
            "nothing below it CHANGED: {:?}",
            d.entities.changed,
        );
        assert_eq!(
            d.entities.moved, 2,
            "and both of them moved: {:?}",
            d.entities
        );
        assert!(
            d.unexplained_fields.is_empty(),
            "a move still accounts for the difference in `entities`: {:?}",
            d.unexplained_fields,
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// AN EDIT DEEP INSIDE A LONG DECLARATION IS A CHANGE, and for most of a
    /// real tree it is the only evidence there is.
    ///
    /// Found by the change corpus and reproduced exactly: a 2 434-character
    /// function with one string literal changed past the 500-character
    /// snippet cap, moving no use-def chain, no argument flow and no loop
    /// count. Before the content digest, the diff answered "the file changed"
    /// and named no declaration — with `unexplained_fields` empty, because the
    /// report itself did not differ. 42 % of muundo's own `core/`
    /// declarations are long enough to fall in that hole.
    #[test]
    fn an_edit_past_the_snippet_cap_is_still_a_change() {
        let dir = scratch("deep");
        let filler: String = (0..30)
            .map(|n| format!("    x = \"padding line {n} identical in both versions\"\n"))
            .collect();
        let write = |tail: &str| {
            std::fs::write(
                dir.join("m.py"),
                format!("def long_one():\n{filler}    return \"{tail}\"\n"),
            )
            .unwrap();
        };
        write("ORIGINAL");
        let before = analyse(&dir);
        write("CHANGED");
        let after = analyse(&dir);

        let d = diff(&before, &after, &DiffSpec::default());
        assert_eq!(
            d.entities
                .changed
                .iter()
                .map(|c| c.qualified_name.as_str())
                .collect::<Vec<_>>(),
            vec!["m.py::long_one"],
            "an edit past the snippet cap must still name its declaration: {:?}",
            d.entities,
        );
        assert!(
            d.entities.changed[0]
                .fields
                .iter()
                .any(|f| f == "content_digest"),
            "and the digest is what saw it: {:?}",
            d.entities.changed[0],
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// AND A MOVE IS STILL A MOVE. The digest covers bytes, not positions, so
    /// a declaration pushed down the file keeps it.
    #[test]
    fn the_digest_does_not_turn_a_move_into_a_change() {
        let dir = scratch("digestmove");
        std::fs::write(dir.join("m.py"), "def a():\n    return 1\n").unwrap();
        let before = analyse(&dir);
        std::fs::write(
            dir.join("m.py"),
            "def inserted():\n    return 0\n\n\ndef a():\n    return 1\n",
        )
        .unwrap();
        let after = analyse(&dir);

        let d = diff(&before, &after, &DiffSpec::default());
        assert!(d.entities.changed.is_empty(), "{:?}", d.entities.changed);
        assert_eq!(d.entities.moved, 1, "{:?}", d.entities);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A CONTAINER THAT GREW CHANGED, even when nothing else about it did.
    ///
    /// Found by the change corpus on `click` 271effb3d96d: adding a method to
    /// `Option` moved the class's `end_line` and left every other field of it
    /// identical — a class keeps no body features and its snippet does not
    /// reach its methods. Reported as a move, the one declaration a reviewer
    /// would look at first said nothing had happened to it.
    #[test]
    fn a_declaration_that_grew_is_changed_not_moved() {
        let dir = scratch("grew");
        std::fs::write(
            dir.join("m.py"),
            "class Holder:\n    def a(self):\n        return 1\n",
        )
        .unwrap();
        let before = analyse(&dir);
        std::fs::write(
            dir.join("m.py"),
            "class Holder:\n    def a(self):\n        return 1\n\n    def b(self):\n        return 2\n",
        )
        .unwrap();
        let after = analyse(&dir);

        let d = diff(&before, &after, &DiffSpec::default());
        assert!(
            d.entities
                .changed
                .iter()
                .any(|c| c.qualified_name.ends_with("Holder")),
            "the container that grew must be named: {:?}",
            d.entities,
        );
        assert!(
            d.entities.added.iter().any(|a| a.ends_with("::b")),
            "and so must what appeared inside it: {:?}",
            d.entities.added,
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// And a declaration that really changed is still listed, with its fields.
    #[test]
    fn a_declaration_whose_body_changed_is_still_named() {
        let dir = scratch("changed");
        std::fs::write(dir.join("m.py"), "def a(x):\n    return x\n").unwrap();
        let before = analyse(&dir);
        std::fs::write(dir.join("m.py"), "def a(x, y):\n    return x + y\n").unwrap();
        let after = analyse(&dir);

        let d = diff(&before, &after, &DiffSpec::default());
        assert_eq!(d.entities.changed.len(), 1, "{:?}", d.entities);
        assert!(
            d.entities.changed[0]
                .fields
                .contains(&"parameters".to_string()),
            "and the field that moved is named: {:?}",
            d.entities.changed[0],
        );
        assert_eq!(d.entities.moved, 0, "it changed, so it is not a move");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// AN IMPACT CLAIM SAYS HOW FAR IT IS TRUSTWORTHY.
    ///
    /// A call muundo could not place, whose callee is spelled like something in
    /// the revalidation set, is a caller that might be missing from it. The
    /// diff counts those and refuses to call the set complete.
    #[test]
    fn an_unplaced_call_makes_the_blast_radius_a_lower_bound() {
        // TWO `helper`s, in two files: the call in `caller.py` names one of
        // them and nothing here says which, so the edge is not placed. That is
        // the ordinary shape of the hole — an ambiguity, not an exotic case.
        let dir = scratch("bound");
        std::fs::write(dir.join("m.py"), "def helper():\n    return 1\n").unwrap();
        std::fs::write(dir.join("n.py"), "def helper():\n    return 9\n").unwrap();
        std::fs::write(
            dir.join("caller.py"),
            "def run(obj):\n    return obj.helper()\n",
        )
        .unwrap();
        let before = analyse(&dir);
        std::fs::write(dir.join("m.py"), "def helper():\n    return 2\n").unwrap();
        let after = analyse(&dir);

        let d = diff(&before, &after, &DiffSpec::default());
        assert!(
            d.revalidate.unresolved_candidates > 0,
            "the method call on an untracked receiver is the hole: {:?}",
            d.revalidate,
        );
        assert!(
            !d.revalidate.complete,
            "so the set is a lower bound and says so: {:?}",
            d.revalidate,
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A file the later analysis could not read makes every other list a
    /// statement about a smaller tree, and the diff says so.
    #[test]
    fn a_newly_skipped_file_is_reported_as_reading_less() {
        let dir = scratch("skip");
        std::fs::write(dir.join("m.py"), "def f():\n    return 1\n").unwrap();
        let before = analyse(&dir);
        std::fs::write(dir.join("broken.py"), [0xff, 0xfe, 0x00, 0x41]).unwrap();
        let after = analyse(&dir);

        let d = diff(&before, &after, &DiffSpec::default());
        assert!(
            d.completeness.later_snapshot_read_less,
            "{:?}",
            d.completeness
        );
        assert!(
            d.completeness
                .newly_skipped
                .iter()
                .any(|p| p.ends_with("broken.py")),
            "{:?}",
            d.completeness,
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TWO IDENTICAL SNAPSHOTS DIFFER IN NOTHING, INCLUDING IN THE FIELDS THIS
    /// MODULE DOES NOT MODEL.
    #[test]
    fn an_unchanged_tree_produces_an_empty_diff() {
        let dir = scratch("same");
        std::fs::write(
            dir.join("m.py"),
            "def helper():\n    return 1\n\n\ndef run():\n    return helper()\n",
        )
        .unwrap();
        let before = analyse(&dir);
        let after = analyse(&dir);

        let d = diff(&before, &after, &DiffSpec::default());
        assert!(d.files.added.is_empty() && d.files.changed.is_empty());
        assert!(d.entities.changed.is_empty() && d.entities.added.is_empty());
        assert!(d.calls.added.is_empty() && d.calls.removed.is_empty());
        assert!(d.metrics.is_empty());
        assert!(
            d.unexplained_fields.is_empty(),
            "nothing differs at all: {:?}",
            d.unexplained_fields,
        );
        assert_eq!(d.before, d.after, "and it is the same snapshot");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A DIFFERENCE THE STRUCTURE CANNOT EXPRESS IS STILL REPORTED.
    ///
    /// This is what makes the diff safe to read instead of the whole document:
    /// it never answers "nothing changed" about two documents that differ.
    #[test]
    fn a_field_this_module_does_not_model_is_named_rather_than_dropped() {
        let dir = scratch("unmodelled");
        std::fs::write(dir.join("m.py"), "def f():\n    return 1\n").unwrap();
        let before = analyse(&dir);
        let mut after = analyse(&dir);
        // A field no part of the structured answer covers.
        after.metadata.insert(
            "note".to_string(),
            serde_json::Value::String("added by hand".to_string()),
        );

        let d = diff(&before, &after, &DiffSpec::default());
        assert_eq!(
            d.unexplained_fields,
            vec!["metadata".to_string()],
            "a difference nothing explained must be named: {d:?}",
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A cut list says what it kept and what there was.
    #[test]
    fn a_cut_diff_declares_what_it_left_out() {
        let dir = scratch("cut");
        std::fs::write(dir.join("m.py"), "def a():\n    return 1\n").unwrap();
        let before = analyse(&dir);
        std::fs::write(
            dir.join("m.py"),
            "def a():\n    return 1\n\n\ndef b():\n    return 2\n\n\ndef c():\n    return 3\n",
        )
        .unwrap();
        let after = analyse(&dir);

        let d = diff(
            &before,
            &after,
            &DiffSpec {
                depth: 1,
                max_items: Some(1),
            },
        );
        assert_eq!(d.entities.added.len(), 1);
        assert!(
            d.truncated
                .iter()
                .any(|t| t.field == "entities.added" && t.kept == 1 && t.total == 2),
            "the cut is declared: {:?}",
            d.truncated,
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
