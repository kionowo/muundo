//! The C++ operators a macro call reaches.
//!
//! `LOG(WARNING) << "lost " << n;` is a call to `LOG`, and clang records
//! two more: `#define LOG(level) LogMessage()` builds a `LogMessage`, and
//! each `<<` after it is `LogMessage::operator<<` — the `std::string` one for
//! the literal, the `int` one for `n`. `CHECK(ok)` expands to `…
//! LogMessageVoidify() & LogMessageCrash()`, a call to
//! `LogMessageVoidify::operator&`. Neither is written as a call, and only the
//! macro's body says which class's operators they are.

use std::collections::HashMap;

use crate::models::{CallEdge, CallResolution, Entity, Placement};
use crate::parser::{Language, ParsedFile};

/// Operators by `(class, operator name)`: `("LogMessage", "operator<<")`.
type Operators<'e> = HashMap<(String, String), Vec<&'e Entity>>;

/// A function-like macro: its parameters and its body, continuation lines
/// joined.
#[derive(PartialEq)]
struct Macro {
    params: Vec<String>,
    body: String,
}

/// Every function-like macro by name; `None` where two definitions differ.
type Macros = HashMap<String, Option<Macro>>;

/// Each C++ file's lines, by path.
///
/// Read once per file: every rule below asked a line of the file by
/// `source_text.lines().nth(n)`, or collected all of them, once per edge or
/// per comparison — on leveldb that walk was 2.8 s of a 6.3 s analysis.
type Lines<'f> = HashMap<&'f str, Vec<&'f str>>;

/// What the pass reads besides the edges.
struct Tree<'e> {
    operators: Operators<'e>,
    bases: &'e HashMap<String, Vec<String>>,
    macros: Macros,
    /// The free functions and methods of the tree by bare name.
    functions: HashMap<&'e str, Vec<&'e Entity>>,
    /// The free functions and methods of the tree by file.
    functions_in: HashMap<&'e str, Vec<&'e Entity>>,
    /// The lines of each C++ file.
    lines: Lines<'e>,
}

/// Add an edge for each operator a C++ macro call reaches — inside the
/// macro's body, and in a `<<` chain written after it.
pub(crate) fn add_the_operators_a_cpp_macro_writes<'e>(
    edges: &mut Vec<CallEdge>,
    entities: &'e [Entity],
    files: &'e [ParsedFile],
    bases: &'e HashMap<String, Vec<String>>,
) {
    let by_path: HashMap<&str, &ParsedFile> = files
        .iter()
        .filter(|pf| pf.language == Language::Cpp)
        .map(|pf| (pf.file_path.as_str(), pf))
        .collect();
    let tree = Tree {
        functions_in: functions_by_file(entities),
        lines: by_path
            .iter()
            .map(|(path, pf)| (*path, pf.source_text.lines().collect()))
            .collect(),
        operators: index_operators(entities),
        bases,
        macros: macro_bodies(files),
        functions: entities
            .iter()
            .filter(|e| {
                matches!(
                    e.entity_type,
                    crate::models::EntityKind::Function | crate::models::EntityKind::Method
                )
            })
            .fold(
                HashMap::new(),
                |mut by_name: HashMap<&str, Vec<&Entity>>, e| {
                    by_name.entry(e.name.as_str()).or_default().push(e);
                    by_name
                },
            ),
    };
    // Both read the C++ files only: a tree without one has nothing to add.
    if !by_path.is_empty() {
        let allocated = allocations(edges, &tree.lines, entities);
        edges.extend(allocated);
        let assigned = string_assignments(edges, &tree.lines, entities);
        edges.extend(assigned);
    }
    leave_out_what_is_deleted(edges, entities);
    if tree.operators.is_empty() || tree.macros.is_empty() {
        return;
    }
    let mut found = Vec::new();
    for edge in edges.iter() {
        let open = matches!(edge.resolution, None | Some(CallResolution::Undetermined));
        let Some(pf) = by_path.get(edge.file_path.as_str()).filter(|_| open) else {
            continue;
        };
        let Some(Some(called)) = tree.macros.get(edge.callee.as_str()) else {
            continue;
        };
        let body = expanded(&called.body, &tree.macros, 0);
        found.extend(operators_in_the_body(edge, &body, &tree));
        let lines = tree
            .lines
            .get(edge.file_path.as_str())
            .map_or(&[][..], Vec::as_slice);
        if let Some(args) = arguments_written(lines, edge) {
            let substituted = substituted(called, &args, &tree.macros, 0);
            found.extend(results_called(edge, &substituted, &tree));
        }
        if let Some(built) = constructed_last(&body) {
            found.extend(streamed_after(edge, (pf, lines), built, &tree));
        }
    }
    found.extend(comparisons_the_tree_defines(entities, &by_path, &tree));
    edges.extend(found);
}

