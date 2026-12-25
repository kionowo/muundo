//! Architectural metrics: fan-in/fan-out, cyclomatic complexity, hotspots, fragility.

pub mod cyclomatic;
pub mod fan;
pub mod fragility;
pub mod hotspot;

pub use cyclomatic::compute_cyclomatic;
pub use fan::compute_fan_in_out;
pub use fragility::{compute_fragility, compute_risk_index, ComplexityMetrics, DependencyMetrics};
pub use hotspot::compute_hotspots;
