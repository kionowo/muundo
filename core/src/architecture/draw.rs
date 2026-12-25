//! A diagram of the declared architecture beside the one the code has.
//!
//! Drawn in the languages a declaration is read from — Mermaid C4,
//! C4-PlantUML, Structurizr DSL, or a Markdown document holding the Mermaid
//! one — so a team sees it where it already looks. What was declared is drawn
//! as declared: every element with the `muundo` lines that map it to code,
//! every relationship with its tags. What the code does is drawn beside it,
//! one relationship per pair of elements a proven edge goes between, tagged
//! `muundo_observed`, and `muundo_violated` too when the declaration does not
//! allow it.
//!
//! **A drawing reads back as the declaration it was drawn from.** Every reader
//! skips a relationship tagged `muundo_observed`, so a drawing handed back to
//! `muundo architecture` is checked as the declaration was — the code does not
//! become its own permission. What cannot be written so that it reads back the
//! same is refused (`not_drawable`), never drawn approximately: an element
//! name a diagram language has no identifier for, a pattern its list syntax
//! would split, a nesting the language does not have. A relationship's own
//! name is the one thing a diagram does not keep: it is its label, and is
//! read back as `from -> to`.

use super::check::{Crossing, EdgeKind, Outcome, Verdict};
use super::{Declaration, Element, End, Format, Kind, Level, Problem, Relation, Unruled};
use super::{OBSERVED_TAG, USES_TAG};
use std::fmt::Write as _;

/// The tag an observed relationship takes when the declaration does not allow
/// it.
const VIOLATED_TAG: &str = "muundo_violated";

/// The words a `muundo` comment line starts with, which no element may be
/// called in a diagram that writes those lines.
const DIRECTIVE_WORDS: &[&str] = &["forbid", "allow", "require", "unruled"];

/// Draw `declaration` and what `verdict` observed, in `format`.
pub fn draw(
    declaration: &Declaration,
    verdict: &Verdict,
    format: Format,
) -> Result<String, Vec<Problem>> {
    let tree = Tree::new(declaration);
    match format {
        Format::Mermaid => Macros::new(&tree, verdict, false).draw(),
        Format::PlantUml => Macros::new(&tree, verdict, true).draw(),
        Format::Markdown => Macros::new(&tree, verdict, false).draw().map(|diagram| {
            format!(
                "# Architecture\n\n{}\n\n```mermaid\n{diagram}```\n",
                caption(verdict)
            )
        }),
        Format::Structurizr => structurizr(&tree, verdict),
        _ => Err(vec![Problem::whole(
            "not_drawable",
            "a diagram is drawn in mermaid, plantuml, structurizr or markdown",
        )]),
    }
}

/// One sentence on what the drawing shows.
fn caption(verdict: &Verdict) -> String {
    format!(
        "Declared in {} ({}), checked against snapshot {}: {}.",
        verdict.declaration.format.name(),
        verdict.declaration.digest,
        verdict
            .report
            .snapshot_id
            .as_deref()
            .unwrap_or("without an id"),
        outcome(verdict.verdict),
    )
}

/// A verdict in words.
fn outcome(verdict: Outcome) -> &'static str {
    match verdict {
        Outcome::Held => "held",
        Outcome::NotExcluded => "not excluded",
        Outcome::Violated => "violated",
    }
}

/// The declaration with its children listed.
struct Tree<'d> {
    declaration: &'d Declaration,
    children: Vec<Vec<usize>>,
    roots: Vec<usize>,
}

impl<'d> Tree<'d> {
    /// Index who holds whom.
    fn new(declaration: &'d Declaration) -> Self {
        let mut children = vec![Vec::new(); declaration.elements.len()];
        let mut roots = Vec::new();
        for (at, element) in declaration.elements.iter().enumerate() {
            match element.parent {
                Some(parent) => children[parent].push(at),
                None => roots.push(at),
            }
        }
        Self {
            declaration,
            children,
            roots,
        }
    }

