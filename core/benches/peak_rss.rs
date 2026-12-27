//! Peak-RSS benchmark for a full `analyze()` over a synthetic workspace.
//!
//! Unlike a wall-clock benchmark, this measures the analyzer's *retained
//! memory* high-water mark — the metric the memory-reduction work (moving
//! per-file `entities`/`call_edges`/`bridge_nodes`/`module_chains` out of each
//! `ParsedFile` instead of cloning, and borrowing rather than owning the
//! resolver's `file_source`) is meant to lower. Because peak RSS is monotonic
//! per process, compare runs ACROSS separate process invocations (e.g. this
//! commit vs a stash of `HEAD~`), not within one.
//!
//! Run: `CARGO_TARGET_DIR=/tmp/muundo-target cargo bench -p muundo-core \
//!        --bench peak_rss` (add `--release` semantics are implied by `bench`).
//! Tune the workload with env vars (no hard-coded magic sizes — same doctrine
//! as the engine's caps):
//!   MUUNDO_BENCH_FILES        number of source files to synthesize (default 2000)
//!   MUUNDO_BENCH_FNS          functions per file (default 40)
//!   MUUNDO_BENCH_CONCURRENCY  run N analyses of the workspace in parallel
//!                              threads and report their COMBINED peak RSS
//!                              (default 1). Model concurrent max-size /analyze
//!                              requests to size MUUNDO_MAX_SERVER_BYTES.
//!   MUUNDO_BENCH_KEEP         set to keep the temp workspace for inspection
//!   MUUNDO_BENCH_SHORT_LINES  stress shape: same source SIZE split into very
//!                              many very SHORT lines. Doc-coverage indexes a
//!                              file's lines to find docstrings; holding one
//!                              `Vec<&str>` per analyzed file at once costs 16
//!                              bytes per line of the WHOLE tree, which on this
//!                              shape dwarfs the source. Peak RSS must track
//!                              source size, not line count x pointer width.
//!
//! This is a plain `main` (`harness = false`); it prints a one-block report to
//! stdout and is safe to run in CI as a smoke/regression signal. Two scenarios
//! the server's weighted admission is sized against:
//!   one maximum-size analysis:      MUUNDO_BENCH_FILES=1600
//!   concurrent maximum-size inputs: MUUNDO_BENCH_FILES=1600 MUUNDO_BENCH_CONCURRENCY=4
//!
//! # Regression threshold + full-vs-fragility comparison
//!
//! Peak RSS is monotonic per process, so a plan-vs-plan (or size-vs-size)
//! comparison cannot be done in one process — the second run inherits the
//! first's high-water mark. Every measurement therefore happens in its OWN child
//! process (re-exec of this binary with `MUUNDO_BENCH_CHILD=<plan>` and
//! `MUUNDO_BENCH_ROOT=<workspace>`).
//!
//! ## Why the threshold is on the MARGINAL cost
//!
//! Peak RSS carries a fixed term unrelated to retention: allocator arenas,
//! tree-sitter grammar statics, rayon worker stacks, the touched pages of the
//! binary itself. A simple `delta / source_bytes` average therefore inflates as
//! the workload shrinks — the same build measured ~103x at 300 files and ~157x
//! at 100 files purely because that constant dominated, which made a small run
//! trip a ceiling calibrated on a large one. That is a measurement artifact, not
//! a regression, and a threshold that fires on it is worse than useless.
//!
//! So the workload is measured at TWO sizes (`n` and `2n`) and the ceiling is
//! applied to the SLOPE:
//!
//! ```text
//! marginal amplification = (delta_large - delta_small) / (bytes_large - bytes_small)
//! ```
//!
//! Subtracting the two points cancels the constant, so the figure means
//! "retained bytes per ADDITIONAL source byte" — the quantity a retention
//! regression actually moves — and it is stable across workload sizes (measured
//! ~95x at 300 files and ~99x at 100 files, where the averages differed by 53%).
//! The per-size averages are still printed, for context only; nothing fails on
//! them. When the slope cannot be computed (non-Linux, or two sizes that did not
//! separate) the run says so and does NOT enforce, rather than passing silently.
//!
//! The checks:
//!   * FULL-plan MARGINAL amplification stays under `MUUNDO_BENCH_MAX_AMP`
//!     (default 120) — a **failing** threshold: non-zero exit on regression.
//!     Healthy measures ~95-99x; defeating the parse-worker AST drop lifts it to
//!     ~153x, so the ceiling separates the two. That separation is only possible
//!     because the metric is marginal — the old average ranged 103-157x for a
//!     HEALTHY build, overlapping the regressed value, so no ceiling on it could
//!     have distinguished them;
//!   * the FRAGILITY plan retains no MORE than the full plan (it extracts
//!     strictly less), catching a regression that inverts the plan gating.
//!   * the FULL plan through an EMPTY parse cache (a fresh directory, in its own
//!     child, on the larger workload) peaks no more than
//!     `MUUNDO_BENCH_EMPTY_CACHE_MAX_PCT` percent (default 15) above the same
//!     workload with the parse cache off — a **failing** threshold. The first
//!     analysis of a tree keeps the answer of every call for the next one; if
//!     each answer is held whole until the end, that costs memory in proportion
//!     to the number of calls (on a 3 000-file Rust tree, 4.4 GiB against 1.9 GiB
//!     with no cache). Written as they are worked out — encoded at once, strings
//!     and reads kept once, the encoding put in a file beside the store when it
//!     grows — the cost is the distinct strings and reads only. On this
//!     workload (4 000 files, ~80 000 kept answers) the same build measures
//!     +4 to +5% — the cache's own tables — and the build that held the answers
//!     whole measured +41%; 15% separates the two with room for allocator noise
//!     on either side. This compares two peaks of one build, so the fixed
//!     overhead cancels and no second size is needed.
//!
//! Set `MUUNDO_BENCH_NO_THRESHOLD=1` to print without failing (local tuning).
//!
//! `MUUNDO_BENCH_INCLUDE_SHAPES=1` additionally measures peak RSS for C
//! workspaces whose `#include` graph is zero-edge / a sparse chain / a cycle, at
//! two file counts each, and fails when a 2x file count grows the delta more
//! than 3x — the signature of an all-pairs reachability matrix.

use std::alloc::{GlobalAlloc, Layout, System};
use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use muundo_core::{
    include_reachability_expansions, include_reachability_queries,
    retained_perfile_dependency_entries, AnalysisPlan, AnalyzeOptions, BodyFeatures, Entity,
    EntityKind, EntryPointKind, Visibility,
};

/// Cumulative bytes requested through the global allocator. Used to measure the
/// heap a specific block (report serialization) touches, so the entity-serialize
/// benchmark can prove the borrowing `Serialize` path does not clone per entity.
static ALLOCATED_BYTES: AtomicU64 = AtomicU64::new(0);

