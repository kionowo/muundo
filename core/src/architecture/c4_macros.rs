//! C4-PlantUML and Mermaid C4: one family of macros, two dialects.
//!
//! ```text
//! C4Container
//! System_Boundary(shop, "Shop") {
//!     Container(web, "Web", "React")
//!     ContainerDb(db, "Database", "PostgreSQL")
//! }
//! Rel(web, db, "reads", $tags="forbidden")
//! %% muundo web paths frontend/**
//! %% muundo db tables *
//! ```
//!
//! Both languages draw the same elements with the same calls, so one reader
//! takes both; what differs is the comment marker (`'` against `%%`) and the
//! header. Code is mapped to an element by a comment line
//! `muundo <alias> <paths|tables|serves|modules|kind> <values>`, or in
//! PlantUML by `AddProperty("muundo.paths", "…")` before the element. A
//! relationship tagged `forbidden` is one that is not allowed, one tagged
//! `required` one that must exist, and one tagged `muundo_observed` was drawn
//! by muundo from the code and is not read; `muundo forbid|allow|require
//! <from> <to>` says the same in one line, `*` included. `Rel_Back` is
//! refused: whether it reverses the dependency or only the arrow is not
//! something to guess.

use super::{
    set_mapping, split_list, unruled_named, Draft, DraftElement, DraftRelation, Level, Problem,
};

/// Which of the two languages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Dialect {
    PlantUml,
    Mermaid,
}

/// The element macros, by base name: the level each makes, and whether it
/// is a database.
const ELEMENTS: &[(&str, Level, bool)] = &[
    ("Person", Level::Person, false),
    ("System", Level::System, false),
    ("SystemDb", Level::System, true),
    ("SystemQueue", Level::System, false),
    ("Container", Level::Container, false),
    ("ContainerDb", Level::Container, true),
    ("ContainerQueue", Level::Container, false),
    ("Component", Level::Component, false),
    ("ComponentDb", Level::Component, true),
    ("ComponentQueue", Level::Component, false),
];

/// The boundaries that ARE an element, and the level each is.
const ELEMENT_BOUNDARIES: &[(&str, Level)] = &[
    ("System_Boundary", Level::System),
    ("Container_Boundary", Level::Container),
];

/// The boundaries that only group what they hold.
const GROUPS: &[&str] = &[
    "Boundary",
    "Enterprise_Boundary",
    "Deployment_Node",
    "Deployment_Node_L",
    "Deployment_Node_R",
    "Node",
    "Node_L",
    "Node_R",
];

/// The relationship macros that keep the direction they are written in.
const RELATIONS: &[&str] = &[
    "Rel",
    "Rel_U",
    "Rel_Up",
    "Rel_D",
    "Rel_Down",
    "Rel_L",
    "Rel_Left",
    "Rel_R",
    "Rel_Right",
    "Rel_Neighbor",
];

/// The headers a Mermaid C4 diagram opens with.
const MERMAID_HEADERS: &[&str] = &[
    "C4Context",
    "C4Container",
    "C4Component",
    "C4Dynamic",
    "C4Deployment",
];

/// A `muundo …` comment line, kept until every element is known.
#[derive(Debug, Clone)]
pub(super) struct Directive {
    words: Vec<String>,
    line: usize,
}

/// One macro call: its name, its arguments, and whether a block follows.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Call {
    name: String,
    positional: Vec<String>,
    named: Vec<(String, String)>,
    opens: bool,
}

impl Call {
    /// Apply the call's tags — joined with `+` or `,` — to a relationship.
    fn tag(&self, relation: &mut DraftRelation, at: usize) {
        for tag in self
            .argument("tags", at)
            .into_iter()
            .flat_map(|t| t.split(['+', ',']))
        {
            relation.tag(tag);
        }
    }

    /// A named argument (`$tags`), else the positional one at `at`.
    fn argument(&self, name: &str, at: usize) -> Option<&str> {
        self.named
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
            .or_else(|| self.positional.get(at).map(String::as_str))
    }
}

/// The reader of one diagram.
struct Reader<'d> {
    dialect: Dialect,
    draft: &'d mut Draft,
    /// The boundary each open `{` belongs to: an element, or a group.
    stack: Vec<Option<String>>,
    /// `AddProperty` pairs waiting for the next element.
    pending: Vec<(String, String)>,
    directives: &'d mut Vec<Directive>,
    /// Inside a PlantUML `/' … '/`.
    in_comment: bool,
    /// Whether a Mermaid header has been read.
    header: bool,
}

