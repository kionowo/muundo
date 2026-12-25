//! # muundo-core
//!
//! A typed code graph, computed from the source rather than described.
//!
//! This crate provides:
//! - **Tree-sitter parsing** for Python, JavaScript/TypeScript, and Rust
//! - **Call-graph and dependency-graph** construction via `petgraph`
//! - **Architectural metrics**: fan-in/fan-out, cyclomatic complexity, hotspots, fragility
//! - **Cross-language FFI bridge extraction**: discovers PyO3 `#[pyclass]`, `#[pyfunction]`,
//!   `#[pymodule]`, `#[pymethods]` and maps Rust symbols to Python-visible names
//! - **HTTP state-flow tracing**: detects `extensions_mut().insert(T)`,
//!   `extensions().get::<T>()`, `headers().get("Name")` — framework-agnostic
//! - **Bridge stitching**: matches Python imports to Rust `#[pymodule]` declarations,
//!   creating `DependencyType::Ffi` edges in the dependency graph
//! - **Parallel analysis** via `rayon` for multi-file codebases
//! - **Cooperative cancellation** via [`CancellationToken`]: callers (e.g. the
//!   HTTP server's `/analyze` handler) pass a token into
//!   [`analyze_with_cancel`]; the pipeline polls it at safe boundaries
//!   (file walk, parse-loop batches, metric passes) and unwinds with
//!   [`Error::Cancelled`] so timed-out requests release backend capacity
//!   instead of running the full pipeline.
//!
//! The crate is designed to be consumed by both a CLI binary (`muundo`)
//! and PyO3 Python bindings (`muundo`).

pub mod admission;
pub mod analyzer;
pub mod architecture;
pub mod bounded;
/// `build.rs`'s version and fingerprint logic, compiled here only so its tests
/// run with the crate's: a build script has no test harness of its own.
#[cfg(test)]
#[path = "../build/identity.rs"]
mod build_identity;
mod builtin_names;
mod c_decoration;
mod call_store;
mod caller_scope;
pub mod cancel;
mod cargo_features;
mod closed_holder;
mod cpp_aliases;
mod cpp_macro_syntax;
mod cpp_operators;
mod defines;
pub mod diff;
mod dispatch;
pub mod error;
pub mod excerpt;
pub mod graph;
pub mod impact;
pub mod index;
mod library_types;
pub mod lsp;
pub mod metrics;
pub mod models;
mod module_links;
mod open_reasons;
mod overloads;
mod pack;
/// Source parsing, and the byte budget every read is admitted through.
///
/// # Claiming bytes is owned, and only owned
///
/// [`ByteBudget`](parser::ByteBudget) tracks four quantities that only mean
/// anything together: capacity claimed, bytes a read delivered, bytes
/// committed, and how many reservations hold delivered bytes. The last decides
/// whether a waiting reader may conclude the workload is over budget, so a
/// caller that moves one without the others can leave a holder nothing will
/// retire — and a holder nothing retires disables that conclusion for the rest
/// of the process.
///
/// So [`BudgetReservation`](parser::BudgetReservation) owns the whole
/// lifecycle, and the operations that create a holder are not reachable from
/// outside this crate. The examples below are `compile_fail` on purpose: each
/// is a real method, and each one turning green again means the boundary was
/// reopened.
///
/// ```compile_fail
/// # use muundo_core::parser::ByteBudget;
/// let budget = ByteBudget::new(100);
/// // Creates delivered bytes AND a holder, with no owner to retire either.
/// budget.reserve_observed(10, 0, None).unwrap();
/// ```
///
/// ```compile_fail
/// # use muundo_core::parser::ByteBudget;
/// let budget = ByteBudget::new(100);
/// // Takes capacity nothing will give back.
/// let _ = budget.reserve_speculative(10);
/// ```
///
/// ```compile_fail
/// # use muundo_core::parser::ByteBudget;
/// let budget = ByteBudget::new(100);
/// budget.release(10);
/// ```
///
/// ```compile_fail
/// # use muundo_core::parser::ByteBudget;
/// let budget = ByteBudget::new(100);
/// // Commits bytes without retiring the holder that owns them.
/// budget.commit(10);
/// ```
///
/// `BudgetReservation::shrink_to` is
/// internal for the same reason: it is what a reader calls after a read it had
/// already claimed for, and given a value ABOVE what it holds it would record
/// bytes no capacity was taken for.
///
/// ```compile_fail
/// # use muundo_core::parser::{BudgetReservation, ByteBudget};
/// let budget = ByteBudget::new(100);
/// let mut reservation = BudgetReservation::new(Some(&budget));
/// reservation.shrink_to(500);
/// ```
///
/// What a caller outside the crate does instead, and the read-only view that
/// stays open because reading four numbers cannot put them out of step:
///
/// ```
/// use muundo_core::parser::{BudgetReservation, ByteBudget};
/// let budget = ByteBudget::new(1_000);
/// {
///     let mut reservation = BudgetReservation::new(Some(&budget));
///     reservation.grow_observed(400).expect("400 fits inside 1000");
///     assert_eq!(budget.observed(), 400);
/// }
/// // Dropped: everything it held came back.
/// assert_eq!(budget.observed(), 0);
/// assert_eq!(budget.in_flight(), 0);
/// ```
pub mod parse_cache;
pub mod parser;
mod php_arrays;
mod php_closures;
mod php_spelling;
pub mod program;
mod pyo3_calls;
mod report_store;
mod rust_conversions;
mod rust_receivers;
pub use report_store::{analyze_reusing, GivenAgain, KeepingWriter, ReportReuse, ToKeep};
pub mod reachability;
mod reads;
pub mod snapshot;
pub mod source_path;
pub mod store;
mod synthetic;
pub mod verify;
pub mod verify_path;
pub mod view;
pub mod viz;
mod witness;

pub use admission::{
    resolve_memory_admission, DEFAULT_RSS_AMPLIFICATION, MIN_EFFECTIVE_TOTAL_BYTES,
};
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub use analyzer::calls_answered_again;
pub use analyzer::{
    analyze, analyze_with_cancel, analyze_with_parse_cache, discover_source_files,
    include_reachability_expansions, include_reachability_queries,
    retained_perfile_dependency_entries, AnalysisPlan, AnalyzeOptions, SourceDiscovery,
    TsStateflowStrategy, DEFAULT_MAX_CALL_TEXT_BYTES, DEFAULT_MAX_FILE_COUNT,
    DEFAULT_MAX_FILE_SIZE, DEFAULT_MAX_TOTAL_BYTES, DISCOVERY_IGNORE_RULE, REPORT_SCHEMA_VERSION,
};
// Re-exported on their own so the deprecation reaches an external caller without
// warning here: both are completeness-blind compatibility shims — a new caller
// uses `discover_source_files` and checks `SourceDiscovery::is_complete`.
#[allow(deprecated)]
pub use analyzer::{list_source_files, list_source_files_with_status};
pub use cancel::CancellationToken;
pub use error::{Error, LimitKind};
pub use models::*;
pub use parse_cache::ParseCache;
pub use parser::import_resolver::configs_refused_for_budget;
/// Languages defined in another crate — see [`languages::LanguageModule`].
pub use parser::language_module as languages;
pub use parser::{tombstone_parser_constructions, Language};
pub use reachability::{classify_entry_points, compute_reachability};
