//! Conservative, scope-local dispatch facts evaluated in source order.
use crate::parser::node_text;
use crate::parser::parents::Up;
use std::collections::HashMap;
use tree_sitter::{Node, Tree};

/// One call written on a container slot, and what that slot holds.
///
/// `held` is `None` where nothing was proved — the container escaped, a branch
/// came between, the key is computed. The SPAN is the occurrence: two reads on
/// one line are two records, which is what the resolver's line-and-text key
/// cannot express on its own.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct Read {
    pub line: u32,
    /// The column that line's call name starts at, read off the same token, so
    /// two reads on one line are two keys and not one.
    pub column: u32,
    pub callee: String,
    pub held: Option<String>,
    /// Where the slot comes from when this scope did not write it: the
    /// container is a parameter (`param:d`) or what a call returned
    /// (`call:make`), and the key read. The caller's sites, or the function's
    /// returns, decide what it holds.
    #[serde(default)]
    pub through: Option<(String, String)>,
    /// `d[key]` where `key` is a NAME: the name, and every slot of `d`
    /// proved at the read. What the name holds is a constant only the
    /// analysis can read, from the module that assigns it.
    #[serde(default)]
    pub keyed_by: Option<(String, std::collections::BTreeMap<String, String>)>,
    // Keep the actual occurrence even though public CallEdge has no column yet.
    pub span: (usize, usize),
}

/// A container a call passes as an argument, with every slot proved at that
/// call: `func1(d)` after `d = {"a": func2}`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct Passed {
    pub line: u32,
    /// The argument as written: the container's name.
    pub argument: String,
    pub slots: std::collections::BTreeMap<String, String>,
}

/// One `return` of a function, and the slots of the container it returns.
///
/// `slots` is `None` where the return hands back something this reader does
/// not follow; the function's returns then prove nothing. `return` alone and
/// `return None` are not recorded: subscripting `None` raises.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct Returned {
    pub line: u32,
    /// The function's own name, matched to its declaration by line range.
    pub function: String,
    pub slots: Option<std::collections::BTreeMap<String, String>>,
}

/// Everything this module proves about one file.
#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct Facts {
    pub reads: Vec<Read>,
    pub passed: Vec<Passed>,
    pub returned: Vec<Returned>,
}

type Slots = HashMap<String, String>;
type Environment = HashMap<String, Slots>;

/// The slot that says where the slots this scope did not write come from.
/// No key read from the source starts with `\0`.
const FROM: &str = "\0from";

/// A slot this scope wrote with something it cannot name. It stays, so a read
/// of it does not fall through to [`FROM`].
const UNKNOWN: &str = "\0unknown";

/// Between the keys of a slot inside a slot: `d["a"]["b"]` is read under
/// `str:a`, this, then `str:b`. No key read from the source holds it.
const NESTED: char = '\u{1f}';

/// The name a slot holds, without the `()` of one that holds what calling
/// that name hands back.
fn held_name(held: &str) -> &str {
    held.strip_suffix("()").unwrap_or(held)
}

/// What a value puts in a slot BY NAME: a plain name, or `make()` — the
/// function calling `make` hands back, which the analysis reads.
fn held_by_name(value: Node, source: &str) -> Option<String> {
    if let Some(name) = plain_name(value, source) {
        return Some(name);
    }
    if value.kind() != "call" {
        return None;
    }
    let called = plain_name(value.child_by_field_name("function")?, source)?;
    Some(format!("{called}()"))
}

/// Remove a slot and every slot nested under it.
fn remove_under(slots: &mut Slots, key: &str) {
    let nested = format!("{key}{NESTED}");
    slots.retain(|k, _| k != key && !k.starts_with(&nested));
}

/// Does what this container holds come partly from elsewhere?
fn is_marked(slots: &Slots) -> bool {
    slots.contains_key(FROM)
}

/// Forget one slot. A container built here loses the key; one whose other
/// slots come from elsewhere marks it unknown, so the key is not read there.
fn forget_slot(slots: &mut Slots, key: &str) {
    remove_under(slots, key);
    if is_marked(slots) {
        slots.insert(key.to_string(), UNKNOWN.to_string());
    }
}

/// Forget every slot whose held name `gone` says is no longer the one meant.
fn forget_held(slots: &mut Slots, gone: impl Fn(&str) -> bool) {
    let keys: Vec<String> = slots
        .iter()
        .filter(|(key, held)| key.as_str() != FROM && gone(held_name(held)))
        .map(|(key, _)| key.clone())
        .collect();
    for key in keys {
        forget_slot(slots, &key);
    }
}

/// The slots of a container built here, every one proved: what a call passes
/// or a function returns.
fn proved_slots(slots: &Slots) -> Option<std::collections::BTreeMap<String, String>> {
    if is_marked(slots) {
        return None;
    }
    Some(
        slots
            .iter()
            .filter(|(_, held)| held.as_str() != UNKNOWN)
            .map(|(key, held)| (key.clone(), held.clone()))
            .collect(),
    )
}

