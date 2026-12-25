//! Per-occurrence regressions: a correct target or an explicit abstention.
use std::sync::atomic::{AtomicUsize, Ordering};

fn report(name: &str, source: &str) -> muundo_core::AnalysisReport {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-dispatch-proof-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(name), source).unwrap();
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..Default::default()
    })
    .unwrap();
    std::fs::remove_dir_all(dir).unwrap();
    report
}

const PREFIX: &str = "def a(): pass\ndef b(): pass\n";

fn python(body: &str, expected: &[(u32, Option<&str>)]) {
    let report = report("case.py", &format!("{PREFIX}{body}"));
    for (line, target) in expected {
        let edges: Vec<_> = report
            .call_edges
            .iter()
            .filter(|e| e.line_number == *line)
            .collect();
        assert!(!edges.is_empty(), "missing call on line {line}");
        let resolved: Vec<_> = edges
            .iter()
            .filter(|e| format!("{:?}", e.resolution) == "Some(InTree)")
            .map(|e| e.callee.as_str())
            .collect();
        let want: Vec<_> = target.iter().copied().collect();
        assert_eq!(resolved, want, "line {line}: {edges:?}");
    }
}

#[test]
fn literal_whitespace_is_not_formatting() {
    python(
        "d = {\"a  b\": a, \"a b\": b}\nd[\"a  b\"]()\nd[\"a b\"]()\n",
        &[(4, Some("case.py::a")), (5, Some("case.py::b"))],
    );
}

#[test]
fn keys_have_types_and_values() {
    python(
        "d = {\"k\": a, b\"k\": b}\nd[\"k\"]()\nd[b\"k\"]()\n",
        &[(4, Some("case.py::a")), (5, Some("case.py::b"))],
    );
    python("d = {1: a, 0x1: b}\nd[1]()\n", &[(4, Some("case.py::b"))]);
    python(
        "d = {\"\\x6b\": a}\nd[\"k\"]()\n",
        &[(4, Some("case.py::a"))],
    );
    python(
        "d = {True: a, 1: b}\nd[True]()\n",
        &[(4, Some("case.py::b"))],
    );
}

#[test]
fn unrelated_scopes_cannot_supply_a_parameter() {
    python(
        "def unused():\n    d = {\"k\": a}\ndef run(d):\n    d[\"k\"]()\nrun({\"k\": b})\n",
        &[(6, None)],
    );
    // A known local literal remains useful.
    python(
        "def run():\n    d = {\"k\": b}\n    d[\"k\"]()\nrun()\n",
        &[(5, Some("case.py::b"))],
    );
}

#[test]
fn reassignment_kills_the_old_table() {
    python(
        "def make(): return {\"k\": b}\nd = {\"k\": a}\nd = make()\nd[\"k\"]()\n",
        &[(6, None)],
    );
    python("d = {\"k\": a}\nd = {}\nd[\"k\"]()\n", &[(5, None)]);
    python(
        "d = {\"k\": a}\nd = {\"k\": b}\nd[\"k\"]()\n",
        &[(5, Some("case.py::b"))],
    );
}

#[test]
fn aliases_and_calls_invalidate_escaped_tables() {
    python(
        "d = {\"k\": a}\ne = d\ne[\"k\"] = b\nd[\"k\"]()\n",
        &[(6, None)],
    );
    python("d = {\"k\": a}\nmutate(d)\nd[\"k\"]()\n", &[(5, None)]);
    // `update` with a literal is read: it wrote `b`. From anything else, the
    // table escaped.
    python(
        "d = {\"k\": a}; d.update({\"k\": b})\nd[\"k\"]()\n",
        &[(4, Some("case.py::b"))],
    );
    python(
        "d = {\"k\": a}; d.update(other)\nd[\"k\"]()\n",
        &[(4, None)],
    );
}

#[test]
fn two_reads_on_one_line_are_two_occurrences() {
    // `a` then `b`, which is what the interpreter does. A line is not an
    // occurrence: this used to abstain on both, because the report identified a
    // site by line and expression and these two share both.
    let report = report(
        "case.py",
        &format!("{PREFIX}d = {{\"k\": a}}; d[\"k\"](); d[\"k\"] = b; d[\"k\"]()\n"),
    );
    let mut reached: Vec<(Option<u32>, &str)> = report
        .call_edges
        .iter()
        .filter(|e| format!("{:?}", e.resolution) == "Some(InTree)")
        .map(|e| (e.column, e.callee.as_str()))
        .collect();
    reached.sort();
    assert_eq!(
        reached,
        vec![(Some(15), "case.py::a"), (Some(37), "case.py::b")],
        "each read gets its own slot: {:?}",
        report.call_edges,
    );
    python(
        "d = {\"k\": a}; d[\"k\"] = b; d[\"k\"]()\n",
        &[(3, Some("case.py::b"))],
    );
}

