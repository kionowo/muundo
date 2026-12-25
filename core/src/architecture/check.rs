//! The verdict: what the code does, against what was declared.
//!
//! # Only what the report proves
//!
//! An edge between two elements is one of five facts the report already
//! carries: a call placed `in_tree`, an import resolved to a file of the tree,
//! a table a file names, a route a file names that another element declares
//! it serves, an import that leaves through an external system's module. Each
//! finding carries its file, its line where the report has one, and how the
//! call was placed.
//!
//! # And what it cannot exclude
//!
//! A check that reads only placed edges and answers "nothing crosses" says
//! something it does not know: a call muundo left `undetermined` may be the
//! one that crosses. So a rule has three verdicts, not two. `violated`: a
//! proven edge crosses it. `held`: none does, and nothing unread could.
//! `not_excluded`: none does, but something could — an unplaced call naming a
//! function the other side declares, a file that was never read, a family of
//! facts the report was made without. Each of those is named in the rule's
//! `reasons`.
//!
//! # Only where it could reach
//!
//! A gap keeps open only the rules it could bear on. A file read in part, or
//! not at all, is a gap in its own element: it may hide a dependency leaving
//! that element, or a declaration another element calls into. A Python API
//! cannot call into a TypeScript test the parser had to recover, so that test
//! leaves "the API never calls the site" alone. For the same reason an
//! unplaced call is a possible edge only to a function written in a language
//! it can call — see `Family`.
//!
//! # A required relationship reads the same facts the other way
//!
//! "Billing goes through the ledger" is `held` when a proven edge makes it,
//! `violated` when none does AND nothing could hide one — the evidence a
//! forbidding rule on the same pair would need to hold — and `not_excluded`
//! otherwise, with the same `reasons`.

use super::{Declaration, End, Kind, Level, Problem, Relation, Unruled};
use crate::models::{
    AnalysisReport, BoundaryKind, CallEdge, CallResolution, Dependency, DependencyResolution,
    DependencyType, Entity, EntityKind, Placement,
};
use crate::parser::Language;
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// How many pieces of evidence a rule lists unless asked otherwise. The
/// total is always given.
pub const KEPT: usize = 20;

/// A rule's verdict, and the whole check's: the worst of its rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// No proven edge crosses it, and nothing unread could.
    Held,
    /// No proven edge crosses it, and something unread could.
    NotExcluded,
    /// A proven edge crosses it.
    Violated,
}

/// What kind of fact an edge is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EdgeKind {
    /// A call.
    Call,
    /// An import of a file of the tree.
    Import,
    /// A table a database element holds.
    Table,
    /// A route an element serves.
    Route,
    /// An import through an external system's module.
    External,
    /// A class that extends or implements a type of another element.
    Inheritance,
}

/// One edge between two elements, as the report proves it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Evidence {
    /// What kind of fact it is.
    pub kind: EdgeKind,
    /// The element it starts in.
    pub from: String,
    /// The element it arrives in.
    pub to: String,
    /// The file that wrote it.
    pub file: String,
    /// The line, where the report records one: a call's, or the line its
    /// import statement starts on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    /// What was named: the callee, the import, the table, the route.
    pub target: String,
    /// How the call was placed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub placed_by: Option<Placement>,
    /// For an edge that is only possible: what became of the call.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolution: Option<CallResolution>,
}

/// The verdict on one forbidding relationship.
#[derive(Debug, Clone, Serialize)]
pub struct RuleVerdict {
    /// Its name, as declared.
    pub id: String,
    /// Where the forbidden dependency starts, or `*`.
    pub from: String,
    /// Where it arrives, or `*`.
    pub to: String,
    /// Held, not excluded, or violated.
    pub verdict: Outcome,
    /// Why it is not `held` when no edge crosses it — stable codes.
    pub reasons: Vec<&'static str>,
    /// How many proven edges cross it.
    pub violations_total: usize,
    /// The first of them.
    pub violations: Vec<Evidence>,
    /// How many unplaced calls may cross it.
    pub possible_total: usize,
    /// The first of them.
    pub possible: Vec<Evidence>,
}

/// The verdict on one required relationship: held when an edge proves it.
#[derive(Debug, Clone, Serialize)]
pub struct RequirementVerdict {
    /// Its name, as declared.
    pub id: String,
    /// Where the required dependency starts, or `*`.
    pub from: String,
    /// Where it arrives, or `*`.
    pub to: String,
    /// Held when a proven edge makes it; violated when none does and nothing
    /// unread could; not excluded otherwise.
    pub verdict: Outcome,
    /// Why it is not `violated` when no edge makes it — the same codes as a
    /// forbidding rule's.
    pub reasons: Vec<&'static str>,
    /// How many proven edges make it.
    pub edges_total: usize,
    /// The first of them.
    pub edges: Vec<Evidence>,
    /// How many unplaced calls may make it.
    pub possible_total: usize,
    /// The first of them.
    pub possible: Vec<Evidence>,
}

/// Every pair of elements a proven edge goes between: the architecture the
/// code has, beside the one declared.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Crossing {
    /// Where the edges start.
    pub from: String,
    /// Where they arrive.
    pub to: String,
    /// How many.
    pub edges: usize,
    /// How many of each kind.
    pub kinds: BTreeMap<EdgeKind, usize>,
    /// The relationship that decides them, when one does.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rule: Option<String>,
    /// Whether they are allowed: by the relationship that decides them, else
    /// by `unruled`.
    pub allowed: bool,
}

