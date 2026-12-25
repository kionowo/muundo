//! A local the symbol table fills: what the chain starts from when no
//! collector read the declaration.
//!
//! The TypeScript collector records a `const` filled by a call at MODULE
//! level only, because that is what a module's consumers call into. Inside
//! a function the same shape was invisible: `const child = parent.extend()`
//! in a test placed nothing on `child`. The symbol table binds every local,
//! so the chain now asks it where the collector is silent — and measured on
//! ky, 233 more calls reach the declaration they call, with precision up.
//!
//! Two things the table must NOT say, each of which was a false edge before
//! it was written down: an awaited call yields what the promise resolves to,
//! not what the call returns; and a loop variable holds an element of the
//! iterable, not the iterable.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-table-local-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// The edge at a line of a file, by the name it calls.
fn edge_at<'r>(
    report: &'r muundo_core::models::AnalysisReport,
    file: &str,
    line: u32,
    leaf: &str,
) -> &'r muundo_core::models::CallEdge {
    report
        .call_edges
        .iter()
        .find(|e| e.file_path == file && e.line_number == line && e.callee.ends_with(leaf))
        .unwrap_or_else(|| panic!("no edge calling {leaf} at {file}:{line}"))
}

#[test]
fn a_function_local_const_filled_by_a_call_starts_a_chain() {
    let dir = scratch();
    std::fs::write(
        dir.join("api.ts"),
        "export class Client {\n  extend(): Client { return this; }\n  text(): string { return ''; }\n}\nexport function create(): Client { return new Client(); }\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("use.ts"),
        "import { create } from './api';\nfunction test() {\n  const parent = create();\n  const child = parent.extend();\n  child.text();\n}\n",
    )
    .unwrap();
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    let extend = edge_at(&report, "use.ts", 4, "extend");
    assert_eq!(extend.callee, "api.ts::Client::extend", "{extend:?}");
    let text = edge_at(&report, "use.ts", 5, "text");
    assert_eq!(text.callee, "api.ts::Client::text", "{text:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_awaited_call_claims_nothing_and_a_loop_variable_is_not_its_iterable() {
    let dir = scratch();
    std::fs::write(
        dir.join("api.ts"),
        "export class Promised {\n  text(): string { return ''; }\n}\nexport function get(): Promise<Promised> { return Promise.resolve(new Promised()); }\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("use.ts"),
        "import { get } from './api';\nasync function test() {\n  const response = await get();\n  response.text();\n}\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("Loop.java"),
        "import java.util.List;\nclass Loop {\n  interface Factory { Object create(); }\n  void run(List<Factory> factories) {\n    for (Factory factory : factories) {\n      factory.create();\n    }\n  }\n}\n",
    )
    .unwrap();
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    let awaited = edge_at(&report, "use.ts", 4, "text");
    assert_ne!(
        awaited.callee, "api.ts::Promised::text",
        "an awaited call is not the promise the call returned: {awaited:?}"
    );
    let create = edge_at(&report, "Loop.java", 6, "create");
    assert_ne!(
        create.resolution,
        Some(muundo_core::models::CallResolution::Outside),
        "a loop variable typed by its iterable's type claimed the member left the tree: {create:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
