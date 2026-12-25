//! Fan-in / fan-out computation from a petgraph DiGraph.

use std::collections::HashMap;

use petgraph::graph::{DiGraph, NodeIndex};
use petgraph::Direction;

/// Compute fan-in (in-degree) and fan-out (out-degree) for every node in the graph.
///
/// Returns a map from node name to `(fan_in, fan_out)`.
pub fn compute_fan_in_out<E>(
    graph: &DiGraph<String, E>,
    node_indices: &HashMap<String, NodeIndex>,
) -> HashMap<String, (u32, u32)> {
    let mut result = HashMap::new();

    for (name, &idx) in node_indices {
        let fan_in = graph.edges_directed(idx, Direction::Incoming).count() as u32;
        let fan_out = graph.edges_directed(idx, Direction::Outgoing).count() as u32;
        result.insert(name.clone(), (fan_in, fan_out));
    }

    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_fan_in_out_empty() {
        let graph: DiGraph<String, ()> = DiGraph::new();
        let indices = HashMap::new();
        let result = compute_fan_in_out(&graph, &indices);
        assert!(result.is_empty());
    }

    #[test]
    fn test_fan_in_out_chain() {
        let mut graph = DiGraph::new();
        let a = graph.add_node("a".to_string());
        let b = graph.add_node("b".to_string());
        let c = graph.add_node("c".to_string());
        graph.add_edge(a, b, ());
        graph.add_edge(b, c, ());

        let mut indices = HashMap::new();
        indices.insert("a".to_string(), a);
        indices.insert("b".to_string(), b);
        indices.insert("c".to_string(), c);

        let result = compute_fan_in_out(&graph, &indices);
        assert_eq!(result["a"], (0, 1)); // no in, one out
        assert_eq!(result["b"], (1, 1)); // one in, one out
        assert_eq!(result["c"], (1, 0)); // one in, no out
    }
}
