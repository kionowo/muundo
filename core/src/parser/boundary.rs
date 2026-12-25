//! The contracts a file names with the world outside it.
//!
//! An HTTP route is a string both ends of a wire agree on. That makes it the
//! one thing in a codebase that survives being rewritten in another language:
//! `@GET("users/{id}")` in Kotlin and `get('/users/${id}')` in ArkTS are the
//! same fact, and neither the class around them nor the method holding them
//! kept its name.
//!
//! Measured on a real Android application and its HarmonyOS port: **9 % of
//! class names and 16 % of method names survived**, and the routes matched.
//! That is what this family is for.
//!
//! # Only with a verb
//!
//! A literal becomes a route here **only when the call or annotation around it
//! names an HTTP method**. Never from its own shape.
//!
//! That is a deliberate loss. It gives up routes built by concatenation, and
//! routes passed through a variable. What it buys is the absence of guesses:
//! `getColumnIndex("count")`, `"/data/"` in a doc comment and a file path all
//! stay out, and a consumer can treat every row here as a fact. A tool whose
//! value is that it does not invent cannot afford a wide net — one invention
//! and the reader stops trusting the other forty rows.

use crate::models::{BoundaryContract, BoundaryKind};
use crate::parser::parents::Up;
use std::collections::BTreeMap;

/// The methods that make a neighbouring literal a route.
///
/// `request` and `fetch` are here because a generic client is how most
/// TypeScript reaches a server; the method is then unknown, which the row
/// says rather than hides.
const VERBS: &[(&str, Option<&str>)] = &[
    ("get", Some("GET")),
    ("post", Some("POST")),
    ("put", Some("PUT")),
    ("delete", Some("DELETE")),
    ("patch", Some("PATCH")),
    ("head", Some("HEAD")),
    ("options", Some("OPTIONS")),
    ("request", None),
    ("fetch", None),
];

/// Extensions that make a literal a file, not a route.
const FILE_SUFFIXES: &[&str] = &[
    ".ts",
    ".ets",
    ".kt",
    ".kts",
    ".java",
    ".js",
    ".json",
    ".xml",
    ".png",
    ".jpg",
    ".svg",
    ".html",
    ".css",
    ".md",
    ".yaml",
    ".yml",
    ".toml",
    ".gradle",
    ".properties",
    ".so",
    ".hap",
];

/// Prefixes of a path on a disk rather than a path on a server.
const LOCAL_PREFIXES: &[&str] = &[
    "./",
    "../",
    "/usr/",
    "/etc/",
    "/tmp/",
    "/var/",
    "/home/",
    "/opt/",
    "/data/data/",
    "c:/",
];

/// Every boundary contract this file names.
pub fn extract(
    tree: &tree_sitter::Tree,
    source: &str,
    file_path: &str,
    out: &mut Vec<BoundaryContract>,
) {
    // The names a file gives its own constants, so an interpolated one can be
    // read. Without this, `CREATE TABLE ${TABLE_USERS}` names no table — and a
    // side whose tables are all behind constants looks like a side with no
    // tables, which turns every table on the OTHER side into a false finding.
    let constants = file_constants(tree, source);

    let mut cursor = tree.walk();
    let mut stack = vec![tree.root_node()];
    while let Some(node) = stack.pop() {
        contracts_at(node, source, file_path, &constants, out);
        for child in node.children(&mut cursor) {
            stack.push(child);
        }
    }
    sort_and_dedup(out);
}

/// Every contract this one node states.
fn contracts_at(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    constants: &BTreeMap<String, String>,
    out: &mut Vec<BoundaryContract>,
) {
    let line = node.start_position().row as u32 + 1;
    let table = |value: String| BoundaryContract {
        kind: BoundaryKind::DatabaseTable,
        method: None,
        value,
        file_path: file_path.to_string(),
        line_number: line,
    };

    if is_string_like(node.kind()) && !is_a_piece_of_a_string(node) {
        if let Some(contract) = contract_at(node, source, file_path) {
            out.push(contract);
        }
        // A constant whose own name says it holds a table name IS a table
        // declaration, called or not. The port of one real pair declares two
        // of its full-text tables and queries neither; "declared and unused"
        // is a different thing from "missing", and reporting the second would
        // be wrong.
        if let Some(name) = constant_naming_a_table(node, source) {
            out.push(table(name));
        }
        if let Some(name) = declared_table(node, source) {
            out.push(table(name));
        }
        let literal = resolve(&unquote(node_text(node, source)), constants);
        tables_in(&literal, file_path, node, out);
    }

    // A table named by an IDENTIFIER rather than a literal. HarmonyOS's
    // relational store takes the name as an argument, so there is no string
    // here to find.
    if let Some(name) = predicate_table(node, source, constants) {
        out.push(table(name));
    }
}

/// Is this string node a PIECE of an enclosing string — a template's
/// fragment, a literal's content?
///
/// The enclosing literal is read whole, placeholders included. Its pieces
/// read alone are not what anyone wrote: `/orders/${id}/items` is the route
/// `orders/{}/items`, and its fragments `/orders/` and `/items` used to be
/// published beside it as two routes nobody declared.
fn is_a_piece_of_a_string(node: tree_sitter::Node) -> bool {
    node.up()
        .is_some_and(|parent| is_string_like(parent.kind()))
}