    /// The element at `at`.
    fn element(&self, at: usize) -> &'d Element {
        &self.declaration.elements[at]
    }

    /// The name of a relationship end.
    fn end(&self, end: End) -> &'d str {
        match end {
            End::Any => "*",
            End::Element(at) => &self.element(at).id,
        }
    }

    /// Each mapping list of an element with the key it is written under.
    fn mappings(element: &Element) -> [(&'static str, &[String]); 4] {
        [
            ("paths", &element.paths),
            ("tables", &element.tables),
            ("serves", &element.serves),
            ("modules", &element.modules),
        ]
    }

    /// Refuse a pattern a diagram's list syntax would split or end early.
    fn patterns_fit(&self, problems: &mut Vec<Problem>) {
        for element in &self.declaration.elements {
            for (key, values) in Self::mappings(element) {
                for value in values
                    .iter()
                    .filter(|v| v.contains([',', '"']) || v.contains(char::is_whitespace))
                {
                    problems.push(not_drawable(&element.id, format!("its {key} pattern `{value}` holds a comma, a quote or a space, which a diagram's list would split")));
                }
            }
        }
    }
}

/// A refusal to draw, about one element.
fn not_drawable(id: &str, why: String) -> Problem {
    Problem::whole(
        "not_drawable",
        format!("`{id}` cannot be drawn so that it reads back the same: {why}"),
    )
}

/// A label, its quotes made single so it cannot end the string it is in.
fn label(text: &str) -> String {
    text.replace('"', "'")
}

/// What a declared relationship's verdict adds to its label.
fn relation_note(at: usize, tree: &Tree<'_>, verdict: &Verdict) -> Option<String> {
    let relations = &tree.declaration.relations;
    let r = &relations[at];
    let position = |pick: fn(&Relation) -> bool| relations[..at].iter().filter(|r| pick(r)).count();
    if r.required {
        let v = verdict.requirements.get(position(|r| r.required))?;
        return (v.verdict != Outcome::Held).then(|| format!("required, {}", outcome(v.verdict)));
    }
    if !r.allowed {
        let v = verdict.rules.get(position(|r| !r.allowed))?;
        return Some(outcome(v.verdict).to_string());
    }
    None
}

/// A declared relationship's label and tags.
fn declared(at: usize, tree: &Tree<'_>, verdict: &Verdict) -> (String, Vec<&'static str>) {
    let r = &tree.declaration.relations[at];
    let mut text = r.id.clone();
    if let Some(note) = relation_note(at, tree, verdict) {
        let _ = write!(text, " — {note}");
    }
    let mut tags = Vec::new();
    if !r.allowed {
        tags.push("forbidden");
    }
    if r.required {
        tags.push("required");
    }
    (label(&text), tags)
}

/// Whether a declared relationship's verdict is one to draw in red.
fn declared_fails(at: usize, tree: &Tree<'_>, verdict: &Verdict) -> bool {
    let r = &tree.declaration.relations[at];
    (r.required || !r.allowed)
        && relation_note(at, tree, verdict).is_some_and(|n| n.ends_with("violated"))
}

/// An observed pair's label and tags.
fn observed(crossing: &Crossing, unruled: Unruled) -> (String, Vec<&'static str>) {
    let kinds: Vec<String> = crossing
        .kinds
        .iter()
        .map(|(kind, n)| format!("{n} {}", kind_word(*kind, *n)))
        .collect();
    let why = match (&crossing.rule, crossing.allowed) {
        (Some(rule), true) => format!("allowed by {rule}"),
        (Some(rule), false) => format!("violates {rule}"),
        (None, _) if unruled == Unruled::Forbid => "violates unruled".to_string(),
        (None, _) => "declared nowhere".to_string(),
    };
    let mut tags = vec![OBSERVED_TAG];
    if !crossing.allowed {
        tags.push(VIOLATED_TAG);
    }
    (
        label(&format!("observed: {} — {why}", kinds.join(", "))),
        tags,
    )
}

