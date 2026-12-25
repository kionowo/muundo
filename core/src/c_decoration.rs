//! What a C or C++ tree writes around its declarations that no grammar reads:
//! decoration macros, and the shape of its `#if` chains.
//!
//! `MODELICA_EXPORT void f(void) {…}` is a plain declaration to the compiler
//! and a declaration with a stray word in front of it to tree-sitter, which
//! then loses the function and, with it, everything its error swallowed:
//! 21 of the 25 files of the Modelica Standard Library's C sources were read
//! partially for that and the two causes beside it. The tree itself says what
//! the word is — `#define MODELICA_EXPORT extern "C"`, or nothing at all,
//! often in another file — so the name is blanked where it is used, over its
//! own bytes, and every position stays where it was.
//!
//! A macro NAME is decoration when EVERY definition of it, anywhere in the
//! tree, has a body made only of storage and function specifiers, calling
//! conventions, `extern "C"`, `__declspec(…)`, `__attribute__((…))`,
//! `[[…]]`, and other decoration macros. One definition that is anything else
//! — `#define N 4` beside `#define N` — and the name is left alone.
//!
//! This module holds the table and the scanning both the table and the
//! repair loop (`parser::c_repair`) stand on: which bytes are code and which
//! are comments, strings or directives, and where the `#if` chains are.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use serde::{Deserialize, Serialize};

/// What a byte of a C or C++ text is part of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Class {
    Code,
    Comment,
    /// Inside a string or character literal, quotes included.
    Literal,
    /// A preprocessor directive, its continuation lines and the comments in
    /// it included; the newline that ends it is not.
    Directive,
}

/// Where the scan of a text is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scan {
    Normal,
    Block,
    Line,
    Quoted(u8),
}

/// The state of [`classify`]: the text, what each byte of it is so far, and
/// where the scan stands.
struct Scanner<'a> {
    src: &'a [u8],
    out: Vec<Class>,
    state: Scan,
    in_directive: bool,
    /// Only whitespace has been seen on this line.
    line_blank: bool,
}

impl Scanner<'_> {
    /// Whether the newline at `at` is escaped by a `\`.
    fn continued(&self, at: usize) -> bool {
        let mut before = at;
        if before > 0 && self.src[before - 1] == b'\r' {
            before -= 1;
        }
        before > 0 && self.src[before - 1] == b'\\'
    }

    /// A newline: it ends a line comment, a literal and a directive, unless a
    /// `\` continues the line or a block comment spans it.
    fn newline(&mut self, at: usize) {
        let cont = self.continued(at);
        let goes_on = cont || self.state == Scan::Block;
        if self.in_directive && goes_on {
            self.out[at] = Class::Directive;
        }
        if !cont && matches!(self.state, Scan::Line | Scan::Quoted(_)) {
            self.state = Scan::Normal;
        }
        if !goes_on {
            self.in_directive = false;
            self.line_blank = true;
        }
    }

    /// The byte at `at` and the class of what starts there, with how many
    /// bytes it is.
    fn step(&mut self, at: usize) -> (usize, Class) {
        let byte = self.src[at];
        let next = self.src.get(at + 1).copied();
        match self.state {
            Scan::Normal => self.in_code(at, byte, next),
            Scan::Block => {
                if byte == b'*' && next == Some(b'/') {
                    self.state = Scan::Normal;
                    return (2, Class::Comment);
                }
                (1, Class::Comment)
            }
            Scan::Line => (1, Class::Comment),
            Scan::Quoted(quote) => {
                if byte == b'\\' && next.is_some_and(|n| n != b'\n') {
                    return (2, Class::Literal);
                }
                if byte == quote {
                    self.state = Scan::Normal;
                }
                (1, Class::Literal)
            }
        }
    }

    /// A byte outside any comment or literal.
    fn in_code(&mut self, at: usize, byte: u8, next: Option<u8>) -> (usize, Class) {
        if byte == b'#' && self.line_blank && !self.in_directive {
            self.in_directive = true;
        }
        if !byte.is_ascii_whitespace() {
            self.line_blank = false;
        }
        // A `'` after a digit is a digit separator, not a character literal.
        let separator = at > 0 && self.src[at - 1].is_ascii_digit() && !self.in_directive;
        let Some((len, class, state)) = opening(byte, next, separator) else {
            return (1, Class::Code);
        };
        self.state = state;
        (len, class)
    }
}

