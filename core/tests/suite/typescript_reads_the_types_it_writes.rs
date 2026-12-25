//! TypeScript writes its types down, and four shapes of that writing were
//! being walked past.
//!
//! `const ky = createInstance();` is what every consumer of a module calls
//! into; the return type of an arrow function is written after its parameters;
//! an interface member's is written after an arrow of its own. Measured against
//! the TypeScript checker on ky: 1 007 calls placed becomes 2 042 of 3 187.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-ts-types-{}-{}",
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
        .map(|e| format!("{} [{:?}]", e.callee, e.resolution))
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

/// An arrow function's return type, an interface member's written after its
/// own arrow, and a chain across both.
#[test]
fn an_arrow_and_a_function_type_both_say_what_they_return() {
    let dir = scratch();
    put(
        &dir,
        "a.ts",
        "export interface Prom { text: () => number; }\n\
         export interface Inst {\n\
         \x20   get: (u: string) => Prom;\n\
         \x20   head(u: string): Prom;\n\
         }\n\
         const make = (): Inst => ({} as Inst);\n\
         const one = make();\n\
         export function go(): number { return one.get('u').text() + one.head('v').text(); }\n",
    );

    let report = analysed(&dir);
    let said = at(&report, "a.ts", 8);
    for reached in ["Inst::get", "Inst::head", "Prom::text"] {
        assert!(said.contains(reached), "{reached} in: {said}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A module-level `const` bound to a call is what consumers call into, and
/// what it HOLDS follows the import across files.
#[test]
fn an_exported_const_is_a_declaration_and_carries_what_filled_it() {
    let dir = scratch();
    put(
        &dir,
        "source/types.ts",
        "export interface Inst { get: (u: string) => number; }\n",
    );
    put(
        &dir,
        "source/index.ts",
        "import type {Inst} from './types.js';\n\
         const createInstance = (): Inst => ({} as Inst);\n\
         const ky = createInstance();\n\
         export default ky;\n",
    );
    put(
        &dir,
        "test/main.ts",
        "import ky from '../source/index.js';\n\
         export function go(): number { return ky.get('u'); }\n",
    );

    let report = analysed(&dir);
    let said = at(&report, "test/main.ts", 2);
    assert!(
        said.contains("types.ts::Inst::get") && said.contains("InTree"),
        "through the import, to what the const holds: {said}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A name bound to a `require` is NOT a declaration of its own: the
/// declaration a call reaches is the one the other module exports.
#[test]
fn a_name_bound_to_a_require_does_not_shadow_the_export() {
    let dir = scratch();
    put(
        &dir,
        "lib/app.js",
        "function createApplication() { return 1; }\nmodule.exports = createApplication;\n",
    );
    put(
        &dir,
        "test/use.js",
        "var express = require('../lib/app');\nfunction go() { return express(); }\n",
    );

    let report = analysed(&dir);
    let said = at(&report, "test/use.js", 2);
    assert!(
        said.contains("lib/app.js::createApplication"),
        "the export, not the local name: {said}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A field OF a field, whose type is declared in a third file.
///
/// `this.menuContext.broadCast.emit('x')` walks two fields, and a per-file
/// table of written types can only see the first step. The index of
/// `(type, field) -> type` is the one Ada keeps for record components.
#[test]
fn a_receiver_path_is_walked_one_field_at_a_time() {
    let dir = scratch();
    put(
        &dir,
        "parts.ts",
        "export class BroadCast { emit(n: string): void {} }\n\
         export class MenuContext { broadCast: BroadCast = new BroadCast(); }\n",
    );
    put(
        &dir,
        "screen.ts",
        "import { MenuContext } from './parts';\n\
         export class Screen {\n\
         \x20   private menuContext: MenuContext = new MenuContext();\n\
         \x20   go(): void { this.menuContext.broadCast.emit('x'); }\n\
         }\n",
    );

    let report = analysed(&dir);
    let said = at(&report, "screen.ts", 4);
    assert!(
        said.contains("parts.ts::BroadCast::emit") && said.contains("InTree"),
        "two fields and three files away: {said}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}
