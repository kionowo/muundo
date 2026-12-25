//! Dependency graph construction from import relationships.

use std::collections::{HashMap, HashSet};

use petgraph::algo::tarjan_scc;
use petgraph::graph::{DiGraph, NodeIndex};

use crate::models::{Dependency, DependencyStrength, DependencyType};
use crate::parser::ParsedFile;

/// Edge label in the dependency graph.
#[derive(Debug, Clone)]
pub struct DependencyEdge {
    pub dep_type: DependencyType,
    pub strength: DependencyStrength,
}

/// Build a directed dependency graph from parsed files' import relationships.
///
/// Nodes are module/file names; edges represent import dependencies.
pub fn build_dependency_graph(
    files: &[ParsedFile],
) -> (DiGraph<String, DependencyEdge>, HashMap<String, NodeIndex>) {
    let all_deps: Vec<Dependency> = files
        .iter()
        .flat_map(|f| f.dependencies.iter().cloned())
        .collect();
    build_dependency_graph_from_deps(&all_deps)
}

/// Build the FILE-level coupling graph used for fragility and cycle detection.
///
/// Nodes are the canonical paths of every analyzed file — including isolated
/// files with no imports, so a file is represented DIRECTLY, not merely as part
/// of a denominator. Edges are file→file only: a dependency contributes an edge
/// exactly when BOTH endpoints are analyzed files. Two kinds of edge are
/// deliberately excluded:
///
///   - external imports (target is a raw third-party specifier, not a file);
///   - function-level state-flow / FFI edges (endpoints are `file::function`
///     qualified names or `header::` pseudo-nodes, not file paths).
///
/// Leaving them out is what stops heterogeneous, non-file coupling from
/// inflating a file-based fragility score. Edges are deduped by
/// (source, target).
pub fn build_file_dependency_graph(
    file_paths: &[String],
    all_deps: &[Dependency],
) -> (DiGraph<String, DependencyEdge>, HashMap<String, NodeIndex>) {
    let mut graph = DiGraph::new();
    let mut node_indices: HashMap<String, NodeIndex> = HashMap::new();

    // Every analyzed file is a node, isolated or not.
    for path in file_paths {
        node_indices
            .entry(path.clone())
            .or_insert_with(|| graph.add_node(path.clone()));
    }

    let mut seen: HashSet<(NodeIndex, NodeIndex)> = HashSet::new();
    for dep in all_deps {
        // Both endpoints must be analyzed files — otherwise the edge is not
        // file→file coupling (external import, or a function-level edge).
        let (Some(&s), Some(&t)) = (node_indices.get(&dep.source), node_indices.get(&dep.target))
        else {
            continue;
        };
        if s == t || !seen.insert((s, t)) {
            continue;
        }
        graph.add_edge(
            s,
            t,
            DependencyEdge {
                dep_type: dep.dep_type.clone(),
                strength: dep.strength.clone(),
            },
        );
    }

    (graph, node_indices)
}

/// Build a dependency graph from a pre-assembled dependency slice.
///
/// Used by the analyzer to feed the graph the *merged* dependency set
/// (raw imports + stitched FFI/state-flow edges) so metrics and cycle
/// detection observe all edges, not only per-file import edges.
pub fn build_dependency_graph_from_deps(
    all_deps: &[Dependency],
) -> (DiGraph<String, DependencyEdge>, HashMap<String, NodeIndex>) {
    let mut graph = DiGraph::new();
    let mut node_indices: HashMap<String, NodeIndex> = HashMap::new();

    // Ensure all sources and targets have nodes
    for dep in all_deps {
        if !node_indices.contains_key(&dep.source) {
            let idx = graph.add_node(dep.source.clone());
            node_indices.insert(dep.source.clone(), idx);
        }
        if !node_indices.contains_key(&dep.target) {
            let idx = graph.add_node(dep.target.clone());
            node_indices.insert(dep.target.clone(), idx);
        }
    }

    // Add edges, deduplicated by (source, target). Repeated imports of the
    // same target would otherwise create parallel edges and inflate fan-out
    // and god-object detection. The first occurrence wins, keeping a
    // representative dep_type/strength.
    let mut seen: HashSet<(NodeIndex, NodeIndex)> = HashSet::new();
    for dep in all_deps {
        let source_idx = node_indices[&dep.source];
        let target_idx = node_indices[&dep.target];
        if !seen.insert((source_idx, target_idx)) {
            continue;
        }
        graph.add_edge(
            source_idx,
            target_idx,
            DependencyEdge {
                dep_type: dep.dep_type.clone(),
                strength: dep.strength.clone(),
            },
        );
    }

    (graph, node_indices)
}

