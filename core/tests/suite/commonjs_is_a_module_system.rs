//! `require` and `module.exports` bind names exactly as `import` and `export`
//! do, and muundo read only the second pair.
//!
//! Measured against the TypeScript checker on express: 300 calls placed
//! becomes 964 of 1 119, because 652 of that tree's calls are `express()` —
//! a name bound by a `require`, through a file that only hands another one on.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-commonjs-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// Write one file, making the directories it needs.
fn put(dir: &Path, name: &str, body: &str) {
    let path = dir.join(name);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("parent dir");
    }
    std::fs::write(path, body).expect("write");
}

/// Every callee muundo named on one line of one file.
fn at(report: &muundo_core::models::AnalysisReport, file: &str, line: u32) -> String {
    report
        .call_edges
        .iter()
        .filter(|e| e.file_path == file && e.line_number == line)
        .map(|e| format!("{} [{:?}] wrote {:?}", e.callee, e.resolution, e.wrote))
        .collect::<Vec<_>>()
        .join(",")
}

/// Analyse a tree that only this test wrote.
fn analysed(dir: &Path) -> muundo_core::models::AnalysisReport {
    muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.to_path_buf(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds")
}

/// `var express = require('..')` and then `express()`, through an entry point
/// whose whole content is "ask that other file".
#[test]
fn a_required_default_reaches_the_function_it_names() {
    let dir = scratch();
    put(
        &dir,
        "index.js",
        "module.exports = require('./lib/express');\n",
    );
    put(
        &dir,
        "lib/express.js",
        "function createApplication() { return 1; }\n\
         exports = module.exports = createApplication;\n",
    );
    put(
        &dir,
        "test/app.js",
        "var express = require('..')\nfunction go() { return express(); }\n",
    );

    let report = analysed(&dir);
    let said = at(&report, "test/app.js", 2);
    assert!(
        said.contains("lib/express.js::createApplication") && said.contains("InTree"),
        "two modules and an assignment away: {said}",
    );
    // AND WHAT THE SOURCE WROTE. The token on that line is `express`, and a
    // report that publishes only `createApplication` cannot be read back
    // against the line it came from.
    assert!(
        said.contains("wrote Some(\"express\")"),
        "the written name: {said}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A destructured `require` binds each name to what the module exports.
#[test]
fn a_destructured_require_binds_each_name() {
    let dir = scratch();
    put(
        &dir,
        "lib/utils.js",
        "function setCharset(t) { return t; }\n\
         function compileETag(t) { return t; }\n\
         exports.setCharset = setCharset;\n\
         exports.compileETag = compileETag;\n",
    );
    put(
        &dir,
        "app.js",
        "var {setCharset, compileETag: etag} = require('./lib/utils');\n\
         function go() { return setCharset(1) + etag(2); }\n",
    );

    let report = analysed(&dir);
    let said = at(&report, "app.js", 2);
    assert!(
        said.contains("utils.js::setCharset") && said.contains("utils.js::compileETag"),
        "both names, one of them renamed: {said}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `const {authHeaders} = await import('./util');` — how modern TypeScript
/// splits a bundle. It binds a name exactly as `require` and `import` do.
///
/// Found on a real codebase where 25 of 27 calls to one function went unplaced
/// for want of it, with the declaration present and every call extracted.
#[test]
fn a_dynamic_import_binds_what_it_destructures() {
    let dir = scratch();
    put(
        &dir,
        "util.ts",
        "export function authHeaders(): Record<string, string> { return {}; }\n",
    );
    put(
        &dir,
        "analytics.ts",
        "export async function getKPIs(baseUrl = '/api') {\n\
         \x20 const { authHeaders } = await import('./util');\n\
         \x20 return fetch(`${baseUrl}/k`, { headers: authHeaders() });\n\
         }\n",
    );

    let report = analysed(&dir);
    let said = at(&report, "analytics.ts", 3);
    assert!(
        said.contains("util.ts::authHeaders") && said.contains("InTree"),
        "through the dynamic import: {said}",
    );
    // AND `import` NAMES NOTHING ITSELF. A module specifier is not a call to a
    // function called `import`.
    assert!(
        !report
            .call_edges
            .iter()
            .any(|e| e.callee == "import" || e.callee.ends_with("::import")),
        "no edge calls `import`",
    );
    let _ = std::fs::remove_dir_all(&dir);
}
