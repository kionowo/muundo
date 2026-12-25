//! An architecture a person declared, and the code checked against it.
//!
//! # The two halves stay apart
//!
//! A team decides that the web application reaches the database only through
//! the API. That decision is not in the code, and no analysis can find it
//! there: a grouping of files into "the web application" read off the code is
//! a guess, and a guess is the one thing a report of this crate does not
//! carry. So the decision is DECLARED — in a file a person wrote and
//! validated — and the code is checked against it. What the check adds is the
//! comparison, and how far it can be trusted.
//!
//! # One model, every spelling
//!
//! The declaration is the C4 model's: systems, containers, components, the
//! external systems a call leaves to, and the relationships between them. It
//! is written in whichever language a team already writes it in — TOML, JSON
//! or JSON5, YAML, Structurizr DSL, C4-PlantUML, Mermaid C4, or the diagrams
//! of a Markdown document — and every reader produces the same
//! [`Declaration`]. A construct a reader does not understand is refused by
//! name, never skipped: an `!include` dropped in silence would make a rule
//! hold over code nobody declared.
//!
//! # What a relationship means
//!
//! A relationship between two elements says whether a dependency from the
//! first to the second is allowed. Where several apply to one edge, the one
//! whose ends are the most specific decides — a component's own rule before
//! its container's, its container's before `*` — and between two equally
//! specific ones, a forbidding one wins. A relationship may also be
//! REQUIRED — "billing goes through the ledger" — and is then held only when
//! an edge proves it. See [`check`] for the verdict, [`change`] for what a
//! change does to it, and [`draw`] for a diagram of both.

mod c4_macros;
pub mod change;
pub mod check;
pub mod draw;
mod structured;
mod structurizr;

use serde::Serialize;
use std::collections::BTreeMap;
use std::path::Path;

/// The language a declaration is written in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Format {
    /// TOML: `[[container]]`, `[[rule]]`.
    Toml,
    /// JSON, or JSON5 — the same keys, comments allowed.
    Json,
    /// YAML: the same keys.
    Yaml,
    /// Structurizr DSL, the C4 model's own language.
    Structurizr,
    /// C4-PlantUML: `Container(…)`, `Rel(…)`.
    PlantUml,
    /// Mermaid C4: `C4Container`, `Container(…)`, `Rel(…)`.
    Mermaid,
    /// A Markdown document: its `mermaid` and `plantuml` diagrams, read
    /// together.
    Markdown,
}

/// Each format with its published name and the extensions that select it.
const FORMATS: &[(Format, &str, &[&str])] = &[
    (Format::Toml, "toml", &["toml"]),
    (Format::Json, "json", &["json", "json5"]),
    (Format::Yaml, "yaml", &["yaml", "yml"]),
    (Format::Structurizr, "structurizr", &["dsl"]),
    (
        Format::PlantUml,
        "plantuml",
        &["puml", "plantuml", "iuml", "pu"],
    ),
    (Format::Mermaid, "mermaid", &["mmd", "mermaid"]),
    (Format::Markdown, "markdown", &["md", "markdown"]),
];

impl Format {
    /// The format a file's extension names, if it names one.
    pub fn of_path(path: &Path) -> Option<Self> {
        let extension = path.extension()?.to_str()?.to_ascii_lowercase();
        FORMATS
            .iter()
            .find(|(_, _, extensions)| extensions.contains(&extension.as_str()))
            .map(|(format, _, _)| *format)
    }

    /// The format a caller names (`toml`, `structurizr`, …).
    pub fn named(name: &str) -> Option<Self> {
        FORMATS
            .iter()
            .find(|(_, published, _)| published.eq_ignore_ascii_case(name))
            .map(|(format, _, _)| *format)
    }

    /// The name this format is published under.
    pub fn name(self) -> &'static str {
        FORMATS
            .iter()
            .find(|(format, _, _)| *format == self)
            .map_or("", |(_, name, _)| name)
    }

    /// Every published name, for a refusal that has to list them.
    pub fn names() -> Vec<&'static str> {
        FORMATS.iter().map(|(_, name, _)| *name).collect()
    }
}

/// Where an element sits in the C4 model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    /// A person: in the model, never in the code.
    Person,
    /// A software system.
    System,
    /// A container: something that runs or stores on its own.
    Container,
    /// A component of a container.
    Component,
    /// A system outside the tree, reached through the modules it is imported
    /// by.
    External,
    /// An element of a kind C4 leaves to its author (`element` in
    /// Structurizr): in the model, never in the code.
    Other,
}

/// Whether an element is code, or a store reached through its tables.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// Source files.
    Code,
    /// A database: no source of its own, reached through the tables code names.
    Database,
}

