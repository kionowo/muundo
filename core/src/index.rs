//! Seven questions, answered without reading the report.
//!
//! # Why this exists
//!
//! The snapshot store made an analysis survive. It did not make a question
//! cheap: asking anything still meant reading the whole document — 11 MB for
//! muundo's own `core/`, 30.8 MB for a 259 000-line tree — to answer something
//! that fits in twenty lines.
//!
//! So a snapshot gets an INDEX beside it: the declarations, the call edges and
//! the totals, without the bodies, the snippets, the state-flow points or the
//! use-def chains. For `core/` that is 2 MB against 11, and it is what every
//! query below reads.
//!
//! # What a query always says
//!
//! * **Which snapshot answered.** Every answer carries the id, so a claim can
//!   be taken back to a verifiable report.
//! * **Where the answer stops.** A traversal walks edges resolved to an entity
//!   of this tree, because an edge that was never placed cannot be walked. Each
//!   answer counts the unplaced calls that could have belonged in it and says
//!   `complete: false` when there are any — the same rule the diff's
//!   revalidation uses, for the same reason.
//! * **Whether the analysis behind it was whole.** A snapshot that skipped
//!   files answers about a subset of the tree, and says so.
//!
//! # What it is not
//!
//! Not a database and not a server: one file beside the snapshot, read whole,
//! held in memory for the length of one question. It is smaller than the
//! report by the ratio above, which is the entire trick.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde::{Deserialize, Serialize};

use crate::models::{
    AnalysisReport, CallResolution, DependencyResolution, DependencyType, EntityKind, Visibility,
};
use crate::view::Truncation;

/// The recipe this index was built by. An index written by another recipe is
/// rebuilt rather than read: a field that moved is a wrong answer, not a
/// missing one.
pub const INDEX_VERSION: u32 = 3;

/// One declaration, as a query needs it: what it is and where, without its
/// body.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct IndexedEntity {
    /// The name every other answer joins on.
    pub qualified_name: String,
    /// Its short name.
    pub name: String,
    /// Function, class, method, …
    #[serde(rename = "type")]
    pub kind: EntityKind,
    /// The file it is declared in, relative to the analysed root.
    pub file_path: String,
    /// Where the declaration starts.
    pub line_number: u32,
    /// Where it ends, when the extractor said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_line: Option<u32>,
    /// Public, private, …
    pub visibility: Visibility,
    /// Whether it carries documentation, when the extractor said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub documented: Option<bool>,
    /// What it accepts, by name.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parameters: Vec<String>,
    /// Callers, callees, complexity and depth, when the report computed them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metrics: Option<crate::models::GraphMetrics>,
}

/// One call, as a traversal needs it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct IndexedCall {
    /// The entity that calls.
    pub caller: String,
    /// What it calls — a qualified name when the call was placed, the text the
    /// source wrote when it was not.
    pub callee: String,
    /// The file the call sits in.
    pub file_path: String,
    /// The line it sits on.
    pub line_number: u32,
    /// What became of the callee. Absent on a snapshot from a build that did
    /// not classify.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution: Option<CallResolution>,
}

/// One dependency edge: an import a file writes, or a type a declaration
/// extends. What `impact` reads to say who else stands on a change.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct IndexedDependency {
    /// The file that imports, or the declaration that extends.
    pub source: String,
    /// What the source wrote, never rewritten.
    pub target: String,
    /// Imports, extends, implements, …
    #[serde(rename = "type")]
    pub kind: DependencyType,
    /// The file `target` names, when the analysis found it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_target: Option<String>,
    /// What became of `target`. Absent when the build did not classify.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution: Option<DependencyResolution>,
}

/// What a tree adds up to.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Totals {
    /// Files the analysis read.
    pub files: usize,
    /// Declarations found.
    pub entities: usize,
    /// Call edges found.
    pub calls: usize,
    /// Call edges by what became of them, keyed by the published code.
    pub calls_by_resolution: BTreeMap<String, usize>,
    /// Dependency edges found.
    pub dependencies: usize,
}