/// What a byte opens, if it opens a comment or a literal: its length, its
/// class, and the state it leaves the scan in.
fn opening(byte: u8, next: Option<u8>, separator: bool) -> Option<(usize, Class, Scan)> {
    match (byte, next) {
        (b'/', Some(b'*')) => Some((2, Class::Comment, Scan::Block)),
        (b'/', Some(b'/')) => Some((2, Class::Comment, Scan::Line)),
        (b'"', _) => Some((1, Class::Literal, Scan::Quoted(b'"'))),
        (b'\'', _) if !separator => Some((1, Class::Literal, Scan::Quoted(b'\''))),
        _ => None,
    }
}

/// Classify every byte of `src`.
///
/// A directive is a `#` that opens a line, to the first newline that no `\`
/// continues and no block comment spans. Comments and literals are read as the
/// preprocessor reads them, which is all the repair needs: it never wants to
/// touch a name that sits in one.
pub(crate) fn classify(src: &[u8]) -> Vec<Class> {
    let mut scanner = Scanner {
        src,
        out: vec![Class::Code; src.len()],
        state: Scan::Normal,
        in_directive: false,
        line_blank: true,
    };
    let mut at = 0usize;
    while at < src.len() {
        if src[at] == b'\n' {
            scanner.newline(at);
            at += 1;
            continue;
        }
        let (len, class) = scanner.step(at);
        let class = if scanner.in_directive {
            Class::Directive
        } else {
            class
        };
        let end = (at + len).min(src.len());
        scanner.out[at..end].fill(class);
        at = end;
    }
    scanner.out
}

/// One preprocessor directive: where it is, its keyword, and the rest of it
/// with continuations joined and comments gone.
#[derive(Debug, Clone)]
pub(crate) struct Directive {
    pub(crate) range: Range<usize>,
    pub(crate) keyword: String,
    pub(crate) rest: String,
}

/// Every directive of `src`, in order.
pub(crate) fn directives(src: &[u8], classes: &[Class]) -> Vec<Directive> {
    let mut found = Vec::new();
    let mut at = 0usize;
    while at < src.len() {
        if classes[at] != Class::Directive {
            at += 1;
            continue;
        }
        let start = at;
        while at < src.len() && classes[at] == Class::Directive {
            at += 1;
        }
        let text = String::from_utf8_lossy(&src[start..at])
            .replace("\\\r\n", " ")
            .replace("\\\n", " ");
        let text = without_comments(&text);
        let after_hash = text
            .trim_start()
            .strip_prefix('#')
            .unwrap_or("")
            .trim_start();
        let keyword: String = after_hash
            .chars()
            .take_while(|c| c.is_ascii_alphabetic())
            .collect();
        let rest = after_hash[keyword.len()..].trim().to_string();
        found.push(Directive {
            range: start..at,
            keyword,
            rest,
        });
    }
    found
}

/// A text with its comments replaced by a space each.
fn without_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        let block = rest.find("/*");
        let line = rest.find("//");
        match (block, line) {
            (Some(b), l) if l.is_none_or(|l| b < l) => {
                out.push_str(&rest[..b]);
                out.push(' ');
                rest = rest[b + 2..].split_once("*/").map_or("", |(_, tail)| tail);
            }
            (_, Some(l)) => {
                out.push_str(&rest[..l]);
                return out;
            }
            _ => {
                out.push_str(rest);
                return out;
            }
        }
    }
}

/// A macro definition, as far as decoration goes.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct MacroDef {
    /// The name defined.
    pub name: String,
    /// `#define F(x)` and not `#define F`.
    pub function_like: bool,
    /// The macro names the body is made of when it is made only of what
    /// decoration is made of; `None` when it is anything else.
    pub refs: Option<Vec<String>>,
}

