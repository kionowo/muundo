//! Phase P4 of the closures plan, for Kotlin, C# and Java: a lambda, an
//! anonymous function and a Kotlin `init {}` block are entities, and the
//! calls written in them are their own. P2 reads the rest: `this` through the
//! class around them, a captured local through the function that binds it.
//! A method reference stays a reference, and an anonymous class keeps the
//! method entities it always had.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A tree of files, analysed.
fn analysed(files: &[(&str, &str)]) -> muundo_core::AnalysisReport {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir: PathBuf = std::env::temp_dir().join(format!(
        "muundo-jvm-closures-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    for (path, body) in files {
        let at = Path::new(&dir).join(path);
        std::fs::create_dir_all(at.parent().expect("a parent")).expect("dir");
        std::fs::write(at, body).expect("write");
    }
    muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir,
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds")
}

/// The edges of one line naming `callee`, with their callers and answers.
fn on(report: &muundo_core::AnalysisReport, line: u32, callee: &str) -> Vec<String> {
    let mut found: Vec<String> = report
        .call_edges
        .iter()
        .filter(|e| e.line_number == line && e.callee.ends_with(callee))
        .map(|e| format!("{} -> {} [{:?}]", e.caller, e.callee, e.resolution))
        .collect();
    found.sort();
    found
}

/// The anonymous entities of a report, by qualified name, with their kind.
fn anonymous(report: &muundo_core::AnalysisReport) -> Vec<(String, muundo_core::EntityKind)> {
    let mut found: Vec<(String, muundo_core::EntityKind)> = report
        .entities
        .iter()
        .filter(|e| e.metadata.get("anonymous") == Some(&serde_json::Value::Bool(true)))
        .map(|e| (e.qualified_name.clone(), e.entity_type.clone()))
        .collect();
    found.sort_by(|a, b| a.0.cmp(&b.0));
    found
}

const JAVA: &str = "class B { void go() {} }
class A {
    void helper() {}
    void outer(boolean a) {
        if (a) { return; }
        B b = new B();
        Runnable f = () -> {
            helper();
            b.go();
            if (a) { return; }
        };
        java.util.function.Consumer<B> g = (B x) -> x.go();
        Runnable r = this::helper;
    }
    void over(int i) { Runnable r = () -> helper(); }
    void over(String s) { Runnable r = () -> helper(); }
}
";

/// A Java lambda in a method is a method of its class, named after the
/// method, with its own calls — `this` is the instance around it, the
/// captured `b` is what `outer` put there — and its own complexity, out of
/// the method's. A method reference makes no entity. Two overloads share
/// one sequence of names, so their lambdas do not collide.
#[test]
fn a_java_lambda_owns_its_calls_and_its_complexity() {
    let report = analysed(&[("A.java", JAVA)]);
    let closure = "A.java::A::outer::<closure#1>";
    assert_eq!(
        on(&report, 8, "helper"),
        vec![format!("{closure} -> A.java::A::helper [Some(InTree)]")]
    );
    assert_eq!(
        on(&report, 9, "go"),
        vec![format!("{closure} -> A.java::B::go [Some(InTree)]")]
    );
    assert_eq!(
        on(&report, 12, "go"),
        vec!["A.java::A::outer::<closure#2> -> A.java::B::go [Some(InTree)]"]
    );
    assert_eq!(
        on(&report, 15, "helper"),
        vec!["A.java::A::over::<closure#1> -> A.java::A::helper [Some(InTree)]"]
    );
    assert_eq!(
        on(&report, 16, "helper"),
        vec!["A.java::A::over::<closure#2> -> A.java::A::helper [Some(InTree)]"]
    );
    let method = muundo_core::EntityKind::Method;
    assert_eq!(
        anonymous(&report),
        [
            (closure.to_string(), method.clone()),
            ("A.java::A::outer::<closure#2>".to_string(), method.clone()),
            ("A.java::A::over::<closure#1>".to_string(), method.clone()),
            ("A.java::A::over::<closure#2>".to_string(), method),
        ]
    );
    let cc = |qn: &str| report.metrics_by_entity[qn].cyclomatic_complexity;
    assert_eq!(
        (
            cc("A.java::A::outer"),
            cc(closure),
            cc("A.java::A::outer::<closure#2>")
        ),
        (2, 2, 1)
    );
}

const KOTLIN: &str = "class B { fun go() {} }
class A {
    fun helper() {}
    fun outer(a: Boolean) {
        val b = B()
        listOf(1).forEach {
            helper()
            b.go()
            if (a) return@forEach
        }
        val g = fun(x: B) { x.go() }
    }
    init {
        helper()
    }
}
";

/// A Kotlin lambda and an anonymous `fun` own their calls; an `init {}`
/// block, which ran as the file's own code, is its class's `<init#1>`, so
/// its bare `helper()` is `A`'s.
#[test]
fn a_kotlin_lambda_and_an_init_block_own_their_calls() {
    let report = analysed(&[("a.kt", KOTLIN)]);
    assert_eq!(
        on(&report, 6, "forEach"),
        vec!["a.kt::A::outer -> forEach [Some(Outside)]"]
    );
    assert_eq!(
        on(&report, 7, "helper"),
        vec!["a.kt::A::outer::<closure#1> -> a.kt::A::helper [Some(InTree)]"]
    );
    assert_eq!(
        on(&report, 8, "go"),
        vec!["a.kt::A::outer::<closure#1> -> a.kt::B::go [Some(InTree)]"]
    );
    assert_eq!(
        on(&report, 11, "go"),
        vec!["a.kt::A::outer::<closure#2> -> a.kt::B::go [Some(InTree)]"]
    );
    assert_eq!(
        on(&report, 14, "helper"),
        vec!["a.kt::A::<init#1> -> a.kt::A::helper [Some(InTree)]"]
    );
    let method = muundo_core::EntityKind::Method;
    assert_eq!(
        anonymous(&report),
        [
            ("a.kt::A::<init#1>".to_string(), method.clone()),
            ("a.kt::A::outer::<closure#1>".to_string(), method.clone()),
            ("a.kt::A::outer::<closure#2>".to_string(), method),
        ]
    );
    let cc = |qn: &str| report.metrics_by_entity[qn].cyclomatic_complexity;
    assert_eq!(
        (cc("a.kt::A::outer"), cc("a.kt::A::outer::<closure#1>")),
        (1, 2)
    );
}

const SHADOWED: &str = "class Store { fun get() = 1 }
class Other { fun get() = 2 }
fun outer() {
    val s = Store()
    val f = { s: Other -> s.get() }
    return f
}
";

/// A lambda's own parameter hides the local of the function around it: the
/// `s` it is passed is no `Store`. A closure outside any class is a function.
#[test]
fn a_kotlin_lambdas_parameter_hides_the_captured_local() {
    let report = analysed(&[("h.kt", SHADOWED)]);
    let edges = on(&report, 5, "get");
    assert_eq!(edges.len(), 1, "{edges:?}");
    assert!(
        edges[0].starts_with("h.kt::outer::<closure#1> -> ") && !edges[0].contains("Store"),
        "{edges:?}"
    );
    assert_eq!(
        anonymous(&report),
        [(
            "h.kt::outer::<closure#1>".to_string(),
            muundo_core::EntityKind::Function
        )]
    );
}

const CSHARP: &str = "class B { public void Go() {} }
class A {
    void Helper() {}
    void Outer(bool a) {
        var b = new B();
        System.Action f = () => { Helper(); b.Go(); };
        System.Action<B> g = delegate (B x) { x.Go(); };
        void Local() { Helper(); }
        System.Action h = () => Local();
    }
}
";

/// A C# lambda and an anonymous `delegate` own their calls; a local
/// function was an entity already, and a lambda calling it reaches it.
#[test]
fn a_csharp_lambda_and_delegate_own_their_calls() {
    let report = analysed(&[("A.cs", CSHARP)]);
    assert_eq!(
        on(&report, 6, "Helper"),
        vec!["A.cs::A::Outer::<closure#1> -> A.cs::A::Helper [Some(InTree)]"]
    );
    assert_eq!(
        on(&report, 6, "Go"),
        vec!["A.cs::A::Outer::<closure#1> -> A.cs::B::Go [Some(InTree)]"]
    );
    assert_eq!(
        on(&report, 7, "Go"),
        vec!["A.cs::A::Outer::<closure#2> -> A.cs::B::Go [Some(InTree)]"]
    );
    assert_eq!(
        on(&report, 8, "Helper"),
        vec!["A.cs::A::Outer::Local -> A.cs::A::Helper [Some(InTree)]"]
    );
    assert_eq!(
        on(&report, 9, "Local"),
        vec!["A.cs::A::Outer::<closure#3> -> A.cs::A::Outer::Local [Some(InTree)]"]
    );
    assert_eq!(anonymous(&report).len(), 3);
}

const ONE_LINE: &str = "class A {
    fun helper() {}
    val a = { 1 }
    val b2 = { x: Boolean -> if (x) 1 else 2 }; init { helper() }
}
";

