//! A language module's linked calls, resolved as a linker resolves them.
//!
//! A module offers some of its file's entities under a symbol — a COBOL
//! program under its `PROGRAM-ID`, a Fortran procedure under its module — and
//! names the symbol a call reaches (`languages::FileFacts::link_call`). Once
//! every file is read, each linked call is decided by the exports of its own
//! language alone: one places it on that entity, none sends it outside the
//! tree, two or more leave it undetermined. The call's file name, and
//! whatever the general resolution answered for it, do not count.
//!
//! A call can also name a member of a type (`FileFacts::link_member_call`).
//! It is looked up on the type, then on the parents the files declaring each
//! type write, one generation at a time, as a compiler looks a method up.

use std::collections::{HashMap, HashSet};

use crate::models::{CallEdge, CallResolution, Placement};
use crate::parser::language_module::{Link, ModuleLinks};
use crate::parser::{Language, ParsedFile};

/// What the files of one language offer the linker.
#[derive(Default)]
struct Table<'a> {
    /// The entities exported under each symbol.
    symbols: HashMap<&'a str, Vec<&'a str>>,
    /// Each declared type's parents; a type absent here is outside the tree.
    parents: HashMap<&'a str, Vec<&'a str>>,
    /// The entities offered as each member of each type.
    members: HashMap<(&'a str, &'a str), Vec<&'a str>>,
}

impl<'a> Table<'a> {
    /// Add one file's exports, types and members.
    fn add(&mut self, links: &'a ModuleLinks) {
        for export in &links.exports {
            self.symbols
                .entry(export.symbol.as_str())
                .or_default()
                .push(export.entity.as_str());
        }
        for declared in &links.types {
            let parents = self.parents.entry(declared.symbol.as_str()).or_default();
            parents.extend(declared.parents.iter().map(String::as_str));
        }
        for offered in &links.members {
            self.members
                .entry((offered.type_symbol.as_str(), offered.member.as_str()))
                .or_default()
                .push(offered.entity.as_str());
        }
    }

    /// The entities exported under `symbol`.
    fn exported(&self, symbol: &str) -> &[&'a str] {
        self.symbols.get(symbol).map_or(&[][..], Vec::as_slice)
    }

    /// The entities offered as `member` by the first generation of
    /// `type_symbol`'s line that offers it; empty when none does.
    fn member_of(&self, type_symbol: &'a str, member: &'a str) -> Vec<&'a str> {
        let mut generation = vec![type_symbol];
        let mut seen = HashSet::new();
        while !generation.is_empty() {
            let mut found: Vec<&'a str> = generation
                .iter()
                .filter_map(|t| self.members.get(&(*t, member)))
                .flatten()
                .copied()
                .collect();
            if !found.is_empty() {
                found.sort_unstable();
                found.dedup();
                return found;
            }
            generation = self.next_generation(&generation, &mut seen);
        }
        Vec::new()
    }

    /// The parents of `generation` not yet visited, in the order written.
    fn next_generation(&self, generation: &[&'a str], seen: &mut HashSet<&'a str>) -> Vec<&'a str> {
        seen.extend(generation.iter().copied());
        let mut next: Vec<&'a str> = Vec::new();
        for parent in generation
            .iter()
            .filter_map(|t| self.parents.get(t))
            .flatten()
        {
            if !seen.contains(parent) && !next.contains(parent) {
                next.push(parent);
            }
        }
        next
    }
}

/// Decide every linked call by the exports of its language.
pub(crate) fn place_the_linked_calls(edges: &mut [CallEdge], files: &[ParsedFile]) {
    let mut tables: HashMap<&str, Table> = HashMap::new();
    let mut linked: HashMap<(&str, u32, Option<u32>), (&str, &Link)> = HashMap::new();
    for pf in files {
        let Language::External(language) = pf.language else {
            continue;
        };
        let links = &pf.facts.module_links;
        tables.entry(language.name()).or_default().add(links);
        for link in &links.links {
            linked.insert(
                (pf.file_path.as_str(), link.line_number, link.column),
                (language.name(), link),
            );
        }
    }
    if linked.is_empty() {
        return;
    }
    for edge in edges.iter_mut() {
        let key = (edge.file_path.as_str(), edge.line_number, edge.column);
        let Some(&(language, call)) = linked.get(&key) else {
            continue;
        };
        let table = &tables[language];
        match &call.member {
            None => link(edge, Some(&call.symbol), table.exported(&call.symbol)),
            Some(member) => link(edge, None, &table.member_of(&call.symbol, member)),
        }
    }
}

/// The name a qualified name ends with.
fn last_segment(name: &str) -> &str {
    name.rsplit("::").next().unwrap_or(name)
}

/// Decide one linked call from the entities found for it. `symbol` is the
/// symbol a call to a symbol named; a member call keeps the callee it wrote.
fn link(edge: &mut CallEdge, symbol: Option<&str>, entities: &[&str]) {
    edge.declaration_line = None;
    match entities {
        [entity] => {
            // WHAT THE SOURCE WROTE, when the entity is named otherwise: a
            // Fortran call through a `use` renaming writes `x` for `y`.
            let written = last_segment(&edge.callee);
            if symbol.is_some() && written != last_segment(entity) && edge.wrote.is_none() {
                edge.wrote = Some(written.to_string());
            }
            edge.callee = entity.to_string();
            edge.resolution = Some(CallResolution::InTree);
            edge.placed_by = Some(Placement::Linked);
        }
        [] => {
            if let Some(symbol) = symbol {
                edge.callee = symbol.to_string();
            }
            edge.resolution = Some(CallResolution::Outside);
            edge.placed_by = Some(Placement::NothingDeclaresIt);
        }
        _ => {
            if let Some(symbol) = symbol {
                edge.callee = symbol.to_string();
            }
            edge.resolution = Some(CallResolution::Undetermined);
            edge.placed_by = None;
        }
    }
}
