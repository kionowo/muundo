//! Fragility fast-plan benchmark: `AnalysisPlan::Full` vs `AnalysisPlan::Fragility`
//! over one synthetic workspace.
//!
//! The `fragility` command reads only the file-level dependency graph, doc
//! coverage and the analyzable-content flag — it never uses call edges, state
//! flow, cyclomatic metrics, hotspots or reachability. The fast plan therefore
//! skips those stages. This bench runs both plans on the SAME workspace and
//! prints:
//!   * wall time for each plan (the fast plan should be faster),
//!   * the collections each plan produced — CONFIRMING the fast plan emits zero
//!     call edges / hotspots / reachable entities / state-flow points / entity
//!     metrics while the full plan populates them,
//!   * the fragility verdict for both (must be identical — parity).
//!
//! It exits non-zero if parity breaks or a "skipped" stage is non-empty under
//! the fast plan, so it doubles as a CI smoke check. Wall time is informational
//! (workload-dependent), not asserted.
//!
//! Run: `CARGO_TARGET_DIR=/tmp/muundo-target cargo bench -p muundo-core \
//!        --bench fragility_plan`
//! Tune the workload (same no-magic-numbers doctrine as `peak_rss`):
//!   MUUNDO_BENCH_FILES  number of source files to synthesize (default 1500)
//!   MUUNDO_BENCH_FNS    functions per file (default 30)
//!   MUUNDO_BENCH_KEEP   keep the temp workspace for inspection

use std::fmt::Write as _;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use muundo_core::{analyze, AnalysisPlan, AnalyzeOptions};

fn env_usize(key: &str, default: usize) -> usize {
    std::env::var(key)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn main() -> ExitCode {
    let n_files = env_usize("MUUNDO_BENCH_FILES", 1500);
    let n_fns = env_usize("MUUNDO_BENCH_FNS", 30);
    let keep = std::env::var_os("MUUNDO_BENCH_KEEP").is_some();

    // Same interlinked-modules workspace as the peak-RSS bench: every function
    // calls a shared helper and the previous module's function, so the FULL plan
    // builds a real call graph / reachability set / hotspot list — the very
    // stages the FAST plan is expected to skip.
    let root: PathBuf =
        std::env::temp_dir().join(format!("muundo-bench-frag-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create bench workspace");

    let mut total_src_bytes = 0usize;
    for f in 0..n_files {
        let mut src = String::with_capacity(n_fns * 96);
        // Module-level state: makes the FULL plan produce §M7 module use-def
        // chains, without which the "fast plan has none" check is vacuous.
        let _ = writeln!(src, "MODULE_STATE_{f} = {f}\n");
        src.push_str("def helper(x):\n    return x + 1\n\n");
        if f > 0 {
            let _ = writeln!(src, "import mod_{} as prev\n", f - 1);
        }
        for i in 0..n_fns {
            let _ = write!(
                src,
                "def fn_{f}_{i}(a, b):\n    y = helper(a + b)\n    return y + {i} + MODULE_STATE_{f}\n\n"
            );
        }
        let path = root.join(format!("mod_{f}.py"));
        total_src_bytes += src.len();
        std::fs::write(&path, &src).expect("write bench file");
    }

    let base = AnalyzeOptions {
        root: root.clone(),
        // Lift the aggregate caps so the bench measures the analysis, not an
        // early budget bail-out (mirrors peak_rss).
        max_total_bytes: u64::MAX,
        max_file_count: usize::MAX,
        ..AnalyzeOptions::default()
    };

    let full_opts = AnalyzeOptions {
        plan: AnalysisPlan::Full,
        ..base.clone()
    };
    let fast_opts = AnalyzeOptions {
        plan: AnalysisPlan::Fragility,
        ..base
    };

    let t_full = Instant::now();
    let full = analyze(&full_opts).expect("full analysis");
    let full_ms = t_full.elapsed();

    let t_fast = Instant::now();
    let fast = analyze(&fast_opts).expect("fragility-plan analysis");
    let fast_ms = t_fast.elapsed();

    let mut out = String::new();
    let _ = writeln!(out, "=== muundo fragility fast-plan benchmark ===");
    let _ = writeln!(
        out,
        "files={n_files} fns/file={n_fns} source={} KiB",
        total_src_bytes / 1024,
    );
    let _ = writeln!(out, "full plan     : {full_ms:?}");
    let _ = writeln!(out, "fragility plan: {fast_ms:?}");
    let _ = writeln!(
        out,
        "full     -> call_edges={} hotspots={} reachable={} state_flow={} entity_metrics={}",
        full.call_edges.len(),
        full.hotspots.len(),
        full.reachable_from_entry.len(),
        full.state_flow_points.len(),
        full.metrics_by_entity.len(),
    );
    let _ = writeln!(
        out,
        "fragility-> call_edges={} hotspots={} reachable={} state_flow={} entity_metrics={}",
        fast.call_edges.len(),
        fast.hotspots.len(),
        fast.reachable_from_entry.len(),
        fast.state_flow_points.len(),
        fast.metrics_by_entity.len(),
    );
    let _ = writeln!(
        out,
        "fragility score: full={:.4} fast={:.4}",
        full.fragility.score, fast.fragility.score,
    );
    print!("{out}");

    if keep {
        eprintln!("kept bench workspace at {}", root.display());
    } else {
        let _ = std::fs::remove_dir_all(&root);
    }

    // Confirm the fast plan actually skipped every stage the fragility score
    // ignores, and that parity holds — fail the bench (CI signal) otherwise.
    let mut ok = true;
    let mut check = |cond: bool, msg: &str| {
        if !cond {
            eprintln!("FAIL: {msg}");
            ok = false;
        }
    };
    check(
        !full.call_edges.is_empty(),
        "full plan produced no call edges (workload too small?)",
    );
    check(
        !full.module_use_def_chains.is_empty(),
        "full plan produced no module chains (the skip assertion would be vacuous)",
    );
    check(
        fast.call_edges.is_empty(),
        "fast plan must skip call-edge resolution",
    );
    check(
        fast.module_use_def_chains.is_empty(),
        "fast plan must skip module-chain extraction",
    );
    check(
        fast.advisory_points.is_empty(),
        "fast plan must skip advisory points",
    );
    check(fast.hotspots.is_empty(), "fast plan must skip hotspots");
    check(
        fast.reachable_from_entry.is_empty(),
        "fast plan must skip reachability",
    );
    // The synthetic corpus is plain Python with no HTTP handlers, so the full
    // plan may legitimately produce zero state-flow points. Assert the skip only
    // when there is something to skip, and SAY SO otherwise — a check that can
    // silently become vacuous is how the leak this bench guards went unnoticed.
    if full.state_flow_points.is_empty() {
        eprintln!(
            "note: full plan produced no state-flow points on this corpus; the \
             state-flow skip is covered by the unit test, not by this bench",
        );
    } else {
        check(
            fast.state_flow_points.is_empty(),
            "fast plan must skip state flow",
        );
    }
    check(
        fast.metrics_by_entity.is_empty(),
        "fast plan must skip entity metrics",
    );
    check(
        full.fragility.score == fast.fragility.score
            && full.fragility.level == fast.fragility.level
            && full.fragility.risk_factors == fast.fragility.risk_factors,
        "fragility verdict must be identical across plans (parity)",
    );

    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
