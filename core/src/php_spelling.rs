//! PHP calls, spelled as the tree declares what they name.
//!
//! PHP reads the names of functions, methods and classes without their case:
//! `$formatter->indentStackTraces()` runs the `indentStacktraces` Monolog
//! declares. Every lookup that follows compares names exactly, and with the
//! call left as written it found no member of that name and sent the call out
//! of the tree. Before the calls are resolved, the name a PHP call ends with
//! is respelled where the tree declares it under one other case and never as
//! written.

use std::collections::{HashMap, HashSet};

use crate::models::{CallEdge, Entity};
use crate::parser::{Language, ParsedFile};

/// Respell the last name of every PHP call the tree declares only under
/// another case — and the call a local is filled from:
/// `$node = (new NodeFinder())->findFirstInstanceof(…)` in PHP-Parser's
/// `NodeConnectingVisitorTest` holds what `findFirstInstanceOf` returns,
/// a `Node`, and the nine `$node->getAttribute(…)` below it are its.
pub(crate) fn spell_the_php_calls_as_declared(
    files: &mut [ParsedFile],
    edges: &mut [CallEdge],
    entities: &[Entity],
) {
    let php: HashSet<&str> = files
        .iter()
        .filter(|pf| pf.language == Language::Php)
        .map(|pf| pf.file_path.as_str())
        .collect();
    if php.is_empty() {
        return;
    }
    let declared: HashSet<&str> = entities
        .iter()
        .filter(|e| php.contains(e.file_path.as_str()))
        .map(|e| e.name.as_str())
        .collect();
    let mut by_case: HashMap<String, HashSet<&str>> = HashMap::new();
    for name in &declared {
        by_case
            .entry(name.to_ascii_lowercase())
            .or_default()
            .insert(name);
    }
    let respelled = |name: &str| -> Option<String> {
        if name.is_empty() || declared.contains(name) {
            return None;
        }
        let spellings = by_case.get(&name.to_ascii_lowercase())?;
        let (1, Some(spelled)) = (spellings.len(), spellings.iter().next()) else {
            return None;
        };
        Some(spelled.to_string())
    };
    for edge in edges
        .iter_mut()
        .filter(|e| php.contains(e.file_path.as_str()))
    {
        let (head, last) = split_last(&edge.callee);
        if let Some(spelled) = respelled(last) {
            edge.callee = format!("{head}{spelled}");
        }
    }
    let php: HashSet<String> = php.into_iter().map(str::to_string).collect();
    for pf in files.iter_mut().filter(|pf| php.contains(&pf.file_path)) {
        for binding in pf.facts.value_bindings.iter_mut().filter(|b| b.from_a_call) {
            if let Some(spelled) = respelled(&binding.produced_by) {
                binding.produced_by = spelled;
            }
        }
    }
}

/// Spell a bare PHP function call whole, `PhpParser.canonicalize`, where the
/// namespace it is written in declares the function.
///
/// PHP reads `canonicalize($code)` in `namespace PhpParser;` as
/// `PhpParser\canonicalize` first, and the global function only where that
/// one is not declared. PHP-Parser declares it in `test/bootstrap.php`, which
/// PHPUnit loads before any test and which no `use function` names; nine
/// calls of it, and of `filesInDir`, were left with every method of that name
/// for candidates. Only where the tree declares the function once in that
/// namespace and nowhere outside one, and the files on both sides declare
/// that one namespace.
pub(crate) fn spell_the_bare_php_functions_whole(
    files: &[ParsedFile],
    edges: &mut [CallEdge],
    entities: &[Entity],
) {
    let namespace: HashMap<&str, Option<&str>> = files
        .iter()
        .filter(|pf| pf.language == Language::Php)
        .map(|pf| {
            let one = (pf.facts.php_namespaces == 1)
                .then_some(pf.facts.file_package.as_deref())
                .flatten();
            (pf.file_path.as_str(), one)
        })
        .collect();
    if namespace.is_empty() {
        return;
    }
    // `(namespace, name)` → how many functions; a global function counts
    // under the empty namespace and refuses its name everywhere.
    let mut functions: HashMap<(&str, &str), usize> = HashMap::new();
    for e in entities.iter().filter(|e| {
        e.entity_type == crate::models::EntityKind::Function
            && e.qualified_name.matches("::").count() == 1
    }) {
        let Some(declared_in) = namespace.get(e.file_path.as_str()) else {
            continue;
        };
        *functions
            .entry((declared_in.unwrap_or(""), e.name.as_str()))
            .or_default() += 1;
    }
    for edge in edges.iter_mut() {
        let Some(Some(written_in)) = namespace.get(edge.file_path.as_str()) else {
            continue;
        };
        let bare =
            !edge.callee.is_empty() && edge.callee.chars().all(|c| c.is_alphanumeric() || c == '_');
        let once = functions.get(&(written_in, edge.callee.as_str())) == Some(&1);
        let global = functions.contains_key(&("", edge.callee.as_str()));
        if bare && once && !global {
            edge.callee = format!("{written_in}.{}", edge.callee);
        }
    }
}