/// `new ThreadState(…)` calls `operator new` besides the constructor: the
/// standard library's, which clang records, unless the class built declares
/// its own.
fn allocations(edges: &[CallEdge], files: &Lines<'_>, entities: &[Entity]) -> Vec<CallEdge> {
    let own_new: std::collections::HashSet<&str> = entities
        .iter()
        .filter(|e| e.name.starts_with("operator new"))
        .filter_map(|e| e.qualified_name.rsplit("::").nth(1))
        .collect();
    let mut seen = std::collections::HashSet::new();
    edges
        .iter()
        .filter(|edge| {
            !own_new.contains(class_built(&edge.callee))
                && files
                    .get(edge.file_path.as_str())
                    .is_some_and(|lines| written_with_new(lines, edge))
                && seen.insert((edge.file_path.clone(), edge.line_number, edge.column))
        })
        .map(|edge| CallEdge {
            callee: "operator new".to_string(),
            resolution: Some(CallResolution::Outside),
            resolved_by: None,
            placed_by: Some(Placement::NothingDeclaresIt),
            wrote: None,
            declaration_line: None,
            open_reason: None,
            ..edge.clone()
        })
        .collect()
}

/// `cpu_type = val.ToString();` assigns the `std::string` `ToString`
/// returns, which calls `std::string::operator=`; `r += s.ToString();`
/// calls its `operator+=`. Both are the standard library's, which clang
/// records. A declaration, `std::string r = s.ToString();`, assigns nothing.
fn string_assignments(edges: &[CallEdge], files: &Lines<'_>, entities: &[Entity]) -> Vec<CallEdge> {
    let returns_a_string: std::collections::HashSet<&str> = entities
        .iter()
        .filter(|e| {
            e.source_snippet
                .as_deref()
                .and_then(|text| text.find(&format!("{}(", e.name)).map(|at| &text[..at]))
                .is_some_and(|returned| {
                    // `std::string Status::ToString() const`: the owner is written
                    // between the type and the name.
                    let mut returned = returned.trim_end();
                    while let Some(owner) = returned.strip_suffix("::") {
                        returned =
                            owner.trim_end_matches(|c: char| c.is_alphanumeric() || c == '_');
                    }
                    let returned = returned.trim_end();
                    returned.ends_with("std::string")
                        || returned.split_whitespace().last() == Some("string")
                })
        })
        .map(|e| e.qualified_name.as_str())
        .collect();
    let mut seen = std::collections::HashSet::new();
    let mut found = Vec::new();
    for edge in edges.iter().filter(|e| {
        e.resolution == Some(CallResolution::InTree) && returns_a_string.contains(e.callee.as_str())
    }) {
        let Some(lines) = files.get(edge.file_path.as_str()) else {
            continue;
        };
        let Some(operator) = assigned_by(lines, edge) else {
            continue;
        };
        if seen.insert((edge.file_path.clone(), edge.line_number, operator)) {
            found.push(CallEdge {
                callee: operator.to_string(),
                resolution: Some(CallResolution::Outside),
                resolved_by: None,
                placed_by: Some(Placement::NothingDeclaresIt),
                wrote: None,
                column: None,
                declaration_line: None,
                open_reason: None,
                ..edge.clone()
            });
        }
    }
    found
}

/// `operator=` or `operator+=` where the call at an edge's column is the
/// whole right side of an assignment that declares nothing.
fn assigned_by(lines: &[&str], edge: &CallEdge) -> Option<&'static str> {
    let column = edge.column?.checked_sub(1)? as usize;
    let line = *lines.get(edge.line_number.checked_sub(1)? as usize)?;
    let before = line.get(..column)?;
    let receiver_start = before
        .trim_end_matches(|c: char| {
            c.is_alphanumeric()
                || matches!(
                    c,
                    '_' | '.' | '>' | '-' | '(' | ')' | ':' | '*' | '&' | '[' | ']'
                )
        })
        .len();
    let head = before[..receiver_start].trim_end();
    let (target, operator) = if let Some(target) = head.strip_suffix("+=") {
        (target, "operator+=")
    } else {
        let target = head.strip_suffix('=')?;
        if target.ends_with(['=', '!', '<', '>', '+', '-', '*', '/', '%', '&', '|', '^']) {
            return None;
        }
        (target, "operator=")
    };
    let target = target.trim();
    // A DECLARATION writes a type before its name: `std::string r = …`.
    let declares = target.split_whitespace().count() > 1 && !target.contains(['[', '(']);
    (!target.is_empty() && !declares).then_some(operator)
}

/// The class a construction's callee names: the owner of a constructor
/// (`…::ThreadState::ThreadState`), else the class itself.
fn class_built(callee: &str) -> &str {
    let mut parts = callee.rsplit("::");
    let leaf = parts.next().unwrap_or_default();
    let owner = parts.next().unwrap_or_default();
    if owner == leaf {
        owner
    } else {
        leaf
    }
}

/// Does the source write `new` where this edge's call starts?
fn written_with_new(lines: &[&str], edge: &CallEdge) -> bool {
    let Some(column) = edge.column.and_then(|c| c.checked_sub(1)) else {
        return false;
    };
    let line = lines
        .get(edge.line_number.saturating_sub(1) as usize)
        .copied();
    // THE COLUMN IS THE TYPE'S: `new` is written just before it.
    line.and_then(|text| text.get(..column as usize))
        .is_some_and(|before| {
            before
                .trim_end()
                .strip_suffix("new")
                .is_some_and(|rest| !rest.ends_with(|c: char| c.is_alphanumeric() || c == '_'))
        })
}