/// A literal subscript as a key that can be compared by VALUE.
///
/// `1`, `0x1` and `True` are one key, and `"k"` and `b"k"` are two — so the
/// integer is normalised to its value and the string carries its kind. A form
/// this reader does not decode gets no key at all, which leaves the read
/// unproved rather than approximate.
pub(crate) fn constant_key(node: Node, source: &str) -> Option<String> {
    let text = node_text(node, source);
    match node.kind() {
        "true" => Some("int:1".into()),
        "false" => Some("int:0".into()),
        "integer" => {
            let digits = text.replace('_', "").to_ascii_lowercase();
            let (radix, body) = if let Some(v) = digits.strip_prefix("0x") {
                (16, v)
            } else if let Some(v) = digits.strip_prefix("0o") {
                (8, v)
            } else if let Some(v) = digits.strip_prefix("0b") {
                (2, v)
            } else {
                (10, digits.as_str())
            };
            Some(format!("int:{}", u128::from_str_radix(body, radix).ok()?))
        }
        "string" => string_key(text),
        _ => None,
    }
}

/// The one-letter escapes this reader decodes, and what each stands for.
///
/// A table rather than a match: the list is data, and reading it as data keeps
/// the function that uses it small enough to see at once.
const SIMPLE_ESCAPES: &[(char, char)] = &[
    ('\\', '\\'),
    ('\'', '\''),
    ('"', '"'),
    ('n', '\n'),
    ('r', '\r'),
    ('t', '\t'),
    ('a', '\x07'),
    ('b', '\x08'),
    ('f', '\x0c'),
    ('v', '\x0b'),
];

/// The character a one-letter escape stands for.
fn simple_escape(escaped: char) -> Option<char> {
    SIMPLE_ESCAPES
        .iter()
        .find(|(written, _)| *written == escaped)
        .map(|(_, stands_for)| *stands_for)
}

/// `\xNN`, `\uNNNN` and `\UNNNNNNNN`. A BYTES literal has only `\x`.
fn numeric_escape(escaped: char, chars: &mut std::str::Chars, bytes: bool) -> Option<char> {
    if bytes && escaped != 'x' {
        return None;
    }
    let count = match escaped {
        'x' => 2,
        'u' => 4,
        _ => 8,
    };
    let mut value: u32 = 0;
    for _ in 0..count {
        value = value * 16 + chars.next()?.to_digit(16)?;
    }
    char::from_u32(value)
}

/// Decode one escape sequence into `out`. `None` for a form this does not read,
/// which leaves the whole key unknown rather than approximate.
fn push_escape(out: &mut String, chars: &mut std::str::Chars, bytes: bool) -> Option<()> {
    let escaped = chars.next()?;
    // A backslash before a newline continues the line and stands for nothing.
    if escaped == '\n' {
        return Some(());
    }
    if let Some(ch) = simple_escape(escaped) {
        out.push(ch);
        return Some(());
    }
    out.push(numeric_escape(escaped, chars, bytes)?);
    Some(())
}

/// The prefix a literal carries and the quoted part after it, when the prefix is
/// one this reader supports. An `f` string is not a constant and gets none.
fn literal_prefix(text: &str) -> Option<(String, &str)> {
    let quote = text.find(['\'', '"'])?;
    let prefix = text[..quote].to_ascii_lowercase();
    let supported = matches!(prefix.as_str(), "" | "u" | "r" | "b" | "br" | "rb");
    supported.then(|| (prefix, &text[quote..]))
}

/// The body between the quotes, whether the literal is written with one or three.
fn quoted_body(quoted: &str) -> Option<&str> {
    let triple = quoted.starts_with(r#"""""#) || quoted.starts_with("'''");
    let width = if triple { 3 } else { 1 };
    quoted.get(width..quoted.len().checked_sub(width)?)
}

/// The characters a literal's body stands for, escapes decoded.
fn decoded_body(body: &str, raw: bool, bytes: bool) -> Option<String> {
    let mut out = String::new();
    let mut chars = body.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' || raw {
            out.push(ch);
            continue;
        }
        push_escape(&mut out, &mut chars, bytes)?;
    }
    Some(out)
}

/// A string or bytes literal as a key that can be compared by VALUE.
///
/// `"k"` and `b"k"` are different keys, and `"\x6b"` is the same key as `"k"` —
/// so the prefix decides the kind and the escapes are decoded rather than kept
/// as they were written.
fn string_key(text: &str) -> Option<String> {
    let (prefix, quoted) = literal_prefix(text)?;
    let body = quoted_body(quoted)?;
    let bytes = prefix.contains('b');
    if bytes && !body.is_ascii() {
        return None;
    }
    let decoded = decoded_body(body, prefix.contains('r'), bytes)?;
    Some(format!("{}:{decoded}", if bytes { "bytes" } else { "str" }))
}

/// The slots a dict or list LITERAL fills with a plain name, or with what
/// calling one hands back; a literal nested in it fills slots under its key.
///
/// A later entry for the same key wins, and one whose value is not a plain name
/// removes the key rather than leaving the earlier answer standing.
fn literal_slots(node: Node, source: &str) -> Option<Slots> {
    let mut slots = Slots::new();
    fill_literal(node, source, "", &mut slots)?;
    Some(slots)
}

/// [`literal_slots`] for one literal, its keys written under `prefix`.
fn fill_literal(node: Node, source: &str, prefix: &str, slots: &mut Slots) -> Option<()> {
    fill_literal_at(node, source, prefix, slots, 0)
}

