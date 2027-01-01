//! Why each call left `undetermined` stayed open: the [`OpenReason`] on its
//! edge.
//!
//! The reason is read off what the source WROTE for the call — `wrote` where
//! resolution replaced the text, `callee` otherwise — and off what the tree
//! declares and imports. It decides nothing about where the call lands: an
//! edge keeps its resolution, and only says which piece of evidence was
//! missing.

use std::collections::{HashMap, HashSet};

use crate::models::{CallEdge, CallResolution, Entity, EntityKind, OpenReason};
use crate::parser::{Language, ParsedFile};

/// The languages where a bare name inside a type may be a member of `this`
/// the source does not write.
const IMPLICIT_THIS: [Language; 4] = [
    Language::Java,
    Language::CSharp,
    Language::Cpp,
    Language::Kotlin,
];

/// A registered language can know that the source leaves several written
/// declarations possible even when the generic name index collapses them.
/// This conservative verdict carries no target or placement and must retain
/// the actual written spelling; it cannot establish a graph edge.
pub(crate) fn registered_module_reports_ambiguity(
    edge: &CallEdge,
    language: Option<Language>,
) -> bool {
    matches!(language, Some(Language::External(_)))
        && edge.resolution == Some(CallResolution::Undetermined)
        && edge.open_reason == Some(OpenReason::SeveralCandidates)
        && !edge.callee.is_empty()
        && edge.wrote.as_deref() == Some(edge.callee.as_str())
        && edge.placed_by.is_none()
        && edge.declaration_line.is_none()
        && edge.resolved_by.is_none()
}

/// Give every `undetermined` edge the reason it stayed open.
pub(crate) fn say_why_each_call_stayed_open(
    edges: &mut [CallEdge],
    files: &[ParsedFile],
    entities: &[Entity],
) {
    let tree = Tree::of(files, entities);
    for edge in edges
        .iter_mut()
        .filter(|e| e.resolution == Some(CallResolution::Undetermined))
    {
        let language = tree
            .files
            .get(edge.file_path.as_str())
            .map(|(language, _)| *language);
        if !registered_module_reports_ambiguity(edge, language) {
            edge.open_reason = Some(tree.why_open(edge));
        }
    }
}

/// What the tree declares, and what each file imports whole.
struct Tree<'a> {
    /// How many entities of the tree carry each bare name.
    declared: HashMap<&'a str, usize>,
    /// The qualified names of the tree's types.
    types: HashSet<&'a str>,
    /// Each file's language, and whether it imports a whole module.
    files: HashMap<&'a str, (Language, bool)>,
}

impl<'a> Tree<'a> {
    /// Index the tree once for every edge.
    fn of(files: &'a [ParsedFile], entities: &'a [Entity]) -> Self {
        let mut declared: HashMap<&str, usize> = HashMap::new();
        for entity in entities {
            *declared.entry(entity.name.as_str()).or_default() += 1;
        }
        let types = entities
            .iter()
            .filter(|e| {
                use EntityKind::{Class, Enum, Interface, Struct, Trait};
                matches!(e.entity_type, Class | Struct | Interface | Trait | Enum)
            })
            .map(|e| e.qualified_name.as_str())
            .collect();
        let files = files
            .iter()
            .map(|pf| {
                (
                    pf.file_path.as_str(),
                    (pf.language, imports_a_whole_module(pf)),
                )
            })
            .collect();
        Tree {
            declared,
            types,
            files,
        }
    }

    /// The reason one open edge stayed open.
    fn why_open(&self, edge: &CallEdge) -> OpenReason {
        let written = edge.wrote.as_deref().unwrap_or(&edge.callee).trim();
        let written = written.strip_prefix("new ").unwrap_or(written).trim();
        let (language, whole) = self
            .files
            .get(edge.file_path.as_str())
            .copied()
            .unwrap_or((Language::Yaml, false));
        if let Some(construct) = a_construct(written, language) {
            return construct;
        }
        if self.names_a_declaration(&edge.callee) {
            return OpenReason::SeveralCandidates;
        }
        match split_last(written) {
            (None, name) => self.why_a_bare_name(edge, name, language, whole),
            (Some(receiver), _) => self.why_a_member(receiver),
        }
    }