/// Proven edges between two elements no relationship names.
#[derive(Debug, Clone, Serialize)]
pub struct UnruledPair {
    /// Where they start.
    pub from: String,
    /// Where they arrive.
    pub to: String,
    /// How many.
    pub edges: usize,
    /// The first one.
    pub example: Evidence,
}

/// Something about the declaration a reader should look at, which does not
/// stop the check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Warning {
    /// A stable code.
    pub code: &'static str,
    /// The element it is about.
    pub element: String,
    /// What it is, for a person.
    pub message: String,
}

/// What was checked: the declaration.
#[derive(Debug, Clone, Serialize)]
pub struct DeclarationSummary {
    /// The language it was written in.
    pub format: super::Format,
    /// `blake3:` of its bytes.
    pub digest: String,
    /// How many elements it declares.
    pub elements: usize,
    /// How many relationships.
    pub relations: usize,
    /// What a dependency no relationship names amounts to.
    pub unruled: Unruled,
}

/// What was checked: the report.
#[derive(Debug, Clone, Serialize)]
pub struct ReportSummary {
    /// The snapshot the verdict is about.
    pub snapshot_id: Option<String>,
    /// Whether every file was read and no stage stopped early.
    pub complete: bool,
    /// How many files the report read.
    pub files: usize,
}

/// The whole check.
#[derive(Debug, Clone, Serialize)]
pub struct Verdict {
    /// The worst verdict of any rule.
    pub verdict: Outcome,
    /// What was declared.
    pub declaration: DeclarationSummary,
    /// What it was checked against.
    pub report: ReportSummary,
    /// One verdict per forbidding relationship — and, under
    /// `unruled = "forbid"`, one for every dependency no relationship names.
    pub rules: Vec<RuleVerdict>,
    /// One verdict per required relationship.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub requirements: Vec<RequirementVerdict>,
    /// Every pair of elements proven edges go between, decided or not.
    pub crossings: Vec<Crossing>,
    /// Proven dependencies between elements no relationship names.
    pub unruled: Vec<UnruledPair>,
    /// How many files of the report no element owns.
    pub unassigned_files: usize,
    /// The first of them.
    pub unassigned_examples: Vec<String>,
    /// What to look at in the declaration.
    pub warnings: Vec<Warning>,
}

/// The name the synthetic rule takes under `unruled = "forbid"`.
const UNRULED_RULE: &str = "unruled";

/// Check a report against a declaration, listing [`KEPT`] pieces of
/// evidence per rule. Refused only when the declaration gives one file two
/// owners neither of which holds the other.
pub fn check(report: &AnalysisReport, declaration: &Declaration) -> Result<Verdict, Vec<Problem>> {
    check_listing(report, declaration, KEPT)
}

/// The same, listing up to `max_items` pieces of evidence per rule — every
/// one, for a measurement that has to compare them all.
pub fn check_listing(
    report: &AnalysisReport,
    declaration: &Declaration,
    max_items: usize,
) -> Result<Verdict, Vec<Problem>> {
    observe(report, declaration, max_items).map(|(verdict, _)| verdict)
}

/// The verdict, and every proven edge between two elements it was read from.
pub(super) fn observe(
    report: &AnalysisReport,
    declaration: &Declaration,
    max_items: usize,
) -> Result<(Verdict, Vec<Evidence>), Vec<Problem>> {
    let model = Model::new(declaration);
    let files: BTreeSet<&str> = report
        .file_hashes
        .keys()
        .map(String::as_str)
        .chain(report.skipped_files.iter().map(|s| s.path.as_str()))
        .collect();
    let owners = model.owners(&files)?;
    let mut edges = proven_edges(report, &model, &owners);
    let mut possible = possible_edges(report, &model, &owners);
    inheritance_edges(report, &model, &owners, &mut edges, &mut possible);
    let context = Context::new(report, &model, &owners, max_items);
    let mut rules: Vec<RuleVerdict> = declaration
        .relations
        .iter()
        .enumerate()
        .filter(|(_, r)| !r.allowed)
        .map(|(at, _)| context.rule(Some(at), &edges, &possible))
        .collect();
    if declaration.unruled == Unruled::Forbid {
        rules.push(context.rule(None, &edges, &possible));
    }
    let requirements: Vec<RequirementVerdict> = declaration
        .relations
        .iter()
        .filter(|r| r.required)
        .map(|r| context.requirement(r, &edges, &possible))
        .collect();
    let unassigned: Vec<String> = files
        .iter()
        .filter(|f| !owners.contains_key(**f))
        .map(|f| f.to_string())
        .collect();
    let mut warnings = model.warnings(&owners);
    if rules.is_empty() && requirements.is_empty() {
        warnings.push(Warning {
            code: "no_rules",
            element: "*".to_string(),
            message: "nothing is forbidden or required, so nothing can be violated".to_string(),
        });
    }
    let verdict = Verdict {
        verdict: rules
            .iter()
            .map(|r| r.verdict)
            .chain(requirements.iter().map(|r| r.verdict))
            .max()
            .unwrap_or(Outcome::Held),
        declaration: DeclarationSummary {
            format: declaration.format,
            digest: declaration.digest.clone(),
            elements: declaration.elements.len(),
            relations: declaration.relations.len(),
            unruled: declaration.unruled,
        },
        report: ReportSummary {
            snapshot_id: report.snapshot_id.clone(),
            complete: report.is_complete(),
            files: report.file_hashes.len(),
        },
        rules,
        requirements,
        crossings: crossings(&model, &edges),
        unruled: unruled_pairs(&model, &edges),
        unassigned_files: unassigned.len(),
        unassigned_examples: unassigned.into_iter().take(max_items).collect(),
        warnings,
    };
    Ok((verdict, edges.into_iter().map(|e| e.evidence).collect()))
}