/// [`fill_literal`] at a depth, which stops at the nesting limit every
/// reader holds to: a literal nested deeper names no slot anybody calls.
fn fill_literal_at(
    node: Node,
    source: &str,
    prefix: &str,
    slots: &mut Slots,
    depth: usize,
) -> Option<()> {
    if depth >= crate::parser::MAX_NESTING_DEPTH || !matches!(node.kind(), "dictionary" | "list") {
        return None;
    }
    for (index, child) in named_children_of(node).into_iter().enumerate() {
        let (key, value) = match node.kind() {
            "dictionary" => (
                slot_key(child.child_by_field_name("key")?, source)?,
                child.child_by_field_name("value")?,
            ),
            "list" => (format!("int:{index}"), child),
            _ => return None,
        };
        let key = format!("{prefix}{key}");
        // An unknown later value still overwrites an earlier known one.
        remove_under(slots, &key);
        if let Some(name) = held_by_name(value, source) {
            slots.insert(key, name);
        } else if fill_literal_at(value, source, &format!("{key}{NESTED}"), slots, depth + 1)
            .is_none()
        {
            remove_under(slots, &key);
        }
    }
    Some(())
}

/// `ls[1:3]` of a list whose every slot is known: the slots it copies,
/// numbered from zero. A step, a negative or computed bound, or a key that is
/// not a position gives none.
fn sliced_slots(right: Node, source: &str, env: &Environment) -> Option<Slots> {
    if right.kind() != "subscript" {
        return None;
    }
    let slice = right
        .child_by_field_name("subscript")
        .filter(|s| s.kind() == "slice")?;
    let container = plain_name(right.child_by_field_name("value")?, source)?;
    let slots = env.get(&container).filter(|slots| !is_marked(slots))?;
    let (start, stop) = slice_bounds(node_text(slice, source))?;
    let mut copied = Slots::new();
    for (key, held) in slots {
        if held == UNKNOWN {
            return None;
        }
        if let Some(key) = renumbered(key, start, stop)? {
            copied.insert(key, held.clone());
        }
    }
    Some(copied)
}

/// `1:3` as `(1, Some(3))`, `1:` as `(1, None)`: literal, non-negative
/// bounds and no step, or nothing.
fn slice_bounds(written: &str) -> Option<(u64, Option<u64>)> {
    let bounds: Vec<&str> = written.split(':').map(str::trim).collect();
    if bounds.len() > 3 || bounds.get(2).is_some_and(|step| !step.is_empty()) {
        return None;
    }
    let bound = |at: usize| -> Option<Option<u64>> {
        match bounds.get(at).copied() {
            None | Some("") => Some(None),
            Some(text) => text.parse().ok().map(Some),
        }
    };
    Some((bound(0)?.unwrap_or(0), bound(1)?))
}

/// A slot's key in the slice from `start` to `stop`: `Some(None)` where the
/// slot is outside it, `None` where the key is not a position.
fn renumbered(key: &str, start: u64, stop: Option<u64>) -> Option<Option<String>> {
    let (position, nested) = match key.split_once(NESTED) {
        Some((position, rest)) => (position, Some(rest)),
        None => (key, None),
    };
    let at: u64 = position.strip_prefix("int:")?.parse().ok()?;
    if at < start || stop.is_some_and(|stop| at >= stop) {
        return Some(None);
    }
    let renumbered = format!("int:{}", at - start);
    Some(Some(match nested {
        Some(rest) => format!("{renumbered}{NESTED}{rest}"),
        None => renumbered,
    }))
}

/// `d["a"]["b"]` as the container's name and the path of its keys; `None`
/// where a key is not a literal.
fn container_and_path(mut node: Node, source: &str) -> Option<(String, String)> {
    let mut keys = Vec::new();
    while node.kind() == "subscript" {
        keys.push(slot_key(node.child_by_field_name("subscript")?, source)?);
        node = node.child_by_field_name("value")?;
    }
    keys.reverse();
    let separator = NESTED.to_string();
    Some((plain_name(node, source)?, keys.join(&separator)))
}

/// The name under every subscript of `d["a"][k]`: `d`.
fn root_container(mut node: Node, source: &str) -> Option<String> {
    while node.kind() == "subscript" {
        node = node.child_by_field_name("value")?;
    }
    plain_name(node, source)
}

/// Stop following every container this expression mentions.
///
/// `e = d`, `use(d)`, `d.update(...)`: the name is now reachable from somewhere
/// this reader does not watch, so what its slots hold is no longer proved.
fn forget_references(node: Node, source: &str, env: &mut Environment) {
    crate::parser::walk_tree(node, &mut |n| {
        if n.kind() == "identifier" {
            env.remove(node_text(n, source));
        }
    });
}

/// `d = {…}` rebinds the name: whatever it held before is gone, and so is any
/// slot elsewhere that held this name.
fn bind_a_name(
    left: Node,
    right: Node,
    source: &str,
    env: &mut Environment,
    sliced: Option<Slots>,
) {
    let name = node_text(left, source);
    env.remove(name);
    for slots in env.values_mut() {
        forget_held(slots, |held| held == name);
    }
    if let Some(slots) = literal_slots(right, source)
        .or(sliced)
        .or_else(|| returned_by_a_call(right, source))
    {
        env.insert(name.into(), slots);
    }
}

/// `b = make()`: what `b` holds is what `make` returns, read where `make` is
/// declared.
fn returned_by_a_call(right: Node, source: &str) -> Option<Slots> {
    if right.kind() != "call" {
        return None;
    }
    let called = plain_name(right.child_by_field_name("function")?, source)?;
    Some(Slots::from([(FROM.to_string(), format!("call:{called}"))]))
}

