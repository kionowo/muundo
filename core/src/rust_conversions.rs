//! Which `impl From` a Rust `T::from(x)` reaches.
//!
//! `StyledStr` implements `From` five times, and every `fn from` of it is
//! named `StyledStr::from`: the qualified name a call resolves to is all five.
//! rustc calls the one whose parameter is the argument's type, and so does
//! this: where the source makes the argument's type certain and exactly one
//! declaration accepts that type, the edge gains `declaration_line`, as an
//! overload of Java or C# does.

use std::collections::HashMap;

use crate::models::{CallEdge, CallResolution, Entity};
use crate::parser::ParsedFile;

/// Set `declaration_line` on every in-tree `from` edge whose argument's type
/// one declaration of the set accepts, and only one.
pub(crate) fn name_the_from(edges: &mut [CallEdge], entities: &[Entity], files: &[ParsedFile]) {
    let mut sets: HashMap<&str, Vec<&Entity>> = HashMap::new();
    for e in entities.iter().filter(|e| e.name == "from") {
        sets.entry(e.qualified_name.as_str()).or_default().push(e);
    }
    sets.retain(|_, set| set.len() > 1);
    if sets.is_empty() {
        return;
    }
    let mut accepts = HashMap::new();
    let mut passed = HashMap::new();
    for pf in files {
        for (line, typed) in &pf.facts.conversion_parameters {
            accepts.insert((pf.file_path.as_str(), *line), typed.as_str());
        }
        for (line, column, typed) in &pf.facts.conversion_arguments {
            passed.insert((pf.file_path.as_str(), *line, *column), typed.as_str());
        }
    }
    for edge in edges.iter_mut() {
        if edge.declaration_line.is_some() || edge.resolution != Some(CallResolution::InTree) {
            continue;
        }
        let Some(set) = sets.get(edge.callee.as_str()) else {
            continue;
        };
        let given = edge
            .column
            .and_then(|column| passed.get(&(edge.file_path.as_str(), edge.line_number, column)));
        if let Some(one) = given.and_then(|given| the_one_accepting(set, &accepts, given)) {
            edge.declaration_line = Some(one.line_number);
        }
    }
}

/// The one declaration of the set whose parameter is the given type — and
/// whose line no other declaration of the set spans, since a set may be
/// spread over several files and the edge names a line only.
fn the_one_accepting<'e>(
    set: &[&'e Entity],
    accepts: &HashMap<(&str, u32), &str>,
    given: &str,
) -> Option<&'e Entity> {
    let mut fitting = set
        .iter()
        .filter(|m| accepts.get(&(m.file_path.as_str(), m.line_number)) == Some(&given));
    let (Some(one), None) = (fitting.next(), fitting.next()) else {
        return None;
    };
    let line = one.line_number;
    let spanning = set
        .iter()
        .filter(|m| m.line_number <= line && line <= m.end_line.unwrap_or(m.line_number))
        .count();
    (spanning == 1).then_some(*one)
}