/// A snapshot, reduced to what answers a question.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotIndex {
    /// The recipe that built this index.
    pub version: u32,
    /// The snapshot it was built from.
    pub snapshot_id: String,
    /// The analysed tree's own name.
    pub repository_name: String,
    /// When the analysis ran.
    pub extracted_at: String,
    /// The engine build behind it.
    pub engine: String,
    /// Whether that analysis read everything it was given.
    pub complete: bool,
    /// How many files it could not read.
    pub skipped_files: usize,
    /// How many stages stopped early.
    pub partial_stages: usize,
    /// Declarations, sorted by qualified name.
    pub entities: Vec<IndexedEntity>,
    /// Call edges, in report order.
    pub calls: Vec<IndexedCall>,
    /// Imports and inheritance, in report order. The other dependency kinds
    /// (state, headers, FFI) answer no question asked of an index.
    #[serde(default)]
    pub dependencies: Vec<IndexedDependency>,
    /// What the tree adds up to.
    pub totals: Totals,
    /// The riskiest entities, as the report scored them.
    pub hotspots: Vec<crate::models::Hotspot>,
    /// Every file the snapshot read, with its digest — what `freshness`
    /// compares against the tree.
    pub file_hashes: BTreeMap<String, String>,
    /// What each closed holder's site may run — the report's
    /// `metadata.closed_holder` (`crate::closed_holder`) — which `impact`
    /// follows as it follows an override.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub closed_holders: BTreeMap<String, Vec<String>>,
    /// The dispatch relation of the snapshot, derived once on first ask and
    /// kept for every later query (`crate::dispatch`).
    #[serde(skip)]
    pub(crate) dispatch: std::sync::OnceLock<crate::dispatch::Dispatch>,
    /// What defines what — see [`crate::defines`]: worked out once per
    /// index, on first ask, as the dispatch is.
    #[serde(skip)]
    pub(crate) definers: std::sync::OnceLock<std::collections::BTreeMap<String, String>>,
}

impl SnapshotIndex {
    /// Build an index from a report.
    ///
    /// One pass. The report is borrowed, not consumed: the caller has just
    /// written it and may still want it.
    pub fn build(report: &AnalysisReport) -> SnapshotIndex {
        let mut entities: Vec<IndexedEntity> = report
            .entities
            .iter()
            .map(|entity| IndexedEntity {
                qualified_name: entity.qualified_name.clone(),
                name: entity.name.clone(),
                kind: entity.entity_type.clone(),
                file_path: entity.file_path.clone(),
                line_number: entity.line_number,
                end_line: entity.end_line,
                visibility: entity.visibility.clone(),
                documented: entity.documented,
                parameters: entity.parameters.clone(),
                metrics: report
                    .metrics_by_entity
                    .get(&entity.qualified_name)
                    .cloned(),
            })
            .collect();
        entities.sort_by(|a, b| a.qualified_name.cmp(&b.qualified_name));

        let calls: Vec<IndexedCall> = report
            .call_edges
            .iter()
            .map(|edge| IndexedCall {
                caller: edge.caller.clone(),
                callee: edge.callee.clone(),
                file_path: edge.file_path.clone(),
                line_number: edge.line_number,
                resolution: edge.resolution,
            })
            .collect();

        let dependencies: Vec<IndexedDependency> = report
            .dependencies
            .iter()
            .filter(|d| {
                matches!(
                    d.dep_type,
                    DependencyType::Imports | DependencyType::Extends | DependencyType::Implements
                )
            })
            .map(|d| IndexedDependency {
                source: d.source.clone(),
                target: d.target.clone(),
                kind: d.dep_type.clone(),
                resolved_target: d.resolved_target.clone(),
                resolution: d.resolution,
            })
            .collect();

        let mut calls_by_resolution: BTreeMap<String, usize> = BTreeMap::new();
        for call in &calls {
            let key = call
                .resolution
                .map_or("unclassified", CallResolution::code)
                .to_string();
            *calls_by_resolution.entry(key).or_default() += 1;
        }

        SnapshotIndex {
            version: INDEX_VERSION,
            snapshot_id: report
                .snapshot_id
                .clone()
                .unwrap_or_else(|| crate::snapshot::snapshot_id(report)),
            repository_name: report.repository_name.clone(),
            extracted_at: report.extracted_at.clone(),
            engine: report.analyzer_provenance.muundo_version.clone(),
            complete: report.is_complete(),
            skipped_files: report.skipped_files.len(),
            partial_stages: report.partial_analysis.len(),
            totals: Totals {
                files: report.file_hashes.len(),
                entities: entities.len(),
                calls: calls.len(),
                calls_by_resolution,
                dependencies: report.dependencies.len(),
            },
            hotspots: report.hotspots.clone(),
            file_hashes: report.file_hashes.clone(),
            entities,
            calls,
            dependencies,
            closed_holders: crate::closed_holder::recorded(&report.entities),
            dispatch: std::sync::OnceLock::new(),
            definers: std::sync::OnceLock::new(),
        }
    }