/// Spell a PHP call on a class alias as a call on the class:
/// `new Stmt\UseUse(…)` in PHP-Parser's `CompatibilityTest`, under
/// `class_alias(UseItem::class, Stmt\UseUse::class)`, builds a `UseItem`,
/// and runs its constructor — not the one of the stub `class UseUse` a
/// never-run `if (false)` declares beside it. An alias two files give two
/// classes is left as written, and so is one a file of the tree declares as
/// a class of its own outside any condition: which of the two PHP meets
/// first is decided when it runs.
pub(crate) fn spell_the_php_class_aliases_as_their_classes(
    files: &[ParsedFile],
    edges: &mut [CallEdge],
    entities: &[Entity],
) {
    let mut aliases: HashMap<&str, Option<&str>> = HashMap::new();
    for pf in files.iter().filter(|pf| pf.language == Language::Php) {
        for (alias, class) in &pf.facts.php_class_aliases {
            aliases
                .entry(alias.as_str())
                .and_modify(|seen| {
                    if *seen != Some(class.as_str()) {
                        *seen = None;
                    }
                })
                .or_insert(Some(class.as_str()));
        }
    }
    if aliases.is_empty() {
        return;
    }
    for declared in the_classes_declared_outright(files, entities) {
        aliases.remove(declared.as_str());
    }
    let php: HashSet<&str> = files
        .iter()
        .filter(|pf| pf.language == Language::Php)
        .map(|pf| pf.file_path.as_str())
        .collect();
    for edge in edges
        .iter_mut()
        .filter(|e| php.contains(e.file_path.as_str()))
    {
        if let Some(spelled) = on_the_class(&edge.callee, &aliases) {
            edge.callee = spelled;
        }
    }
}

/// Every PHP type declared outside any condition, by its whole name:
/// `P.B` for `class B` in `namespace P;`.
fn the_classes_declared_outright(files: &[ParsedFile], entities: &[Entity]) -> Vec<String> {
    use crate::models::EntityKind::{Class, Enum, Interface, Trait};
    let mut found = Vec::new();
    for pf in files.iter().filter(|pf| pf.language == Language::Php) {
        let conditional: HashSet<(u32, &str)> = pf
            .facts
            .php_conditional_classes
            .iter()
            .map(|(line, name, _)| (*line, name.as_str()))
            .collect();
        let package = pf.facts.file_package.as_deref();
        let outright = entities.iter().filter(|e| {
            e.file_path == pf.file_path
                && matches!(e.entity_type, Class | Interface | Trait | Enum)
                && e.qualified_name.matches("::").count() == 1
                && !conditional.contains(&(e.line_number, e.name.as_str()))
        });
        for e in outright {
            found.push(match package {
                Some(package) => format!("{package}.{}", e.name),
                None => e.name.clone(),
            });
        }
    }
    found
}

/// `new Alias` as `new Class`, `Alias.make` as `Class.make`; `None` for a
/// call on no alias.
fn on_the_class(callee: &str, aliases: &HashMap<&str, Option<&str>>) -> Option<String> {
    if let Some(built) = callee.strip_prefix("new ") {
        let class = (*aliases.get(built)?)?;
        return Some(format!("new {class}"));
    }
    let (on, name) = callee.rsplit_once('.')?;
    let class = (*aliases.get(on)?)?;
    Some(format!("{class}.{name}"))
}

/// A callee before and after its last name: `this.` and `send` for
/// `this.send`, `new ` and `Billing` for `new Billing`.
fn split_last(callee: &str) -> (&str, &str) {
    let cut = callee.rfind(['.', ' ']).map_or(0, |at| at + 1);
    callee.split_at(cut)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_last_name_of_a_callee_is_what_follows_its_last_dot_or_new() {
        assert_eq!(split_last("this.send"), ("this.", "send"));
        assert_eq!(split_last("new Acme.Billing"), ("new Acme.", "Billing"));
        assert_eq!(split_last("new Billing"), ("new ", "Billing"));
        assert_eq!(split_last("strlen"), ("", "strlen"));
    }
}