/// One element of the declaration, with what maps it to the code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Element {
    /// The name its author gave it, reported back as written.
    pub id: String,
    /// Where it sits in the model.
    pub level: Level,
    /// Code, or a database.
    pub kind: Kind,
    /// The element it is part of, by index into [`Declaration::elements`].
    pub parent: Option<usize>,
    /// The files it owns, as globs over the paths a report records.
    pub paths: Vec<String>,
    /// The tables a database holds, as globs.
    pub tables: Vec<String>,
    /// The HTTP routes a container answers, as globs.
    pub serves: Vec<String>,
    /// The modules an external system is imported through.
    pub modules: Vec<String>,
    /// What a person uses, by index into [`Declaration::elements`]: read by
    /// people and drawn, never checked — a person is in no code.
    pub uses: Vec<usize>,
}

/// One end of a relationship: an element, or every element (`*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    /// Any element at all.
    Any,
    /// This element and everything inside it.
    Element(usize),
}

/// A dependency the declaration allows or forbids.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Relation {
    /// The name a finding reports it under: its author's, or `from -> to`.
    pub id: String,
    /// Where the dependency starts.
    pub from: End,
    /// Where it arrives.
    pub to: End,
    /// Whether it is allowed.
    pub allowed: bool,
    /// Whether it must exist: at least one edge from `from` to `to`. A
    /// required relationship is also an allowed one.
    pub required: bool,
}

/// What a dependency no relationship names amounts to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Unruled {
    /// Allowed: only what is forbidden is written down.
    Allow,
    /// Forbidden: every dependency must be declared.
    Forbid,
}

/// A declaration, read and resolved: every name it uses names an element.
#[derive(Debug, Clone)]
pub struct Declaration {
    /// The language it was written in.
    pub format: Format,
    /// `blake3:<hex>` of the bytes read, so a verdict names what it checked.
    pub digest: String,
    /// Every element, parents before the elements inside them.
    pub elements: Vec<Element>,
    /// Every relationship, in the order written.
    pub relations: Vec<Relation>,
    /// What a dependency no relationship names amounts to.
    pub unruled: Unruled,
}

/// Why a declaration was refused: a stable code, the sentence, and the line
/// where the reader saw it when it knows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Problem {
    /// The machine code, never re-spelled once published.
    pub code: &'static str,
    /// What is wrong, for a person.
    pub message: String,
    /// The line of the declaration, 1-based, when the reader knows it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
}

impl Problem {
    /// A problem at a line; `0` is a line the reader does not know.
    pub(crate) fn at(code: &'static str, line: usize, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            line: (line > 0).then_some(line),
        }
    }

    /// A problem no single line holds.
    pub(crate) fn whole(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            line: None,
        }
    }
}

impl std::fmt::Display for Problem {
    /// `code: message (line N)`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)?;
        if let Some(line) = self.line {
            write!(f, " (line {line})")?;
        }
        Ok(())
    }
}

/// Read a declaration written in `format`.
pub fn read(text: &str, format: Format) -> Result<Declaration, Vec<Problem>> {
    let mut draft = Draft::new(format == Format::Markdown);
    match format {
        Format::Toml | Format::Json | Format::Yaml => structured::read(text, format, &mut draft),
        Format::Structurizr => structurizr::read(text, &mut draft),
        Format::PlantUml => c4_macros::read(text, c4_macros::Dialect::PlantUml, 0, &mut draft),
        Format::Mermaid => c4_macros::read(text, c4_macros::Dialect::Mermaid, 0, &mut draft),
        Format::Markdown => c4_macros::read_markdown(text, &mut draft),
    }
    draft.finish(format, format!("blake3:{}", blake3::hash(text.as_bytes())))
}

/// An element as a reader saw it, its parent still a name.
#[derive(Debug, Clone, Default)]
pub(crate) struct DraftElement {
    pub id: String,
    pub level: Option<Level>,
    pub database: bool,
    pub parent: Option<String>,
    pub paths: Vec<String>,
    pub tables: Vec<String>,
    pub serves: Vec<String>,
    pub modules: Vec<String>,
    pub uses: Vec<String>,
    pub line: usize,
}

/// A relationship as a reader saw it, its ends still names.
#[derive(Debug, Clone)]
pub(crate) struct DraftRelation {
    pub id: Option<String>,
    pub from: String,
    pub to: String,
    pub allowed: bool,
    pub required: bool,
    /// Drawn by muundo from the code (`muundo_observed`), not declared: a
    /// diagram muundo drew is read back as the declaration it was drawn from.
    pub observed: bool,
    /// A person's `uses`, drawn by muundo (`muundo_uses`) and read back as
    /// that, not as a rule.
    pub uses: bool,
    pub line: usize,
}