/// Drop the edges to a C++ function whose every declaration is `= delete`:
/// none is ever called. `log_ = new log::Writer(…)` assigns a pointer, and
/// the `Writer::operator=` it was read as is deleted.
fn leave_out_what_is_deleted(edges: &mut Vec<CallEdge>, entities: &[Entity]) {
    let mut every: HashMap<&str, bool> = HashMap::new();
    for e in entities {
        let all = every.entry(e.qualified_name.as_str()).or_insert(true);
        // Once one declaration is not deleted, the others need not be read.
        if *all {
            *all = e
                .source_snippet
                .as_deref()
                .is_some_and(crate::analyzer::declared_deleted);
        }
    }
    edges.retain(|edge| !every.get(edge.callee.as_str()).copied().unwrap_or(false));
}

/// The `operator==` and `operator!=` each comparison in a C++ file calls,
/// where the tree declares one taking the class an operand is of:
/// `name == Slice("open")` and `res == vals[i]` with `Slice res` call the
/// `operator==(const Slice&, const Slice&)` `slice.h` declares. An operand
/// is typed by its construction, its declaration above — a pointer compares
/// as a pointer, and calls nothing — or what every function of a call's name
/// returns.
fn comparisons_the_tree_defines(
    entities: &[Entity],
    files: &HashMap<&str, &ParsedFile>,
    tree: &Tree<'_>,
) -> Vec<CallEdge> {
    let compared = index_comparisons(entities);
    if compared.is_empty() {
        return Vec::new();
    }
    let mut found = Vec::new();
    // IN THE ORDER OF THE PATHS, not of the map: the edges are appended to
    // the report's, and a hash map's order is drawn afresh by every process —
    // leveldb's report listed them differently on each run.
    let mut in_order: Vec<(&&str, &&ParsedFile)> = files.iter().collect();
    in_order.sort_unstable_by_key(|(path, _)| **path);
    for (path, pf) in in_order {
        for (line, op, left, right) in comparisons_written(&pf.source_text) {
            let lines = tree.lines.get(*path).map_or(&[][..], Vec::as_slice);
            let class = [left, right].into_iter().find_map(|operand| {
                operand_class(operand, line, lines, tree)
                    .filter(|class| compared.contains_key(&(op, class.clone())))
            });
            let Some(class) = class else { continue };
            let Some(caller) = function_around(&tree.functions_in, path, line) else {
                continue;
            };
            let reached = compared[&(op, class)];
            found.push(CallEdge {
                caller: caller.qualified_name.clone(),
                callee: reached.qualified_name.clone(),
                file_path: (*path).to_string(),
                line_number: line,
                resolution: Some(CallResolution::InTree),
                resolved_by: None,
                placed_by: Some(Placement::WrittenType),
                wrote: None,
                column: None,
                declaration_line: Some(reached.line_number),
                open_reason: None,
            });
        }
    }
    found
}

