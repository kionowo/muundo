//! Structurizr DSL, the C4 model's own language.
//!
//! ```text
//! workspace {
//!     model {
//!         shop = softwareSystem "Shop" {
//!             web = container "Web" {
//!                 properties {
//!                     "muundo.paths" "frontend/**"
//!                 }
//!             }
//!             db = container "Database" "" "PostgreSQL" "Database"
//!         }
//!         web -> db "reads" "" "forbidden"
//!     }
//! }
//! ```
//!
//! Code is mapped to an element by its `muundo.*` properties; the `Database`
//! tag makes a database, the `External` tag a system outside the tree, and a
//! relationship tagged `forbidden` is one that is not allowed, one tagged
//! `required` one that must exist, and one tagged `muundo_observed` was drawn
//! by muundo from the code and is not read. A relationship with a `*` end is
//! a workspace property, `"muundo.rule.1" "forbid * db"`. Views, styles
//! and deployment environments are skipped whole. A directive that brings in
//! model from elsewhere (`!include`, `!ref`, `!extend`, `!element`) is
//! refused: what it would add is not here to check.

use super::{
    set_mapping, split_list, unruled_named, Draft, DraftElement, DraftRelation, Level, Problem,
};
use std::collections::BTreeMap;

/// One lexical token.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    /// A bare word: a keyword, an identifier, `->`, `=`.
    Word(String),
    /// A quoted string, unquoted.
    Text(String),
    /// `}`
    Close,
}

impl Token {
    /// The token's text, whatever its kind; braces have none.
    fn text(&self) -> Option<&str> {
        match self {
            Token::Word(w) | Token::Text(w) => Some(w),
            _ => None,
        }
    }
}

/// One statement: the tokens before a brace or the end of a line.
#[derive(Debug, Clone)]
struct Statement {
    tokens: Vec<Token>,
    /// Whether it ends by opening a block.
    opens: bool,
    /// Whether it is a lone `}`.
    closes: bool,
    line: usize,
}

/// Where the reader is.
#[derive(Debug, Clone)]
enum Frame {
    Workspace,
    Model,
    /// Inside an element, by its full identifier.
    Element(String),
    /// A `group`: transparent, so what it holds belongs to the element
    /// around it.
    Group(Option<String>),
    /// A `properties` block of the workspace, an element or a relationship.
    Properties(Target),
    /// A relationship's own block, by index into the draft's relationships.
    Relationship(usize),
    /// A block whose content says nothing about the model: views, styles.
    Skip,
}

impl Frame {
    /// The element a statement of the model is written inside, if any: the
    /// element itself, or the one around a group.
    fn element(self) -> Option<String> {
        match self {
            Frame::Element(id) => Some(id),
            Frame::Group(within) => within,
            _ => None,
        }
    }
}

/// What a `properties` block belongs to.
#[derive(Debug, Clone)]
enum Target {
    Workspace,
    Element(String),
    Relationship(usize),
}

/// The reader's state across statements.
struct Reader<'d> {
    draft: &'d mut Draft,
    frames: Vec<Frame>,
    hierarchical: bool,
    /// Each plain identifier, to the full one it stands for; `None` when two
    /// elements share it and a plain reference would be ambiguous.
    plain: BTreeMap<String, Option<String>>,
    /// Where each relationship came from in `draft.relations`, to resolve
    /// its ends once every element is known.
    first_relation: usize,
}

/// Read a Structurizr DSL workspace into `draft`.
pub(super) fn read(text: &str, draft: &mut Draft) {
    let statements = match lex(text) {
        Ok(statements) => statements,
        Err(problem) => {
            draft.problems.push(problem);
            return;
        }
    };
    let first_relation = draft.relations.len();
    let mut reader = Reader {
        draft,
        frames: Vec::new(),
        hierarchical: false,
        plain: BTreeMap::new(),
        first_relation,
    };
    for statement in &statements {
        reader.statement(statement);
    }
    if !reader.frames.is_empty() {
        reader.draft.problems.push(Problem::whole(
            "unparsable_declaration",
            "a block is opened and never closed",
        ));
    }
    reader.resolve_relationship_ends();
}