/// Every `#define` of a C or C++ text.
pub(crate) fn defined_macros(source: &str) -> Vec<MacroDef> {
    let bytes = source.as_bytes();
    if !bytes.contains(&b'#') {
        return Vec::new();
    }
    let classes = classify(bytes);
    directives(bytes, &classes)
        .into_iter()
        .filter(|d| d.keyword == "define")
        .filter_map(|d| a_definition(&d.rest))
        .collect()
}

/// `NAME body` or `NAME(x) body`, written after `#define`.
fn a_definition(text: &str) -> Option<MacroDef> {
    let name_end = text
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(text.len());
    let (name, rest) = text.split_at(name_end);
    if name.is_empty() || name.starts_with(|c: char| c.is_ascii_digit()) {
        return None;
    }
    let (function_like, body) = match rest.strip_prefix('(') {
        Some(parameters) => (true, parameters.split_once(')').map_or("", |(_, b)| b)),
        None => (false, rest),
    };
    Some(MacroDef {
        name: name.to_string(),
        function_like,
        refs: decoration_refs(body),
    })
}

/// Words that are decoration by themselves.
const DECORATION_WORDS: &[&str] = &[
    "extern",
    "static",
    "inline",
    "__inline",
    "__inline__",
    "__forceinline",
    "const",
    "volatile",
    "register",
    "_Noreturn",
    "noreturn",
    "__restrict",
    "__restrict__",
    "restrict",
    "__cdecl",
    "__stdcall",
    "__fastcall",
    "WINAPI",
    "CALLBACK",
    "APIENTRY",
    "__extension__",
];

/// Words that open a parenthesised argument that is decoration whole.
const ATTRIBUTE_WORDS: &[&str] = &["__declspec", "__attribute__", "__attribute"];

/// The macro names a body is made of, if it is made of nothing but
/// decoration: `extern "C"`, `__declspec(dllexport)`, `__attribute__((x))`,
/// `[[noreturn]]`, specifiers, and names left for the table to judge.
fn decoration_refs(body: &str) -> Option<Vec<String>> {
    let bytes = body.as_bytes();
    let mut refs = Vec::new();
    let mut at = 0usize;
    loop {
        at += blanks_from(bytes, at);
        let Some(&byte) = bytes.get(at) else {
            return Some(refs);
        };
        if byte.is_ascii_alphabetic() || byte == b'_' {
            at = after_a_decoration_word(body, at, &mut refs)?;
        } else if byte == b'[' && bytes.get(at + 1) == Some(&b'[') {
            at = balanced(bytes, at, b'[', b']')?;
        } else {
            return None;
        }
    }
}

/// How many whitespace bytes there are from `at`.
fn blanks_from(bytes: &[u8], at: usize) -> usize {
    bytes[at..]
        .iter()
        .take_while(|b| b.is_ascii_whitespace())
        .count()
}

/// Where the word at `at` and what it takes end, when it is decoration; a
/// name left for the table is added to `refs`.
fn after_a_decoration_word(body: &str, at: usize, refs: &mut Vec<String>) -> Option<usize> {
    let bytes = body.as_bytes();
    let end = at + bytes[at..].iter().take_while(|b| is_word(**b)).count();
    let word = &body[at..end];
    let after = end + blanks_from(bytes, end);
    let opens = bytes.get(after) == Some(&b'(');
    if ATTRIBUTE_WORDS.contains(&word) {
        return opens.then(|| balanced(bytes, after, b'(', b')')).flatten();
    }
    if word == "extern" {
        if bytes.get(after) != Some(&b'"') {
            return Some(end);
        }
        let close = after + 1 + bytes[after + 1..].iter().position(|b| *b == b'"')?;
        return matches!(&body[after + 1..close], "C" | "C++").then_some(close + 1);
    }
    if DECORATION_WORDS.contains(&word) {
        return Some(end);
    }
    refs.push(word.to_string());
    if opens {
        return balanced(bytes, after, b'(', b')');
    }
    Some(end)
}