/// Every `operator==` and `operator!=` of the tree taking two of one class,
/// by `(operator, class)` — where one alone does.
fn index_comparisons(entities: &[Entity]) -> HashMap<(&'static str, String), &Entity> {
    let mut found: HashMap<(&'static str, String), Option<&Entity>> = HashMap::new();
    for e in entities {
        let op = match e.name.as_str() {
            "operator==" => "==",
            "operator!=" => "!=",
            _ => continue,
        };
        let Some(class) = the_class_compared(e) else {
            continue;
        };
        found
            .entry((op, class))
            .and_modify(|seen| *seen = None)
            .or_insert(Some(e));
    }
    found
        .into_iter()
        .filter_map(|(key, e)| e.map(|e| (key, e)))
        .collect()
}

/// The class a comparison operator takes two of — or, as a member, one of
/// besides its own: `operator==(const Slice& x, const Slice& y)`.
fn the_class_compared(e: &Entity) -> Option<String> {
    let written = parameter_written(e)?;
    let classes: Vec<&str> = written
        .split(',')
        .map(|param| {
            param
                .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                .find(|w| w.starts_with(|c: char| c.is_ascii_uppercase()))
                .unwrap_or_default()
        })
        .collect();
    let member_of = e.qualified_name.rsplit("::").nth(1).unwrap_or_default();
    match classes.as_slice() {
        [a, b] if !a.is_empty() && a == b => Some(a.to_string()),
        [a] if !a.is_empty() && *a == member_of => Some(a.to_string()),
        _ => None,
    }
}

/// Each `==` and `!=` a C++ source writes outside comments, strings and
/// preprocessor lines: its line, operator and two operands as written.
fn comparisons_written(source: &str) -> Vec<(u32, &'static str, &str, &str)> {
    source
        .lines()
        .enumerate()
        .flat_map(|(at, text)| {
            comparisons_on_a_line(text)
                .into_iter()
                .map(move |(op, l, r)| (at as u32 + 1, op, l, r))
        })
        .collect()
}

/// The comparisons one line writes, with their two operands.
fn comparisons_on_a_line(text: &str) -> Vec<(&'static str, &str, &str)> {
    let code = text.split("//").next().unwrap_or(text);
    let unclosed_quote = code.matches('"').count() % 2 == 1;
    if code.trim_start().starts_with('#') || unclosed_quote {
        return Vec::new();
    }
    let mut found = Vec::new();
    for op in ["==", "!="] {
        for (pos, _) in code.match_indices(op) {
            let doubled = code[pos + 2..].starts_with('=')
                || (pos > 0 && matches!(code.as_bytes()[pos - 1], b'=' | b'!' | b'<' | b'>'));
            if !doubled && !in_a_string(code, pos) {
                found.push((
                    op,
                    operand_before(&code[..pos]),
                    operand_after(&code[pos + 2..]),
                ));
            }
        }
    }
    found
}

/// Whether a position of a line sits inside a string literal.
fn in_a_string(line: &str, pos: usize) -> bool {
    line[..pos].matches('"').count() % 2 == 1
}

/// The operand written just before a binary operator: back to the `(`,
/// `,`, `&&`, `||`, `!` or `=` that opens it, brackets kept whole.
fn operand_before(text: &str) -> &str {
    let mut depth = 0i32;
    for (at, c) in text.char_indices().rev() {
        match c {
            ')' | ']' => depth += 1,
            '(' | '[' if depth > 0 => depth -= 1,
            _ if depth == 0 && opens_the_operand(text, at, c) => return text[at + 1..].trim(),
            _ => {}
        }
    }
    text.trim()
}

/// Does this character, outside brackets, open the operand after it? A `::`
/// does not; a lone `&` or `|` does not either.
fn opens_the_operand(text: &str, at: usize, c: char) -> bool {
    match c {
        '(' | '[' | ',' | ';' | '!' | '=' | '?' | '{' => true,
        ':' => !text[..at].ends_with(':') && !text[at + 1..].starts_with(':'),
        '&' | '|' => text[..at].ends_with(c) || text[at + 1..].starts_with(c),
        _ => false,
    }
}

/// The operand written just after a binary operator, up to what closes it.
fn operand_after(text: &str) -> &str {
    let mut depth = 0i32;
    for (at, c) in text.char_indices() {
        match c {
            '(' | '[' => depth += 1,
            ')' | ']' if depth > 0 => depth -= 1,
            ')' | ']' | ',' | ';' | '?' | '{' if depth == 0 => return text[..at].trim(),
            '&' | '|' if depth == 0 && text[at + 1..].starts_with(c) => return text[..at].trim(),
            _ => {}
        }
    }
    text.trim()
}

/// The class an operand is of, where its writing says: `Slice(…)` builds a
/// `Slice`; a plain name has the type its declaration above writes, unless
/// it is a pointer; a call has what every function of its name returns.
fn operand_class(operand: &str, line: u32, lines: &[&str], tree: &Tree<'_>) -> Option<String> {
    if operand.is_empty() || matches!(operand, "nullptr" | "NULL") {
        return None;
    }
    if let Some(open) = operand.find('(').filter(|_| operand.ends_with(')')) {
        if let Some(built) = a_construction_written(operand, open) {
            return Some(built.to_string());
        }
        return the_one_class_returned(tree, super_last_call(operand)?);
    }
    if operand.chars().all(|c| c.is_alphanumeric() || c == '_') {
        return a_value_declared_above(operand, line, lines);
    }
    None
}

/// The class an operand written as one construction builds: `Slice` of
/// `Slice("open")`, not of `iter->key()`.
fn a_construction_written(operand: &str, open: usize) -> Option<&str> {
    let head = operand[..open].trim_end();
    let name = &head[head
        .trim_end_matches(|c: char| c.is_alphanumeric() || c == '_')
        .len()..];
    let whole = matching_close(operand, open) == Some(operand.len() - 1);
    let plain = !head.contains("->") && !head.contains('.');
    (name.starts_with(|c: char| c.is_ascii_uppercase()) && whole && plain).then_some(name)
}

/// The name of the last call a chain ends with: `value` of `iter->value()`.
fn super_last_call(operand: &str) -> Option<&str> {
    let open = operand.rfind('(')?;
    let head = operand[..open].trim_end();
    let name = &head[head
        .trim_end_matches(|c: char| c.is_alphanumeric() || c == '_')
        .len()..];
    (!name.is_empty()).then_some(name)
}

/// The class the nearest declaration above a line writes for a name that is
/// not a pointer: `Slice res;` → `Slice`; `Slice* p` → none.
fn a_value_declared_above(name: &str, line: u32, lines: &[&str]) -> Option<String> {
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let to = (line as usize).min(lines.len());
    lines[to.saturating_sub(60)..to]
        .iter()
        .rev()
        .find_map(|text| {
            text.match_indices(name).find_map(|(at, _)| {
                let whole =
                    !text[..at].ends_with(word) && !text[at + name.len()..].starts_with(word);
                let declares = text[at + name.len()..]
                    .trim_start()
                    .starts_with(['=', ';', ',', '(', '{', ')']);
                let typed = text[..at].trim_end();
                let pointer = typed.ends_with('*');
                let typed = typed.trim_end_matches('&').trim_end();
                let class = &typed[typed.trim_end_matches(word).len()..];
                let a_class = class.starts_with(|c: char| c.is_ascii_uppercase());
                (whole && declares && a_class && !pointer).then(|| class.to_string())
            })
        })
}

/// The innermost function or method of a file whose lines hold `line`.
fn function_around<'e>(
    functions_in: &HashMap<&str, Vec<&'e Entity>>,
    path: &str,
    line: u32,
) -> Option<&'e Entity> {
    functions_in
        .get(path)?
        .iter()
        .copied()
        .filter(|e| e.line_number <= line && e.end_line.is_some_and(|end| line <= end))
        .min_by_key(|e| e.end_line.unwrap_or(e.line_number) - e.line_number)
}

