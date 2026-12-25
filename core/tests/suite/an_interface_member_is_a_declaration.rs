//! An interface's members are declarations, and a call reaches them.
//!
//! `interface Shape { area(): number }` declares `area`. The TypeScript
//! compiler names that declaration for `s.area()`, and so does a language
//! server. muundo had an entity for `Shape` and none for `area`, so `--lsp`
//! asked, got the right file and line back, found no declaration starting
//! there and claimed nothing — 376 calls in ky's own source alone, and 1 090
//! across the project.
//!
//! A `property_signature` counts only when it holds a FUNCTION. `name: string`
//! is a field and is already reported in `metadata["fields"]`.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-ts-iface-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// And a callable bound to a PROPERTY is a member, not a free function.
///
/// `this.updater = (n) => …` is reached as `x.updater(…)` and never as a bare
/// `updater(…)`. Reported as a plain function, it was the declaration a bare
/// call of that name in the same file bound to: on excalidraw a constructor
/// parameter called `updater(…)` resolved to the arrow the constructor
/// assigns to `this.updater` — the call that does not happen, pointing at
/// itself.
#[test]
fn a_callable_bound_to_a_property_needs_a_receiver() {
    let dir = scratch();
    std::fs::write(
        dir.join("a.ts"),
        "type Fn = (n: number) => void;

export class M {
	updater: Fn;
         	constructor(updater: Fn) {
		this.updater = (n) => {
         			return updater(n);
		};
	}
}
",
    )
    .expect("write");

    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");

    let bound = report
        .entities
        .iter()
        .find(|e| e.qualified_name.ends_with("::updater"))
        .expect("the arrow is a declaration");
    assert_eq!(
        bound.entity_type,
        muundo_core::models::EntityKind::Method,
        "a callable assigned to a member of `this` is a member"
    );
    let call = report
        .call_edges
        .first()
        .expect("the call to the parameter is extracted");
    assert_ne!(
        call.resolution,
        Some(muundo_core::models::CallResolution::InTree),
        "a bare call to a parameter must not reach the property: {}",
        call.callee
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_interface_and_a_type_alias_both_declare_their_callable_members() {
    let dir = scratch();
    std::fs::write(
        dir.join("a.ts"),
        "export interface Shape {\n\tarea(): number;\n\tname: string;\n\
         \tscale: (by: number) => number;\n}\n\n\
         export type Alias = {\n\tperimeter(): number;\n\tlabel: () => string;\n};\n",
    )
    .expect("write");

    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");

    let named: Vec<&str> = report
        .entities
        .iter()
        .map(|e| e.qualified_name.as_str())
        .collect();
    for wanted in [
        "a.ts::Shape::area",
        "a.ts::Shape::scale",
        "a.ts::Alias::perimeter",
        "a.ts::Alias::label",
    ] {
        assert!(
            named.contains(&wanted),
            "{wanted} is not a declaration: {named:?}"
        );
    }
    assert!(
        !named.contains(&"a.ts::Shape::name"),
        "a string field is not a callable declaration: {named:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
