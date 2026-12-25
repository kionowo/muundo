//! C++ the way snappy and tinyxml2 write it — each case a call muundo missed
//! against clang.
//!
//! An `#if` inside a constructor's initialiser list leaves the file's
//! namespaces and classes where they are. A method defined in the `.cc`
//! reaches a member of its own class, declared in the header, by its bare
//! name. A construction of a class whose constructor is defined in the `.cc`
//! is that constructor.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// The report of a tree of files.
fn report(files: &[(&str, &str)]) -> muundo_core::models::AnalysisReport {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir: PathBuf = std::env::temp_dir().join(format!(
        "muundo-cpp-out-of-line-{}-{}",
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
}

/// What the calls on one line of one file reach.
fn reached(report: &muundo_core::models::AnalysisReport, file: &str, line: u32) -> Vec<String> {
    report
        .call_edges
        .iter()
        .filter(|e| e.file_path == file && e.line_number == line)
        .map(|e| format!("{} [{:?}]", e.callee, e.resolution))
        .collect()
}

const HEADER: &str = "namespace z {\nclass ZLib {\n public:\n  ZLib();\n  void Reset();\n  void ErrorInit();\n};\n}  // namespace z\n";

const SOURCE: &str = "#include \"zlib.h\"\nnamespace z {\nclass Writer {\n public:\n  Writer(int a)\n      : a_(a),\n#if !defined(NDEBUG)\n        b_(a),\n#endif\n        c_(a) {}\n  int a_, b_, c_;\n};\nZLib::ZLib() {}\nvoid ZLib::Reset() {}\nvoid ZLib::ErrorInit() {\n  Reset();\n}\nvoid Use() {\n  ZLib zlib;\n}\n}  // namespace z\n";

#[test]
fn a_directive_in_an_initialiser_list_keeps_the_namespace() {
    let found = report(&[("zlib.h", HEADER), ("zlib.cc", SOURCE)]);
    let names: Vec<&str> = found
        .entities
        .iter()
        .filter(|e| e.file_path == "zlib.cc")
        .map(|e| e.qualified_name.as_str())
        .collect();
    assert!(names.contains(&"zlib.cc::z::ZLib::ErrorInit"), "{names:?}");
    assert!(names.contains(&"zlib.cc::z::Use"), "{names:?}");
}

#[test]
fn a_member_defined_out_of_line_reaches_its_own_class() {
    let found = report(&[("zlib.h", HEADER), ("zlib.cc", SOURCE)]);
    assert_eq!(
        reached(&found, "zlib.cc", 16),
        vec!["zlib.cc::z::ZLib::Reset [Some(InTree)]".to_string()]
    );
}

#[test]
fn a_construction_reaches_the_constructor_the_source_file_defines() {
    let found = report(&[("zlib.h", HEADER), ("zlib.cc", SOURCE)]);
    assert!(
        reached(&found, "zlib.cc", 19)
            .contains(&"zlib.cc::z::ZLib::ZLib [Some(InTree)]".to_string()),
        "{:?}",
        reached(&found, "zlib.cc", 19)
    );
}
