//! A language defined in another crate is read like a built-in one.
//!
//! Its own test binary, because the registry is set once per process: the
//! suite's other tests analyse with no module registered, and must keep doing
//! so.
//!
//! `testlang` reads Python's grammar under another name and the extension
//! `.tlx`, so the hook is tested end to end with no grammar of its own. It
//! rewrites a file before its grammar reads it as a fixed-form Fortran module
//! would: a line opening with `*` is a comment, written `#` in place.
//! `maplang` reads the same files under `.tlm` through rewrites of another
//! length, each with its position map: fixed form read as free form, and a
//! fragment wrapped in its unit.

use muundo_core::languages::{
    self, call_edge, entity, qualified_name, ExtractInput, FileFacts, LanguageModule, PositionMap,
    Prepared, RegistrationError,
};
use muundo_core::metrics::cyclomatic::count_decisions;
use muundo_core::verify::{verify, VerifyLimits};
use muundo_core::{
    analyze, AnalyzeOptions, CallResolution, CancellationToken, Dependency, DependencyStrength,
    DependencyType, EntityKind, Language,
};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Once;

/// Whether `?` lines are code: the define set a Delphi module reads `{$IFDEF}`
/// under, changed between two analyses of the same bytes.
static DEFINED: AtomicBool = AtomicBool::new(false);

/// The test module: functions, calls, imports and complexity, read from a
/// Python tree.
struct TestLang;

impl LanguageModule for TestLang {
    fn name(&self) -> &'static str {
        "testlang"
    }
    fn extensions(&self) -> &'static [&'static str] {
        &["tlx"]
    }
    fn grammar(&self) -> languages::tree_sitter::Language {
        tree_sitter_python::LANGUAGE.into()
    }
    fn version(&self) -> &'static str {
        "1.0.0+test"
    }
    fn grammar_version(&self) -> &'static str {
        "0.0.0-test"
    }
    fn extract(&self, input: &ExtractInput<'_>, out: &mut FileFacts) {
        let mut stack = vec![input.tree.root_node()];
        while let Some(node) = stack.pop() {
            read_node(node, input, out);
            let mut cursor = node.walk();
            stack.extend(node.children(&mut cursor));
        }
    }
    fn prepare(&self, source: &str, _file_path: &str) -> Option<String> {
        // Two rewrites that move positions, which the engine refuses.
        if source.contains("@grow") {
            return Some(format!("{source} "));
        }
        if source.contains("@join") {
            return Some(source.replacen('\n', " ", 1));
        }
        let rewritten: String = source.split_inclusive('\n').map(rewritten_line).collect();
        Some(rewritten)
    }
}

/// One line as the grammar reads it: `*` opens a comment; `?` opens code
/// while `DEFINED`, a comment otherwise.
fn rewritten_line(line: &str) -> String {
    if let Some(rest) = line.strip_prefix('*') {
        return format!("#{rest}");
    }
    match line.strip_prefix('?') {
        Some(rest) if DEFINED.load(Ordering::SeqCst) => format!(" {rest}"),
        Some(rest) => format!("#{rest}"),
        None => line.to_string(),
    }
}