/// An edge between two elements, by index, with its evidence.
#[derive(Debug, Clone)]
struct Edge {
    from: usize,
    to: usize,
    evidence: Evidence,
}

/// The declaration with what every query needs precomputed.
struct Model<'a> {
    declaration: &'a Declaration,
    /// Each element and every element above it, itself first.
    ancestors: Vec<Vec<usize>>,
    /// The files each element's `paths` match.
    paths: Vec<Option<GlobSet>>,
    /// The length of each of those patterns' literal head — `acme/saas/`
    /// in `acme/saas/**` — in the order the set holds them.
    heads: Vec<Vec<usize>>,
    tables: Vec<Option<GlobSet>>,
    serves: Vec<Option<GlobSet>>,
}

/// A glob set over a list of patterns; `None` when the list is empty. The
/// patterns were checked when the declaration was read.
fn glob_set(patterns: &[String]) -> Option<GlobSet> {
    if patterns.is_empty() {
        return None;
    }
    let mut builder = GlobSetBuilder::new();
    for pattern in patterns {
        if let Ok(glob) = GlobBuilder::new(pattern).literal_separator(true).build() {
            builder.add(glob);
        }
    }
    builder.build().ok()
}

impl<'a> Model<'a> {
    /// Precompute ancestry and globs. A declaration whose parents form a
    /// cycle was refused when it was read.
    fn new(declaration: &'a Declaration) -> Self {
        let elements = &declaration.elements;
        let ancestors = (0..elements.len())
            .map(|i| {
                let (mut chain, mut at) = (vec![i], i);
                while let Some(parent) = elements[at].parent {
                    chain.push(parent);
                    at = parent;
                }
                chain
            })
            .collect();
        Self {
            declaration,
            ancestors,
            paths: elements.iter().map(|e| glob_set(&e.paths)).collect(),
            heads: elements
                .iter()
                .map(|e| e.paths.iter().map(|p| literal_head(p)).collect())
                .collect(),
            tables: elements.iter().map(|e| glob_set(&e.tables)).collect(),
            // A ROUTE IS COMPARED WITHOUT ITS LEADING SLASH. The report
            // records `api/orders` for `requests.get("/api/orders")`, and a
            // declaration writes `/api/**`: compared as written, no route
            // ever matched, and every route edge was silently missing.
            serves: elements
                .iter()
                .map(|e| {
                    let bare: Vec<String> =
                        e.serves.iter().map(|p| route_path(p).to_string()).collect();
                    glob_set(&bare)
                })
                .collect(),
        }
    }

    /// The name of an element.
    fn id(&self, element: usize) -> &str {
        &self.declaration.elements[element].id
    }

    /// The name of a relationship end.
    fn end_id(&self, end: End) -> String {
        match end {
            End::Any => "*".to_string(),
            End::Element(e) => self.id(e).to_string(),
        }
    }

    /// Whether `element` is `end` or inside it.
    fn within(&self, element: usize, end: End) -> bool {
        match end {
            End::Any => true,
            End::Element(e) => self.ancestors[element].contains(&e),
        }
    }

    /// Whether one of two elements holds the other: an edge between them is
    /// inside one element.
    fn related(&self, a: usize, b: usize) -> bool {
        self.ancestors[a].contains(&b) || self.ancestors[b].contains(&a)
    }

    /// How specific a relationship end is: deeper is more specific.
    fn depth(&self, end: End) -> usize {
        match end {
            End::Any => 0,
            End::Element(e) => self.ancestors[e].len(),
        }
    }

    /// The relationship that decides an edge: of those it falls under, the
    /// one with the most specific ends, a forbidding one winning a tie.
    fn decide(&self, from: usize, to: usize) -> Option<usize> {
        self.declaration
            .relations
            .iter()
            .enumerate()
            .filter(|(_, r)| self.within(from, r.from) && self.within(to, r.to))
            .max_by_key(|(_, r)| (self.depth(r.from), self.depth(r.to), !r.allowed))
            .map(|(at, _)| at)
    }

    /// The element that owns each file. Of the elements whose paths match
    /// it, the one whose matching pattern has the longest literal head wins
    /// — `acme/saas/**` over `acme/**`, as a CODEOWNERS file reads — and
    /// between two heads of one length, the deeper element. Two that still
    /// tie and neither holds the other is a declaration that says two
    /// things, and is refused.
    fn owners(&self, files: &BTreeSet<&str>) -> Result<HashMap<String, usize>, Vec<Problem>> {
        let mut owners = HashMap::new();
        let mut problems = Vec::new();
        for file in files {
            match self.claim(file) {
                Claim::Nobody => {}
                Claim::Owner(owner) => {
                    owners.insert(file.to_string(), owner);
                }
                Claim::Two(a, b) if problems.len() < KEPT => problems.push(Problem::whole(
                    "ambiguous_owner",
                    format!(
                        "`{file}` is in the paths of `{}` and of `{}`, as precisely, and neither holds the other",
                        self.id(a),
                        self.id(b)
                    ),
                )),
                Claim::Two(..) => {}
            }
        }
        if problems.is_empty() {
            Ok(owners)
        } else {
            Err(problems)
        }
    }