/// The free functions and methods of the tree by the file declaring them,
/// for [`function_around`]: it scanned every entity of the tree for each
/// comparison a file writes.
fn functions_by_file(entities: &[Entity]) -> HashMap<&str, Vec<&Entity>> {
    use crate::models::EntityKind::{Function, Method};
    let mut found: HashMap<&str, Vec<&Entity>> = HashMap::new();
    for e in entities
        .iter()
        .filter(|e| matches!(e.entity_type, Function | Method))
    {
        found.entry(e.file_path.as_str()).or_default().push(e);
    }
    found
}

/// Every member operator of the tree by its class's bare name and its own.
fn index_operators(entities: &[Entity]) -> Operators<'_> {
    let mut found: Operators<'_> = HashMap::new();
    for e in entities.iter().filter(|e| e.name.starts_with("operator")) {
        if let Some(class) = e.qualified_name.rsplit("::").nth(1) {
            found
                .entry((class.to_string(), e.name.clone()))
                .or_default()
                .push(e);
        }
    }
    found
}

/// Every function-like macro a C or C++ file defines, by name, with its body
/// — continuation lines joined. `None` where two definitions differ.
fn macro_bodies(files: &[ParsedFile]) -> Macros {
    let mut found: Macros = HashMap::new();
    let c_family = |pf: &&ParsedFile| matches!(pf.language, Language::C | Language::Cpp);
    for pf in files.iter().filter(c_family) {
        let mut lines = pf.source_text.lines();
        while let Some(line) = lines.next() {
            let Some(rest) = line.trim_start().strip_prefix("#define ") else {
                continue;
            };
            let mut text = rest.to_string();
            while text.trim_end().ends_with('\\') {
                let Some(next) = lines.next() else { break };
                text = format!("{} {}", text.trim_end().trim_end_matches('\\'), next.trim());
            }
            if let Some((name, defined)) = a_function_like_macro(&text) {
                found
                    .entry(name.to_string())
                    .and_modify(|seen| {
                        if seen.as_ref() != Some(&defined) {
                            *seen = None;
                        }
                    })
                    .or_insert(Some(defined));
            }
        }
    }
    found
}

/// `LOG(level) LogMessage()` → `("LOG", ["level"], "LogMessage()")`: a
/// macro whose name is followed at once by its parameters.
fn a_function_like_macro(text: &str) -> Option<(&str, Macro)> {
    let open = text.find('(')?;
    let name = &text[..open];
    let close = open + text[open..].find(')')?;
    let plain = !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || c == '_');
    let params = text[open + 1..close]
        .split(',')
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .collect();
    plain.then(|| {
        (
            name,
            Macro {
                params,
                body: text[close + 1..].trim().to_string(),
            },
        )
    })
}

