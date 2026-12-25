//! A Rust method called on an `Option`, a `Vec` or another standard type is
//! that type's method.
//!
//! `self.version.as_ref()` where `version: Option<Str>` runs `Option::as_ref`.
//! The analysis types a name by what is written for it AND by the first
//! type argument inside, so that `version.unwrap().as_ref()` reaches `Str`;
//! the member decides which, and `Str` declares an `as_ref` too. Where the
//! parser read that the receiver itself holds a standard type, a call placed
//! on a struct or an enum of the tree is moved back out of it. A trait's
//! method keeps its answer: the tree may implement its trait for `Option`.

use std::collections::{HashMap, HashSet};

use crate::models::{CallEdge, CallResolution, Entity, EntityKind, Placement};
use crate::parser::ParsedFile;

/// Move every call written on a standard type out of the tree's types.
pub(crate) fn leave_the_standard_receivers(
    edges: &mut Vec<CallEdge>,
    entities: &[Entity],
    files: &[ParsedFile],
) {
    let mut written = HashMap::new();
    for pf in files {
        for (line, column, callee, typed) in &pf.facts.standard_receivers {
            written.insert(
                (pf.file_path.as_str(), *line, *column),
                (callee.as_str(), typed.as_str()),
            );
        }
    }
    if written.is_empty() {
        return;
    }
    let types: HashMap<&str, &str> = entities
        .iter()
        .filter(|e| matches!(e.entity_type, EntityKind::Struct | EntityKind::Enum))
        .map(|e| (e.qualified_name.as_str(), e.name.as_str()))
        .collect();
    let named: HashSet<&str> = types.values().copied().collect();
    edges.retain_mut(|edge| {
        let Some(&(callee, typed)) = edge
            .column
            .and_then(|column| written.get(&(edge.file_path.as_str(), edge.line_number, column)))
        else {
            return true;
        };
        // `Option` WRITTEN BARE may be a type of the tree's own.
        let ours = !typed.contains("::") && named.contains(typed);
        if edge.resolution != Some(CallResolution::InTree)
            || ours
            || !on_a_type(&edge.callee, &types)
        {
            return true;
        }
        if callee.is_empty() {
            return false;
        }
        edge.callee = callee.to_string();
        edge.resolution = Some(CallResolution::Outside);
        edge.placed_by = Some(Placement::NothingDeclaresIt);
        edge.declaration_line = None;
        true
    });
}

/// Is the callee a struct or an enum of the tree — a derived `clone` — or a
/// method of one?
fn on_a_type(callee: &str, types: &HashMap<&str, &str>) -> bool {
    types.contains_key(callee)
        || callee
            .rsplit_once("::")
            .is_some_and(|(owner, _)| types.contains_key(owner))
}
