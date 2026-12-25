//! `new Thing()` is a call, and every language that spells it with a keyword
//! used to lose it.
//!
//! Python and Rust have always had the edge, because neither has a `new`
//! keyword: `Thing()` and `Thing::new()` are ordinary calls. TypeScript,
//! JavaScript, Java, C# and C++ write `new Thing()`, and that reached only
//! `argument_flows` — a place nothing downstream reads as a call. A tree that
//! constructs its collaborators and calls nothing else had an empty call
//! graph, and reachability, fan-out and impact analysis all missed the one
//! edge that says which class a file depends on.
//!
//! Found by measuring ky against the TypeScript compiler: 933 of its 10 536
//! call sites were constructions, and muundo produced no edge at any of them.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-ctor-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

#[test]
fn seven_languages_name_the_type_they_construct() {
    let dir = scratch();
    for (name, source) in [
        (
            "A.java",
            "class Thing { int run() { return 1; } }\n\
             public class A { int go() { Thing t = new Thing(); return t.run(); } }\n",
        ),
        (
            "b.cs",
            "namespace N;\npublic class Thing { public int Run() { return 1; } }\n\
             public class B { public int Go() { var t = new Thing(); return t.Run(); } }\n",
        ),
        (
            "c.cpp",
            "struct Thing { int run() { return 1; } };\n\
             int go() { Thing* t = new Thing(); return t->run(); }\n",
        ),
        (
            "d.py",
            "class Thing:\n    pass\n\n\ndef go():\n    return Thing()\n",
        ),
        (
            "e.rs",
            "pub struct Thing;\nimpl Thing { pub fn new() -> Self { Thing } }\n\
             pub fn go() -> Thing { Thing::new() }\n",
        ),
        (
            "f.ts",
            "export class Thing { run(): number { return 1; } }\n\
             export function go(): number { return new Thing().run(); }\n",
        ),
        (
            "g.js",
            "export class Thing { run() { return 1; } }\n\
             export function go() { return new Thing().run(); }\n",
        ),
    ] {
        std::fs::write(dir.join(name), source).expect("write");
    }

    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");

    for file in ["A.java", "b.cs", "c.cpp", "d.py", "e.rs", "f.ts", "g.js"] {
        let built = report.call_edges.iter().any(|e| {
            e.file_path == file
                && e.callee.starts_with(file)
                && e.callee.contains("Thing")
                && e.resolution == Some(muundo_core::models::CallResolution::InTree)
        });
        assert!(
            built,
            "{file} has no in-tree edge to the type it constructs: {:?}",
            report
                .call_edges
                .iter()
                .filter(|e| e.file_path == file)
                .map(|e| (&e.callee, &e.resolution))
                .collect::<Vec<_>>()
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A construction reaches a TYPE, never a method of the same name.
///
/// A test method named after the class it tests is ordinary, and
/// `new ConverterList<object>()` written inside a method called
/// `ConverterList` bound to that method — the caller itself. Newtonsoft.Json
/// has three of them, and the same shape put 34 more of its call sites on the
/// wrong declaration.
#[test]
fn a_construction_reaches_the_type_and_not_the_method_beside_it() {
    let dir = scratch();
    std::fs::write(
        dir.join("a.cs"),
        "namespace N;

public class Tests {
             public void ConverterList() {
                 ConverterList<object> l1 = new ConverterList<object>();
             }
}

public class ConverterList<T> {
}
",
    )
    .expect("write");

    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");

    let built = report
        .call_edges
        .iter()
        .find(|e| e.line_number == 5)
        .expect("the construction is extracted");
    assert_eq!(
        built.callee, "a.cs::ConverterList",
        "a construction names the type, not the method it sits in"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// And an import still cannot reach a name written inside a function body.
#[test]
fn an_import_does_not_reach_into_a_function_body() {
    let dir = scratch();
    std::fs::write(
        dir.join("mod.ts"),
        "export function wrap() {\n\tconst inner = (x: number) => x + 1;\n\
         \treturn inner(1);\n}\n",
    )
    .expect("write");
    std::fs::write(
        dir.join("use.ts"),
        "import {inner} from './mod.js';\nexport function run() { return inner(2); }\n",
    )
    .expect("write");

    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");

    let imported = report
        .call_edges
        .iter()
        .find(|e| e.file_path == "use.ts")
        .expect("the call is extracted");
    assert_ne!(
        imported.resolution,
        Some(muundo_core::models::CallResolution::InTree),
        "the import bound a closure local to another function: {}",
        imported.callee
    );

    // The call INSIDE `wrap`, to the same name, still resolves.
    let local = report
        .call_edges
        .iter()
        .find(|e| e.file_path == "mod.ts")
        .expect("the local call is extracted");
    assert_eq!(
        local.resolution,
        Some(muundo_core::models::CallResolution::InTree),
        "a call inside the declaring function must still reach it: {}",
        local.callee
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A bare call in the JavaScript family does not reach an object-literal member.
#[test]
fn a_bare_call_does_not_reach_an_object_literal_member() {
    let dir = scratch();
    std::fs::write(
        dir.join("use.ts"),
        "import {setTimeout as delay} from 'node:timers/promises';\n\
         export async function run() {\n\
         \tconst opts = {\n\t\tdelay() {\n\t\t\treturn 0;\n\t\t},\n\t};\n\
         \tawait delay(100);\n\treturn opts.delay();\n}\n",
    )
    .expect("write");

    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");

    let bare = report
        .call_edges
        .iter()
        .find(|e| e.line_number == 8)
        .expect("the bare call is extracted");
    assert_eq!(
        bare.resolution,
        Some(muundo_core::models::CallResolution::Outside),
        "an imported name must win over a member of an object literal: {} {:?}",
        bare.callee,
        bare.resolution
    );
    let _ = std::fs::remove_dir_all(&dir);
}
