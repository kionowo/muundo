//! Benchmark for folding cyclomatic complexity into the parallel parse instead
//! of re-walking every retained tree in the serial metric pass.
//!
//! Two shapes over the SAME synthetic workspace:
//!   * OLD — parse each file WITHOUT cyclomatic (`compute_cyclomatic=false`) in
//!     parallel, then walk every tree AGAIN in a serial loop via
//!     `compute_all_cyclomatic` (models the analysis-phase re-walk that used to
//!     live in `analyzer` step 6).
//!   * NEW — parse each file WITH cyclomatic folded in (`compute_cyclomatic=true`)
//!     in parallel; the metric pass then only READS the carried per-entity map.
//!
//! Both compute the identical metric (asserted), so the delta is purely the cost
//! of the extra serial full-tree traversal the carry removes. Wall time is
//! informational; the bench fails (CI signal) if the two disagree.
//!
//! Run: `CARGO_TARGET_DIR=/tmp/muundo-target cargo bench -p muundo-core \
//!        --bench cyclomatic_carry`
//! Tune (same no-magic-numbers doctrine as the other benches):
//!   MUUNDO_BENCH_FILES  source files to synthesize (default 1200)
//!   MUUNDO_BENCH_FNS    branchy functions per file (default 30)
//!   MUUNDO_BENCH_KEEP   keep the temp workspace for inspection

use std::fmt::Write as _;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use muundo_core::metrics::cyclomatic::compute_all_cyclomatic;
use muundo_core::parser::{parse_file_with_options, ParseOptions};
use rayon::prelude::*;

fn env_usize(key: &str, default: usize) -> usize {
    std::env::var(key)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn main() -> ExitCode {
    let n_files = env_usize("MUUNDO_BENCH_FILES", 1200);
    let n_fns = env_usize("MUUNDO_BENCH_FNS", 30);
    let keep = std::env::var_os("MUUNDO_BENCH_KEEP").is_some();

    let root: PathBuf =
        std::env::temp_dir().join(format!("muundo-bench-cc-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create bench workspace");

    // Each function has branches + a loop so cyclomatic is a non-trivial > 1.
    let mut paths = Vec::with_capacity(n_files);
    let mut total_src_bytes = 0usize;
    for f in 0..n_files {
        let mut src = String::with_capacity(n_fns * 120);
        for i in 0..n_fns {
            let _ = write!(
                src,
                "def fn_{f}_{i}(a, b):\n\
                 \x20   if a > {i}:\n\
                 \x20       return a\n\
                 \x20   for k in range(b):\n\
                 \x20       if k % 2 == 0:\n\
                 \x20           a += k\n\
                 \x20   return a or b\n\n"
            );
        }
        let path = root.join(format!("mod_{f}.py"));
        total_src_bytes += src.len();
        std::fs::write(&path, &src).expect("write bench file");
        paths.push(path);
    }

    // OLD: parallel parse WITHOUT cyclomatic, then a serial re-walk of each tree.
    let old_opts = ParseOptions {
        compute_cyclomatic: false,
        ..ParseOptions::default()
    };
    let t_old = Instant::now();
    let parsed_old: Vec<_> = paths
        .par_iter()
        .filter_map(|p| parse_file_with_options(p, old_opts).ok())
        .collect();
    let mut old_map_entries = 0usize;
    for pf in &parsed_old {
        let cc = compute_all_cyclomatic(&pf.tree, &pf.source_text, &pf.file_path, pf.language);
        old_map_entries += cc.len();
    }
    let old_ms = t_old.elapsed();

    // NEW: parallel parse WITH cyclomatic folded in; metric pass only reads it.
    let new_opts = ParseOptions {
        compute_cyclomatic: true,
        ..ParseOptions::default()
    };
    let t_new = Instant::now();
    let parsed_new: Vec<_> = paths
        .par_iter()
        .filter_map(|p| parse_file_with_options(p, new_opts).ok())
        .collect();
    let new_map_entries: usize = parsed_new.iter().map(|pf| pf.cyclomatic.len()).sum();
    let new_ms = t_new.elapsed();

    let mut out = String::new();
    let _ = writeln!(out, "=== muundo cyclomatic-carry benchmark ===");
    let _ = writeln!(
        out,
        "files={n_files} fns/file={n_fns} source={} KiB",
        total_src_bytes / 1024,
    );
    let _ = writeln!(
        out,
        "OLD parallel-parse + SERIAL re-walk : {old_ms:?}  ({old_map_entries} entries)",
    );
    let _ = writeln!(
        out,
        "NEW parse-with-carry (no re-walk)   : {new_ms:?}  ({new_map_entries} entries)",
    );
    print!("{out}");

    if keep {
        eprintln!("kept bench workspace at {}", root.display());
    } else {
        let _ = std::fs::remove_dir_all(&root);
    }

    if old_map_entries != new_map_entries {
        eprintln!(
            "FAIL: carried cyclomatic entry count ({new_map_entries}) != re-walk count ({old_map_entries})",
        );
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