/// One row per contract, in a stable order.
fn sort_and_dedup(out: &mut Vec<BoundaryContract>) {
    out.sort_by(|a, b| {
        a.value
            .cmp(&b.value)
            .then(a.line_number.cmp(&b.line_number))
    });
    out.dedup_by(|a, b| {
        a.kind == b.kind
            && a.value == b.value
            && a.method == b.method
            && a.line_number == b.line_number
    });
}

/// The constants of this file, by bare name.
///
/// `const NAME = "value"` and `static readonly NAME = "value"` alike: the
/// second pair this was run against holds every table name as a class field,
/// where the first held them as file constants. Only a literal value is taken
/// — this exists to read a name, not to evaluate a program.
pub fn file_constants(tree: &tree_sitter::Tree, source: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let mut cursor = tree.walk();
    let mut stack = vec![tree.root_node()];
    while let Some(node) = stack.pop() {
        if let Some((bare, owner, literal)) = constant_at(node, source) {
            // Under the name of the class or object holding it, as well as its
            // bare name. `DbTableConst.BOOKMARKS_TABLE` is how another file
            // refers to it, and a qualified name cannot collide.
            if let Some(owner) = owner {
                out.insert(format!("{owner}.{bare}"), literal.clone());
            }
            out.insert(bare, literal);
        }
        for child in node.children(&mut cursor) {
            stack.push(child);
        }
    }
    out
}

/// The `NAME = "value"` this node is, as (name, owning type, value).
fn constant_at(node: tree_sitter::Node, source: &str) -> Option<(String, Option<String>, String)> {
    if !is_binding_kind(node.kind()) {
        return None;
    }
    let name = node.child_by_field_name("name")?;
    let value = node.child_by_field_name("value")?;
    if !is_string_like(value.kind()) {
        return None;
    }
    let literal = unquote(node_text(value, source));
    if literal.is_empty() || literal.contains("${") {
        return None;
    }
    Some((
        node_text(name, source).to_string(),
        enclosing_type_name(node, source),
        literal,
    ))
}

/// Is this node kind one that binds a name to a value?
fn is_binding_kind(kind: &str) -> bool {
    kind.contains("declarator") || kind.contains("property") || kind.contains("field")
}

/// Callers that take a table name as their argument.
const TABLE_ARGUMENT_CALLS: &[&str] = &["rdbpredicates", "predicates", "querysql", "table"];

/// The table this call names, if it is one that takes a table name.
///
/// Resolved against the file's own constants where it can be, and carried
/// UNRESOLVED where it cannot — a later pass sees every file.
fn predicate_table(
    node: tree_sitter::Node,
    source: &str,
    constants: &BTreeMap<String, String>,
) -> Option<String> {
    if !node.kind().contains("arguments") {
        return None;
    }
    let parent = node.up()?;
    let head = head_text(parent, node, source);
    let callee = head
        .trim_end()
        .rsplit(['.', ' ', '\t', '\n', '('])
        .next()?
        .to_ascii_lowercase();
    let reference = first_argument_identifier(node_text(node, source))?;
    // Either the CALLEE says the argument is a table, or the ARGUMENT says so
    // itself. The second matters because the relational store takes the table
    // as the first argument of a dozen methods, and listing them all is a list
    // that goes stale. A developer who writes `DbTableConst.X_TABLE` has
    // already said what it is, in their own words.
    if !TABLE_ARGUMENT_CALLS.contains(&callee.as_str()) && !names_a_table(&reference) {
        return None;
    }
    let bare = reference.rsplit('.').next().unwrap_or(&reference);
    Some(
        match constants.get(&reference).or_else(|| constants.get(bare)) {
            Some(value) => value.to_ascii_lowercase(),
            None => format!("${{{reference}}}"),
        },
    )
}

/// The first argument, when it is a bare identifier or a dotted path.
///
/// A string argument is already read by the SQL path, so it is left alone.
fn first_argument_identifier(inner: &str) -> Option<String> {
    let reference = inner
        .trim_start_matches('(')
        .trim_end_matches(')')
        .split(',')
        .next()?
        .trim();
    let usable = !reference.is_empty()
        && !reference.starts_with(['"', '\'', '`'])
        && reference
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.');
    usable.then(|| reference.to_string())
}

/// The table this literal is, when the constant holding it says so.
///
/// `const BOOKMARKS_TABLE = "bookmarks"` and
/// `DbTableConst.KNOWLEDGE_FTS_TABLE = "chinese_knowledge_fts"` alike.
fn constant_naming_a_table(node: tree_sitter::Node, source: &str) -> Option<String> {
    let parent = node.up()?;
    let kind = parent.kind();
    if !(kind.contains("declarator") || kind.contains("property") || kind.contains("field")) {
        return None;
    }
    let name = parent.child_by_field_name("name")?;
    let value = parent.child_by_field_name("value")?;
    if value.id() != node.id() {
        return None;
    }
    let bare = node_text(name, source);
    let owner = enclosing_type_name(parent, source).unwrap_or_default();
    let reference = if owner.is_empty() {
        bare.to_string()
    } else {
        format!("{owner}.{bare}")
    };
    if !names_a_table(&reference) {
        return None;
    }
    let literal = unquote(node_text(node, source));
    (!literal.is_empty() && !literal.contains("${")).then(|| literal.to_ascii_lowercase())
}

