//! A library's type written for a value, where a class of the tree may be
//! that value.
//!
//! `def get() -> t.BinaryIO` admits any subclass, and click's
//! `BytesIOCopy(io.BytesIO)` writes its own `write`: the run of click's test
//! suite called it where muundo had answered that `write` left the tree. So
//! did `t.cast(t.BinaryIO, EchoingStdin(…))`.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

/// One Python file, analysed, and the answer on each of its lines.
fn answers(body: &str) -> Vec<(u32, String, String)> {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir: PathBuf = std::env::temp_dir().join(format!(
        "muundo-python-stand-in-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    std::fs::write(dir.join("streams.py"), body).expect("write");
    muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir,
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds")
    .call_edges
    .iter()
    .map(|e| {
        (
            e.line_number,
            e.callee.clone(),
            format!("{:?}", e.resolution),
        )
    })
    .collect()
}

/// The answer to the call written `callee` on `line`.
fn on(found: &[(u32, String, String)], line: u32, callee: &str) -> String {
    found
        .iter()
        .find(|(l, c, _)| *l == line && c == callee)
        .map(|(_, _, answer)| answer.clone())
        .unwrap_or_else(|| panic!("no `{callee}` on line {line}: {found:?}"))
}

/// A subclass of a library class declares `write`: a `BinaryIO` may be it.
/// `close`, which no class of the tree declares, still leaves.
#[test]
fn a_subclass_of_a_library_class_may_be_the_annotated_value() {
    let found = answers(
        "import io\nimport typing as t\n\n\nclass Copy(io.BytesIO):\n    def write(self, b) -> int:\n        return super().write(b)\n\n\ndef get() -> t.BinaryIO:\n    return Copy()\n\n\ndef use():\n    o = get()\n    o.write(b\"x\")\n    o.close()\n",
    );
    assert_ne!(on(&found, 16, "o.write"), "Some(Outside)", "{found:?}");
    assert_eq!(on(&found, 17, "o.close"), "Some(Outside)", "{found:?}");
}

/// A class the tree builds inside `cast(BinaryIO, …)` may be a `BinaryIO`,
/// whatever its bases say.
#[test]
fn a_class_cast_to_a_library_type_may_be_the_annotated_value() {
    let found = answers(
        "import typing as t\n\n\nclass Echo:\n    def read(self, n):\n        return n\n\n\ndef wrap() -> t.BinaryIO:\n    return t.cast(t.BinaryIO, Echo())\n\n\ndef use(i: t.BinaryIO):\n    i.read(4)\n    i.close()\n",
    );
    assert_ne!(on(&found, 14, "i.read"), "Some(Outside)", "{found:?}");
    assert_eq!(on(&found, 15, "i.close"), "Some(Outside)", "{found:?}");
}
