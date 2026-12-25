//! Scope-attribution scaling benchmark: per-edge extraction cost versus
//! NESTING DEPTH.
//!
//! `find_enclosing_function_qualified` / `find_enclosing_scope` climbed every
//! ancestor of every matched call node and rebuilt the scope-name chain each
//! time — per-node cost that grows LINEARLY with nesting depth, quadratic
//! over a deeply nested file. The walk-maintained `ScopeTracker` replaces the
//! climbs with incremental state, so per-edge cost must stay FLAT as depth
//! grows.
//!
//! The bench analyses files with the SAME number of calls at increasing
//! function-nesting depth and FAILS (CI signal) when per-edge cost grows with
//! depth beyond a generous noise factor.
//!
//! Run: `CARGO_TARGET_DIR=/tmp/muundo-target cargo bench -p muundo-core \
//!        --bench scope_attribution`
//! Tune:
//!   MUUNDO_BENCH_DEPTHS          comma-separated nesting depths (default "8,32,128")
//!   MUUNDO_BENCH_CALLS_PER_LEVEL calls emitted at every nesting level (default 40)

use std::fmt::Write as _;
use std::process::ExitCode;
use std::time::Instant;

use muundo_core::{analyze, AnalyzeOptions};

fn env_usize(key: &str, default: usize) -> usize {
    std::env::var(key)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// One Java file: classes nested `depth` deep, each level declaring a method
/// performing `calls_per_level` calls. TOTAL calls = depth × calls_per_level,
/// so between depths the per-edge workload is identical — only the
/// ancestor-chain length differs, which is exactly the variable under test.
///
/// Java (not Python) deliberately: Python encodes nesting as INDENTATION, so
/// source BYTES grow quadratically with depth and the timing conflates file
/// size with attribution cost. Java nests with braces and tolerates zero
/// indentation — bytes stay linear in depth × calls.
fn nested_src(depth: usize, calls_per_level: usize) -> String {
    let mut src = String::from("class Outer_0 {\nint helper(int x) { return x; }\n");
    for level in 0..depth {
        let _ = writeln!(src, "class Level_{level} {{");
        let _ = writeln!(src, "int method_{level}(int x) {{");
        for c in 0..calls_per_level {
            let _ = writeln!(src, "helper({c});");
        }
        let _ = writeln!(src, "return x;\n}}");
    }
    for _ in 0..depth {
        let _ = writeln!(src, "}}");
    }
    src.push_str("}\n");
    src
}

fn main() -> ExitCode {
    // Force a SINGLE rayon thread: per-file parallelism would otherwise let
    // the many-shallow-files runs spread across cores while the one-deep-file
    // run stays serial, conflating parallelism with depth. Must be set before
    // the first `analyze` initializes the global pool.
    std::env::set_var("RAYON_NUM_THREADS", "1");
    let depths: Vec<usize> = std::env::var("MUUNDO_BENCH_DEPTHS")
        .unwrap_or_else(|_| "8,32,128".to_string())
        .split(',')
        .filter_map(|s| s.trim().parse().ok())
        .collect();
    let calls_per_level = env_usize("MUUNDO_BENCH_CALLS_PER_LEVEL", 40);

    // Keep total call count CONSTANT across depths so per-edge time isolates
    // the depth variable: shallower runs get proportionally more files.
    let max_depth = depths.iter().copied().max().unwrap_or(1);

    let mut out = String::new();
    let _ = writeln!(
        out,
        "=== muundo scope-attribution depth-scaling benchmark ==="
    );
    let mut per_edge_ns: Vec<(usize, f64, usize)> = Vec::new();

    for &depth in &depths {
        let files = (max_depth / depth).max(1);
        let root = std::env::temp_dir().join(format!(
            "muundo-bench-scopedepth-{}-{}",
            std::process::id(),
            depth
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("create bench workspace");
        for f in 0..files {
            std::fs::write(
                root.join(format!("M{f}.java")),
                nested_src(depth, calls_per_level),
            )
            .expect("write bench file");
        }

        let opts = AnalyzeOptions {
            root: root.clone(),
            max_total_bytes: u64::MAX,
            max_file_count: usize::MAX,
            ..AnalyzeOptions::default()
        };
        let _ = analyze(&opts).expect("warm-up analysis");
        let t = Instant::now();
        let report = analyze(&opts).expect("analysis");
        let elapsed = t.elapsed();

        let edges = report.call_edges.len();
        if edges == 0 {
            eprintln!("FAIL: depth={depth} produced no call edges — the bench proves nothing");
            return ExitCode::FAILURE;
        }
        // Sanity: every nesting level must be attributed as a DISTINCT caller
        // (deep qualified names are legitimately truncated + hash-suffixed
        // past 500 bytes, so substring checks on the deepest name would lie —
        // distinctness survives truncation by construction).
        let distinct_callers: std::collections::HashSet<&str> = report
            .call_edges
            .iter()
            .map(|e| e.caller.as_str())
            .collect();
        if distinct_callers.len() < depth {
            eprintln!(
                "FAIL: depth={depth}: only {} distinct callers attributed \
                 (expected at least one per nesting level) — attribution broke, \
                 timing is meaningless",
                distinct_callers.len(),
            );
            return ExitCode::FAILURE;
        }
        if distinct_callers.iter().any(|c| c.ends_with("::<module>")) {
            eprintln!("FAIL: depth={depth}: calls fell back to module-level attribution",);
            return ExitCode::FAILURE;
        }
        let ns = elapsed.as_nanos() as f64 / edges as f64;
        let _ = writeln!(
            out,
            "depth={depth:>4} files={files:>3} call_edges={edges:>6} \
             total={elapsed:>12?} per-edge={ns:>9.0} ns",
        );
        per_edge_ns.push((depth, ns, edges));
        let _ = std::fs::remove_dir_all(&root);
    }
    print!("{out}");

    let (Some(first), Some(last)) = (per_edge_ns.first(), per_edge_ns.last()) else {
        eprintln!("FAIL: no depths measured");
        return ExitCode::FAILURE;
    };
    let growth = last.1 / first.1.max(1.0);
    let depth_growth = last.0 as f64 / first.0 as f64;
    println!(
        "per-edge cost growth {:.2}x while nesting depth grew {:.0}x \
         (ancestor-climb attribution tracks the depth growth)",
        growth, depth_growth,
    );
    // Debug builds (`cargo test --all-targets` compiles benches unoptimized)
    // inflate the residual depth-linear constants (capped qualified-name
    // length, matched-only climbs) — measured 2.8x there vs ~2.0x in release.
    // The wider debug bound still fails the ancestor-climb mutant by an order
    // of magnitude (25x).
    const MAX_GROWTH: f64 = if cfg!(debug_assertions) { 4.0 } else { 2.5 };
    if growth > MAX_GROWTH {
        eprintln!(
            "FAIL: per-edge cost grew {growth:.2}x (> {MAX_GROWTH}) across a \
             {depth_growth:.0}x deeper nesting — per-node time must not grow with depth",
        );
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
