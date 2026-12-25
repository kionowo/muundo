//! The program a report is made by, when it is not `muundo` itself.
//!
//! A binary built on the engine records its name, its version
//! and anything else it wants every report to carry, once, before the first
//! analysis. Every report made after says so in
//! `analyzer_provenance.program`. Nothing else reads it: it is not an input of
//! the analysis, so it is not in the snapshot id, and it changes no answer.

use std::sync::OnceLock;

use crate::models::ProgramIdentity;

/// Set once by [`record`].
static PROGRAM: OnceLock<ProgramIdentity> = OnceLock::new();

/// Record the program every report of this process names. Once: a second call
/// is refused and hands its identity back, and the first one stands.
pub fn record(program: ProgramIdentity) -> Result<(), ProgramIdentity> {
    PROGRAM.set(program)
}

/// The program recorded for this process, if one was.
pub fn recorded() -> Option<&'static ProgramIdentity> {
    PROGRAM.get()
}
