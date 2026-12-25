//! Call graph construction from function/method call expressions.
//!
//! Nodes are keyed by the fully-qualified caller/callee names produced by the parser,
//! ensuring that same-named entities across different files/scopes remain distinct.

use std::collections::{HashMap, HashSet};

use petgraph::graph::{DiGraph, NodeIndex};

use crate::models::CallEdge;
use crate::parser::ParsedFile;

/// Edge label in the call graph.
#[derive(Debug, Clone)]
pub struct CallGraphEdge {
    pub file_path: String,
    pub line_number: u32,
}

/// Build a directed call graph from parsed files' call edges.
///
/// Nodes are fully-qualified function/method names (file::scope::name);
/// edges represent call relationships.
pub fn build_call_graph(
    files: &[ParsedFile],
) -> (DiGraph<String, CallGraphEdge>, HashMap<String, NodeIndex>) {
    let all_edges: Vec<CallEdge> = files
        .iter()
        .flat_map(|f| f.call_edges.iter().cloned())
        .collect();
    build_call_graph_from_edges(&all_edges)
}

/// Build a call graph from a pre-resolved slice of call edges — UNFILTERED.
///
/// Every edge becomes graph structure, external callees included. This is the
/// stable one-argument contract downstream Rust consumers depend on; the
/// analyzer's internal-only metric graph uses
/// [`build_filtered_call_graph_from_edges`] instead.
pub fn build_call_graph_from_edges(
    all_edges: &[CallEdge],
) -> (DiGraph<String, CallGraphEdge>, HashMap<String, NodeIndex>) {
    build_filtered_call_graph_from_edges(all_edges, None)
}

/// Build a call graph, optionally restricted to INTERNAL edges.
///
/// This is the METRIC graph: fan-in/out, depth and hotspot scores are computed
/// over it, so it must contain only INTERNAL coupling. When `internal_names` is
/// `Some`, an edge is included only if BOTH its caller and callee are analyzed
/// entities (their qualified names are in the set); an UNRESOLVED external
/// callee — a call to a third-party or stdlib function that is not an entity of
/// this workspace — is dropped. Those raw edges still appear in
/// `AnalysisReport.call_edges` for visibility; they simply must not add a
/// phantom node that inflates a caller's fan-out, its depth, or its hotspot
/// score. `None` keeps every edge (the unfiltered wrapper above).
pub fn build_filtered_call_graph_from_edges(
    all_edges: &[CallEdge],
    internal_names: Option<&HashSet<&str>>,
) -> (DiGraph<String, CallGraphEdge>, HashMap<String, NodeIndex>) {
    let mut graph = DiGraph::new();
    let mut node_indices: HashMap<String, NodeIndex> = HashMap::new();

    // Ensure all callers and callees of METRIC edges have nodes. A node is
    // created only for an endpoint that participates in a kept edge, so an
    // external callee never becomes a graph node at all.
    for edge in all_edges {
        if !is_metric_edge(edge, internal_names) {
            continue;
        }
        ensure_node(&mut graph, &mut node_indices, &edge.caller);
        ensure_node(&mut graph, &mut node_indices, &edge.callee);
    }

    // Add edges, deduplicated by (caller, callee). Repeated calls between the
    // same pair (e.g. `helper()` invoked twice) would otherwise create parallel
    // edges and inflate fan-in/fan-out, hotspots, and fragility — metrics that
    // are meant to reflect *distinct* coupling, not call frequency. The first
    // occurrence wins so the edge keeps a representative call site.
    let mut seen: HashSet<(NodeIndex, NodeIndex)> = HashSet::new();
    for edge in all_edges {
        if !is_metric_edge(edge, internal_names) {
            continue;
        }
        let caller_idx = node_indices[&edge.caller];
        let callee_idx = node_indices[&edge.callee];
        if !seen.insert((caller_idx, callee_idx)) {
            continue;
        }
        graph.add_edge(
            caller_idx,
            callee_idx,
            CallGraphEdge {
                file_path: edge.file_path.clone(),
                line_number: edge.line_number,
            },
        );
    }

    (graph, node_indices)
}

