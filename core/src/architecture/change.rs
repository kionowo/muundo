//! What a change does to an architecture: the edges it adds and takes away
//! between elements, and the verdicts it moves.
//!
//! Two reports of the same tree, before and after, checked against one
//! declaration. An edge is the same edge on both sides when its kind, its file
//! and what it names are the same — not its line, which an edit above it moves.
//! A file renamed is therefore its edges removed and added again, which is
//! what a reviewer has to look at anyway.

use super::check::{observe, Crossing, DeclarationSummary, Evidence, Outcome, Verdict};
use super::{Declaration, Problem};
use crate::models::AnalysisReport;
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};

/// The edges between one pair of elements, before and after.
#[derive(Debug, Clone, Serialize)]
pub struct PairChange {
    /// Where the edges start.
    pub from: String,
    /// Where they arrive.
    pub to: String,
    /// How many there were.
    pub before: usize,
    /// How many there are.
    pub after: usize,
    /// How many the change adds.
    pub added: usize,
    /// How many it takes away.
    pub removed: usize,
    /// Whether the declaration allows them.
    pub allowed: bool,
    /// The relationship that decides them, when one does.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rule: Option<String>,
    /// The first edges added, as the later report records them.
    pub added_edges: Vec<Evidence>,
    /// The first edges taken away, as the earlier report recorded them.
    pub removed_edges: Vec<Evidence>,
}

/// A rule or a requirement whose verdict the change moved.
#[derive(Debug, Clone, Serialize)]
pub struct VerdictChange {
    /// Its name, as declared.
    pub id: String,
    /// Whether it forbids or requires.
    pub kind: &'static str,
    /// Its verdict before.
    pub before: Outcome,
    /// Its verdict after.
    pub after: Outcome,
}

/// What a change does to the declared architecture.
#[derive(Debug, Clone, Serialize)]
pub struct ArchitectureChange {
    /// What was declared.
    pub declaration: DeclarationSummary,
    /// The whole verdict before.
    pub verdict_before: Outcome,
    /// The whole verdict after.
    pub verdict_after: Outcome,
    /// How many of the edges the change adds go between elements the
    /// declaration does not allow to depend on each other.
    pub forbidden_added: usize,
    /// Every pair of elements whose edges the change moved: "this change adds
    /// `web → db`" is a pair whose `before` is 0.
    pub pairs: Vec<PairChange>,
    /// Every rule and requirement whose verdict moved.
    pub rules: Vec<VerdictChange>,
}

/// Compare what two reports say about one declaration, listing at most
/// `max_items` edges per pair and direction. The counts are always whole.
pub fn compare(
    before: &AnalysisReport,
    after: &AnalysisReport,
    declaration: &Declaration,
    max_items: usize,
) -> Result<ArchitectureChange, Vec<Problem>> {
    let (was, was_edges) = observe(before, declaration, 0)?;
    let (now, now_edges) = observe(after, declaration, 0)?;
    let mut sides: BTreeMap<(String, String), (Vec<Evidence>, Vec<Evidence>)> = BTreeMap::new();
    for edge in was_edges {
        let pair = (edge.from.clone(), edge.to.clone());
        sides.entry(pair).or_default().0.push(edge);
    }
    for edge in now_edges {
        let pair = (edge.from.clone(), edge.to.clone());
        sides.entry(pair).or_default().1.push(edge);
    }
    let mut pairs = Vec::new();
    for ((from, to), (old, new)) in sides {
        let added = beyond(&new, &old);
        let removed = beyond(&old, &new);
        if added.is_empty() && removed.is_empty() {
            continue;
        }
        let crossing = crossing_of(&now, &from, &to).or_else(|| crossing_of(&was, &from, &to));
        pairs.push(PairChange {
            before: old.len(),
            after: new.len(),
            added: added.len(),
            removed: removed.len(),
            allowed: crossing.is_some_and(|c| c.allowed),
            rule: crossing.and_then(|c| c.rule.clone()),
            added_edges: added.into_iter().take(max_items).cloned().collect(),
            removed_edges: removed.into_iter().take(max_items).cloned().collect(),
            from,
            to,
        });
    }
    Ok(ArchitectureChange {
        declaration: now.declaration.clone(),
        verdict_before: was.verdict,
        verdict_after: now.verdict,
        forbidden_added: pairs.iter().filter(|p| !p.allowed).map(|p| p.added).sum(),
        pairs,
        rules: moved_verdicts(&was, &now),
    })
}

/// The pair `from → to` as a verdict observed it.
fn crossing_of<'v>(verdict: &'v Verdict, from: &str, to: &str) -> Option<&'v Crossing> {
    verdict
        .crossings
        .iter()
        .find(|c| c.from == from && c.to == to)
}

/// What identifies an edge across two reports.
fn key(edge: &Evidence) -> (super::check::EdgeKind, &str, &str) {
    (edge.kind, edge.file.as_str(), edge.target.as_str())
}

/// The edges of `side` that `other` does not have as many of.
fn beyond<'a>(side: &'a [Evidence], other: &[Evidence]) -> Vec<&'a Evidence> {
    let mut left: HashMap<_, usize> = HashMap::new();
    for edge in other {
        *left.entry(key(edge)).or_default() += 1;
    }
    side.iter()
        .filter(|edge| match left.get_mut(&key(edge)) {
            Some(n) if *n > 0 => {
                *n -= 1;
                false
            }
            _ => true,
        })
        .collect()
}

/// The rules and requirements whose verdict differs. One declaration, so
/// the two lists are in the same order.
fn moved_verdicts(was: &Verdict, now: &Verdict) -> Vec<VerdictChange> {
    let rules = was
        .rules
        .iter()
        .zip(&now.rules)
        .map(|(a, b)| ("forbid", &a.id, a.verdict, b.verdict));
    let requirements = was
        .requirements
        .iter()
        .zip(&now.requirements)
        .map(|(a, b)| ("require", &a.id, a.verdict, b.verdict));
    rules
        .chain(requirements)
        .filter(|(_, _, before, after)| before != after)
        .map(|(kind, id, before, after)| VerdictChange {
            id: id.clone(),
            kind,
            before,
            after,
        })
        .collect()
}