impl Reader<'_> {
    /// Take one statement in the current frame.
    fn statement(&mut self, s: &Statement) {
        if s.closes {
            if self.frames.pop().is_none() {
                self.problem("unparsable_declaration", s.line, "a `}` closes nothing");
            }
            return;
        }
        let frame = self.frames.last().cloned();
        match frame {
            None => self.top(s),
            Some(Frame::Skip) => self.open_if(s, Frame::Skip),
            Some(Frame::Workspace) => self.workspace(s),
            Some(Frame::Properties(target)) => self.property(s, &target),
            Some(Frame::Relationship(at)) => self.relationship_body(s, at),
            Some(model) => self.model(s, model.element()),
        }
    }

    /// Push `frame` when the statement opens a block.
    fn open_if(&mut self, s: &Statement, frame: Frame) {
        if s.opens {
            self.frames.push(frame);
        }
    }

    /// Record a problem.
    fn problem(&mut self, code: &'static str, line: usize, message: impl Into<String>) {
        self.draft.problems.push(Problem::at(code, line, message));
    }

    /// Outside everything: only `workspace` belongs here.
    fn top(&mut self, s: &Statement) {
        let words = words(s);
        if words.first().map(String::as_str) != Some("workspace") {
            self.problem(
                "unparsable_declaration",
                s.line,
                "a Structurizr file opens with `workspace`",
            );
            self.open_if(s, Frame::Skip);
            return;
        }
        if words.iter().any(|w| w == "extends") {
            self.problem(
                "unsupported_directive",
                s.line,
                "`workspace extends` brings in a model that is not in this file",
            );
        }
        self.open_if(s, Frame::Workspace);
    }

    /// Inside `workspace`.
    fn workspace(&mut self, s: &Statement) {
        let words = words(s);
        let first = words.first().map(String::as_str).unwrap_or("");
        match first {
            "model" => self.open_if(s, Frame::Model),
            "properties" => self.open_if(s, Frame::Properties(Target::Workspace)),
            _ if first.starts_with('!') => self.directive(&words, s.line),
            _ => self.open_if(s, Frame::Skip),
        }
    }

    /// A `!directive`: read, ignored when it changes nothing a check reads,
    /// refused otherwise.
    fn directive(&mut self, words: &[String], line: usize) {
        let first = words.first().map(String::as_str).unwrap_or("");
        match first {
            "!identifiers" => self.identifiers(words),
            _ if BENIGN_DIRECTIVES.contains(&first) => {}
            _ => self.unsupported_directive(first, line),
        }
    }

    /// `!identifiers hierarchical` or `flat`.
    fn identifiers(&mut self, words: &[String]) {
        self.hierarchical = words.get(1).map(String::as_str) == Some("hierarchical");
    }

    /// Refuse a directive that would bring in what is not here.
    fn unsupported_directive(&mut self, directive: &str, line: usize) {
        self.problem(
            "unsupported_directive",
            line,
            format!("`{directive}` is not read: what it brings in could not be checked"),
        );
    }

    /// Inside `model`, a `group`, or an element (`within`).
    fn model(&mut self, s: &Statement, within: Option<String>) {
        let words = words(s);
        if words.iter().any(|w| w == "->") {
            return self.relationship(s, within);
        }
        let first = words.first().map(String::as_str).unwrap_or("");
        if first.starts_with('!') {
            return self.directive(&words, s.line);
        }
        if !self.model_block(s, &words, within.as_ref()) {
            self.element(s, within);
        }
    }

    /// A statement of the model that is not an element: a group, a block of
    /// properties, an element's tags, or a block to skip. Whether it was one.
    fn model_block(&mut self, s: &Statement, words: &[String], within: Option<&String>) -> bool {
        match words.first().map(String::as_str).unwrap_or("") {
            "group" | "enterprise" => self.open_if(s, Frame::Group(within.cloned())),
            "properties" => {
                let target = within.map_or(Target::Workspace, |id| Target::Element(id.clone()));
                self.open_if(s, Frame::Properties(target));
            }
            "tags" => {
                if let Some(id) = within {
                    self.tags(id, &words[1..]);
                }
            }
            "description" | "technology" | "url" | "tag" => {}
            "deploymentenvironment" | "perspectives" | "archetypes" | "views" => {
                self.open_if(s, Frame::Skip)
            }
            _ => return false,
        }
        true
    }

    /// `[id =] person|softwareSystem|container|component|element "Name" …`.
    fn element(&mut self, s: &Statement, within: Option<String>) {
        let texts: Vec<&str> = s.tokens.iter().filter_map(Token::text).collect();
        let (identifier, rest) = match texts.get(1) {
            Some(&"=") => (Some(texts[0]), &texts[2..]),
            _ => (None, &texts[..]),
        };
        let Some((&keyword, args)) = rest.split_first() else {
            return;
        };
        let Some(&(_, level, tags_at)) = ELEMENT_KEYWORDS
            .iter()
            .find(|(k, _, _)| k.eq_ignore_ascii_case(keyword))
        else {
            self.problem(
                "unsupported_statement",
                s.line,
                format!(
                    "`{keyword}` is not an element, a relationship or a block this reader knows"
                ),
            );
            self.open_if(s, Frame::Skip);
            return;
        };
        let name = args.first().copied().unwrap_or("");
        let id = self.full_id(
            identifier.unwrap_or(name),
            within.as_deref(),
            identifier.is_some(),
        );
        self.draft.element(DraftElement {
            id: id.clone(),
            level: Some(level),
            parent: within,
            line: s.line,
            ..DraftElement::default()
        });
        if let Some(tags) = args.get(tags_at) {
            let tags: Vec<String> = split_list(tags);
            self.tags(&id, &tags);
        }
        self.open_if(s, Frame::Element(id));
    }

    /// The identifier an element is recorded under, and its plain alias.
    fn full_id(&mut self, own: &str, within: Option<&str>, explicit: bool) -> String {
        let full = match within {
            Some(parent) if self.hierarchical && explicit => format!("{parent}.{own}"),
            _ => own.to_string(),
        };
        if explicit {
            self.plain
                .entry(own.to_string())
                .and_modify(|seen| {
                    if seen.as_deref() != Some(full.as_str()) {
                        *seen = None;
                    }
                })
                .or_insert_with(|| Some(full.clone()));
        }
        full
    }

    /// Apply tags to an element: `Database`, `External`.
    fn tags(&mut self, id: &str, tags: &[String]) {
        let Some(element) = self.draft.element_mut(id) else {
            return;
        };
        for tag in tags.iter().flat_map(|t| split_list(t)) {
            if tag.eq_ignore_ascii_case("database") {
                element.database = true;
            } else if tag.eq_ignore_ascii_case("external") {
                element.level = Some(Level::External);
            }
        }
    }

    /// `[id =] a -> b ["description"] ["technology"] ["tags"] [{]`, or
    /// `-> b …` inside an element, whose source is that element.
    fn relationship(&mut self, s: &Statement, within: Option<String>) {
        let texts: Vec<&str> = s.tokens.iter().filter_map(Token::text).collect();
        let arrow = texts.iter().position(|t| *t == "->").unwrap_or(0);
        let source = match arrow {
            0 => within.clone(),
            n => Some(texts[n - 1].to_string()),
        };
        let source = match source.as_deref() {
            Some("this") => within,
            _ => source,
        };
        let (Some(from), Some(to)) = (source, texts.get(arrow + 1)) else {
            self.problem(
                "unparsable_declaration",
                s.line,
                "a relationship without both ends",
            );
            return;
        };
        let to = if *to == "this" {
            from.clone()
        } else {
            to.to_string()
        };
        let mut relation = DraftRelation::new(from, to, true, s.line);
        for tag in texts
            .get(arrow + 4)
            .map(|t| split_list(t))
            .unwrap_or_default()
        {
            relation.tag(&tag);
        }
        self.draft.relations.push(relation);
        let at = self.draft.relations.len() - 1;
        self.open_if(s, Frame::Relationship(at));
    }

    /// A relationship's own block: its tags and properties.
    fn relationship_body(&mut self, s: &Statement, at: usize) {
        let words = words(s);
        match words.first().map(String::as_str) {
            Some("tags") => {
                for tag in words[1..].iter().flat_map(|t| split_list(t)) {
                    self.draft.relations[at].tag(&tag);
                }
            }
            Some("properties") => self.open_if(s, Frame::Properties(Target::Relationship(at))),
            _ => self.open_if(s, Frame::Skip),
        }
    }

    /// `"key" "value"` inside a `properties` block.
    fn property(&mut self, s: &Statement, target: &Target) {
        let texts: Vec<&str> = s.tokens.iter().filter_map(Token::text).collect();
        let (Some(&key), Some(&value)) = (texts.first(), texts.get(1)) else {
            return self.open_if(s, Frame::Skip);
        };
        match target {
            Target::Workspace if key == "muundo.unruled" => match unruled_named(value) {
                Some(policy) => self.draft.unruled = Some(policy),
                None => self.problem(
                    "invalid_value",
                    s.line,
                    format!("`muundo.unruled` is `allow` or `forbid`, not `{value}`"),
                ),
            },
            Target::Element(id) if key.starts_with("muundo.") => {
                let known = self
                    .draft
                    .element_mut(id)
                    .is_some_and(|e| set_mapping(e, key, value));
                if !known {
                    self.problem(
                        "invalid_value",
                        s.line,
                        format!("`{key}` is not a muundo property"),
                    );
                }
            }
            Target::Relationship(at) if key == "muundo.allowed" => {
                self.draft.relations[*at].allowed = !value.trim().eq_ignore_ascii_case("false");
            }
            Target::Relationship(at) if key == "muundo.required" => {
                self.draft.relations[*at].required = !value.trim().eq_ignore_ascii_case("false");
            }
            Target::Workspace if key.starts_with("muundo.rule.") => self.rule(value, s.line),
            _ => {}
        }
    }

    /// `"muundo.rule.<n>" "forbid|allow|require <from> <to>"`: a relationship
    /// an end of which is `*`, which the language has no arrow for.
    fn rule(&mut self, value: &str, line: usize) {
        let words: Vec<&str> = value.split_whitespace().collect();
        match words.as_slice() {
            [word, from, to] => match DraftRelation::of_word(word, from, to, line) {
                Some(relation) => self.draft.relations.push(relation),
                None => self.problem(
                    "invalid_value",
                    line,
                    format!("a `muundo.rule` is `forbid`, `allow` or `require`, not `{word}`"),
                ),
            },
            _ => self.problem(
                "invalid_value",
                line,
                "a `muundo.rule` is `<forbid|allow|require> <from> <to>`",
            ),
        }
    }

    /// Point every relationship end written as a plain identifier at the
    /// element it names.
    fn resolve_relationship_ends(&mut self) {
        let plain = &self.plain;
        for relation in &mut self.draft.relations[self.first_relation..] {
            for end in [&mut relation.from, &mut relation.to] {
                if let Some(Some(full)) = plain.get(end.as_str()) {
                    *end = full.clone();
                }
            }
        }
    }
}