/// Whether `edge` belongs in the metric graph: always when no filter is given,
/// otherwise only when BOTH ends are analyzed entities.
fn is_metric_edge(edge: &CallEdge, internal_names: Option<&HashSet<&str>>) -> bool {
    match internal_names {
        None => true,
        Some(names) => names.contains(edge.caller.as_str()) && names.contains(edge.callee.as_str()),
    }
}

/// Add a node for `name` unless the graph already has one.
fn ensure_node(
    graph: &mut DiGraph<String, CallGraphEdge>,
    node_indices: &mut HashMap<String, NodeIndex>,
    name: &String,
) {
    if !node_indices.contains_key(name) {
        let idx = graph.add_node(name.clone());
        node_indices.insert(name.clone(), idx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_empty_call_graph() {
        let files: Vec<ParsedFile> = Vec::new();
        let (graph, indices) = build_call_graph(&files);
        assert_eq!(graph.node_count(), 0);
        assert!(indices.is_empty());
    }

    /// Parse real source into a real `ParsedFile`. The `&[ParsedFile]` wrapper
    /// below is what the analyzer calls, and it can only be reached this way —
    /// `ParsedFile` owns a tree-sitter tree and a private field, so it cannot
    /// be assembled by hand.
    fn parsed(name: &str, source: &str) -> crate::parser::ParsedFile {
        // The name is a label, not an identity: see `edges_of`. The counter is
        // what makes the directory belong to this call.
        use std::sync::atomic::{AtomicU32, Ordering};
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "muundo_call_graph_{name}_{}_{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{name}.py"));
        std::fs::write(&path, source).unwrap();
        let parsed = crate::parser::parse_file(&path).expect("the fixture parses");
        let _ = std::fs::remove_dir_all(&dir);
        parsed
    }

    #[test]
    fn the_wrapper_carries_a_parsed_files_call_edges_into_the_graph() {
        // `build_call_graph(&[ParsedFile])` is the entry point the analyzer
        // uses; every other test here calls the `_from_edges` form underneath
        // it. An empty-slice test cannot tell a working wrapper from one that
        // returns an empty graph — and that is exactly what survived.
        let file = parsed(
            "caller",
            "def helper():\n    pass\n\ndef main():\n    helper()\n",
        );
        assert!(
            !file.call_edges.is_empty(),
            "the fixture produced no call edges"
        );

        let (graph, indices) = build_call_graph(std::slice::from_ref(&file));
        assert!(graph.node_count() > 0, "the wrapper dropped every edge");
        assert_eq!(graph.edge_count(), file.call_edges.len());
        assert!(
            indices.keys().any(|k| k.ends_with("::main")),
            "the caller is missing from the graph: {:?}",
            indices.keys().collect::<Vec<_>>()
        );
    }

    fn call(caller: &str, callee: &str, line: u32) -> CallEdge {
        CallEdge {
            caller: caller.to_string(),
            callee: callee.to_string(),
            file_path: "m.rs".to_string(),
            line_number: line,
            resolution: None,
            resolved_by: None,
            placed_by: None,
            wrote: None,
            column: None,
            declaration_line: None,
            open_reason: None,
        }
    }

    #[test]
    fn an_external_callee_never_becomes_a_node_in_the_metric_graph() {
        // The reason the filtered form exists, in its own words: an unresolved
        // third-party or stdlib callee must not "add a phantom node that
        // inflates a caller's fan-out, its depth, or its hotspot score". Every
        // number this crate sells is computed over this graph, and neither test
        // here ever passed `Some(...)` — the filter was entirely unexercised.
        let internal: HashSet<&str> = ["m::a", "m::b"].into_iter().collect();
        let edges = vec![
            call("m::a", "m::b", 1),
            call("m::a", "os.system", 2),
            call("m::a", "json.dumps", 3),
        ];

        let (graph, indices) = build_filtered_call_graph_from_edges(&edges, Some(&internal));
        assert_eq!(
            graph.node_count(),
            2,
            "an external callee became a node: {indices:?}"
        );
        assert!(!indices.contains_key("os.system"));

        let fan = crate::metrics::compute_fan_in_out(&graph, &indices);
        assert_eq!(fan["m::a"], (0, 1), "two external calls inflated fan_out");
    }

    #[test]
    fn both_ends_must_be_internal_for_an_edge_to_count() {
        // The condition is an AND. A call arriving FROM outside the analysed
        // set is not internal coupling either, and counting it would inflate
        // the callee's fan-in with traffic from code this run never saw.
        let internal: HashSet<&str> = ["m::b"].into_iter().collect();
        let (graph, indices) =
            build_filtered_call_graph_from_edges(&[call("vendor::x", "m::b", 1)], Some(&internal));
        assert_eq!(
            graph.node_count(),
            0,
            "a half-internal edge was kept: {indices:?}"
        );
    }

    #[test]
    fn the_unfiltered_form_keeps_every_edge() {
        // The documented one-argument contract downstream Rust consumers
        // depend on: `None` means keep everything, external callees included.
        // If it started filtering, those consumers would silently lose edges.
        let edges = vec![call("m::a", "m::b", 1), call("m::a", "os.system", 2)];
        let (graph, indices) = build_call_graph_from_edges(&edges);
        assert_eq!(graph.node_count(), 3);
        assert_eq!(graph.edge_count(), 2);
        assert!(indices.contains_key("os.system"));
    }

    #[test]
    fn deduplication_is_per_pair_and_per_direction() {
        // Collapsing repeated calls must not collapse DISTINCT coupling.
        // `a -> b` and `a -> c` are two dependencies; `a -> b` and `b -> a` are
        // a cycle, not one edge. Either collapse would understate fan-out and
        // hide the cycle that fragility scores.
        let edges = vec![
            call("m::a", "m::b", 1),
            call("m::a", "m::b", 2), // repeat: dropped
            call("m::a", "m::c", 3),
            call("m::b", "m::a", 4), // the other direction: kept
        ];
        let (graph, indices) = build_call_graph_from_edges(&edges);
        assert_eq!(graph.edge_count(), 3);

        let fan = crate::metrics::compute_fan_in_out(&graph, &indices);
        assert_eq!(fan["m::a"], (1, 2));
        assert_eq!(fan["m::b"], (1, 1));
        assert_eq!(fan["m::c"], (1, 0));
    }

    #[test]
    fn a_function_that_calls_itself_is_one_edge_in_and_out() {
        // Recursion. A self-loop is real coupling and must be counted once on
        // each side — dropping it would hide the shape `RecursionNoGuardRule`
        // exists to find.
        let (graph, indices) =
            build_call_graph_from_edges(&[call("m::f", "m::f", 1), call("m::f", "m::f", 2)]);
        assert_eq!(graph.edge_count(), 1);
        let fan = crate::metrics::compute_fan_in_out(&graph, &indices);
        assert_eq!(fan["m::f"], (1, 1));
    }

    #[test]
    fn the_edge_keeps_the_first_call_site_it_saw() {
        // Documented: "The first occurrence wins so the edge keeps a
        // representative call site." A reader following the graph back to the
        // source needs that line to be one that exists.
        let edges = vec![call("m::a", "m::b", 7), call("m::a", "m::b", 42)];
        let (graph, _) = build_call_graph_from_edges(&edges);
        let weight = graph.edge_weights().next().expect("one edge");
        assert_eq!(weight.line_number, 7);
    }

    #[test]
    fn repeated_edges_collapse_to_single_fan_out() {
        // N identical call edges between the same pair must yield exactly one
        // graph edge, so fan_out reflects distinct coupling, not call count.
        let edges: Vec<CallEdge> = (0..5)
            .map(|i| CallEdge {
                caller: "m::a".to_string(),
                callee: "m::b".to_string(),
                file_path: "m.rs".to_string(),
                line_number: i,
                resolution: None,
                resolved_by: None,
                placed_by: None,
                wrote: None,
                column: None,
                declaration_line: None,
                open_reason: None,
            })
            .collect();
        let (graph, indices) = build_call_graph_from_edges(&edges);
        assert_eq!(graph.edge_count(), 1, "parallel edges must be deduplicated");

        let fan = crate::metrics::compute_fan_in_out(&graph, &indices);
        assert_eq!(fan["m::a"], (0, 1), "caller fan_out must be 1, not 5");
        assert_eq!(fan["m::b"], (1, 0), "callee fan_in must be 1, not 5");
    }
}