/// One node's fact, if it holds one.
fn read_node(node: tree_sitter::Node, input: &ExtractInput<'_>, out: &mut FileFacts) {
    let text = |n: tree_sitter::Node| input.source[n.byte_range()].to_string();
    match node.kind() {
        "function_definition" => {
            let name = text(node.child_by_field_name("name").unwrap());
            let qname = qualified_name(input.file_path, None, &name);
            let complexity = count_decisions(
                node,
                input.source,
                &["if_statement"],
                &["function_definition"],
            );
            out.cyclomatic.insert(qname.clone(), complexity);
            let mut declared = entity(
                name,
                qname,
                EntityKind::Function,
                input.file_path,
                node,
                input.original,
            );
            declared.documented = Some(false);
            // `program_rates` is offered to the tree as `RATES`, as a COBOL
            // program is under its PROGRAM-ID.
            if let Some(program) = declared.name.strip_prefix("program_") {
                out.export(program.to_uppercase(), declared.qualified_name.clone());
            }
            // A method is offered on its class, as a Delphi method is.
            if let Some(class) = enclosing_class(node, input) {
                out.export_member(
                    class,
                    declared.name.clone(),
                    declared.qualified_name.clone(),
                );
            }
            out.entities.push(declared);
        }
        "class_definition" => {
            let name = text(node.child_by_field_name("name").unwrap());
            let parents: Vec<String> = node
                .child_by_field_name("superclasses")
                .map(|list| {
                    let mut cursor = list.walk();
                    list.named_children(&mut cursor).map(text).collect()
                })
                .unwrap_or_default();
            out.export_type(name, parents);
        }
        "call" => {
            let callee = text(node.child_by_field_name("function").unwrap());
            let caller = enclosing_function(node, input);
            let edge = call_edge(caller, callee, input.file_path, node);
            if let Some((class, method)) = member_call(node, input) {
                // `member("A", "m")` calls `m` on an `A`, as Delphi's `a.m`.
                out.link_member_call(edge, class, method);
            } else if let Some(program) = linked_program(node, input) {
                // `call("RATES")` names a program, as COBOL's `CALL "RATES"`.
                let mut edge = edge;
                edge.callee = program.clone();
                out.link_call(edge, program);
            } else {
                out.call_edges.push(edge);
            }
        }
        "import_statement" => {
            let module = text(node.named_child(0).unwrap());
            out.dependencies.push(Dependency::declared(
                input.file_path,
                module,
                DependencyType::Imports,
                DependencyStrength::Strong,
            ));
        }
        _ => {}
    }
}

/// The program a `call("NAME")` names.
fn linked_program(node: tree_sitter::Node, input: &ExtractInput<'_>) -> Option<String> {
    let function = node.child_by_field_name("function")?;
    let argument = node.child_by_field_name("arguments")?.named_child(0)?;
    (&input.source[function.byte_range()] == "call" && argument.kind() == "string").then(|| {
        input.source[argument.byte_range()]
            .trim_matches('"')
            .to_string()
    })
}

/// The type and the member a `member("Type", "name")` names.
fn member_call(node: tree_sitter::Node, input: &ExtractInput<'_>) -> Option<(String, String)> {
    let function = node.child_by_field_name("function")?;
    let arguments = node.child_by_field_name("arguments")?;
    let string = |i| {
        let n = arguments.named_child(i)?;
        (n.kind() == "string").then(|| input.source[n.byte_range()].trim_matches('"').to_string())
    };
    if &input.source[function.byte_range()] != "member" {
        return None;
    }
    Some((string(0)?, string(1)?))
}

/// The class a function is a method of.
fn enclosing_class(node: tree_sitter::Node, input: &ExtractInput<'_>) -> Option<String> {
    let class = node.parent()?.parent()?;
    (class.kind() == "class_definition")
        .then(|| input.source[class.child_by_field_name("name").unwrap().byte_range()].to_string())
}

/// The qualified name of the function `node` sits in, or the file's module.
fn enclosing_function(node: tree_sitter::Node, input: &ExtractInput<'_>) -> String {
    let mut up = node.parent();
    while let Some(n) = up {
        if n.kind() == "function_definition" {
            let name = &input.source[n.child_by_field_name("name").unwrap().byte_range()];
            return qualified_name(input.file_path, None, name);
        }
        up = n.parent();
    }
    format!("{}::<module>", input.file_path)
}

/// `maplang`: `testlang`'s extractor, under the extension `.tlm`, with
/// rewrites of another length, each with its position map.
struct MapLang;

impl LanguageModule for MapLang {
    fn name(&self) -> &'static str {
        "maplang"
    }
    fn extensions(&self) -> &'static [&'static str] {
        &["tlm"]
    }
    fn grammar(&self) -> languages::tree_sitter::Language {
        tree_sitter_python::LANGUAGE.into()
    }
    fn version(&self) -> &'static str {
        "1.0.0+map"
    }
    fn grammar_version(&self) -> &'static str {
        "0.0.0-test"
    }
    fn extract(&self, input: &ExtractInput<'_>, out: &mut FileFacts) {
        TestLang.extract(input, out);
    }
    fn prepare_mapped(&self, source: &str, _file_path: &str) -> Option<Prepared> {
        let first = source.lines().next().unwrap_or_default();
        let grown = || format!("{source}  ");
        match first {
            "# @free" => Some(free_form(source)),
            "# @frag" => Some(wrapped(source)),
            "# @inline" => Some(inline_head(source)),
            "# @indent" => Some(indented(source)),
            // Two maps the engine refuses: back in the file, past its end.
            "# @back" => Some(Prepared::mapped(
                grown(),
                PositionMap::new().copied(0, 4).copied(4, 0).clone(),
            )),
            "# @beyond" => Some(Prepared::mapped(
                grown(),
                PositionMap::new().copied(0, 0).clone(),
            )),
            _ => None,
        }
    }
}