/// Does this reference say, in its own name, that it holds a table name?
///
/// `DbTableConst.BOOKMARKS_TABLE`, `Tables.USERS`, `TABLE_USERS`. The
/// developer declared it; nothing here is inferred from a type this parser
/// does not have.
fn names_a_table(reference: &str) -> bool {
    let lower = reference.to_ascii_lowercase();
    let (owner, bare) = match lower.rsplit_once('.') {
        Some((o, b)) => (o, b),
        None => ("", lower.as_str()),
    };
    // The BARE name has to say it. A container called `DbTableConst` is
    // suggestive and not enough: one real port keeps other things in there
    // too, and `DbTableConst.SOMETHING_ELSE = "not a table"` was read as a
    // table on the strength of its neighbours.
    let _ = owner;
    bare.ends_with("_table") || bare.starts_with("table_") || bare.ends_with("_table_name")
}

/// The class, object or struct this node sits in.
fn enclosing_type_name(node: tree_sitter::Node, source: &str) -> Option<String> {
    let mut current = node;
    for _ in 0..4 {
        let parent = current.up()?;
        let kind = parent.kind();
        if kind.contains("class") || kind.contains("object") || kind.contains("struct") {
            if let Some(name) = parent.child_by_field_name("name") {
                return Some(node_text(name, source).to_string());
            }
        }
        current = parent;
    }
    None
}

/// Does this value still carry a name nobody has resolved?
///
/// A contract in this state is NOT published. It is carried through the
/// per-file pass so a later one, which can see every file, may finish it —
/// and dropped if that pass cannot either. Half a name would match nothing
/// and read as a gap on every comparison.
pub fn is_unresolved(value: &str) -> bool {
    value.contains("${")
}

