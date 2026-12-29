//! How the graph names what the report holds, and how it spells what the report
//! writes as an enum. Shared by every part of the projection, and depending on
//! none of them.

use crate::{AnalysisReport, Entity};
use serde::Serialize;
use std::collections::HashSet;

/// An entity's identity in the graph: its qualified name, or its file, line
/// and name where it has none — two entities must not collide on one node.
pub(super) fn entity_key(entity: &Entity) -> String {
    if entity.qualified_name.is_empty() {
        format!(
            "{}:{}:{}",
            entity.file_path, entity.line_number, entity.name
        )
    } else {
        entity.qualified_name.clone()
    }
}

/// An enum's own serialised spelling, so a node's `kind` reads the way the
/// report writes it. `"unknown"` for a value that does not serialise to a
/// string, which names the gap rather than guessing at it.
pub(super) fn enum_text(value: &impl Serialize) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_else(|| "unknown".into())
}

/// The report's entities, one for each identity, in the report's order. Two
/// definitions of one name in one file share an identity: a graph holds it
/// once, as the first of them.
pub(super) fn distinct_entities(report: &AnalysisReport) -> Vec<&Entity> {
    let mut seen = HashSet::new();
    report
        .entities
        .iter()
        .filter(|entity| seen.insert(entity_key(entity)))
        .collect()
}
