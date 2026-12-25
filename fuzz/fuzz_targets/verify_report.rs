//! Fuzz `AnalysisReport` DESERIALIZATION — the other untrusted-input path.
//!
//! `muundo verify --report <file>` and any consumer re-reading a
//! stored report parse JSON that may be stale, hand-edited or hostile —
//! arbitrary bytes driven through serde into `AnalysisReport`, reaching states
//! no hand-written test covers.
//!
//! A deserialization ERROR is the expected outcome for garbage; a panic is a
//! bug. Successful parses are re-serialized to exercise the outbound path too.
#![no_main]

use libfuzzer_sys::fuzz_target;

use muundo_core::AnalysisReport;

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    // Parsed from a READER through the entry point `verify` calls, so the
    // bounded path is the one that is fuzzed — and for BOTH shapes it accepts:
    // a bare report, and the CLI's `{"ok": …, "data": …}` envelope, whose own
    // fields go through the same budget. `from_str` sees the whole document
    // already in memory and skips the streaming code entirely; `from_reader`
    // never reaches the envelope at all.
    if let Ok(report) = AnalysisReport::from_any_reader_with_limits(
        text.as_bytes(),
        muundo_core::MAX_REPORT_NODE_BUDGET,
        muundo_core::MAX_REPORT_NODE_BUDGET,
    ) {
        // The STRUCTURAL gate `verify` applies before it hashes anything. It
        // walks every claim-bearing collection and indexes the manifest, on a
        // report that parsed but may be arbitrarily shaped — a verdict is not
        // the point here, a panic is.
        let _ = report.check_verifiable();

        // RESOURCE shape, not just structure. A report that parsed came in
        // under ONE allowance for the whole tree, so the assertion is on the
        // total — counting six top-level lengths says nothing about an entity
        // whose own `dependencies` is enormous, which is the shape the caps
        // used to miss. The corpus carries documents built to lean on exactly
        // that.
        assert!(
            report_nodes(&report) <= muundo_core::MAX_REPORT_NODE_BUDGET,
            "a report past the cumulative budget must not have parsed at all",
        );
        // Round-trip: the wire twin must survive its own output.
        if let Ok(out) = serde_json::to_string(&report) {
            let _ = serde_json::from_str::<AnalysisReport>(&out);
        }
    }
});