/// A closure and an `init {}` block on one line take their own
/// complexities: the `if` is the second lambda's, not the block's, ranked
/// first of the blocks — a rank is compared within its own kind.
#[test]
fn a_closure_and_an_init_block_on_one_line_keep_their_own_complexity() {
    let report = analysed(&[("a.kt", ONE_LINE)]);
    let cc = |qn: &str| report.metrics_by_entity[qn].cyclomatic_complexity;
    assert_eq!(
        (cc("a.kt::A::<closure#2>"), cc("a.kt::A::<init#1>")),
        (2, 1)
    );
}

const RECEIVERS: &str = "class B {
    fun helper() {}
}
class A {
    fun helper() {}
    fun recv(b: B) {
        b.apply { this.helper() }
        b.let { this.helper() }
        val ext: B.() -> Unit = { helper() }
        val ext2: B.() -> Unit = { this.helper() }
    }
}
";

/// In a lambda with a receiver, `this` is the receiver: `b.apply {
/// this.helper() }` and a lambda typed `B.() -> Unit` reach `B`'s member.
/// `let` gives `it`, and its `this` is still `A`'s.
#[test]
fn this_in_a_kotlin_lambda_with_a_receiver_is_the_receiver() {
    let report = analysed(&[("a.kt", RECEIVERS)]);
    assert_eq!(
        on(&report, 7, "helper"),
        vec!["a.kt::A::recv::<closure#1> -> a.kt::B::helper [Some(InTree)]"]
    );
    assert_eq!(
        on(&report, 8, "helper"),
        vec!["a.kt::A::recv::<closure#2> -> a.kt::A::helper [Some(InTree)]"]
    );
    assert_eq!(
        on(&report, 9, "helper"),
        vec!["a.kt::A::recv::<closure#3> -> a.kt::B::helper [Some(InTree)]"]
    );
    assert_eq!(
        on(&report, 10, "helper"),
        vec!["a.kt::A::recv::<closure#4> -> a.kt::B::helper [Some(InTree)]"]
    );
}