/// Where the group opened at `open` ends, one past its closer.
fn balanced(bytes: &[u8], open: usize, opener: u8, closer: u8) -> Option<usize> {
    let mut depth = 0usize;
    for (at, byte) in bytes.iter().enumerate().skip(open) {
        if *byte == opener {
            depth += 1;
        } else if *byte == closer {
            depth = depth.checked_sub(1)?;
            if depth == 0 {
                return Some(at + 1);
            }
        }
    }
    None
}

/// A byte an identifier may be made of. The one predicate for it: the parser,
/// the macro-syntax scan and the language-server call finder all ask this
/// question, and four copies is how they would come to disagree.
pub(crate) fn is_word(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// Where the group opened at `open` ends, counting only code bytes: one past
/// its closing `)`.
pub(crate) fn balanced_code(src: &[u8], classes: &[Class], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for at in open..src.len() {
        if classes[at] != Class::Code {
            continue;
        }
        match src[at] {
            b'(' => depth += 1,
            b')' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(at + 1);
                }
            }
            _ => {}
        }
    }
    None
}

/// Replace the bytes of `range` by spaces, keeping line breaks.
pub(crate) fn blank(bytes: &mut [u8], range: Range<usize>) {
    for byte in &mut bytes[range] {
        if *byte != b'\n' && *byte != b'\r' {
            *byte = b' ';
        }
    }
}

/// What the whole tree defines, as far as the parse needs it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct TreeMacros {
    /// Every macro name any file defines.
    defined: BTreeSet<String>,
    /// The names some definition gives parameters to.
    function_like: BTreeSet<String>,
    /// The decoration names, with whether they take arguments.
    decoration: BTreeMap<String, bool>,
    digest: String,
}

impl TreeMacros {
    /// The table of a tree's definitions.
    pub(crate) fn of<'d>(defs: impl Iterator<Item = &'d MacroDef>) -> Self {
        let mut by_name: BTreeMap<&str, Vec<&MacroDef>> = BTreeMap::new();
        for def in defs {
            by_name.entry(def.name.as_str()).or_default().push(def);
        }
        let keyword =
            |name: &str| DECORATION_WORDS.contains(&name) || ATTRIBUTE_WORDS.contains(&name);
        let mut candidates: BTreeSet<&str> = by_name
            .iter()
            .filter(|(name, defs)| !keyword(name) && defs.iter().all(|d| d.refs.is_some()))
            .map(|(name, _)| *name)
            .collect();
        // Greatest fixpoint: drop a name resting on one that is not decoration.
        loop {
            let before = candidates.len();
            let keep: BTreeSet<&str> = candidates
                .iter()
                .copied()
                .filter(|name| {
                    by_name[name].iter().all(|d| {
                        d.refs
                            .iter()
                            .flatten()
                            .all(|r| r == name || candidates.contains(r.as_str()))
                    })
                })
                .collect();
            candidates = keep;
            if candidates.len() == before {
                break;
            }
        }
        let table = Self {
            defined: by_name.keys().map(|n| n.to_string()).collect(),
            function_like: by_name
                .iter()
                .filter(|(_, defs)| defs.iter().any(|d| d.function_like))
                .map(|(n, _)| n.to_string())
                .collect(),
            decoration: candidates
                .iter()
                .map(|n| (n.to_string(), by_name[n].iter().any(|d| d.function_like)))
                .collect(),
            digest: String::new(),
        };
        table.with_digest()
    }

    /// The table with the digest of what it holds.
    fn with_digest(mut self) -> Self {
        let mut hasher = blake3::Hasher::new();
        let kinds: [(&str, Vec<&str>); 3] = [
            ("defined", self.defined.iter().map(String::as_str).collect()),
            (
                "function_like",
                self.function_like.iter().map(String::as_str).collect(),
            ),
            (
                "decoration",
                self.decoration
                    .iter()
                    .flat_map(|(n, f)| [n.as_str(), if *f { "()" } else { "" }])
                    .collect(),
            ),
        ];
        for (kind, parts) in kinds {
            for part in std::iter::once(kind).chain(parts) {
                hasher.update(&(part.len() as u64).to_le_bytes());
                hasher.update(part.as_bytes());
            }
        }
        self.digest = hasher.finalize().to_hex().to_string();
        self
    }

    /// Whether the tree defines nothing.
    pub(crate) fn is_empty(&self) -> bool {
        self.defined.is_empty()
    }

    /// A digest of everything that changes how a file is read.
    pub(crate) fn digest(&self) -> &str {
        &self.digest
    }

    /// Whether some file of the tree defines this name.
    pub(crate) fn defines(&self, name: &str) -> bool {
        self.defined.contains(name)
    }

    /// Whether this name is defined, and only ever as decoration.
    pub(crate) fn is_decoration(&self, name: &str) -> bool {
        self.decoration.contains_key(name)
    }

    /// Whether some definition of this name takes parameters.
    pub(crate) fn is_function_like(&self, name: &str) -> bool {
        self.function_like.contains(name)
    }
}