/// Detect cycles in the dependency graph using Tarjan's SCC algorithm.
///
/// Returns a list of cycles, where each cycle is a list of node names.
/// Only SCCs with more than one node (actual cycles) are returned.
pub fn detect_cycles(graph: &DiGraph<String, DependencyEdge>) -> Vec<Vec<String>> {
    let sccs = tarjan_scc(graph);
    sccs.into_iter()
        .filter(|scc| scc.len() > 1)
        .map(|scc| scc.into_iter().map(|idx| graph[idx].clone()).collect())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_empty_graph() {
        let graph: DiGraph<String, DependencyEdge> = DiGraph::new();
        let cycles = detect_cycles(&graph);
        assert!(cycles.is_empty());
    }

    #[test]
    fn the_wrapper_carries_a_parsed_files_imports_into_the_graph() {
        // Same gap as the call graph: `build_dependency_graph(&[ParsedFile])`
        // is what the analyzer calls, and only the empty case was covered — so
        // a body returning an empty graph passed every test here.
        let dir =
            std::env::temp_dir().join(format!("muundo_dep_graph_wrapper_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("m.py");
        std::fs::write(&path, "import os\nimport json\n").unwrap();
        let file = crate::parser::parse_file(&path).expect("the fixture parses");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            !file.dependencies.is_empty(),
            "the fixture produced no imports"
        );

        let (graph, indices) = build_dependency_graph(std::slice::from_ref(&file));
        assert!(
            graph.node_count() > 0,
            "the wrapper dropped every dependency"
        );
        assert_eq!(graph.edge_count(), file.dependencies.len());
        assert!(
            indices.contains_key("os"),
            "{:?}",
            indices.keys().collect::<Vec<_>>()
        );
    }

    fn deps_of(pairs: &[(&str, &str)]) -> Vec<Dependency> {
        pairs
            .iter()
            .map(|(s, t)| {
                Dependency::declared(
                    s.to_string(),
                    t.to_string(),
                    DependencyType::Imports,
                    DependencyStrength::Strong,
                )
            })
            .collect()
    }

    fn cycles_of(pairs: &[(&str, &str)]) -> Vec<Vec<String>> {
        let (graph, _) = build_dependency_graph_from_deps(&deps_of(pairs));
        let mut found: Vec<Vec<String>> = detect_cycles(&graph)
            .into_iter()
            .map(|mut c| {
                c.sort();
                c
            })
            .collect();
        found.sort();
        found
    }

    // ── Cycle detection feeds the fragility score directly ──────────────────

    #[test]
    fn a_two_module_cycle_is_found_and_named() {
        // `cycle_count` is a term of `compute_fragility`. Everything below
        // exists because that number reaches a compliance report, and the only
        // test here was the empty graph.
        assert_eq!(cycles_of(&[("a", "b"), ("b", "a")]), vec![vec!["a", "b"]]);
    }

    #[test]
    fn a_chain_that_never_comes_back_is_not_a_cycle() {
        assert!(cycles_of(&[("a", "b"), ("b", "c"), ("c", "d")]).is_empty());
    }

    #[test]
    fn a_diamond_is_not_a_cycle() {
        // Two paths to the same module is ordinary structure, not a cycle.
        // Reporting it would make almost every codebase look Critical.
        assert!(cycles_of(&[("a", "b"), ("a", "c"), ("b", "d"), ("c", "d")]).is_empty());
    }

    #[test]
    fn a_single_module_is_never_a_cycle_on_its_own() {
        // Tarjan returns one SCC per node, so the `scc.len() > 1` filter is the
        // whole of the definition. Relaxed to `>= 1`, every module in the tree
        // becomes a cycle and every project scores maximal fragility.
        assert!(cycles_of(&[("a", "b")]).is_empty());
        // Even a module that imports itself: one node is not a cycle BETWEEN
        // modules, which is what this metric counts.
        assert!(cycles_of(&[("a", "a")]).is_empty());
    }

    #[test]
    fn a_long_cycle_is_reported_once_with_all_its_members() {
        // Not once per member. Counting the members would multiply the cycle
        // term by the cycle's length.
        let found = cycles_of(&[("a", "b"), ("b", "c"), ("c", "d"), ("d", "a")]);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0], vec!["a", "b", "c", "d"]);
    }

    #[test]
    fn two_independent_cycles_are_two_findings() {
        let found = cycles_of(&[("a", "b"), ("b", "a"), ("x", "y"), ("y", "x")]);
        assert_eq!(found, vec![vec!["a", "b"], vec!["x", "y"]]);
    }

    #[test]
    fn a_cycle_with_an_acyclic_tail_reports_only_the_cycle() {
        // `d` hangs off the cycle without being in it. Including it would
        // report modules as circular that a reader can verify are not.
        let found = cycles_of(&[("a", "b"), ("b", "a"), ("b", "d")]);
        assert_eq!(found, vec![vec!["a", "b"]]);
    }

    #[test]
    fn file_graph_nodes_all_files_edges_only_file_to_file() {
        let dep = |s: &str, t: &str, ty: DependencyType| {
            Dependency::declared(s.to_string(), t.to_string(), ty, DependencyStrength::Strong)
        };
        let files = vec!["a.py".to_string(), "b.py".to_string(), "c.py".to_string()];
        let deps = vec![
            dep("a.py", "b.py", DependencyType::Imports), // file→file: kept
            dep("a.py", "os", DependencyType::Imports),   // external target: dropped
            dep("a.py::f", "b.py::g", DependencyType::StateInject), // function-level: dropped
            dep("a.py", "a.py", DependencyType::Imports), // self-loop: dropped
        ];
        let (g, idx) = build_file_dependency_graph(&files, &deps);
        // Every analyzed file is a node, including the isolated c.py.
        assert_eq!(
            g.node_count(),
            3,
            "all files are nodes (incl. isolated c.py)"
        );
        assert!(
            idx.contains_key("c.py"),
            "isolated file is represented directly"
        );
        // Only the genuine file→file edge survives — external / function-level /
        // self edges never inflate the file-coupling graph.
        assert_eq!(g.edge_count(), 1, "only a.py→b.py couples two files");
    }

    #[test]
    fn repeated_deps_collapse_to_single_fan_out() {
        // N identical import edges between the same pair must yield one graph
        // edge so fan-out reflects distinct coupling, not import multiplicity.
        let deps: Vec<Dependency> = (0..4)
            .map(|_| {
                Dependency::declared(
                    "a".to_string(),
                    "b".to_string(),
                    DependencyType::Imports,
                    DependencyStrength::Strong,
                )
            })
            .collect();
        let (graph, indices) = build_dependency_graph_from_deps(&deps);
        assert_eq!(graph.edge_count(), 1, "parallel edges must be deduplicated");

        let fan = crate::metrics::compute_fan_in_out(&graph, &indices);
        assert_eq!(fan["a"], (0, 1));
        assert_eq!(fan["b"], (1, 0));
    }
}