/// What the report cost to build, in the units the budget charges: one per
/// node, plus the bytes of every string.
///
/// It has to MIRROR the production charges, not sample them. An oracle that
/// counts six top-level lengths passes on exactly the documents that got past
/// the budget — the ones that are small at the top and enormous underneath.
fn report_nodes(report: &AnalysisReport) -> u64 {
    fn json_nodes(v: &serde_json::Value) -> u64 {
        match v {
            serde_json::Value::String(s) => 1 + s.len() as u64,
            serde_json::Value::Array(a) => 1 + a.iter().map(json_nodes).sum::<u64>(),
            serde_json::Value::Object(o) => {
                1 + o
                    .iter()
                    .map(|(k, v)| 1 + k.len() as u64 + json_nodes(v))
                    .sum::<u64>()
            }
            _ => 1,
        }
    }
    fn text(s: &str) -> u64 {
        1 + s.len() as u64
    }
    fn texts<'a>(it: impl Iterator<Item = &'a String>) -> u64 {
        it.map(|s| text(s)).sum()
    }
    fn metadata(m: &std::collections::BTreeMap<String, serde_json::Value>) -> u64 {
        m.iter()
            .map(|(k, v)| 1 + k.len() as u64 + json_nodes(v))
            .sum()
    }
    fn chains(c: &[muundo_core::UseDefChain]) -> u64 {
        c.iter()
            .map(|u| {
                1 + text(&u.variable)
                    + u.use_lines.len() as u64
                    + texts(u.def_contains.iter())
            })
            .sum()
    }

    let mut total = 0u64;
    total += text(&report.repository_name) + text(&report.version) + text(&report.extracted_at);

    for e in &report.entities {
        total += 1
            + text(&e.name)
            + text(&e.qualified_name)
            + text(&e.file_path)
            + e.source_snippet.as_deref().map(text).unwrap_or(0);
        total += metadata(&e.metadata);
        // ON THE ENTITY, not on its body features. `parameters` is what the
        // function ACCEPTS and `returns_args` indexes into that same list, so
        // both live beside `name` and `file_path`; counting them inside the
        // optional block below did not compile, and would have skipped them
        // for every entity whose body features are absent.
        total += texts(e.parameters.iter()) + e.returns_args.len() as u64;
        // Body features: the chains, the argument flows, and the nested lists
        // inside each flow.
        if let Some(b) = &e.body_features {
            total += 1
                + b.regex_literals
                    .iter()
                    .map(|r| 1 + text(&r.pattern) + text(&r.flags))
                    .sum::<u64>()
                + b.loop_spans.len() as u64
                + chains(&b.use_def_chains)
                + chains(&b.parameter_uses)
                + b.argument_flows
                    .iter()
                    .map(|a| {
                        1 + text(&a.callee)
                            + a.positional
                                .iter()
                                .map(|p| 1 + p.as_deref().map(text).unwrap_or(0))
                                .sum::<u64>()
                            + a.positional_contained
                                .iter()
                                .map(|inner| 1 + texts(inner.iter()))
                                .sum::<u64>()
                            + a.keyword
                                .iter()
                                .map(|(k, v)| 1 + k.len() as u64 + text(v))
                                .sum::<u64>()
                    })
                    .sum::<u64>();
        }
    }

    total += report
        .dependencies
        .iter()
        .map(|d| {
            1 + text(&d.source)
                + text(&d.target)
                + d.resolved_target.as_deref().map(text).unwrap_or(0)
        })
        .sum::<u64>();
    total += report
        .call_edges
        .iter()
        .map(|c| 1 + text(&c.caller) + text(&c.callee) + text(&c.file_path))
        .sum::<u64>();
    total += report
        .hotspots
        .iter()
        .map(|h| 1 + text(&h.entity) + texts(h.reasons.iter()))
        .sum::<u64>();
    total += report
        .bridge_nodes
        .iter()
        .map(|b| {
            1 + text(&b.rust_qualified_name)
                + text(&b.python_name)
                + text(&b.python_module)
                + text(&b.file_path)
                + b.methods
                    .iter()
                    .map(|m| 1 + text(&m.rust_name) + text(&m.python_name))
                    .sum::<u64>()
        })
        .sum::<u64>();
    for p in report
        .state_flow_points
        .iter()
        .chain(report.advisory_points.iter())
    {
        total += 1 + text(&p.type_name) + text(&p.file_path) + text(&p.enclosing_function);
    }
    total += report
        .skipped_files
        .iter()
        .map(|f| 1 + text(&f.path) + text(&f.reason))
        .sum::<u64>();
    total += report
        .partial_analysis
        .iter()
        .map(|n| 1 + text(&n.stage) + text(&n.detail))
        .sum::<u64>();
    // The configuration manifest, charged exactly as the deserializers do: a
    // node per record, and the bytes of every string in it. An oracle that
    // skips a collection passes on documents built out of that collection,
    // which is the shape the budget exists to refuse.
    total += report
        .config_inputs
        .iter()
        .map(|c| 1 + text(&c.path) + text(&c.hash))
        .sum::<u64>();
    total += report
        .config_selections
        .iter()
        .map(|s| {
            1 + text(&s.context)
                + texts(s.candidates.iter())
                + s.selected.as_deref().map(text).unwrap_or(0)
        })
        .sum::<u64>();
    // Each cycle is a node plus the files that form it.
    total += report
        .dependency_cycles
        .iter()
        .map(|cycle| 1 + texts(cycle.iter()))
        .sum::<u64>();
    total += texts(report.reachable_from_entry.iter());
    total += report
        .file_hashes
        .iter()
        .map(|(k, v)| 1 + k.len() as u64 + text(v))
        .sum::<u64>();
    total += report
        .metrics_by_entity
        .keys()
        .map(|k| 1 + k.len() as u64)
        .sum::<u64>();
    total += report
        .module_use_def_chains
        .iter()
        .map(|(k, v)| 1 + k.len() as u64 + chains(v))
        .sum::<u64>();
    total += metadata(&report.metadata);
    total += texts(report.fragility.risk_factors.iter());

    // Provenance: the versions a report names are strings like any other.
    let prov = &report.analyzer_provenance;
    total += 1
        + text(&prov.muundo_version)
        + text(&prov.tree_sitter_version)
        + text(&prov.analyzed_at)
        + prov
            .grammar_versions
            .iter()
            .map(|(k, v)| 1 + k.len() as u64 + text(v))
            .sum::<u64>();
    if let Some(c) = &prov.configuration {
        total += 1
            + texts(c.languages.iter())
            + text(&c.ts_stateflow_strategy)
            + text(&c.plan);
    }
    total
}