const ANONYMOUS_CLASS: &str = "class A {
    void run() {}
    void outer() {
        Runnable an = new Runnable() {
            Runnable q = () -> run();
            public void run() { Runnable z = () -> this.run(); }
        };
        Runnable l = () -> this.run();
    }
}
";

/// In a lambda inside a Java anonymous class, `run()` and `this.run()` are
/// the anonymous class's own `run`, `A::outer::run`; outside it, `A`'s.
#[test]
fn a_lambda_in_a_java_anonymous_class_calls_its_members() {
    let report = analysed(&[("A.java", ANONYMOUS_CLASS)]);
    assert_eq!(
        on(&report, 5, "run"),
        vec!["A.java::A::outer::<closure#1> -> A.java::A::outer::run [Some(InTree)]"]
    );
    assert_eq!(
        on(&report, 6, "run"),
        vec!["A.java::A::outer::run::<closure#1> -> A.java::A::outer::run [Some(InTree)]"]
    );
    assert_eq!(
        on(&report, 8, "run"),
        vec!["A.java::A::outer::<closure#2> -> A.java::A::run [Some(InTree)]"]
    );
}

const COMPANION: &str = "class C {
    companion object {
        init { println() }
    }
    init { println() }
}
";

/// A companion's `init {}` runs once for the class, not with each instance:
/// it is ranked under the companion, apart from the instance's blocks.
#[test]
fn a_companions_init_block_is_the_companions() {
    let report = analysed(&[("c.kt", COMPANION)]);
    let names: Vec<String> = anonymous(&report).into_iter().map(|(qn, _)| qn).collect();
    assert_eq!(names, ["c.kt::C::<init#1>", "c.kt::C::Companion::<init#1>"]);
}

const STATE: &str = "class S {
    void handle(javax.servlet.http.HttpServletRequest request) {
        Runnable r = () -> request.setAttribute(\"tenant\", 1);
    }
}
";

/// A state flow written in a lambda is the lambda's, as its calls are.
#[test]
fn a_java_state_flow_in_a_lambda_is_the_lambdas() {
    let report = analysed(&[("S.java", STATE)]);
    let around: Vec<&str> = report
        .state_flow_points
        .iter()
        .map(|p| p.enclosing_function.as_str())
        .collect();
    assert_eq!(around, ["S.java::S::handle::<closure#1>"]);
}
