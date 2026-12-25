//! Applying a decorator is a call, and it is written in the source.
//!
//! Found by measuring against the PyCG micro-benchmark, a prepared corpus of
//! 112 reviewed Python programs: ten of the twenty-two places where muundo saw
//! no call at all were decorators. They were the only blind spot there that
//! was not a call the source declines to write — `raise A`'s constructor and a
//! `for` loop's `__iter__` are implicit, and inventing them is what "no
//! invented semantics" refuses. A decorator is not implicit: it is `@name` on
//! its own line, and it runs.
//!
//! Driven through `analyze`, the way a user reaches it, so the two languages
//! are checked the same way.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch(tag: &str) -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-decorator-{tag}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// Analyse a one-file tree and return its call edges as (caller, callee).
fn edges_of(dir: &std::path::Path) -> Vec<(String, String)> {
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.to_path_buf(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    report
        .call_edges
        .iter()
        .map(|edge| (edge.caller.clone(), edge.callee.clone()))
        .collect()
}

#[test]
fn a_python_decorator_is_a_call_from_the_enclosing_scope() {
    let dir = scratch("py");
    std::fs::write(
        dir.join("main.py"),
        concat!(
            "def dec(f):\n    return f\n\n\n",
            "def factory(n):\n    return dec\n\n\n",
            "@dec\ndef a():\n    pass\n\n\n",
            "@factory(1)\ndef b():\n    pass\n",
        ),
    )
    .unwrap();

    let edges = edges_of(&dir);
    assert!(
        edges
            .iter()
            .any(|(caller, callee)| caller.ends_with("::<module>") && callee.ends_with("::dec")),
        "the bare decorator is a call, from the MODULE and not from the function \
         it decorates: {edges:?}",
    );
    assert!(
        edges
            .iter()
            .any(|(caller, callee)| caller.ends_with("::<module>") && callee.ends_with("::factory")),
        "and a decorator factory is the call it already was: {edges:?}",
    );
    // `@factory(1)` IS TWO CALLS: `factory(1)`, then what it returned applied
    // to `b`. The second is written where it reaches the tree — here `dec`,
    // which `factory` hands back — and only there: outside, it would repeat
    // the factory's own edge.
    let applied = edges
        .iter()
        .filter(|(caller, callee)| caller.ends_with("::<module>") && callee.ends_with("::dec"))
        .count();
    assert_eq!(
        applied, 2,
        "`@dec`, and `dec` applied by `@factory(1)`: {edges:?}"
    );
    assert_eq!(edges.len(), 3, "{edges:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_typescript_decorator_is_a_call_too() {
    let dir = scratch("ts");
    std::fs::write(
        dir.join("m.ts"),
        concat!(
            "export function dec(t: unknown) { return t; }\n",
            "export function factory(n: number) { return dec; }\n",
            "@dec\nexport class A {}\n",
            "@factory(1)\nexport class B {}\n",
        ),
    )
    .unwrap();

    let edges = edges_of(&dir);
    assert!(
        edges
            .iter()
            .any(|(caller, callee)| caller.ends_with("::<module>") && callee.ends_with("::dec")),
        "{edges:?}",
    );
    assert!(
        edges
            .iter()
            .any(|(caller, callee)| caller.ends_with("::<module>") && callee.ends_with("::factory")),
        "{edges:?}",
    );
    assert_eq!(edges.len(), 2, "one call per decorator: {edges:?}");
    let _ = std::fs::remove_dir_all(&dir);
}