/// Fixed form read as free form, as a Fortran module would: a line whose
/// sixth column is `&` continues the line before, which gets ` \` — the
/// free-form ` &` — at its end, and the `&` is blanked; past column 72 is
/// dropped.
fn free_form(source: &str) -> Prepared {
    let lines: Vec<&str> = source.split_inclusive('\n').collect();
    let continues = |i: usize| {
        lines
            .get(i)
            .is_some_and(|l| l.as_bytes().get(5) == Some(&b'&'))
    };
    let (mut text, mut map, mut at) = (String::new(), PositionMap::new(), 0);
    for (i, line) in lines.iter().enumerate() {
        let body = line.strip_suffix('\n').unwrap_or(line);
        let kept = &body[..body.len().min(72)];
        if !kept.is_empty() {
            map.copied(text.len(), at);
        }
        if continues(i) {
            text.push_str(&format!("{} {}", &kept[..5], &kept[6..]));
        } else {
            text.push_str(kept);
        }
        if continues(i + 1) {
            map.inserted(text.len());
            text.push_str(" \\");
        }
        if body.len() < line.len() {
            map.copied(text.len(), at + body.len());
            text.push('\n');
        }
        at += line.len();
    }
    Prepared::mapped(text, map)
}

/// A fragment read inside the unit it belongs to, with a function and a call
/// of the wrapper's own before and after it.
fn wrapped(source: &str) -> Prepared {
    let head = "def m__frag():\n    m__inner()\n\n";
    let tail = "\ndef m__end():\n    m__inner()\n";
    let mut map = PositionMap::new();
    map.inserted(0)
        .copied(head.len(), 0)
        .inserted(head.len() + source.len());
    Prepared::mapped(format!("{head}{source}{tail}"), map)
}

/// A function of the rewrite's own, written before the file's first line on
/// that same line.
fn inline_head(source: &str) -> Prepared {
    let head = "def m__w(): m__inner(); ";
    let mut map = PositionMap::new();
    map.inserted(0).copied(head.len(), 0);
    Prepared::mapped(format!("{head}{source}"), map)
}

/// The file indented into the body of a function of the rewrite's own,
/// which therefore encloses every call the file makes.
fn indented(source: &str) -> Prepared {
    let mut text = String::from("def m__frag():\n");
    let mut map = PositionMap::new();
    map.inserted(0);
    let mut at = 0;
    for line in source.split_inclusive('\n') {
        map.inserted(text.len());
        text.push_str("    ");
        map.copied(text.len(), at);
        text.push_str(line);
        at += line.len();
    }
    Prepared::mapped(text, map)
}

/// Register `testlang` and `maplang` once for this process.
fn registered() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        languages::register(vec![Box::new(TestLang), Box::new(MapLang)])
            .expect("testlang and maplang register")
    });
}

/// A tree with two `testlang` files and a Python one, that belongs to exactly
/// this call.
fn tree(tag: &str) -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-language-module-{tag}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("a.tlx"),
        "import b\nimport e\n\ndef f():\n    g()\n    h()\n    k()\n    dup()\n\ndef g(x):\n    if x:\n        pass\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("b.tlx"),
        "def h():\n    pass\n\ndef dup():\n    pass\n",
    )
    .unwrap();
    // Declares `k`, and `a` does not import it.
    std::fs::write(dir.join("d.tlx"), "def k():\n    pass\n").unwrap();
    std::fs::write(dir.join("e.tlx"), "def dup():\n    pass\n").unwrap();
    std::fs::write(dir.join("c.py"), "def p():\n    pass\n").unwrap();
    dir
}