/// `${NAME}` replaced by what this file called `NAME`.
///
/// A qualified reference resolves on its LAST segment: the second pair writes
/// `${SearchHistoryLocalDataSourceImpl.TABLE_NAME}`, and insisting on the whole
/// path would leave that side naming no tables at all — which turns every table
/// on the other side into a false finding.
///
/// A placeholder with no constant behind it is left exactly as it was, so a
/// caller can see that the name was not resolved rather than read a half-name.
fn resolve(literal: &str, constants: &BTreeMap<String, String>) -> String {
    if !literal.contains("${") {
        return literal.to_string();
    }
    let mut out = String::with_capacity(literal.len());
    let mut rest = literal;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let reference = after[..end].trim();
        let bare = reference.rsplit('.').next().unwrap_or(reference);
        match constants.get(bare) {
            Some(value) => out.push_str(value),
            // Left as written, so a reader sees it was not resolved.
            None => out.push_str(&rest[start..start + 2 + end + 1]),
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

/// The table an entity declaration names, if this literal is one.
///
/// Both sides of a port declare it the same way once you know where to look:
///
/// ```text
/// Android, Room        @Entity(tableName = "carts")
/// HarmonyOS, an ORM    @Table({ name: "carts" })
/// ```
///
/// An annotation with a named string argument — the same class of evidence as
/// Retrofit's route, and just as unambiguous. It matters because the second
/// pair this was run against writes no SQL at all on the HarmonyOS side: it
/// uses an ORM, so a SQL-only reader saw no tables there and reported every
/// table on the Android side as missing.
fn declared_table(node: tree_sitter::Node, source: &str) -> Option<String> {
    let mut current = node;
    for _ in 0..6 {
        let parent = current.up()?;
        if is_annotation_kind(parent.kind()) {
            let head = head_text(parent, node, source).to_ascii_lowercase();
            let is_entity = head.contains("@entity") || head.contains("@table");
            // `tableName =` and `name:` alike; `@Table({ name: "x" })` and
            // `@Entity(tableName = "x")`.
            let names_it = head.contains("name");
            if is_entity && names_it {
                // Lowercased, as every other table name here is: SQL does
                // not tell `Carts` from `carts`, and a comparison must not.
                let literal = unquote(node_text(node, source));
                return first_identifier(&format!(" {literal}")).map(|n| n.to_ascii_lowercase());
            }
            return None;
        }
        current = parent;
    }
    None
}

/// The tables a SQL statement names.
///
/// Two rules, and both came from a false answer on real code. A first version
/// read any keyword inside any string literal and reported eleven tables of
/// which ten were prose — `for`, `flow`, `delegate`, `queue` — because a log
/// message IS a string literal, and English is full of `update`, `from` and
/// `delete`.
///
/// So: the keyword must be **UPPERCASE**, which is how SQL is written and
/// prose is not; and it must be **corroborated by the rest of the statement**
/// — a `FROM` needs a `SELECT` or a `DELETE`, an `UPDATE` needs a `SET`. Both,
/// not either.
fn tables_in(
    literal: &str,
    file_path: &str,
    node: tree_sitter::Node,
    out: &mut Vec<BoundaryContract>,
) {
    /// (keyword, a word the rest of the statement must also contain)
    const KEYWORDS: &[(&str, Option<&str>)] = &[
        ("CREATE TABLE IF NOT EXISTS", None),
        ("CREATE TABLE", None),
        ("INSERT INTO", Some("VALUES")),
        ("DELETE FROM", Some("WHERE")),
        ("UPDATE", Some("SET")),
        ("FROM", Some("SELECT")),
        ("JOIN", Some("SELECT")),
    ];
    for (keyword, needs) in KEYWORDS {
        if needs.is_some_and(|w| !literal.contains(w)) {
            continue;
        }
        let mut at = 0;
        while let Some(found) = literal[at..].find(keyword) {
            let after = at + found + keyword.len();
            at = after;
            // The keyword must be a word, not the tail of one.
            let before = literal[..at - keyword.len()].chars().next_back();
            if before.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_') {
                continue;
            }
            let rest = literal[after..].trim_start();
            // A name nobody has resolved yet is carried, not dropped: a later
            // pass sees every file and may finish it. `is_unresolved` marks it
            // so nothing publishes a half-name.
            let name = if rest.starts_with("${") {
                rest.split('}').next().map(|head| format!("{head}}}"))
            } else {
                first_identifier(&literal[after..]).map(|n| n.to_ascii_lowercase())
            };
            if let Some(value) = name {
                out.push(BoundaryContract {
                    kind: BoundaryKind::DatabaseTable,
                    method: None,
                    value,
                    file_path: file_path.to_string(),
                    line_number: node.start_position().row as u32 + 1,
                });
            }
        }
    }
}

/// Words that are SQL, never a table name.
///
/// `CREATE TABLE IF NOT EXISTS users` matches both `create table if not
/// exists` and `create table`, and the shorter one reads `if` as the table.
const SQL_RESERVED: &[&str] = &[
    "if", "not", "exists", "select", "where", "set", "values", "table", "into", "from", "join",
    "on", "as", "and", "or", "order", "group", "by", "limit", "distinct",
];

/// The identifier a SQL keyword is followed by, if it is followed by one.
fn first_identifier(rest: &str) -> Option<String> {
    let trimmed = rest.trim_start_matches([' ', '\t', '\n', '\r', '`', '"', '\'']);
    if trimmed.len() == rest.len() {
        // No separator at all: `fromage` is not `from age`.
        return None;
    }
    let word: String = trimmed
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();
    // One character is a SQL alias (`FROM users u`), not a table.
    let lower = word.to_ascii_lowercase();
    let plausible = word.len() >= 2
        && word.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
        && !SQL_RESERVED.contains(&lower.as_str());
    plausible.then_some(word)
}

/// Is this node kind one of the many spellings of a string literal?
fn is_string_like(kind: &str) -> bool {
    // `string_literal` (Kotlin, Java, Rust), `string` (JS/TS, Python),
    // `template_string` (JS/TS), `interpreted_string_literal` (Go),
    // `line_string_literal` (Kotlin).
    kind.contains("string") || kind == "string" || kind == "raw_string_literal"
}

/// The contract this literal states, if any.
fn contract_at(node: tree_sitter::Node, source: &str, file_path: &str) -> Option<BoundaryContract> {
    let raw = node_text(node, source);
    let literal = unquote(raw);
    if literal.is_empty() || literal.len() > 200 {
        return None;
    }
    let (method, verb_source) = enclosing_verb(node, source)?;
    // After a bare method call the literal must also look like a path, or a
    // Map lookup passes for a route.
    if verb_source == VerbSource::Call && !looks_like_a_path(&literal) {
        return None;
    }
    let value = normalise_route(&literal)?;
    Some(BoundaryContract {
        kind: BoundaryKind::HttpRoute,
        method,
        value,
        file_path: file_path.to_string(),
        line_number: node.start_position().row as u32 + 1,
    })
}

/// Where a verb was found, which decides how much the literal must look like a
/// route.
///
/// An annotation is unambiguous: `@GET`, `@POST` and `#[get(...)]` exist for
/// routing and nothing else, so `@GET("users")` is a route even though
/// `users` has no slash in it.
///
/// A method call is not. `.get(…)` is a Map, a Set, a URLSearchParams and a
/// cache as often as it is HTTP — `this.configs.get('default')` was read as a
/// route until this distinction existed. There, the literal must ALSO look
/// like a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VerbSource {
    Annotation,
    Call,
}

/// The HTTP method named by the call or annotation this literal sits in.
///
/// The method is `None` for a verb that names none — `request(…)`, `fetch(…)`
/// — which is different from the whole result being `None`, meaning no verb at
/// all and therefore not a route.
fn enclosing_verb(node: tree_sitter::Node, source: &str) -> Option<(Option<String>, VerbSource)> {
    // Four levels is enough for `client.api.get("…")` and for an annotation
    // wrapping its argument list; beyond that the neighbourhood stops being
    // evidence about this literal.
    let mut current = node;
    let mut in_annotation = false;
    for _ in 0..4 {
        let parent = current.up()?;
        // Decided by node kind, not by a character. Kotlin nests the literal
        // under `constructor_invocation` INSIDE `annotation`, so the text
        // before the verb is `GET(` with the `@` a level up and out of reach —
        // and `@GET("users")` read as a bare call, which then demanded a slash
        // that a Retrofit relative path does not have.
        if is_annotation_kind(parent.kind()) {
            in_annotation = true;
        }
        let head = head_text(parent, current, source);
        if let Some((method, source_kind)) = verb_in(head) {
            // The verb is found at `constructor_invocation`, one level BELOW
            // the `annotation` that carries the `@`. So the answer is not
            // known until the rest of the chain has been looked at.
            let source_kind = if in_annotation || has_annotation_ancestor(parent) {
                VerbSource::Annotation
            } else {
                source_kind
            };
            return Some((method, source_kind));
        }
        current = parent;
    }
    None
}

