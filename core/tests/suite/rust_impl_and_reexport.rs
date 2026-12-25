//! Two Rust call shapes that resolved to nothing, found by the rustc oracle.
//!
//! `scripts/corpus_rust.py` compares muundo with what `rustc --emit=llvm-ir
//! -C debuginfo=2` compiled, by FILE AND LINE rather than by name — Rust's
//! mangling elides an inherent impl's module and compiles a generic under the
//! defining crate's path, so two vocabularies never met. Positions meet, and
//! the first calibrated run named these two.
//!
//! On `clap_builder`, 3 569 call sites: precision 0.765 -> 0.871 and honesty
//! 0.925 -> 0.957 once they were fixed.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway crate directory that belongs to exactly this call.
fn crate_at(tag: &str, files: &[(&str, &str)]) -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-rustshape-{tag}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src")).expect("scratch dir");
    std::fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"probe\"\nversion = \"0.0.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    for (path, body) in files {
        let full = dir.join(path);
        std::fs::create_dir_all(full.parent().expect("a parent")).unwrap();
        std::fs::write(full, body).unwrap();
    }
    dir
}

/// Every call edge, as (caller, callee, resolution).
fn edges(
    dir: &std::path::Path,
) -> Vec<(String, String, Option<muundo_core::models::CallResolution>)> {
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.to_path_buf(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    report
        .call_edges
        .iter()
        .map(|e| (e.caller.clone(), e.callee.clone(), e.resolution))
        .collect()
}

#[test]
fn an_impl_block_reaches_its_own_methods_when_the_type_is_declared_elsewhere() {
    // `impl Thing` in one file, `struct Thing` in another, which is how anyhow
    // and clap are laid out. The methods then live under `src/inner.rs::Thing`,
    // a scope that names no entity — so every route through the TYPE failed and
    // a call two lines away came back unplaced.
    let dir = crate_at(
        "impl",
        &[
            ("src/lib.rs", "pub struct Thing;\nmod inner;\n"),
            (
                "src/inner.rs",
                "use crate::Thing;\n\nimpl Thing {\n    fn helper(&self) -> i32 { 1 }\n\
                 \x20   fn via_self(&self) -> i32 { self.helper() }\n\
                 \x20   fn via_type(&self) -> i32 { Thing::helper(self) }\n}\n",
            ),
        ],
    );
    let found = edges(&dir);
    for caller in ["via_self", "via_type"] {
        let edge = found
            .iter()
            .find(|(c, _, _)| c.ends_with(caller))
            .unwrap_or_else(|| panic!("no edge from {caller}: {found:?}"));
        assert_eq!(
            (edge.1.as_str(), edge.2),
            (
                "src/inner.rs::Thing::helper",
                Some(muundo_core::models::CallResolution::InTree)
            ),
            "{caller} reaches its sibling in the same impl block: {edge:?}",
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_re_exported_type_is_followed_to_the_file_that_declares_it() {
    // `mod any_value; pub use self::any_value::Kind;` is the normal way a Rust
    // module gathers its parts — and Python's `__init__.py` and TypeScript's
    // `export … from` do the same. The import named `util/mod.rs`, the
    // declaration was in `util/any_value.rs`, and stopping at the first file
    // found nothing.
    let dir = crate_at(
        "reexport",
        &[
            ("src/lib.rs", "pub mod util;\npub mod user;\n"),
            (
                "src/util/mod.rs",
                "mod any_value;\npub use self::any_value::Kind;\n",
            ),
            (
                "src/util/any_value.rs",
                "pub struct Kind;\n\nimpl Kind {\n    pub fn of() -> Self { Kind }\n}\n",
            ),
            (
                "src/user.rs",
                "use crate::util::Kind;\n\npub fn build() -> Kind {\n    Kind::of()\n}\n",
            ),
        ],
    );
    let found = edges(&dir);
    let edge = found
        .iter()
        .find(|(c, _, _)| c.ends_with("::build"))
        .unwrap_or_else(|| panic!("no edge from build: {found:?}"));
    assert_eq!(
        (edge.1.as_str(), edge.2),
        (
            "src/util/any_value.rs::Kind::of",
            Some(muundo_core::models::CallResolution::InTree)
        ),
        "the re-export is followed to the declaration: {edge:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_bare_rust_call_cannot_reach_a_method() {
    // `write_help()` inside `impl Command` is the FREE function. A method needs
    // `self.` or `Command::`, and muundo bound the bare call to the method
    // because the method sat in the caller's own file — a wrong edge, not a
    // vague one. Found on clap's `command.rs:940`, where the compiler names
    // `output/help.rs` and muundo named a method eleven lines away.
    //
    // Java, C# and Kotlin DO reach a member through an implicit receiver, so
    // the rule is Rust's alone until each of those is measured.
    let dir = crate_at(
        "bare",
        &[(
            "src/lib.rs",
            "pub struct Cmd;\n\n\
             impl Cmd {\n    pub fn write_help(&self) -> i32 { 1 }\n\
             \x20   pub fn caller(&self) -> i32 { write_help() }\n}\n\n\
             pub fn write_help() -> i32 { 2 }\n",
        )],
    );
    let found = edges(&dir);
    let edge = found
        .iter()
        .find(|(c, _, _)| c.ends_with("::caller"))
        .unwrap_or_else(|| panic!("no edge from caller: {found:?}"));
    assert_eq!(
        (edge.1.as_str(), edge.2),
        (
            "src/lib.rs::write_help",
            Some(muundo_core::models::CallResolution::InTree)
        ),
        "a bare call reaches the free function, never the method: {edge:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_bare_call_reaches_a_nested_function_but_never_a_member() {
    // The test is what a declaration sits INSIDE, not what its own kind is
    // called. muundo's `EntityKind::Method` means "declared inside another
    // declaration", so a function nested in a function carries it too — and a
    // bare call CAN reach one of those, by lexical scope. Filtering on the kind
    // sent PyCG's `decorators/nested` to the outer `dec` instead of the one two
    // lines above it, and precision fell from 0.989 to 0.977.
    let dir = crate_at(
        "nested",
        &[(
            "src/lib.rs",
            "pub fn dec(f: i32) -> i32 { f }\n\n\
             pub fn outer() -> i32 {\n    fn dec(f: i32) -> i32 { f + 1 }\n    dec(1)\n}\n",
        )],
    );
    let found = edges(&dir);
    let edge = found
        .iter()
        .find(|(c, _, _)| c.ends_with("::outer"))
        .unwrap_or_else(|| panic!("no edge from outer: {found:?}"));
    assert_eq!(
        edge.1, "src/lib.rs::outer::dec",
        "the NESTED `dec` is in lexical scope and the outer one is shadowed: {edge:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}