/// The element keywords, the level each makes, and where its tags argument
/// sits after the name.
const ELEMENT_KEYWORDS: &[(&str, Level, usize)] = &[
    ("person", Level::Person, 2),
    ("softwareSystem", Level::System, 2),
    ("container", Level::Container, 3),
    ("component", Level::Component, 3),
    ("element", Level::Other, 3),
];

/// Directives that change nothing a check reads.
const BENIGN_DIRECTIVES: &[&str] = &[
    "!identifiers",
    "!impliedrelationships",
    "!docs",
    "!adrs",
    "!const",
    "!constant",
];

/// A statement's words and texts, lower-cased for keywords where they are
/// words.
fn words(s: &Statement) -> Vec<String> {
    s.tokens
        .iter()
        .filter_map(|t| match t {
            Token::Word(w) => Some(w.to_ascii_lowercase()),
            Token::Text(t) => Some(t.clone()),
            _ => None,
        })
        .collect()
}

/// Split a file into statements: a line's tokens, cut at every brace. A
/// comment is a line that starts with `#` or `//`, or a `/* … */`.
fn lex(text: &str) -> Result<Vec<Statement>, Problem> {
    let mut lexer = Lexer {
        chars: text.chars().collect(),
        at: 0,
        line: 1,
        out: Vec::new(),
        current: Vec::new(),
        line_start: true,
    };
    lexer.run()?;
    Ok(lexer.out)
}

