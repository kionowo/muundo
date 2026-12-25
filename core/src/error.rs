use thiserror::Error as ThisError;

/// Which whole-workload ceiling an [`Error::LimitExceeded`] crossed.
///
/// Structured so a consumer can branch on the dimension without parsing the
/// error's prose — `verify` uses it to tell a report's own recorded ceiling
/// (a reproduction divergence) from a verifier-imposed one (verifier exhaustion).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LimitKind {
    /// More admitted files than `max_file_count`.
    FileCount,
    /// Aggregate admitted source bytes over `max_total_bytes`.
    TotalBytes,
}

/// Core error type for the muundo engine.
#[derive(Debug, ThisError)]
pub enum Error {
    /// A parse / read failure. `source_file` carries the file it happened in
    /// (programmatically, so a consumer can correlate to a `SkippedFile` without
    /// re-parsing the message). Construct via [`Error::parse`] / [`Error::parse_at`].
    #[error("Parse error: {message}")]
    ParseError {
        message: String,
        source_file: Option<String>,
    },

    /// A file the reader refused, CLASSIFIED: a path that escaped the
    /// boundary, a handle that is not the file it was admitted as, a link the
    /// no-follow rule will not open — but also a file that was deleted between
    /// discovery and the read, or one the process may not read.
    ///
    /// The classification is the point. It used to be one code for every
    /// failure of a guarded open, so a file deleted mid-analysis came back as a
    /// SANDBOX VIOLATION: the HTTP surface answered 422 and an operator was
    /// paged for `rm`. Only a proven containment event carries a containment
    /// code — see [`SkipReason::is_containment`](crate::models::SkipReason::is_containment).
    ///
    /// Two halves, deliberately. `code` is what a caller branches on. `detail`
    /// names the canonical path and the boundary and is for the LOCAL LOG only:
    /// it describes the analysing machine, and the Display of this error (the
    /// sentence that reaches a report or an HTTP client) is the code's
    /// path-free one.
    #[error("{}", .code.public_reason())]
    FileRefused {
        code: crate::models::SkipReason,
        detail: String,
        source_file: Option<String>,
    },

    #[error("I/O error: {0}")]
    IoError(#[from] std::io::Error),

    #[error("Unsupported language: {0}")]
    UnsupportedLanguage(String),

    /// One or more `--languages` filter tokens did not match any known
    /// language alias or supported extension. Returned before the (expensive)
    /// file walk so an empty result is never silently produced by a typo.
    #[error("Unknown language filter(s): {0}. Known: {1}")]
    UnknownLanguageFilter(String, String),

    #[error("Graph error: {0}")]
    GraphError(String),

    #[error("Version mismatch: {0}")]
    VersionMismatch(String),

    /// Cooperative cancellation: the caller tripped a `CancellationToken`
    /// while analysis was running. Returned as soon as the next check
    /// point in the pipeline observes the flag.
    #[error("analysis cancelled")]
    Cancelled,

    /// A configured resource limit was exceeded by the analyzed workload
    /// (too many files, or aggregate source bytes over the cap). Returned
    /// instead of running the full pipeline so the server can map it to a
    /// client error (413) rather than a generic 500. Per-file oversize is a
    /// *skip*, not this error; this is reserved for whole-workload caps.
    ///
    /// `kind` names WHICH ceiling was crossed, so a consumer (e.g. `verify`,
    /// reproducing a report) can tell a report's own recorded ceiling from a
    /// verifier-imposed one without parsing the prose in `detail`.
    #[error("workload too large: {detail}")]
    LimitExceeded {
        /// Which dimension crossed its cap.
        kind: LimitKind,
        /// The human-readable detail (may name a number; never a path).
        detail: String,
    },

    /// The requested analysis root is not inside the configured containment
    /// boundary. Returned BEFORE any directory is opened, so the engine never
    /// enumerates a tree it was not authorised to look at.
    ///
    /// Carries no path. The caller supplied the root and already knows it; the
    /// BOUNDARY is the deployment's own layout, and a refusal is the last place
    /// to disclose it — this message reaches an HTTP client. A server maps this
    /// to the containment refusal it already answers for a root outside the
    /// workspace, rather than to a generic internal error.
    #[error("analysis root is outside the configured containment boundary")]
    RootOutsideContainment,
}

impl Error {
    /// The workload dimension this error crossed, when it is a
    /// [`Error::LimitExceeded`]; `None` for every other error. Lets a consumer
    /// branch on the exceeded ceiling without reading the prose.
    pub fn limit_kind(&self) -> Option<LimitKind> {
        match self {
            Error::LimitExceeded { kind, .. } => Some(*kind),
            _ => None,
        }
    }

    /// A parse error with no known source file.
    pub fn parse(message: impl Into<String>) -> Self {
        Error::ParseError {
            message: message.into(),
            source_file: None,
        }
    }

    /// A parse error tagged with the file it occurred in.
    pub fn parse_at(path: &std::path::Path, message: impl Into<String>) -> Self {
        Error::ParseError {
            message: message.into(),
            source_file: Some(path.display().to_string()),
        }
    }

    /// The stable code for this failure.
    ///
    /// ONE spelling per engine failure, for every surface that renders it. The
    /// HTTP server and the CLI both have to tell a caller WHICH refusal this
    /// is, and each spelling it itself is how the same event comes to have two
    /// names — a client that learned one from the server then does not
    /// recognise it from the command line.
    ///
    /// The prose (this error's `Display`) may be reworded at any time; a code,
    /// once published, may not.
    pub const fn code(&self) -> &'static str {
        self.published().code
    }