/// An edge kind in words, plural when there are several.
fn kind_word(kind: EdgeKind, n: usize) -> String {
    let word = match kind {
        EdgeKind::Call => "call",
        EdgeKind::Import => "import",
        EdgeKind::Table => "table",
        EdgeKind::Route => "route",
        EdgeKind::External => "external import",
        EdgeKind::Inheritance => "inheritance",
    };
    if n == 1 || kind == EdgeKind::Inheritance {
        word.to_string()
    } else {
        format!("{word}s")
    }
}

/// Whether a name is an identifier: a letter or `_`, then letters, digits,
/// `_` — and, where `dash`, `-`.
fn identifier(name: &str, dash: bool) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || (dash && c == '-'))
}

/// The macro of each level: whether it holds elements, whether it is a
/// database (`None`: either), its name, and whether it opens a boundary. A
/// database boundary says `kind database` in a `muundo` line instead.
const MACROS: &[(Level, bool, Option<bool>, &str, bool)] = &[
    (Level::System, true, None, "System_Boundary", true),
    (Level::Container, true, None, "Container_Boundary", true),
    (Level::System, false, Some(false), "System", false),
    (Level::System, false, Some(true), "SystemDb", false),
    (Level::Container, false, Some(false), "Container", false),
    (Level::Container, false, Some(true), "ContainerDb", false),
    (Level::Component, false, Some(false), "Component", false),
    (Level::Component, false, Some(true), "ComponentDb", false),
    (Level::External, false, Some(false), "System_Ext", false),
    (Level::External, false, Some(true), "SystemDb_Ext", false),
    (Level::Person, false, None, "Person", false),
];

/// Mermaid C4 and C4-PlantUML: one family of macros.
struct Macros<'t, 'd> {
    tree: &'t Tree<'d>,
    verdict: &'t Verdict,
    plantuml: bool,
    out: String,
    directives: Vec<String>,
    problems: Vec<Problem>,
}

impl<'t, 'd> Macros<'t, 'd> {
    /// A writer in one dialect.
    fn new(tree: &'t Tree<'d>, verdict: &'t Verdict, plantuml: bool) -> Self {
        Self {
            tree,
            verdict,
            plantuml,
            out: String::new(),
            directives: Vec::new(),
            problems: Vec::new(),
        }
    }

