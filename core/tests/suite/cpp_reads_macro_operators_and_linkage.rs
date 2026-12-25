//! C++ the way snappy writes its tests — each case a call muundo missed
//! against clang.
//!
//! `LOG(WARNING) << "lost " << err;` calls the `operator<<` of the class the
//! macro builds; `CHECK(ok)` calls the `operator&` its body writes. A macro
//! called as a statement at file scope leaves the rest of the file readable.
//! A function in an anonymous namespace is its file's alone. A construction
//! written with its namespace reaches the constructor, and a deleted one is
//! none. A member defined outside its class template finds its class.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A tree of files, analysed: `(file, line, callee, resolution, declaration
/// line)` per edge.
fn answers(files: &[(&str, &str)]) -> Vec<(String, u32, String, String, Option<u32>)> {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir: PathBuf = std::env::temp_dir().join(format!(
        "muundo-cpp-macro-operators-{}-{}",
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

const LOG_H: &str = "namespace snappy {
class LogMessage {
 public:
  LogMessage() = default;
  LogMessage &operator<<(const std::string &message);
  LogMessage &operator<<(int number);
};
class LogMessageCrash : public LogMessage {
 public:
  LogMessageCrash() = default;
};
class LogMessageVoidify {
 public:
  void operator&(const LogMessage &) {}
};
#define CRASH_UNLESS(condition) \\
  (condition) ? (void)0 : snappy::LogMessageVoidify() & snappy::LogMessageCrash()
#define LOG(level) LogMessage()
#define CHECK(cond) CRASH_UNLESS(cond)
}
";

const LOG_CC: &str = "#include \"log.h\"
#include <string>
namespace snappy {
LogMessage &LogMessage::operator<<(const std::string &message) { return *this; }
LogMessage &LogMessage::operator<<(int number) { return *this; }
void Use(bool ok) {
  int err = 3;
  LOG(WARNING) << \"lost \" << err;
  CHECK(ok);
}
}
";

/// The `<<` after `LOG(…)` are the `operator<<` of the `LogMessage` it
/// builds, told apart by what each takes; `CHECK(ok)` writes
/// `LogMessageVoidify() & LogMessageCrash()`.
#[test]
fn a_macro_call_reaches_the_operators_of_what_it_builds() {
    let found = answers(&[("log.h", LOG_H), ("log.cc", LOG_CC)]);
    let logged = on(&found, "log.cc", 8);
    assert!(
        logged
            .iter()
            .any(|a| a.contains("LogMessage::operator<<") && a.ends_with("@Some(4)")),
        "{logged:?}"
    );
    assert!(
        logged
            .iter()
            .any(|a| a.contains("LogMessage::operator<<") && a.ends_with("@Some(5)")),
        "{logged:?}"
    );
    let checked = on(&found, "log.cc", 9);
    assert!(
        checked
            .iter()
            .any(|a| a.contains("LogMessageVoidify::operator&") && a.ends_with("@Some(14)")),
        "{checked:?}"
    );
}

const LIB_H: &str = "namespace snappy {
class Writer {
 public:
  explicit Writer(int* dest);
  Writer(const Writer&) = delete;
};
bool Uncompress(const char* c, int n);
}
";

const LIB_CC: &str = "#include \"lib.h\"
namespace snappy {
Writer::Writer(int* dest) {}
bool Uncompress(const char* c, int n) { return true; }
}
";

const TOOL_CC: &str = "#include \"lib.h\"
SNAPPY_FLAG(int32_t, bytes, -1,
            \"How many bytes\");
namespace snappy {
namespace {
bool Uncompress(const char* c, int n) { return false; }
}  // namespace
void CompressFile(const char* f) {}
}  // namespace snappy
int main() { snappy::CompressFile(\"x\"); }
";

const TEST_CC: &str = "#include \"lib.h\"
namespace snappy {
void Test(const char* c) {
  snappy::Writer w(nullptr);
  snappy::Uncompress(c, 4);
}
}
";

/// `SNAPPY_FLAG(…);` no longer hides `tool.cc`'s namespace; its anonymous
/// `Uncompress` is not the one `test.cc` calls; `snappy::Writer w(…)`
/// reaches the constructor `lib.cc` defines, the deleted copy left aside.
#[test]
fn file_scope_macros_anonymous_namespaces_and_qualified_constructions() {
    let found = answers(&[
        ("lib.h", LIB_H),
        ("lib.cc", LIB_CC),
        ("tool.cc", TOOL_CC),
        ("test.cc", TEST_CC),
    ]);
    let main = on(&found, "tool.cc", 10);
    assert!(
        main.iter()
            .any(|a| a.starts_with("tool.cc::snappy::CompressFile [Some(InTree)]")),
        "{main:?}"
    );
    let built = on(&found, "test.cc", 4);
    assert!(
        built
            .iter()
            .any(|a| a.starts_with("lib.cc::snappy::Writer::Writer [Some(InTree)]")),
        "{built:?}"
    );
    let called = on(&found, "test.cc", 5);
    assert!(
        called
            .iter()
            .any(|a| a.starts_with("lib.cc::snappy::Uncompress [Some(InTree)]")),
        "{called:?}"
    );
}

const SCATTERED: &str = "namespace snappy {
template <typename Allocator>
class Scattered {
 public:
  int Size() const { return 0; }
  bool Slow();
};
template <typename Allocator>
bool Scattered<Allocator>::Slow() {
  return Size() > 0;
}
}
";

/// `Scattered<Allocator>::Slow` is a member of `Scattered`: its bare
/// `Size()` is the class's.
#[test]
fn a_member_defined_outside_its_class_template_finds_the_class() {
    let found = answers(&[("scattered.h", SCATTERED)]);
    let at = on(&found, "scattered.h", 10);
    assert!(
        at.iter()
            .any(|a| a.starts_with("scattered.h::snappy::Scattered::Size [Some(InTree)]")),
        "{at:?}"
    );
}