/// Is this node an annotation, a decorator or an attribute?
///
/// Every language spells it differently — Kotlin and Java `annotation`, Rust
/// `attribute_item`, Python `decorator`, C# `attribute` — and all of them mean
/// the same thing here: whatever verb is inside was written for routing.
/// Does an annotation sit just above `node`?
fn has_annotation_ancestor(node: tree_sitter::Node) -> bool {
    let mut current = node;
    // Two levels: an annotation wraps its invocation, and nothing more.
    for _ in 0..2 {
        let Some(parent) = current.up() else {
            return false;
        };
        if is_annotation_kind(parent.kind()) {
            return true;
        }
        current = parent;
    }
    false
}

/// Is this node an annotation, a decorator or an attribute?
///
/// Every language spells it differently — Kotlin and Java `annotation`, Rust
/// `attribute_item`, Python `decorator`, C# `attribute` — and all of them mean
/// the same thing here: whatever verb is inside was written for routing.
fn is_annotation_kind(kind: &str) -> bool {
    kind.contains("annotation") || kind.contains("attribute") || kind.contains("decorator")
}

/// The text of `parent` up to where `child` begins — the callee, the
/// annotation name, whatever introduces the literal.
fn head_text<'a>(parent: tree_sitter::Node, child: tree_sitter::Node, source: &'a str) -> &'a str {
    let start = parent.start_byte().min(source.len());
    let end = child.start_byte().min(source.len());
    if start >= end {
        return "";
    }
    source.get(start..end).unwrap_or("")
}

/// The verb at the END of `head`, if any.
///
/// The end, because `getColumnIndex(` ends in `Index(` and must not read as a
/// `get`, while `client.get(` and `@GET(` do.
fn verb_in(head: &str) -> Option<(Option<String>, VerbSource)> {
    let trimmed = head.trim_end();
    let trimmed = trimmed.strip_suffix('(').unwrap_or(trimmed).trim_end();
    // `.get<PaginatedUsers>('/users')` — a generic argument list sits between
    // the verb and the parenthesis, and without this the verb is invisible.
    let trimmed = match trimmed.strip_suffix('>') {
        Some(rest) => match rest.rfind('<') {
            Some(open) => rest[..open].trim_end(),
            None => trimmed,
        },
        None => trimmed,
    };
    let word: String = trimmed
        .chars()
        .rev()
        .take_while(|c| c.is_ascii_alphanumeric())
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    if word.is_empty() {
        return None;
    }
    // The character before the word must introduce it — `.`, `@`, `:` or
    // whitespace — so `getColumnIndex` cannot contribute its trailing `Index`
    // and `doPost` cannot contribute `Post`.
    let before = trimmed[..trimmed.len() - word.len()].chars().next_back();
    if !matches!(
        before,
        None | Some('.')
            | Some('@')
            | Some(':')
            | Some(' ')
            | Some('\t')
            | Some('\n')
            | Some('(')
            | Some(',')
    ) {
        return None;
    }
    let source = if before == Some('@') || trimmed.ends_with("#[") {
        VerbSource::Annotation
    } else {
        VerbSource::Call
    };
    let lower = word.to_ascii_lowercase();
    VERBS
        .iter()
        .find(|(v, _)| *v == lower)
        .map(|(_, m)| (m.map(str::to_string), source))
}

/// Does this literal carry the shape of a path?
///
/// A slash or a placeholder. Required after a bare `.get(…)`, not after an
/// annotation — see [`VerbSource`].
fn looks_like_a_path(literal: &str) -> bool {
    literal.contains('/')
        || literal.contains('{')
        || literal.contains('<')
        || literal.starts_with(':')
}

/// A route as both sides would have to write it, or `None` when the literal is
/// not one.
///
/// `https://api.example.com/v1/users/{id}` and `/v1/users/${userId}` both
/// become `v1/users/{}` — the host is not shared between two ports, and the
/// name inside a placeholder never is.
pub fn normalise_route(literal: &str) -> Option<String> {
    let lower = literal.trim();
    if lower.is_empty() {
        return None;
    }
    let lowered = lower.to_ascii_lowercase();
    if LOCAL_PREFIXES.iter().any(|p| lowered.starts_with(p))
        || FILE_SUFFIXES.iter().any(|s| lowered.ends_with(s))
    {
        return None;
    }
    // Drop scheme and host.
    let path = match lower.split_once("://") {
        Some((_, rest)) => match rest.split_once('/') {
            Some((_, p)) => p,
            None => return None,
        },
        None => lower,
    };
    let path = path.split(['?', '#']).next().unwrap_or(path);
    let segments: Vec<String> = path
        .split('/')
        .filter(|s| !s.is_empty())
        .map(normalise_segment)
        .collect::<Option<Vec<_>>>()?;
    if segments.is_empty() {
        return None;
    }
    Some(segments.join("/"))
}

/// `{id}`, `${id}`, `:id`, `<id>` — four spellings of the same hole.
fn is_placeholder(s: &str) -> bool {
    // A template literal writes the hole as `${id}`; the rest write it bare.
    let s = s.strip_prefix('$').unwrap_or(s);
    let wrapped = |open: char, close: char| s.starts_with(open) && s.ends_with(close);
    wrapped('{', '}') || wrapped('<', '>') || s.starts_with(':')
}

