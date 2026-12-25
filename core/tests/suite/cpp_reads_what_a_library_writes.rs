//! Four shapes every published C++ library writes, and muundo read none of
//! them.
//!
//! A visibility macro before a class name, an object passed by const reference,
//! a lock built on the stack, and a type declared in a header. Measured against
//! clang: leveldb goes from 38.7 % of its in-tree calls to 67.8 %, and fmt from
//! 50.1 % to 57.3 %.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-cpp-library-{}-{}",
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
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("parent dir");
    }
    std::fs::write(path, body).expect("write");
}

/// Every callee muundo named on one line of one file.
fn at(report: &muundo_core::models::AnalysisReport, file: &str, line: u32) -> String {
    report
        .call_edges
        .iter()
        .filter(|e| e.file_path == file && e.line_number == line)
        .map(|e| format!("{} [{:?}]", e.callee, e.resolution))
        .collect::<Vec<_>>()
        .join(",")
}

/// Analyse a tree that only this test wrote.
fn analysed(dir: &Path) -> muundo_core::models::AnalysisReport {
    muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.to_path_buf(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds")
}

/// `class LEVELDB_EXPORT Status { … };` — the macro every library with a
/// published ABI writes, which no grammar can tell from a type name.
///
/// tree-sitter reads the whole declaration as a FUNCTION whose type is a class
/// called `LEVELDB_EXPORT`, so the class, its methods and every call to them
/// disappear.
#[test]
fn a_visibility_macro_does_not_hide_a_class() {
    let dir = scratch();
    put(
        &dir,
        "status.h",
        "#define LEVELDB_EXPORT __attribute__((visibility(\"default\")))\n\
         namespace leveldb {\n\
         class LEVELDB_EXPORT Status {\n\
         \x20public:\n\
         \x20 bool ok() const { return true; }\n\
         };\n\
         }\n",
    );
    put(
        &dir,
        "use.cc",
        "#include \"status.h\"\n\
         namespace leveldb {\n\
         bool go(Status s) { return s.ok(); }\n\
         }\n",
    );

    let report = analysed(&dir);
    assert!(
        report
            .entities
            .iter()
            .any(|e| e.qualified_name.ends_with("leveldb::Status::ok")),
        "the class and its method are read",
    );
    assert!(
        at(&report, "use.cc", 3).contains("Status::ok"),
        "and the call reaches it: {}",
        at(&report, "use.cc", 3),
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `const T& p` and `T* p` — how C++ passes an object. The name sits inside a
/// `reference_declarator` or a `pointer_declarator` rather than beside the
/// type.
#[test]
fn a_reference_or_pointer_parameter_keeps_its_type() {
    let dir = scratch();
    put(
        &dir,
        "a.cc",
        "class Thing {\n public:\n  bool fine() const { return true; }\n};\n\
         bool byref(const Thing& t) { return t.fine(); }\n\
         bool byptr(Thing* t) { return t->fine(); }\n\
         bool byvalue(Thing t) { return t.fine(); }\n",
    );

    let report = analysed(&dir);
    for line in [5, 6, 7] {
        assert!(
            at(&report, "a.cc", line).contains("Thing::fine"),
            "line {line}: {}",
            at(&report, "a.cc", line),
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// `MutexLock l(&mutex_);` runs a constructor, and it is how C++ takes a lock,
/// opens a file or wraps a buffer. The type is declared in a header, which is
/// where C++ puts a class.
#[test]
fn a_lock_built_on_the_stack_is_a_call() {
    let dir = scratch();
    put(
        &dir,
        "lock.h",
        "class Mutex { public: void Lock() {} };\n\
         class SCOPED_LOCKABLE MutexLock {\n\
         \x20public:\n\
         \x20 explicit MutexLock(Mutex* mu) : mu_(mu) { mu_->Lock(); }\n\
         \x20private:\n\
         \x20 Mutex* mu_;\n\
         };\n",
    );
    put(
        &dir,
        "use.cc",
        "#include \"lock.h\"\n\
         class Holder {\n\
         \x20public:\n\
         \x20 void braces() { MutexLock m{&mutex_}; }\n\
         \x20 void parens() { MutexLock l(&mutex_); }\n\
         \x20 void heap() { MutexLock* p = new MutexLock(&mutex_); (void)p; }\n\
         \x20private:\n\
         \x20 Mutex mutex_;\n\
         };\n",
    );

    let report = analysed(&dir);
    for line in [4, 5, 6] {
        assert!(
            at(&report, "use.cc", line).contains("lock.h::MutexLock")
                && at(&report, "use.cc", line).contains("InTree"),
            "line {line}: {}",
            at(&report, "use.cc", line),
        );
    }
    // `Thing t;` passes nothing and stays out: a default constructor may not
    // exist, and nothing in the line says a call happened.
    let _ = std::fs::remove_dir_all(&dir);
}
