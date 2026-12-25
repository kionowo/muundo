//! Two things C++ was reading wrongly, and one it cannot read at all.
//!
//! `buffer<char>& buffer_;` had no recorded type, because the collector looked at
//! a field's DIRECT children for a type name and a template type sits one level
//! down — while `plain& p;` worked. In C++ that is most fields. And
//! `static_cast<T>(x)` parsed as a call to a function named `static_cast`, so
//! every cast produced an edge to something nothing declares.
//!
//! Together: fmt 54.5 % -> 57.9 %. What is left there is not resolution — see
//! the parse ceiling in `docs/DESIGN-DECISIONS.md`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-cpp-template-{}-{}",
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

/// Every callee muundo named, with the answer it carries.
fn calls(dir: &Path) -> Vec<(String, String)> {
    muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.to_path_buf(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds")
    .call_edges
    .iter()
    .map(|e| (e.callee.clone(), format!("{:?}", e.resolution)))
    .collect()
}

/// A field whose type is a template carries that type, like any other.
#[test]
fn a_templated_field_carries_its_type() {
    let dir = scratch();
    put(
        &dir,
        "buf.h",
        "namespace fmt {\n\
         namespace detail {\n\
         template <typename T> class buffer {\n\
         \x20public:\n\
         \x20 void push_back(T value) {}\n\
         };\n\
         class plain {\n\
         \x20public:\n\
         \x20 void go(int x) {}\n\
         };\n\
         }\n\
         }\n",
    );
    put(
        &dir,
        "use.cc",
        "#include \"buf.h\"\n\
         namespace fmt {\n\
         namespace detail {\n\
         class streambuf {\n\
         \x20private:\n\
         \x20 buffer<char>& buffer_;\n\
         \x20 plain& plain_;\n\
         \x20public:\n\
         \x20 void templated(char ch) { buffer_.push_back(ch); }\n\
         \x20 void ordinary(int x) { plain_.go(x); }\n\
         };\n\
         }\n\
         }\n",
    );

    let found = calls(&dir);
    for wanted in ["buffer::push_back", "plain::go"] {
        assert!(
            found
                .iter()
                .any(|(callee, answer)| callee.ends_with(wanted) && answer == "Some(InTree)"),
            "{wanted} is reached: {found:?}",
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A cast is not a call.
///
/// `static_cast<T>(x)` transfers control nowhere, which is the only thing a call
/// edge means. The real call on the same line is what the position belongs to.
#[test]
fn a_cast_is_not_a_call() {
    let dir = scratch();
    put(
        &dir,
        "cast.cc",
        "int helper(int v) { return v; }\n\
         \n\
         int go(long ch) {\n\
         \x20 return helper(static_cast<int>(ch)) + sizeof(int);\n\
         }\n",
    );

    let found = calls(&dir);
    for operator_name in ["static_cast", "sizeof"] {
        assert!(
            !found.iter().any(|(callee, _)| callee == operator_name),
            "`{operator_name}` is an operator, not a callee: {found:?}",
        );
    }
    assert!(
        found
            .iter()
            .any(|(callee, answer)| callee.ends_with("::helper") && answer == "Some(InTree)"),
        "and the real call on that line is still there: {found:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}