/// The text with every use of a decoration macro blanked, byte for byte, or
/// `None` where it uses none.
///
/// Comments, literals and directives are left as they are. A function-like
/// decoration macro goes with its arguments; written without them it is not
/// a use.
pub(crate) fn blank_decoration_uses(src: &[u8], tree: &TreeMacros) -> Option<Vec<u8>> {
    if tree.decoration.is_empty() {
        return None;
    }
    let classes = classify(src);
    let mut out: Option<Vec<u8>> = None;
    let mut at = 0usize;
    while at < src.len() {
        let starts_a_word = classes[at] == Class::Code
            && (src[at].is_ascii_alphabetic() || src[at] == b'_')
            && (at == 0 || !is_word(src[at - 1]));
        if !starts_a_word {
            at += 1;
            continue;
        }
        let end = at + src[at..].iter().take_while(|b| is_word(**b)).count();
        match the_use_of_a_decoration(src, &classes, tree, at..end) {
            Some(stop) => {
                blank(out.get_or_insert_with(|| src.to_vec()), at..stop);
                at = stop;
            }
            None => at = end,
        }
    }
    out
}

/// Where the use of the word at `word` ends, when it is a decoration macro
/// used: the word itself, or its arguments too.
fn the_use_of_a_decoration(
    src: &[u8],
    classes: &[Class],
    tree: &TreeMacros,
    word: Range<usize>,
) -> Option<usize> {
    let name = std::str::from_utf8(&src[word.clone()]).ok()?;
    let takes_arguments = *tree.decoration.get(name)?;
    if !takes_arguments {
        return Some(word.end);
    }
    let open = word.end + blanks_from(src, word.end);
    (src.get(open) == Some(&b'('))
        .then(|| balanced_code(src, classes, open))
        .flatten()
}

/// One branch of an `#if` chain.
#[derive(Debug, Clone)]
pub(crate) struct Branch {
    /// The `#if`, `#elif` or `#else` line.
    pub(crate) directive: Range<usize>,
    /// `if`, `ifdef`, `ifndef`, `elif` or `else`.
    pub(crate) keyword: String,
    /// The condition, comments gone.
    pub(crate) condition: String,
    /// What the branch holds, up to the next directive of the chain.
    pub(crate) content: Range<usize>,
}

/// An `#if` … `#endif`, with its branches.
#[derive(Debug, Clone)]
pub(crate) struct Chain {
    pub(crate) branches: Vec<Branch>,
    /// The `#endif` line.
    pub(crate) end: Range<usize>,
}

impl Chain {
    /// Where the chain starts and ends.
    pub(crate) fn span(&self) -> Range<usize> {
        self.branches[0].directive.start..self.end.end
    }
}

/// A directive of a chain: where it is, its keyword and its condition.
type Part = (Range<usize>, String, String);