    /// The declaration of one entity, by qualified name.
    pub fn entity(&self, qualified_name: &str) -> Option<&IndexedEntity> {
        self.entities
            .binary_search_by(|e| e.qualified_name.as_str().cmp(qualified_name))
            .ok()
            .map(|at| &self.entities[at])
    }

    /// Entities whose short or qualified name matches, for a caller who knows
    /// what they are looking for but not where it lives.
    pub fn find(&self, needle: &str, max: usize) -> Vec<&IndexedEntity> {
        self.entities
            .iter()
            .filter(|e| e.qualified_name == needle || e.name == needle)
            .take(max)
            .collect()
    }
}

/// Every answer says which snapshot gave it, and where it stops.
#[derive(Debug, Clone, Serialize)]
pub struct Answer<T> {
    /// The snapshot that answered.
    pub of: String,
    /// The analysed tree's name, so a reader knows what they asked about.
    pub repository_name: String,
    /// The answer.
    pub result: T,
    /// What this answer could not establish.
    pub limits: AnswerLimits,
}

/// The boundary of one answer.
#[derive(Debug, Clone, Default, Serialize)]
pub struct AnswerLimits {
    /// True when nothing was left out and nothing was unplaced.
    pub complete: bool,
    /// Calls the analysis could not place whose callee is spelled like
    /// something in this answer. Each one might belong in it.
    pub unresolved_candidates: usize,
    /// True when the analysis behind the snapshot skipped files or stopped a
    /// stage early — every count here is then a count over a subset.
    pub snapshot_incomplete: bool,
    /// Imports this analysis could not follow whose last segment is spelled
    /// like a file in this answer. Each one might be an importer missing from
    /// it. Only `impact` counts them; absent elsewhere.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unresolved_imports: Option<usize>,
    /// Declarations that extend a name several types of this tree carry, one
    /// of them in this answer. Each one might be a subtype missing from it.
    /// Only `impact` counts them; absent elsewhere.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ambiguous_subtypes: Option<usize>,
    /// Every list that was cut short, with what it kept and what there was.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub truncated: Vec<Truncation>,
}

/// One end of a call, as an answer prints it.
#[derive(Debug, Clone, Serialize)]
pub struct CallSite {
    /// The entity at the other end.
    pub entity: String,
    /// Where the call sits.
    pub file_path: String,
    /// The line it sits on.
    pub line_number: u32,
    /// What became of the callee.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolution: Option<CallResolution>,
    /// How many hops from the entity that was asked about.
    pub depth: usize,
}

/// What a file declares.
#[derive(Debug, Clone, Serialize)]
pub struct FileApi {
    /// The file, as the report spells it.
    pub file_path: String,
    /// What it declares, in declaration order.
    pub declarations: Vec<IndexedEntity>,
}

/// What a tree looks like from above.
#[derive(Debug, Clone, Serialize)]
pub struct Summary {
    /// What it adds up to.
    pub totals: Totals,
    /// The most-called entities, most first.
    pub hubs: Vec<Hub>,
    /// The riskiest entities, as the report scored them.
    pub hotspots: Vec<crate::models::Hotspot>,
    /// When the analysis ran, and with which engine.
    pub extracted_at: String,
    /// The engine build.
    pub engine: String,
}

/// An entity many others call.
#[derive(Debug, Clone, Serialize)]
pub struct Hub {
    /// Its qualified name.
    pub entity: String,
    /// How many placed calls reach it.
    pub callers: usize,
}

/// Which way a traversal goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// Who calls this.
    In,
    /// What this calls.
    Out,
}

/// How much of an answer to compute.
#[derive(Debug, Clone)]
pub struct QuerySpec {
    /// How many hops to walk. `1` is the direct neighbours.
    pub depth: usize,
    /// At most this many items. Every cut is declared.
    pub max_items: Option<usize>,
    /// How many items to pass over first, so a list too long for one answer
    /// is read in pages: each cut says where the next one starts.
    pub offset: usize,
}

impl Default for QuerySpec {
    /// One hop, uncut — a reviewer's first question is "who calls this".
    fn default() -> Self {
        Self {
            depth: 1,
            max_items: None,
            offset: 0,
        }
    }
}

/// The page of `items` that `spec` asks for: `offset` items passed over, at
/// most `max_items` kept, and any cut declared with where the next page
/// starts. The one place a query answer's list is shortened.
pub(crate) fn page<T>(
    mut items: Vec<T>,
    field: &str,
    spec: &QuerySpec,
    truncated: &mut Vec<Truncation>,
) -> Vec<T> {
    let total = items.len();
    let start = spec.offset.min(total);
    let end = spec
        .max_items
        .map_or(total, |max| start.saturating_add(max).min(total));
    if spec.offset == 0 && end == total {
        return items;
    }
    items.truncate(end);
    items.drain(..start);
    truncated.push(Truncation {
        field: field.to_string(),
        kept: end - start,
        total,
        offset: spec.offset,
        next_offset: (end < total).then_some(end),
    });
    items
}