    /// Who claims one file, by the rule of [`Self::owners`].
    fn claim(&self, file: &str) -> Claim {
        let claims: Vec<(usize, (usize, usize))> = (0..self.paths.len())
            .filter_map(|e| {
                let set = self.paths[e].as_ref()?;
                let head = set
                    .matches(file)
                    .into_iter()
                    .filter_map(|i| self.heads[e].get(i).copied())
                    .max()?;
                Some((e, (head, self.ancestors[e].len())))
            })
            .collect();
        let Some(&(owner, key)) = claims.iter().max_by_key(|(_, key)| *key) else {
            return Claim::Nobody;
        };
        match claims
            .iter()
            .find(|(e, k)| *k == key && *e != owner && !self.related(*e, owner))
        {
            Some(&(other, _)) => Claim::Two(owner, other),
            None => Claim::Owner(owner),
        }
    }

    /// Elements that own no file, and files an element owns outside the
    /// paths of an element around it.
    fn warnings(&self, owners: &HashMap<String, usize>) -> Vec<Warning> {
        let mut warnings = Vec::new();
        let owning: BTreeSet<usize> = owners
            .values()
            .flat_map(|&o| self.ancestors[o].iter().copied())
            .collect();
        for (e, element) in self.declaration.elements.iter().enumerate() {
            if self.is_code(e) && !owning.contains(&e) {
                warnings.push(Warning {
                    code: "empty_element",
                    element: element.id.clone(),
                    message:
                        "no file of the report is in its paths, nor in those of anything inside it"
                            .to_string(),
                });
            }
        }
        let mut outside: BTreeMap<usize, (usize, &str)> = BTreeMap::new();
        for (file, &owner) in owners {
            for &above in &self.ancestors[owner][1..] {
                if self.paths[above]
                    .as_ref()
                    .is_some_and(|g| !g.is_match(file))
                {
                    outside.entry(owner).or_insert((above, file.as_str()));
                }
            }
        }
        warnings.extend(outside.into_iter().map(|(owner, (above, file))| Warning {
            code: "outside_parent",
            element: self.id(owner).to_string(),
            message: format!(
                "`{file}` is in its paths and not in those of `{}`, which holds it",
                self.id(above)
            ),
        }));
        warnings
    }

    /// Whether an element is code the report could hold.
    fn is_code(&self, e: usize) -> bool {
        let element = &self.declaration.elements[e];
        element.kind == Kind::Code
            && matches!(
                element.level,
                Level::System | Level::Container | Level::Component
            )
    }

    /// The elements whose patterns in `sets` (their tables, or the routes
    /// they serve) match `value`.
    fn holding(&self, sets: &[Option<GlobSet>], value: &str) -> Vec<usize> {
        (0..sets.len())
            .filter(|&e| sets[e].as_ref().is_some_and(|g| g.is_match(value)))
            .collect()
    }

    /// The external systems a module belongs to.
    fn externals_of(&self, module: &str) -> Vec<usize> {
        self.declaration
            .elements
            .iter()
            .enumerate()
            .filter(|(_, e)| e.modules.iter().any(|m| module_is(module, m)))
            .map(|(at, _)| at)
            .collect()
    }
}

/// Who claims a file.
enum Claim {
    /// No element's paths match it.
    Nobody,
    /// One element does, or is the most precise.
    Owner(usize),
    /// Two match it as precisely, and neither holds the other.
    Two(usize, usize),
}

/// The part of a pattern before its first wildcard: what it names exactly.
fn literal_head(pattern: &str) -> usize {
    pattern
        .find(['*', '?', '[', '{', '\\'])
        .unwrap_or(pattern.len())
}

/// Whether an import names `module` or something inside it: `stripe`,
/// `stripe.api`, `@scope/pkg/sub`, `serde::de`.
fn module_is(imported: &str, module: &str) -> bool {
    imported == module
        || imported
            .strip_prefix(module)
            .is_some_and(|rest| rest.starts_with(['.', '/', ':']))
}

/// The proven edges between elements.
fn proven_edges(
    report: &AnalysisReport,
    model: &Model<'_>,
    owners: &HashMap<String, usize>,
) -> Vec<Edge> {
    let mut edges = Vec::new();
    let file_of: HashMap<&str, &str> = report
        .entities
        .iter()
        .map(|e| (e.qualified_name.as_str(), e.file_path.as_str()))
        .collect();
    for call in &report.call_edges {
        // A call through a function the caller was HANDED depends on whoever
        // handed it: `on_pulse(…)` in a builder reaches the command line that
        // passed `on_pulse`, and the dependency in the source runs the other
        // way — which is what a layering rule asks for.
        if call.resolution != Some(CallResolution::InTree)
            || call.placed_by == Some(Placement::Argument)
        {
            continue;
        }
        let target = file_of.get(call.callee.as_str()).copied().or_else(|| {
            call.callee
                .split_once("::")
                .map(|(file, _)| file)
                .filter(|f| owners.contains_key(*f))
        });
        if let Some(to) = target.and_then(|f| owners.get(f)) {
            push_edge(&mut edges, model, owners, call_evidence(call), *to);
        }
    }
    dependency_edges(report, model, owners, &mut edges);
    contract_edges(report, model, owners, &mut edges);
    edges
}

