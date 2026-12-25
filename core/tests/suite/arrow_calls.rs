//! `this->m()` is a call to a method of the caller's own class.
//!
//! Found by the probe harness (`scripts/corpus_probe.py`), which asks nothing
//! of a second tool: it renames a call site to a name that exists once in the
//! universe, declares that name in a place it chose, and checks the answer
//! moved as the choice requires. Planting a sibling method beside the one a
//! C++ call had reached made 12 probes fail in `fmt`, and the minimal case
//! below is what they reduced to.
//!
//! Neither the basename nor the receiver test knew `->`, so `this->plain` was
//! its own basename and matched nothing. The same call written `Thing::plain()`
//! resolved, which is what hid it.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch(tag: &str) -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-arrow-{tag}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// Analyse a one-file tree.
fn analyze(dir: &std::path::Path) -> muundo_core::AnalysisReport {
    muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.to_path_buf(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds")
}

#[test]
fn a_cpp_this_arrow_call_reaches_the_method_of_its_own_class() {
    let dir = scratch("cpp");
    std::fs::write(
        dir.join("a.cpp"),
        "class Thing {\n public:\n  int plain() { return 2; }\n\
         \x20 int viaThis() { return this->plain(); }\n\
         \x20 int viaScope() { return Thing::plain(); }\n};\n",
    )
    .unwrap();

    let report = analyze(&dir);
    let callee = |caller: &str| {
        report
            .call_edges
            .iter()
            .find(|e| e.caller.ends_with(caller))
            .map(|e| (e.callee.clone(), e.resolution))
            .unwrap_or_else(|| panic!("no edge from {caller}: {:?}", report.call_edges))
    };
    let expected = (
        "a.cpp::Thing::plain".to_string(),
        Some(muundo_core::models::CallResolution::InTree),
    );
    assert_eq!(
        callee("viaScope"),
        expected,
        "the qualified form always worked",
    );
    assert_eq!(
        callee("viaThis"),
        expected,
        "and `this->` names the same method — the receiver's type is the class \
         the caller sits in, which is the one receiver type that IS known",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_c_arrow_call_through_a_struct_field_stays_undetermined() {
    // The other half, and the reason the fix is narrow. In C, `o->run(x)` is a
    // function POINTER held in a struct field. A free `run` in the same tree is
    // not where it points, and saying `in_tree` here would forge an edge to
    // prove it. Only `this->` carries a receiver whose type is known.
    let dir = scratch("c");
    std::fs::write(
        dir.join("a.c"),
        "struct ops { int (*run)(int); };\n\
         int run(int x) { return x; }\n\
         int use(struct ops *o, int x) { return o->run(x); }\n",
    )
    .unwrap();

    let report = analyze(&dir);
    let edge = report
        .call_edges
        .iter()
        .find(|e| e.caller.ends_with("::use"))
        .expect("the call is reported");
    assert_eq!(
        edge.resolution,
        Some(muundo_core::models::CallResolution::Undetermined),
        "a call through a struct's function pointer names nothing: {edge:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}
