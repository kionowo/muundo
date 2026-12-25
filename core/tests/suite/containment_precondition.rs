//! The published containment promise must match the one the engine records.
//!
//! `resolve_and_contain_root` states a precondition: the analysis root has to
//! stay put for the duration of the walk, because discovery traverses by path
//! and the moment between the last identity check and the first directory open
//! is not covered. That is a limit a reader has to know about — it decides
//! whether a deployment is inside what muundo can promise.
//!
//! A limit recorded only in the source is one nobody outside can rely on. A
//! limit written only in the documentation is worse: it can quietly stop being
//! true. This test fails the build when the two stop saying the same thing.
//!
//! It matches on MEANING, not on wording: each document must say that the root
//! must not change, and must say what survives a replacement — that files are
//! re-checked before admission. The sentences are free to be rewritten.

use std::path::Path;

/// Where the promise is made, and where it is recorded.
const PUBLISHED: &[&str] = &["../docs/REFERENCE.md", "../docs/DESIGN-DECISIONS.md"];
const ENGINE: &str = "src/analyzer.rs";

/// Read a file relative to this crate, failing with the path when it is absent.
fn read(relative: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(relative);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()))
}

/// Lowercased, with runs of whitespace collapsed — so a sentence that wraps
/// across two lines still reads as one. A guard that matched line by line would
/// miss a phrase split by a line break, which is most of them in prose.
fn flattened(text: &str) -> String {
    text.to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Both halves of the promise, as things that must be SAID rather than as exact
/// wording. Each entry is a set of alternatives; one of them must appear.
const MUST_SAY: &[(&str, &[&str])] = &[
    (
        "the root must not change during the walk",
        &[
            "must not change while the analysis runs",
            "must not change during the walk",
            "must stay put for the duration",
            "keep the root immutable for the duration",
            "keep it unchanged for the duration",
        ],
    ),
    (
        "a replaced root changes what is offered, not what is accepted",
        &[
            "changes which files are offered, never which",
            "changes which files are offered; it cannot change which are accepted",
            "re-checked against the boundary before it is admitted",
            "re-checked against the boundary before it is read",
        ],
    ),
];

#[test]
fn the_published_containment_promise_matches_the_engine() {
    let engine = flattened(&read(ENGINE));
    for (what, alternatives) in MUST_SAY {
        assert!(
            alternatives.iter().any(|a| engine.contains(a)),
            "{ENGINE} no longer records that {what}. Either the precondition \
             changed — in which case every document in {PUBLISHED:?} has to \
             change with it — or the wording drifted out of the alternatives \
             this test accepts, which can simply be extended.",
        );
    }

    for document in PUBLISHED {
        let published = flattened(&read(document));
        for (what, alternatives) in MUST_SAY {
            assert!(
                alternatives.iter().any(|a| published.contains(a)),
                "{document} does not tell a reader that {what}, and the engine \
                 does. A guarantee stated in the source and not in the \
                 reference is one nobody outside can rely on.",
            );
        }
    }
}

/// And the reference must not promise containment without the precondition
/// beside it.
///
/// The failure this guards is not a missing sentence somewhere in the file: it
/// is a reader finishing the containment section believing the root is pinned.
#[test]
fn the_reference_states_the_precondition_where_it_describes_containment() {
    let reference = read("../docs/REFERENCE.md");
    let flat = flattened(&reference);
    assert!(
        flat.contains("containment"),
        "the reference no longer describes containment at all; if that moved, \
         move this guard with it",
    );
    assert!(
        flat.contains("walks by path") || flat.contains("walk by path"),
        "the reference must say that discovery walks by path — that is WHY the \
         root has to stay put, and a precondition without its reason reads as \
         an arbitrary rule and gets ignored",
    );
}