/// The evidence of a call, its ends filled by [`push_edge`].
fn call_evidence(call: &CallEdge) -> Evidence {
    Evidence {
        kind: EdgeKind::Call,
        from: String::new(),
        to: String::new(),
        file: call.file_path.clone(),
        line: Some(call.line_number),
        target: call.callee.clone(),
        placed_by: call.placed_by,
        resolution: None,
    }
}

/// Record an edge from the owner of the evidence's file to `to`, unless one
/// of the two holds the other.
fn push_edge(
    edges: &mut Vec<Edge>,
    model: &Model<'_>,
    owners: &HashMap<String, usize>,
    mut evidence: Evidence,
    to: usize,
) {
    let Some(&from) = owners.get(&evidence.file) else {
        return;
    };
    if model.related(from, to) {
        return;
    }
    evidence.from = model.id(from).to_string();
    evidence.to = model.id(to).to_string();
    edges.push(Edge { from, to, evidence });
}

/// Imports: of a file of the tree, or through an external system's module.
fn dependency_edges(
    report: &AnalysisReport,
    model: &Model<'_>,
    owners: &HashMap<String, usize>,
    edges: &mut Vec<Edge>,
) {
    for dep in &report.dependencies {
        let evidence = |kind| Evidence {
            kind,
            from: String::new(),
            to: String::new(),
            file: dep.source.clone(),
            line: dep.line,
            target: dep.target.clone(),
            placed_by: None,
            resolution: None,
        };
        match dep.resolution {
            Some(DependencyResolution::InTree) => {
                let to = dep.resolved_target.as_ref().and_then(|t| owners.get(t));
                if let Some(&to) = to {
                    push_edge(edges, model, owners, evidence(EdgeKind::Import), to);
                }
            }
            Some(DependencyResolution::Outside) => {
                for to in model.externals_of(&dep.target) {
                    push_edge(edges, model, owners, evidence(EdgeKind::External), to);
                }
            }
            _ => {}
        }
    }
}

/// Tables and routes a file names.
fn contract_edges(
    report: &AnalysisReport,
    model: &Model<'_>,
    owners: &HashMap<String, usize>,
    edges: &mut Vec<Edge>,
) {
    for contract in &report.boundary_contracts {
        let (kind, targets) = match contract.kind {
            BoundaryKind::DatabaseTable => (
                EdgeKind::Table,
                model.holding(&model.tables, &contract.value),
            ),
            BoundaryKind::HttpRoute => (
                EdgeKind::Route,
                model.holding(&model.serves, route_path(&contract.value)),
            ),
        };
        for to in targets {
            let evidence = Evidence {
                kind,
                from: String::new(),
                to: String::new(),
                file: contract.file_path.clone(),
                line: Some(contract.line_number),
                target: match &contract.method {
                    Some(method) => format!("{method} {}", contract.value),
                    None => contract.value.clone(),
                },
                placed_by: None,
                resolution: None,
            };
            push_edge(edges, model, owners, evidence, to);
        }
    }
}

/// A route as compared: without the slash it may start with.
fn route_path(route: &str) -> &str {
    route.trim_start_matches('/')
}

/// `class LegacyStore extends BookStore`: an edge to the element that
/// declares `BookStore`, when the report proves which one — an import of the
/// file resolved to its file or to its package, or its full name written in
/// the class's own declaration. A type of that name the tree declares with no
/// such proof is a possible edge.
fn inheritance_edges(
    report: &AnalysisReport,
    model: &Model<'_>,
    owners: &HashMap<String, usize>,
    edges: &mut Vec<Edge>,
    possible: &mut Vec<Edge>,
) {
    let mut types: HashMap<&str, Vec<&Entity>> = HashMap::new();
    for entity in report.entities.iter().filter(|e| a_type(&e.entity_type)) {
        types.entry(entity.name.as_str()).or_default().push(entity);
    }
    let declarations: HashMap<&str, &Entity> = report
        .entities
        .iter()
        .map(|e| (e.qualified_name.as_str(), e))
        .collect();
    let imports = in_tree_imports(report);
    for dep in report.dependencies.iter().filter(|d| {
        matches!(
            d.dep_type,
            DependencyType::Extends | DependencyType::Implements
        )
    }) {
        let file = dep.source.split("::").next().unwrap_or(&dep.source);
        let name = base_name(&dep.target);
        let subclass = declarations.get(dep.source.as_str()).copied();
        for base in types.get(name).into_iter().flatten() {
            let Some(&to) = owners.get(&base.file_path) else {
                continue;
            };
            if !can_call(family_of(file), family_of(&base.file_path)) {
                continue;
            }
            let proven = imports
                .get(file)
                .is_some_and(|found| found.iter().any(|f| reaches(f, &base.file_path)))
                || subclass.is_some_and(|s| writes_the_full_name(s, base));
            let evidence = Evidence {
                kind: EdgeKind::Inheritance,
                from: String::new(),
                to: String::new(),
                file: file.to_string(),
                line: subclass.map(|s| s.line_number),
                target: dep.target.clone(),
                placed_by: None,
                resolution: None,
            };
            let into = if proven { &mut *edges } else { &mut *possible };
            push_edge(into, model, owners, evidence, to);
        }
    }
}