/// A macro's body with each parameter replaced by the argument written for
/// it — `#v1` by an empty string literal, `__VA_ARGS__` by the rest — and the
/// macros it calls expanded the same way, from the arguments they are given.
fn substituted(called: &Macro, args: &[String], macros: &Macros, depth: u8) -> String {
    let mut text = called.body.clone();
    for (at, param) in called.params.iter().enumerate() {
        let (name, given) = match param.as_str() {
            "..." => (
                "__VA_ARGS__",
                args.get(at..)
                    .map(|rest| rest.join(", "))
                    .unwrap_or_default(),
            ),
            named => (named, args.get(at).cloned().unwrap_or_default()),
        };
        text = replace_word(&text, &format!("#{name}"), "\"\"");
        text = replace_word(&text, name, &given);
    }
    if depth > 6 {
        return text;
    }
    let mut out = String::new();
    let mut rest = text.as_str();
    while let Some((before, name, after)) = next_macro_call(rest, macros) {
        out.push_str(before);
        let open = rest[before.len()..]
            .find('(')
            .map_or(0, |i| before.len() + i);
        let inner_args = split_arguments(&rest[open + 1..rest.len() - after.len() - 1]);
        if let Some(Some(inner)) = macros.get(name) {
            out.push_str(&substituted(inner, &inner_args, macros, depth + 1));
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

/// `text` with every whole-word `word` replaced by `by`.
fn replace_word(text: &str, word: &str, by: &str) -> String {
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while let Some(found) = text[at..].find(word) {
        let start = at + found;
        let end = start + word.len();
        let whole = !text[..start].ends_with(is_word) && !text[end..].starts_with(is_word);
        out.push_str(&text[at..start]);
        out.push_str(if whole { by } else { word });
        at = end;
    }
    out.push_str(&text[at..]);
    out
}

/// The arguments of a call, cut at its top-level commas.
fn split_arguments(text: &str) -> Vec<String> {
    let mut scan = OperandScan::default();
    let mut parts = Vec::new();
    let mut start = 0;
    for (at, c) in text.char_indices() {
        let outside = scan.quote.is_none() && scan.depth == 0;
        if outside && c == ',' {
            parts.push(text[start..at].trim().to_string());
            start = at + 1;
            continue;
        }
        // NOT `<` AND `>`: `db_->Write(options, &batch)` holds a `->`.
        if scan.quote.is_some() {
            scan.leave_the_quote(text, at, c);
        } else {
            scan.track(c);
        }
    }
    let last = text[start..].trim();
    if !last.is_empty() || !parts.is_empty() {
        parts.push(last.to_string());
    }
    parts
}

/// The arguments the source writes for the macro call an edge records.
fn arguments_written(lines: &[&str], edge: &CallEdge) -> Option<Vec<String>> {
    let first = edge.line_number.checked_sub(1)? as usize;
    let column = edge.column?.checked_sub(1)? as usize;
    let text = lines.get(first..(first + 12).min(lines.len()))?.join("\n");
    let open = column + text.get(column..)?.find('(')?;
    let close = matching_close(&text, open)?;
    Some(split_arguments(&text[open + 1..close]))
}

/// The `operator()` each call of a call's result reaches, in a macro's
/// expansion: `MakePredicateFormatterFromMatcher(IsOK())(…)` calls what
/// `MakePredicateFormatterFromMatcher` returns, a
/// `PredicateFormatterFromMatcher`, whose `operator()` runs.
fn results_called(edge: &CallEdge, expansion: &str, tree: &Tree<'_>) -> Vec<CallEdge> {
    let mut found = Vec::new();
    for (open, _) in expansion.match_indices('(') {
        let Some(close) = matching_close(expansion, open) else {
            continue;
        };
        if !expansion[close + 1..].starts_with('(') {
            continue;
        }
        let head = expansion[..open].trim_end();
        let name = &head[head
            .trim_end_matches(|c: char| c.is_alphanumeric() || c == '_')
            .len()..];
        let Some(class) = the_one_class_returned(tree, name) else {
            continue;
        };
        if let Some([op]) = member(tree, &class, "operator()", 0) {
            found.push(reaching(edge, op, edge.line_number));
        }
    }
    found
}

/// The class every function of that name returns, where they agree:
/// `PredicateFormatterFromMatcher` of `inline
/// PredicateFormatterFromMatcher<M> MakePredicateFormatterFromMatcher(M m)`.
fn the_one_class_returned(tree: &Tree<'_>, name: &str) -> Option<String> {
    let mut returned = tree.functions.get(name)?.iter().map(|f| {
        what_it_returns(f).map(|class| class.split('<').next().unwrap_or(&class).to_string())
    });
    let first = returned.next()??;
    returned
        .all(|other| other.as_deref() == Some(first.as_str()))
        .then_some(first)
}

/// A macro body with the macros it calls replaced by their own bodies.
fn expanded(body: &str, macros: &Macros, depth: u8) -> String {
    if depth > 4 {
        return body.to_string();
    }
    let mut out = String::new();
    let mut rest = body;
    while let Some((before, name, after)) = next_macro_call(rest, macros) {
        out.push_str(before);
        let inner = macros
            .get(name)
            .and_then(Option::as_ref)
            .map(|m| m.body.as_str())
            .unwrap_or_default();
        out.push_str(&expanded(inner, macros, depth + 1));
        rest = after;
    }
    out.push_str(rest);
    out
}

/// The first call in `text` to a macro of `macros`: the text before it, its
/// name, and the text after its closing parenthesis.
fn next_macro_call<'t>(text: &'t str, macros: &Macros) -> Option<(&'t str, &'t str, &'t str)> {
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let mut at = 0;
    while at < text.len() {
        let start = at + text[at..].find(|c: char| word(c))?;
        let end = start
            + text[start..]
                .find(|c: char| !word(c))
                .unwrap_or(text.len() - start);
        let fresh = start == 0 || !text[..start].ends_with(word);
        let called = text[end..].trim_start().starts_with('(');
        if fresh && called && matches!(macros.get(&text[start..end]), Some(Some(_))) {
            let open = end + text[end..].find('(')?;
            let close = matching_close(text, open)?;
            return Some((&text[..start], &text[start..end], &text[close + 1..]));
        }
        at = end.max(start + 1);
    }
    None
}

/// Where the parenthesis opened at `open` closes.
fn matching_close(text: &str, open: usize) -> Option<usize> {
    let mut depth = 0i32;
    for (at, c) in text[open..].char_indices() {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(open + at);
                }
            }
            _ => {}
        }
    }
    None
}

