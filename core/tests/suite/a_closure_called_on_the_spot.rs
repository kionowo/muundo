//! A function literal invoked where it is written has no name, and every
//! language has to say so the same way.
//!
//! muundo publishes a `callee` field the reference calls a name. Five
//! languages gave five different answers for the same construct: Go said
//! `func`, JavaScript said `<closure>` for `function () {}` and `(() => 2)`
//! for an arrow, Python said `(lambda: 3)`, Rust alone said `<closure>`.
//!
//! `func` is the dangerous one. It is spelled like an identifier, so a report
//! of a Go tree carried thousands of edges to a callee named `func`, and
//! anything counting fan-out, hotspots or reachability counted them as calls
//! to one function.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-iife-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

#[test]
fn every_language_names_it_the_same() {
    let dir = scratch();
    for (name, source) in [
        (
            "a.go",
            "package main\n\nfunc main() {\n\tx := func() int { return 1 }()\n\t_ = x\n}\n",
        ),
        (
            "b.js",
            "const a = (function () { return 1; })();\nconst b = (() => 2)();\n",
        ),
        ("c.py", "value = (lambda: 3)()\n"),
        (
            "d.rs",
            "fn main() {\n    let x = (|| 4)();\n    let _ = x;\n}\n",
        ),
        (
            "e.ts",
            "const t = (async () => 5)();\nexport const u = t;\n",
        ),
    ] {
        std::fs::write(dir.join(name), source).expect("write");
    }

    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");

    let named: Vec<(String, String)> = report
        .call_edges
        .iter()
        .map(|e| (e.file_path.clone(), e.callee.clone()))
        .collect();
    assert_eq!(named.len(), 6, "one edge per literal: {named:?}");
    // A GO, RUST, JAVASCRIPT OR TYPESCRIPT LITERAL IS AN ENTITY of its own
    // since phase P4 of the closures plan, and the call is to it: the name
    // the parser made for it, never `func`. Python's lambda keeps the shared
    // spelling.
    let mut named = named;
    named.sort();
    let expected: Vec<(String, String)> = [
        ("a.go", "a.go::main::<closure#1>"),
        ("b.js", "b.js::<closure#1>"),
        ("b.js", "b.js::<closure#2>"),
        ("c.py", muundo_core::parser::ANONYMOUS_CLOSURE),
        ("d.rs", "d.rs::main::<closure#1>"),
        ("e.ts", "e.ts::<closure#1>"),
    ]
    .iter()
    .map(|(f, c)| (f.to_string(), c.to_string()))
    .collect();
    assert_eq!(named, expected);
    let _ = std::fs::remove_dir_all(&dir);
}

/// And a real name that merely begins with one of those four words stays.
#[test]
fn a_name_that_starts_like_a_keyword_is_still_a_name() {
    for real in ["functionalize", "funcs.build", "fnv::hash", "lambdas.get"] {
        assert_eq!(muundo_core::parser::callee_name(real), real, "{real}");
    }
}