impl DraftRelation {
    /// A relationship with no name of its own, neither required nor observed.
    pub(crate) fn new(
        from: impl Into<String>,
        to: impl Into<String>,
        allowed: bool,
        line: usize,
    ) -> Self {
        Self {
            id: None,
            from: from.into(),
            to: to.into(),
            allowed,
            required: false,
            observed: false,
            uses: false,
            line,
        }
    }

    /// Apply a tag a diagram gave it: `forbidden`, `required`, or
    /// `muundo_observed`. Whether the tag was one of them.
    pub(crate) fn tag(&mut self, tag: &str) -> bool {
        match tag.trim().to_ascii_lowercase().as_str() {
            "forbidden" => self.allowed = false,
            "required" => self.required = true,
            OBSERVED_TAG => self.observed = true,
            USES_TAG => self.uses = true,
            _ => return false,
        }
        true
    }

    /// `forbid`, `allow` or `require` — the word a one-line rule starts with.
    pub(crate) fn of_word(word: &str, from: &str, to: &str, line: usize) -> Option<Self> {
        let mut relation = Self::new(from, to, true, line);
        match word {
            "forbid" => relation.allowed = false,
            "require" => relation.required = true,
            "allow" => {}
            _ => return None,
        }
        Some(relation)
    }
}

/// The tag muundo gives a relationship it drew from the code rather than read
/// from a declaration. Every reader skips it.
pub const OBSERVED_TAG: &str = "muundo_observed";

/// The tag a person's `uses` is drawn with, so that a drawing read back gives
/// the person what it uses rather than a rule.
pub const USES_TAG: &str = "muundo_uses";

/// What every reader fills, and the one place names are resolved.
#[derive(Debug, Default)]
pub(crate) struct Draft {
    /// Whether an element written twice is one element seen in two diagrams
    /// (a Markdown document), rather than a mistake.
    merge: bool,
    elements: Vec<DraftElement>,
    by_id: BTreeMap<String, usize>,
    pub relations: Vec<DraftRelation>,
    pub unruled: Option<Unruled>,
    pub problems: Vec<Problem>,
}

impl Draft {
    /// An empty draft.
    fn new(merge: bool) -> Self {
        Self {
            merge,
            ..Self::default()
        }
    }

    /// Record an element. Written twice, it is refused — or, in a document of
    /// several diagrams, the two are one element and what each says is kept.
    pub(crate) fn element(&mut self, element: DraftElement) {
        let Some(&at) = self.by_id.get(&element.id) else {
            self.by_id.insert(element.id.clone(), self.elements.len());
            self.elements.push(element);
            return;
        };
        if !self.merge {
            let line = element.line;
            self.problems.push(Problem::at(
                "duplicate_element",
                line,
                format!("`{}` is declared twice", element.id),
            ));
            return;
        }
        let problem = self.elements[at].merge(element);
        self.problems.extend(problem);
    }

    /// The element recorded under `id`, to add to what it says.
    pub(crate) fn element_mut(&mut self, id: &str) -> Option<&mut DraftElement> {
        let at = *self.by_id.get(id)?;
        Some(&mut self.elements[at])
    }

    /// Resolve every name, and refuse the declaration if anything is wrong.
    fn finish(mut self, format: Format, digest: String) -> Result<Declaration, Vec<Problem>> {
        // A DRAWN `uses` COMES BACK AS ONE, on the person it starts from.
        for r in std::mem::take(&mut self.relations) {
            match (r.uses, self.by_id.get(&r.from)) {
                (true, Some(&at)) if !self.elements[at].uses.contains(&r.to) => {
                    self.elements[at].uses.push(r.to)
                }
                (true, _) => {}
                (false, _) => self.relations.push(r),
            }
        }
        let mut problems = self.problems;
        let (order, cycle) = parents_first(&self.elements, &self.by_id);
        for &i in &cycle {
            let e = &self.elements[i];
            problems.push(Problem::at(
                "parent_cycle",
                e.line,
                format!("`{}` is, through its parents, inside itself", e.id),
            ));
        }
        if !cycle.is_empty() {
            return Err(problems);
        }
        let index: BTreeMap<&str, usize> = order
            .iter()
            .enumerate()
            .map(|(new, &old)| (self.elements[old].id.as_str(), new))
            .collect();
        let elements: Vec<Element> = order
            .iter()
            .map(|&old| resolve_element(&self.elements[old], &index, &mut problems))
            .collect();
        let relations: Vec<Relation> = self
            .relations
            .iter()
            .filter_map(|r| resolve_relation(r, &index, &mut problems))
            .collect();
        problems.extend(unmeetable_requirements(&elements, &relations));
        if !problems.is_empty() {
            return Err(problems);
        }
        Ok(Declaration {
            format,
            digest,
            elements,
            relations,
            unruled: self.unruled.unwrap_or(Unruled::Allow),
        })
    }
}

