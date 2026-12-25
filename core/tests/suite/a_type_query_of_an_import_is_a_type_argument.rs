//! `importOriginal<typeof import('./m')>()` is a call with a type argument,
//! in TypeScript, TSX and ArkTS alike.
//!
//! Upstream's grammar settled `import('x')` after `f<` as an expression while
//! building its table, so the call read as a comparison: with no arguments an
//! error node that swallowed the calls after it, with arguments a wrong tree
//! and no error. Vitest writes it in every mock. The vendored grammars keep
//! both readings until the input decides.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-type-query-import-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// A Vitest file: a mock reading the original module, then the calls of a
/// test after it.
const TEST: &str = "\
vi.mock('./m', async (importOriginal) => {
  const actual = await importOriginal<typeof import('./m')>();
  return { ...actual };
});

describe('run', () => {
  it('runs', () => {
    expect(run(1)).toBe(1);
  });
});

const n = convert<typeof import('./m')>(2);
";

/// The report of the Vitest file, written with the extension `ext`.
fn analysed(ext: &str) -> (String, muundo_core::models::AnalysisReport) {
    let dir = scratch();
    let file = format!("run.test.{ext}");
    std::fs::write(dir.join(&file), TEST).expect("write");
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    let _ = std::fs::remove_dir_all(&dir);
    (file, report)
}

#[test]
fn a_mock_reading_its_original_module_is_parsed_whole() {
    for ext in ["ts", "tsx", "ets"] {
        let (file, report) = analysed(ext);
        assert!(
            report.partial_analysis.is_empty(),
            "{file}: {:?}",
            report.partial_analysis
        );
        let calls: Vec<(&str, u32)> = report
            .call_edges
            .iter()
            .filter(|c| c.file_path == file)
            .map(|c| {
                (
                    c.callee.rsplit(['.', ':']).next().unwrap_or(""),
                    c.line_number,
                )
            })
            .collect();
        for (callee, line) in [
            ("importOriginal", 2),
            ("describe", 6),
            ("it", 7),
            ("expect", 8),
            ("run", 8),
            ("convert", 12),
        ] {
            assert!(
                calls.contains(&(callee, line)),
                "{file}: no call to {callee} at line {line} in {calls:?}"
            );
        }
    }
}