/// The lexer's position and what it has built.
struct Lexer {
    chars: Vec<char>,
    at: usize,
    line: usize,
    out: Vec<Statement>,
    current: Vec<Token>,
    /// Whether nothing but blanks precedes the cursor on its line.
    line_start: bool,
}

impl Lexer {
    /// Walk every character.
    fn run(&mut self) -> Result<(), Problem> {
        while let Some(&c) = self.chars.get(self.at) {
            if self.blank(c) || self.comment(c)? {
                continue;
            }
            match c {
                '{' => {
                    self.end_statement(true);
                    self.at += 1;
                }
                '}' => {
                    self.end_statement(false);
                    self.push_close();
                    self.at += 1;
                }
                '"' => self.string()?,
                _ => self.word(),
            }
        }
        self.end_statement(false);
        Ok(())
    }

    /// Step over a blank, a line end, or a line continued with `\`. Whether
    /// it was one.
    fn blank(&mut self, c: char) -> bool {
        match c {
            '\n' => {
                self.end_statement(false);
                self.line += 1;
                self.line_start = true;
                self.at += 1;
            }
            '\\' if self.peek(1) == Some('\n') => {
                self.line += 1;
                self.at += 2;
            }
            c if c.is_whitespace() => self.at += 1,
            _ => return false,
        }
        true
    }

