//! The integration tests of the `muundo` command, in ONE binary.
//!
//! Each module was a file of its own under `tests/`, and cargo built each one
//! into its own executable — a whole copy of the engine and its grammars,
//! linked again after every change. One binary links once.
//!
//! The tests that stay files of their own under `tests/` need a process to
//! themselves:
//!
//! - `exit_codes`: asserts how long a run takes;
//!
//! A new test goes here as a module unless it needs that too.

mod architecture;
mod asking;
mod diff;
mod examples;
mod graph_budgets;
mod query;
mod refusals;
mod snapshot;
mod verify_reproduction;
mod viewing;
mod views;