#[test]
fn conditional_writes_and_unknown_overwrites_are_not_proofs() {
    python(
        "d = {\"k\": a}\nif False:\n    d[\"k\"] = b\nd[\"k\"]()\n",
        &[(6, None)],
    );
    python(
        "d = {\"k\": a}\nd[\"k\"] = make()\nd[\"k\"]()\n",
        &[(5, None)],
    );
    python("d = {\"k\": a, \"k\": make()}\nd[\"k\"]()\n", &[(4, None)]);
    python("d = {1: a, 1.0: b}\nd[1]()\n", &[(4, None)]);
}

#[test]
fn java_does_not_inherit_rust_method_semantics() {
    let report = report("Case.java", "class A { public B unwrap() {return new B();} public void finish() {} }\nclass B { public void finish() {} }\nclass Case { static A make() {return new A();} static void go() {make().unwrap().finish();} }\n");
    let targets: Vec<_> = report
        .call_edges
        .iter()
        .filter(|e| e.callee.ends_with("::finish"))
        .map(|e| e.callee.as_str())
        .collect();
    assert_eq!(targets, vec!["Case.java::B::finish"]);
}

#[test]
fn declared_kotlin_apply_overrides_the_library_shortcut() {
    let report = report("Case.kt", "class A {\n    fun apply(x: Int): B { return B() }\n    fun finish() {}\n}\nclass B {\n    fun finish() {}\n}\nfun make(): A { return A() }\nfun go() {\n    make().apply(1).finish()\n}\n");
    let targets: Vec<_> = report
        .call_edges
        .iter()
        .filter(|e| e.callee.ends_with("::finish"))
        .map(|e| e.callee.as_str())
        .collect();
    assert_eq!(
        targets,
        vec!["Case.kt::B::finish"],
        "edges: {:?}; entities: {:?}",
        report.call_edges,
        report
            .entities
            .iter()
            .map(|e| &e.qualified_name)
            .collect::<Vec<_>>()
    );
}

#[test]
fn punctuation_in_a_literal_is_not_a_member_separator() {
    python(
        "d = {\"a . b\": a, \"a.b\": b}\nd[\"a . b\"]()\nd[\"a.b\"]()\n",
        &[(4, Some("case.py::a")), (5, Some("case.py::b"))],
    );
}

#[test]
fn held_parameters_and_captured_containers_are_not_file_declarations() {
    python(
        "def run(a):\n    d = {\"k\": a}\n    d[\"k\"]()\nrun(b)\n",
        &[(5, None)],
    );
    python("def run():\n    d = {\"k\": a}\n    def mutate():\n        d[\"k\"] = b\n    mutate()\n    d[\"k\"]()\nrun()\n", &[(8, None)]);
}

#[test]
fn nested_reads_with_the_same_start_keep_distinct_spans() {
    let report = report(
        "case.py",
        "def a(): return [b]\ndef b(): pass\nd = {\"k\": a}\nd[\"k\"]()[0]()\n",
    );
    let edges: Vec<_> = report
        .call_edges
        .iter()
        .filter(|e| e.line_number == 4)
        .collect();
    assert_eq!(edges.len(), 2);
    let known: Vec<_> = edges
        .iter()
        .filter(|e| format!("{:?}", e.resolution) == "Some(InTree)")
        .map(|e| e.callee.as_str())
        .collect();
    assert_eq!(known, vec!["case.py::a"]);
}