/// Everything a traversal needs, built once per query.
pub(crate) struct Edges<'a> {
    /// Callee → the calls that reach it, placed ones only.
    inbound: HashMap<&'a str, Vec<&'a IndexedCall>>,
    /// Caller → the calls it makes.
    outbound: HashMap<&'a str, Vec<&'a IndexedCall>>,
}

impl<'a> Edges<'a> {
    /// Index the edges of one snapshot.
    ///
    /// Only calls placed IN THIS TREE are walkable: an edge whose callee was
    /// never resolved names a function whose home is unknown, and following it
    /// would be inventing one.
    pub(crate) fn of(index: &'a SnapshotIndex) -> Edges<'a> {
        let mut inbound: HashMap<&str, Vec<&IndexedCall>> = HashMap::new();
        let mut outbound: HashMap<&str, Vec<&IndexedCall>> = HashMap::new();
        for call in &index.calls {
            if call.resolution == Some(CallResolution::InTree) {
                inbound.entry(call.callee.as_str()).or_default().push(call);
                outbound.entry(call.caller.as_str()).or_default().push(call);
            }
        }
        Edges { inbound, outbound }
    }

    /// The calls one side of one entity.
    fn from(&self, entity: &str, direction: Direction) -> &[&'a IndexedCall] {
        let map = match direction {
            Direction::In => &self.inbound,
            Direction::Out => &self.outbound,
        };
        map.get(entity).map_or(&[][..], Vec::as_slice)
    }
}

/// The last segment of a name, whichever separator the language writes.
pub(crate) fn short_name(name: &str) -> &str {
    name.rsplit([':', '.']).next().unwrap_or(name)
}

/// Unplaced calls on a frontier the traversal actually expanded.
fn unresolved_candidates(
    index: &SnapshotIndex,
    direction: Direction,
    expanded: &BTreeSet<String>,
) -> usize {
    match direction {
        Direction::Out => index
            .calls
            .iter()
            .filter(|call| call.resolution != Some(CallResolution::InTree))
            .filter(|call| expanded.contains(&call.caller))
            .count(),
        Direction::In => {
            let shorts: BTreeSet<&str> = expanded.iter().map(|name| short_name(name)).collect();
            index
                .calls
                .iter()
                .filter(|call| call.resolution != Some(CallResolution::InTree))
                .filter(|call| shorts.contains(short_name(&call.callee)))
                .count()
        }
    }
}

/// Wrap a result with its snapshot and its boundary.
pub(crate) fn answer<T>(
    index: &SnapshotIndex,
    result: T,
    direction: Option<Direction>,
    expanded: &BTreeSet<String>,
    truncated: Vec<Truncation>,
) -> Answer<T> {
    let unresolved = direction
        .map(|direction| unresolved_candidates(index, direction, expanded))
        .unwrap_or(0);
    Answer {
        of: index.snapshot_id.clone(),
        repository_name: index.repository_name.clone(),
        result,
        limits: AnswerLimits {
            complete: unresolved == 0 && truncated.is_empty() && index.complete,
            unresolved_candidates: unresolved,
            snapshot_incomplete: !index.complete,
            unresolved_imports: None,
            ambiguous_subtypes: None,
            truncated,
        },
    }
}

/// What one entity is: its declaration and its metrics.
pub fn entity(index: &SnapshotIndex, name: &str) -> Option<Answer<IndexedEntity>> {
    let qualified = start_of(index, name)?;
    let found = index.entity(&qualified)?;
    Some(answer(
        index,
        found.clone(),
        None,
        &BTreeSet::new(),
        Vec::new(),
    ))
}

/// The qualified name a caller meant, when exactly one declaration answers to
/// what they typed.
///
/// A short name is a convenience, not a guess: two declarations called `run`
/// are two different questions, so an ambiguous one answers nothing.
fn start_of(index: &SnapshotIndex, name: &str) -> Option<String> {
    resolve_name(index, name).ok()
}

/// Why a name answered to no single declaration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NameError {
    /// Nothing is declared under it.
    NotFound,
    /// Several declarations answer to it — their qualified names, the first
    /// [`AMBIGUOUS_SHOWN`] of them, and how many there are.
    Ambiguous(Vec<String>, usize),
}