    /// The comment marker of the dialect.
    fn comment(&self) -> &'static str {
        if self.plantuml {
            "'"
        } else {
            "%%"
        }
    }

    /// The whole diagram, or why it cannot be drawn.
    fn draw(mut self) -> Result<String, Vec<Problem>> {
        self.tree.patterns_fit(&mut self.problems);
        self.header();
        for &root in &self.tree.roots {
            self.element(root, 1);
        }
        self.relations();
        self.footer();
        if !self.problems.is_empty() {
            return Err(self.problems);
        }
        Ok(self.out)
    }

    /// The opening lines, and the styles of what was observed.
    fn header(&mut self) {
        let levels: Vec<Level> = self
            .tree
            .declaration
            .elements
            .iter()
            .map(|e| e.level)
            .collect();
        if self.plantuml {
            let library = if levels.contains(&Level::Component) {
                "C4_Component"
            } else {
                "C4_Container"
            };
            let _ = writeln!(self.out, "@startuml\n!include <C4/{library}>\n");
            let _ = writeln!(
                self.out,
                "AddRelTag(\"{OBSERVED_TAG}\", $lineStyle = DashedLine())"
            );
            let _ = writeln!(self.out, "AddRelTag(\"{VIOLATED_TAG}\", $textColor = \"red\", $lineColor = \"red\", $lineStyle = DashedLine())");
        } else {
            let header = if levels.contains(&Level::Component) {
                "C4Component"
            } else if levels.contains(&Level::Container) {
                "C4Container"
            } else {
                "C4Context"
            };
            let _ = writeln!(self.out, "{header}");
        }
        let _ = writeln!(self.out, "title Declared and observed architecture\n");
        if self.tree.declaration.unruled == Unruled::Forbid {
            let comment = self.comment();
            self.directives
                .push(format!("{comment} muundo unruled forbid"));
        }
    }

    /// The closing lines: the `muundo` lines, and PlantUML's legend.
    fn footer(&mut self) {
        let _ = writeln!(self.out);
        for line in std::mem::take(&mut self.directives) {
            let _ = writeln!(self.out, "{line}");
        }
        if self.plantuml {
            let _ = writeln!(self.out, "\nSHOW_LEGEND()\n@enduml");
        }
    }

    /// The macro an element is drawn with, and whether it opens a boundary.
    fn macro_of(&mut self, element: &Element, holds: bool) -> Option<(&'static str, bool)> {
        let db = element.kind == Kind::Database;
        let found = MACROS
            .iter()
            .find(|(level, h, d, ..)| {
                *level == element.level && *h == holds && d.is_none_or(|d| d == db)
            })
            .map(|&(.., name, boundary)| (name, boundary));
        if found.is_none() {
            let why = if element.level == Level::Other {
                "C4-PlantUML and Mermaid have no macro for an element of no C4 level; draw it in structurizr".to_string()
            } else {
                format!(
                    "a {:?} that holds elements is a boundary these languages do not have",
                    element.level
                )
                .to_lowercase()
            };
            self.problems.push(not_drawable(&element.id, why));
        }
        found
    }

    /// One element, the elements inside it, and the lines that map it.
    fn element(&mut self, at: usize, depth: usize) {
        let element = self.tree.element(at);
        if !identifier(&element.id, false) || DIRECTIVE_WORDS.contains(&element.id.as_str()) {
            let why = "a diagram alias is letters, digits and `_`, and not a word a `muundo` line starts with".to_string();
            self.problems.push(not_drawable(&element.id, why));
            return;
        }
        let holds = !self.tree.children[at].is_empty();
        let Some((name, boundary)) = self.macro_of(element, holds) else {
            return;
        };
        let indent = "    ".repeat(depth - 1);
        let id = &element.id;
        let _ = write!(self.out, "{indent}{name}({id}, \"{id}\")");
        self.map(element, boundary);
        if boundary {
            let _ = writeln!(self.out, " {{");
            for child in self.tree.children[at].clone() {
                self.element(child, depth + 1);
            }
            let _ = writeln!(self.out, "{indent}}}");
        } else {
            let _ = writeln!(self.out);
        }
    }

    /// The `muundo` lines that map an element to code.
    fn map(&mut self, element: &Element, boundary: bool) {
        let comment = self.comment();
        for (key, values) in Tree::mappings(element) {
            if !values.is_empty() {
                self.directives.push(format!(
                    "{comment} muundo {} {key} {}",
                    element.id,
                    values.join(" ")
                ));
            }
        }
        if boundary && element.kind == Kind::Database {
            self.directives
                .push(format!("{comment} muundo {} kind database", element.id));
        }
    }

    /// Every declared relationship, then every observed pair.
    fn relations(&mut self) {
        let _ = writeln!(self.out);
        let mut red: Vec<(String, String)> = Vec::new();
        for (at, r) in self.tree.declaration.relations.iter().enumerate() {
            let (text, tags) = declared(at, self.tree, self.verdict);
            let (from, to) = (self.tree.end(r.from), self.tree.end(r.to));
            if from == "*" || to == "*" {
                let word = rule_word(r);
                let comment = self.comment();
                self.directives
                    .push(format!("{comment} muundo {word} {from} {to}"));
                continue;
            }
            self.rel(from, to, &text, &tags);
            if declared_fails(at, self.tree, self.verdict) {
                red.push((from.to_string(), to.to_string()));
            }
        }
        for (from, to) in uses(self.tree) {
            self.rel(from, to, "uses", &[USES_TAG]);
        }
        for crossing in &self.verdict.crossings {
            let (text, tags) = observed(crossing, self.tree.declaration.unruled);
            self.rel(&crossing.from, &crossing.to, &text, &tags);
            if !crossing.allowed {
                red.push((crossing.from.clone(), crossing.to.clone()));
            }
        }
        if !self.plantuml {
            red.sort();
            red.dedup();
            for (from, to) in red {
                let _ = writeln!(
                    self.out,
                    "UpdateRelStyle({from}, {to}, $textColor=\"red\", $lineColor=\"red\")"
                );
            }
        }
    }

    /// One `Rel`.
    fn rel(&mut self, from: &str, to: &str, text: &str, tags: &[&str]) {
        let _ = write!(self.out, "Rel({from}, {to}, \"{text}\"");
        if !tags.is_empty() {
            let _ = write!(self.out, ", $tags=\"{}\"", tags.join("+"));
        }
        let _ = writeln!(self.out, ")");
    }
}

