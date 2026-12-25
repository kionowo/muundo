//! Every number the report publishes can be recomputed FROM the report.
//!
//! This is what makes a report checkable by somebody who did not run the
//! analysis and does not have the code: an auditor, a CI gate, an evidence
//! layer. A score whose inputs are not in the document is a number that has to
//! be taken on trust, which is the one thing this engine exists not to ask for.
//!
//! Each check below re-derives a published field using only other published
//! fields, and they are written against the WIRE shape rather than against the
//! engine's internals on purpose — an internal helper that both sides call
//! would prove nothing.

use muundo_core::{analyze, AnalyzeOptions};
use std::collections::{HashMap, HashSet};

fn tree() -> std::path::PathBuf {
    // A counter, not `line!()`. `line!()` expands where it is WRITTEN, so
    // inside this shared helper it was the same number for all four callers:
    // every test got `muundo-arithmetic-<pid>-20`, and the `remove_dir_all`
    // below deleted the directory a parallel test was still analysing. The
    // loser reported `Cannot resolve root path` — about two runs in five,
    // inside tests whose subject is report arithmetic.
    //
    // `temp_dir_names_are_unique.rs` exists to catch exactly this and does not
    // see it: it scans the source, where one `line!()` really does appear once.
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-arithmetic-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    // Two files that import each other (one cycle), a documented function and
    // an undocumented one, a chain deep enough to give a depth above zero, and
    // a test file whose entities the production scores leave out.
    std::fs::write(
        dir.join("a.py"),
        "from b import helper\n\n\ndef parse(raw):\n    \"\"\"It says what it does.\"\"\"\n    return middle(raw)\n\n\ndef middle(raw):\n    return helper(raw)\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("b.py"),
        "import a\n\n\ndef helper(raw):\n    return leaf(raw)\n\n\ndef leaf(raw):\n    return raw\n",
    )
    .unwrap();
    std::fs::create_dir_all(dir.join("tests")).unwrap();
    std::fs::write(
        dir.join("tests").join("test_a.py"),
        "from a import parse\n\n\ndef test_parse():\n    if parse(1) and parse(2):\n        assert True\n",
    )
    .unwrap();
    dir
}