impl DraftElement {
    /// Fold a second sighting of the same element into this one.
    fn merge(&mut self, other: DraftElement) -> Option<Problem> {
        let conflict = |what: &str| {
            Some(Problem::at(
                "conflicting_element",
                other.line,
                format!("`{}` is given two different {what}", other.id),
            ))
        };
        match (self.level, other.level) {
            (Some(a), Some(b)) if a != b => return conflict("levels"),
            (None, b) => self.level = b,
            _ => {}
        }
        match (&self.parent, &other.parent) {
            (Some(a), Some(b)) if a != b => return conflict("parents"),
            (None, Some(_)) => self.parent = other.parent.clone(),
            _ => {}
        }
        self.database |= other.database;
        for (mine, theirs) in [
            (&mut self.paths, other.paths),
            (&mut self.tables, other.tables),
            (&mut self.serves, other.serves),
            (&mut self.modules, other.modules),
            (&mut self.uses, other.uses),
        ] {
            for value in theirs {
                if !mine.contains(&value) {
                    mine.push(value);
                }
            }
        }
        None
    }
}

/// The elements in an order where each parent comes before what it holds: a
/// walk down from every element without a known parent. The second list is
/// what no walk reached — elements on a cycle of parents.
fn parents_first(
    elements: &[DraftElement],
    by_id: &BTreeMap<String, usize>,
) -> (Vec<usize>, Vec<usize>) {
    let mut children: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    let mut roots = Vec::new();
    for (i, e) in elements.iter().enumerate() {
        match e.parent.as_ref().and_then(|p| by_id.get(p)) {
            Some(&p) => children.entry(p).or_default().push(i),
            None => roots.push(i),
        }
    }
    let mut reached = vec![false; elements.len()];
    let mut order = Vec::with_capacity(elements.len());
    let mut pending: Vec<usize> = roots.into_iter().rev().collect();
    while let Some(i) = pending.pop() {
        reached[i] = true;
        order.push(i);
        if let Some(kids) = children.get(&i) {
            pending.extend(kids.iter().rev());
        }
    }
    let unreached = (0..elements.len()).filter(|&i| !reached[i]).collect();
    (order, unreached)
}

/// An element with its parent resolved and its globs checked.
fn resolve_element(
    draft: &DraftElement,
    index: &BTreeMap<&str, usize>,
    problems: &mut Vec<Problem>,
) -> Element {
    let parent = draft
        .parent
        .as_ref()
        .and_then(|p| match index.get(p.as_str()) {
            Some(&at) => Some(at),
            None => {
                problems.push(Problem::at(
                    "unknown_element",
                    draft.line,
                    format!(
                        "`{}` is placed in `{p}`, which is declared nowhere",
                        draft.id
                    ),
                ));
                None
            }
        });
    for pattern in draft.paths.iter().chain(&draft.tables).chain(&draft.serves) {
        if let Err(e) = globset::Glob::new(pattern) {
            problems.push(Problem::at(
                "invalid_pattern",
                draft.line,
                format!("`{pattern}` of `{}` is not a pattern: {e}", draft.id),
            ));
        }
    }
    let uses = draft
        .uses
        .iter()
        .filter_map(|used| match index.get(used.as_str()) {
            Some(&at) => Some(at),
            None => {
                problems.push(Problem::at(
                    "unknown_element",
                    draft.line,
                    format!("`{}` uses `{used}`, which is declared nowhere", draft.id),
                ));
                None
            }
        })
        .collect();
    let level = draft.level.unwrap_or(Level::Other);
    Element {
        id: draft.id.clone(),
        level,
        kind: if draft.database {
            Kind::Database
        } else {
            Kind::Code
        },
        parent,
        paths: draft.paths.clone(),
        tables: draft.tables.clone(),
        serves: draft.serves.clone(),
        modules: draft.modules.clone(),
        uses,
    }
}