/// Whether an entity is a type a class can extend or implement.
fn a_type(kind: &EntityKind) -> bool {
    matches!(
        kind,
        EntityKind::Class
            | EntityKind::Interface
            | EntityKind::Struct
            | EntityKind::Trait
            | EntityKind::Enum
    )
}

/// The simple name of a base as written: `BookStore` of
/// `com.lib.BookStore`, `mod.Base`, `Base<T>`.
fn base_name(written: &str) -> &str {
    let head = written.split('<').next().unwrap_or(written);
    head.rsplit(['.', ':']).next().unwrap_or(head).trim()
}

/// Each file's imports resolved to a file of the tree, with what they wrote.
fn in_tree_imports(report: &AnalysisReport) -> HashMap<&str, Vec<&Dependency>> {
    let mut found: HashMap<&str, Vec<&Dependency>> = HashMap::new();
    for dep in &report.dependencies {
        if dep.dep_type == DependencyType::Imports
            && dep.resolution == Some(DependencyResolution::InTree)
            && dep.resolved_target.is_some()
        {
            found.entry(dep.source.as_str()).or_default().push(dep);
        }
    }
    found
}

/// Whether an import reaches `file`: resolved to it, or to the package it is
/// in — an import whose last segment is not the name of the file it was
/// resolved to named a directory (`import com.lib.store.*`).
fn reaches(import: &Dependency, file: &str) -> bool {
    let Some(resolved) = import.resolved_target.as_deref() else {
        return false;
    };
    if resolved == file {
        return true;
    }
    let stem = |path: &str| -> String {
        let name = path.rsplit('/').next().unwrap_or(path);
        name.split('.').next().unwrap_or(name).to_string()
    };
    let named = import
        .target
        .rsplit(['.', '/', ':'])
        .next()
        .unwrap_or(&import.target);
    let parent = |path: &str| path.rsplit_once('/').map(|(dir, _)| dir.to_string());
    named != stem(resolved) && parent(resolved).is_some() && parent(resolved) == parent(file)
}

/// Whether a class's own declaration writes the base's full name —
/// `extends com.lib.service.store.BookStore` — ending with the directories
/// the base's file sits in.
fn writes_the_full_name(subclass: &Entity, base: &Entity) -> bool {
    let Some(snippet) = subclass.source_snippet.as_deref() else {
        return false;
    };
    let dirs: Vec<&str> = base
        .file_path
        .rsplit_once('/')
        .map(|(dir, _)| dir.split('/').collect())
        .unwrap_or_default();
    (1..=dirs.len()).any(|k| {
        let package = dirs[dirs.len() - k..].join(".");
        snippet.contains(&format!("{package}.{}", base.name))
    })
}

/// Calls muundo could not place that may reach another element: their name
/// is one an entity of that element declares.
fn possible_edges(
    report: &AnalysisReport,
    model: &Model<'_>,
    owners: &HashMap<String, usize>,
) -> Vec<Edge> {
    let mut declaring: HashMap<&str, BTreeSet<(usize, Option<Family>)>> = HashMap::new();
    for entity in &report.entities {
        if let Some(&owner) = owners.get(&entity.file_path) {
            declaring
                .entry(entity.name.as_str())
                .or_default()
                .insert((owner, family_of(&entity.file_path)));
        }
    }
    let mut edges = Vec::new();
    for call in &report.call_edges {
        if matches!(
            call.resolution,
            Some(CallResolution::InTree) | Some(CallResolution::Outside)
        ) {
            continue;
        }
        let name = call
            .callee
            .rsplit(['.', ':'])
            .next()
            .unwrap_or(&call.callee);
        let caller = family_of(&call.file_path);
        for &(to, _) in declaring
            .get(name)
            .into_iter()
            .flatten()
            .filter(|(_, callee)| can_call(caller, *callee))
        {
            let mut evidence = call_evidence(call);
            evidence.resolution = call.resolution;
            push_edge(&mut edges, model, owners, evidence, to);
        }
    }
    edges
}

/// What every rule's reasons read off the report and the declaration.
struct Context<'m> {
    model: &'m Model<'m>,
    /// Files the report never read, by owner and language.
    unread: Vec<Gap>,
    /// Files the parser had to recover, by owner and language.
    recovered: Vec<Gap>,
    /// Whether a stage that spans the analysis stopped early.
    partial: bool,
    /// The languages of the files each element owns itself.
    families: Vec<BTreeSet<Option<Family>>>,
    calls_missing: bool,
    contracts_missing: bool,
    /// Elements, with everything above them, that own a file.
    owning: BTreeSet<usize>,
    /// How many pieces of evidence a rule lists.
    kept: usize,
}

