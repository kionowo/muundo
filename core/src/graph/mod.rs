//! Call-graph and dependency-graph construction via `petgraph`.

pub mod call;
pub mod dependency;

pub use call::{build_call_graph, build_call_graph_from_edges};
pub use dependency::{
    build_dependency_graph, build_dependency_graph_from_deps, build_file_dependency_graph,
    detect_cycles,
};
