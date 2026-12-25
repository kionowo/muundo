//! What a TypeScript call reaches when the name is not declared in the tree,
//! or is declared there under a homonym.
//!
//! * A callback's parameter typed by the function it is returned from:
//!   `(refusal, t) => t(key)` calls what the caller passes as `t`, never the
//!   function `t` the module declares beside it.
//! * A parameter whose written type names one method,
//!   `renderAction: ActionManager["renderAction"]`, reaches that method.
//! * The platform's own values — `Object.keys`, a `new Map()` held in a local,
//!   `url.searchParams.get` — are outside the tree, unless a `.d.ts` file of
//!   the tree declares the member.
//! * A member of a value imported from a package is the package's, unless the
//!   tree declares that module itself with `declare module "…"`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-ts-context-{}-{}",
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
    std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
    std::fs::write(path, body).expect("write");
}

/// Every call muundo saw, as (callee, answer, line).
fn calls(dir: &Path) -> Vec<(String, String, u32)> {
    muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.to_path_buf(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds")
    .call_edges
    .iter()
    .map(|e| {
        (
            e.callee.clone(),
            format!("{:?}", e.resolution),
            e.line_number,
        )
    })
    .collect()
}

/// The answer given to the call written on `line`.
fn answer_on(found: &[(String, String, u32)], line: u32) -> String {
    let on: Vec<_> = found.iter().filter(|(_, _, l)| *l == line).collect();
    assert_eq!(on.len(), 1, "one call on line {line}: {found:?}");
    on[0].1.clone()
}

#[test]
fn a_callback_parameter_typed_by_its_context_hides_the_module_function() {
    let dir = scratch();
    put(
        &dir,
        "notice.ts",
        "type RouteSpec = {\n\
         \x20 message: (refusal: string, t: (key: string) => string) => string;\n\
         };\n\
         export function t(key: string): string {\n\
         \x20 return key;\n\
         }\n\
         export function messageFor(key: string): RouteSpec['message'] {\n\
         \x20 return (_refusal, t) => t(key);\n\
         }\n",
    );
    let found = calls(&dir);
    assert_eq!(answer_on(&found, 8), "Some(Parameter)", "{found:?}");
}

#[test]
fn a_parameter_typed_as_one_method_reaches_that_method() {
    let dir = scratch();
    put(
        &dir,
        "manager.ts",
        "export class ActionManager {\n\
         \x20 renderAction = (name: string) => name;\n\
         }\n",
    );
    put(
        &dir,
        "actions.ts",
        "import { ActionManager } from './manager';\n\
         export const Layers = ({\n\
         \x20 renderAction,\n\
         }: {\n\
         \x20 renderAction: ActionManager['renderAction'];\n\
         }) => renderAction('sendToBack');\n",
    );
    let found = calls(&dir);
    assert_eq!(answer_on(&found, 6), "Some(InTree)", "{found:?}");
}

#[test]
fn the_platforms_values_are_outside_the_tree() {
    let dir = scratch();
    put(
        &dir,
        "use.ts",
        "export function read(o: object, s: string, k: string) {\n\
         \x20 const names = Object.keys(o);\n\
         \x20 const cache = new Map<string, string>();\n\
         \x20 const hit = cache.get(k);\n\
         \x20 const url = new URL(s);\n\
         \x20 const page = url.searchParams.get('page');\n\
         \x20 return [names, hit, page];\n\
         }\n",
    );
    let found = calls(&dir);
    for line in [2, 4, 6] {
        assert_eq!(
            answer_on(&found, line),
            "Some(Outside)",
            "line {line}: {found:?}"
        );
    }
}

#[test]
fn a_member_the_tree_declares_in_a_d_ts_keeps_the_answer_open() {
    let dir = scratch();
    put(
        &dir,
        "global.d.ts",
        "interface Clipboard {\n\
         \x20 write(data: unknown): Promise<void>;\n\
         }\n",
    );
    put(
        &dir,
        "copy.ts",
        "export function copy(data: unknown) {\n\
         \x20 return navigator.clipboard.write(data);\n\
         }\n",
    );
    let found = calls(&dir);
    assert_ne!(answer_on(&found, 2), "Some(Outside)", "{found:?}");
}

#[test]
fn a_member_of_an_imported_package_value_is_the_packages() {
    let dir = scratch();
    put(
        &dir,
        "schema.ts",
        "import { z } from 'zod';\n\
         export const code = z.string();\n",
    );
    let found = calls(&dir);
    assert_eq!(answer_on(&found, 2), "Some(Outside)", "{found:?}");
}

#[test]
fn a_package_the_tree_declares_itself_keeps_the_answer_open() {
    let dir = scratch();
    put(
        &dir,
        "types.d.ts",
        "declare module 'png-chunk-text' {\n\
         \x20 export const chunk: { decode(data: Uint8Array): string };\n\
         }\n",
    );
    put(
        &dir,
        "read.ts",
        "import { chunk } from 'png-chunk-text';\n\
         export const text = (data: Uint8Array) => chunk.decode(data);\n",
    );
    let found = calls(&dir);
    assert_ne!(answer_on(&found, 2), "Some(Outside)", "{found:?}");
}

/// The factory and the object it returns, used by the tests below.
const STORE: &str = "export interface Snapshot {\n\
                     \x20 readonly drafts: ReadonlyMap<string, unknown>;\n\
                     }\n\
                     export function createStore() {\n\
                     \x20 const snapshot: Snapshot = { drafts: new Map() };\n\
                     \x20 function getSnapshot(): Snapshot {\n\
                     \x20   return snapshot;\n\
                     \x20 }\n\
                     \x20 return {\n\
                     \x20   getSnapshot,\n\
                     \x20   read(key: string) {\n\
                     \x20     return snapshot.drafts.get(key);\n\
                     \x20   },\n\
                     \x20 };\n\
                     }\n\
                     export class Homonyms {\n\
                     \x20 getSnapshot(): number { return 1; }\n\
                     \x20 read(): number { return 1; }\n\
                     \x20 get(): number { return 1; }\n\
                     \x20 has(): boolean { return true; }\n\
                     \x20 t(): string { return ''; }\n\
                     \x20 length(): number { return 1; }\n\
                     \x20 optional(): number { return 1; }\n\
                     \x20 addEventListener(): void {}\n\
                     }\n";

#[test]
fn a_member_of_the_object_a_factory_returns_is_the_function_it_holds() {
    let dir = scratch();
    put(&dir, "store.ts", STORE);
    put(
        &dir,
        "use.ts",
        "import { createStore } from './store';\n\
         function wrap() {\n\
         \x20 return createStore();\n\
         }\n\
         function useStore(): ReturnType<typeof createStore> {\n\
         \x20 return createStore();\n\
         }\n\
         type Store = ReturnType<typeof createStore>;\n\
         export function a(given: Store): void {\n\
         \x20 const s = createStore();\n\
         \x20 s.getSnapshot();\n\
         \x20 wrap().read('k');\n\
         \x20 useStore().getSnapshot();\n\
         \x20 given.read('k');\n\
         }\n",
    );
    let found = calls(&dir);
    for (line, member) in [
        (11, "getSnapshot"),
        (12, "read"),
        (13, "getSnapshot"),
        (14, "read"),
    ] {
        let wanted = format!("store.ts::createStore::{member}");
        assert!(
            found.iter().any(|(callee, answer, l)| *l == line
                && *callee == wanted
                && answer == "Some(InTree)"),
            "line {line}: {found:?}"
        );
    }
}

#[test]
fn a_platform_type_reached_through_a_field_a_ref_or_a_question_mark_is_outside() {
    let dir = scratch();
    put(&dir, "store.ts", STORE);
    put(
        &dir,
        "use.tsx",
        "import { useRef } from 'react';\n\
         import type { i18n } from 'i18next';\n\
         import type { Snapshot } from './store';\n\
         export interface Options { readonly signal?: AbortSignal }\n\
         export function f(headers: Headers | undefined, opts: Options, s: Snapshot): void {\n\
         \x20 headers?.get('Retry-After');\n\
         \x20 opts.signal.addEventListener('abort', () => undefined);\n\
         \x20 s.drafts.get('k');\n\
         \x20 const cells = useRef(new Map<number, string>());\n\
         \x20 cells.current.get(1);\n\
         \x20 const instanceRef = useRef<i18n | null>(null);\n\
         \x20 const instance = instanceRef.current;\n\
         \x20 instance.t('k');\n\
         }\n",
    );
    let found = calls(&dir);
    for line in [6, 7, 8, 10, 13] {
        assert_eq!(
            answer_on(&found, line),
            "Some(Outside)",
            "line {line}: {found:?}"
        );
    }
}

#[test]
fn a_member_down_a_package_chain_is_the_packages_unless_the_tree_flows_in() {
    let dir = scratch();
    put(&dir, "store.ts", STORE);
    put(
        &dir,
        "schema.ts",
        "import { z } from 'zod';\n\
         export const A = z.array(z.number().int().min(1)).length(5);\n\
         export const B = z.array(z.union([z.string(), z.number()])).optional();\n\
         export const C = (check: (n: number) => boolean) => z.number().refine(check).length(3);\n",
    );
    let found = calls(&dir);
    let on = |line: u32, name: &str| {
        found
            .iter()
            .find(|(callee, _, l)| *l == line && callee.ends_with(name))
            .map(|(_, answer, _)| answer.clone())
    };
    assert_eq!(
        on(2, "length").as_deref(),
        Some("Some(Outside)"),
        "{found:?}"
    );
    assert_eq!(
        on(3, "optional").as_deref(),
        Some("Some(Outside)"),
        "{found:?}"
    );
    assert_ne!(
        on(4, "length").as_deref(),
        Some("Some(Outside)"),
        "{found:?}"
    );
}

#[test]
fn an_unannotated_function_returns_no_type_called_function() {
    let dir = scratch();
    put(
        &dir,
        "store.ts",
        "export function createStore() {\n\
         \x20 const state = { n: 1 };\n\
         \x20 return state;\n\
         }\n\
         export class Homonyms {\n\
         \x20 read(): number { return 1; }\n\
         }\n",
    );
    put(
        &dir,
        "use.ts",
        "import { createStore } from './store';\n\
         export function a(): void {\n\
         \x20 const s = createStore();\n\
         \x20 s.read();\n\
         }\n",
    );
    let found = calls(&dir);
    assert_ne!(answer_on(&found, 4), "Some(Outside)", "{found:?}");
}

#[test]
fn an_arrow_under_a_key_of_a_typed_object_takes_the_members_type() {
    let dir = scratch();
    put(
        &dir,
        "routes.ts",
        "type Translate = (key: string) => string;\n\
         interface RouteSpec {\n\
         \x20 readonly message: (refusal: string, t: Translate) => string;\n\
         }\n\
         export function t(key: string): string {\n\
         \x20 return key;\n\
         }\n\
         export const QUOTA = {\n\
         \x20 message: (refusal, t) => t('quota'),\n\
         } as const satisfies RouteSpec;\n\
         export const PLAIN: RouteSpec = {\n\
         \x20 message: (refusal, t) => t('plain'),\n\
         };\n",
    );
    let found = calls(&dir);
    assert_eq!(answer_on(&found, 9), "Some(Parameter)", "{found:?}");
    assert_eq!(answer_on(&found, 12), "Some(Parameter)", "{found:?}");
}

#[test]
fn what_the_platform_hands_a_callback_or_an_iterator_is_named() {
    let dir = scratch();
    put(&dir, "store.ts", STORE);
    put(
        &dir,
        "board.ts",
        "import { createStore } from './store';\n\
         import type { Snapshot } from './store';\n\
         const cache = new Map<string, number>();\n\
         const RESETTERS = new Set<() => void>();\n\
         export function f(opts: { readonly signal?: AbortSignal }, g: () => void, key: string): Promise<void> {\n\
         \x20 cache.keys().next();\n\
         \x20 opts.signal?.removeEventListener('abort', g);\n\
         \x20 createStore().getSnapshot().drafts.get(key);\n\
         \x20 for (const reset of [...RESETTERS]) {\n\
         \x20   reset();\n\
         \x20 }\n\
         \x20 return new Promise<void>((resolve) => {\n\
         \x20   resolve();\n\
         \x20 });\n\
         }\n",
    );
    let found = calls(&dir);
    let on = |line: u32, name: &str| {
        found
            .iter()
            .find(|(callee, _, l)| *l == line && callee.ends_with(name))
            .map(|(_, answer, _)| answer.clone())
            .unwrap_or_default()
    };
    assert_eq!(on(6, "next"), "Some(Outside)", "{found:?}");
    assert_eq!(on(7, "removeEventListener"), "Some(Outside)", "{found:?}");
    assert_eq!(on(8, "get"), "Some(Outside)", "{found:?}");
    assert_eq!(on(10, "reset"), "Some(Local)", "{found:?}");
    assert_eq!(on(13, "resolve"), "Some(Parameter)", "{found:?}");
}

#[test]
fn an_iterator_of_a_collection_typed_as_a_platform_one_is_the_platforms() {
    let dir = scratch();
    put(&dir, "store.ts", STORE);
    put(
        &dir,
        "cache.ts",
        "export function get_or_create<T>(cache: Map<string, T>, create: () => T): T {\n\
         \x20 const oldest = cache.keys().next().value;\n\
         \x20 return create();\n\
         }\n",
    );
    let found = calls(&dir);
    assert!(
        found.iter().any(|(callee, answer, l)| *l == 2
            && callee.ends_with("next")
            && answer == "Some(Outside)"),
        "{found:?}"
    );
}

#[test]
fn a_method_of_an_inline_object_type_is_not_somebody_elses() {
    // `headers` holds a type written in place, with no name of its own: its
    // `has` is declared here, so the call cannot be said to leave.
    let dir = scratch();
    put(
        &dir,
        "policy.ts",
        "export interface Req {\n\
         \x20 readonly headers: {\n\
         \x20   has(name: string): boolean;\n\
         \x20 };\n\
         }\n\
         export function f(request: Req): boolean {\n\
         \x20 return request.headers.has('A');\n\
         }\n",
    );
    let found = calls(&dir);
    assert_ne!(answer_on(&found, 7), "Some(Outside)", "{found:?}");
}

#[test]
fn a_member_the_tree_declares_without_a_function_of_its_own_keeps_the_call_open() {
    // `syncActionResult = wrap(…)` is a field holding what a call returns,
    // `animation: Animation` a member typed by a function's type, `Build:
    // rootBuilder` a key holding a parameter: no entity is named after any of
    // them, and each may be what the call reaches. `next: Node | null` and
    // `count: number` cannot be called, and leave the answer as it was.
    let dir = scratch();
    put(
        &dir,
        "members.ts",
        "export type Animation = (t: number) => void;\n\
         export type Rec = { animation: Animation; next: Node | null; count: number };\n\
         export class Node {}\n\
         export class App { syncActionResult = wrap((r: number) => r); }\n\
         export function wrap<T>(f: T): T { return f; }\n\
         export const chain = (rootBuilder: () => RegExp) => ({ Build: rootBuilder });\n\
         export function use(a: any, b: any, c: any, d: any) {\n\
         \x20 a.syncActionResult(1);\n\
         \x20 b.animation(2);\n\
         \x20 c.Build();\n\
         \x20 d.next();\n\
         \x20 d.count();\n\
         }\n",
    );
    let found = calls(&dir);
    for line in [8, 9, 10] {
        assert_ne!(
            answer_on(&found, line),
            "Some(Outside)",
            "line {line}: {found:?}"
        );
    }
    for line in [11, 12] {
        assert_eq!(
            answer_on(&found, line),
            "Some(Outside)",
            "line {line}: {found:?}"
        );
    }
}