/// `d[k] = f` writes one slot.
///
/// A container this reader is not following gains nothing; a key it cannot read
/// loses the whole container, because which slot changed is then unknown.
fn write_one_slot(left: Node, right: Node, source: &str, env: &mut Environment) {
    let Some(container) = root_container(left, source) else {
        env.clear();
        return;
    };
    let Some((_, key)) = container_and_path(left, source) else {
        env.remove(&container);
        return;
    };
    let Some(slots) = env.get_mut(&container) else {
        return;
    };
    forget_slot(slots, &key);
    if let Some(held) = held_by_name(right, source) {
        slots.insert(key, held);
    } else if matches!(right.kind(), "dictionary" | "list") {
        let mut nested = Slots::new();
        if fill_literal(right, source, &format!("{key}{NESTED}"), &mut nested).is_some() {
            slots.extend(nested);
        }
    }
}

/// `a, *rest, c = f1, f2, f3` — the starred target holds a list, read back by
/// position.
fn unpack_into_slots(left: Node, right: Node, source: &str, env: &mut Environment) {
    forget_references(left, source, env);
    let mut written = Vec::new();
    starred_slots(left, right, source, 0, &mut written);
    for (_, container, key, held) in written {
        env.entry(container).or_default().insert(key, held);
    }
}

/// What one assignment does to the containers being followed.
fn assign(node: Node, source: &str, env: &mut Environment) {
    let (Some(left), Some(right)) = (
        node.child_by_field_name("left"),
        node.child_by_field_name("right"),
    ) else {
        env.clear();
        return;
    };
    // A SLICE IS A COPY, read before the container is forgotten below.
    let sliced = sliced_slots(right, source, env);
    // Copying a container makes it escape. We deliberately do not track aliases.
    forget_references(right, source, env);
    match left.kind() {
        "identifier" => bind_a_name(left, right, source, env, sliced),
        "subscript" => write_one_slot(left, right, source, env),
        "pattern_list" | "tuple_pattern" => unpack_into_slots(left, right, source, env),
        _ => forget_references(left, source, env),
    }
}

/// One call, in source order: record what a slot read holds, and forget what the
/// call put out of reach.
///
/// An argument may be mutated by the callee and a method may rewrite its
/// receiver, so both are forgotten whether or not this call is a slot read.
fn read_call(node: Node, source: &str, env: &mut Environment, found: &mut Facts) {
    let Some(called) = node.child_by_field_name("function") else {
        return;
    };
    if called.kind() == "subscript" {
        let (held, through) = what_a_slot_holds(called, source, env);
        let keyed_by = match (&held, &through) {
            (None, None) => keyed_by_a_name(called, source, env),
            _ => None,
        };
        found.reads.push(Read {
            line: super::super::call_site_line(node),
            column: super::super::call_site_column(node),
            span: (node.start_byte(), node.end_byte()),
            callee: super::super::called_expression_text(called, source),
            held,
            through,
            keyed_by,
        });
    }
    note_what_is_passed(node, source, env, found);
    if !updated_in_place(node, source, env) {
        forget_call_effects(node, source, env);
    }
}

/// What `d["k"]` holds: the name written there, or where the slot comes from
/// when this scope did not write it.
fn what_a_slot_holds(
    called: Node,
    source: &str,
    env: &Environment,
) -> (Option<String>, Option<(String, String)>) {
    let found = container_and_path(called, source)
        .and_then(|(container, key)| Some((env.get(&container)?, key)));
    let Some((slots, key)) = found else {
        return (None, None);
    };
    match (slots.get(&key), slots.get(FROM)) {
        (Some(held), _) if held != UNKNOWN => (Some(held.clone()), None),
        (None, Some(from)) if !key.contains(NESTED) => (None, Some((from.clone(), key))),
        _ => (None, None),
    }
}

/// `d[key]` on a container whose every slot is proved: the key's name and
/// those slots.
fn keyed_by_a_name(
    called: Node,
    source: &str,
    env: &Environment,
) -> Option<(String, std::collections::BTreeMap<String, String>)> {
    let key = plain_name(called.child_by_field_name("subscript")?, source)?;
    let container = plain_name(called.child_by_field_name("value")?, source)?;
    Some((key, proved_slots(env.get(&container)?)?))
}

/// Every container built here that this call passes, with the slots proved at
/// the call: positional, or the value of a keyword argument.
fn note_what_is_passed(node: Node, source: &str, env: &Environment, found: &mut Facts) {
    let Some(args) = node.child_by_field_name("arguments") else {
        return;
    };
    for arg in named_children_of(args) {
        let value = match arg.kind() {
            "keyword_argument" => arg.child_by_field_name("value"),
            _ => Some(arg),
        };
        let Some(name) = value.and_then(|v| plain_name(v, source)) else {
            continue;
        };
        if let Some(slots) = env.get(&name).and_then(proved_slots) {
            found.passed.push(Passed {
                line: super::super::call_site_line(node),
                argument: name,
                slots,
            });
        }
    }
}

/// `d.update({"a": f})` or `d.update(a=f)` on a container being followed:
/// each slot named is written, and the container stays followed. Anything
/// else this call passes still escapes. `false` where the call is not one
/// this reads, and the usual forgetting applies.
fn updated_in_place(node: Node, source: &str, env: &mut Environment) -> bool {
    let Some(called) = node
        .child_by_field_name("function")
        .filter(|n| n.kind() == "attribute")
    else {
        return false;
    };
    let container = called
        .child_by_field_name("object")
        .and_then(|n| plain_name(n, source));
    let method = called.child_by_field_name("attribute");
    let (Some(container), Some(method)) = (container, method) else {
        return false;
    };
    if node_text(method, source) != "update" || !env.contains_key(&container) {
        return false;
    }
    let Some(written) = node
        .child_by_field_name("arguments")
        .and_then(|args| slots_an_update_writes(args, source))
    else {
        return false;
    };
    if let Some(args) = node.child_by_field_name("arguments") {
        forget_references(args, source, env);
    }
    // Passing the container to its own update is not a write this reads.
    let Some(slots) = env.get_mut(&container) else {
        return true;
    };
    for (key, held) in written {
        match held {
            Some(held) => {
                slots.insert(key, held);
            }
            None => forget_slot(slots, &key),
        }
    }
    true
}

