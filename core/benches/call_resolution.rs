//! Call-resolution scaling benchmark: many classes sharing the SAME method
//! names — the shape that made qualified-call resolution quadratic.
//!
//! Resolving `Receiver::method` used to scan every entity sharing the short
//! name and substring-test the scope against a freshly formatted `"::Hint::"`
//! per edge. With `C` classes all defining `get`/`set`/`render`, each such call
//! scanned `C` candidates, so cost grew as calls x homonyms — quadratic in the
//! workspace size. Indexing entities by `(scope segment, short name)` makes it
//! a direct lookup.
//!
//! The bench analyses the SAME synthetic shape at increasing sizes and reports
//! time per call edge. It FAILS (CI signal) if that per-edge cost grows
//! super-linearly beyond a generous factor — a quadratic regression shows up as
//! per-edge cost rising with N, a linear implementation keeps it flat.
//!
//! Run: `CARGO_TARGET_DIR=/tmp/muundo-target cargo bench -p muundo-core \
//!        --bench call_resolution`
//! Tune:
//!   MUUNDO_BENCH_SIZES    comma-separated file counts (default "40,80,160")
//!   MUUNDO_BENCH_METHODS  shared method names per class (default 6)
//!   MUUNDO_BENCH_KEEP     keep the temp workspaces

use std::fmt::Write as _;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use muundo_core::parser::import_resolver::{ImportResolver, ResolutionContext};
use muundo_core::parser::Language;
use muundo_core::{analyze, AnalyzeOptions};
use std::collections::HashMap;

fn env_usize(key: &str, default: usize) -> usize {
    std::env::var(key)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// One Python file: a class whose methods share names with EVERY other class,
/// plus a caller that invokes them through a receiver (`obj.method()`), which
/// is the qualified-call path under test.
fn class_src(idx: usize, methods: usize) -> String {
    let mut src = String::new();
    let _ = writeln!(src, "class Klass_{idx}:");
    for m in 0..methods {
        // Same method names in every class → maximal homonym pressure.
        let _ = writeln!(src, "    def method_{m}(self, x):\n        return x + {m}");
    }
    let _ = writeln!(src, "\ndef drive_{idx}(obj):");
    for m in 0..methods {
        let _ = writeln!(src, "    obj.method_{m}({m})");
    }
    let _ = writeln!(src, "    return obj");
    src
}

fn build_workspace(files: usize, methods: usize) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "muundo-bench-callres-{}-{}",
        std::process::id(),
        files
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create bench workspace");
    for i in 0..files {
        std::fs::write(root.join(format!("k_{i}.py")), class_src(i, methods))
            .expect("write bench file");
    }
    root
}

fn main() -> ExitCode {
    let sizes: Vec<usize> = std::env::var("MUUNDO_BENCH_SIZES")
        .unwrap_or_else(|_| "40,80,160".to_string())
        .split(',')
        .filter_map(|s| s.trim().parse().ok())
        .collect();
    let methods = env_usize("MUUNDO_BENCH_METHODS", 6);
    let keep = std::env::var_os("MUUNDO_BENCH_KEEP").is_some();

    let mut out = String::new();
    let _ = writeln!(out, "=== muundo call-resolution scaling benchmark ===");
    let _ = writeln!(
        out,
        "shared method names per class: {methods} (every class defines the same set)",
    );

    let mut per_edge_ns: Vec<(usize, f64, usize)> = Vec::new();
    for &files in &sizes {
        let root = build_workspace(files, methods);
        let opts = AnalyzeOptions {
            root: root.clone(),
            max_total_bytes: u64::MAX,
            max_file_count: usize::MAX,
            ..AnalyzeOptions::default()
        };
        // Warm once (page cache / allocator), then measure.
        let _ = analyze(&opts).expect("warm-up analysis");
        let t = Instant::now();
        let report = analyze(&opts).expect("analysis");
        let elapsed: Duration = t.elapsed();

        let edges = report.call_edges.len().max(1);
        let ns = elapsed.as_nanos() as f64 / edges as f64;
        let _ = writeln!(
            out,
            "files={files:>4} entities={:>6} call_edges={:>6} total={elapsed:>12?} \
             per-edge={ns:>9.0} ns",
            report.entities.len(),
            report.call_edges.len(),
        );
        per_edge_ns.push((files, ns, report.call_edges.len()));

        if keep {
            eprintln!("kept {}", root.display());
        } else {
            let _ = std::fs::remove_dir_all(&root);
        }
    }
    print!("{out}");

    // Scaling check: per-edge cost must stay roughly flat. A quadratic
    // resolution makes it grow with the workspace; allow a generous factor for
    // allocator/cache noise on small inputs.
    let (Some(first), Some(last)) = (per_edge_ns.first(), per_edge_ns.last()) else {
        eprintln!("FAIL: no sizes measured");
        return ExitCode::FAILURE;
    };
    if last.2 == 0 {
        eprintln!("FAIL: no call edges resolved — the bench proves nothing");
        return ExitCode::FAILURE;
    }
    let growth = last.1 / first.1.max(1.0);
    let size_growth = last.0 as f64 / first.0 as f64;
    println!(
        "per-edge cost growth {:.2}x while the workspace grew {:.0}x \
         (quadratic resolution would track the size growth)",
        growth, size_growth,
    );
    const MAX_GROWTH: f64 = 2.5;
    if growth > MAX_GROWTH {
        eprintln!(
            "FAIL: per-edge cost grew {growth:.2}x (> {MAX_GROWTH}) across a \
             {size_growth:.0}x larger workspace — resolution is not near-linear",
        );
        return ExitCode::FAILURE;
    }

    probe_scaling()
}

