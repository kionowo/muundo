//! muundo analyses its own tree, and the report has to hold together.
//!
//! Twelve real defects were found in one night by running the engine over real
//! code and checking three things about the answer. Not one of them was caught
//! by the 1 190 tests that were green at the time, because a test on a
//! six-line fixture exercises the shape its author already thought of. These
//! checks are the opposite: they say nothing about which shapes exist, only
//! that whatever comes out is internally consistent.
//!
//! This tree is the corpus because it travels with the code and needs nothing
//! else: twelve of the thirteen grammars have a file in it, and the Rust and
//! Python sides are large enough to be interesting. Every one of the defects
//! below was present here.

use muundo_core::{analyze, AnalyzeOptions};
use std::collections::{HashMap, HashSet};

fn repository_root() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("the crate sits inside the repository")
        .to_path_buf()
}

/// Every call edge names a caller that exists, and no two entities share a name
/// that is not a genuine same-name pair.
///
/// A call edge joins to an entity BY THAT NAME, and fan counts, hotspot scores
/// and the reachable set are all computed over the join. Three separate pieces
/// of code decided what an enclosing function is called and they disagreed, so
/// entities were `file.go::Service::Do` while their own calls were filed under
/// `file.go::Do`.
#[test]
fn the_call_graph_of_this_tree_joins_to_its_own_entities() {
    let report = analyze(&AnalyzeOptions {
        root: repository_root(),
        ..AnalyzeOptions::default()
    })
    .expect("muundo analyses its own tree");

    assert!(
        report.entities.len() > 1000,
        "the corpus is the repository, and it should be substantial: {}",
        report.entities.len(),
    );

    let names: HashSet<&str> = report
        .entities
        .iter()
        .map(|e| e.qualified_name.as_str())
        .collect();
    let orphans: Vec<&str> = report
        .call_edges
        .iter()
        .map(|e| e.caller.as_str())
        .filter(|c| !names.contains(c) && !c.ends_with("::<module>"))
        .collect();
    assert!(
        orphans.is_empty(),
        "{} call edge(s) name a caller that is not an entity, e.g. {:?}",
        orphans.len(),
        &orphans[..orphans.len().min(3)],
    );

    // A shared qualified name means one entity keeps its metrics and the rest
    // have none. Some are honest — a `#[cfg(unix)]`/`#[cfg(windows)]` pair is
    // one function, and a trait overload needs types to tell apart — so this
    // is a CEILING, not a zero. It exists to fail when a naming rule starts
    // collapsing entities that are not those.
    let mut seen: HashMap<&str, u32> = HashMap::new();
    for entity in &report.entities {
        *seen.entry(entity.qualified_name.as_str()).or_default() += 1;
    }
    let collapsed: u32 = seen.values().map(|n| n - 1).sum();
    assert!(
        collapsed <= 12,
        "{collapsed} entities share a qualified name with another; the known \
         honest pairs are far fewer. Shared names: {:?}",
        seen.iter()
            .filter(|(_, n)| **n > 1)
            .map(|(q, n)| (*q, *n))
            .take(8)
            .collect::<Vec<_>>(),
    );
}

/// A callee is a name, not the expression that produced it.
///
/// Every extractor takes the callee from source text, and each language has its
/// own way of putting something else in front of or behind the name: a type
/// argument, an `await`, a pointer arrow, a literal receiver. Each one made the
/// same function appear under several names, splitting its fan-in across nodes
/// that name nothing.
#[test]
fn every_callee_in_this_tree_is_a_name() {
    let report = analyze(&AnalyzeOptions {
        root: repository_root(),
        ..AnalyzeOptions::default()
    })
    .expect("muundo analyses its own tree");

    // `<lambda1>` is the name a Python lambda's entity has, and a qualified
    // name may end in one: the angle brackets are part of that spelling. A
    // Rust `impl` for a reference is the scope `&T`, and `&` may open a
    // segment for that reason and no other.
    let is_name = |s: &str| -> bool {
        let s = s.replace("::&", "::");
        !s.is_empty()
            && s.chars()
                .next()
                .is_some_and(|c| c.is_alphabetic() || c == '_' || c == '$')
            && s.chars()
                .all(|c| c.is_alphanumeric() || "_-/.:!$<>".contains(c))
    };

    // An immediately-invoked closure has no name and is handed back as
    // written — the one documented exception, and it is rare enough to bound.
    let malformed: Vec<&str> = report
        .call_edges
        .iter()
        .map(|e| e.callee.as_str())
        .filter(|c| !is_name(c))
        .collect();
    assert!(
        malformed.len() <= 5,
        "{} callee(s) are not names, which is more than the anonymous closures \
         this tree contains: {:?}",
        malformed.len(),
        &malformed[..malformed.len().min(3)],
    );
}

/// The numbers hold together: what the report says follows from what it shows.
#[test]
fn the_numbers_of_this_tree_follow_from_its_own_edges() {
    let report = analyze(&AnalyzeOptions {
        root: repository_root(),
        ..AnalyzeOptions::default()
    })
    .expect("muundo analyses its own tree");

    let names: HashSet<&str> = report
        .entities
        .iter()
        .map(|e| e.qualified_name.as_str())
        .collect();
    let pairs: HashSet<(&str, &str)> = report
        .call_edges
        .iter()
        .filter(|e| names.contains(e.caller.as_str()) && names.contains(e.callee.as_str()))
        .map(|e| (e.caller.as_str(), e.callee.as_str()))
        .collect();

    let mut fan_out: HashMap<&str, u32> = HashMap::new();
    let mut fan_in: HashMap<&str, u32> = HashMap::new();
    for (from, to) in &pairs {
        *fan_out.entry(from).or_default() += 1;
        *fan_in.entry(to).or_default() += 1;
    }
    for (name, metrics) in &report.metrics_by_entity {
        let key = name.as_str();
        assert_eq!(
            (metrics.fan_out, metrics.fan_in),
            (
                fan_out.get(key).copied().unwrap_or(0),
                fan_in.get(key).copied().unwrap_or(0),
            ),
            "the fan counts of {name} do not follow from call_edges",
        );
    }

    for hotspot in &report.hotspots {
        let m = report
            .metrics_by_entity
            .get(&hotspot.entity)
            .unwrap_or_else(|| panic!("hotspot {} has no metrics", hotspot.entity));
        let hundredths = m.fan_out * 35 + m.cyclomatic_complexity * 40 + m.depth * 25;
        assert!(
            hundredths >= 300,
            "{} is listed as a hotspot at {hundredths} hundredths",
            hotspot.entity,
        );
        assert!(
            ((hotspot.score * 100.0).round() as u32) == hundredths,
            "the score of {} is not its weighted sum",
            hotspot.entity,
        );
    }

    // Every cycle names files this analysis read.
    for cycle in &report.dependency_cycles {
        for file in cycle {
            assert!(
                report.file_hashes.contains_key(file),
                "a cycle names {file}, which is not in the manifest",
            );
        }
    }
}
