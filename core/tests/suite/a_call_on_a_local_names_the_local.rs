//! A call on a LOCAL that holds a value this file does not write as a
//! function reaches the local — `resolution: local`, with the local's line —
//! and only where a checker would answer the same.
//!
//! `const api = ky.create(); api(url)` runs whatever `api` holds: a value of
//! the type `create` declares it returns, whose call signature no declaration
//! names. `for (const hook of hooks) hook()` and `let done: () => void` are
//! the same shape. A local whose value the chain CAN follow is followed
//! instead: `const { t } = useI18n()` reaches the member `t` of the type
//! `useI18n` returns, and a local filled by a call that returns an inline
//! function, or a loop over a literal of several functions, claims nothing.

use muundo_core::models::CallResolution;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-local-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// The edge for `leaf` at a line: its resolution, callee and declaration line.
fn at(
    report: &muundo_core::models::AnalysisReport,
    file: &str,
    line: u32,
    leaf: &str,
) -> (Option<CallResolution>, String, Option<u32>) {
    let edge = report
        .call_edges
        .iter()
        .find(|e| {
            e.file_path == file
                && e.line_number == line
                && (e.callee == leaf || e.callee.ends_with(&format!("::{leaf}")))
        })
        .unwrap_or_else(|| panic!("no edge calling {leaf} at {file}:{line}"));
    (edge.resolution, edge.callee.clone(), edge.declaration_line)
}

#[test]
fn a_local_holding_a_callable_value_is_what_the_call_reaches() {
    let dir = scratch();
    std::fs::write(
        dir.join("a.ts"),
        "export type RP = {\n\
         \x20 text: () => Promise<string>;\n\
         \x20 json: {\n    <J>(): Promise<J>;\n  };\n\
         };\n\
         export type Inst = {\n\
         \x20 get: (url: string) => RP;\n\
         \x20 create: (o?: number) => Inst;\n\
         };\n\
         export function createInstance(): Inst { return undefined as unknown as Inst; }\n\
         const ky = createInstance();\n\
         export default ky;\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("b.ts"),
        "import ky from './a.js';\n\
         type I18n = { t: (k: string) => string };\n\
         export function useI18n(): I18n { return undefined as unknown as I18n; }\n\
         export const throttleRAF = (fn: () => void) => {\n\
         \x20 return () => { fn(); };\n\
         };\n\
         async function run(hooks: Array<() => void>) {\n\
         \x20 const j = await ky\n    .get('u')\n    .json<string>();\n\
         \x20 const api = ky.create(1);\n\
         \x20 api('u');\n\
         \x20 const { t } = useI18n();\n\
         \x20 t('k');\n\
         \x20 for (const hook of hooks) { hook(); }\n\
         \x20 let done: (() => void) | undefined;\n\
         \x20 done?.();\n\
         \x20 const th = throttleRAF(() => {});\n\
         \x20 th();\n\
         \x20 for (const g of [run, useI18n]) { g(); }\n\
         }\n\
         run([]);\n",
    )
    .unwrap();
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    // The chain's call is filed where its NAME is, three lines under `ky`,
    // and the member it reaches is the overloaded `json` of the returned type.
    assert_eq!(
        at(&report, "b.ts", 10, "json"),
        (Some(CallResolution::InTree), "a.ts::RP::json".into(), None),
        "a typed call at the end of a multi-line chain"
    );
    assert_eq!(
        at(&report, "b.ts", 12, "api"),
        (Some(CallResolution::Local), "api".into(), Some(11)),
        "a local filled by a call that returns a declared type"
    );
    assert_eq!(
        at(&report, "b.ts", 14, "t"),
        (Some(CallResolution::InTree), "b.ts::I18n::t".into(), None),
        "a member destructured from what a call returned"
    );
    assert_eq!(
        at(&report, "b.ts", 15, "hook"),
        (Some(CallResolution::Local), "hook".into(), Some(15)),
        "a loop variable"
    );
    assert_eq!(
        at(&report, "b.ts", 17, "done"),
        (Some(CallResolution::Local), "done".into(), Some(16)),
        "a let typed with a function type"
    );
    assert_eq!(
        at(&report, "b.ts", 19, "th").0,
        Some(CallResolution::Undetermined),
        "a call returning an inline function is not the local's to claim"
    );
    assert_eq!(
        at(&report, "b.ts", 20, "g").0,
        Some(CallResolution::Undetermined),
        "a loop over a literal of functions names none of them"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn super_reaches_a_base_class_that_writes_no_constructor() {
    let dir = scratch();
    std::fs::write(
        dir.join("errors.ts"),
        "export class KyError extends Error {\n\
         \x20 kind = 'ky';\n\
         }\n\
         export class ForceRetryError extends KyError {\n\
         \x20 constructor() {\n    super();\n  }\n\
         }\n",
    )
    .unwrap();
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    assert_eq!(
        at(&report, "errors.ts", 6, "KyError"),
        (
            Some(CallResolution::InTree),
            "errors.ts::KyError".into(),
            None
        ),
    );
    let _ = std::fs::remove_dir_all(&dir);
}
