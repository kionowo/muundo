//! `abstract class X {}` is a class, and `#field` is a field.
//!
//! tree-sitter gives an abstract class a node of its own, and TypeScript listed
//! only the ordinary one — so the class was no entity at all and its members came
//! out named after the FILE instead of after their class. A static call on it
//! reached nothing. ArkTS writes `export abstract class MathUtils`, the single
//! biggest target in the HarmonyOS corpus measured here: 77.7 % -> 82.2 %.
//!
//! The private field is the same shape of omission one level down: `#options`'s
//! name node is a `private_property_identifier`, which the field collectors did
//! not accept, so `this.#options.method()` arrived as a bare word. ky writes
//! `this.#…` on 251 lines of one file.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-abstract-class-{}-{}",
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

/// The whole report: every entity name, and every callee with its answer.
fn analysed(dir: &Path) -> (Vec<String>, Vec<(String, String)>) {
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.to_path_buf(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    (
        report
            .entities
            .iter()
            .map(|x| x.qualified_name.clone())
            .collect(),
        report
            .call_edges
            .iter()
            .map(|e| (e.callee.clone(), format!("{:?}", e.resolution)))
            .collect(),
    )
}

/// Was this target reached in the tree?
fn reached(found: &[(String, String)], wanted: &str) -> bool {
    found
        .iter()
        .any(|(callee, answer)| callee.ends_with(wanted) && answer == "Some(InTree)")
}

/// An abstract class is an entity, its members belong to it, and a static call
/// through a named import lands on one.
#[test]
fn an_abstract_class_owns_its_members() {
    let dir = scratch();
    put(
        &dir,
        "MathUtils.ts",
        "export abstract class MathUtils {\n\
         \x20 static roundOutRect(rect: number): void {\n\
         \x20 }\n\
         }\n",
    );
    put(
        &dir,
        "Use.ts",
        "import { MathUtils } from './MathUtils';\n\
         \n\
         export class Crop {\n\
         \x20 go(): void {\n\
         \x20   MathUtils.roundOutRect(1);\n\
         \x20 }\n\
         }\n",
    );

    let (entities, calls) = analysed(&dir);
    assert!(
        entities.iter().any(|qn| qn == "MathUtils.ts::MathUtils"),
        "the class itself is an entity: {entities:?}",
    );
    assert!(
        entities
            .iter()
            .any(|qn| qn == "MathUtils.ts::MathUtils::roundOutRect"),
        "and its member belongs to IT, not to the file: {entities:?}",
    );
    assert!(
        reached(&calls, "MathUtils::roundOutRect"),
        "so the static call lands on it: {calls:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A `#private` field carries the type the source wrote for it — and an optional
/// call through it resolves too.
#[test]
fn a_private_field_carries_its_written_type() {
    let dir = scratch();
    put(
        &dir,
        "lib.ts",
        "export class Options {\n\
         \x20 throwHttpErrors(status: number): boolean {\n\
         \x20   return status > 400;\n\
         \x20 }\n\
         }\n\
         \n\
         export class Ky {\n\
         \x20 #options: Options;\n\
         \n\
         \x20 constructor(options: Options) {\n\
         \x20   this.#options = options;\n\
         \x20 }\n\
         \n\
         \x20 plain(status: number): boolean {\n\
         \x20   return this.#options.throwHttpErrors(status);\n\
         \x20 }\n\
         \n\
         \x20 optional(status: number): boolean | undefined {\n\
         \x20   return this.#options.throwHttpErrors?.(status);\n\
         \x20 }\n\
         }\n",
    );

    let (_, calls) = analysed(&dir);
    let landed = calls
        .iter()
        .filter(|(callee, answer)| {
            callee.ends_with("Options::throwHttpErrors") && answer == "Some(InTree)"
        })
        .count();
    assert_eq!(
        landed, 2,
        "both the plain call and the optional one land: {calls:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}