    /// Is `callee` a declaration of this tree, `<file>::…`, that resolution
    /// named and could not settle on?
    fn names_a_declaration(&self, callee: &str) -> bool {
        callee
            .split_once("::")
            .is_some_and(|(file, _)| self.files.contains_key(file))
    }

    /// A name written with nothing before it.
    fn why_a_bare_name(
        &self,
        edge: &CallEdge,
        name: &str,
        language: Language,
        whole: bool,
    ) -> OpenReason {
        let builtin =
            crate::builtin_names::the_names_a_language_answers_for(language, &edge.file_path)
                .is_some_and(|(own, also)| own.contains(&name) || also.contains(&name));
        if builtin {
            return OpenReason::BuiltinShadowed;
        }
        if self.in_reach_of_an_implicit_receiver(edge, language) {
            return OpenReason::ImplicitReceiver;
        }
        if self.declared.get(name).is_some_and(|n| *n > 1) {
            return OpenReason::SeveralCandidates;
        }
        if whole {
            return OpenReason::WildcardImport;
        }
        OpenReason::NameNotDeclared
    }

    /// Is the call inside a type of a language whose bare names reach `this`,
    /// or in a Kotlin script, whose bare names reach the script's receiver?
    fn in_reach_of_an_implicit_receiver(&self, edge: &CallEdge, language: Language) -> bool {
        if language == Language::Kotlin && edge.file_path.ends_with(".kts") {
            return true;
        }
        IMPLICIT_THIS.contains(&language)
            && edge
                .caller
                .rsplit_once("::")
                .is_some_and(|(owner, _)| self.types.contains(owner))
    }

    /// A name written on a receiver.
    fn why_a_member(&self, receiver: &str) -> OpenReason {
        if receiver.starts_with('(') || a_literal(receiver) {
            return OpenReason::ReceiverTypeUnknown;
        }
        if receiver.contains('(') {
            return OpenReason::ReturnTypeUnknown;
        }
        let (head, rest) = split_first(receiver);
        if matches!(head, "this" | "self" | "$this") {
            return if rest.is_none() {
                OpenReason::SelfMemberNotDeclared
            } else {
                OpenReason::FieldTypeUnknown
            };
        }
        if head.starts_with(char::is_uppercase) && !self.declared.contains_key(head) {
            return OpenReason::QualifierNotDeclared;
        }
        OpenReason::ReceiverTypeUnknown
    }
}

/// A construct that settles the reason whatever the tree declares: code run
/// from a string, a name computed at run time, a call the language makes.
fn a_construct(written: &str, language: Language) -> Option<OpenReason> {
    let (receiver, name) = split_last(written);
    if receiver.is_none() && runs_a_string(name, language) {
        return Some(OpenReason::Eval);
    }
    if a_computed_name(written, name, language) {
        return Some(OpenReason::ComputedName);
    }
    let dunder = name.len() > 4 && name.starts_with("__") && name.ends_with("__");
    (language == Language::Python && dunder && name != "__import__")
        .then_some(OpenReason::ImplicitCall)
}

/// Is the name the call reaches computed when the code runs: `o['m']()`,
/// PHP's `$this->$f()`, Python's `getattr(o, m)()`?
fn a_computed_name(written: &str, name: &str, language: Language) -> bool {
    written.ends_with(']')
        || (language == Language::Php && name.starts_with('$'))
        || (language == Language::Python && written.starts_with("getattr("))
}

/// Is `name`, written bare, the language's way of running code from a string?
fn runs_a_string(name: &str, language: Language) -> bool {
    let names: &[&str] = match language {
        Language::Python => &["eval", "exec", "__import__"],
        Language::JavaScript | Language::TypeScript | Language::Tsx | Language::ArkTs => {
            &["eval", "Function"]
        }
        Language::Php => &[
            "eval",
            "call_user_func",
            "call_user_func_array",
            "create_function",
        ],
        _ => &[],
    };
    names.contains(&name)
}

