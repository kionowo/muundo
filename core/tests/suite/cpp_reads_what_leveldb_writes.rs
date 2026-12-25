//! C++ the way leveldb writes it — each case a call muundo missed, or
//! misplaced, against clang.
//!
//! An assertion macro calls what its expansion calls, arguments substituted:
//! `ASSERT_OK(x)` → `MakeFormatter(IsOK())(…)` runs the `operator()` of what
//! `MakeFormatter` returns. `a == b` on a class runs the `operator==` the tree
//! declares for it. `new T(…)` calls `operator new`, outside; assigning a
//! returned `std::string` calls its `operator=`, outside; a deleted function
//! is never called. A field reached through a pointer types the call on it,
//! the count of arguments picks a constructor, and `T c(F());` calls `F`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A tree of files, analysed: `(file, line, callee, resolution, declaration
/// line)` per edge.
fn answers(files: &[(&str, &str)]) -> Vec<(String, u32, String, String, Option<u32>)> {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir: PathBuf = std::env::temp_dir().join(format!(
        "muundo-cpp-leveldb-{}-{}",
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

const MATCHERS_H: &str = "namespace testing {
class AssertionResult {};
template <typename M>
class PredicateFormatterFromMatcher {
 public:
  explicit PredicateFormatterFromMatcher(M m) : matcher_(m) {}
  template <typename T>
  AssertionResult operator()(const char* value_text, const T& x) const { return AssertionResult(); }
  M matcher_;
};
template <typename M>
inline PredicateFormatterFromMatcher<M> MakePredicateFormatterFromMatcher(M matcher) {
  return PredicateFormatterFromMatcher<M>(matcher);
}
}
#define GTEST_ASSERT_(expression, on_failure) if (expression) ; else on_failure
#define ASSERT_PRED_FORMAT1(pred_format, v1) GTEST_ASSERT_(pred_format(#v1, v1), return)
#define ASSERT_THAT(value, matcher) ASSERT_PRED_FORMAT1(::testing::MakePredicateFormatterFromMatcher(matcher), value)
#define ASSERT_LEVELDB_OK(expression) ASSERT_THAT(expression, IsOK())
";

const DB_CC: &str = "#include \"matchers.h\"
#include <string>
namespace leveldb {
class Status { public: std::string ToString() const { return \"\"; } };
int IsOK() { return 0; }
class Slice { public: Slice(const char* d) {} };
inline bool operator==(const Slice& x, const Slice& y) { return true; }
class Writer {
 public:
  explicit Writer(int* dest) {}
  Writer& operator=(const Writer&) = delete;
};
class Batch {
 public:
  Batch();
  Batch(const Batch&) = default;
};
Batch::Batch() {}
struct Stats { void Done() {} };
struct Thread { Stats stats; };
class Comparator {};
const Comparator* BytewiseComparator() { return nullptr; }
class Table { public: explicit Table(const Comparator* c) {} int Offset() { return 0; } };
Status Open() { return Status(); }
void Test(Thread* thread, Writer* log_, int* file) {
  ASSERT_LEVELDB_OK(Open());
  Slice name(\"open\");
  if (name == Slice(\"open\")) {}
  log_ = new Writer(file);
  Status s;
  std::string result;
  result = s.ToString();
  Batch batch;
  thread->stats.Done();
  Table c(BytewiseComparator());
  c.Offset();
}
}
";

/// Each rule, on the line clang records it.
#[test]
fn leveldb_s_assertions_comparisons_allocations_and_fields() {
    let found = answers(&[("matchers.h", MATCHERS_H), ("db.cc", DB_CC)]);
    let at = |line| on(&found, "db.cc", line);
    assert!(
        at(26).iter().any(
            |a| a.contains("PredicateFormatterFromMatcher::operator()") && a.contains("InTree")
        ),
        "{:?}",
        at(26)
    );
    assert!(
        at(28)
            .iter()
            .any(|a| a.contains("::operator==") && a.ends_with("@Some(7)")),
        "{:?}",
        at(28)
    );
    assert!(
        at(29)
            .iter()
            .any(|a| a.starts_with("operator new [Some(Outside)]")),
        "{:?}",
        at(29)
    );
    assert!(
        at(29).iter().all(|a| !a.contains("Writer::operator=")),
        "{:?}",
        at(29)
    );
    assert!(
        at(32)
            .iter()
            .any(|a| a.starts_with("operator= [Some(Outside)]")),
        "{:?}",
        at(32)
    );
    assert!(
        at(33)
            .iter()
            .any(|a| a.contains("Batch::Batch") && a.ends_with("@Some(18)")),
        "{:?}",
        at(33)
    );
    assert!(
        at(34)
            .iter()
            .any(|a| a.starts_with("db.cc::leveldb::Stats::Done [Some(InTree)]")),
        "{:?}",
        at(34)
    );
    assert!(
        at(35)
            .iter()
            .any(|a| a.starts_with("db.cc::leveldb::BytewiseComparator [Some(InTree)]")),
        "{:?}",
        at(35)
    );
    assert!(
        at(36)
            .iter()
            .any(|a| a.starts_with("db.cc::leveldb::Table::Offset [Some(InTree)]")),
        "{:?}",
        at(36)
    );
}

/// `Iterator* iter` written bare in `namespace ns` is `ns::Iterator`, whose
/// methods are pure — never the `Iterator` nested in `SkipList`, which a bare
/// name reaches only from inside `SkipList`: leveldb's `iter->Seek(…)` named
/// `SkipList::Iterator::Seek` 56 times. Inside `SkipList` the nested one is
/// the one meant.
#[test]
fn a_bare_type_name_never_reaches_a_class_nested_in_another_class() {
    let iterator_h = "namespace ns {\nclass Iterator {\n public:\n  virtual ~Iterator();\n  virtual void Seek(int k) = 0;\n};\n}  // namespace ns\n";
    let skiplist_h = "namespace ns {\nclass SkipList {\n public:\n  class Iterator {\n   public:\n    void Seek(int k);\n  };\n  void Find();\n};\ninline void SkipList::Iterator::Seek(int k) {}\ninline void SkipList::Find() {\n  Iterator* it = nullptr;\n  it->Seek(3);\n}\n}  // namespace ns\n";
    let bench = "#include \"skiplist.h\"\n#include \"iterator.h\"\nnamespace ns {\nIterator* Make();\nvoid Run() {\n  Iterator* iter = Make();\n  iter->Seek(1);\n}\n}  // namespace ns\n";
    let found = answers(&[
        ("iterator.h", iterator_h),
        ("skiplist.h", skiplist_h),
        ("bench.cc", bench),
    ]);
    let nested = "skiplist.h::ns::SkipList::Iterator::Seek";
    let at = on(&found, "bench.cc", 7);
    assert!(at.iter().all(|a| !a.contains(nested)), "{at:?}");
    let inside = on(&found, "skiplist.h", 13);
    assert!(inside.iter().any(|a| a.contains(nested)), "{inside:?}");
}

/// A namespace is open: `snappy::Uncompress(&source, &sink)` in the test,
/// which declares its own two-argument `snappy::Uncompress(const
/// std::string&, std::string*)`, may be `snappy.cc`'s `Uncompress(Source*,
/// Sink*)` as well — the count of arguments does not decide, and the call is
/// left open rather than given to the caller's own file. The three-argument
/// call has one taker, `snappy.cc`'s.
#[test]
fn a_namespace_overload_in_another_file_leaves_the_count_undecided() {
    let header = "#include <string>\nnamespace snappy {\nclass Source;\nclass Sink;\nbool Uncompress(const char* c, size_t n, std::string* out);\nbool Uncompress(Source* c, Sink* u);\n}  // namespace snappy\n";
    let library = "#include \"snappy.h\"\nnamespace snappy {\nbool Uncompress(const char* c, size_t n, std::string* out) { return true; }\nbool Uncompress(Source* c, Sink* u) { return true; }\n}  // namespace snappy\n";
    let test = "#include \"snappy.h\"\nnamespace snappy {\nbool Uncompress(const std::string& c, std::string* u) {\n  return snappy::Uncompress(c.data(), c.size(), u);\n}\nvoid Verify(Source* source, Sink* sink) {\n  snappy::Uncompress(source, sink);\n}\n}  // namespace snappy\n";
    let found = answers(&[
        ("snappy.h", header),
        ("snappy.cc", library),
        ("snappy_unittest.cc", test),
    ]);
    let at = on(&found, "snappy_unittest.cc", 7);
    assert!(
        at.iter()
            .all(|a| !a.contains("snappy_unittest.cc::snappy::Uncompress")),
        "{at:?}"
    );
    let three = on(&found, "snappy_unittest.cc", 4);
    assert!(
        three
            .iter()
            .any(|a| a.starts_with("snappy.cc::snappy::Uncompress [Some(InTree)]")),
        "{three:?}"
    );
}

/// fmt's `file_print_buffer<>(f)`: the class template is specialized, and the
/// template arguments pick the declaration — the specialization's constructor
/// ran, outside the primary's span. Left open. A template the tree does not
/// specialize keeps its answer.
#[test]
fn a_specialized_class_template_is_no_answer_and_a_plain_one_is() {
    let header = "namespace fmt {\ntemplate <typename F, class = void> class file_print_buffer {\n public:\n  explicit file_print_buffer(F*) {}\n};\ntemplate <typename F> class file_print_buffer<F, int> {\n public:\n  explicit file_print_buffer(F* f) {}\n};\ntemplate <typename T> class plain_buffer {\n public:\n  explicit plain_buffer(T* t) {}\n};\n}  // namespace fmt\n";
    let user = "#include \"print.h\"\nnamespace fmt {\nvoid print(int* f) {\n  auto a = file_print_buffer<int>(f);\n  auto b = plain_buffer<int>(f);\n}\n}  // namespace fmt\n";
    let found = answers(&[("print.h", header), ("print.cc", user)]);
    let at = on(&found, "print.cc", 4);
    assert!(at.iter().all(|a| !a.contains("InTree")), "{at:?}");
    let plain = on(&found, "print.cc", 5);
    assert!(
        plain
            .iter()
            .any(|a| a.contains("plain_buffer") && a.contains("InTree")),
        "{plain:?}"
    );
}

/// A bare `F(1)` in `a.cc` beside a `b.cc` declaring `ns::F(const char*, int
/// = 0)` in the same namespace: the count does not decide, and the caller's
/// own file is no answer either.
#[test]
fn a_bare_call_with_a_namespace_overload_elsewhere_is_left_open() {
    let found = answers(&[
        ("a.cc", "namespace ns {\nint F(int x) { return x; }\nint Run() {\n  return F(1);\n}\n}  // namespace ns\n"),
        ("b.cc", "namespace ns {\nint F(const char* s, int n = 0) { return n; }\n}  // namespace ns\n"),
    ]);
    let at = on(&found, "a.cc", 4);
    assert!(at.iter().all(|a| !a.contains("InTree")), "{at:?}");
}