/// Every balanced `#if` chain of a text. A chain left open, or an `#endif`
/// with nothing open, is not one.
pub(crate) fn conditional_chains(src: &[u8], classes: &[Class]) -> Vec<Chain> {
    let mut chains = Vec::new();
    let mut open: Vec<Vec<Part>> = Vec::new();
    for d in directives(src, classes) {
        let entry: Part = (d.range.clone(), d.keyword.clone(), d.rest.clone());
        match d.keyword.as_str() {
            "if" | "ifdef" | "ifndef" => open.push(vec![entry]),
            "elif" | "else" => {
                if let Some(top) = open.last_mut() {
                    top.push(entry);
                }
            }
            "endif" => {
                let Some(parts) = open.pop() else { continue };
                let branches = parts
                    .iter()
                    .enumerate()
                    .map(|(k, (range, keyword, condition))| {
                        let stop = parts.get(k + 1).map_or(d.range.start, |p| p.0.start);
                        Branch {
                            directive: range.clone(),
                            keyword: keyword.clone(),
                            condition: condition.clone(),
                            content: range.end..stop.max(range.end),
                        }
                    })
                    .collect();
                chains.push(Chain {
                    branches,
                    end: d.range,
                });
            }
            _ => {}
        }
    }
    chains
}

/// Which branch of a chain to read, and `None` for none of them.
///
/// Branches whose condition is literally `0` are skipped. Then the first
/// branch that is likelier than the rest: an `#ifdef X` or `defined(X)` of a
/// macro the tree defines, an `#ifndef X` or `!defined(X)` of one it does
/// not, or a literal `1`. Else the first branch there is. A chain of nothing
/// but `#if 0` reads none.
pub(crate) fn branch_to_read(chain: &Chain, tree: &TreeMacros) -> Option<usize> {
    let live: Vec<usize> = chain
        .branches
        .iter()
        .enumerate()
        .filter(|(_, b)| !(b.keyword != "else" && b.condition.trim() == "0"))
        .map(|(k, _)| k)
        .collect();
    live.iter()
        .copied()
        .find(|k| likelier(&chain.branches[*k], tree))
        .or_else(|| live.first().copied())
}

/// Whether a branch's condition holds in a tree that defines `tree`'s names.
fn likelier(branch: &Branch, tree: &TreeMacros) -> bool {
    let condition = branch.condition.trim();
    match branch.keyword.as_str() {
        "ifdef" => tree.defines(condition),
        "ifndef" => !tree.defines(condition),
        "if" | "elif" => {
            if condition == "1" {
                return true;
            }
            let (negated, rest) = match condition.strip_prefix('!') {
                Some(rest) => (true, rest.trim_start()),
                None => (false, condition),
            };
            let Some(name) = rest.strip_prefix("defined") else {
                return false;
            };
            let name = name
                .trim()
                .trim_start_matches('(')
                .trim_end_matches(')')
                .trim();
            let is_a_name = !name.is_empty() && name.bytes().all(is_word);
            is_a_name && (tree.defines(name) != negated)
        }
        _ => false,
    }
}