/// A relationship with both ends resolved, or nothing when an end names no
/// element.
fn resolve_relation(
    draft: &DraftRelation,
    index: &BTreeMap<&str, usize>,
    problems: &mut Vec<Problem>,
) -> Option<Relation> {
    let mut end = |name: &str| -> Option<End> {
        if name == "*" {
            return Some(End::Any);
        }
        match index.get(name) {
            Some(&at) => Some(End::Element(at)),
            None => {
                problems.push(Problem::at(
                    "unknown_element",
                    draft.line,
                    format!("a relationship names `{name}`, which is declared nowhere"),
                ));
                None
            }
        }
    };
    if draft.observed {
        return None;
    }
    let (from, to) = (end(&draft.from), end(&draft.to));
    if draft.required && !draft.allowed {
        problems.push(Problem::at(
            "invalid_value",
            draft.line,
            format!(
                "`{} -> {}` is both required and forbidden",
                draft.from, draft.to
            ),
        ));
    }
    Some(Relation {
        id: draft
            .id
            .clone()
            .unwrap_or_else(|| format!("{} -> {}", draft.from, draft.to)),
        from: from?,
        to: to?,
        allowed: draft.allowed,
        required: draft.required,
    })
}

/// A requirement between an element and one inside it can never be met: an
/// edge between the two is inside the outer one and counts for neither.
fn unmeetable_requirements(elements: &[Element], relations: &[Relation]) -> Vec<Problem> {
    let holds = |outer: usize, mut inner: usize| loop {
        if inner == outer {
            return true;
        }
        match elements[inner].parent {
            Some(parent) => inner = parent,
            None => return false,
        }
    };
    relations
        .iter()
        .filter(|r| r.required)
        .filter_map(|r| match (r.from, r.to) {
            (End::Element(a), End::Element(b)) if holds(a, b) || holds(b, a) => {
                Some(Problem::whole(
                    "invalid_value",
                    format!(
                        "`{}` requires an edge between `{}` and `{}`, one of which holds the other: \
                         such an edge is inside it and is never one",
                        r.id, elements[a].id, elements[b].id
                    ),
                ))
            }
            _ => None,
        })
        .collect()
}

/// Why a surface refuses an architecture question: a stable code — the
/// declaration's (`invalid_declaration`) or the drawing's (`not_drawable`) —
/// and every problem in one sentence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused {
    /// The machine code.
    pub code: &'static str,
    /// What is wrong, for a person.
    pub message: String,
}

impl Refused {
    /// Every problem under one code.
    fn of(code: &'static str, problems: &[Problem]) -> Self {
        let each: Vec<String> = problems.iter().map(ToString::to_string).collect();
        Self {
            code,
            message: each.join("; "),
        }
    }
}

/// The whole question a server is asked: read the declaration, check the
/// report against it, and draw both when `draw` names a language. The answer
/// is the verdict, with the drawing under `diagram`.
///
/// ONE FUNCTION FOR EVERY SURFACE that is handed the declaration's text, so
/// MCP and HTTP cannot answer the same question two ways.
pub fn answer(
    text: &str,
    format: Format,
    report: &crate::models::AnalysisReport,
    max_items: usize,
    draw: Option<Format>,
) -> Result<serde_json::Value, Refused> {
    let declaration = read(text, format).map_err(|p| Refused::of("invalid_declaration", &p))?;
    let verdict = check::check_listing(report, &declaration, max_items)
        .map_err(|p| Refused::of("invalid_declaration", &p))?;
    let diagram = match draw {
        Some(language) => Some(
            draw::draw(&declaration, &verdict, language)
                .map_err(|p| Refused::of("not_drawable", &p))?,
        ),
        None => None,
    };
    let mut value = serde_json::to_value(&verdict).unwrap_or_default();
    if let (Some(diagram), Some(object)) = (diagram, value.as_object_mut()) {
        object.insert("diagram".to_string(), serde_json::Value::String(diagram));
    }
    Ok(value)
}

/// A comma-separated list, each item trimmed, empty items dropped.
pub(crate) fn split_list(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string)
        .collect()
}

/// The keys a diagram language maps code with, and the list each fills.
pub(crate) fn set_mapping(element: &mut DraftElement, key: &str, value: &str) -> bool {
    let list = match key.trim_start_matches("muundo.") {
        "paths" => &mut element.paths,
        "tables" => &mut element.tables,
        "serves" => &mut element.serves,
        "modules" => &mut element.modules,
        "kind" => {
            element.database = value.trim().eq_ignore_ascii_case("database");
            return true;
        }
        _ => return false,
    };
    list.extend(split_list(value));
    true
}

/// What `unruled` says, in any reader.
pub(crate) fn unruled_named(value: &str) -> Option<Unruled> {
    match value.trim().to_ascii_lowercase().as_str() {
        "allow" | "allowed" => Some(Unruled::Allow),
        "forbid" | "forbidden" => Some(Unruled::Forbid),
        _ => None,
    }
}

#[cfg(test)]
mod tests;
