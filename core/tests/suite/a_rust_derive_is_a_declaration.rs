//! A method a Rust type DERIVES is reached at the type.
//!
//! `#[derive(Clone, Default)] pub struct Id` writes `Id::clone` and
//! `Id::default` without a line of source for either, and rustc files both on
//! the type. `x.clone()` on an `Id`, `Id::default()` and `Self::default()`
//! inside `impl Id` reach `Id`; a type that declares the method itself keeps
//! its own, and a name the scope does not bind is not typed by a field of the
//! same name.

use muundo_core::models::CallResolution;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-derive-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

#[test]
fn a_derived_clone_or_default_reaches_the_type() {
    let dir = scratch();
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(
        dir.join("src/lib.rs"),
        "/// An id.\n\
         #[derive(Default, Clone, Eq, PartialEq)]\n\
         pub struct Id(String);\n\
         /// Written by hand.\n\
         pub struct Own;\n\
         impl Clone for Own {\n\
         \x20   fn clone(&self) -> Self { Own }\n\
         }\n\
         /// An argument.\n\
         #[derive(Default, Clone)]\n\
         pub struct Arg {\n\
         \x20   id: Id,\n\
         \x20   name: Option<Id>,\n\
         }\n\
         impl Arg {\n\
         \x20   pub fn new(id: Id) -> Self {\n\
         \x20       Self::default().with(id)\n\
         \x20   }\n\
         \x20   pub fn with(mut self, id: Id) -> Self {\n\
         \x20       self.id = id.clone();\n\
         \x20       self\n\
         \x20   }\n\
         \x20   pub fn copy(&self, other: &Arg, own: &Own) -> Arg {\n\
         \x20       let a = other.clone();\n\
         \x20       let _h = Id::default();\n\
         \x20       let _o = own.clone();\n\
         \x20       if let Some(name) = self.name.as_ref() {\n\
         \x20           let _n = name.clone();\n\
         \x20       }\n\
         \x20       a\n\
         \x20   }\n\
         }\n",
    )
    .unwrap();
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    let at = |line: u32, leaf: &str| {
        report
            .call_edges
            .iter()
            .filter(|e| e.file_path == "src/lib.rs" && e.line_number == line)
            .find(|e| e.callee.ends_with(leaf) || e.wrote.as_deref() == Some(leaf))
            .map(|e| (e.callee.clone(), e.resolution))
            .expect(leaf)
    };
    let in_tree = Some(CallResolution::InTree);
    assert_eq!(at(17, "default"), ("src/lib.rs::Arg".into(), in_tree));
    assert_eq!(at(20, "clone"), ("src/lib.rs::Id".into(), in_tree));
    assert_eq!(at(24, "clone"), ("src/lib.rs::Arg".into(), in_tree));
    assert_eq!(at(25, "default"), ("src/lib.rs::Id".into(), in_tree));
    // A `Clone` written by hand is the written one.
    assert_eq!(at(26, "clone"), ("src/lib.rs::Own::clone".into(), in_tree));
}
