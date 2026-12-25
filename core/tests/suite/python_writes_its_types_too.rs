//! `def write(self, ctx: Context)` says what `ctx` is, as plainly as Java does.
//!
//! Python 3 annotates, and 278 of click's 591 definitions carry at least one
//! annotation — which muundo had never read. `self.file: BinaryIO = f` is read
//! too, under the CLASS, because that is the region every method of it sees
//! the attribute from.
//!
//! Measured against click's own test run, which records what the interpreter
//! actually called: 815 calls placed becomes 863. The ceiling is low and the
//! reason is the language, not the rule — click's receivers are mostly
//! standard-library objects, which no reading of the source can place.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-python-types-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

#[test]
fn an_annotated_parameter_names_the_class_it_reaches() {
    let dir = scratch();
    std::fs::write(
        dir.join("writer.py"),
        "class Writer:\n    def value(self, v):\n        return 1\n",
    )
    .expect("write");
    std::fs::write(
        dir.join("reader.py"),
        "class Reader:\n    def value(self, v):\n        return 2\n",
    )
    .expect("write");
    std::fs::write(
        dir.join("use.py"),
        "from writer import Writer\n\
         from reader import Reader\n\n\n\
         def go(given: Reader):\n\
         \x20   return given.value(1)\n",
    )
    .expect("write");

    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    let found: Vec<String> = report
        .call_edges
        .iter()
        .filter(|e| e.file_path == "use.py" && e.line_number == 6)
        .map(|e| e.callee.clone())
        .collect();
    assert!(
        found.iter().any(|c| c == "reader.py::Reader::value"),
        "the annotated type, not the other class: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// And `self.m()` is never reported as having LEFT the tree: the receiver is
/// the caller's own class, so a member this analysis did not find is a gap and
/// not a departure. click reaches `detach` through `__getattr__`.
#[test]
fn a_self_call_is_never_said_to_have_left() {
    let dir = scratch();
    std::fs::write(
        dir.join("forward.py"),
        "class Wrapper:\n\
         \x20   def __getattr__(self, name):\n\
         \x20       return getattr(self._stream, name)\n\n\
         \x20   def go(self):\n\
         \x20       return self.detach()\n",
    )
    .expect("write");

    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    let said = report
        .call_edges
        .iter()
        .find(|e| e.callee.ends_with("detach"))
        .expect("the call is extracted");
    assert_ne!(
        said.resolution,
        Some(muundo_core::models::CallResolution::Outside),
        "`self` names this tree, whatever the member turns out to be",
    );
    let _ = std::fs::remove_dir_all(&dir);
}
