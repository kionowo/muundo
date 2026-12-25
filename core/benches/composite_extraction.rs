//! Composite single-pass extraction benchmark over a representative
//! MULTI-LANGUAGE workspace — ALL imperative languages muundo supports
//! (Python / JavaScript / TypeScript / Rust / Go / Java / C# / C / C++ /
//! Ada / Kotlin).
//!
//! Two shapes over the SAME parsed files:
//!   * FOCUSED — the separate per-fact walks (`extract_entities` +
//!     `extract_imports` [+ `extract_inheritance`] + `extract_calls`), i.e.
//!     3–4 full traversals per file (the pre-composite pipeline shape);
//!   * COMPOSITE — one `extract_core_facts` traversal per file collecting the
//!     same node-local facts.
//!
//! Both must produce identical fact counts (asserted — the bench doubles as a
//! CI equivalence check; deep per-item equality is covered by the unit test
//! `composite_extraction_is_equivalent_to_the_focused_walks`). Wall time is
//! informational.
//!
//! Run: `CARGO_TARGET_DIR=/tmp/muundo-target cargo bench -p muundo-core \
//!        --bench composite_extraction`
//! Tune:
//!   MUUNDO_BENCH_FILES  files PER LANGUAGE (default 300)
//!   MUUNDO_BENCH_REPS   extraction repetitions measured (default 5)
//!   MUUNDO_BENCH_KEEP   keep the temp workspace for inspection

use std::fmt::Write as _;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use muundo_core::parser::{
    ada, c_lang, cpp, csharp, go, java, javascript, kotlin, parse_file_with_options, python,
    rust_lang, typescript, ParseOptions, ParsedFile,
};
use muundo_core::Language;