/// The slots `update(…)` writes: one dict literal, or keyword arguments, and
/// nothing else. A key this reader cannot read refuses the whole call.
fn slots_an_update_writes(args: Node, source: &str) -> Option<Vec<(String, Option<String>)>> {
    let mut written = Vec::new();
    let arguments = named_children_of(args);
    for (at, arg) in arguments.iter().enumerate() {
        match arg.kind() {
            "dictionary" if at == 0 => {
                for pair in named_children_of(*arg) {
                    let key = slot_key(pair.child_by_field_name("key")?, source)?;
                    let value = pair.child_by_field_name("value")?;
                    written.push((key, plain_name(value, source)));
                }
            }
            "keyword_argument" => {
                let name = node_text(arg.child_by_field_name("name")?, source);
                let value = arg.child_by_field_name("value")?;
                written.push((format!("str:{name}"), plain_name(value, source)));
            }
            _ => return None,
        }
    }
    Some(written)
}

/// A call can mutate its receiver and any container passed as an argument.
fn forget_call_effects(node: Node, source: &str, env: &mut Environment) {
    let Some(called) = node.child_by_field_name("function") else {
        return;
    };
    if called.kind() == "attribute" {
        if let Some(receiver) = called.child_by_field_name("object") {
            forget_references(receiver, source, env);
        }
    }
    // Passing a container to another function invalidates its contents.
    if let Some(args) = node.child_by_field_name("arguments") {
        forget_references(args, source, env);
    }
}

/// A scope of its own: its body is walked separately and its names are not this
/// scope's.
const ITS_OWN_SCOPE: &[&str] = &["function_definition", "class_definition", "lambda"];

/// A loop may skip its body or repeat its effects.
const MAY_NOT_RUN_ONCE: &[&str] = &["for_statement", "while_statement"];

/// These exits suspend or end a path; this reader conservatively stops the scope.
const STOPS_PROVING: &[&str] = &[
    "global_statement",
    "nonlocal_statement",
    "break_statement",
    "continue_statement",
    "return_statement",
    "raise_statement",
    "yield",
];

/// A construct this reader does not follow at all.
///
/// A comprehension has its own scope, `del` takes something away, and `:=` and
/// `+=` write where this walk does not look. Past any of them, nothing the
/// environment holds is proved.
const CLEARS_WHAT_IS_PROVED: &[&str] = &[
    "list_comprehension",
    "dictionary_comprehension",
    "set_comprehension",
    "generator_expression",
    "delete_statement",
    "augmented_assignment",
    "named_expression",
    "try_statement",
    "match_statement",
];

/// How deep the walk follows nesting before it gives up and proves nothing.
const DEEPEST: u32 = 64;

/// Forget every possible loop effect before the first read and after the last.
/// Assignment right sides may escape through aliases; method receivers and
/// arguments may be mutated. Unsupported control flow invalidates all facts.
fn forget_what_it_writes(node: Node, source: &str, env: &mut Environment) {
    crate::parser::walk_tree(node, &mut |n| match n.kind() {
        "assignment" => forget_references(n, source, env),
        "for_statement" => {
            if let Some(left) = n.child_by_field_name("left") {
                forget_references(left, source, env);
            }
        }
        "call" => forget_call_effects(n, source, env),
        kind if CLEARS_WHAT_IS_PROVED.contains(&kind) => env.clear(),
        _ => {}
    });
}

/// What holds on EVERY path through a branch.
///
/// A slot keeps its value only where each outcome agrees on it, and a container
/// one path dropped is dropped. This is the join that makes
/// `if x: d = {"k": a}` followed by `d["k"]()` answer nothing while
/// `if x: d = {"k": a}` / `else: d = {"k": a}` answers `a`.
fn join_all(outcomes: Vec<Environment>) -> Environment {
    let mut paths = outcomes.into_iter();
    let Some(mut joined) = paths.next() else {
        return Environment::new();
    };
    for other in paths {
        joined.retain(|name, slots| {
            let Some(theirs) = other.get(name) else {
                return false;
            };
            if is_marked(slots) || is_marked(theirs) {
                return join_marked(slots, theirs);
            }
            slots.retain(|key, held| theirs.get(key) == Some(held));
            !slots.is_empty()
        });
    }
    joined
}

/// Two paths' view of a container whose other slots come from elsewhere.
///
/// They must agree on where; a key either path wrote differently becomes
/// unknown rather than absent, because absent would read the elsewhere.
fn join_marked(slots: &mut Slots, theirs: &Slots) -> bool {
    if slots.get(FROM) != theirs.get(FROM) {
        return false;
    }
    let keys: std::collections::HashSet<String> =
        slots.keys().chain(theirs.keys()).cloned().collect();
    for key in keys {
        if slots.get(&key) != theirs.get(&key) {
            slots.insert(key, UNKNOWN.to_string());
        }
    }
    true
}

/// The body of one arm of an `if`: the consequence of an `if` or `elif`, or the
/// block of an `else`.
fn arm_body<'t>(node: Node<'t>) -> Option<Node<'t>> {
    node.child_by_field_name("consequence")
        .or_else(|| node.child_by_field_name("body"))
}