/// Letters, digits and the punctuation a URL allows in one segment.
fn is_plain_segment(s: &str) -> bool {
    s.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '~'))
}

/// One path segment, with a placeholder reduced to `{}`.
///
/// Two different rules, kept apart. A placeholder's NAME is not part of the
/// contract, so every spelling of a hole becomes `{}`. A literal segment IS the
/// contract, and it keeps its case: a URL path is case-sensitive, so `/Users`
/// and `/users` are two routes a server may answer differently. Lowercasing
/// them made a port that answered only one of the two look as if it answered
/// both, and the omission disappeared from the comparison.
fn normalise_segment(segment: &str) -> Option<String> {
    let s = segment.trim();
    if s.is_empty() || s.len() > 64 {
        return None;
    }
    if is_placeholder(s) {
        return Some("{}".to_string());
    }
    is_plain_segment(s).then(|| s.to_string())
}

/// The contents of a string literal, without the quotes the language uses.
fn unquote(raw: &str) -> String {
    let trimmed = raw.trim();
    let trimmed = trimmed
        .strip_prefix("\"\"\"")
        .and_then(|s| s.strip_suffix("\"\"\""))
        .unwrap_or(trimmed);
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 2 {
        let first = bytes[0] as char;
        let last = bytes[bytes.len() - 1] as char;
        if (first == '"' || first == '\'' || first == '`') && first == last {
            return trimmed[1..trimmed.len() - 1].to_string();
        }
    }
    trimmed.to_string()
}