/// Phase 2 — filesystem-probe scaling of import resolution itself.
///
/// One imported symbol called from MANY edges used to re-run root discovery
/// (pyproject/setup stats up the tree) once per edge, so probes scaled with
/// call-edge count. With the shared memo + per-directory root cache they must
/// scale with DISTINCT imports only: repeats add ZERO probes, and a second
/// resolver sharing the context (the next analysis pass) adds none either.
fn probe_scaling() -> ExitCode {
    let root = std::env::temp_dir().join(format!("muundo-bench-probes-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    // Deep caller directory so uncached root discovery costs several stats.
    let deep = root.join("a").join("b").join("c").join("d");
    std::fs::create_dir_all(&deep).expect("mkdirs");
    std::fs::create_dir_all(root.join("pkg")).expect("mkdirs");
    std::fs::write(root.join("pyproject.toml"), "[project]\nname='b'\n").unwrap();
    std::fs::write(root.join("pkg").join("util.py"), "u = 1\n").unwrap();
    let caller = deep.join("caller.py");
    std::fs::write(&caller, "import pkg.util\n").unwrap();

    let file_paths = vec![
        root.join("pkg").join("util.py").display().to_string(),
        caller.display().to_string(),
    ];
    let mut langs: HashMap<&str, Language> = HashMap::new();
    for p in &file_paths {
        langs.insert(p.as_str(), Language::Python);
    }

    let repeats = env_usize("MUUNDO_BENCH_RESOLVE_REPEATS", 10_000);
    let ctx = ResolutionContext::default();
    let resolver = ImportResolver::new(
        &file_paths,
        langs.clone(),
        HashMap::new(),
        root.clone(),
        root.clone(),
        &ctx,
    );

    // First resolution pays the real probes.
    assert!(
        resolver.resolve("pkg.util", &file_paths[1]).is_some(),
        "the bench import must actually resolve — otherwise this proves nothing",
    );
    let after_first = ctx.fs_probe_count();
    assert!(
        after_first > 0,
        "the first resolution must have probed the fs"
    );

    // Repeats: MANY call edges to the same imported symbol.
    let t = Instant::now();
    for _ in 0..repeats {
        let _ = resolver.resolve("pkg.util", &file_paths[1]);
    }
    let repeat_elapsed = t.elapsed();
    let after_repeats = ctx.fs_probe_count();

    // A second resolver on the SAME context — the next analysis pass.
    let resolver2 = ImportResolver::new(
        &file_paths,
        langs,
        HashMap::new(),
        root.clone(),
        root.clone(),
        &ctx,
    );
    let _ = resolver2.resolve("pkg.util", &file_paths[1]);
    let after_second_pass = ctx.fs_probe_count();

    println!(
        "probe scaling: first resolve={after_first} probes, +{repeats} repeats={} probes \
         ({repeat_elapsed:?}), +1 cross-pass resolve={} probes",
        after_repeats, after_second_pass,
    );

    // Phase 3 — construction + memo-hit ALLOCATION scaling. The immutable
    // file indexes must be built ONCE per analysis no matter how many
    // resolver passes construct over them, and a memo HIT must not allocate
    // key strings (interned numeric keys): the interner and memo sizes stay
    // FROZEN across repeated hits.
    let ctor_reps = 100usize;
    let t = Instant::now();
    for _ in 0..ctor_reps {
        let r = ImportResolver::new(
            &file_paths,
            {
                let mut m: HashMap<&str, Language> = HashMap::new();
                for p in &file_paths {
                    m.insert(p.as_str(), Language::Python);
                }
                m
            },
            HashMap::new(),
            root.clone(),
            root.clone(),
            &ctx,
        );
        let _ = r.resolve("pkg.util", &file_paths[1]);
    }
    let ctor_elapsed = t.elapsed();
    if ctx.index_build_count() != 1 {
        eprintln!(
            "FAIL: {} index builds across {} resolver constructions — the \
             shared indexes must be built once per analysis",
            ctx.index_build_count(),
            ctor_reps + 2,
        );
        return ExitCode::FAILURE;
    }
    let interned_before = ctx.interned_target_count();
    let t = Instant::now();
    for _ in 0..repeats {
        let _ = resolver.resolve("pkg.util", &file_paths[1]);
    }
    let hit_elapsed = t.elapsed();
    if ctx.interned_target_count() != interned_before {
        eprintln!(
            "FAIL: memo hits grew the target interner ({} -> {}) — hits must \
             not allocate keys",
            interned_before,
            ctx.interned_target_count(),
        );
        return ExitCode::FAILURE;
    }
    println!(
        "alloc scaling: {ctor_reps} resolver constructions={ctor_elapsed:?} \
         (1 index build), {repeats} memo hits={hit_elapsed:?} \
         (interned targets frozen at {interned_before})",
    );
    let _ = std::fs::remove_dir_all(&root);

    if after_repeats != after_first {
        eprintln!(
            "FAIL: {repeats} repeated resolves of ONE import added {} filesystem \
             probes — probes must scale with distinct imports, not call-edge count",
            after_repeats - after_first,
        );
        return ExitCode::FAILURE;
    }
    if after_second_pass != after_first {
        eprintln!(
            "FAIL: a second pass sharing the context re-probed the filesystem \
             ({} extra probes) — the resolution index must be reused across passes",
            after_second_pass - after_first,
        );
        return ExitCode::FAILURE;
    }

    // Phase 4 — a workload dominated by DISTINCT UNRESOLVED Python imports:
    // each must cost exactly ONE candidate traversal per root, not two (the
    // collapsed `prefer_init` double pass). One caller directory (fixed root
    // set) importing many never-existing modules; memo OFF (each target is
    // distinct) so every import runs the root walk fresh.
    let py_ctx = ResolutionContext::default();
    let py_caller = root.join("pycaller.py").display().to_string();
    let py_files = vec![py_caller.clone()];
    let mut py_lang: HashMap<&str, Language> = HashMap::new();
    py_lang.insert(py_files[0].as_str(), Language::Python);
    let py_resolver = ImportResolver::new(
        &py_files,
        py_lang,
        HashMap::new(),
        root.clone(),
        root.clone(),
        &py_ctx,
    );
    // Discover the per-source root count with one probe.
    // The caller sits DIRECTLY under the containment root with no
    // pyproject/setup marker, so its root set is exactly ONE directory —
    // meaning a SINGLE-pass resolve costs exactly one traversal per import.
    let _ = py_resolver.resolve("missing_pkg_0.mod", &py_caller);
    let per_import = py_ctx.python_root_traversal_count();
    if per_import != 1 {
        eprintln!(
            "FAIL: one unresolved import over a single-root caller took \
             {per_import} traversals — expected 1 (a redundant pass is back)",
        );
        return ExitCode::FAILURE;
    }
    let unresolved = env_usize("MUUNDO_BENCH_UNRESOLVED", 5_000);
    let before = py_ctx.python_root_traversal_count();
    for i in 1..=unresolved {
        let _ = py_resolver.resolve(&format!("missing_pkg_{i}.mod"), &py_caller);
    }
    let added = py_ctx.python_root_traversal_count() - before;
    let expected = per_import * unresolved as u64;
    println!(
        "python unresolved: {unresolved} distinct imports = {added} root traversals \
         ({per_import}/import, one pass per root)",
    );
    if added != expected {
        eprintln!(
            "FAIL: {unresolved} unresolved imports took {added} root traversals, \
             expected {expected} ({per_import}/import) — a redundant pass is back",
        );
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