/// One scope's walk, carrying what it needs to decide and where to record.
struct Proving<'a> {
    source: &'a str,
    captured: &'a std::collections::HashSet<String>,
    shadowed: &'a std::collections::HashSet<String>,
    found: &'a mut Facts,
    /// The function this scope is the body of, for what its `return`s hand
    /// back; `None` for the module and a class body.
    function: Option<&'a str>,
    /// `global` or `nonlocal` puts a binding where this walk cannot see it, and
    /// nothing after it in the scope is proved.
    stopped: bool,
}

impl Proving<'_> {
    /// Run one node in source order, on the state that reaches it.
    fn run(&mut self, node: Node, env: &mut Environment, depth: u32) {
        if self.stopped || depth == 0 {
            env.clear();
            return;
        }
        let kind = node.kind();
        if ITS_OWN_SCOPE.contains(&kind) {
            return;
        }
        if kind == "return_statement" {
            self.note_the_return(node, env);
        }
        if STOPS_PROVING.contains(&kind) {
            self.stopped = true;
            env.clear();
            return;
        }
        if CLEARS_WHAT_IS_PROVED.contains(&kind) {
            env.clear();
            return;
        }
        if kind == "if_statement" {
            self.run_branches(node, env, depth);
            return;
        }
        if MAY_NOT_RUN_ONCE.contains(&kind) {
            self.run_maybe(node, env, depth);
            return;
        }
        self.run_children(node, env, depth);
        self.act(node, env);
    }

    /// `return d` with `d` followed: its slots. Any other value proves
    /// nothing; `return` alone and `return None` hand back no container.
    fn note_the_return(&mut self, node: Node, env: &Environment) {
        let Some(function) = self.function else {
            return;
        };
        let value = named_children_of(node).into_iter().next();
        if value.is_none_or(|v| v.kind() == "none") {
            return;
        }
        let slots = value
            .and_then(|v| plain_name(v, self.source))
            .and_then(|name| env.get(&name))
            .and_then(proved_slots);
        self.found.returned.push(Returned {
            line: super::super::call_site_line(node),
            function: function.to_string(),
            slots,
        });
    }

    /// Each child in the order it is written.
    fn run_children(&mut self, node: Node, env: &mut Environment, depth: u32) {
        let mut walk = node.walk();
        let children: Vec<Node> = node.named_children(&mut walk).collect();
        for child in children {
            self.run(child, env, depth - 1);
        }
    }

    /// What a statement does to the environment, once its children were read.
    fn act(&mut self, node: Node, env: &mut Environment) {
        if node.kind() == "call" {
            read_call(node, self.source, env, self.found);
            return;
        }
        if node.kind() != "assignment" {
            return;
        }
        assign(node, self.source, env);
        env.retain(|name, _| !self.captured.contains(name));
        for slots in env.values_mut() {
            forget_held(slots, |held| self.shadowed.contains(held));
        }
        env.retain(|_, slots| !slots.get(FROM).is_some_and(|from| self.calls_a_local(from)));
    }

    /// `call:make` where `make` is bound in this scope: not the declaration
    /// of that name, so its returns are not what the call handed back.
    fn calls_a_local(&self, from: &str) -> bool {
        from.strip_prefix("call:")
            .is_some_and(|called| self.shadowed.contains(called))
    }

    /// Every CONDITION of an `if`, run before the branch is decided.
    ///
    /// An `elif` condition among them: it is evaluated on the path that skips its
    /// own body too, so a call in it invalidates on every path.
    fn run_conditions(&mut self, arms: &[Node], env: &mut Environment, depth: u32) {
        for arm in arms {
            match arm.kind() {
                "block" | "else_clause" => {}
                "elif_clause" => {
                    if let Some(condition) = arm.child_by_field_name("condition") {
                        self.run(condition, env, depth - 1);
                    }
                }
                _ => self.run(*arm, env, depth - 1),
            }
        }
    }

    /// One outcome per arm, each run on the state before the branch, and whether
    /// an `else` covered the last path.
    fn run_arms(
        &mut self,
        arms: &[Node],
        before: &Environment,
        depth: u32,
    ) -> (Vec<Environment>, bool) {
        let mut outcomes = Vec::new();
        let mut has_else = false;
        for arm in arms {
            let body = match arm.kind() {
                "block" => Some(*arm),
                "elif_clause" => arm_body(*arm),
                "else_clause" => {
                    has_else = true;
                    arm_body(*arm)
                }
                _ => None,
            };
            if let Some(body) = body {
                let mut path = before.clone();
                self.run(body, &mut path, depth - 1);
                outcomes.push(path);
            }
        }
        (outcomes, has_else)
    }

    /// An `if`, joined over its arms.
    ///
    /// With no `else`, the state that skipped the whole thing is one of the paths
    /// — which is why `d = {"k": a}` then `if x: d = {"k": b}` proves nothing.
    fn run_branches(&mut self, node: Node, env: &mut Environment, depth: u32) {
        let mut walk = node.walk();
        let arms: Vec<Node> = node.named_children(&mut walk).collect();
        self.run_conditions(&arms, env, depth);
        let before = env.clone();
        let (mut outcomes, has_else) = self.run_arms(&arms, &before, depth);
        if !has_else {
            outcomes.push(before);
        }
        *env = join_all(outcomes);
    }

    /// A loop cannot export facts that hold only after executing its body.
    fn run_maybe(&mut self, node: Node, env: &mut Environment, depth: u32) {
        forget_what_it_writes(node, self.source, env);
        self.run_children(node, env, depth);
        forget_what_it_writes(node, self.source, env);
    }
}