/// The text with a chain reduced to one branch: its directives gone, and the
/// content of every other branch.
pub(crate) fn reduced_to(src: &[u8], chain: &Chain, keep: Option<usize>) -> Vec<u8> {
    let mut out = src.to_vec();
    for (k, branch) in chain.branches.iter().enumerate() {
        blank(&mut out, branch.directive.clone());
        if Some(k) != keep {
            blank(&mut out, branch.content.clone());
        }
    }
    blank(&mut out, chain.end.clone());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn defs(sources: &[&str]) -> TreeMacros {
        let all: Vec<MacroDef> = sources.iter().flat_map(|s| defined_macros(s)).collect();
        TreeMacros::of(all.iter())
    }

    /// `#define MODELICA_EXPORT extern "C"` in one branch and an empty one in
    /// the other are both decoration; a name any one definition makes
    /// something else is not.
    #[test]
    fn a_name_is_decoration_only_when_every_definition_of_it_is() {
        let tree = defs(&[
            "#if X\n#define MODELICA_EXPORT extern \"C\"\n#else\n#define MODELICA_EXPORT\n#endif\n\
             #define MODELICA_NORETURN __declspec(noreturn)\n\
             #define MODELICA_NONNULLATTR __attribute__((nonnull))\n\
             #define _In_z_\n#define SAL _In_z_\n#define NOT_ONE 4\n\
             #define MIXED\n#define MIXED 1\n#define FMT(f) __attribute__((format(printf, f, 0)))\n\
             #define TYPED static int\n#define HEADER_H\n",
        ]);
        for name in [
            "MODELICA_EXPORT",
            "MODELICA_NORETURN",
            "MODELICA_NONNULLATTR",
            "_In_z_",
            "SAL",
            "FMT",
        ] {
            assert!(tree.is_decoration(name), "{name}");
        }
        for name in ["NOT_ONE", "MIXED", "TYPED"] {
            assert!(!tree.is_decoration(name), "{name}");
            assert!(tree.defines(name), "{name}");
        }
        assert!(tree.is_function_like("FMT"));
    }

    /// A name that is decoration only through a macro the tree does not define
    /// (a system header's) is not decoration here.
    #[test]
    fn a_decoration_resting_on_an_unknown_name_is_not_decoration() {
        let tree = defs(&["#define API LIBRARY_EXPORT\n#define A B\n#define B A\n"]);
        assert!(!tree.is_decoration("API"));
        assert!(tree.is_decoration("A") && tree.is_decoration("B"));
    }

    /// Continuations and comments in a body are read as the preprocessor does.
    #[test]
    fn a_continued_body_with_comments_is_still_read_whole() {
        let tree = defs(&[
            "#define EXP \\\n  /* the export */ extern \"C\" \\\n  __declspec(dllexport) // x\n",
        ]);
        assert!(tree.is_decoration("EXP"));
    }

    /// Comments, strings and directive lines mention the name without using it.
    #[test]
    fn a_use_outside_code_is_left_alone() {
        let tree = defs(&["#define EXP\n"]);
        let src = "// EXP here\nchar *s = \"EXP\";\n#if EXP\n#endif\nEXP int x;\n";
        let out = blank_decoration_uses(src.as_bytes(), &tree).expect("one use is blanked");
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "// EXP here\nchar *s = \"EXP\";\n#if EXP\n#endif\n    int x;\n"
        );
    }

    /// A function-like decoration macro takes its arguments with it, across
    /// lines; one written without arguments is not an invocation.
    #[test]
    fn a_function_like_decoration_takes_its_arguments() {
        let tree = defs(&["#define FMT(f) __attribute__((format(printf, f, 0)))\n"]);
        let src = "void log(const char *f) FMT(1,\n 2);\nint FMT;\n";
        let out = blank_decoration_uses(src.as_bytes(), &tree).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "void log(const char *f)       \n   ;\nint FMT;\n"
        );
    }

    /// A text of directives: nesting, continuations, and a `#if` in a comment.
    #[test]
    fn chains_nest_and_a_commented_directive_is_not_one() {
        let src = b"/* #if NOPE */\n#if A\nint a;\n#if B\nint b;\n#endif\n#elif defined(C)\nint c;\n#else\nint d;\n#endif\n#define M \\\n#if\n";
        let classes = classify(src);
        let chains = conditional_chains(src, &classes);
        assert_eq!(chains.len(), 2);
        let outer = chains.iter().max_by_key(|c| c.span().len()).unwrap();
        assert_eq!(outer.branches.len(), 3);
        assert_eq!(outer.branches[1].condition, "defined(C)");
    }

    /// Which branch of a chain is read: literal zeros are skipped, a macro the
    /// tree defines is preferred, an `#ifndef` of one it does not define is
    /// taken, otherwise the first.
    #[test]
    fn the_branch_read_is_the_likeliest_not_the_last() {
        let tree = defs(&["#define HAVE_X\n"]);
        let pick = |src: &str| {
            let classes = classify(src.as_bytes());
            let chains = conditional_chains(src.as_bytes(), &classes);
            branch_to_read(&chains[0], &tree)
        };
        assert_eq!(pick("#if 0\na\n#else\nb\n#endif\n"), Some(1));
        assert_eq!(
            pick("#if _WIN32\na\n#elif defined(HAVE_X)\nb\n#endif\n"),
            Some(1)
        );
        assert_eq!(pick("#ifdef OTHER\na\n#else\nb\n#endif\n"), Some(0));
        assert_eq!(
            pick("#ifdef OTHER\na\n#elif !defined(OTHER2)\nb\n#endif\n"),
            Some(1)
        );
        assert_eq!(pick("#if 0\na\n#endif\n"), None);
    }
}