#[test]
fn macro_chains_use_the_fragment_tree_without_rewriting_literals() {
    let source = r##"macro_rules! run { ($e:expr) => { $e }; }
struct A;
impl A { fn finish(&self) {} }
fn make(_: &str) -> A { A }
fn go() { run!(make(r#"a  b"#)
    .finish()); }
"##;
    let path = std::env::temp_dir().join(format!("muundo-macro-literal-{}.rs", std::process::id()));
    std::fs::write(&path, source).unwrap();
    let parsed = muundo_core::parser::parse_file(&path).unwrap();
    std::fs::remove_file(path).unwrap();
    assert!(
        parsed
            .call_edges
            .iter()
            .any(|e| e.callee == "make(r#\"a  b\"#).finish"),
        "literal changed: {:?}",
        parsed.call_edges
    );
    let report = report("lib.rs", source);
    assert!(
        report
            .call_edges
            .iter()
            .any(|e| e.callee == "lib.rs::A::finish"),
        "receiver lost: {:?}",
        report.call_edges
    );
}

/// A branch is JOINED, not a barrier.
///
/// Both arms writing the same function proves it; arms that disagree prove
/// nothing; and a `with` block runs once, so it is read in order like any other.
#[test]
fn a_branch_is_joined_over_its_arms() {
    // Every path leaves the same function in the slot.
    python(
        "if a:\n    d = {\"k\": a}\nelse:\n    d = {\"k\": a}\nd[\"k\"]()\n",
        &[(7, Some("case.py::a"))],
    );
    // The arms disagree, so nothing is proved.
    python(
        "if a:\n    d = {\"k\": a}\nelse:\n    d = {\"k\": b}\nd[\"k\"]()\n",
        &[(7, None)],
    );
    // No `else`: the path that skips the branch is one of the paths.
    python(
        "d = {\"k\": a}\nif a:\n    d = {\"k\": b}\nd[\"k\"]()\n",
        &[(6, None)],
    );
    // An `elif` agrees with the other two.
    python(
        "if a:\n    d = {\"k\": a}\nelif b:\n    d = {\"k\": a}\nelse:\n    d = {\"k\": a}\nd[\"k\"]()\n",
        &[(9, Some("case.py::a"))],
    );
    // A `with` body runs once.
    python(
        "with a as h:\n    d = {\"k\": b}\n    d[\"k\"]()\n",
        &[(5, Some("case.py::b"))],
    );
}

/// A loop's body is read, and what it writes is unknown on both sides of it.
///
/// The table a loop rewrites on one iteration is what the next iteration's read
/// at the top of the body sees, so a read inside the loop is not proved by an
/// assignment written above it.
#[test]
fn a_loop_forgets_what_its_body_writes() {
    python(
        "d = {\"k\": a}\nfor x in a:\n    d[\"k\"]()\n    d = {\"k\": b}\n",
        &[(5, None)],
    );
    // A loop that writes nothing leaves what was proved before it alone.
    python(
        "d = {\"k\": a}\nfor x in a:\n    d[\"k\"]()\n",
        &[(5, Some("case.py::a"))],
    );
}

#[test]
fn skipped_loop_writes_cannot_supply_a_target() {
    for header in ["for i in []:", "while False:"] {
        python(
            &format!("d = {{\"k\": a}}\n{header}\n    d = {{\"k\": b}}\nd[\"k\"]()\n"),
            &[(6, None)],
        );
    }
}

#[test]
fn exceptions_and_loop_exits_cannot_prove_unexecuted_writes() {
    python(
        "d = {\"k\": a}\ntry:\n    raise ValueError()\n    d = {\"k\": b}\nexcept ValueError:\n    pass\nd[\"k\"]()\n",
        &[(9, None)],
    );
    for exit in ["break", "continue"] {
        python(
            &format!("for i in [0]:\n    d = {{\"k\": a}}\n    {exit}\n    d = {{\"k\": b}}\n    d[\"k\"]()\nd[\"k\"]()\n"),
            &[(7, None), (8, None)],
        );
    }
}

#[test]
fn mutations_and_aliases_in_later_iterations_invalidate_earlier_reads() {
    for effect in ["d.update({\"k\": b})", "mutate(d)", "e = d; e[\"k\"] = b"] {
        python(
            &format!(
                "d = {{\"k\": a}}\nfor i in [0, 1]:\n    d[\"k\"]()\n    {effect}\nd[\"k\"]()\n"
            ),
            &[(5, None), (7, None)],
        );
    }
}

#[test]
fn exception_handlers_do_not_inherit_the_end_of_the_try_body() {
    python(
        "d = {\"k\": a}\ntry:\n    raise ValueError()\n    d = {\"k\": b}\nexcept ValueError:\n    d[\"k\"]()\n",
        &[(8, None)],
    );
}