/// Every call on a subscript, with no target yet.
///
/// Recorded even when nothing is proved, so that no later name heuristic reads
/// the punctuation of `d["a.b"]` as a receiver path. A proven read replaces the
/// unproven one by byte span.
fn every_read_unproven(tree: &Tree, source: &str, found: &mut Vec<Read>) {
    crate::parser::walk_tree(tree.root_node(), &mut |node| {
        if node.kind() != "call" {
            return;
        }
        let Some(called) = node
            .child_by_field_name("function")
            .filter(|n| n.kind() == "subscript")
        else {
            return;
        };
        found.push(Read {
            line: super::super::call_site_line(node),
            column: super::super::call_site_column(node),
            span: (node.start_byte(), node.end_byte()),
            callee: super::super::called_expression_text(called, source),
            held: None,
            through: None,
            keyed_by: None,
        });
    });
}

/// What a function's parameters hold on entry: each comes from the callers.
///
/// A name a nested scope uses is left out, as it is everywhere here.
fn what_the_parameters_hold(
    scope: Node,
    source: &str,
    captured: &std::collections::HashSet<String>,
) -> Environment {
    let mut env = Environment::new();
    let Some(params) = scope
        .up()
        .filter(|n| n.kind() == "function_definition")
        .and_then(|n| n.child_by_field_name("parameters"))
    else {
        return env;
    };
    for param in named_children_of(params) {
        let name = match param.kind() {
            "identifier" => Some(param),
            "typed_parameter" => param.named_child(0),
            "default_parameter" | "typed_default_parameter" => param.child_by_field_name("name"),
            _ => None,
        };
        let Some(name) = name.and_then(|n| plain_name(n, source)) else {
            continue;
        };
        if !captured.contains(&name) {
            let from = Slots::from([(FROM.to_string(), format!("param:{name}"))]);
            env.insert(name, from);
        }
    }
    env
}

/// The name of the function a scope is the body of.
fn function_of<'s>(scope: Node, source: &'s str) -> Option<&'s str> {
    let function = scope.up().filter(|n| n.kind() == "function_definition")?;
    Some(node_text(function.child_by_field_name("name")?, source))
}

/// Every scope in the file: the module, and the body of each definition —
/// including the ones written inside control flow.
fn scopes_of(tree: &Tree) -> Vec<Node<'_>> {
    let mut scopes = vec![tree.root_node()];
    let mut pending = vec![tree.root_node()];
    while let Some(node) = pending.pop() {
        if matches!(node.kind(), "function_definition" | "class_definition") {
            if let Some(body) = node.child_by_field_name("body") {
                scopes.push(body);
            }
        }
        pending.extend(named_children_of(node));
    }
    scopes
}

/// Every name a nested definition or lambda may reach in this scope.
///
/// Such a scope can keep a reference and mutate it on a later call, so a
/// container whose name it mentions is not followed here. A name the nested
/// scope binds itself — a parameter, an assignment — is its own and not this
/// scope's, as Python decides it: `def func1(d)` does not reach the caller's
/// `d`. A nested scope that declares `global` or `nonlocal` gets no such
/// exception. A deeper scope's names all count, its own included: that only
/// loses coverage.
fn names_a_nested_scope_uses(scope: Node, source: &str) -> std::collections::HashSet<String> {
    let mut captured = std::collections::HashSet::new();
    crate::parser::walk_tree(scope, &mut |node| {
        if !ITS_OWN_SCOPE.contains(&node.kind()) {
            return;
        }
        let own = names_a_scope_keeps(node, source);
        let mut pending = named_children_of(node);
        while let Some(inner) = pending.pop() {
            if ITS_OWN_SCOPE.contains(&inner.kind()) {
                continue;
            }
            if inner.kind() == "identifier" {
                let name = node_text(inner, source);
                if !own.contains(name) {
                    captured.insert(name.to_string());
                }
            }
            pending.extend(named_children_of(inner));
        }
    });
    captured
}

/// The names a nested definition binds for itself: its parameters and what
/// its body assigns. None at all where it declares `global` or `nonlocal`,
/// or where a parameter's default or annotation is written — those are read
/// in the scope around it, and this does not tell them apart.
fn names_a_scope_keeps(node: Node, source: &str) -> std::collections::HashSet<String> {
    let mut declares_elsewhere = false;
    crate::parser::walk_tree(node, &mut |n| {
        if matches!(
            n.kind(),
            "global_statement"
                | "nonlocal_statement"
                | "default_parameter"
                | "typed_parameter"
                | "typed_default_parameter"
        ) {
            declares_elsewhere = true;
        }
    });
    match node.child_by_field_name("body") {
        Some(body) if !declares_elsewhere => names_the_scope_binds(body, source),
        _ => std::collections::HashSet::new(),
    }
}

/// Every name this scope binds: its parameters, and anything it assigns.
///
/// A slot holding one of these does not name a file-level declaration, so it is
/// not handed to resolution as if it did.
fn names_the_scope_binds(scope: Node, source: &str) -> std::collections::HashSet<String> {
    let mut shadowed = std::collections::HashSet::new();
    let note = |node: Node, into: &mut std::collections::HashSet<String>| {
        crate::parser::walk_tree(node, &mut |n| {
            if n.kind() == "identifier" {
                into.insert(node_text(n, source).to_string());
            }
        });
    };
    if let Some(params) = scope.up().and_then(|n| n.child_by_field_name("parameters")) {
        note(params, &mut shadowed);
    }
    let mut pending = vec![scope];
    while let Some(n) = pending.pop() {
        if ITS_OWN_SCOPE.contains(&n.kind()) {
            continue;
        }
        let binds = matches!(
            n.kind(),
            "assignment" | "augmented_assignment" | "for_statement"
        );
        let target = n
            .child_by_field_name("left")
            .filter(|left| matches!(left.kind(), "identifier" | "pattern_list" | "tuple_pattern"));
        if let (true, Some(left)) = (binds, target) {
            note(left, &mut shadowed);
        }
        pending.extend(named_children_of(n));
    }
    shadowed
}

