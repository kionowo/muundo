//! A Kotlin body closed on its own line — `companion object { const val X =
//! 1 }` — is read whole, and the report says so.
//!
//! The grammar wants a member terminator after every class member, the last
//! one included, and only a newline or a `;` supplied it. A `}` on the same
//! line got none, so tree-sitter invented one as a hidden MISSING token: the
//! members were all there, but the file was reported as recovered "from 0
//! syntax error(s) and 0 missing token(s)", the report `incomplete`, and
//! `--fail-on-incomplete` failed every tree that wrote one such body.

use muundo_core::models::{CompletenessState, EntityKind};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-kotlin-one-line-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

fn analyzed(files: &[(&str, &str)]) -> muundo_core::models::AnalysisReport {
    let dir = scratch();
    for (path, text) in files {
        std::fs::write(dir.join(path), text).unwrap();
    }
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    let _ = std::fs::remove_dir_all(&dir);
    report
}

/// The kind of the entity of that qualified name, when there is one.
fn kind(report: &muundo_core::models::AnalysisReport, qualified: &str) -> Option<EntityKind> {
    report
        .entities
        .iter()
        .find(|e| e.qualified_name == qualified)
        .map(|e| e.entity_type.clone())
}

/// Every one-line body shape, in one tree: a companion and a named
/// companion, an `object`, a nested `object`, an `init` block, an enum with
/// members, an interface, an anonymous `object`, and two members split by `;`.
const ACCOUNT: &str = "package p\n\
class Account(val id: Int) {\n\
    companion object { fun open() = Account(1) }\n\
    object Factory { fun empty() = Account(0) }\n\
    init { check(id >= 0) }\n\
}\n";

const STRINGS: &str = "package p\n\
class Named { companion object Builder { fun build() = Named() } }\n\
object Limits { const val MAX = 10; val min = 0 }\n\
fun join(a: String, b: String) = a + b\n";

const SHAPES: &str = "package p\n\
enum class Side { LEFT, RIGHT; fun flip() = if (this == LEFT) RIGHT else LEFT }\n\
interface Shape { fun area(): Double }\n\
class Holder { companion object { const val X = 1 } }\n\
val any = object : Shape { override fun area() = 1.0 }\n";

#[test]
fn a_body_closed_on_its_line_is_read_whole() {
    let report = analyzed(&[
        ("Account.kt", ACCOUNT),
        ("Strings.kt", STRINGS),
        ("Shapes.kt", SHAPES),
    ]);

    assert!(
        report
            .partial_analysis
            .iter()
            .all(|n| n.stage != "parse_recovery"),
        "no file was recovered: {:?}",
        report.partial_analysis
    );
    let completeness = report.completeness.clone().expect("every report has one");
    assert_eq!(
        completeness.state,
        CompletenessState::Complete,
        "{completeness:?} / {:?}",
        report.partial_analysis
    );

    // The names a migration tool pairs entities on: a companion member
    // carries no companion segment, named companion or not; a nested
    // `object` keeps its own.
    for (qualified, expected) in [
        ("Account.kt::Account::open", EntityKind::Method),
        ("Account.kt::Account::Factory::empty", EntityKind::Method),
        ("Strings.kt::Named::build", EntityKind::Method),
        ("Strings.kt::join", EntityKind::Function),
        ("Shapes.kt::Side::flip", EntityKind::Method),
    ] {
        assert_eq!(
            kind(&report, qualified),
            Some(expected),
            "{qualified} in {:?}",
            report
                .entities
                .iter()
                .map(|e| e.qualified_name.as_str())
                .collect::<Vec<_>>()
        );
    }
}