fn env_usize(key: &str, default: usize) -> usize {
    std::env::var(key)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn py_src(i: usize) -> String {
    format!(
        "import os\nimport sys\n\nclass Base_{i}:\n    pass\n\nclass C_{i}(Base_{i}):\n    def m(self, x):\n        if x:\n            return os.getcwd()\n        return sys.path\n\ndef f_{i}(n):\n    c = C_{i}()\n    return c.m(n)\n"
    )
}

fn js_src(i: usize) -> String {
    format!(
        "import {{ util_{i} }} from './dep_{i}';\nfunction handler_{i}(req, res) {{ return helper_{i}(req.body); }}\nfunction helper_{i}(v) {{ return util_{i}(v); }}\nconst app_{i} = express();\napp_{i}.get('/r{i}', handler_{i});\n"
    )
}

fn ts_src(i: usize) -> String {
    format!(
        "import {{ dep_{i} }} from './dep_{i}';\nclass Base_{i} {{}}\nclass Sub_{i} extends Base_{i} {{ m(x: number): number {{ return helper_{i}(x); }} }}\nfunction helper_{i}(v: number): number {{ return dep_{i}(v); }}\n"
    )
}

fn rs_src(i: usize) -> String {
    format!(
        "use std::fmt;\n\npub struct S_{i};\n\nimpl S_{i} {{\n    pub fn m_{i}(&self, x: u32) -> u32 {{ helper_{i}(x) }}\n}}\n\nfn helper_{i}(x: u32) -> u32 {{ x + {i} }}\n"
    )
}

fn go_src(i: usize) -> String {
    format!(
        "package m\n\nimport \"fmt\"\n\ntype S_{i} struct{{ v int }}\n\nfunc (s *S_{i}) M(x int) int {{ return helper_{i}(x) }}\n\nfunc helper_{i}(x int) int {{\n\tfmt.Println(x)\n\treturn x + {i}\n}}\n"
    )
}

fn java_src(i: usize) -> String {
    format!(
        "import java.util.List;\nclass Base_{i} {{}}\nclass Sub_{i} extends Base_{i} {{\n  int m(int x) {{ return helper(x); }}\n  int helper(int x) {{ this.m(0); return x + {i}; }}\n}}\n"
    )
}

fn cs_src(i: usize) -> String {
    format!(
        "using System;\nclass Base_{i} {{}}\nclass Sub_{i} : Base_{i} {{\n  int M(int x) {{ return Helper(x); }}\n  int Helper(int x) {{ Console.WriteLine(x); return x + {i}; }}\n}}\n"
    )
}

fn c_src(i: usize) -> String {
    format!(
        "#include <stdio.h>\nint helper_{i}(int x) {{ return x + {i}; }}\nint m_{i}(int x) {{ printf(\"%d\", x); return helper_{i}(x); }}\n"
    )
}

fn cpp_src(i: usize) -> String {
    format!(
        "#include <vector>\nnamespace ns_{i} {{\nclass S_{i} {{\npublic:\n  int m(int x) {{ return helper(x); }}\n  int helper(int x) {{ return x + {i}; }}\n}};\n}}\n"
    )
}

fn ada_src(i: usize) -> String {
    format!(
        "with Ada.Text_IO;\npackage body Pkg_{i} is\n   procedure Helper_{i} is\n   begin\n      null;\n   end Helper_{i};\n   procedure Run_{i} is\n   begin\n      Helper_{i};\n   end Run_{i};\nend Pkg_{i};\n"
    )
}

fn kt_src(i: usize) -> String {
    format!(
        "import kotlin.math.abs\nopen class Base_{i}\nclass Sub_{i} : Base_{i}() {{\n  fun m(x: Int): Int = helper(x)\n  fun helper(x: Int): Int {{ return abs(x) + {i} }}\n}}\n"
    )
}

/// (entities, dependencies, call_edges) via the SEPARATE focused walks.
fn focused(pf: &ParsedFile) -> (usize, usize, usize) {
    let (mut e, mut d, mut c) = (Vec::new(), Vec::new(), Vec::new());
    let (src, path) = (pf.source_text.as_str(), pf.file_path.as_str());
    match pf.language {
        Language::Python => {
            python::extract_entities(&pf.tree, src, path, &mut e);
            python::extract_imports(&pf.tree, src, path, &mut d);
            python::extract_inheritance(&pf.tree, src, path, &mut d);
            python::extract_calls(&pf.tree, src, path, &mut c);
        }
        Language::JavaScript => {
            javascript::extract_entities(&pf.tree, src, path, &mut e);
            javascript::extract_imports(&pf.tree, src, path, &mut d);
            javascript::extract_calls(&pf.tree, src, path, &mut c);
        }
        Language::TypeScript => {
            typescript::extract_entities(&pf.tree, src, path, &mut e);
            typescript::extract_imports(&pf.tree, src, path, &mut d);
            typescript::extract_inheritance(&pf.tree, src, path, &mut d);
            typescript::extract_calls(&pf.tree, src, path, &mut c);
        }
        Language::Rust => {
            rust_lang::extract_entities(&pf.tree, src, path, &mut e);
            rust_lang::extract_imports(&pf.tree, src, path, &mut d);
            rust_lang::extract_calls(&pf.tree, src, path, &mut c);
        }
        Language::Go => {
            go::extract_entities(&pf.tree, src, path, &mut e);
            go::extract_imports(&pf.tree, src, path, &mut d);
            go::extract_calls(&pf.tree, src, path, &mut c);
        }
        Language::Java => {
            java::extract_entities(&pf.tree, src, path, &mut e);
            java::extract_imports(&pf.tree, src, path, &mut d);
            java::extract_inheritance(&pf.tree, src, path, &mut d);
            java::extract_calls(&pf.tree, src, path, &mut c);
        }
        Language::CSharp => {
            csharp::extract_entities(&pf.tree, src, path, &mut e);
            csharp::extract_imports(&pf.tree, src, path, &mut d);
            csharp::extract_inheritance(&pf.tree, src, path, &mut d);
            csharp::extract_calls(&pf.tree, src, path, &mut c);
        }
        Language::C => {
            c_lang::extract_entities(&pf.tree, src, path, &mut e);
            c_lang::extract_imports(&pf.tree, src, path, &mut d);
            c_lang::extract_calls(&pf.tree, src, path, &mut c);
        }
        Language::Cpp => {
            cpp::extract_entities(&pf.tree, src, path, &mut e);
            cpp::extract_imports(&pf.tree, src, path, &mut d);
            cpp::extract_calls(&pf.tree, src, path, &mut c);
        }
        Language::Ada => {
            ada::extract_entities(&pf.tree, src, path, &mut e);
            ada::extract_imports(&pf.tree, src, path, &mut d);
            ada::extract_calls(&pf.tree, src, path, &mut c);
        }
        Language::Kotlin => {
            kotlin::extract_entities(&pf.tree, src, path, &mut e);
            kotlin::extract_imports(&pf.tree, src, path, &mut d);
            kotlin::extract_inheritance(&pf.tree, src, path, &mut d);
            kotlin::extract_calls(&pf.tree, src, path, &mut c);
        }
        _ => {}
    }
    (e.len(), d.len(), c.len())
}

/// Same facts via ONE composite traversal.
fn composite(pf: &ParsedFile) -> (usize, usize, usize) {
    let (mut e, mut d, mut c) = (Vec::new(), Vec::new(), Vec::new());
    let (src, path) = (pf.source_text.as_str(), pf.file_path.as_str());
    match pf.language {
        Language::Python => {
            python::extract_core_facts(&pf.tree, src, path, &mut e, &mut d, Some(&mut c))
        }
        Language::JavaScript => {
            javascript::extract_core_facts(&pf.tree, src, path, &mut e, &mut d, Some(&mut c))
        }
        Language::TypeScript => {
            typescript::extract_core_facts(&pf.tree, src, path, &mut e, &mut d, Some(&mut c))
        }
        Language::Rust => {
            rust_lang::extract_core_facts(&pf.tree, src, path, &mut e, &mut d, Some(&mut c))
        }
        Language::Go => go::extract_core_facts(&pf.tree, src, path, &mut e, &mut d, Some(&mut c)),
        Language::Java => {
            java::extract_core_facts(&pf.tree, src, path, &mut e, &mut d, Some(&mut c))
        }
        Language::CSharp => {
            csharp::extract_core_facts(&pf.tree, src, path, &mut e, &mut d, Some(&mut c))
        }
        Language::C => {
            c_lang::extract_core_facts(&pf.tree, src, path, &mut e, &mut d, Some(&mut c))
        }
        Language::Cpp => cpp::extract_core_facts(&pf.tree, src, path, &mut e, &mut d, Some(&mut c)),
        Language::Ada => ada::extract_core_facts(&pf.tree, src, path, &mut e, &mut d, Some(&mut c)),
        Language::Kotlin => {
            kotlin::extract_core_facts(&pf.tree, src, path, &mut e, &mut d, Some(&mut c))
        }
        _ => {}
    }
    (e.len(), d.len(), c.len())
}

fn main() -> ExitCode {
    let n_files = env_usize("MUUNDO_BENCH_FILES", 300);
    let reps = env_usize("MUUNDO_BENCH_REPS", 5).max(1);
    let keep = std::env::var_os("MUUNDO_BENCH_KEEP").is_some();

    let root: PathBuf =
        std::env::temp_dir().join(format!("muundo-bench-composite-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create bench workspace");

    let mut paths = Vec::new();
    for i in 0..n_files {
        for (ext, src) in [
            ("py", py_src(i)),
            ("js", js_src(i)),
            ("ts", ts_src(i)),
            ("rs", rs_src(i)),
            ("go", go_src(i)),
            ("java", java_src(i)),
            ("cs", cs_src(i)),
            ("c", c_src(i)),
            ("cpp", cpp_src(i)),
            ("adb", ada_src(i)),
            ("kt", kt_src(i)),
        ] {
            let p = root.join(format!("mod_{i}.{ext}"));
            std::fs::write(&p, src).expect("write bench file");
            paths.push(p);
        }
    }

    // Parse once (parsing itself is out of scope; we measure extraction only).
    let parsed: Vec<ParsedFile> = paths
        .iter()
        .filter_map(|p| parse_file_with_options(p, ParseOptions::default()).ok())
        .collect();
    assert_eq!(parsed.len(), 11 * n_files, "all files parse");

    let t_focused = Instant::now();
    let mut f_counts = (0usize, 0usize, 0usize);
    for _ in 0..reps {
        f_counts = (0, 0, 0);
        for pf in &parsed {
            let (e, d, c) = focused(pf);
            f_counts = (f_counts.0 + e, f_counts.1 + d, f_counts.2 + c);
        }
    }
    let focused_ms = t_focused.elapsed();

    let t_comp = Instant::now();
    let mut c_counts = (0usize, 0usize, 0usize);
    for _ in 0..reps {
        c_counts = (0, 0, 0);
        for pf in &parsed {
            let (e, d, c) = composite(pf);
            c_counts = (c_counts.0 + e, c_counts.1 + d, c_counts.2 + c);
        }
    }
    let composite_ms = t_comp.elapsed();

    let mut out = String::new();
    let _ = writeln!(out, "=== muundo composite-extraction benchmark ===");
    let _ = writeln!(
        out,
        "files={} ({} per language x 11 languages) reps={reps}",
        11 * n_files,
        n_files,
    );
    let _ = writeln!(
        out,
        "FOCUSED   (3-4 walks/file): {focused_ms:?}  entities={} deps={} calls={}",
        f_counts.0, f_counts.1, f_counts.2,
    );
    let _ = writeln!(
        out,
        "COMPOSITE (1 walk/file)   : {composite_ms:?}  entities={} deps={} calls={}",
        c_counts.0, c_counts.1, c_counts.2,
    );
    print!("{out}");

    if keep {
        eprintln!("kept bench workspace at {}", root.display());
    } else {
        let _ = std::fs::remove_dir_all(&root);
    }

    if f_counts != c_counts {
        eprintln!("FAIL: composite fact counts {c_counts:?} != focused {f_counts:?}");
        return ExitCode::FAILURE;
    }

    // ---- Tombstone cost on a SMALL-FILE workload -------------------------
    //
    // Every file whose facts are materialized gets its syntax tree replaced by
    // an empty "tombstone". That replacement used to build a fresh parser, load
    // a grammar and re-parse `""` PER FILE — pure overhead that competes with
    // the real parse precisely on small-file workloads, where the real parse is
    // cheap. It is now one process-wide parse, cloned (a refcount bump).
    let small_root: PathBuf =
        std::env::temp_dir().join(format!("muundo-bench-small-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&small_root);
    std::fs::create_dir_all(&small_root).expect("create small workspace");
    let small_files = 4 * n_files;
    for i in 0..small_files {
        std::fs::write(
            small_root.join(format!("s{i}.py")),
            format!("def f{i}(x):\n    return x + {i}\n"),
        )
        .expect("write small file");
    }
    let before_parses = muundo_core::tombstone_parser_constructions();
    let t_small = Instant::now();
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: small_root.clone(),
        max_total_bytes: u64::MAX,
        max_file_count: usize::MAX,
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analyze small workspace");
    let small_ms = t_small.elapsed();
    let tombstone_parses = muundo_core::tombstone_parser_constructions() - before_parses;
    let per_file_us = small_ms.as_secs_f64() * 1e6 / small_files as f64;
    println!(
        "SMALL-FILE  {small_files} files in {small_ms:?} ({per_file_us:.1} us/file)  \
         entities={}  tombstone-parses(delta)={tombstone_parses}",
        report.entities.len(),
    );
    let _ = std::fs::remove_dir_all(&small_root);

    // One shared empty tree serves every file, so the count must NOT scale with
    // the workload — at most the single lazy initialisation.
    if tombstone_parses > 1 {
        eprintln!(
            "FAIL: {tombstone_parses} tombstone parses for {small_files} files — the empty \
             tree must be built once and cloned, not re-parsed per file",
        );
        return ExitCode::FAILURE;
    }

    ExitCode::SUCCESS
}