/// How many of the declarations an ambiguous name answers to are named back.
pub const AMBIGUOUS_SHOWN: usize = 10;

/// The qualified name a caller meant.
///
/// Spelled any way a person writes a member: the qualified name itself
/// (`src/rank.rs::Catalog::rank`), the short name (`rank`), or the name with
/// the scopes around it — `Catalog::rank`, `Catalog.rank`, `pkg.Catalog.rank` —
/// matched against the end of the qualified name, segment by segment. One
/// declaration is the answer. Several are a refusal that names them: two
/// declarations called `run` are two different questions, and choosing one
/// would be a guess.
pub fn resolve_name(index: &SnapshotIndex, name: &str) -> Result<String, NameError> {
    let name = name.trim();
    if let Some(found) = index.entity(name) {
        return Ok(found.qualified_name.clone());
    }
    let scoped = |spelled: &str| format!("::{spelled}");
    let dotted = (!name.contains("::")).then(|| scoped(&name.replace('.', "::")));
    let written = scoped(name);
    let mut found: Vec<&str> = index
        .entities
        .iter()
        .filter(|e| {
            e.name == name
                || e.qualified_name.ends_with(&written)
                || dotted
                    .as_deref()
                    .is_some_and(|d| e.qualified_name.ends_with(d))
        })
        .map(|e| e.qualified_name.as_str())
        .collect();
    found.dedup();
    match found.len() {
        0 => Err(NameError::NotFound),
        1 => Ok(found[0].to_string()),
        total => Err(NameError::Ambiguous(
            found
                .iter()
                .take(AMBIGUOUS_SHOWN)
                .map(|qn| qn.to_string())
                .collect(),
            total,
        )),
    }
}

/// One declaration a search found, and where its words were found.
#[derive(Debug, Clone, Serialize)]
pub struct Found {
    /// The declaration.
    #[serde(flatten)]
    pub entity: IndexedEntity,
    /// `name` when every word is in the declaration's own name; `path` when
    /// some are only in the scopes or the file around it.
    pub matched_in: &'static str,
}

/// Every declaration whose name holds every word asked — the step after a
/// person or an agent has turned a question into the words a name would use.
///
/// NOT A RANKING. A word matches when it occurs in the name, ignoring case,
/// `_` and `-`: `load go mod` finds `load_go_mod`, `rank catalog` finds
/// `PrizeRankCatalog`. The answer is every match, in two stated groups — the
/// words all in the declaration's own name first, then the ones that need its
/// scopes or file path — and, inside each, by qualified name. Nothing is
/// scored, so nothing is left out for scoring low; a list too long for
/// `max_items` is cut, and the cut is declared.
pub fn search(index: &SnapshotIndex, words: &[String], spec: &QuerySpec) -> Answer<Vec<Found>> {
    let fold = |text: &str| -> String {
        text.chars()
            .filter(|c| *c != '_' && *c != '-')
            .flat_map(char::to_lowercase)
            .collect()
    };
    let words: Vec<String> = words
        .iter()
        .flat_map(|w| w.split_whitespace())
        .map(fold)
        .filter(|w| !w.is_empty())
        .collect();
    let holds_all =
        |text: &str| !words.is_empty() && words.iter().all(|w| text.contains(w.as_str()));
    let mut in_name: Vec<Found> = Vec::new();
    let mut in_path: Vec<Found> = Vec::new();
    for e in &index.entities {
        if holds_all(&fold(&e.name)) {
            in_name.push(Found {
                entity: e.clone(),
                matched_in: "name",
            });
        } else if holds_all(&fold(&e.qualified_name)) {
            in_path.push(Found {
                entity: e.clone(),
                matched_in: "path",
            });
        }
    }
    let mut found = in_name;
    found.extend(in_path);
    let mut truncated = Vec::new();
    let found = page(found, "found", spec, &mut truncated);
    answer(index, found, None, &BTreeSet::new(), truncated)
}

/// One hop outwards from `frontier`, collecting what it reaches.
pub(crate) fn one_hop(
    edges: &Edges<'_>,
    frontier: &[String],
    direction: Direction,
    depth: usize,
    seen: &mut BTreeSet<String>,
    sites: &mut Vec<CallSite>,
) -> Vec<String> {
    let mut next = Vec::new();
    for current in frontier {
        for call in edges.from(current, direction) {
            let other = match direction {
                Direction::In => &call.caller,
                Direction::Out => &call.callee,
            };
            if !seen.insert(other.clone()) {
                continue;
            }
            next.push(other.clone());
            sites.push(CallSite {
                entity: other.clone(),
                file_path: call.file_path.clone(),
                line_number: call.line_number,
                resolution: call.resolution,
                depth,
            });
        }
    }
    next
}