/// Every `(person, element)` a person's `uses` names.
fn uses<'d>(tree: &Tree<'d>) -> Vec<(&'d str, &'d str)> {
    tree.declaration
        .elements
        .iter()
        .flat_map(|e| {
            e.uses
                .iter()
                .map(move |&at| (e.id.as_str(), tree.element(at).id.as_str()))
        })
        .collect()
}

/// The word a one-line rule starts with.
fn rule_word(r: &Relation) -> &'static str {
    if r.required {
        "require"
    } else if r.allowed {
        "allow"
    } else {
        "forbid"
    }
}

/// Structurizr DSL.
fn structurizr(tree: &Tree<'_>, verdict: &Verdict) -> Result<String, Vec<Problem>> {
    let mut problems = Vec::new();
    tree.patterns_fit(&mut problems);
    let hierarchical = tree.declaration.elements.iter().any(|e| e.id.contains('.'));
    let mut model = String::new();
    for &root in &tree.roots {
        dsl_element(tree, root, 2, hierarchical, &mut model, &mut problems);
    }
    let _ = writeln!(model);
    let mut properties = dsl_relations(tree, verdict, &mut model);
    if tree.declaration.unruled == Unruled::Forbid {
        properties.insert(0, ("muundo.unruled".to_string(), "forbid".to_string()));
    }
    if !problems.is_empty() {
        return Err(problems);
    }
    let mut out = format!(
        "workspace \"Architecture\" \"{}\" {{\n",
        label(&caption(verdict))
    );
    if hierarchical {
        out.push_str("    !identifiers hierarchical\n");
    }
    if !properties.is_empty() {
        out.push_str("    properties {\n");
        for (key, value) in properties {
            let _ = writeln!(out, "        \"{key}\" \"{value}\"");
        }
        out.push_str("    }\n");
    }
    let _ = write!(out, "    model {{\n{model}    }}\n");
    out.push_str(&dsl_views(tree));
    out.push_str("}\n");
    Ok(out)
}

/// Every relationship into `model`: the declared ones, then one per observed
/// pair. A declared one with a `*` end has no arrow, and comes back as the
/// workspace property that says it.
fn dsl_relations(tree: &Tree<'_>, verdict: &Verdict, model: &mut String) -> Vec<(String, String)> {
    let mut properties = Vec::new();
    for (at, r) in tree.declaration.relations.iter().enumerate() {
        let (text, tags) = declared(at, tree, verdict);
        let (from, to) = (tree.end(r.from), tree.end(r.to));
        if from == "*" || to == "*" {
            let n = properties.len() + 1;
            properties.push((
                format!("muundo.rule.{n}"),
                format!("{} {from} {to}", rule_word(r)),
            ));
            continue;
        }
        let _ = writeln!(
            model,
            "        {from} -> {to} \"{text}\" \"\" \"{}\"",
            tags.join(",")
        );
    }
    for (from, to) in uses(tree) {
        let _ = writeln!(model, "        {from} -> {to} \"uses\" \"\" \"{USES_TAG}\"");
    }
    for crossing in &verdict.crossings {
        let (text, tags) = observed(crossing, tree.declaration.unruled);
        let _ = writeln!(
            model,
            "        {} -> {} \"{text}\" \"\" \"{}\"",
            crossing.from,
            crossing.to,
            tags.join(",")
        );
    }
    properties
}

