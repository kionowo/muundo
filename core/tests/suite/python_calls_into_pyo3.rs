//! Python calls into Rust through PyO3, placed on the Rust they run.
//!
//! `from fastmath._core import add` then `add(1, 2)` reaches the
//! `#[pyfunction] fn add` of the tree; it was said to leave it.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A tree of files, analysed: `(file, line, callee, resolution, declaration
/// line)` per edge.
fn answers(files: &[(&str, &str)]) -> Vec<(String, u32, String, String, Option<u32>)> {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir: PathBuf = std::env::temp_dir().join(format!(
        "muundo-pyo3-calls-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    for (path, body) in files {
        let at = Path::new(&dir).join(path);
        std::fs::create_dir_all(at.parent().expect("a parent")).expect("dir");
        std::fs::write(at, body).expect("write");
    }
    muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir,
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds")
    .call_edges
    .iter()
    .map(|e| {
        (
            e.file_path.clone(),
            e.line_number,
            e.callee.clone(),
            format!("{:?}", e.resolution),
            e.declaration_line,
        )
    })
    .collect()
}

/// The answers on one line of one file.
fn on(found: &[(String, u32, String, String, Option<u32>)], file: &str, line: u32) -> Vec<String> {
    let mut named: Vec<String> = found
        .iter()
        .filter(|(f, l, _, _, _)| f == file && *l == line)
        .map(|(_, _, c, r, d)| format!("{c} [{r}] @{d:?}"))
        .collect();
    named.sort();
    named
}

const LIB_RS: &str = "use pyo3::prelude::*;

#[pyfunction]
fn add(a: i64, b: i64) -> i64 {
    a + b
}

#[pyclass]
struct Counter { n: i64 }

#[pymethods]
impl Counter {
    #[new]
    fn new() -> Self { Counter { n: 0 } }
    fn bump(&mut self) -> i64 { self.n += 1; self.n }
}

#[pymodule]
fn _core(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(add, m)?)?;
    m.add_class::<Counter>()?;
    Ok(())
}
";

const USE_PY: &str = "from fastmath._core import add, Counter
from fastmath import _core


def total():
    c = Counter()
    c.bump()
    return add(1, 2) + _core.add(3, 4)


def chained():
    report = Counter().bump()
    report.bump()
";

/// A function imported from the module, the module's own `add`, the class
/// built and a method on what it built all reach the Rust; a name that holds
/// what a method returned is not taken for the class.
#[test]
fn a_python_call_into_a_pyo3_module_reaches_the_rust() {
    let found = answers(&[("src/lib.rs", LIB_RS), ("python/fastmath/use.py", USE_PY)]);
    let at = |line| on(&found, "python/fastmath/use.py", line);
    assert!(
        at(6)
            .iter()
            .any(|a| a.starts_with("src/lib.rs::Counter [Some(InTree)]")),
        "{:?}",
        at(6)
    );
    assert!(
        at(7)
            .iter()
            .any(|a| a.starts_with("src/lib.rs::Counter::bump [Some(InTree)]")),
        "{:?}",
        at(7)
    );
    assert_eq!(
        at(8)
            .iter()
            .filter(|a| a.starts_with("src/lib.rs::add [Some(InTree)]"))
            .count(),
        2,
        "{:?}",
        at(8)
    );
    assert!(
        at(13)
            .iter()
            .all(|a| !a.contains("Counter::bump [Some(InTree)]")),
        "{:?}",
        at(13)
    );
}