#[test]
fn every_published_number_is_derivable_from_the_published_report() {
    let dir = tree();
    let report = analyze(&AnalyzeOptions {
        root: dir.clone(),
        ..AnalyzeOptions::default()
    })
    .expect("analysis succeeds");

    let names: HashSet<&str> = report
        .entities
        .iter()
        .map(|e| e.qualified_name.as_str())
        .collect();

    // ── fan_in / fan_out: DISTINCT edges with both ends in the report ───────
    let mut pairs: HashSet<(&str, &str)> = HashSet::new();
    for edge in &report.call_edges {
        if names.contains(edge.caller.as_str()) && names.contains(edge.callee.as_str()) {
            pairs.insert((edge.caller.as_str(), edge.callee.as_str()));
        }
    }
    let mut fan_out: HashMap<&str, u32> = HashMap::new();
    let mut fan_in: HashMap<&str, u32> = HashMap::new();
    for (from, to) in &pairs {
        *fan_out.entry(from).or_default() += 1;
        *fan_in.entry(to).or_default() += 1;
    }
    assert!(
        !pairs.is_empty(),
        "the fixture must exercise the call graph"
    );
    for (name, metrics) in &report.metrics_by_entity {
        assert_eq!(
            metrics.fan_out,
            fan_out.get(name.as_str()).copied().unwrap_or(0),
            "fan_out of {name} does not follow from call_edges",
        );
        assert_eq!(
            metrics.fan_in,
            fan_in.get(name.as_str()).copied().unwrap_or(0),
            "fan_in of {name} does not follow from call_edges",
        );
    }

    // ── reachable_from_entry: a walk of those edges from every entry point ──
    let mut adjacency: HashMap<&str, Vec<&str>> = HashMap::new();
    for (from, to) in &pairs {
        adjacency.entry(from).or_default().push(to);
    }
    let mut seen: HashSet<&str> = HashSet::new();
    let mut stack: Vec<&str> = report
        .entities
        .iter()
        .filter(|e| e.entry_point.is_some())
        .map(|e| e.qualified_name.as_str())
        .collect();
    assert!(!stack.is_empty(), "the fixture must have an entry point");
    while let Some(node) = stack.pop() {
        if !seen.insert(node) {
            continue;
        }
        if let Some(next) = adjacency.get(node) {
            stack.extend(next.iter().copied());
        }
    }
    let published: HashSet<&str> = report
        .reachable_from_entry
        .iter()
        .map(String::as_str)
        .collect();
    assert_eq!(
        published, seen,
        "the reachable set does not follow from call_edges and entry_point",
    );

    // ── hotspots: the weighted sum, in hundredths ───────────────────────────
    let mut expected: Vec<(&str, u32)> = report
        .metrics_by_entity
        .iter()
        .map(|(name, m)| {
            (
                name.as_str(),
                m.fan_out * 35 + m.cyclomatic_complexity * 40 + m.depth * 25,
            )
        })
        .filter(|(_, hundredths)| *hundredths >= 300)
        .collect();
    expected.sort();
    let mut published: Vec<(&str, u32)> = report
        .hotspots
        .iter()
        .map(|h| (h.entity.as_str(), (h.score * 100.0).round() as u32))
        .collect();
    published.sort();
    assert_eq!(
        published, expected,
        "the hotspot list does not follow from metrics_by_entity",
    );

    // ── fragility: the file graph, the cycles and the documentation ─────────
    //
    // Its three inputs are `dependencies` (with `resolved_target`),
    // `dependency_cycles` and `doc_coverage`. Two of those were computed and
    // dropped until they were published, so this score could not be checked at
    // all — the headline number of the report, and nothing behind it.
    let files: HashSet<&str> = report.file_hashes.keys().map(String::as_str).collect();
    let mut file_edges: HashSet<(&str, &str)> = HashSet::new();
    for dep in &report.dependencies {
        if matches!(
            dep.dep_type,
            muundo_core::DependencyType::Extends | muundo_core::DependencyType::Implements
        ) {
            continue;
        }
        let target = dep.resolved_target.as_deref().unwrap_or(&dep.target);
        if files.contains(dep.source.as_str()) && files.contains(target) && dep.source != target {
            file_edges.insert((dep.source.as_str(), target));
        }
    }
    let file_count = files.len() as f32;
    let avg_fan_out = file_edges.len() as f32 / file_count;
    let cycles = report.dependency_cycles.len() as f32;
    let coverage = report
        .doc_coverage
        .expect("this analysis assessed documentation");

    let dependency = (avg_fan_out / 20.0).min(1.0) * 0.7 + (cycles / file_count).min(1.0) * 0.3;
    let combined = (dependency * 0.6 + (1.0 - coverage) * 0.4).clamp(0.0, 1.0);
    assert!(
        (report.fragility.score - combined).abs() < 1e-5,
        "fragility is {} and its published inputs give {combined}",
        report.fragility.score,
    );

    // ── risk_index: the same graph, plus complexity, weighed differently ────
    //
    // Four components, and every one of them derivable from a published field:
    // `metrics_by_entity` for complexity, the file edges above for coupling,
    // `dependency_cycles` for cycles, `doc_coverage` for documentation. A
    // combined score whose terms cannot be recomputed is a number to be taken
    // on trust, which is the one thing this file exists to refuse.
    let risk = report
        .risk_index
        .as_ref()
        .expect("this analysis measured complexity and documentation");

    let function_count = report.metrics_by_entity.len() as f32;
    let over_threshold = report
        .metrics_by_entity
        .values()
        .filter(|m| m.cyclomatic_complexity > 10)
        .count() as f32;
    let max_complexity = report
        .metrics_by_entity
        .values()
        .map(|m| m.cyclomatic_complexity)
        .max()
        .unwrap_or(0) as f32;

    let peak = (max_complexity / 40.0).min(1.0);
    let spread = if function_count > 0.0 {
        ((over_threshold / function_count) / 0.05).min(1.0)
    } else {
        0.0
    };
    let complexity = peak * 0.5 + spread * 0.5;
    let coupling = (avg_fan_out / 4.0).min(1.0);
    let cycle_term = (cycles / 3.0).min(1.0);
    let documentation = 1.0 - coverage;

    for (published, derived, label) in [
        (risk.components.complexity, complexity, "complexity"),
        (risk.components.coupling, coupling, "coupling"),
        (risk.components.cycles, cycle_term, "cycles"),
        (
            risk.components.documentation,
            documentation,
            "documentation",
        ),
    ] {
        assert!(
            (published - derived).abs() < 1e-5,
            "the {label} component is {published} and its published inputs give {derived}",
        );
    }

    let risk_combined =
        (complexity * 0.35 + coupling * 0.25 + cycle_term * 0.15 + documentation * 0.25)
            .clamp(0.0, 1.0);
    assert!(
        (risk.score - risk_combined).abs() < 1e-5,
        "risk_index is {} and its published components give {risk_combined}",
        risk.score,
    );

    // ── production: the same two scores, over entities without a reason ─────
    //
    // `non_production` is published on every entity it applies to, so the set
    // the scores leave out is readable, and so is the rule that left it out.
    let production = report
        .production
        .as_ref()
        .expect("an analysis publishes its production scores");
    let excluded: HashSet<&str> = report
        .entities
        .iter()
        .filter(|e| e.non_production.is_some())
        .map(|e| e.qualified_name.as_str())
        .collect();
    assert!(
        !excluded.is_empty(),
        "the fixture must have a non-production entity"
    );
    let kept: Vec<_> = report
        .entities
        .iter()
        .filter(|e| e.non_production.is_none())
        .collect();
    assert_eq!(production.entities as usize, kept.len());

    let verdicts: Vec<bool> = kept.iter().filter_map(|e| e.documented).collect();
    let production_coverage =
        verdicts.iter().filter(|d| **d).count() as f32 / verdicts.len() as f32;
    let published_coverage = production
        .doc_coverage
        .expect("this analysis assessed documentation");
    assert!(
        (published_coverage - production_coverage).abs() < 1e-5,
        "production doc_coverage is {published_coverage} and its entities give {production_coverage}",
    );

    let kept_metrics: Vec<_> = report
        .metrics_by_entity
        .iter()
        .filter(|(name, _)| !excluded.contains(name.as_str()))
        .map(|(_, m)| m)
        .collect();
    let kept_count = kept_metrics.len() as f32;
    let kept_over = kept_metrics
        .iter()
        .filter(|m| m.cyclomatic_complexity > 10)
        .count() as f32;
    let kept_max = kept_metrics
        .iter()
        .map(|m| m.cyclomatic_complexity)
        .max()
        .unwrap_or(0) as f32;
    let kept_spread = if kept_count > 0.0 {
        ((kept_over / kept_count) / 0.05).min(1.0)
    } else {
        0.0
    };
    let kept_complexity = (kept_max / 40.0).min(1.0) * 0.5 + kept_spread * 0.5;
    let kept_documentation = 1.0 - production_coverage;
    let kept_risk = production
        .risk_index
        .as_ref()
        .expect("this analysis measured complexity and documentation");
    for (published, derived, label) in [
        (
            kept_risk.components.complexity,
            kept_complexity,
            "complexity",
        ),
        (kept_risk.components.coupling, coupling, "coupling"),
        (kept_risk.components.cycles, cycle_term, "cycles"),
        (
            kept_risk.components.documentation,
            kept_documentation,
            "documentation",
        ),
    ] {
        assert!(
            (published - derived).abs() < 1e-5,
            "the production {label} component is {published} and its published inputs give {derived}",
        );
    }
    let kept_combined =
        (kept_complexity * 0.35 + coupling * 0.25 + cycle_term * 0.15 + kept_documentation * 0.25)
            .clamp(0.0, 1.0);
    assert!(
        (kept_risk.score - kept_combined).abs() < 1e-5,
        "production risk_index is {} and its published components give {kept_combined}",
        kept_risk.score,
    );

    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// check_verifiable's internal-consistency and provenance guards (Comment 1).
//
// A report a verifier will re-run must be internally consistent and must carry
// the configuration to reproduce it. These pin the two refusals against a REAL
// report, mutated in the one way each guard exists to catch.
// ---------------------------------------------------------------------------

use muundo_core::Hotspot;

/// A real, untouched report is verifiable — it is internally consistent and
/// records its configuration.
#[test]
fn a_real_report_is_verifiable() {
    let dir = tree();
    let report = analyze(&AnalyzeOptions {
        root: dir.clone(),
        ..AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    assert!(
        report.configuration().is_some(),
        "a real report records its configuration",
    );
    assert!(
        report.check_verifiable().is_ok(),
        "a real report verifies: {:?}",
        report.check_verifiable(),
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A hotspot that ranks an entity the report does not contain is internally
/// inconsistent: it cannot be reproduced from the report, and it is a tell of
/// tampering. `check_verifiable` refuses it.
#[test]
fn a_hotspot_for_a_phantom_entity_is_refused() {
    let dir = tree();
    let mut report = analyze(&AnalyzeOptions {
        root: dir.clone(),
        ..AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    report.hotspots.push(Hotspot::new(
        "nowhere::phantom",
        0.9,
        vec!["fabricated".to_string()],
    ));
    let refusal = report
        .check_verifiable()
        .expect_err("a hotspot for an entity not in the report is refused");
    assert!(
        refusal.contains("phantom") || refusal.contains("not among the report's entities"),
        "the refusal names the inconsistency: {refusal}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A report with no recorded configuration cannot be reproduced, so it cannot
/// be verified — only its hashes could be re-checked, which is narrower.
#[test]
fn a_report_without_configuration_is_refused() {
    let dir = tree();
    let mut report = analyze(&AnalyzeOptions {
        root: dir.clone(),
        ..AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    report.analyzer_provenance.configuration = None;
    let refusal = report
        .check_verifiable()
        .expect_err("a report without configuration cannot be reproduced");
    assert!(
        refusal.contains("configuration"),
        "the refusal says what is missing: {refusal}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}
