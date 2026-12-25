//! muundo, run on its own source, stays an example of what it measures.
//!
//! A tool that scores complexity, cycles and documentation is read by what it
//! scores on itself. Measured on 2026-09-13 its worst production function had
//! a cyclomatic complexity of 137, 142 functions were above 10 and 69.8 % of
//! production entities were documented. The refactors that followed brought
//! that to one function at 11, every production entity documented, and no
//! import cycle.
//!
//! The one function at 11 is `Error::published`: ten error variants, each with
//! its own published code and sentence, is ten match arms. Getting it to 10
//! would take a catch-all arm, which lets a new variant compile without a code,
//! or merging two variants, which changes a published code.
//!
//! A change that raises a number fails here with the functions that did it.

use muundo_core::{analyze, AnalyzeOptions};
use std::collections::HashSet;
use std::path::Path;

/// The highest cyclomatic complexity allowed in production code.
const MAX_COMPLEXITY: u32 = 11;
/// How many production functions may exceed a complexity of 10.
const MAX_OVER_TEN: usize = 1;
/// Every production entity carries a doc comment or a docstring.
const MIN_DOC_COVERAGE: f32 = 1.0;

#[test]
fn muundo_on_its_own_source_stays_within_its_ceilings() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("the crate sits inside the workspace");
    let report = analyze(&AnalyzeOptions {
        root: root.to_path_buf(),
        // The code. `mkdocs.yml` keys are entities too, and none of them can
        // carry a doc comment.
        languages: vec!["rust".to_string(), "python".to_string()],
        ..AnalyzeOptions::default()
    })
    .expect("muundo analyses its own tree");

    assert!(
        report.is_complete(),
        "a partial self-analysis proves nothing: skipped {:?}, partial {:?}",
        report.skipped_files,
        report.partial_analysis,
    );
    assert!(
        report.dependency_cycles.is_empty(),
        "import cycles: {:?}",
        report.dependency_cycles,
    );

    let excluded: HashSet<&str> = report
        .entities
        .iter()
        .filter(|e| e.non_production.is_some())
        .map(|e| e.qualified_name.as_str())
        .collect();
    let mut complex: Vec<(u32, &str)> = report
        .metrics_by_entity
        .iter()
        .filter(|(name, _)| !excluded.contains(name.as_str()))
        .map(|(name, m)| (m.cyclomatic_complexity, name.as_str()))
        .filter(|(complexity, _)| *complexity > 10)
        .collect();
    complex.sort_unstable_by(|a, b| b.cmp(a));

    let worst = complex.first().map_or(0, |(complexity, _)| *complexity);
    let coverage = report
        .production
        .as_ref()
        .and_then(|p| p.doc_coverage)
        .expect("the self-analysis assesses documentation");
    // Read with `--nocapture` when lowering a ceiling: these are the numbers
    // the constants above are set to.
    eprintln!(
        "self-analysis: worst complexity {worst}, {} functions above 10, {:.2} % documented",
        complex.len(),
        coverage * 100.0,
    );
    assert!(
        worst <= MAX_COMPLEXITY,
        "the most complex production function is at {worst}, above the ceiling of \
         {MAX_COMPLEXITY}: {:?}",
        &complex[..complex.len().min(5)],
    );
    assert!(
        complex.len() <= MAX_OVER_TEN,
        "{} production functions exceed 10, above the ceiling of {MAX_OVER_TEN}: {:?}",
        complex.len(),
        &complex[..complex.len().min(10)],
    );

    let undocumented: Vec<&str> = report
        .entities
        .iter()
        .filter(|e| e.non_production.is_none() && e.documented == Some(false))
        .map(|e| e.qualified_name.as_str())
        .take(10)
        .collect();
    assert!(
        coverage >= MIN_DOC_COVERAGE,
        "production code is {:.1} % documented, below the floor of {:.1} %; for example {:?}",
        coverage * 100.0,
        MIN_DOC_COVERAGE * 100.0,
        undocumented,
    );
}
