//! Two C++ placements the clang oracle disagreed with once more of fmt read.
//!
//! A constructor the class only declares is the definition's, and a call on a
//! class template the tree specializes names no one member.

use muundo_core::models::CallResolution;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-cpp-resolver-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

fn analysed(dir: &std::path::Path) -> muundo_core::models::AnalysisReport {
    muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.to_path_buf(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds")
}

/// fmt's `fmt::file(test_file, file::RDONLY)`: `os.h` declares `file(cstring_view
/// path, int oflag);` and `os.cc` defines it. clang names the definition in
/// `os.cc`, and the call was answered with the class span in `os.h`, which
/// holds no such line. A constructor the class writes inline stays the class's.
#[test]
fn a_constructor_the_class_only_declares_is_the_definitions() {
    let dir = scratch();
    std::fs::write(
        dir.join("file.h"),
        "class File {\n public:\n  File(int path, int oflag);\n  File() {}\n};\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("file.cc"),
        "#include \"file.h\"\nFile::File(int path, int oflag) {}\n\
         void open_it() {\n  File f = File(1, 2);\n  File g = File();\n}\n",
    )
    .unwrap();
    let report = analysed(&dir);
    let at = |line: u32| {
        report
            .call_edges
            .iter()
            .find(|e| e.file_path == "file.cc" && e.line_number == line)
            .map(|e| (e.callee.clone(), e.resolution))
            .expect("an edge")
    };
    let (callee, resolution) = at(4);
    assert_eq!(callee, "file.cc::File::File", "{callee}");
    assert_eq!(resolution, Some(CallResolution::InTree));
    // The inline default constructor is inside the class's own span.
    let (callee, _) = at(5);
    assert_eq!(callee, "file.h::File", "{callee}");
}

/// fmt's `underlying_.format(…)` on a `formatter<string_type, Char>`: the tree
/// specializes `formatter`, and a test file defines
/// `auto fmt::formatter<incomplete_type>::format(…)` away from the class. The
/// call reaches whichever specialization the arguments pick, and was answered
/// with that one definition.
#[test]
fn a_member_defined_away_from_a_specialization_is_not_where_a_call_lands() {
    let dir = scratch();
    std::fs::write(
        dir.join("fmt.h"),
        "template <typename T> struct formatter;\n\
         template <> struct formatter<int> { int format(int v); };\n\
         template <typename Char> struct wrapper {\n\
         \x20 formatter<Char> underlying_;\n\
         \x20 int use(int v) { return underlying_.format(v); }\n\
         };\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("fmt-test.cc"),
        "#include \"fmt.h\"\nint formatter<int>::format(int v) { return v; }\n",
    )
    .unwrap();
    let report = analysed(&dir);
    let edge = report
        .call_edges
        .iter()
        .find(|e| e.file_path == "fmt.h" && e.line_number == 5)
        .expect("the call");
    assert_ne!(
        edge.resolution,
        Some(CallResolution::InTree),
        "{}",
        edge.callee
    );
}