    /// The sentence this failure may be told to a CALLER, path-free by
    /// construction.
    ///
    /// `Display` is for the operator: it interpolates whatever the failure
    /// carried, and what it carries is often a path on the analysing machine —
    /// a canonical root, the file a parse died in, the boundary a walk stopped
    /// at. That is exactly right in a log and exactly wrong on a wire, and the
    /// HTTP surface was sending it: a caller who provoked an internal failure
    /// learned the server's directory layout from the answer.
    ///
    /// So the two are separated the way [`Error::FileRefused`] already
    /// separates them. This side is a FIXED string per variant — nothing is
    /// interpolated, so nothing can leak — and the `reason` code beside it says
    /// which failure it was. The detail stays in the log.
    pub const fn public_reason(&self) -> &'static str {
        self.published().reason
    }

    /// The code and the path-free sentence of this failure, as ONE value.
    ///
    /// [`code`](Self::code) and [`public_reason`](Self::public_reason) are two
    /// views of it, so a variant cannot be given a code without a sentence or
    /// have the two answered from different places.
    const fn published(&self) -> Published {
        match self {
            // The report's own vocabulary for a refused path — the same value a
            // `skipped_files` entry carries, so a caller reading a report and a
            // caller reading a refusal see one word. The sentence is already
            // the code's own path-free one.
            Error::FileRefused { code, .. } => Published::new(code.code(), code.public_reason()),
            Error::ParseError { .. } => {
                Published::new("parse_failed", "a file could not be read or decoded")
            }
            Error::IoError(_) => Published::new("io_failed", "a filesystem operation failed"),
            Error::UnsupportedLanguage(_) => {
                Published::new("unsupported_language", "no grammar for that language")
            }
            Error::UnknownLanguageFilter(..) => Published::new(
                "unknown_language_filter",
                "one or more language filter tokens name no known language",
            ),
            Error::GraphError(_) => Published::new("graph_failed", "the graph could not be built"),
            Error::VersionMismatch(_) => Published::new(
                "version_mismatch",
                "the pinned analyzer and grammar versions disagree with the lock file",
            ),
            Error::Cancelled => {
                Published::new("cancelled", "the analysis was stopped before it finished")
            }
            Error::LimitExceeded { .. } => Published::new(
                "workload_too_large",
                "the requested workload crosses a configured ceiling \
                 (MUUNDO_MAX_FILE_COUNT, MUUNDO_MAX_TOTAL_BYTES)",
            ),
            Error::RootOutsideContainment => Published::new(
                "root_outside_boundary",
                "the requested root is outside the configured containment boundary",
            ),
        }
    }

    /// A refusal to read `path`, classified by `code`, with `detail` kept for
    /// the log.
    pub fn refused(
        path: &std::path::Path,
        code: crate::models::SkipReason,
        detail: impl Into<String>,
    ) -> Self {
        Error::FileRefused {
            code,
            detail: detail.into(),
            source_file: Some(path.display().to_string()),
        }
    }
}

/// What a failure publishes: the stable machine code and the fixed sentence.
struct Published {
    /// What a caller branches on. Never re-spelled once published.
    code: &'static str,
    /// What a caller may be told. Path-free, and free to be reworded.
    reason: &'static str,
}

impl Published {
    /// A pair, in the order the reference documents them: code, then sentence.
    const fn new(code: &'static str, reason: &'static str) -> Self {
        Self { code, reason }
    }
}

pub type Result<T> = std::result::Result<T, Error>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_error_carries_structured_source_file() {
        match Error::parse_at(std::path::Path::new("src/m.py"), "boom") {
            Error::ParseError {
                message,
                source_file,
            } => {
                assert_eq!(message, "boom");
                assert_eq!(source_file.as_deref(), Some("src/m.py"));
            }
            other => panic!("expected ParseError, got {other:?}"),
        }
        assert!(matches!(
            Error::parse("no file"),
            Error::ParseError {
                source_file: None,
                ..
            }
        ));
    }
}

#[cfg(test)]
mod code_tests {
    use super::{Error, LimitKind};

    /// Every engine code is explained in the published reference.
    ///
    /// Both front-ends render these, so a code nobody documented reaches a
    /// customer's console with nothing to look it up in — and the first thing
    /// they do is go back to matching the sentence, which is what the code
    /// exists to stop.
    #[test]
    fn every_engine_code_is_in_the_published_reference() {
        let reference = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../docs/REFERENCE.md"),
        )
        .expect("the published reference is beside this crate");
        let flat = reference.split_whitespace().collect::<Vec<_>>().join(" ");

        // One of each variant. Exhaustive by construction: a variant added
        // without a line here does not compile.
        let every: Vec<Error> = vec![
            Error::parse("x"),
            Error::refused(
                std::path::Path::new("x"),
                crate::models::SkipReason::ContainmentEscape,
                "d",
            ),
            Error::IoError(std::io::Error::other("x")),
            Error::UnsupportedLanguage("x".into()),
            Error::UnknownLanguageFilter("x".into(), "y".into()),
            Error::GraphError("x".into()),
            Error::VersionMismatch("x".into()),
            Error::Cancelled,
            Error::LimitExceeded {
                kind: LimitKind::TotalBytes,
                detail: "x".into(),
            },
            Error::RootOutsideContainment,
        ];
        for error in &every {
            let code = error.code();
            assert!(
                flat.contains(&format!("`{code}`")),
                "the reference does not explain the engine code `{code}`",
            );
            assert!(
                code.chars().all(|c| c.is_ascii_lowercase() || c == '_'),
                "a code must stay comparable as a plain token: {code}",
            );
        }
    }
}