/// Passthrough allocator over the System allocator that counts requested bytes.
/// The per-call atomic add is negligible; it does not change the RSS numbers the
/// other benchmarks threshold (they have generous headroom).
struct CountingAllocator;

#[allow(
    unsafe_code,
    reason = "A GlobalAlloc implementation is unsafe by definition: the trait's \
              contract is what makes an allocator an allocator. Every method here \
              forwards to `System` unchanged after one atomic add, so the safety \
              obligations are `System`'s and the counter cannot affect them. This is \
              a benchmark binary and ships in nothing."
)]
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATED_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        System.alloc(layout)
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout)
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // Count only the GROWTH so a reused buffer's resizes are accounted like
        // a fresh alloc of the extra bytes.
        if new_size > layout.size() {
            ALLOCATED_BYTES.fetch_add((new_size - layout.size()) as u64, Ordering::Relaxed);
        }
        System.realloc(ptr, layout, new_size)
    }
}

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

/// Read the cumulative allocated-bytes counter.
fn allocated_bytes() -> u64 {
    ALLOCATED_BYTES.load(Ordering::Relaxed)
}

/// Peak resident set size (VmHWM) of THIS process, in kibibytes, read from
/// `/proc/self/status` (Linux, dependency-free). Returns `None` off Linux.
fn peak_rss_kib() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmHWM:") {
            return rest.split_whitespace().next()?.parse().ok();
        }
    }
    None
}