/// Analyse `root` with the defaults and `languages`.
fn analysed(root: &Path, languages: &[&str]) -> muundo_core::AnalysisReport {
    analyze(&AnalyzeOptions {
        root: root.to_path_buf(),
        languages: languages.iter().map(|l| l.to_string()).collect(),
        ..AnalyzeOptions::default()
    })
    .expect("the tree is analysed")
}

#[test]
fn a_module_language_is_discovered_parsed_resolved_and_measured() {
    registered();
    assert_eq!(
        languages::register(vec![Box::new(TestLang)]),
        Err(RegistrationError::TooLate),
        "the registry is set once",
    );
    assert!(Language::supported_names().contains(&"testlang"));
    let root = tree("read");
    let report = analysed(&root, &[]);
    assert!(report.is_complete(), "{:?}", report.skipped_files);

    let names: Vec<&str> = report
        .entities
        .iter()
        .map(|e| e.qualified_name.as_str())
        .collect();
    for expected in ["a.tlx::f", "a.tlx::g", "b.tlx::h", "d.tlx::k", "c.py::p"] {
        assert!(names.contains(&expected), "{expected} in {names:?}");
    }
    let call = report
        .call_edges
        .iter()
        .find(|e| e.caller == "a.tlx::f" && e.callee.ends_with('g'))
        .expect("f calls g");
    assert_eq!(call.resolution, Some(CallResolution::InTree), "{call:?}");
    assert_eq!(
        report.metrics_by_entity["a.tlx::g"].cyclomatic_complexity,
        2
    );
    assert_eq!(
        report.metrics_by_entity["a.tlx::f"].cyclomatic_complexity,
        1
    );

    let import = report
        .dependencies
        .iter()
        .find(|d| d.source == "a.tlx" && d.target == "b")
        .expect("a imports b");
    assert_eq!(
        import.resolved_target.as_deref(),
        Some("b.tlx"),
        "by the one file named b"
    );
    // A bare call reaches another file only through an import of it.
    let from_f = |name: &str| {
        report
            .call_edges
            .iter()
            .find(|e| e.caller == "a.tlx::f" && e.callee.rsplit("::").next() == Some(name))
            .unwrap_or_else(|| panic!("f calls {name}"))
    };
    let imported = from_f("h");
    assert_eq!(
        imported.resolution,
        Some(CallResolution::InTree),
        "{imported:?}"
    );
    assert_eq!(imported.callee, "b.tlx::h");
    for open in ["k", "dup"] {
        // `k`'s file is not imported; `dup` is declared by both imported files.
        let call = from_f(open);
        assert_eq!(
            call.resolution,
            Some(CallResolution::Undetermined),
            "{call:?}"
        );
    }
    let selected = analysed(&root, &["testlang"]);
    assert!(
        selected
            .entities
            .iter()
            .all(|e| e.file_path.ends_with(".tlx")),
        "--languages testlang reads only its files",
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_report_names_the_module_that_read_it_and_verifies_only_with_it() {
    registered();
    let root = tree("verify");
    let report = analysed(&root, &[]);
    let provenance = &report.analyzer_provenance;
    assert_eq!(
        provenance
            .language_modules
            .get("testlang")
            .map(String::as_str),
        Some("1.0.0+test")
    );
    assert_eq!(
        provenance
            .grammar_versions
            .get("testlang")
            .map(String::as_str),
        Some("0.0.0-test")
    );

    let mut without = report.clone();
    without.analyzer_provenance.language_modules.clear();
    assert_ne!(
        muundo_core::snapshot::snapshot_id(&report),
        muundo_core::snapshot::snapshot_id(&without),
        "the module is part of what made the report",
    );

    let check = |report: &muundo_core::AnalysisReport| {
        verify(
            report,
            &root,
            None,
            VerifyLimits::default(),
            &CancellationToken::new(),
        )
        .expect("the report is verifiable")
    };
    let verdict = check(&report);
    assert!(
        verdict.verified,
        "{:?} {:?}",
        verdict.reproduction, verdict.divergent_fields
    );
    assert_eq!(verdict.reproduction.state, "matched");

    let mut other_build = report.clone();
    other_build
        .analyzer_provenance
        .language_modules
        .insert("testlang".into(), "2.0.0".into());
    // As another build would have written it: its id is its own inputs'.
    other_build.snapshot_id = Some(muundo_core::snapshot::snapshot_id(&other_build));
    let verdict = check(&other_build);
    assert!(!verdict.verified);
    assert_eq!(verdict.reproduction.state, "not_attempted");
    assert_eq!(verdict.reproduction.reason, "language_modules_differ");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_linked_call_is_decided_by_the_exports_of_its_symbol_alone() {
    registered();
    let root = std::env::temp_dir().join(format!(
        "muundo-language-module-link-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    // No import anywhere: a linked call does not need one.
    std::fs::write(
        root.join("main.tlx"),
        "def f():\n    call(\"RATES\")\n    call(\"DUP\")\n    call(\"NOWHERE\")\n",
    )
    .unwrap();
    std::fs::write(root.join("p1.tlx"), "def program_rates():\n    pass\n").unwrap();
    std::fs::write(root.join("p2.tlx"), "def program_dup():\n    pass\n").unwrap();
    std::fs::write(root.join("p3.tlx"), "def program_dup():\n    pass\n").unwrap();
    let report = analysed(&root, &[]);
    let line = |n: u32| {
        report
            .call_edges
            .iter()
            .find(|e| e.file_path == "main.tlx" && e.line_number == n)
            .unwrap_or_else(|| panic!("a call on line {n}"))
    };
    let rates = line(2);
    assert_eq!(rates.callee, "p1.tlx::program_rates", "{rates:?}");
    assert_eq!(rates.resolution, Some(CallResolution::InTree));
    assert_eq!(rates.placed_by.map(|p| p.code()), Some("linked"));
    assert_eq!(rates.wrote.as_deref(), Some("RATES"));
    let dup = line(3);
    assert_eq!(
        dup.resolution,
        Some(CallResolution::Undetermined),
        "two exports: {dup:?}"
    );
    let nowhere = line(4);
    assert_eq!(
        nowhere.resolution,
        Some(CallResolution::Outside),
        "{nowhere:?}"
    );
    assert_eq!(nowhere.callee, "NOWHERE");

    let verdict = verify(
        &report,
        &root,
        None,
        VerifyLimits::default(),
        &CancellationToken::new(),
    )
    .expect("the report is verifiable");
    assert!(
        verdict.verified,
        "{:?} {:?}",
        verdict.reproduction, verdict.divergent_fields
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_member_call_is_looked_up_on_the_type_then_on_its_parents() {
    registered();
    let root = std::env::temp_dir().join(format!(
        "muundo-language-module-member-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    // `A` extends `B`, which extends `Ext`, a type the tree does not hold.
    // `D` is declared twice with the same method; `X` and `Y` extend each
    // other. No import anywhere: a member call does not need one.
    std::fs::write(
        root.join("main.tlx"),
        concat!(
            "def f():\n",
            "    member(\"A\", \"own\")\n",
            "    member(\"A\", \"area\")\n",
            "    member(\"A\", \"nothing\")\n",
            "    member(\"Ext\", \"x\")\n",
            "    member(\"D\", \"both\")\n",
            "    member(\"X\", \"q\")\n",
            "    member(\"C\", \"area\")\n",
        ),
    )
    .unwrap();
    std::fs::write(
        root.join("a.tlx"),
        "class A(B):\n    def own(self):\n        pass\n",
    )
    .unwrap();
    std::fs::write(
        root.join("b.tlx"),
        "class B(Ext):\n    def area(self):\n        pass\n",
    )
    .unwrap();
    // `C` extends `A` and overrides nothing: `area` is two generations up.
    std::fs::write(root.join("c.tlx"), "class C(A):\n    pass\n").unwrap();
    std::fs::write(
        root.join("d1.tlx"),
        "class D:\n    def both(self):\n        pass\n",
    )
    .unwrap();
    std::fs::write(
        root.join("d2.tlx"),
        "class D:\n    def both(self):\n        pass\n",
    )
    .unwrap();
    std::fs::write(
        root.join("x.tlx"),
        "class X(Y):\n    pass\n\nclass Y(X):\n    pass\n",
    )
    .unwrap();
    let report = analysed(&root, &[]);
    let line = |n: u32| {
        report
            .call_edges
            .iter()
            .find(|e| e.file_path == "main.tlx" && e.line_number == n)
            .unwrap_or_else(|| panic!("a call on line {n}"))
    };
    let placed = |n: u32, callee: &str| {
        let edge = line(n);
        assert_eq!(edge.callee, callee, "line {n}: {edge:?}");
        assert_eq!(edge.resolution, Some(CallResolution::InTree), "line {n}");
        assert_eq!(edge.placed_by.map(|p| p.code()), Some("linked"), "line {n}");
        assert_eq!(edge.wrote, None, "line {n}");
    };
    placed(2, "a.tlx::own");
    placed(3, "b.tlx::area");
    placed(8, "b.tlx::area");
    for (n, why) in [
        (4, "no generation offers it"),
        (5, "a type the tree does not hold"),
        (7, "parents that loop"),
    ] {
        let edge = line(n);
        assert_eq!(
            edge.resolution,
            Some(CallResolution::Outside),
            "{why}: {edge:?}"
        );
        assert_eq!(edge.callee, "member", "{why}: the written callee is kept");
    }
    assert_eq!(
        line(6).resolution,
        Some(CallResolution::Undetermined),
        "two members in one generation: {:?}",
        line(6)
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// A fresh, empty directory that belongs to exactly this call.
fn empty_tree(tag: &str) -> PathBuf {
    static EMPTY: AtomicU32 = AtomicU32::new(0);
    let root = std::env::temp_dir().join(format!(
        "muundo-language-module-empty-{tag}-{}-{}",
        std::process::id(),
        EMPTY.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

#[test]
fn a_module_rewrites_a_file_in_place_before_its_grammar_reads_it() {
    registered();
    let root = empty_tree("prepare");
    // As written, `* …` is not Python: the grammar would recover from it and
    // the file would be read in part.
    let fixed =
        "def f():\n* a comment only the rewrite reads as one\n    g()\n\ndef g():\n    pass\n";
    std::fs::write(root.join("fixed.tlx"), fixed).unwrap();
    std::fs::write(root.join("grow.tlx"), "# @grow\ndef h():\n    pass\n").unwrap();
    std::fs::write(root.join("join.tlx"), "# @join\ndef j():\n    pass\n").unwrap();
    let report = analysed(&root, &[]);

    let f = report
        .entities
        .iter()
        .find(|e| e.qualified_name == "fixed.tlx::f")
        .expect("f is read");
    assert_eq!((f.line_number, f.end_line), (1, Some(3)), "{f:?}");
    let snippet = f.source_snippet.as_deref().unwrap_or_default();
    assert!(
        snippet.contains("* a comment"),
        "the snippet is the file's own text: {snippet:?}"
    );
    let call = report
        .call_edges
        .iter()
        .find(|e| e.caller == "fixed.tlx::f")
        .expect("f calls g");
    assert_eq!((call.line_number, call.column), (3, Some(5)), "{call:?}");
    assert_eq!(call.resolution, Some(CallResolution::InTree), "{call:?}");
    assert_eq!(
        report.file_hashes["fixed.tlx"],
        blake3::hash(fixed.as_bytes()).to_hex().to_string(),
        "the file keeps its own bytes"
    );
    assert!(
        report
            .partial_analysis
            .iter()
            .all(|n| n.file.as_deref() != Some("fixed.tlx")),
        "a rewritten file is not read in part: {:?}",
        report.partial_analysis
    );
    assert!(report.skipped_files.iter().all(|s| s.path != "fixed.tlx"));

    for (file, why) in [
        ("grow.tlx", "changed its length"),
        ("join.tlx", "moved a line break"),
    ] {
        let skipped = report
            .skipped_files
            .iter()
            .find(|s| s.path == file)
            .unwrap_or_else(|| panic!("{file} is refused: {:?}", report.skipped_files));
        assert_eq!(skipped.reason_code.map(|c| c.code()), Some("parse_error"));
        assert!(
            skipped.reason.contains("language module 'testlang'") && skipped.reason.contains(why),
            "{}",
            skipped.reason
        );
    }
    let verdict = verify(
        &report,
        &root,
        None,
        VerifyLimits::default(),
        &CancellationToken::new(),
    )
    .expect("the report is verifiable");
    assert!(
        verdict.verified,
        "{:?} {:?}",
        verdict.reproduction, verdict.divergent_fields
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// The entity `name` of `report`.
fn placed<'r>(report: &'r muundo_core::AnalysisReport, name: &str) -> &'r muundo_core::Entity {
    report
        .entities
        .iter()
        .find(|e| e.qualified_name == name)
        .unwrap_or_else(|| panic!("{name} is read: {:?}", report.skipped_files))
}

/// The line and column of the call `caller` makes to `callee`.
fn call_at(report: &muundo_core::AnalysisReport, caller: &str, callee: &str) -> (u32, Option<u32>) {
    let edge = report
        .call_edges
        .iter()
        .find(|e| e.caller == caller && e.callee.rsplit("::").next() == Some(callee))
        .unwrap_or_else(|| panic!("{caller} calls {callee}"));
    (edge.line_number, edge.column)
}

/// A fixed-form file: `&` in column 6 continues line 3, and lines 3, 5 and 7
/// run past column 72.
fn fixed_form() -> String {
    [
        "# @free".to_string(),
        "def f():".to_string(),
        format!("{:<72}JUNK", "    y = g(1) +"),
        "     &k(2)".to_string(),
        format!("{:<72}JUNK(", "    h()"),
        "def g(a):".to_string(),
        format!("{:<72}trailing junk )))", "    return a"),
        "def k(b):".to_string(),
        "    h()".to_string(),
        String::new(),
        "def h():".to_string(),
        "    pass".to_string(),
        String::new(),
    ]
    .join("\n")
}

#[test]
fn a_rewrite_of_another_length_comes_back_to_the_file_through_its_map() {
    registered();
    let root = empty_tree("mapped");
    let cache_dir = empty_tree("mapped-cache");
    std::fs::write(root.join("free.tlm"), fixed_form()).unwrap();
    std::fs::write(
        root.join("frag.tlm"),
        "# @frag\ndef f():\n    g()\n\ndef g():\n    pass\n",
    )
    .unwrap();
    std::fs::write(root.join("inl.tlm"), "# @inline\ndef f():\n    pass\n").unwrap();
    std::fs::write(root.join("ind.tlm"), "# @indent\ng()\n").unwrap();
    std::fs::write(root.join("back.tlm"), "# @back\ndef b():\n    pass\n").unwrap();
    std::fs::write(root.join("beyond.tlm"), "# @beyond\ndef b():\n    pass\n").unwrap();
    let cache = muundo_core::ParseCache::open(&cache_dir).expect("the cache opens");
    let analysed = || {
        muundo_core::analyze_with_parse_cache(
            &AnalyzeOptions {
                root: root.clone(),
                ..AnalyzeOptions::default()
            },
            &CancellationToken::new(),
            Some(&cache),
        )
        .expect("the tree is analysed")
    };
    let report = analysed();
    assert!(
        report.partial_analysis.iter().all(|n| n.file.is_none()),
        "the rewrites parse whole: {:?}",
        report.partial_analysis
    );

    // Fixed form: ` \` added mid-file, columns past 72 removed.
    let span = |name: &str| {
        let e = placed(&report, name);
        (e.line_number, e.end_line)
    };
    assert_eq!(span("free.tlm::f"), (2, Some(5)));
    assert_eq!(span("free.tlm::g"), (6, Some(7)));
    assert_eq!(span("free.tlm::k"), (8, Some(9)));
    assert_eq!(span("free.tlm::h"), (11, Some(12)));
    assert_eq!(call_at(&report, "free.tlm::f", "g"), (3, Some(9)));
    assert_eq!(call_at(&report, "free.tlm::f", "k"), (4, Some(7)));
    assert_eq!(call_at(&report, "free.tlm::f", "h"), (5, Some(5)));
    assert_eq!(call_at(&report, "free.tlm::k", "h"), (9, Some(5)));
    let snippet = placed(&report, "free.tlm::f")
        .source_snippet
        .clone()
        .unwrap_or_default();
    assert!(
        snippet.starts_with("def f():\n") && snippet.contains("JUNK\n     &k(2)\n"),
        "the file's own text, what was cut inside it included: {snippet:?}"
    );
    assert!(snippet.ends_with("    h()"), "{snippet:?}");
    let source = fixed_form();
    assert_eq!(
        placed(&report, "free.tlm::k").content_digest,
        Some(
            blake3::hash("def k(b):\n    h()".as_bytes())
                .to_hex()
                .to_string()
        ),
        "the digest of what the file wrote"
    );
    assert_eq!(
        report.file_hashes["free.tlm"],
        blake3::hash(source.as_bytes()).to_hex().to_string()
    );

    // The wrapper: the fragment's positions unchanged, the wrapper's dropped.
    assert_eq!(placed(&report, "frag.tlm::f").line_number, 2);
    assert_eq!(placed(&report, "frag.tlm::g").end_line, Some(6));
    assert_eq!(call_at(&report, "frag.tlm::f", "g"), (3, Some(5)));
    for gone in ["frag.tlm::m__frag", "frag.tlm::m__end"] {
        assert!(report.entities.iter().all(|e| e.qualified_name != gone));
        assert!(!report.metrics_by_entity.contains_key(gone), "{gone}");
    }
    assert!(
        report
            .call_edges
            .iter()
            .all(|e| !e.callee.ends_with("m__inner")),
        "the wrapper's calls are not the file's"
    );
    // A function the rewrite wrote on the file's first line is not the
    // file's, though the line is.
    assert!(report
        .entities
        .iter()
        .all(|e| e.qualified_name != "inl.tlm::m__w"));
    assert_eq!(placed(&report, "inl.tlm::f").line_number, 2);
    // A call of the file inside a dropped wrapper function belongs to the
    // file's module, and no edge names a caller the report does not hold.
    assert_eq!(call_at(&report, "ind.tlm::<module>", "g"), (2, Some(1)));
    for edge in &report.call_edges {
        let module = format!("{}::<module>", edge.file_path);
        assert!(
            edge.caller == module
                || report
                    .entities
                    .iter()
                    .any(|e| e.qualified_name == edge.caller),
            "an orphan caller: {edge:?}"
        );
    }

    for (file, why) in [
        ("back.tlm", "goes back in the file"),
        ("beyond.tlm", "reaching byte"),
    ] {
        let skipped = report
            .skipped_files
            .iter()
            .find(|s| s.path == file)
            .unwrap_or_else(|| panic!("{file} is refused: {:?}", report.skipped_files));
        assert_eq!(skipped.reason_code.map(|c| c.code()), Some("parse_error"));
        assert!(
            skipped.reason.contains("language module 'maplang'") && skipped.reason.contains(why),
            "{}",
            skipped.reason
        );
    }

    // Read back from the cache, and verified: the same facts.
    let again = analysed();
    assert!(cache.reused() > 0, "the mapped files were kept");
    let facts = |r: &muundo_core::AnalysisReport| format!("{:?} {:?}", r.entities, r.call_edges);
    assert_eq!(facts(&again), facts(&report));
    let verdict = verify(
        &report,
        &root,
        None,
        VerifyLimits::default(),
        &CancellationToken::new(),
    )
    .expect("the report is verifiable");
    assert!(
        verdict.verified,
        "{:?} {:?}",
        verdict.reproduction, verdict.divergent_fields
    );
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&cache_dir);
}

#[test]
fn the_parse_cache_keeps_two_rewrites_of_the_same_bytes_apart() {
    registered();
    let root = empty_tree("prepare-cache");
    let cache_dir = empty_tree("prepare-cache-store");
    std::fs::write(
        root.join("cond.tlx"),
        "def f():\n?   h()\n    pass\n\ndef h():\n    pass\n",
    )
    .unwrap();
    let cache = muundo_core::ParseCache::open(&cache_dir).expect("the cache opens");
    let calls_h = |defined: bool| {
        DEFINED.store(defined, Ordering::SeqCst);
        let report = muundo_core::analyze_with_parse_cache(
            &AnalyzeOptions {
                root: root.clone(),
                ..AnalyzeOptions::default()
            },
            &CancellationToken::new(),
            Some(&cache),
        )
        .expect("the tree is analysed");
        report
            .call_edges
            .iter()
            .any(|e| e.caller == "cond.tlx::f" && e.callee.ends_with('h'))
    };
    assert!(!calls_h(false), "the `?` line is a comment");
    assert!(calls_h(true), "the same bytes, rewritten another way");
    assert!(!calls_h(false), "and back, read from the cache");
    assert!(
        cache.reused() > 0,
        "the first rewrite was kept and read back"
    );
    DEFINED.store(false, Ordering::SeqCst);
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&cache_dir);
}