/// The class a construction written `X() &` builds, for each such
/// construction in a body whose class declares `operator&`.
fn operators_in_the_body(edge: &CallEdge, body: &str, tree: &Tree<'_>) -> Vec<CallEdge> {
    body.match_indices("()")
        .filter(|(at, _)| {
            body[at + 2..].trim_start().starts_with('&')
                && !body[at + 2..].trim_start().starts_with("&&")
        })
        .filter_map(|(at, _)| class_written_before(&body[..at]))
        .filter_map(|class| {
            member(tree, class, "operator&", 0).and_then(|ops| ops.first().copied())
        })
        .map(|op| reaching(edge, op, edge.line_number))
        .collect()
}

/// The class a body builds last: `… : snappy::LogMessageCrash()` builds a
/// `LogMessageCrash`.
fn constructed_last(body: &str) -> Option<&str> {
    class_written_before(body.trim_end().strip_suffix("()")?)
}

/// The bare class name `text` ends with: `snappy::LogMessage` → `LogMessage`.
fn class_written_before(text: &str) -> Option<&str> {
    let named = text.trim_end();
    let start = named
        .trim_end_matches(|c: char| c.is_alphanumeric() || c == '_')
        .len();
    let class = &named[start..];
    class
        .starts_with(|c: char| c.is_ascii_uppercase())
        .then_some(class)
}

/// The members of that name a class declares, or the nearest base's.
fn member<'t, 'e>(
    tree: &'t Tree<'e>,
    class: &str,
    name: &str,
    depth: u8,
) -> Option<&'t [&'e Entity]> {
    if let Some(own) = tree.operators.get(&(class.to_string(), name.to_string())) {
        return Some(own);
    }
    if depth > 4 {
        return None;
    }
    tree.bases.get(class)?.iter().find_map(|base| {
        member(
            tree,
            base.rsplit("::").next().unwrap_or(base),
            name,
            depth + 1,
        )
    })
}

/// The `operator<<` each `<<` written after the macro call reaches, the
/// class flowing along the chain: what one returns is what the next is
/// called on.
fn streamed_after(
    edge: &CallEdge,
    (pf, lines): (&ParsedFile, &[&str]),
    built: &str,
    tree: &Tree<'_>,
) -> Vec<CallEdge> {
    let Some(operands) = operands_after(lines, edge) else {
        return Vec::new();
    };
    let mut class = built.to_string();
    let mut found = Vec::new();
    for (line, operand) in operands {
        let Some(candidates) = member(tree, &class, "operator<<", 0) else {
            break;
        };
        let typed = operand_type(&operand, line, (pf, lines));
        let Some(op) = the_one_taking(candidates, typed.as_deref()) else {
            break;
        };
        found.push(reaching(edge, op, line));
        class = what_it_returns(op).unwrap_or(class);
    }
    found
}

/// Each operand of the `<<` chain written after the macro call that starts
/// the statement, with the line its `<<` is on.
fn operands_after(lines: &[&str], edge: &CallEdge) -> Option<Vec<(u32, String)>> {
    let first = edge.line_number.checked_sub(1)? as usize;
    let column = edge.column?.checked_sub(1)? as usize;
    let text = lines.get(first..(first + 12).min(lines.len()))?.join("\n");
    let open = column + text.get(column..)?.find('(')?;
    let mut at = matching_close(&text, open)? + 1;
    let mut found = Vec::new();
    loop {
        let rest = &text[at..];
        let skipped = rest.len() - rest.trim_start().len();
        if !rest.trim_start().starts_with("<<") {
            return Some(found);
        }
        let operator_at = at + skipped;
        let line = edge.line_number + text[..operator_at].matches('\n').count() as u32;
        let start = operator_at + 2;
        let end = start + end_of_operand(&text[start..]);
        found.push((line, text[start..end].trim().to_string()));
        at = end;
    }
}

/// Where an operand ends: the next `<<`, `;` or unmatched `)` outside
/// brackets and quotes.
fn end_of_operand(text: &str) -> usize {
    let mut scan = OperandScan::default();
    text.char_indices()
        .find(|(at, c)| scan.ends_at(text, *at, *c))
        .map_or(text.len(), |(at, _)| at)
}

/// How deep in brackets, and in which quote, an operand's scan is.
#[derive(Default)]
struct OperandScan {
    depth: i32,
    quote: Option<char>,
}

impl OperandScan {
    /// Does the operand end at this character? The scan moves past it.
    fn ends_at(&mut self, text: &str, at: usize, c: char) -> bool {
        if self.quote.is_some() {
            self.leave_the_quote(text, at, c);
            return false;
        }
        if self.depth == 0 && ends_an_operand(text, at, c) {
            return true;
        }
        self.track(c);
        false
    }