/// Does `receiver` start with a value the source writes out: a string, a
/// number, an array, an object, or a class literal (`String::class`)?
fn a_literal(receiver: &str) -> bool {
    receiver.starts_with(['"', '\'', '`', '[', '{'])
        || receiver.starts_with(|c: char| c.is_ascii_digit())
        || receiver.contains("::class")
}

/// `a.b(x).c` → `(Some("a.b(x)"), "c")`: the last name written, and what it
/// was written on. A separator inside brackets does not split.
fn split_last(written: &str) -> (Option<&str>, &str) {
    match separators(written).last() {
        Some(&(at, len)) => (Some(&written[..at]), &written[at + len..]),
        None => (None, written),
    }
}

/// `a.b(x).c` → `("a", Some("b(x).c"))`: the first name written, and the rest.
fn split_first(written: &str) -> (&str, Option<&str>) {
    match separators(written).first() {
        Some(&(at, len)) => (&written[..at], Some(&written[at + len..])),
        None => (written, None),
    }
}

/// Where `.`, `?.`, `->` and `::` separate names, outside any bracket, as
/// `(offset, length)`.
fn separators(written: &str) -> Vec<(usize, usize)> {
    let bytes = written.as_bytes();
    let mut found = Vec::new();
    let mut depth = 0i32;
    let mut i = 0;
    while i < bytes.len() {
        let width = match (bytes[i], bytes.get(i + 1)) {
            (b'?', Some(b'.')) | (b'-', Some(b'>')) | (b':', Some(b':')) => 2,
            (b'.', _) => 1,
            (b'(' | b'[' | b'{' | b'<', _) => {
                depth += 1;
                0
            }
            (b')' | b']' | b'}' | b'>', _) => {
                depth -= 1;
                0
            }
            _ => 0,
        };
        if width > 0 && depth == 0 {
            found.push((i, width));
        }
        i += width.max(1);
    }
    found
}

/// Does the file import a whole module, from which any bare name may come?
fn imports_a_whole_module(pf: &ParsedFile) -> bool {
    let facts = &pf.facts;
    facts.imports_whole_modules
        || !facts.import_bindings.star_imports.is_empty()
        || !facts.ada_uses.is_empty()
        || !facts.cpp_using_namespaces.is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_separator_inside_brackets_does_not_split() {
        assert_eq!(split_last("a.b(x.y).c"), (Some("a.b(x.y)"), "c"));
        assert_eq!(split_last("f"), (None, "f"));
        assert_eq!(split_last("a?.b"), (Some("a"), "b"));
        assert_eq!(split_last("$this->f"), (Some("$this"), "f"));
        assert_eq!(split_last("std::fs::read"), (Some("std::fs"), "read"));
        assert_eq!(
            split_last("typeOf<T>().asTypeName"),
            (Some("typeOf<T>()"), "asTypeName")
        );
        assert_eq!(split_first("self.c.func"), ("self", Some("c.func")));
    }

    #[test]
    fn a_construct_settles_the_reason() {
        assert_eq!(
            a_construct("eval", Language::JavaScript),
            Some(OpenReason::Eval)
        );
        assert_eq!(
            a_construct("__import__", Language::Python),
            Some(OpenReason::Eval)
        );
        assert_eq!(
            a_construct("(o as object)['m']", Language::ArkTs),
            Some(OpenReason::ComputedName)
        );
        assert_eq!(
            a_construct("$this->$f", Language::Php),
            Some(OpenReason::ComputedName)
        );
        assert_eq!(
            a_construct("images.__iter__", Language::Python),
            Some(OpenReason::ImplicitCall)
        );
        assert_eq!(a_construct("text[i].HexToInt", Language::CSharp), None);
    }
}