/// Read one diagram into `draft`; `offset` is the line it starts after.
pub(super) fn read(text: &str, dialect: Dialect, offset: usize, draft: &mut Draft) {
    let mut directives = Vec::new();
    read_block(text, dialect, offset, draft, &mut directives);
    apply(&directives, draft);
}

/// Read every C4 diagram of a Markdown document, and the
/// `<!-- muundo … -->` lines around them, as one declaration.
pub(super) fn read_markdown(text: &str, draft: &mut Draft) {
    let mut directives = Vec::new();
    let mut found = false;
    let mut block: Option<(Dialect, usize, String)> = None;
    for (i, line) in text.lines().enumerate() {
        let trimmed = line.trim();
        if let Some((dialect, start, body)) = block.take() {
            if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
                if is_c4(&body, dialect) {
                    found = true;
                    read_block(&body, dialect, start, draft, &mut directives);
                }
            } else {
                block = Some((dialect, start, body + line + "\n"));
            }
            continue;
        }
        if let Some(fence) = trimmed
            .strip_prefix("```")
            .or_else(|| trimmed.strip_prefix("~~~"))
        {
            block = fence_dialect(fence).map(|d| (d, i + 1, String::new()));
        } else if let Some(words) = html_directive(trimmed) {
            directives.push(Directive { words, line: i + 1 });
        }
    }
    if !found {
        draft.problems.push(Problem::whole(
            "no_diagram",
            "the document holds no Mermaid C4 or C4-PlantUML diagram",
        ));
    }
    apply(&directives, draft);
}

/// The dialect a fence's language names.
fn fence_dialect(language: &str) -> Option<Dialect> {
    match language.trim().to_ascii_lowercase().as_str() {
        "mermaid" => Some(Dialect::Mermaid),
        "plantuml" | "puml" => Some(Dialect::PlantUml),
        _ => None,
    }
}

/// Whether a block is a C4 diagram: a Mermaid C4 header, or a PlantUML
/// diagram that calls a C4 macro.
fn is_c4(body: &str, dialect: Dialect) -> bool {
    match dialect {
        Dialect::Mermaid => body
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty() && !l.starts_with("%%"))
            .is_some_and(|l| MERMAID_HEADERS.iter().any(|h| l.starts_with(h))),
        Dialect::PlantUml => body.lines().any(|l| {
            parse_call(l.trim()).is_some_and(|c| {
                ELEMENTS
                    .iter()
                    .any(|(n, ..)| c.name.trim_end_matches("_Ext") == *n)
            })
        }),
    }
}

/// `<!-- muundo … -->`.
fn html_directive(line: &str) -> Option<Vec<String>> {
    let inner = line.strip_prefix("<!--")?.strip_suffix("-->")?;
    directive_words(inner)
}

/// The words after `muundo`, when a comment holds a directive.
fn directive_words(comment: &str) -> Option<Vec<String>> {
    let rest = comment.trim().strip_prefix("muundo")?;
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    Some(rest.split_whitespace().map(str::to_string).collect())
}

/// Read one diagram's lines, keeping its directives for later.
fn read_block(
    text: &str,
    dialect: Dialect,
    offset: usize,
    draft: &mut Draft,
    directives: &mut Vec<Directive>,
) {
    let mut reader = Reader {
        dialect,
        draft,
        stack: Vec::new(),
        pending: Vec::new(),
        directives,
        in_comment: false,
        header: false,
    };
    for (i, line) in text.lines().enumerate() {
        reader.line(line.trim(), offset + i + 1);
    }
    if dialect == Dialect::Mermaid && !reader.header {
        reader.draft.problems.push(Problem::at(
            "unparsable_declaration",
            offset + 1,
            "a Mermaid C4 diagram opens with C4Context, C4Container, C4Component, C4Dynamic or C4Deployment",
        ));
    }
}

