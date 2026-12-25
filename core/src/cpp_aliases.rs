//! C++ type aliases, followed to the type they name.
//!
//! nlohmann/json writes `using json = basic_json<>;` and then `json j;
//! j.dump();` everywhere: with the alias left as written, `j` had a type the
//! tree declares nowhere, every call on it stayed undetermined, and `nlohmann::
//! json m;` read as a construction leaving the tree. Before the calls are
//! resolved, each C++ alias that names exactly one type of the tree is
//! replaced by that type wherever a type is written: the types of names, the
//! types functions return, and the names a call writes before its member.

use std::collections::{HashMap, HashSet};

use crate::models::{CallEdge, Entity, EntityKind};
use crate::parser::{Language, ParsedFile};

/// Replace every C++ alias of the tree by the type it names, in the C++
/// files' written types and in the calls they write.
pub(crate) fn follow_the_cpp_type_aliases(
    files: &mut [ParsedFile],
    edges: &mut [CallEdge],
    entities: &[Entity],
) {
    let aliases = the_aliases(files, entities);
    if aliases.is_empty() {
        return;
    }
    // A FILE THAT DECLARES THE NAME IN A BLOCK means something else by it
    // there — `using json = json_with_metadata<int>;` in one test — and
    // which uses the block holds is not read here: that file keeps the name.
    let per_file: HashMap<String, HashMap<String, String>> = files
        .iter()
        .filter(|pf| pf.language == Language::Cpp)
        .map(|pf| {
            let local: HashSet<&str> = pf
                .facts
                .cpp_type_aliases
                .iter()
                .filter(|a| a.2)
                .map(|a| a.0.as_str())
                .collect();
            let own = aliases
                .iter()
                .filter(|(alias, _)| !local.contains(alias.as_str()))
                .map(|(a, t)| (a.clone(), t.clone()))
                .collect();
            (pf.file_path.clone(), own)
        })
        .collect();
    for pf in files.iter_mut().filter(|pf| pf.language == Language::Cpp) {
        let Some(aliases) = per_file.get(&pf.file_path) else {
            continue;
        };
        for (_, _, _, written) in pf.facts.typed_names.iter_mut() {
            replace_the_type(written, aliases);
        }
        for (_, _, returned) in pf.facts.declaration_returns.iter_mut() {
            replace_the_type(returned, aliases);
        }
    }
    for edge in edges.iter_mut() {
        let Some(aliases) = per_file.get(&edge.file_path) else {
            continue;
        };
        if let Some(rewritten) = with_the_scope_followed(&edge.callee, aliases) {
            edge.callee = rewritten;
        }
    }
}

/// Each alias the C++ files declare outside a function, followed to the type
/// of the tree it names at last — where it names one: an alias two
/// declarations disagree on, one that is also a class's own name, or one
/// naming a type the tree does not declare (`using string_t = std::string;`)
/// is left as written.
fn the_aliases(files: &[ParsedFile], entities: &[Entity]) -> HashMap<String, String> {
    let types: HashSet<&str> = entities
        .iter()
        .filter(|e| {
            matches!(
                e.entity_type,
                EntityKind::Class | EntityKind::Struct | EntityKind::Enum
            )
        })
        .map(|e| e.name.as_str())
        .collect();
    let written = as_written(files);
    written
        .iter()
        .filter(|(alias, _)| !types.contains(**alias))
        .filter_map(|(&alias, target)| {
            let named = followed(alias, (*target)?, &written, &types);
            (types.contains(leaf(named)) && leaf(named) != alias)
                .then(|| (alias.to_string(), named.to_string()))
        })
        .collect()
}

/// The last segment of a `::` path.
fn leaf(path: &str) -> &str {
    path.rsplit("::").next().unwrap_or(path)
}

/// Each alias declared outside a function, with what it names — `None`
/// where two declarations disagree.
///
/// `using json = nlohmann::json;` RE-EXPORTS the alias: it says nothing new,
/// and 233 of nlohmann's files write it. ONE TYPE WRITTEN TWO WAYS agrees —
/// `basic_json` where a macro opens the namespace, `nlohmann::basic_json`
/// where braces do — and its name alone is then kept.
fn as_written(files: &[ParsedFile]) -> HashMap<&str, Option<&str>> {
    let mut written: HashMap<&str, Option<&str>> = HashMap::new();
    for (alias, target, _) in files
        .iter()
        .filter(|pf| pf.language == Language::Cpp)
        .flat_map(|pf| pf.facts.cpp_type_aliases.iter())
        .filter(|(alias, target, local)| !local && leaf(target) != alias)
    {
        written
            .entry(alias.as_str())
            .and_modify(|seen| {
                *seen = match *seen {
                    Some(before) if before == target.as_str() => Some(before),
                    Some(before) if leaf(before) == leaf(target) => Some(leaf(before)),
                    _ => None,
                };
            })
            .or_insert(Some(target.as_str()));
    }
    written
}

/// What an alias names once the aliases it names are followed too, four at
/// most: `json` → `basic_json`.
fn followed<'w>(
    alias: &str,
    target: &'w str,
    written: &HashMap<&str, Option<&'w str>>,
    types: &HashSet<&str>,
) -> &'w str {
    let mut named = target;
    for _ in 0..4 {
        match written.get(leaf(named)) {
            Some(Some(next)) if !types.contains(leaf(named)) && leaf(named) != alias => {
                named = next
            }
            _ => break,
        }
    }
    named
}

/// A written type with its last segment replaced by the type's name, where
/// it is an alias: `json` becomes `basic_json`, `nlohmann::json`
/// `nlohmann::basic_json`.
fn replace_the_type(written: &mut String, aliases: &HashMap<String, String>) {
    let (scope, leaf) = match written.rsplit_once("::") {
        Some((scope, leaf)) => (Some(scope), leaf),
        None => (None, written.as_str()),
    };
    let Some(target) = aliases.get(leaf) else {
        return;
    };
    // THE TYPE'S OWN NAME, as the parser writes one: `json j;` is a
    // `basic_json`, and a scope written already stays — `nlohmann::json` is
    // `nlohmann::basic_json`.
    let named = target.rsplit("::").next().unwrap_or(target);
    *written = match scope {
        Some(scope) => format!("{scope}::{named}"),
        None => named.to_string(),
    };
}

/// A callee with each alias in its scope replaced: `json::parse` becomes
/// `basic_json::parse`, a construction `nlohmann::json` becomes
/// `nlohmann::basic_json`. Only the `::`-path before any `.` or `->` is read:
/// after it come members, not types.
fn with_the_scope_followed(callee: &str, aliases: &HashMap<String, String>) -> Option<String> {
    let (prefix, path) = match callee.strip_prefix("new ") {
        Some(rest) => ("new ", rest),
        None => ("", callee),
    };
    let end = path.find(['.', '-', '(', '<']).unwrap_or(path.len());
    let (scoped, rest) = path.split_at(end);
    let mut changed = false;
    // THE FIRST SEGMENT takes the alias's whole path, as written where the
    // alias is declared; a later one, its leaf: the scope before it is
    // already written.
    let followed: Vec<&str> = scoped
        .split("::")
        .enumerate()
        .map(|(at, segment)| match aliases.get(segment) {
            Some(target) => {
                changed = true;
                if at == 0 {
                    target.as_str()
                } else {
                    target.rsplit("::").next().unwrap_or(target)
                }
            }
            None => segment,
        })
        .collect();
    changed.then(|| format!("{prefix}{}{rest}", followed.join("::")))
}
