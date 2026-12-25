//! `Command::new(name)` where nothing in the file imports `Command`.
//!
//! One crate of a workspace reaches another this way, and where the publishing
//! crate does it with a glob re-export (`pub use clap_builder::*;`) there is no
//! import to follow at all. clap's tests, benches and examples write that path
//! 668 times, and each one is the ROOT of a builder chain whose every later link
//! failed with it: 1 629 in-tree edges appeared when the root was placed.
//!
//! The second rule here is what a chain's known types prove. `get_about()` is
//! declared `-> Option<&StyledStr>`; `unwrap` is not a member of `StyledStr`, so
//! it is a member of `Option`, which this tree does not declare.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-written-scope-{}-{}",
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

/// Every callee muundo named, with the answer and the family that placed it.
fn answers(dir: &Path) -> Vec<(String, String, String)> {
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.to_path_buf(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    report
        .call_edges
        .iter()
        .map(|e| {
            (
                e.callee.clone(),
                format!("{:?}", e.resolution),
                format!("{:?}", e.placed_by),
            )
        })
        .collect()
}

/// The scope is written, one declaration answers it, and the chain follows.
#[test]
fn a_crate_reached_through_a_glob_reexport_is_still_placed() {
    let dir = scratch();
    put(
        &dir,
        "inner/src/lib.rs",
        "pub struct Command {\n\
         \x20   name: String,\n\
         }\n\
         \n\
         impl Command {\n\
         \x20   pub fn new(name: &str) -> Self {\n\
         \x20       Command { name: name.to_string() }\n\
         \x20   }\n\
         \x20   pub fn arg(self, a: &str) -> Self {\n\
         \x20       self\n\
         \x20   }\n\
         }\n",
    );
    put(&dir, "src/lib.rs", "pub use inner::*;\n");
    put(
        &dir,
        "tests/use_it.rs",
        "fn build() -> outer::Command {\n\
         \x20   outer::Command::new(\"x\")\n\
         \x20       .arg(\"y\")\n\
         }\n",
    );

    let found = answers(&dir);
    for wanted in ["Command::new", "Command::arg"] {
        assert!(
            found
                .iter()
                .any(|(callee, answer, _)| callee.ends_with(wanted) && answer == "Some(InTree)"),
            "{wanted} is reached: {found:?}",
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// TWO declarations of the same scope refuse the answer.
///
/// The rule is proved by there being one candidate. A second is an ambiguity it
/// must not resolve by picking.
#[test]
fn two_scopes_of_that_name_answer_nothing() {
    let dir = scratch();
    put(
        &dir,
        "a/src/lib.rs",
        "pub struct Command;\n\nimpl Command {\n    pub fn go(&self) -> u8 {\n        1\n    }\n}\n",
    );
    put(
        &dir,
        "b/src/lib.rs",
        "pub struct Command;\n\nimpl Command {\n    pub fn go(&self) -> u8 {\n        2\n    }\n}\n",
    );
    put(
        &dir,
        "tests/t.rs",
        "fn use_one() {\n    Command::go();\n}\n",
    );

    let found = answers(&dir);
    assert!(
        !found
            .iter()
            .any(|(callee, answer, _)| callee.contains("::go") && answer == "Some(InTree)"),
        "two candidates must not be resolved by picking: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The chain's types are known, the member is on none of them, and one of them
/// is not ours — so the call left the tree.
#[test]
fn a_member_of_a_wrapper_we_do_not_declare_has_left() {
    let dir = scratch();
    put(
        &dir,
        "src/lib.rs",
        "pub struct Title {\n\
         \x20   text: String,\n\
         }\n\
         \n\
         pub struct Holder {\n\
         \x20   title: Option<Title>,\n\
         }\n\
         \n\
         impl Holder {\n\
         \x20   pub fn get_title(&self) -> Option<&Title> {\n\
         \x20       self.title.as_ref()\n\
         \x20   }\n\
         \x20   pub fn shout(&self) -> &Title {\n\
         \x20       self.get_title().unwrap()\n\
         \x20   }\n\
         }\n",
    );

    let found = answers(&dir);
    assert!(
        found
            .iter()
            .any(|(callee, answer, family)| callee.ends_with("unwrap")
                && answer == "Some(Outside)"
                && family == "Some(NothingDeclaresIt)"),
        "`unwrap` is Option's, and Option is not ours: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}