impl Reader<'_> {
    /// Take one line.
    fn line(&mut self, line: &str, number: usize) {
        if line.is_empty() || self.comment(line, number) {
            return;
        }
        if self.dialect == Dialect::Mermaid && !self.header {
            self.header = MERMAID_HEADERS.iter().any(|h| line.starts_with(h));
            return;
        }
        if line.starts_with('!') || line.starts_with('@') {
            return self.preprocessor(line, number);
        }
        if line.starts_with('}') {
            self.stack.pop();
            return;
        }
        if let Some(call) = parse_call(line) {
            self.call(&call, number);
        }
    }

    /// A comment, or a `muundo` directive inside one. Whether it was either.
    fn comment(&mut self, line: &str, number: usize) -> bool {
        if self.in_comment {
            self.in_comment = !line.ends_with("'/");
            return true;
        }
        let body = match self.dialect {
            Dialect::Mermaid => line.strip_prefix("%%"),
            Dialect::PlantUml if line.starts_with("/'") => {
                self.in_comment = !line.ends_with("'/") || line.len() < 4;
                return true;
            }
            Dialect::PlantUml => line.strip_prefix('\''),
        };
        let Some(body) = body else {
            return false;
        };
        if let Some(words) = directive_words(body) {
            self.directives.push(Directive {
                words,
                line: number,
            });
        }
        true
    }

    /// A PlantUML `@start…`, `!include` or other preprocessor line.
    fn preprocessor(&mut self, line: &str, number: usize) {
        let word = line.split_whitespace().next().unwrap_or("");
        let library = line.contains("<C4/") || line.contains("C4-PlantUML") || line.contains("C4_");
        let refused = match word {
            "!include" | "!includeurl" | "!include_many" | "!include_once" => !library,
            "!procedure" | "!function" | "!unquoted" | "!import" | "!includesub" => true,
            _ => word.starts_with("!$"),
        };
        if refused {
            self.draft.problems.push(Problem::at(
                "unsupported_directive",
                number,
                format!("`{word}` is not read: what it brings in could not be checked"),
            ));
        }
    }

    /// One macro call.
    fn call(&mut self, call: &Call, number: usize) {
        let base = call.name.strip_suffix("_Ext").unwrap_or(&call.name);
        let external = base.len() != call.name.len();
        if let Some(&(_, level, database)) = ELEMENTS.iter().find(|(n, ..)| *n == base) {
            let level = if external && level != Level::Person {
                Level::External
            } else {
                level
            };
            self.element(call, level, database, number);
        } else if let Some(&(_, level)) = ELEMENT_BOUNDARIES.iter().find(|(n, _)| *n == call.name) {
            self.element(call, level, false, number);
            self.open(call, call.positional.first().cloned());
        } else if GROUPS.contains(&call.name.as_str()) {
            self.group(call, number);
        } else {
            self.relationship_or_property(call, number);
        }
    }

    /// Push a boundary when the call opens a block.
    fn open(&mut self, call: &Call, element: Option<String>) {
        if call.opens {
            self.stack.push(element);
        }
    }

    /// `Boundary(alias, label, type)`: Mermaid's typed boundary is the
    /// element its type names; any other boundary only groups.
    fn group(&mut self, call: &Call, number: usize) {
        let typed = match call
            .argument("type", 2)
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("system") => Some(Level::System),
            Some("container") => Some(Level::Container),
            _ => None,
        };
        match typed {
            Some(level) if call.name == "Boundary" => {
                self.element(call, level, false, number);
                self.open(call, call.positional.first().cloned());
            }
            _ => self.open(call, None),
        }
    }

    /// Record an element, inside the innermost element boundary.
    fn element(&mut self, call: &Call, level: Level, database: bool, number: usize) {
        let Some(alias) = call.positional.first().filter(|a| !a.is_empty()) else {
            self.draft.problems.push(Problem::at(
                "unparsable_declaration",
                number,
                format!("`{}` names no alias", call.name),
            ));
            return;
        };
        let parent = self.stack.iter().rev().flatten().next().cloned();
        let mut element = DraftElement {
            id: alias.clone(),
            level: Some(level),
            database,
            parent,
            line: number,
            ..DraftElement::default()
        };
        for (key, value) in std::mem::take(&mut self.pending) {
            set_mapping(&mut element, &key, &value);
        }
        self.draft.element(element);
    }

    /// A relationship, an `AddProperty`, or a macro that draws and declares
    /// nothing.
    fn relationship_or_property(&mut self, call: &Call, number: usize) {
        let name = call.name.as_str();
        let (from, to, tags_at) = match name {
            "AddProperty" => {
                if let (Some(k), Some(v)) = (call.positional.first(), call.positional.get(1)) {
                    self.pending.push((k.clone(), v.clone()));
                }
                return;
            }
            "RelIndex" => (1, 2, 7),
            _ if RELATIONS.contains(&name) || name.starts_with("BiRel") => (0, 1, 6),
            _ if name.starts_with("Rel_Back") => {
                self.draft.problems.push(Problem::at(
                    "ambiguous_relationship",
                    number,
                    format!(
                        "`{name}` may reverse the dependency or only the arrow; write it as `Rel`"
                    ),
                ));
                return;
            }
            _ => return,
        };
        let (Some(a), Some(b)) = (call.positional.get(from), call.positional.get(to)) else {
            return;
        };
        let both = name.starts_with("BiRel");
        for (from, to) in [(a, b), (b, a)].into_iter().take(if both { 2 } else { 1 }) {
            let mut relation = DraftRelation::new(from.clone(), to.clone(), true, number);
            call.tag(&mut relation, tags_at);
            self.draft.relations.push(relation);
        }
    }
}