/// Every call written on a container slot, with what that slot holds where this
/// reader can prove it.
///
/// Each scope starts empty, so no file-wide name match can import another
/// scope's assignment, and each read carries its own byte span so two reads on
/// one line stay two.
pub(crate) fn collect_subscript_reads(tree: &Tree, source: &str) -> Facts {
    let mut found = Facts::default();
    every_read_unproven(tree, source, &mut found.reads);
    let mut recorded = RecordedReturns::default();
    for scope in scopes_of(tree) {
        let captured = names_a_nested_scope_uses(scope, source);
        let shadowed = names_the_scope_binds(scope, source);
        let mut env = what_the_parameters_hold(scope, source, &captured);
        let mut proving = Proving {
            source,
            captured: &captured,
            shadowed: &shadowed,
            found: &mut found,
            function: function_of(scope, source),
            stopped: false,
        };
        proving.run(scope, &mut env, DEEPEST);
        // A return this walk did not reach — after a branch that stopped it —
        // proves nothing, and must say so.
        note_unreached_returns(scope, source, &mut found, &mut recorded);
    }
    found.reads = found
        .reads
        .into_iter()
        .map(|read| (read.span, read))
        .collect::<std::collections::BTreeMap<_, _>>()
        .into_values()
        .collect();
    found
}

/// The returns already in `found.returned`, by line and function, kept up
/// as it grows: asking the whole list for every `return` cost the square of a
/// file's functions.
#[derive(Default)]
struct RecordedReturns {
    seen: std::collections::HashSet<(u32, String)>,
    indexed: usize,
}

impl RecordedReturns {
    /// Take in what was recorded since the last call.
    fn catch_up(&mut self, returned: &[Returned]) {
        for r in &returned[self.indexed..] {
            self.seen.insert((r.line, r.function.clone()));
        }
        self.indexed = returned.len();
    }
}

/// Every `return` of a function body the walk did not record, recorded as
/// proving nothing — unless it hands back nothing at all.
fn note_unreached_returns(
    scope: Node,
    source: &str,
    found: &mut Facts,
    recorded: &mut RecordedReturns,
) {
    let Some(function) = function_of(scope, source) else {
        return;
    };
    recorded.catch_up(&found.returned);
    let mut pending = named_children_of(scope);
    while let Some(node) = pending.pop() {
        if ITS_OWN_SCOPE.contains(&node.kind()) {
            continue;
        }
        if node.kind() == "return_statement" {
            let line = super::super::call_site_line(node);
            let value = named_children_of(node).into_iter().next();
            let known = recorded.seen.contains(&(line, function.to_string()));
            if !known && value.is_some_and(|v| v.kind() != "none") {
                found.returned.push(Returned {
                    line,
                    function: function.to_string(),
                    slots: None,
                });
                recorded.catch_up(&found.returned);
            }
        }
        pending.extend(named_children_of(node));
    }
}

/// A typed constant key. Unsupported constants deliberately remain unknown.
pub(super) fn slot_key(node: tree_sitter::Node, source: &str) -> Option<String> {
    constant_key(node, source)
}

/// A plain name, and nothing else.
///
/// A slot filled with a call's RESULT or with an expression says nothing about
/// which function a later `d[k]()` reaches.
pub(super) fn plain_name(node: tree_sitter::Node, source: &str) -> Option<String> {
    if node.kind() != "identifier" {
        return None;
    }
    let name = node_text(node, source).trim();
    (!name.is_empty()).then(|| name.to_string())
}

/// The slots a STARRED target holds.
///
/// `a, *rest, c = f1, f2, f3, f4` puts `f2` and `f3` in `rest`, read back as
/// `rest[0]` and `rest[1]`. The names around it are bound by the parent's `bound_pairs`;
/// this is the one target that holds a container rather than a name.
fn starred_slots(
    left: tree_sitter::Node,
    right: tree_sitter::Node,
    source: &str,
    line: u32,
    found: &mut Vec<(u32, String, String, String)>,
) {
    if !matches!(right.kind(), "expression_list" | "tuple" | "list") {
        return;
    }
    let names = named_children_of(left);
    let values = named_children_of(right);
    let Some(at) = names.iter().position(|n| n.kind() == "list_splat_pattern") else {
        return;
    };
    if values.len() + 1 < names.len() {
        return;
    }
    let Some(starred) = crate::parser::first_of_kind(names[at], &["identifier"])
        .and_then(|inner| plain_name(inner, source))
    else {
        return;
    };
    let last = values.len() - (names.len() - at - 1);
    for (slot, value) in values[at..last].iter().enumerate() {
        if let Some(held) = plain_name(*value, source) {
            found.push((line, starred.clone(), format!("int:{slot}"), held));
        }
    }
}

/// The named children of a node, as a list.
pub(super) fn named_children_of<'t>(node: tree_sitter::Node<'t>) -> Vec<tree_sitter::Node<'t>> {
    let mut walk = node.walk();
    node.named_children(&mut walk).collect()
}