/// The source text this node spans.
fn node_text<'a>(node: tree_sitter::Node, source: &'a str) -> &'a str {
    source.get(node.start_byte()..node.end_byte()).unwrap_or("")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_two_spellings_of_one_route_meet() {
        // The pair this family exists for: Retrofit on the Android side,
        // a template literal on the HarmonyOS side.
        assert_eq!(
            normalise_route("users/{id}").unwrap(),
            normalise_route("/users/${userId}").unwrap()
        );
        assert_eq!(normalise_route("users/{id}").unwrap(), "users/{}");
    }

    #[test]
    fn the_host_is_not_part_of_the_contract() {
        // Two ports of one application talk to the same API through different
        // base URLs — or one hard-codes it and the other configures it.
        assert_eq!(
            normalise_route("https://api.example.com/v1/users").unwrap(),
            normalise_route("/v1/users").unwrap()
        );
    }

    #[test]
    fn a_query_string_is_not_part_of_the_path() {
        assert_eq!(normalise_route("users?page=2").unwrap(), "users");
    }

    #[test]
    fn a_file_is_not_a_route() {
        for s in [
            "./config.json",
            "../src/main.ts",
            "/usr/share/data",
            "assets/logo.png",
            "app/build.gradle",
        ] {
            assert!(normalise_route(s).is_none(), "{s} read as a route");
        }
    }

    #[test]
    fn a_verb_must_introduce_the_literal() {
        // `getColumnIndex("count")` is the false positive this rule exists for:
        // it ends in `Index(`, and a substring search for `get` would take it.
        assert!(verb_in("getColumnIndex(").is_none());
        assert!(verb_in("doPost(").is_none());
        assert_eq!(
            verb_in("client.get("),
            Some((Some("GET".into()), VerbSource::Call))
        );
        assert_eq!(
            verb_in("@GET("),
            Some((Some("GET".into()), VerbSource::Annotation))
        );
        assert_eq!(
            verb_in("this.http.request("),
            Some((None, VerbSource::Call))
        );
        // A generic argument list between the verb and the parenthesis.
        assert_eq!(
            verb_in("client.get<PaginatedUsers>("),
            Some((Some("GET".into()), VerbSource::Call))
        );
    }

    #[test]
    fn a_literal_segment_keeps_its_case() {
        // A URL path is case-sensitive. Lowercasing it merged `/Users` with
        // `/users`, so a port answering only one of them looked complete.
        assert_eq!(normalise_route("/v1/Users").unwrap(), "v1/Users");
        assert_ne!(
            normalise_route("/v1/Users").unwrap(),
            normalise_route("/v1/users").unwrap()
        );
        // The host is still dropped whatever its case, and a placeholder still
        // reduces to `{}` whatever the case of its name.
        assert_eq!(
            normalise_route("HTTPS://API.Example.com/v1/Orders/{OrderId}").unwrap(),
            "v1/Orders/{}"
        );
        assert_eq!(
            normalise_route("orders/{OrderId}").unwrap(),
            normalise_route("orders/:orderid").unwrap()
        );
        // A file is still not a route, whatever the case of its extension.
        assert!(normalise_route("assets/Logo.PNG").is_none());
    }

    #[test]
    fn routes_that_differ_only_in_case_are_extracted_as_two() {
        let found = routes(
            crate::parser::Language::Kotlin,
            r#"
            interface Api {
                @GET("v1/Users")
                fun upper(): Call<Unit>
                @GET("v1/users")
                fun lower(): Call<Unit>
            }
            "#,
        );
        assert_eq!(
            found,
            vec![
                (Some("GET".to_string()), "v1/Users".to_string()),
                (Some("GET".to_string()), "v1/users".to_string()),
            ]
        );
    }

    #[test]
    fn placeholders_of_every_spelling_reduce_to_one() {
        for s in ["users/{id}", "users/:id", "users/${id}", "users/<id>"] {
            assert_eq!(normalise_route(s).unwrap(), "users/{}", "{s}");
        }
    }

    fn routes(language: crate::parser::Language, source: &str) -> Vec<(Option<String>, String)> {
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(language.grammar()).unwrap();
        let tree = parser.parse(source, None).unwrap();
        let mut out = Vec::new();
        extract(&tree, source, "f", &mut out);
        out.into_iter().map(|c| (c.method, c.value)).collect()
    }

    #[test]
    fn retrofit_annotations_are_read() {
        use crate::parser::Language;
        let src = r#"
interface UserApi {
    @GET("users")
    suspend fun list(): List<User>

    @DELETE("users/{id}")
    suspend fun remove(@Path("id") id: String)

    @POST("analytics/events/batch")
    suspend fun upload(@Body request: BatchRequest)
}
"#;
        let found = routes(Language::Kotlin, src);
        assert!(
            found.contains(&(Some("GET".into()), "users".into())),
            "{found:?}"
        );
        assert!(
            found.contains(&(Some("DELETE".into()), "users/{}".into())),
            "{found:?}"
        );
        assert!(
            found.contains(&(Some("POST".into()), "analytics/events/batch".into())),
            "{found:?}"
        );
        // `@Path("id")` names no route and must not appear.
        assert!(!found.iter().any(|(_, v)| v == "id"), "{found:?}");
    }

    #[test]
    fn an_arkts_client_call_is_read_and_a_column_lookup_is_not() {
        use crate::parser::Language;
        let src = r#"
class UserApi {
  async remove(id: string): Promise<void> {
    await this.http.delete('/users/{id}');
  }
  async list(): Promise<User[]> {
    return this.http.get('/users');
  }
  count(cursor: Cursor): number {
    return cursor.getColumnIndex('count');
  }
}
"#;
        let found = routes(Language::ArkTs, src);
        assert!(
            found.contains(&(Some("DELETE".into()), "users/{}".into())),
            "{found:?}"
        );
        assert!(
            found.contains(&(Some("GET".into()), "users".into())),
            "{found:?}"
        );
        assert!(
            !found.iter().any(|(_, v)| v == "count"),
            "a column lookup was read as a route: {found:?}"
        );
    }

    fn tables(language: crate::parser::Language, source: &str) -> Vec<String> {
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(language.grammar()).unwrap();
        let tree = parser.parse(source, None).unwrap();
        let mut out = Vec::new();
        extract(&tree, source, "f", &mut out);
        let mut names: Vec<String> = out
            .into_iter()
            .filter(|c| c.kind == BoundaryKind::DatabaseTable)
            .map(|c| c.value)
            .collect();
        names.sort();
        names.dedup();
        names
    }

    #[test]
    fn a_table_behind_a_constant_is_still_named() {
        // The case this whole constant-resolution exists for. The HarmonyOS
        // side writes every table name as `${TABLE_X}`; without resolving it,
        // that side looks like a side with NO tables, and every table on the
        // Android side becomes a false finding.
        use crate::parser::Language;
        let src = r#"
const TABLE_USERS = 'users';
const COL_ID = 'id';
const SQL_CREATE = `
  CREATE TABLE IF NOT EXISTS ${TABLE_USERS} (
    ${COL_ID} INTEGER PRIMARY KEY
  )
`;
"#;
        assert_eq!(tables(Language::ArkTs, src), vec!["users".to_string()]);
    }

    #[test]
    fn a_table_behind_a_static_class_field_is_still_named() {
        // The second pair holds every table name this way, where the first
        // held them as file constants. Without both, a side names no tables —
        // and a side with no tables turns every table on the other side into a
        // false finding.
        use crate::parser::Language;
        let src = r#"
class SearchHistoryLocalDataSourceImpl {
  private static readonly TABLE_NAME: string = "search_history";
  query(): string {
    return `SELECT * FROM ${SearchHistoryLocalDataSourceImpl.TABLE_NAME} WHERE x = 1`;
  }
}
"#;
        assert_eq!(
            tables(Language::ArkTs, src),
            vec!["search_history".to_string()]
        );
    }

    #[test]
    fn room_queries_name_their_tables() {
        use crate::parser::Language;
        let src = r#"
@Dao
interface AnalyticsEventDao {
    @Query("SELECT * FROM analytics_events WHERE uploaded = 0")
    suspend fun pending(): List<AnalyticsEventEntity>

    @Query("DELETE FROM analytics_events")
    suspend fun clear()
}
"#;
        assert_eq!(
            tables(Language::Kotlin, src),
            vec!["analytics_events".to_string()]
        );
    }

    #[test]
    fn an_entity_declares_its_table_on_both_sides() {
        // Room on one side, an ORM on the other, and the same fact. Without
        // this, a port that writes no SQL names no tables — and every table on
        // the other side becomes a finding.
        use crate::parser::Language;
        assert_eq!(
            tables(
                Language::Kotlin,
                r#"@Entity(tableName = "carts")
data class CartEntity(val goodsId: Long)"#
            ),
            vec!["carts".to_string()]
        );
        assert_eq!(
            tables(
                Language::ArkTs,
                r#"@Table({ name: "carts" })
export class CartEntity { goodsId?: number; }"#
            ),
            vec!["carts".to_string()]
        );
    }

    #[test]
    fn an_entity_table_is_lowercased_like_every_other() {
        use crate::parser::Language;
        assert_eq!(
            tables(
                Language::Kotlin,
                r#"@Entity(tableName = "Carts")
data class CartEntity(val goodsId: Long)"#
            ),
            vec!["carts".to_string()]
        );
    }

    #[test]
    fn a_template_route_is_one_route_not_its_pieces() {
        use crate::parser::Language;
        let found = routes(
            Language::TypeScript,
            "router.post(`/orders/${orderId}/items`, h);\n",
        );
        assert_eq!(found, vec![(Some("POST".into()), "orders/{}/items".into())]);
        let found = routes(
            Language::Kotlin,
            "fun f() { routing { get(\"/orders/${id}/items\") { } } }\n",
        );
        assert_eq!(found, vec![(Some("GET".into()), "orders/{}/items".into())]);
    }

    #[test]
    fn another_annotation_with_a_string_names_no_table() {
        use crate::parser::Language;
        let src = r#"@Component({ name: "CartPage" })
export struct CartPage { build() {} }"#;
        assert!(tables(Language::ArkTs, src).is_empty());
    }

    #[test]
    fn a_constant_that_says_it_holds_a_table_name_is_a_declaration() {
        // One real port declares two of its full-text tables in a constants
        // file and queries neither. "Declared and unused" is a different thing
        // from "missing", and reporting the second would be wrong.
        use crate::parser::Language;
        let src = r#"
export class DbTableConst {
  static readonly CHINESE_QUOTE_FTS_TABLE: string = "chinese_quote_fts";
  static readonly SOMETHING_ELSE: string = "not a table";
}
"#;
        assert_eq!(
            tables(Language::ArkTs, src),
            vec!["chinese_quote_fts".to_string()],
            "the constant that says what it is was not read, or the one that \
             says nothing was"
        );
    }

    #[test]
    fn a_table_passed_as_an_argument_is_read_whatever_the_method() {
        // HarmonyOS's relational store takes the table as the first argument
        // of a dozen methods. Listing them is a list that goes stale; the
        // developer who writes `DbTableConst.X_TABLE` has already said what it
        // is, in their own words.
        use crate::parser::Language;
        let src = r#"
class Repo {
  async save(store: Store): Promise<void> {
    await store.batchInsertWithConflictResolution(
      DbTableConst.BOOKMARKS_TABLE, buckets, Conflict.REPLACE);
  }
}
"#;
        // Unresolved here — the constant lives elsewhere — so it is carried,
        // not published, and a later pass finishes or drops it.
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(Language::ArkTs.grammar()).unwrap();
        let tree = parser.parse(src, None).unwrap();
        let mut out = Vec::new();
        extract(&tree, src, "f", &mut out);
        let carried: Vec<&str> = out
            .iter()
            .filter(|c| c.kind == BoundaryKind::DatabaseTable)
            .map(|c| c.value.as_str())
            .collect();
        assert_eq!(carried, vec!["${DbTableConst.BOOKMARKS_TABLE}"]);
        assert!(is_unresolved(carried[0]));
    }

    #[test]
    fn an_argument_that_says_nothing_about_tables_is_not_one() {
        use crate::parser::Language;
        let src = r#"
class Page {
  show(): void { this.router.pushUrl(RouteConst.DETAIL_PAGE); }
}
"#;
        assert!(tables(Language::ArkTs, src).is_empty());
    }

    #[test]
    fn prose_in_a_comment_cannot_name_a_table() {
        // Only string literals are read, which is why tables need no verb
        // rule. A raw-text search found "UPDATE failed", "from API" and
        // "Update the" in comments on both sides of a real pair.
        use crate::parser::Language;
        let src = r#"
// Update the local cache from API, then delete from memory.
function f(): void {}
"#;
        assert!(tables(Language::TypeScript, src).is_empty());
    }

    #[test]
    fn a_word_beginning_with_a_keyword_is_not_a_table() {
        use crate::parser::Language;
        let src = r#"const s = "SELECT fromage, updated FROM cheeses";"#;
        assert_eq!(
            tables(Language::TypeScript, src),
            vec!["cheeses".to_string()]
        );
    }

    #[test]
    fn an_unresolved_placeholder_is_carried_but_never_published() {
        // It is carried so a later pass, which sees every file, can finish it
        // — that is how one real port's twenty-four tables are read at all.
        // What must never happen is publishing the half-name: it would match
        // nothing and read as a gap on every comparison.
        use crate::parser::Language;
        let src = r#"const q = `SELECT * FROM ${someTable}`;"#;
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(Language::TypeScript.grammar()).unwrap();
        let tree = parser.parse(src, None).unwrap();
        let mut out = Vec::new();
        extract(&tree, src, "f", &mut out);
        let carried: Vec<&str> = out
            .iter()
            .filter(|c| c.kind == BoundaryKind::DatabaseTable)
            .map(|c| c.value.as_str())
            .collect();
        assert_eq!(carried, vec!["${someTable}"]);
        assert!(
            carried.iter().all(|v| is_unresolved(v)),
            "a half-name was not marked unresolved, so nothing will drop it"
        );
    }

    #[test]
    fn a_literal_with_no_verb_around_it_is_not_a_route() {
        use crate::parser::Language;
        let src = r#"
const TABLE = "users/profile";
function label(): string { return "a/b"; }
"#;
        assert!(
            routes(Language::TypeScript, src).is_empty(),
            "a bare literal was taken for a route"
        );
    }
}