/// The keyword an element is written with, its tags, and where its tags
/// argument sits; or why the language cannot hold it where it is.
fn dsl_keyword(
    tree: &Tree<'_>,
    element: &Element,
) -> Result<(&'static str, Vec<&'static str>, usize), String> {
    let parent = element.parent.map(|p| tree.element(p).level);
    let mut tags = Vec::new();
    if element.kind == Kind::Database {
        tags.push("Database");
    }
    let placed = match (element.level, parent) {
        (Level::Person, None) => ("person", 2),
        (Level::System, None) => ("softwareSystem", 2),
        (Level::External, None) => {
            tags.push("External");
            ("softwareSystem", 2)
        }
        (Level::Other, None) => ("element", 3),
        (Level::Container, Some(Level::System | Level::External)) => ("container", 3),
        (Level::Component, Some(Level::Container)) => ("component", 3),
        (level, parent) => {
            let inside = parent.map_or("nothing".to_string(), |p| format!("a {p:?}"));
            return Err(format!("Structurizr has no {level:?} inside {inside}").to_lowercase());
        }
    };
    Ok((placed.0, tags, placed.1))
}

/// One element of the model and what it holds.
fn dsl_element(
    tree: &Tree<'_>,
    at: usize,
    depth: usize,
    hierarchical: bool,
    out: &mut String,
    problems: &mut Vec<Problem>,
) {
    let element = tree.element(at);
    let local = match (hierarchical, element.parent) {
        (true, Some(parent)) => element
            .id
            .strip_prefix(&format!("{}.", tree.element(parent).id))
            .unwrap_or(""),
        _ => element.id.as_str(),
    };
    if !identifier(local, true) {
        let why = "a Structurizr identifier is letters, digits, `_` and `-` (and `.` between the levels of a hierarchical one)".to_string();
        return problems.push(not_drawable(&element.id, why));
    }
    let (keyword, tags, tags_at) = match dsl_keyword(tree, element) {
        Ok(found) => found,
        Err(why) => return problems.push(not_drawable(&element.id, why)),
    };
    let indent = "    ".repeat(depth);
    let mut arguments = vec![format!("\"{}\"", element.id)];
    if !tags.is_empty() {
        arguments.resize(tags_at, "\"\"".to_string());
        arguments.push(format!("\"{}\"", tags.join(",")));
    }
    let _ = writeln!(
        out,
        "{indent}{local} = {keyword} {} {{",
        arguments.join(" ")
    );
    let mapped: Vec<_> = Tree::mappings(element)
        .into_iter()
        .filter(|(_, v)| !v.is_empty())
        .collect();
    if !mapped.is_empty() {
        let _ = writeln!(out, "{indent}    properties {{");
        for (key, values) in mapped {
            let _ = writeln!(
                out,
                "{indent}        \"muundo.{key}\" \"{}\"",
                values.join(",")
            );
        }
        let _ = writeln!(out, "{indent}    }}");
    }
    for &child in &tree.children[at] {
        dsl_element(tree, child, depth + 1, hierarchical, out, problems);
    }
    let _ = writeln!(out, "{indent}}}");
}

/// A landscape, a view of every system's containers and of every
/// container's components, and the styles of what was observed.
fn dsl_views(tree: &Tree<'_>) -> String {
    let mut out = String::from("    views {\n        systemLandscape {\n            include *\n            autolayout lr\n        }\n");
    for (at, element) in tree.declaration.elements.iter().enumerate() {
        let view = match element.level {
            Level::System | Level::External => "container",
            Level::Container => "component",
            _ => continue,
        };
        if !tree.children[at].is_empty() {
            let _ = writeln!(out, "        {view} {} {{\n            include *\n            autolayout lr\n        }}", element.id);
        }
    }
    let _ = writeln!(out, "        styles {{\n            relationship \"{OBSERVED_TAG}\" {{\n                dashed true\n            }}\n            relationship \"{VIOLATED_TAG}\" {{\n                color #cc0000\n            }}\n        }}\n    }}");
    out
}