/// Who calls this, or what this calls, to a chosen depth.
pub fn traverse(
    index: &SnapshotIndex,
    name: &str,
    direction: Direction,
    spec: &QuerySpec,
) -> Option<Answer<Vec<CallSite>>> {
    let start = start_of(index, name)?;
    let edges = Edges::of(index);
    let mut seen: BTreeSet<String> = [start.clone()].into_iter().collect();
    let mut frontier = vec![start];
    let mut sites: Vec<CallSite> = Vec::new();
    let mut expanded = BTreeSet::new();

    for depth in 1..=spec.depth.max(1) {
        expanded.extend(frontier.iter().cloned());
        frontier = one_hop(&edges, &frontier, direction, depth, &mut seen, &mut sites);
        if frontier.is_empty() {
            break;
        }
    }

    let mut truncated = Vec::new();
    let field = match direction {
        Direction::In => "callers",
        Direction::Out => "callees",
    };
    let sites = page(sites, field, spec, &mut truncated);
    Some(answer(index, sites, Some(direction), &expanded, truncated))
}

/// What a file declares, without the bodies.
pub fn file_api(index: &SnapshotIndex, path: &str, spec: &QuerySpec) -> Answer<FileApi> {
    let mut declarations: Vec<IndexedEntity> = index
        .entities
        .iter()
        .filter(|e| e.file_path == path)
        .cloned()
        .collect();
    declarations.sort_by_key(|e| e.line_number);
    let reached: BTreeSet<String> = declarations
        .iter()
        .map(|e| e.qualified_name.clone())
        .collect();

    let mut truncated = Vec::new();
    let declarations = page(declarations, "declarations", spec, &mut truncated);
    answer(
        index,
        FileApi {
            file_path: path.to_string(),
            declarations,
        },
        None,
        &reached,
        truncated,
    )
}

/// One file a snapshot read, and how many declarations it holds.
#[derive(Debug, Clone, Serialize)]
pub struct FileEntry {
    /// The file, as the report spells it.
    pub file_path: String,
    /// How many declarations it holds; none for a file read for its imports
    /// or its configuration alone.
    pub declarations: usize,
}

/// Every file the snapshot read whose path starts with `under`, in path
/// order, with how many declarations each holds: what to walk, file by file,
/// in a tree too large to ask for whole.
pub fn files(index: &SnapshotIndex, under: &str, spec: &QuerySpec) -> Answer<Vec<FileEntry>> {
    let mut counts: BTreeMap<&str, usize> = index
        .file_hashes
        .keys()
        .map(|path| (path.as_str(), 0))
        .collect();
    for entity in &index.entities {
        *counts.entry(entity.file_path.as_str()).or_default() += 1;
    }
    let listed: Vec<FileEntry> = counts
        .into_iter()
        .filter(|(path, _)| path.starts_with(under))
        .map(|(path, declarations)| FileEntry {
            file_path: path.to_string(),
            declarations,
        })
        .collect();
    let mut truncated = Vec::new();
    let listed = page(listed, "files", spec, &mut truncated);
    answer(index, listed, None, &BTreeSet::new(), truncated)
}

/// The two questions asked of a path, as JSON: every file under it when
/// `listing`, else what the file declares.
pub fn by_path(
    index: &SnapshotIndex,
    listing: bool,
    path: &str,
    spec: &QuerySpec,
) -> serde_json::Result<serde_json::Value> {
    if listing {
        serde_json::to_value(files(index, path, spec))
    } else {
        serde_json::to_value(file_api(index, path, spec))
    }
}

