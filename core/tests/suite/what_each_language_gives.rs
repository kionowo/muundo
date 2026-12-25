//! The language matrix in `docs/REFERENCE.md`, computed rather than written.
//!
//! Each language has one small program under `tests/fixtures/languages/`:
//! two files, where `app` imports `lib`, a type of `app` extends one of
//! `lib`, and a function of `app` calls `helper`, which is documented and
//! branches once. What the engine makes of each program is the matrix. The
//! published table must say the same, cell for cell, or this test fails and
//! prints the table the engine gives.

use std::path::Path;

use muundo_core::models::{AnalysisReport, CallResolution, DependencyResolution, DependencyType};

/// The fixture directory of each language, in the order the table lists them.
const LANGUAGES: &[(&str, &str)] = &[
    ("Python", "python"),
    ("JavaScript", "javascript"),
    ("TypeScript", "typescript"),
    ("TSX", "tsx"),
    ("ArkTS", "arkts"),
    ("Rust", "rust"),
    ("Go", "go"),
    ("Java", "java"),
    ("C#", "csharp"),
    ("Kotlin", "kotlin"),
    ("C", "c"),
    ("C++", "cpp"),
    ("Ada", "ada"),
    ("PHP", "php"),
];

/// The capabilities, in the order of the table's columns.
const COLUMNS: &[&str] = &[
    "Declarations",
    "Parameters",
    "Imports in the tree",
    "Calls across files",
    "Inheritance",
    "Complexity",
    "Documentation",
    "Reachability",
];

/// Where the table sits in the reference.
const BEGIN: &str = "<!-- language-matrix:begin -->";
const END: &str = "<!-- language-matrix:end -->";

fn analysed(dir: &Path) -> AnalysisReport {
    muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.to_path_buf(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds")
}

/// What one language's program gives, column by column.
fn cells(report: &AnalysisReport) -> Vec<bool> {
    let helper = report
        .entities
        .iter()
        .find(|e| e.name.eq_ignore_ascii_case("helper"));
    let helper_qn = helper.map(|e| e.qualified_name.as_str()).unwrap_or("");
    let imports_in_tree = report.dependencies.iter().any(|d| {
        d.dep_type == DependencyType::Imports && d.resolution == Some(DependencyResolution::InTree)
    });
    let calls_across = report.call_edges.iter().any(|c| {
        c.callee == helper_qn
            && c.resolution == Some(CallResolution::InTree)
            && helper.is_some_and(|h| h.file_path != c.file_path)
    });
    let inheritance = report.dependencies.iter().any(|d| {
        matches!(
            d.dep_type,
            DependencyType::Extends | DependencyType::Implements
        ) && d.source.ends_with("Sub")
            && d.target.ends_with("Base")
    });
    let complexity = report
        .metrics_by_entity
        .get(helper_qn)
        .is_some_and(|m| m.cyclomatic_complexity >= 2);
    vec![
        helper.is_some(),
        helper.is_some_and(|h| h.parameters.len() == 1),
        imports_in_tree,
        calls_across,
        inheritance,
        complexity,
        helper.and_then(|h| h.documented) == Some(true),
        report.reachable_from_entry.contains(helper_qn),
    ]
}

/// The columns a language has no such thing for: C has no inheritance.
fn not_applicable(language: &str) -> &'static [&'static str] {
    match language {
        "C" => &["Inheritance"],
        _ => &[],
    }
}

/// One row as the table writes it: the language, then `yes`, `no` or `n/a`
/// per column. A column marked `n/a` must also be one the engine gives
/// nothing for, so it cannot hide a capability gone missing.
fn row(language: &str, cells: &[bool]) -> String {
    let marks: Vec<&str> = COLUMNS
        .iter()
        .zip(cells)
        .map(
            |(column, &given)| match (not_applicable(language).contains(column), given) {
                (true, false) => "n/a",
                (true, true) => "yes, though marked n/a",
                (false, true) => "yes",
                (false, false) => "no",
            },
        )
        .collect();
    format!("| {language} | {} |", marks.join(" | "))
}

/// The rows the reference publishes, each cut to its computed cells — the
/// last column, the limits, is prose.
fn published() -> Vec<String> {
    let reference =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../docs/REFERENCE.md"))
            .expect("the reference");
    let start = reference.find(BEGIN).expect("the matrix's opening marker") + BEGIN.len();
    let end = reference.find(END).expect("the matrix's closing marker");
    reference[start..end]
        .lines()
        .filter(|line| line.starts_with("| ") && !line.starts_with("| Language"))
        .filter(|line| !line.starts_with("|---"))
        .map(|line| {
            let parts: Vec<&str> = line.split('|').map(str::trim).collect();
            // `| L | c1 | … | c8 | limits |` splits into an empty first part,
            // the language, eight cells, the limits and an empty last part.
            let kept = &parts[1..2 + COLUMNS.len()];
            format!("| {} |", kept.join(" | "))
        })
        .collect()
}

#[test]
fn the_published_language_matrix_is_what_the_engine_gives() {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/languages");
    let computed: Vec<String> = LANGUAGES
        .iter()
        .map(|(language, dir)| row(language, &cells(&analysed(&fixtures.join(dir)))))
        .collect();
    let header = format!("| Language | {} |", COLUMNS.join(" | "));
    assert_eq!(
        published(),
        computed,
        "\nthe reference's matrix is not what the engine gives; the engine's rows:\n{header}\n{}\n",
        computed.join("\n"),
    );
}