fn env_usize(key: &str, default: usize) -> usize {
    std::env::var(key)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn env_u64(key: &str, default: u64) -> u64 {
    std::env::var(key)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// Synthesize a workspace of interlinked Python modules: each function calls a
/// shared helper AND the previous module's function, so the analyzer builds a
/// non-trivial call graph, dependency set, and entity table — the very
/// collections whose retention this benchmark tracks. Returns (source bytes,
/// line count).
fn synth_workspace(
    root: &PathBuf,
    n_files: usize,
    n_fns: usize,
    short_lines: bool,
) -> (usize, usize) {
    let _ = std::fs::remove_dir_all(root);
    std::fs::create_dir_all(root).expect("create bench workspace");
    let mut total_src_bytes = 0usize;
    let mut total_lines = 0usize;
    for f in 0..n_files {
        if short_lines {
            let mut src = String::with_capacity(n_fns * 64);
            let _ = writeln!(src, "def helper(x):");
            for i in 0..n_fns * 8 {
                let _ = writeln!(src, "    a{i} = {i}");
            }
            let _ = writeln!(src, "    return x");
            total_lines += src.lines().count();
            total_src_bytes += src.len();
            std::fs::write(root.join(format!("mod_{f}.py")), &src).expect("write bench file");
            continue;
        }
        let mut src = String::with_capacity(n_fns * 96);
        src.push_str("def helper(x):\n    return x + 1\n\n");
        if f > 0 {
            let _ = writeln!(src, "import mod_{} as prev\n", f - 1);
        }
        for i in 0..n_fns {
            let _ = write!(
                src,
                "def fn_{f}_{i}(a, b):\n    y = helper(a + b)\n    return y + {i}\n\n"
            );
        }
        total_src_bytes += src.len();
        total_lines += src.lines().count();
        std::fs::write(root.join(format!("mod_{f}.py")), &src).expect("write bench file");
    }
    (total_src_bytes, total_lines)
}

fn plan_for(name: &str) -> AnalysisPlan {
    match name {
        "fragility" => AnalysisPlan::Fragility,
        _ => AnalysisPlan::Full,
    }
}

/// Synthesize an IMPORT-DENSE Python workspace: every file imports many others,
/// so `Dependency` entries dominate the retained collections. This is the shape
/// that makes a DUPLICATE per-file dependency vector (kept alongside the
/// aggregate through the back half) show up — both in peak RSS and, decisively,
/// in the `retained_perfile_dependency_entries` gauge. Returns source bytes.
fn synth_import_dense_workspace(root: &PathBuf, n_files: usize, imports_per_file: usize) -> usize {
    let _ = std::fs::remove_dir_all(root);
    std::fs::create_dir_all(root).expect("create bench workspace");
    let mut total = 0usize;
    for f in 0..n_files {
        let mut src = String::new();
        // Many imports of OTHER modules → many dependency edges per file.
        for k in 0..imports_per_file {
            let target = (f + k + 1) % n_files;
            let _ = writeln!(src, "import mod_{target} as m_{k}");
        }
        // A trivial function so the file has an entity too, but the file's bulk
        // is its import (dependency) set.
        let _ = writeln!(src, "def fn_{f}(x):\n    return x + {f}");
        total += src.len();
        std::fs::write(root.join(format!("mod_{f}.py")), &src).expect("write bench file");
    }
    total
}

/// Shape of the `#include` graph in a synthetic C workspace.
#[derive(Clone, Copy, PartialEq, Eq)]
enum IncludeShape {
    /// No file includes anything — the case a dense all-pairs closure used to
    /// charge `V x V/8` bytes for regardless.
    Zero,
    /// `h0 -> h1 -> … -> h(n-1)`: sparse, but with a long transitive chain.
    Chain,
    /// A ring, so reachability must terminate on cycles.
    Cyclic,
}

/// Synthesize a C workspace of `n` translation units whose include graph has the
/// requested shape.
///
/// CRITICAL for what this measures: every source calls a function it does NOT
/// declare itself, which is declared only in a TRANSITIVELY included header and
/// defined in a separate translation unit. The visibility gate short-circuits
/// when the caller's own TU declares the callee, so the first version of this
/// benchmark (each `t{i}.c` defined the `fn_{i}` it called) never consulted the
/// include graph at all — it reported RSS numbers while measuring nothing about
/// reachability. The child asserts the query counter is non-zero.
///
/// Returns total source bytes.
fn synth_c_workspace(root: &PathBuf, n: usize, shape: IncludeShape) -> usize {
    let _ = std::fs::remove_dir_all(root);
    std::fs::create_dir_all(root).expect("create bench workspace");
    let mut total = 0usize;

    // The callee every source targets: declared ONLY in the deepest header of
    // the chain/ring, defined in its own translation unit.
    let deep = n.saturating_sub(1);
    for i in 0..n {
        let mut hdr = String::new();
        match shape {
            IncludeShape::Zero => {}
            IncludeShape::Chain => {
                if i + 1 < n {
                    let _ = writeln!(hdr, "#include \"h{}.h\"", i + 1);
                }
            }
            IncludeShape::Cyclic => {
                let _ = writeln!(hdr, "#include \"h{}.h\"", (i + 1) % n);
            }
        }
        // Only the deepest header declares the shared target.
        if i == deep {
            let _ = writeln!(hdr, "int deep_target(int x);");
        }
        let _ = writeln!(hdr, "int api_{i}(int x);");
        total += hdr.len();
        std::fs::write(root.join(format!("h{i}.h")), &hdr).expect("write header");

        // The caller includes ONLY its own header and calls `deep_target`,
        // which is reachable — if at all — through the include graph.
        let mut src = String::new();
        let _ = writeln!(src, "#include \"h{i}.h\"");
        let _ = writeln!(src, "int api_{i}(int x) {{ return x + {i}; }}");
        let _ = writeln!(src, "int call_{i}(int x) {{ return deep_target(x); }}");
        total += src.len();
        std::fs::write(root.join(format!("t{i}.c")), &src).expect("write source");
    }

    // The definition of the shared target, in its own TU.
    let def = format!("#include \"h{deep}.h\"\nint deep_target(int x) {{ return x; }}\n");
    total += def.len();
    std::fs::write(root.join("deep_def.c"), &def).expect("write definition");
    total
}

/// Synthesize a chain workspace where each source makes `calls` DISTINCT calls
/// to the same deep target. Every caller in a given file produces the same
/// `reaches(caller_file, deep_file)` query, so `calls` scales the number of
/// REPEATED identical reachability queries per file without changing the graph.
///
/// This is the workload that exposes the "recompute the full reverse closure on
/// every miss" quadratic: paired with a forced over-budget cache
/// (`MUUNDO_REACH_CACHE_ELEMENT_CAP=1`), the pre-fix code re-walks the whole
/// cone once per call, so expansions scale with `calls`; the pair-cache fallback
/// keeps them flat.
fn synth_c_reach_repeat_workspace(root: &PathBuf, n: usize, calls: usize) -> usize {
    let _ = std::fs::remove_dir_all(root);
    std::fs::create_dir_all(root).expect("create bench workspace");
    let mut total = 0usize;
    let deep = n.saturating_sub(1);
    for i in 0..n {
        let mut hdr = String::new();
        if i + 1 < n {
            let _ = writeln!(hdr, "#include \"h{}.h\"", i + 1);
        }
        if i == deep {
            let _ = writeln!(hdr, "int deep_target(int x);");
        }
        total += hdr.len();
        std::fs::write(root.join(format!("h{i}.h")), &hdr).expect("write header");

        let mut src = String::new();
        let _ = writeln!(src, "#include \"h{i}.h\"");
        // `calls` distinct caller functions, each calling deep_target once →
        // `calls` identical (this-file → deep-file) reachability queries.
        for j in 0..calls {
            let _ = writeln!(src, "int call_{i}_{j}(int x) {{ return deep_target(x); }}");
        }
        total += src.len();
        std::fs::write(root.join(format!("t{i}.c")), &src).expect("write source");
    }
    let def = format!("#include \"h{deep}.h\"\nint deep_target(int x) {{ return x; }}\n");
    total += def.len();
    std::fs::write(root.join("deep_def.c"), &def).expect("write definition");
    total
}

/// Peak RSS of analyzing one synthetic C workspace, measured in a CHILD process
/// so the high-water mark reflects only that run.
struct ShapeMeasurement {
    delta_kib: Option<i64>,
    queries: u64,
    expansions: u64,
    wall_ms: u64,
}

fn measure_c_shape(exe: &std::path::Path, shape: &str, n: usize) -> ShapeMeasurement {
    let root: PathBuf = std::env::temp_dir().join(format!(
        "muundo-bench-inc-{}-{shape}-{n}",
        std::process::id()
    ));
    let shape_enum = match shape {
        "zero" => IncludeShape::Zero,
        "chain" => IncludeShape::Chain,
        _ => IncludeShape::Cyclic,
    };
    synth_c_workspace(&root, n, shape_enum);
    let out = std::process::Command::new(exe)
        .env("MUUNDO_BENCH_CHILD", "full")
        .env("MUUNDO_BENCH_ROOT", &root)
        .output()
        .expect("spawn include-shape child");
    let _ = std::fs::remove_dir_all(&root);
    if !out.status.success() {
        eprintln!(
            "include-shape child ({shape}/{n}) failed: {}\n{}",
            out.status,
            String::from_utf8_lossy(&out.stderr),
        );
        std::process::exit(2);
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    ShapeMeasurement {
        delta_kib: parse_child_delta(&stdout),
        queries: parse_child_reach_queries(&stdout).unwrap_or(0),
        expansions: parse_child_metric(&stdout, "REACH_EXPANSIONS").unwrap_or(0),
        wall_ms: parse_child_metric(&stdout, "WALL_MS").unwrap_or(0),
    }
}

/// Include-graph storage regression: peak RSS must grow ~linearly with file
/// count for sparse and zero-edge graphs. A dense all-pairs reachability matrix
/// (one `V`-wide bitset per file) grows QUADRATICALLY, so doubling the file
/// count would more than double the delta — the threshold below catches that.
fn bench_include_shapes(exe: &std::path::Path, enforce: bool) -> bool {
    let mut failed = false;
    for shape in ["zero", "chain", "cyclic"] {
        let small = 400usize;
        let large = 800usize;
        let m_small = measure_c_shape(exe, shape, small);
        let m_large = measure_c_shape(exe, shape, large);
        let (Some(d_small), Some(d_large)) = (m_small.delta_kib, m_large.delta_kib) else {
            println!("include shape {shape}: peak RSS unavailable (non-Linux)");
            continue;
        };
        // Growth for a 2x file count. Linear ⇒ ~2x; quadratic ⇒ ~4x.
        let growth = |small: f64, large: f64| if small > 0.0 { large / small } else { 0.0 };
        let rss_growth = growth(d_small as f64, d_large as f64);
        let work_growth = growth(m_small.expansions as f64, m_large.expansions as f64);
        let wall_growth = growth(m_small.wall_ms as f64, m_large.wall_ms as f64);
        println!(
            "include shape {shape:<7} rss={}/{} MiB (x{rss_growth:.2})  \
             expansions={}/{} (x{work_growth:.2})  wall={}/{} ms (x{wall_growth:.2})  \
             reach-queries={}/{}",
            d_small / 1024,
            d_large / 1024,
            m_small.expansions,
            m_large.expansions,
            m_small.wall_ms,
            m_large.wall_ms,
            m_small.queries,
            m_large.queries,
        );
        // The measurement is only meaningful if the include gate was actually
        // consulted. A zero here means the synthesized sources resolved their
        // callees without the graph — the exact blind spot the first version of
        // this benchmark had.
        if m_small.queries == 0 || m_large.queries == 0 {
            eprintln!(
                "REGRESSION: {shape} include shape recorded {}/{} reachability queries — the \
                 benchmark is not exercising the include gate, so its numbers say nothing about \
                 reachability.",
                m_small.queries, m_large.queries,
            );
            if enforce {
                failed = true;
            }
        }
        if enforce && d_small > 0 && rss_growth > 3.0 {
            eprintln!(
                "REGRESSION: {shape} include graph RSS grew {rss_growth:.2}x for a 2x file \
                 count — reachability STORAGE is not near-linear.",
            );
            failed = true;
        }
        // WORK, not just storage: a bounded cache can still re-walk the graph
        // once per source, which is quadratic in time and invisible to an
        // RSS-only check. `zero` does no traversal at all (both counts are 0),
        // so it is exempt.
        if enforce && m_small.expansions > 0 && work_growth > 3.0 {
            eprintln!(
                "REGRESSION: {shape} include graph did {work_growth:.2}x the adjacency \
                 expansions for a 2x file count — reachability WORK is not near-linear \
                 (a per-source traversal would be ~4x).",
            );
            failed = true;
        }
    }
    failed
}

/// Measure include-reachability EXPANSIONS for a repeat workload run under a
/// FORCED over-budget reach cache (`MUUNDO_REACH_CACHE_ELEMENT_CAP=1`), so
/// every target takes the bounded fallback path. `calls` scales the number of
/// repeated identical queries per file.
fn measure_reach_overflow(exe: &std::path::Path, n: usize, calls: usize) -> (u64, u64) {
    let root: PathBuf = std::env::temp_dir().join(format!(
        "muundo-bench-reachov-{}-{n}-{calls}",
        std::process::id()
    ));
    synth_c_reach_repeat_workspace(&root, n, calls);
    let out = std::process::Command::new(exe)
        .env("MUUNDO_BENCH_CHILD", "full")
        .env("MUUNDO_BENCH_ROOT", &root)
        // Force the over-budget fallback on this modest graph.
        .env("MUUNDO_REACH_CACHE_ELEMENT_CAP", "1")
        .output()
        .expect("spawn reach-overflow child");
    let _ = std::fs::remove_dir_all(&root);
    if !out.status.success() {
        eprintln!(
            "reach-overflow child (n={n} calls={calls}) failed: {}\n{}",
            out.status,
            String::from_utf8_lossy(&out.stderr),
        );
        std::process::exit(2);
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    (
        parse_child_metric(&stdout, "REACH_EXPANSIONS").unwrap_or(0),
        parse_child_reach_queries(&stdout).unwrap_or(0),
    )
}

/// Reach-cache OVERFLOW regression: with the target-source cache forced
/// over-budget, REPEATED queries to an uncached target must not re-expand the
/// graph. Hold the graph fixed and scale only the number of repeated calls per
/// file: expansions must stay ~flat (the pair-cache/early-exit fallback), NOT
/// scale with the repeat count (the old recompute-on-every-miss quadratic).
fn bench_reach_cache_overflow(exe: &std::path::Path, enforce: bool) -> bool {
    let n = 200usize;
    let (exp_few, q_few) = measure_reach_overflow(exe, n, 1);
    let (exp_many, q_many) = measure_reach_overflow(exe, n, 8);
    // Queries scale ~8x (8x the call sites); expansions must NOT.
    let exp_growth = if exp_few > 0 {
        exp_many as f64 / exp_few as f64
    } else {
        0.0
    };
    let q_growth = if q_few > 0 {
        q_many as f64 / q_few as f64
    } else {
        0.0
    };
    println!(
        "reach-cache overflow (n={n}, cap=1): queries={q_few}/{q_many} (x{q_growth:.2})  \
         expansions={exp_few}/{exp_many} (x{exp_growth:.2})",
    );
    let mut failed = false;
    // Sanity: the workload actually exercised the gate and actually multiplied
    // the repeated queries — otherwise the expansion assertion is vacuous.
    if q_few == 0 || q_growth < 3.0 {
        eprintln!(
            "REGRESSION: reach-overflow workload did not multiply repeated queries \
             (queries {q_few}->{q_many}); the expansion threshold would be vacuous.",
        );
        if enforce {
            failed = true;
        }
    }
    // The core assertion: 8x the repeated queries must cost far less than 8x the
    // expansions. A recompute-on-every-miss path scales ~linearly with queries
    // (≈8x); the bounded fallback keeps it near-flat. 2x is a generous ceiling
    // that still separates "flat" from "linear in repeats".
    if enforce && exp_few > 0 && exp_growth > 2.0 {
        eprintln!(
            "REGRESSION: over-budget reach cache did {exp_growth:.2}x the adjacency \
             expansions for 8x the REPEATED queries — repeated queries to an uncached \
             target are re-expanding the graph (recompute-on-every-miss).",
        );
        failed = true;
    }
    failed
}

/// Per-file dependency DUPLICATION regression: on an import-dense workspace the
/// aggregate `all_dependencies` is the sole copy that must survive into the
/// report; each `ParsedFile.dependencies` is freed after `stitch_bridges`. This
/// asserts the deterministic `retained_perfile_dependency_entries` gauge is ~0
/// while the total dependency count is large — i.e. the per-file vectors are NOT
/// being carried in duplicate through the memory-heavy back half.
fn bench_import_dense_dependencies(exe: &std::path::Path, enforce: bool) -> bool {
    let n = 800usize;
    let imports = 24usize;
    let root: PathBuf =
        std::env::temp_dir().join(format!("muundo-bench-impdense-{}", std::process::id()));
    synth_import_dense_workspace(&root, n, imports);
    let out = std::process::Command::new(exe)
        .env("MUUNDO_BENCH_CHILD", "full")
        .env("MUUNDO_BENCH_ROOT", &root)
        .output()
        .expect("spawn import-dense child");
    let _ = std::fs::remove_dir_all(&root);
    if !out.status.success() {
        eprintln!(
            "import-dense child failed: {}\n{}",
            out.status,
            String::from_utf8_lossy(&out.stderr),
        );
        std::process::exit(2);
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let total_deps = parse_child_metric(&stdout, "DEPS").unwrap_or(0);
    let retained = parse_child_metric(&stdout, "RETAINED_PERFILE_DEPS").unwrap_or(0);
    println!(
        "import-dense deps (n={n}, imports/file={imports}): total_deps={total_deps} \
         retained_perfile={retained}",
    );
    let mut failed = false;
    // Sanity: the workload must genuinely produce a large dependency set, else
    // the retained==0 assertion is vacuous.
    if total_deps < (n as u64) {
        eprintln!(
            "REGRESSION: import-dense workload produced only {total_deps} dependencies for \
             {n} files — the duplication threshold would be vacuous.",
        );
        if enforce {
            failed = true;
        }
    }
    // The core assertion: NO per-file dependency vector may still be retained at
    // report-assembly time. Reintroducing the duplicate makes `retained` jump to
    // ~`total_deps`; freeing them (the fix) keeps it at 0.
    if enforce && retained != 0 {
        eprintln!(
            "REGRESSION: {retained} per-file dependency entries were still retained at \
             report assembly (of {total_deps} total) — the duplicate per-file dependency \
             storage was reintroduced; free each ParsedFile.dependencies after stitch_bridges.",
        );
        failed = true;
    }
    failed
}

/// A streaming write sink that only counts bytes (an equivalent of the server
/// spool writer for allocation purposes) — it never buffers, so any heap
/// allocation observed while serializing into it comes from the SERIALIZER, not
/// the sink.
struct ByteSink {
    bytes: usize,
}
impl std::io::Write for ByteSink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.bytes += buf.len();
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Build `n` entities with POPULATED metadata and body features, so a per-entity
/// clone genuinely allocates (several strings, a map, a body-features struct).
fn build_populated_entities(n: usize) -> Vec<Entity> {
    (0..n)
        .map(|i| {
            let mut metadata = std::collections::BTreeMap::new();
            metadata.insert("linkage".to_string(), serde_json::json!("internal"));
            metadata.insert(
                "visibility_section".to_string(),
                serde_json::json!("public"),
            );
            metadata.insert(
                "annotation".to_string(),
                serde_json::json!(format!("attr_{i}")),
            );
            let mut body = BodyFeatures::default();
            body.loop_count = 3;
            body.numeric_comparisons = 2;
            body.is_async = i % 2 == 0;
            let mut entity = Entity::new(
                format!("function_number_{i}"),
                format!("src/module_{}.rs::Namespace::function_number_{i}", i % 32),
                EntityKind::Method,
                format!("src/module_{}.rs", i % 32),
                (i % 500) as u32 + 1,
            );
            entity.end_line = Some((i % 500) as u32 + 20);
            entity.source_snippet = Some(format!(
                "fn function_number_{i}(a: i32, b: i32) -> i32 {{ a + b }}"
            ));
            entity.visibility = Visibility::Public;
            entity.documented = Some(i % 3 != 0);
            entity.metadata = metadata.into();
            entity.body_features = Some(body);
            entity.entry_point = Some(EntryPointKind::HttpRoute);
            // Three parameters, so the `returns_args` indices below name
            // something: this bench measures the memory a realistic report
            // holds, and an entity with indices into an empty list is not
            // one the analyzer would ever produce.
            entity.parameters = vec!["a".to_string(), "b".to_string(), "c".to_string()];
            entity.returns_args = vec![0, 2];
            entity
        })
        .collect()
}

/// Serialization ALLOCATION regression: `Entity` serializes by BORROWING
/// `&self` (the derived `Serialize`), so writing a report must not clone every
/// entity's strings/collections. Contrast the allocations of a full clone of the
/// entity vector against the allocations of SERIALIZING it through a streaming
/// sink: serialization must allocate a small fraction of a clone. (A
/// clone-per-entity serialization path would allocate ~a full clone.)
fn bench_entity_serialization_allocs(enforce: bool) -> bool {
    let n = 5000usize;
    let entities = build_populated_entities(n);

    // Reference cost: one full clone of the vector allocates every entity's
    // owned data — the per-entity cost the old serialize path paid.
    let base = allocated_bytes();
    let cloned = entities.clone();
    let clone_allocs = allocated_bytes().saturating_sub(base);
    std::hint::black_box(&cloned);
    drop(cloned);

    // The measured path: serialize through a non-buffering streaming sink.
    let mut sink = ByteSink { bytes: 0 };
    let base = allocated_bytes();
    serde_json::to_writer(&mut sink, &entities).expect("serialize entities");
    let serialize_allocs = allocated_bytes().saturating_sub(base);

    println!(
        "entity serialize allocs (n={n}): clone={clone_allocs} B  serialize={serialize_allocs} B  \
         written={} B  ratio={:.3}",
        sink.bytes,
        serialize_allocs as f64 / clone_allocs.max(1) as f64,
    );
    let mut failed = false;
    // Sanity: cloning must allocate meaningfully, else the ratio is vacuous.
    if clone_allocs < n as u64 {
        eprintln!(
            "REGRESSION: cloning {n} populated entities allocated only {clone_allocs} B — the \
             serialization-allocation contrast would be vacuous.",
        );
        if enforce {
            failed = true;
        }
    }
    // The core assertion: serializing must allocate FAR less than a full clone.
    // Borrowing ⇒ ~a small constant; cloning-per-entity ⇒ ~a full clone. 1/4 is a
    // generous ceiling that still separates the two by a wide margin.
    if enforce && clone_allocs > 0 && serialize_allocs.saturating_mul(4) > clone_allocs {
        eprintln!(
            "REGRESSION: serializing {n} entities allocated {serialize_allocs} B, comparable to a \
             full clone ({clone_allocs} B) — Entity serialization is cloning per entity instead of \
             borrowing.",
        );
        failed = true;
    }
    failed
}

/// CHILD process: analyze the pre-synthesized workspace at `MUUNDO_BENCH_ROOT`
/// with one plan and print this process's peak-RSS delta (KiB) plus the
/// include-reachability query count, on a single machine-readable line.
/// Isolated so its VmHWM reflects ONLY this plan.
fn run_child(plan_name: &str) {
    let root = PathBuf::from(std::env::var("MUUNDO_BENCH_ROOT").expect("MUUNDO_BENCH_ROOT"));
    let concurrency = env_usize("MUUNDO_BENCH_CONCURRENCY", 1).max(1);
    let options = AnalyzeOptions {
        root,
        plan: plan_for(plan_name),
        max_total_bytes: u64::MAX,
        max_file_count: usize::MAX,
        ..AnalyzeOptions::default()
    };
    // The empty-cache scenario: the answers every call gets are kept for the
    // next analysis as they are worked out, in a cache directory nothing was
    // ever written to.
    let cache = (plan_name == EMPTY_CACHE_CHILD).then(|| {
        let dir = std::env::var("MUUNDO_BENCH_CACHE_DIR").expect("MUUNDO_BENCH_CACHE_DIR");
        muundo_core::ParseCache::open(dir).expect("open the empty parse cache")
    });
    let before = peak_rss_kib();
    let t_child = Instant::now();
    let (entities, call_edges, deps) = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..concurrency)
            .map(|_| {
                let opts = options.clone();
                let cache = cache.as_ref();
                scope.spawn(move || {
                    muundo_core::analyze_with_parse_cache(
                        &opts,
                        &muundo_core::CancellationToken::new(),
                        cache,
                    )
                    .expect("analyze bench workspace")
                })
            })
            .collect();
        let reports: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        let r = &reports[0];
        (r.entities.len(), r.call_edges.len(), r.dependencies.len())
    });
    let wall = t_child.elapsed();
    let after = peak_rss_kib();
    let delta_kib = match (before, after) {
        (Some(b), Some(a)) => (a.saturating_sub(b)) as i64,
        _ => -1, // non-Linux: unavailable
    };
    println!(
        "PEAK_DELTA_KIB={delta_kib} ENTITIES={entities} CALL_EDGES={call_edges} DEPS={deps} \
         REACH_QUERIES={} REACH_EXPANSIONS={} RETAINED_PERFILE_DEPS={} WALL_MS={}",
        include_reachability_queries(),
        include_reachability_expansions(),
        retained_perfile_dependency_entries(),
        wall.as_millis(),
    );
}

/// Parse a `KEY=<n>` token out of a child's stdout.
fn parse_child_metric(stdout: &str, key: &str) -> Option<u64> {
    let prefix = format!("{key}=");
    stdout
        .split_whitespace()
        .find_map(|tok| tok.strip_prefix(&prefix).and_then(|n| n.parse().ok()))
}

/// Parse `REACH_QUERIES=<n>` out of a child's stdout.
fn parse_child_reach_queries(stdout: &str) -> Option<u64> {
    parse_child_metric(stdout, "REACH_QUERIES")
}

/// Parse `PEAK_DELTA_KIB=<n>` out of a child's stdout.
fn parse_child_delta(stdout: &str) -> Option<i64> {
    stdout.lines().find_map(|l| {
        l.strip_prefix("PEAK_DELTA_KIB=")
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|n| n.parse().ok())
    })
}

/// The child that analyses through a parse cache nothing was ever written to.
const EMPTY_CACHE_CHILD: &str = "full-empty-cache";

fn spawn_plan_child(exe: &std::path::Path, plan: &str, root: &PathBuf) -> Option<i64> {
    spawn_child(exe, plan, root, None)
}

/// The FULL plan through an EMPTY parse cache: a fresh directory, removed once
/// the child is done.
fn spawn_empty_cache_child(exe: &std::path::Path, root: &PathBuf) -> Option<i64> {
    let dir = std::env::temp_dir().join(format!("muundo-bench-cache-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let delta = spawn_child(exe, EMPTY_CACHE_CHILD, root, Some(&dir));
    let _ = std::fs::remove_dir_all(&dir);
    delta
}

fn spawn_child(
    exe: &std::path::Path,
    plan: &str,
    root: &PathBuf,
    cache_dir: Option<&std::path::Path>,
) -> Option<i64> {
    let mut command = std::process::Command::new(exe);
    command
        .env("MUUNDO_BENCH_CHILD", plan)
        .env("MUUNDO_BENCH_ROOT", root);
    if let Some(dir) = cache_dir {
        command.env("MUUNDO_BENCH_CACHE_DIR", dir);
    }
    let out = command.output().expect("spawn bench child");
    let stdout = String::from_utf8_lossy(&out.stdout);
    if !out.status.success() {
        eprintln!(
            "bench child ({plan}) failed: {}\n{}",
            out.status,
            String::from_utf8_lossy(&out.stderr),
        );
        std::process::exit(2);
    }
    parse_child_delta(&stdout)
}

/// The DETERMINISTIC regression checks: process-wide counter / allocation
/// gauges that do NOT depend on `/proc` RSS calibration. Cheap and stable enough
/// to gate every relevant PR (see the `MUUNDO_BENCH_DETERMINISTIC_ONLY` mode).
/// Returns `true` if any check failed under `enforce`.
/// Source AND configuration must fit inside the ONE budget a request declares.
///
/// THE SHAPE IS WHAT MAKES THIS A TEST. Two earlier versions of this benchmark
/// passed the separate-budget arrangement they claimed to distinguish, because
/// the configs alone were already past the allowance — so BOTH arrangements
/// refused them and the assertion said nothing.
///
/// Here the source bytes fit on their own, the configuration bytes fit on their
/// own, and their SUM does not:
///
///   source ≈ 600 KiB   configs ≈ 600 KiB   allowance = 1 MiB
///
/// Under a separate configuration budget of the same size, the configs fit
/// their own allowance and NOTHING is refused. Under one shared budget the sum
/// runs out partway and something is. That is the only difference between the
/// two arrangements, and it is the whole assertion.
///
/// THE SIGNAL IS A COUNTER, not a shape in the report.
/// `configs_refused_for_budget()` counts one thing — a config the shared
/// allowance turned away — so it cannot be satisfied by an unrelated skip. The
/// report's own `dependencies` were the previous signal and they are not usable
/// for this: an unresolved import is missing from them for many reasons, and
/// "the target is absent" is true of a typo as much as of a truncated chain.
///
/// THE CONTROL IS THE MUTATION. The same tree is analysed a second time with an
/// allowance large enough for source AND configs together — which is exactly
/// what a separate configuration budget gives you — and the counter must stay
/// at zero. A benchmark whose signal fires either way is not a benchmark, and
/// running the control is how this one knows it is not that.
fn bench_config_heavy_budget(enforce: bool) -> bool {
    use muundo_core::{analyze, configs_refused_for_budget, AnalyzeOptions};

    let root: PathBuf =
        std::env::temp_dir().join(format!("muundo-bench-cfgheavy-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("src")).expect("bench root");

    // ~600 KiB of real source: a material portion of the allowance, not a
    // rounding error beside it.
    //
    // Every module IMPORTS, and that is not decoration: tsconfig is read by
    // import RESOLUTION, so a tree of self-contained functions never opens a
    // config at all. A first version of this fixture had none, and the counter
    // read zero for that reason rather than for the reason under test — which
    // is the same shape of mistake as the two benchmarks before it.
    let mut source_bytes = 0u64;
    for i in 0..120 {
        let mut body = String::from("import { helper } from '@app/helper';\n");
        for f in 0..40 {
            body.push_str(&format!(
                "export function f{i}_{f}(a: number): number {{\n    \
                 // {}\n    return helper(a) + {f};\n}}\n",
                "padding padding padding padding padding padding",
            ));
        }
        source_bytes += body.len() as u64;
        std::fs::write(root.join(format!("src/m{i}.ts")), body).expect("source");
    }
    let helper = "export function helper(a: number): number {\n    return a;\n}\n";
    source_bytes += helper.len() as u64;
    std::fs::write(root.join("src/helper.ts"), helper).expect("helper");

    // ~600 KiB of configuration, as a chain of `extends`. Each link is ~75 KiB
    // — far inside the per-config cap — and the chain as a whole fits the
    // allowance on its own.
    let chunk = " ".repeat(75 * 1024);
    let links = 8usize;
    let mut config_bytes = 0u64;
    for i in 0..links {
        let extends = if i + 1 < links {
            format!(",\"extends\":\"./tsconfig{}.json\"", i + 1)
        } else {
            String::new()
        };
        // The alias every module imports through lives in the FIRST link, so
        // resolution opens the chain; the rest of the chain is what the budget
        // then has to pay for.
        let paths = if i == 0 {
            r#","paths":{"@app/*":["src/*"]}"#
        } else {
            ""
        };
        let body = format!(
            "{{\"compilerOptions\":{{\"baseUrl\":\".\"{paths}}}{extends},\"_\":\"{chunk}\"}}"
        );
        config_bytes += body.len() as u64;
        let name = if i == 0 {
            "tsconfig.json".to_string()
        } else {
            format!("tsconfig{i}.json")
        };
        std::fs::write(root.join(name), body).expect("config");
    }

    // Each side fits; the sum does not. If this stops holding the benchmark
    // stops discriminating, so it is checked rather than assumed.
    let allowance = 1024 * 1024u64;
    let shape_is_right = source_bytes < allowance
        && config_bytes < allowance
        && source_bytes + config_bytes > allowance;

    let run = |max_total_bytes: u64| -> (Result<muundo_core::AnalysisReport, _>, u64) {
        let before = configs_refused_for_budget();
        let report = analyze(&AnalyzeOptions {
            root: root.clone(),
            max_total_bytes,
            ..AnalyzeOptions::default()
        });
        (report, configs_refused_for_budget() - before)
    };

    // THE CASE: one shared allowance.
    let (shared, refused_shared) = run(allowance);
    // THE CONTROL: room for both, which is what a separate config budget is.
    let (separate, refused_separate) = run((source_bytes + config_bytes) * 2);
    let _ = std::fs::remove_dir_all(&root);

    let entities = shared.as_ref().map(|r| r.entities.len()).unwrap_or(0);
    println!(
        "config-heavy budget: allowance={allowance} source={source_bytes} configs={config_bytes} \
         entities={entities} refused_shared={refused_shared} refused_separate={refused_separate}",
    );

    let mut failed = false;
    let mut fail = |why: &str| {
        eprintln!("REGRESSION: {why}");
        if enforce {
            failed = true;
        }
    };

    if !shape_is_right {
        fail(
            "the fixture no longer discriminates: source and configs must EACH fit the \
             allowance while their sum does not. With configs alone over the allowance both \
             arrangements refuse them and this benchmark asserts nothing — which is how two \
             earlier versions of it passed the implementation they were written to catch.",
        );
    }
    match &shared {
        Ok(r) if r.entities.is_empty() => fail(
            "a config that does not fit must be SKIPPED, leaving the sources analysed — an \
             empty report means the budget failed the analysis.",
        ),
        Err(e) => fail(&format!(
            "a config-heavy tree must not fail the analysis; configs that do not fit are \
             skipped. Got: {e}"
        )),
        Ok(_) => {}
    }
    if refused_shared == 0 {
        fail(
            "no config was refused for want of shared budget. Source and configuration spend \
             from ONE allowance, so a tree whose two halves each fit but whose sum does not \
             MUST run out partway. A zero here is the separate-budget arrangement.",
        );
    }
    if refused_separate != 0 {
        fail(
            "the CONTROL refused a config. With room for source and configuration together \
             nothing may be turned away — if it is, the counter is measuring something other \
             than the shared allowance and the signal above proves nothing.",
        );
    }
    if separate.is_err() {
        fail("the control run must succeed");
    }
    failed
}

fn run_deterministic_checks(exe: &std::path::Path, enforce: bool) -> bool {
    // Over-budget reach cache: repeated queries to an uncached target must not
    // re-expand the graph (the clock-cached/early-exit fallback).
    println!("--- reach-cache overflow (expansions vs repeated queries) ---");
    let overflow_failed = bench_reach_cache_overflow(exe, enforce);
    // Per-file dependency duplication: the per-file vectors must be freed after
    // stitch_bridges, leaving the aggregate as the sole copy.
    println!("--- import-dense per-file dependency duplication ---");
    let dep_dup_failed = bench_import_dense_dependencies(exe, enforce);
    // Entity serialization must borrow, not clone per entity.
    println!("--- entity serialization allocations (borrow vs clone) ---");
    let serialize_failed = bench_entity_serialization_allocs(enforce);
    // Source + configuration inside ONE declared budget.
    println!("--- config-heavy workload against a source-sized budget ---");
    let config_failed = bench_config_heavy_budget(enforce);
    overflow_failed || dep_dup_failed || serialize_failed || config_failed
}

fn main() {
    // CHILD dispatch: one plan, isolated process, prints its peak delta.
    if let Ok(plan) = std::env::var("MUUNDO_BENCH_CHILD") {
        run_child(&plan);
        return;
    }

    let enforce = std::env::var_os("MUUNDO_BENCH_NO_THRESHOLD").is_none();
    let exe = std::env::current_exe().expect("current_exe for re-exec");

    // DETERMINISTIC-ONLY mode (for CI on relevant PRs): run ONLY the
    // counter/allocation checks with thresholds enabled, skipping the expensive
    // `/proc` RSS calibration (child analyses of large synthetic workspaces) and
    // the include-graph storage RSS bench. Those larger, noisier RSS workloads
    // stay for a scheduled job. This keeps the perf regressions GUARDED on every
    // PR without the per-PR cost of the RSS calibration.
    if std::env::var_os("MUUNDO_BENCH_DETERMINISTIC_ONLY").is_some() {
        println!("=== muundo perf checks (deterministic counters/allocations only) ===");
        let failed = run_deterministic_checks(&exe, enforce);
        if !enforce {
            eprintln!("thresholds disabled (MUUNDO_BENCH_NO_THRESHOLD)");
        } else if failed {
            std::process::exit(1);
        }
        return;
    }

    let n_files = env_usize("MUUNDO_BENCH_FILES", 2000);
    let n_fns = env_usize("MUUNDO_BENCH_FNS", 40);
    let keep = std::env::var_os("MUUNDO_BENCH_KEEP").is_some();
    let short_lines = std::env::var_os("MUUNDO_BENCH_SHORT_LINES").is_some();
    // Regression ceiling on retained-bytes-per-source-byte for the FULL plan.
    // After the parse-worker AST drop this dense synthetic shape measures ~103×
    // (was ~157× when every file's tree was retained through resolution). 160 is
    // a GROSS-regression guard — it fails if the worker drop is defeated and
    // retention climbs back to the old level — while absorbing RSS measurement
    // noise. Override per shape (short-lines / TS-heavy amplify differently).
    let max_amp = env_u64("MUUNDO_BENCH_MAX_AMP", 120);

    // Measure the SAME shape at two sizes. The threshold is applied to the
    // MARGINAL cost — (delta_large - delta_small) / (bytes_large - bytes_small)
    // — not to the average delta/bytes.
    //
    // Peak RSS carries a fixed term that has nothing to do with retention
    // (allocator arenas, tree-sitter grammar statics, rayon worker stacks, the
    // touched pages of the binary itself). The average ratio therefore INFLATES
    // as the workload shrinks: the same build measured ~102x at 300 files and
    // ~165x at 100 files purely because the constant dominated. Subtracting two
    // points cancels that constant, so the marginal figure means "retained bytes
    // per ADDITIONAL source byte" at any workload size — which is exactly the
    // quantity a retention regression moves.
    let root_small: PathBuf =
        std::env::temp_dir().join(format!("muundo-bench-rss-{}-a", std::process::id()));
    let root_large: PathBuf =
        std::env::temp_dir().join(format!("muundo-bench-rss-{}-b", std::process::id()));
    let (bytes_small, total_lines) = synth_workspace(&root_small, n_files, n_fns, short_lines);
    let (bytes_large, _) = synth_workspace(&root_large, n_files * 2, n_fns, short_lines);

    let t0 = Instant::now();
    let full_small = spawn_plan_child(&exe, "full", &root_small);
    let full_large = spawn_plan_child(&exe, "full", &root_large);
    let frag_small = spawn_plan_child(&exe, "fragility", &root_small);
    let empty_cache_large = spawn_empty_cache_child(&exe, &root_large);
    let elapsed = t0.elapsed();

    let mut out = String::new();
    let _ = writeln!(out, "=== muundo peak-RSS benchmark (marginal cost) ===");
    let _ = writeln!(
        out,
        "small: files={n_files} source={} KiB lines={total_lines} | large: files={} source={} KiB \
         | fns/file={n_fns} short_lines={short_lines}",
        bytes_small / 1024,
        n_files * 2,
        bytes_large / 1024,
    );
    let _ = writeln!(out, "four isolated child analyses wall time: {elapsed:?}");

    let avg = |delta_kib: Option<i64>, bytes: usize| -> Option<f64> {
        match delta_kib {
            Some(d) if d >= 0 && bytes > 0 => Some((d as f64 * 1024.0) / bytes as f64),
            _ => None,
        }
    };
    // Marginal (slope) amplification: the fixed overhead cancels.
    let marginal_amp = match (full_small, full_large) {
        (Some(a), Some(b)) if a >= 0 && b > a && bytes_large > bytes_small => {
            Some(((b - a) as f64 * 1024.0) / (bytes_large - bytes_small) as f64)
        }
        _ => None,
    };
    match (full_small, full_large) {
        (Some(a), Some(b)) => {
            let _ = writeln!(
                out,
                "FULL      small={} MiB (avg {:.1}x)  large={} MiB (avg {:.1}x)",
                a / 1024,
                avg(full_small, bytes_small).unwrap_or(0.0),
                b / 1024,
                avg(full_large, bytes_large).unwrap_or(0.0),
            );
        }
        _ => {
            let _ = writeln!(out, "FULL      peak RSS: unavailable (non-Linux)");
        }
    }
    match marginal_amp {
        Some(m) => {
            let _ = writeln!(
                out,
                "FULL      MARGINAL amplification={m:.1}x  <- the thresholded metric \
                 (fixed overhead cancelled)",
            );
        }
        None => {
            let _ = writeln!(
                out,
                "FULL      MARGINAL amplification: not computable (needs two usable \
                 measurements with large > small)",
            );
        }
    }
    match (frag_small, avg(frag_small, bytes_small)) {
        (Some(d), Some(a)) => {
            let _ = writeln!(out, "FRAGILITY small={} MiB (avg {a:.1}x)", d / 1024);
        }
        _ => {
            let _ = writeln!(out, "FRAGILITY peak RSS: unavailable (non-Linux)");
        }
    }
    match (full_large, empty_cache_large) {
        (Some(none), Some(empty)) if none >= 0 && empty >= 0 => {
            let _ = writeln!(
                out,
                "EMPTY CACHE large={} MiB vs no cache {} MiB: {:+} MiB ({:+.1}%)  <- the \
                 thresholded comparison",
                empty / 1024,
                none / 1024,
                (empty - none) / 1024,
                (empty as f64 / none.max(1) as f64 - 1.0) * 100.0,
            );
        }
        _ => {
            let _ = writeln!(out, "EMPTY CACHE peak RSS: unavailable (non-Linux)");
        }
    }
    print!("{out}");

    if keep {
        eprintln!(
            "kept bench workspaces at {} and {}",
            root_small.display(),
            root_large.display(),
        );
    } else {
        let _ = std::fs::remove_dir_all(&root_small);
        let _ = std::fs::remove_dir_all(&root_large);
    }

    // ---- Include-graph storage: zero-edge / sparse-chain / cyclic shapes ----
    // Skipped by default (each shape spawns two child analyses); opt in with
    // MUUNDO_BENCH_INCLUDE_SHAPES=1.
    // Runs BY DEFAULT: this is the check that proves include-reachability
    // storage stays near-linear, and it is worthless if nobody runs it. Opt out
    // with MUUNDO_BENCH_NO_INCLUDE_SHAPES=1 when iterating on the plan
    // comparison alone.
    let include_failed = if std::env::var_os("MUUNDO_BENCH_NO_INCLUDE_SHAPES").is_none() {
        println!("--- include-graph storage (peak RSS vs file count) ---");
        let shapes_failed = bench_include_shapes(&exe, enforce);
        // The deterministic counter/allocation checks (also run standalone in
        // CI via MUUNDO_BENCH_DETERMINISTIC_ONLY).
        let det_failed = run_deterministic_checks(&exe, enforce);
        shapes_failed || det_failed
    } else {
        false
    };

    // ---- Regression thresholds (skipped when peak RSS is unavailable) ----
    if !enforce {
        eprintln!("thresholds disabled (MUUNDO_BENCH_NO_THRESHOLD)");
        return;
    }
    let mut failed = include_failed;
    match marginal_amp {
        Some(m) if m > max_amp as f64 => {
            eprintln!(
                "REGRESSION: full-plan MARGINAL amplification {m:.1}x exceeds ceiling {max_amp}x \
                 (retained bytes per ADDITIONAL source byte). Trees/source retained longer than \
                 expected.",
            );
            failed = true;
        }
        Some(_) => {}
        // Not computable (non-Linux, or the two points were not separable):
        // say so rather than pass silently OR fail on a measurement artifact.
        None => eprintln!(
            "note: marginal amplification not computable — threshold not enforced. Raise \
             MUUNDO_BENCH_FILES so the two workload sizes differ measurably.",
        ),
    }
    // The fragility plan extracts strictly less than full, so it must never
    // retain MORE. A small tolerance absorbs allocator/measurement noise.
    if let (Some(f), Some(u)) = (frag_small, full_small) {
        if f >= 0 && u >= 0 && f as f64 > u as f64 * 1.10 + 4096.0 {
            eprintln!(
                "REGRESSION: fragility peak delta ({} MiB) exceeds full ({} MiB); \
                 the fragility plan must retain no more than full.",
                f / 1024,
                u / 1024,
            );
            failed = true;
        }
    }
    // Filling an EMPTY call-answer cache must not cost much more than not
    // keeping answers at all: each answer is encoded as it is worked out, not
    // held whole until the end.
    let max_empty_cache_pct = env_u64("MUUNDO_BENCH_EMPTY_CACHE_MAX_PCT", 15);
    if let (Some(none), Some(empty)) = (full_large, empty_cache_large) {
        let allowed = none as f64 * (1.0 + max_empty_cache_pct as f64 / 100.0);
        if none > 0 && empty >= 0 && empty as f64 > allowed {
            eprintln!(
                "REGRESSION: the full plan through an EMPTY parse cache peaked {} MiB above the \
                 baseline, {} MiB with no cache: {:+.1}%, over the {max_empty_cache_pct}% ceiling. \
                 The answers kept for the next analysis are held whole until the end instead of \
                 being written as they are worked out.",
                empty / 1024,
                none / 1024,
                (empty as f64 / none as f64 - 1.0) * 100.0,
            );
            failed = true;
        }
    }
    if failed {
        std::process::exit(1);
    }
}