    /// Step over a comment. Whether there was one.
    fn comment(&mut self, c: char) -> Result<bool, Problem> {
        let line_comment = self.line_start && (c == '#' || (c == '/' && self.peek(1) == Some('/')));
        if line_comment {
            self.skip_line();
            return Ok(true);
        }
        if c == '/' && self.peek(1) == Some('*') {
            self.skip_block_comment()?;
            return Ok(true);
        }
        Ok(false)
    }

    /// The character `n` places ahead.
    fn peek(&self, n: usize) -> Option<char> {
        self.chars.get(self.at + n).copied()
    }

    /// End the statement being built, if it has anything in it.
    fn end_statement(&mut self, opens: bool) {
        if self.current.is_empty() && !opens {
            return;
        }
        self.out.push(Statement {
            tokens: std::mem::take(&mut self.current),
            opens,
            closes: false,
            line: self.line,
        });
    }

    /// A lone `}`.
    fn push_close(&mut self) {
        self.out.push(Statement {
            tokens: vec![Token::Close],
            opens: false,
            closes: true,
            line: self.line,
        });
    }

    /// Skip to the end of the line.
    fn skip_line(&mut self) {
        while self.chars.get(self.at).is_some_and(|&c| c != '\n') {
            self.at += 1;
        }
    }

    /// Skip a `/* … */`.
    fn skip_block_comment(&mut self) -> Result<(), Problem> {
        let start = self.line;
        self.at += 2;
        while self.at < self.chars.len() {
            if self.chars[self.at] == '*' && self.peek(1) == Some('/') {
                self.at += 2;
                return Ok(());
            }
            if self.chars[self.at] == '\n' {
                self.line += 1;
            }
            self.at += 1;
        }
        Err(Problem::at(
            "unparsable_declaration",
            start,
            "a `/*` is never closed",
        ))
    }

    /// A quoted string, `"…"` or `"""…"""`.
    fn string(&mut self) -> Result<(), Problem> {
        let start = self.line;
        let triple = self.peek(1) == Some('"') && self.peek(2) == Some('"');
        self.at += if triple { 3 } else { 1 };
        let mut value = String::new();
        while !self.closes_the_string(triple) {
            let Some(&c) = self.chars.get(self.at) else {
                return Err(Problem::at(
                    "unparsable_declaration",
                    start,
                    "a string is never closed",
                ));
            };
            self.string_char(c, triple, &mut value);
        }
        self.line_start = false;
        self.current.push(Token::Text(value));
        Ok(())
    }

    /// Whether the cursor is at the quote that closes the string, stepping
    /// past it when it is.
    fn closes_the_string(&mut self, triple: bool) -> bool {
        let quote = |n| self.peek(n) == Some('"');
        let closes = if triple {
            quote(0) && quote(1) && quote(2)
        } else {
            quote(0)
        };
        if closes {
            self.at += if triple { 3 } else { 1 };
        }
        closes
    }

    /// One character of a string: an escape in a plain one, a line end
    /// counted, anything else as it is.
    fn string_char(&mut self, c: char, triple: bool, value: &mut String) {
        let escaped = (c == '\\' && !triple).then(|| self.peek(1)).flatten();
        if let Some(next) = escaped {
            value.push(next);
            self.at += 2;
            return;
        }
        if c == '\n' {
            self.line += 1;
        }
        value.push(c);
        self.at += 1;
    }

    /// A bare word, up to a blank, a brace or a quote.
    fn word(&mut self) {
        let start = self.at;
        while self
            .chars
            .get(self.at)
            .is_some_and(|&c| !c.is_whitespace() && !matches!(c, '{' | '}' | '"'))
        {
            self.at += 1;
        }
        self.line_start = false;
        self.current
            .push(Token::Word(self.chars[start..self.at].iter().collect()));
    }
}