impl<'m> Context<'m> {
    /// Read the report's gaps once.
    fn new(
        report: &AnalysisReport,
        model: &'m Model<'m>,
        owners: &HashMap<String, usize>,
        kept: usize,
    ) -> Self {
        let configuration = report.configuration();
        let gap = |file: &str| {
            owners.get(file).map(|&owner| Gap {
                owner,
                family: family_of(file),
            })
        };
        let mut families = vec![BTreeSet::new(); model.declaration.elements.len()];
        for (file, &owner) in owners {
            families[owner].insert(family_of(file));
        }
        Self {
            model,
            kept,
            unread: report
                .skipped_files
                .iter()
                .filter_map(|s| gap(&s.path))
                .collect(),
            recovered: report
                .partial_analysis
                .iter()
                .filter_map(|n| n.file.as_deref())
                .filter_map(gap)
                .collect(),
            partial: report
                .partial_analysis
                .iter()
                .any(|n| n.file.is_none() && !INERT_STAGES.contains(&n.stage.as_str())),
            families,
            calls_missing: configuration.is_some_and(|c| !c.include_call_graph),
            contracts_missing: !configuration.is_some_and(|c| c.boundary_contracts),
            owning: owners
                .values()
                .flat_map(|&o| model.ancestors[o].iter().copied())
                .collect(),
        }
    }

    /// The verdict on one forbidding relationship, or on the unruled
    /// dependencies (`None`).
    fn rule(&self, relation: Option<usize>, edges: &[Edge], possible: &[Edge]) -> RuleVerdict {
        let decided = |e: &&Edge| self.model.decide(e.from, e.to) == relation;
        let crossing: Vec<&Edge> = edges.iter().filter(decided).collect();
        let maybe: Vec<&Edge> = possible.iter().filter(decided).collect();
        let (id, from, to) = match relation {
            Some(at) => {
                let r = &self.model.declaration.relations[at];
                (r.id.clone(), r.from, r.to)
            }
            None => (UNRULED_RULE.to_string(), End::Any, End::Any),
        };
        let reasons = self.reasons(from, to, !maybe.is_empty());
        let verdict = if !crossing.is_empty() {
            Outcome::Violated
        } else if reasons.is_empty() {
            Outcome::Held
        } else {
            Outcome::NotExcluded
        };
        RuleVerdict {
            id,
            from: self.model.end_id(from),
            to: self.model.end_id(to),
            verdict,
            reasons,
            violations_total: crossing.len(),
            violations: crossing
                .iter()
                .take(self.kept)
                .map(|e| e.evidence.clone())
                .collect(),
            possible_total: maybe.len(),
            possible: maybe
                .iter()
                .take(self.kept)
                .map(|e| e.evidence.clone())
                .collect(),
        }
    }

    /// The verdict on one required relationship. Every edge from inside
    /// `from` to inside `to` makes it, whatever relationship decides that
    /// edge: a requirement asks whether a dependency exists, not whether it
    /// is allowed.
    fn requirement(&self, r: &Relation, edges: &[Edge], possible: &[Edge]) -> RequirementVerdict {
        let between =
            |e: &&Edge| self.model.within(e.from, r.from) && self.model.within(e.to, r.to);
        let made: Vec<&Edge> = edges.iter().filter(between).collect();
        let maybe: Vec<&Edge> = possible.iter().filter(between).collect();
        let reasons = if made.is_empty() {
            self.reasons(r.from, r.to, !maybe.is_empty())
        } else {
            Vec::new()
        };
        let verdict = if !made.is_empty() {
            Outcome::Held
        } else if reasons.is_empty() {
            Outcome::Violated
        } else {
            Outcome::NotExcluded
        };
        let first = |list: &[&Edge]| -> Vec<Evidence> {
            list.iter()
                .take(self.kept)
                .map(|e| e.evidence.clone())
                .collect()
        };
        RequirementVerdict {
            id: r.id.clone(),
            from: self.model.end_id(r.from),
            to: self.model.end_id(r.to),
            verdict,
            reasons,
            edges_total: made.len(),
            edges: first(&made),
            possible_total: maybe.len(),
            possible: first(&maybe),
        }
    }

    /// Why nothing proven crossing a rule does not make it hold.
    fn reasons(&self, from: End, to: End, unplaced: bool) -> Vec<&'static str> {
        let bears = |g: &Gap| self.bears_on(g, from, to);
        let mut reasons = Vec::new();
        let checks = [
            (unplaced, "unplaced_calls"),
            (self.unread.iter().any(bears), "files_not_read"),
            (
                self.partial || self.recovered.iter().any(bears),
                "analysis_partial",
            ),
            (self.calls_missing, "calls_not_serialized"),
            (
                self.contracts_missing && self.reaches_contracts(to),
                "contracts_not_extracted",
            ),
            (self.empty(from) || self.empty(to), "empty_element"),
        ];
        for (applies, code) in checks {
            if applies {
                reasons.push(code);
            }
        }
        reasons
    }

    /// Whether what a file did not yield could cross a rule: a dependency
    /// leaving it, when its element is where the rule starts; a declaration
    /// called into, when its element is where the rule arrives.
    fn bears_on(&self, gap: &Gap, from: End, to: End) -> bool {
        let leaving = self.model.within(gap.owner, from)
            && (self.reached_by_name(to)
                || self.side(to).any(|callee| can_call(gap.family, callee)));
        let arriving = self.model.within(gap.owner, to)
            && self.side(from).any(|caller| can_call(caller, gap.family));
        leaving || arriving
    }

    /// The languages of the files owned on one side of a rule.
    fn side(&self, end: End) -> impl Iterator<Item = Option<Family>> + '_ {
        (0..self.families.len())
            .filter(move |&e| self.model.within(e, end))
            .flat_map(move |e| self.families[e].iter().copied())
    }

    /// Whether a side of a rule is reached by a name a file writes — a
    /// table, a route, an external module — whatever its language.
    fn reached_by_name(&self, to: End) -> bool {
        self.model
            .declaration
            .elements
            .iter()
            .enumerate()
            .any(|(e, element)| self.model.within(e, to) && !element.modules.is_empty())
            || self.reaches_contracts(to)
    }

    /// Whether a rule's target is reached through tables or routes.
    fn reaches_contracts(&self, to: End) -> bool {
        self.model
            .declaration
            .elements
            .iter()
            .enumerate()
            .any(|(e, element)| {
                self.model.within(e, to)
                    && !(element.tables.is_empty() && element.serves.is_empty())
            })
    }

    /// Whether a rule end is code that owns nothing.
    fn empty(&self, end: End) -> bool {
        match end {
            End::Any => false,
            End::Element(e) => self.model.is_code(e) && !self.owning.contains(&e),
        }
    }
}