/// Apply the `muundo` directives, once every element is known.
fn apply(directives: &[Directive], draft: &mut Draft) {
    for d in directives {
        let words: Vec<&str> = d.words.iter().map(String::as_str).collect();
        match words.as_slice() {
            ["unruled", value] => match unruled_named(value) {
                Some(policy) => draft.unruled = Some(policy),
                None => draft.problems.push(Problem::at(
                    "invalid_value",
                    d.line,
                    format!("`unruled` is `allow` or `forbid`, not `{value}`"),
                )),
            },
            [word @ ("forbid" | "allow" | "require"), from, to] => draft
                .relations
                .extend(DraftRelation::of_word(word, from, to, d.line)),
            [alias, key, values @ ..] if !values.is_empty() => {
                map_element(alias, key, &values.join(","), d.line, draft)
            }
            _ => draft.problems.push(Problem::at(
                "unparsable_declaration",
                d.line,
                "a `muundo` line is `muundo <alias> <key> <values>`, `muundo <forbid|allow|require> <from> <to>` or `muundo unruled <allow|forbid>`",
            )),
        }
    }
}

/// `muundo <alias> <key> <values>`.
fn map_element(alias: &str, key: &str, values: &str, line: usize, draft: &mut Draft) {
    let Some(element) = draft.element_mut(alias) else {
        draft.problems.push(Problem::at(
            "unknown_element",
            line,
            format!("`{alias}` is mapped to code and declared nowhere"),
        ));
        return;
    };
    if !set_mapping(element, key, &split_list(values).join(",")) {
        draft.problems.push(Problem::at(
            "invalid_value",
            line,
            format!("`{key}` is not one of paths, tables, serves, modules, kind"),
        ));
    }
}

/// `Name(arg, "arg", $named="value") {`, read as written; anything else is
/// not a call.
fn parse_call(line: &str) -> Option<Call> {
    let open = line.find('(')?;
    let name = line[..open].trim();
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return None;
    }
    let (inside, rest) = balanced(&line[open + 1..])?;
    let mut call = Call {
        name: name.to_string(),
        positional: Vec::new(),
        named: Vec::new(),
        opens: rest.trim_start().starts_with('{'),
    };
    for argument in split_arguments(inside) {
        let argument = argument.trim();
        match argument.strip_prefix('$').and_then(|a| a.split_once('=')) {
            Some((key, value)) => call
                .named
                .push((key.trim().to_string(), unquote(value.trim()))),
            None => call.positional.push(unquote(argument)),
        }
    }
    Some(call)
}

/// The text up to the `)` that closes the call, and what follows it.
fn balanced(text: &str) -> Option<(&str, &str)> {
    let mut depth = 0usize;
    let mut quoted = false;
    for (i, c) in text.char_indices() {
        match c {
            '"' => quoted = !quoted,
            '(' if !quoted => depth += 1,
            ')' if !quoted && depth == 0 => return Some((&text[..i], &text[i + 1..])),
            ')' if !quoted => depth -= 1,
            _ => {}
        }
    }
    None
}

/// Arguments split at the commas outside quotes and parentheses.
fn split_arguments(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let (mut depth, mut quoted, mut start) = (0usize, false, 0);
    for (i, c) in text.char_indices() {
        match c {
            '"' => quoted = !quoted,
            '(' if !quoted => depth += 1,
            ')' if !quoted => depth = depth.saturating_sub(1),
            ',' if !quoted && depth == 0 => {
                out.push(&text[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    if !text.trim().is_empty() {
        out.push(&text[start..]);
    }
    out
}

/// A value without the quotes around it.
fn unquote(value: &str) -> String {
    value
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .unwrap_or(value)
        .to_string()
}
