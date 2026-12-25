//! `ky('url').text()` — calling a VALUE, and reading what that yields.
//!
//! A TypeScript object type may declare a CALL SIGNATURE:
//! `type KyInstance = { (url: string, options?: Options): ResponsePromise; … }`.
//! The signature has no name, so nothing is reached by calling it, and every call
//! chained onto the result stopped there. ky's own tests are written that way
//! throughout: coverage 62.5 % -> 70.4 %.
//!
//! Two shapes, because a value gets its type two ways. `declare const c: Client`
//! writes it. `const ky = createInstance()` does not — the type is what the thing
//! that filled it returns, in the file that declares it, not in the caller's.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-call-signature-{}-{}",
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

/// Every callee muundo named, with the answer it carries.
fn calls(dir: &Path) -> Vec<(String, String)> {
    muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.to_path_buf(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds")
    .call_edges
    .iter()
    .map(|e| (e.callee.clone(), format!("{:?}", e.resolution)))
    .collect()
}

/// Was this target reached in the tree?
fn reached(found: &[(String, String)], wanted: &str) -> bool {
    found
        .iter()
        .any(|(callee, answer)| callee.ends_with(wanted) && answer == "Some(InTree)")
}

/// The type is WRITTEN for the value.
#[test]
fn calling_a_value_of_a_callable_type_yields_what_the_signature_returns() {
    let dir = scratch();
    put(
        &dir,
        "types.ts",
        "export type Body = {\n\
         \x09text: () => Promise<string>;\n\
         };\n\
         \n\
         export type Client = {\n\
         \x09(url: string): Body;\n\
         \x09get: (url: string) => Body;\n\
         };\n",
    );
    put(
        &dir,
        "use.ts",
        "import type {Client} from './types';\n\
         \n\
         declare const client: Client;\n\
         \n\
         export async function viaCallSignature(): Promise<string> {\n\
         \x09return client('u').text();\n\
         }\n\
         \n\
         export async function viaMethod(): Promise<string> {\n\
         \x09return client.get('u').text();\n\
         }\n",
    );

    let found = calls(&dir);
    let landed = found
        .iter()
        .filter(|(callee, answer)| callee.ends_with("Body::text") && answer == "Some(InTree)")
        .count();
    assert_eq!(
        landed, 2,
        "the call signature and the method both yield a Body: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The value is a const filled by a call, in ANOTHER file.
///
/// This is ky's own shape: `const ky = createInstance();` declares no type, and
/// the type is what `createInstance` returns — read in the file that declares the
/// const, not in the caller's.
#[test]
fn a_const_filled_by_a_call_carries_the_type_that_call_returns() {
    let dir = scratch();
    put(
        &dir,
        "types.ts",
        "export type Body = {\n\
         \x09text: () => Promise<string>;\n\
         };\n\
         \n\
         export type Client = {\n\
         \x09(url: string): Body;\n\
         };\n",
    );
    put(
        &dir,
        "index.ts",
        "import type {Body, Client} from './types';\n\
         \n\
         const createInstance = (): Client => {\n\
         \x09return ((url: string) => ({} as Body)) as Client;\n\
         };\n\
         \n\
         const client = createInstance();\n\
         \n\
         export default client;\n",
    );
    put(
        &dir,
        "use.ts",
        "import client from './index';\n\
         \n\
         export async function go(): Promise<string> {\n\
         \x09return client('u').text();\n\
         }\n",
    );

    let found = calls(&dir);
    assert!(
        reached(&found, "Body::text"),
        "three hops: the const, what filled it, and its call signature: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}