/// A file the report holds less of than its source: never read, or read
/// around a syntax error.
struct Gap {
    /// The element that owns it.
    owner: usize,
    /// Its language, when its extension names one.
    family: Option<Family>,
}

/// Partial stages that bear on no edge: documentation coverage and the
/// state-flow pairs are not read by the check.
const INERT_STAGES: &[&str] = &["doc_coverage", "state_flow_pairs"];

/// Languages that call each other's functions by name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Family {
    /// Python.
    Python,
    /// JavaScript, TypeScript and ArkTS, which import one another.
    Script,
    /// Java and Kotlin, on one virtual machine.
    Jvm,
    /// C#.
    Dotnet,
    /// Go.
    Go,
    /// PHP.
    Php,
    /// C, C++, Rust and Ada: what every other language reaches through a
    /// foreign-function interface — ctypes, wasm, JNI, P/Invoke, cgo.
    Native,
    /// YAML, which calls nothing and declares nothing callable.
    Data,
}

/// The family of a file's language; `None` when its extension names none
/// muundo knows, or a language a module registered, which is then assumed to
/// reach anything.
pub(crate) fn family_of(path: &str) -> Option<Family> {
    let (_, ext) = path.rsplit_once('.')?;
    Some(match Language::from_extension(ext)? {
        Language::Python => Family::Python,
        Language::JavaScript | Language::TypeScript | Language::Tsx | Language::ArkTs => {
            Family::Script
        }
        Language::Java | Language::Kotlin => Family::Jvm,
        Language::CSharp => Family::Dotnet,
        Language::Go => Family::Go,
        Language::Php => Family::Php,
        Language::C | Language::Cpp | Language::Rust | Language::Ada => Family::Native,
        Language::Yaml => Family::Data,
        Language::External(_) => return None,
    })
}

/// Whether code in one family can call a function written in another: its
/// own family, native code from anywhere, and Go from native code (cgo's
/// `//export`). An unknown language can do anything.
pub(crate) fn can_call(caller: Option<Family>, callee: Option<Family>) -> bool {
    let (Some(caller), Some(callee)) = (caller, callee) else {
        return true;
    };
    match (caller, callee) {
        (Family::Data, _) | (_, Family::Data) => false,
        (_, Family::Native) | (Family::Native, Family::Go) => true,
        _ => caller == callee,
    }
}

/// Every pair of elements proven edges go between, with what decides them.
fn crossings(model: &Model<'_>, edges: &[Edge]) -> Vec<Crossing> {
    let mut pairs: BTreeMap<(usize, usize), BTreeMap<EdgeKind, usize>> = BTreeMap::new();
    for edge in edges {
        *pairs
            .entry((edge.from, edge.to))
            .or_default()
            .entry(edge.evidence.kind)
            .or_default() += 1;
    }
    let relations = &model.declaration.relations;
    pairs
        .into_iter()
        .map(|((from, to), kinds)| {
            let decided = model.decide(from, to);
            Crossing {
                from: model.id(from).to_string(),
                to: model.id(to).to_string(),
                edges: kinds.values().sum(),
                kinds,
                rule: decided.map(|at| relations[at].id.clone()),
                allowed: decided.map_or(model.declaration.unruled == Unruled::Allow, |at| {
                    relations[at].allowed
                }),
            }
        })
        .collect()
}

/// Proven edges no relationship decides, by pair of elements.
fn unruled_pairs(model: &Model<'_>, edges: &[Edge]) -> Vec<UnruledPair> {
    let mut pairs: BTreeMap<(usize, usize), (usize, &Evidence)> = BTreeMap::new();
    for edge in edges
        .iter()
        .filter(|e| model.decide(e.from, e.to).is_none())
    {
        pairs
            .entry((edge.from, edge.to))
            .or_insert((0, &edge.evidence))
            .0 += 1;
    }
    pairs
        .into_iter()
        .map(|((from, to), (edges, example))| UnruledPair {
            from: model.id(from).to_string(),
            to: model.id(to).to_string(),
            edges,
            example: example.clone(),
        })
        .collect()
}
