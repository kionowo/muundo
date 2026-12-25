//! `[x.save() for x in items]` where the function writes `items: list[Item]`:
//! inside the comprehension, `x` is an `Item`, and `x.save()` reaches
//! `Item.save`. The same holds for a `for` loop whose body does not bind `x`
//! again in a lambda, a comprehension or a nested function.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-python-comprehension-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// What the `save` call on `line` of `main.py` reached in the tree, if anything.
fn reached(source: &str, line: u32) -> Option<String> {
    let dir = scratch();
    std::fs::write(dir.join("main.py"), source).expect("write");
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    let _ = std::fs::remove_dir_all(&dir);
    let found: Vec<_> = report
        .call_edges
        .iter()
        .filter(|e| e.line_number == line && e.callee.ends_with("save"))
        .collect();
    assert_eq!(found.len(), 1, "one `save` call on line {line}: {found:?}");
    (found[0].resolution == Some(muundo_core::models::CallResolution::InTree))
        .then(|| found[0].callee.clone())
}

/// A class with `save`, then `run(items: list[Item])` on line 6 whose body
/// starts on line 7.
fn in_run(body: &str) -> String {
    format!(
        "class Item:\n    def save(self):\n        pass\n\n\n\
def run(items: list[Item], others, groups):\n{body}"
    )
}

const SAVE: Option<&str> = Some("main.py::Item::save");

#[test]
fn a_list_comprehension_types_its_variable() {
    let source = in_run("    return [x.save() for x in items]\n");
    assert_eq!(reached(&source, 7).as_deref(), SAVE);
}

#[test]
fn a_generator_expression_types_its_variable() {
    let source = in_run("    return any(x.save() for x in items if x)\n");
    assert_eq!(reached(&source, 7).as_deref(), SAVE);
}

#[test]
fn a_comprehension_over_several_lines_types_its_variable() {
    let source = in_run("    return [\n        x.save()\n        for x in items\n    ]\n");
    assert_eq!(reached(&source, 8).as_deref(), SAVE);
}

#[test]
fn an_iterable_bound_by_an_outer_comprehension_is_not_the_parameter() {
    let source = in_run("    return [[x.save() for x in items] for items in groups]\n");
    assert_eq!(reached(&source, 7), None);
}

#[test]
fn a_variable_bound_again_by_a_lambda_is_not_typed() {
    let source = in_run("    return [(lambda x: x.save())(x) for x in items]\n");
    assert_eq!(reached(&source, 7), None);
}

#[test]
fn the_same_name_beside_the_comprehension_is_another_name() {
    let source = in_run("    x = others\n    return x.save() or [x for x in items]\n");
    assert_eq!(reached(&source, 8), None);
}

#[test]
fn a_loop_variable_bound_again_by_a_lambda_is_not_typed() {
    let source = in_run("    for x in items:\n        f = lambda x: x.save()\n");
    assert_eq!(reached(&source, 8), None);
}

#[test]
fn a_loop_variable_bound_again_by_a_comprehension_is_not_typed() {
    let source = in_run("    for x in items:\n        [x.save() for x in others]\n");
    assert_eq!(reached(&source, 8), None);
}