/// What the tree adds up to, and what sits at its centre.
pub fn summary(index: &SnapshotIndex, top: usize) -> Answer<Summary> {
    let edges = Edges::of(index);
    let mut hubs: Vec<Hub> = edges
        .inbound
        .iter()
        .map(|(entity, calls)| Hub {
            entity: (*entity).to_string(),
            callers: calls.len(),
        })
        .collect();
    hubs.sort_by(|a, b| b.callers.cmp(&a.callers).then(a.entity.cmp(&b.entity)));
    hubs.truncate(top);

    let summary = Summary {
        totals: index.totals.clone(),
        hubs,
        hotspots: index.hotspots.iter().take(top).cloned().collect(),
        extracted_at: index.extracted_at.clone(),
        engine: index.engine.clone(),
    };
    // A summary is about the whole tree, so no name bounds it: the only limit
    // worth stating is whether the analysis behind it was whole.
    let mut wrapped = answer(index, summary, None, &BTreeSet::new(), Vec::new());
    wrapped.limits.complete = index.complete;
    wrapped
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> std::path::PathBuf {
        static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "muundo-index-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a scratch dir");
        dir
    }

    /// A tree where `helper` is called from two places and calls one.
    fn indexed(dir: &std::path::Path) -> SnapshotIndex {
        std::fs::write(
            dir.join("m.py"),
            "def leaf():\n    return 0\n\n\n\
             def helper():\n    return leaf()\n\n\n\
             def one():\n    return helper()\n\n\n\
             def two():\n    return helper()\n",
        )
        .unwrap();
        let report = crate::analyze(&crate::AnalyzeOptions {
            root: dir.to_path_buf(),
            ..crate::AnalyzeOptions::default()
        })
        .expect("analysis succeeds");
        SnapshotIndex::build(&report)
    }

    /// The first question: what is this, and where.
    #[test]
    fn one_entity_comes_back_with_its_declaration_and_its_metrics() {
        let dir = scratch("entity");
        let index = indexed(&dir);
        let found = entity(&index, "helper").expect("an answer");
        assert_eq!(found.result.qualified_name, "m.py::helper");
        assert_eq!(found.result.file_path, "m.py");
        assert!(found.result.metrics.is_some(), "metrics travel with it");
        assert_eq!(found.of, index.snapshot_id, "and the snapshot that said so");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The second question, and the one the product is about.
    #[test]
    fn callers_and_callees_walk_opposite_ways() {
        let dir = scratch("traverse");
        let index = indexed(&dir);

        let callers =
            traverse(&index, "helper", Direction::In, &QuerySpec::default()).expect("an answer");
        let names: BTreeSet<&str> = callers.result.iter().map(|c| c.entity.as_str()).collect();
        assert_eq!(
            names,
            ["m.py::one", "m.py::two"].into_iter().collect(),
            "{:?}",
            callers.result,
        );
        assert!(callers.result.iter().all(|c| c.depth == 1));

        let callees =
            traverse(&index, "helper", Direction::Out, &QuerySpec::default()).expect("an answer");
        assert_eq!(
            callees
                .result
                .iter()
                .map(|c| c.entity.as_str())
                .collect::<Vec<_>>(),
            vec!["m.py::leaf"],
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Depth is hops, and it stops where the graph does.
    #[test]
    fn depth_two_reaches_the_callers_of_the_callers() {
        let dir = scratch("depth");
        let index = indexed(&dir);
        let spec = QuerySpec {
            depth: 2,
            max_items: None,
            offset: 0,
        };
        let callers = traverse(&index, "leaf", Direction::In, &spec).expect("an answer");
        let by_depth: Vec<(usize, &str)> = callers
            .result
            .iter()
            .map(|c| (c.depth, c.entity.as_str()))
            .collect();
        assert!(by_depth.contains(&(1, "m.py::helper")), "{by_depth:?}");
        assert!(by_depth.contains(&(2, "m.py::one")), "{by_depth:?}");
        assert!(by_depth.contains(&(2, "m.py::two")), "{by_depth:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// AN ANSWER SAYS WHERE IT STOPS. A call nobody could place, spelled like
    /// the thing asked about, is a caller that might be missing from the list.
    #[test]
    fn an_unplaced_call_makes_the_answer_a_lower_bound() {
        let dir = scratch("bound");
        std::fs::write(dir.join("m.py"), "def helper():\n    return 1\n").unwrap();
        std::fs::write(dir.join("n.py"), "def helper():\n    return 9\n").unwrap();
        std::fs::write(
            dir.join("caller.py"),
            "def run(obj):\n    return obj.helper()\n",
        )
        .unwrap();
        let report = crate::analyze(&crate::AnalyzeOptions {
            root: dir.to_path_buf(),
            ..crate::AnalyzeOptions::default()
        })
        .expect("analysis succeeds");
        let index = SnapshotIndex::build(&report);

        let callers = traverse(&index, "m.py::helper", Direction::In, &QuerySpec::default())
            .expect("an answer");
        assert!(
            callers.limits.unresolved_candidates > 0,
            "the ambiguous call is the hole: {:?}",
            callers.limits,
        );
        assert!(!callers.limits.complete, "so the list is a lower bound");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A file's API is its declarations, in the order they are written.
    #[test]
    fn a_file_answers_with_what_it_declares() {
        let dir = scratch("file");
        let index = indexed(&dir);
        let api = file_api(&index, "m.py", &QuerySpec::default());
        assert_eq!(
            api.result
                .declarations
                .iter()
                .map(|d| d.name.as_str())
                .collect::<Vec<_>>(),
            vec!["leaf", "helper", "one", "two"],
            "in source order, not alphabetical",
        );
        assert!(
            api.result.declarations.iter().all(|d| d.line_number > 0),
            "with locations",
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A cut is declared, here as everywhere.
    #[test]
    fn a_cut_answer_says_what_it_kept() {
        let dir = scratch("cut");
        let index = indexed(&dir);
        let spec = QuerySpec {
            depth: 1,
            max_items: Some(1),
            offset: 0,
        };
        let callers = traverse(&index, "helper", Direction::In, &spec).expect("an answer");
        assert_eq!(callers.result.len(), 1);
        assert_eq!(
            callers.limits.truncated,
            vec![Truncation {
                field: "callers".to_string(),
                kept: 1,
                total: 2,
                offset: 0,
                next_offset: Some(1),
            }],
        );
        assert!(!callers.limits.complete, "a cut answer is not a whole one");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A cut list is read whole, page by page: each cut says where the next
    /// page starts, the last says nothing more, and the pages together are
    /// the uncut list.
    #[test]
    fn the_pages_of_a_cut_list_add_up_to_the_list() {
        let dir = scratch("pages");
        let index = indexed(&dir);
        let whole =
            traverse(&index, "helper", Direction::In, &QuerySpec::default()).expect("an answer");
        let mut read = Vec::new();
        let mut offset = 0;
        loop {
            let spec = QuerySpec {
                depth: 1,
                max_items: Some(1),
                offset,
            };
            let page = traverse(&index, "helper", Direction::In, &spec).expect("an answer");
            read.extend(page.result.iter().map(|site| site.entity.clone()));
            match page.limits.truncated[0].next_offset {
                Some(next) => offset = next,
                None => break,
            }
        }
        let expected: Vec<String> = whole.result.iter().map(|s| s.entity.clone()).collect();
        assert_eq!(read, expected);
        let past = QuerySpec {
            depth: 1,
            max_items: None,
            offset: 5,
        };
        let empty = traverse(&index, "helper", Direction::In, &past).expect("an answer");
        assert!(empty.result.is_empty() && !empty.limits.complete);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The view from above: what the tree adds up to and what sits at its
    /// centre.
    #[test]
    fn a_summary_counts_the_tree_and_names_its_hubs() {
        let dir = scratch("summary");
        let index = indexed(&dir);
        let view = summary(&index, 5);
        assert_eq!(view.result.totals.entities, 4);
        assert_eq!(view.result.totals.files, 1);
        assert_eq!(
            view.result.hubs.first().map(|h| h.entity.as_str()),
            Some("m.py::helper"),
            "the most-called entity leads: {:?}",
            view.result.hubs,
        );
        assert_eq!(view.result.hubs[0].callers, 2);
        // The classification is carried through, so a reader sees how much of
        // the graph the numbers rest on.
        assert!(view
            .result
            .totals
            .calls_by_resolution
            .contains_key("in_tree"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// AN INDEX IS SMALLER THAN THE REPORT. That is the whole trick: a
    /// question reads this instead of the document.
    ///
    /// The ratio depends on the code — bodies are what an index drops, so a
    /// tree of one-line functions barely shrinks and a real one shrinks a
    /// lot (measured on muundo's own `core/`: 2.0 MB against 11.1 MB). What
    /// is asserted here is the invariant, not the ratio.
    #[test]
    fn an_index_is_smaller_than_the_report() {
        let dir = scratch("size");
        let report = {
            let body = (0..40)
                .map(|n| {
                    format!(
                        "def f{n}(a, b):\n    total = a + b\n    for i in range(a):\n        \
                         total = total + i\n    return str(total) + repr(b)\n\n\n"
                    )
                })
                .collect::<String>();
            std::fs::write(dir.join("m.py"), body).unwrap();
            crate::analyze(&crate::AnalyzeOptions {
                root: dir.to_path_buf(),
                ..crate::AnalyzeOptions::default()
            })
            .expect("analysis succeeds")
        };
        let index = SnapshotIndex::build(&report);
        let report_bytes = serde_json::to_vec(&report).expect("report").len();
        let index_bytes = serde_json::to_vec(&index).expect("index").len();
        assert!(
            index_bytes < report_bytes,
            "an index of {index_bytes} against a report of {report_bytes} is not worth building",
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