    /// Close the quote this character closes, unless it is escaped.
    fn leave_the_quote(&mut self, text: &str, at: usize, c: char) {
        let escaped = at > 0 && text.as_bytes()[at - 1] == b'\\';
        if self.quote == Some(c) && !escaped {
            self.quote = None;
        }
    }

    /// Enter a quote or a bracket, or leave a bracket.
    fn track(&mut self, c: char) {
        match c {
            '"' | '\'' => self.quote = Some(c),
            '(' | '[' | '{' => self.depth += 1,
            ')' | ']' | '}' => self.depth -= 1,
            _ => {}
        }
    }
}

/// Outside brackets, an operand ends at a closing bracket, a `;` or the
/// next `<<`.
fn ends_an_operand(text: &str, at: usize, c: char) -> bool {
    matches!(c, ')' | ']' | '}' | ';') || (c == '<' && text[at..].starts_with("<<"))
}

/// The type an operand of a `<<` has, where it is written: a string or
/// character literal, a number, `std::string(…)`, or a name the file types.
fn operand_type(operand: &str, line: u32, (pf, lines): (&ParsedFile, &[&str])) -> Option<String> {
    if operand.starts_with('"') || operand.starts_with("std::string(") {
        return Some("string".into());
    }
    if operand.starts_with(|c: char| c.is_ascii_digit()) {
        return Some("int".into());
    }
    pf.facts
        .typed_names
        .iter()
        .filter(|(from, to, name, _)| name == operand && *from <= line && line <= *to)
        .min_by_key(|(from, to, _, _)| to - from)
        .map(|(_, _, _, written)| written.rsplit("::").next().unwrap_or(written).to_string())
        .or_else(|| declared_above(operand, line, lines))
}

/// The type the nearest declaration above a line writes for a plain name:
/// `int err = inflateReset(…);` makes `err` an `int`. Forty lines up at most.
fn declared_above(name: &str, line: u32, lines: &[&str]) -> Option<String> {
    let word = |c: char| c.is_alphanumeric() || c == '_';
    if name.is_empty() || !name.chars().all(word) {
        return None;
    }
    let to = (line as usize).min(lines.len());
    lines[to.saturating_sub(40)..to]
        .iter()
        .rev()
        .find_map(|text| {
            text.match_indices(name).find_map(|(at, _)| {
                let whole =
                    !text[..at].ends_with(word) && !text[at + name.len()..].starts_with(word);
                let declares = text[at + name.len()..]
                    .trim_start()
                    .starts_with(['=', ';', ',', '(', '{']);
                let typed = text[..at]
                    .trim_end()
                    .trim_end_matches(['*', '&'])
                    .trim_end();
                let type_name = &typed[typed.trim_end_matches(word).len()..];
                let a_type =
                    !type_name.is_empty() && !matches!(type_name, "return" | "else" | "case");
                (whole && declares && a_type).then(|| type_name.to_string())
            })
        })
}

/// The one candidate whose parameter takes the operand: the only one, or the
/// one whose written parameter type is the operand's.
fn the_one_taking<'e>(candidates: &[&'e Entity], operand: Option<&str>) -> Option<&'e Entity> {
    if let [only] = candidates {
        return Some(only);
    }
    let operand = operand?;
    let numeric = |t: &str| {
        [
            "int", "long", "short", "unsigned", "size_t", "int32_t", "int64_t", "uint32_t",
            "uint64_t",
        ]
        .iter()
        .any(|n| t.contains(n))
    };
    let takes = |e: &&&Entity| {
        let parameter = parameter_written(e).unwrap_or_default();
        match operand {
            "string" => parameter.contains("string") || parameter.contains("char"),
            t if numeric(t) => numeric(&parameter),
            t => parameter
                .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                .any(|w| w == t),
        }
    };
    let mut fitting = candidates.iter().filter(takes);
    let first = fitting.next()?;
    fitting.next().is_none().then_some(*first)
}

/// The parameter list an operator's declaration writes.
fn parameter_written(e: &Entity) -> Option<String> {
    let text = e.source_snippet.as_deref()?;
    let open = text.find(&format!("{}(", e.name))? + e.name.len();
    let close = matching_close(text, open)?;
    Some(text[open + 1..close].to_string())
}

/// The class an operator returns: `LogMessage &LogMessage::operator<<(…)`
/// returns a `LogMessage`.
fn what_it_returns(e: &Entity) -> Option<String> {
    let text = e.source_snippet.as_deref()?;
    let before = &text[..text.find(&e.name)?];
    before
        .split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .find(|w| w.starts_with(|c: char| c.is_ascii_uppercase()))
        .map(str::to_string)
}

/// The edge from the macro call's caller to an operator, on a line.
fn reaching(edge: &CallEdge, op: &Entity, line: u32) -> CallEdge {
    CallEdge {
        caller: edge.caller.clone(),
        callee: op.qualified_name.clone(),
        file_path: edge.file_path.clone(),
        line_number: line,
        resolution: Some(CallResolution::InTree),
        resolved_by: None,
        placed_by: Some(Placement::WrittenType),
        wrote: None,
        column: None,
        declaration_line: Some(op.line_number),
        open_reason: None,
    }
}
