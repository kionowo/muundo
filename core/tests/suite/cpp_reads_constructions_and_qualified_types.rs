//! C++ the way snappy, tinyxml2 and fmt write it — each case a call muundo
//! missed, or misplaced, against clang.
//!
//! `Reader r(source);` in a function body builds a `Reader`, though the
//! grammar reads a prototype; `Options{}` builds one too, and the number of
//! arguments names the constructor. A type written `internal::WorkingMemory`
//! is a type. A qualified free function overloaded across files is the one
//! that takes the arguments. A member defined outside its class returns what
//! is written before its owner. A macro in front of a constructor leaves the
//! class around it whole.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A tree of files, analysed: `(file, line, callee, resolution, declaration
/// line)` per edge.
fn answers(files: &[(&str, &str)]) -> Vec<(String, u32, String, String, Option<u32>)> {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir: PathBuf = std::env::temp_dir().join(format!(
        "muundo-cpp-constructions-{}-{}",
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

const BUILT: &str = "namespace n {
class Dec {
 public:
  explicit Dec(int* r) : r_(r) {}
  bool Read(int* x) { return true; }
  int* r_;
};
class Opts {
 public:
  constexpr Opts() = default;
  constexpr explicit Opts(int l) : l_(l) {}
  int l_ = 1;
};
class Timer {
 public:
  void Start() {}
};
bool Use(int* r, int q) {
  Dec decompressor(r);
  Opts{};
  Opts o(q);
  Timer a, b;
  b.Start();
  int x;
  return decompressor.Read(&x);
}
}
";

/// `Dec decompressor(r);` runs `Dec`'s constructor and types `decompressor`;
/// `Opts{}` and `Opts o(q)` are told apart by their arguments; `b` in
/// `Timer a, b;` is a `Timer`.
#[test]
fn a_construction_the_grammar_reads_as_a_prototype_builds_the_object() {
    let found = answers(&[("a.cc", BUILT)]);
    assert_eq!(
        on(&found, "a.cc", 19),
        vec!["a.cc::n::Dec::Dec [Some(InTree)] @None".to_string()]
    );
    assert_eq!(
        on(&found, "a.cc", 20),
        vec!["a.cc::n::Opts::Opts [Some(InTree)] @Some(10)".to_string()]
    );
    assert_eq!(
        on(&found, "a.cc", 21),
        vec!["a.cc::n::Opts::Opts [Some(InTree)] @Some(11)".to_string()]
    );
    assert_eq!(
        on(&found, "a.cc", 23),
        vec!["a.cc::n::Timer::Start [Some(InTree)] @None".to_string()]
    );
    assert_eq!(
        on(&found, "a.cc", 25),
        vec!["a.cc::n::Dec::Read [Some(InTree)] @None".to_string()]
    );
}

const MEMORY_H: &str = "namespace snappy {
namespace internal {
class WorkingMemory {
 public:
  char* GetScratchInput() const { return input_; }
 private:
  char* input_;
};
}
bool IsValid(const char* c, int n);
}
";

const MEMORY_CC: &str = "#include \"memory.h\"
namespace snappy {
bool IsValid(const char* c, int n) { return true; }
static int Inner(internal::WorkingMemory* wmem) {
  return wmem->GetScratchInput() ? 1 : 0;
}
}
";

const MEMORY_TEST: &str = "#include \"memory.h\"
namespace snappy {
bool IsValid(const char* c) {
  return snappy::IsValid(c, 1);
}
}
";

/// `internal::WorkingMemory* wmem` types `wmem`; `snappy::IsValid(c, 1)` in a
/// file declaring a one-argument `snappy::IsValid` is the library's two.
#[test]
fn a_qualified_type_types_and_a_qualified_call_takes_its_arguments() {
    let found = answers(&[
        ("memory.h", MEMORY_H),
        ("memory.cc", MEMORY_CC),
        ("memory_test.cc", MEMORY_TEST),
    ]);
    assert_eq!(
        on(&found, "memory.cc", 5),
        vec![
            "memory.h::snappy::internal::WorkingMemory::GetScratchInput [Some(InTree)] @None"
                .to_string()
        ]
    );
    assert_eq!(
        on(&found, "memory_test.cc", 4),
        vec!["memory.cc::snappy::IsValid [Some(InTree)] @None".to_string()]
    );
}

const ELEMENT_H: &str = "class XMLElement {
 public:
  const char* GetText() const;
};
";

const ELEMENT_CC: &str = "#include \"element.h\"
const char* XMLElement::GetText() const { return 0; }
";

const XMLTEST: &str = "#include \"element.h\"
bool XMLTest (const char* testString, const char* expected, const char* found, bool echo=true )
{
  return true;
}
template< class T > bool XMLTest( const char* testString, T expected, T found, bool echo=true )
{
  return true;
}
void Use(const XMLElement* element) {
  XMLTest( \"GetText\", \"text\", element->GetText() );
}
";

/// `const char* XMLElement::GetText()` returns a `const char*`, so the
/// call passing it reaches no template: the plain overload takes it.
#[test]
fn a_member_defined_out_of_line_returns_what_precedes_its_owner() {
    let found = answers(&[
        ("element.h", ELEMENT_H),
        ("element.cc", ELEMENT_CC),
        ("xmltest.cc", XMLTEST),
    ]);
    assert!(
        on(&found, "xmltest.cc", 11)
            .iter()
            .all(|a| !a.ends_with("@Some(6)")),
        "{:?}",
        on(&found, "xmltest.cc", 11)
    );
}

const ARGS_H: &str = "namespace fmt {
namespace detail {
template <typename = void> struct node {
  virtual ~node() = default;
};
class dynamic_arg_list {
  template <typename T> struct typed_node : node<> {
    T value;
    template <typename Arg>
    FMT_CONSTEXPR typed_node(const Arg& arg) : value(arg) {}
  };
 public:
  template <typename T, typename Arg> auto push(const Arg& arg) -> const T& {
    return arg;
  }
};
}  // namespace detail
void after() {}
}
";

/// `FMT_CONSTEXPR typed_node(…) : value(arg) {}` is a constructor: the
/// class and namespace around it close where the source closes them.
#[test]
fn a_macro_before_a_constructor_leaves_the_class_whole() {
    let dir: PathBuf =
        std::env::temp_dir().join(format!("muundo-cpp-macro-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("dir");
    std::fs::write(dir.join("args.h"), ARGS_H).expect("write");
    let names: Vec<String> = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir,
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds")
    .entities
    .iter()
    .map(|e| e.qualified_name.clone())
    .collect();
    assert!(
        names.contains(&"args.h::fmt::detail::dynamic_arg_list::push".to_string()),
        "{names:?}"
    );
    assert!(
        names.contains(&"args.h::fmt::after".to_string()),
        "{names:?}"
    );
}

const MUTEX: &str = "namespace port {
class Mutex {
 public:
  void Lock() EXCLUSIVE_LOCK_FUNCTION() { }
  void Unlock() UNLOCK_FUNCTION() { }
};
}
class Holder {
  port::Mutex mu_;
  void Change(int s) LOCKS_EXCLUDED(mu_) {
    mu_.Lock();
    if (s) ASSERT_TRUE(s);
  }
};
";

/// `void Lock() EXCLUSIVE_LOCK_FUNCTION() { }` declares `Lock`: the macro
/// after the parameters is an attribute, and `mu_.Lock()` reaches it.
#[test]
fn an_annotation_after_the_parameters_keeps_the_method() {
    let found = answers(&[("mutex.h", MUTEX)]);
    assert_eq!(
        on(&found, "mutex.h", 11),
        vec!["mutex.h::port::Mutex::Lock [Some(InTree)] @None".to_string()]
    );
}

const FIXTURE: &str = "namespace leveldb {
class Base {
 public:
  int Reopen() { return 0; }
};
class DBTest : public Base {
 public:
  int Put(int k) { return k; }
};
TEST_F(DBTest, Empty) {
  Put(1);
  Reopen();
}
}
";

/// A bare call in a `TEST_F(DBTest, …)` body is a member of the fixture, or
/// of a base of it.
#[test]
fn a_bare_call_in_a_fixture_test_is_the_fixtures_member() {
    let found = answers(&[("db_test.cc", FIXTURE)]);
    assert_eq!(
        on(&found, "db_test.cc", 11),
        vec!["db_test.cc::leveldb::DBTest::Put [Some(InTree)] @None".to_string()]
    );
    assert_eq!(
        on(&found, "db_test.cc", 12),
        vec!["db_test.cc::leveldb::Base::Reopen [Some(InTree)] @None".to_string()]
    );
}

const DB_H: &str = "namespace port {
class Mutex {
 public:
  void Lock() {}
};
}
class Status {
 public:
  Status() {}
  Status(const Status& rhs);
  Status& operator=(const Status& rhs);
  Status& operator=(Status&& rhs) noexcept;
  bool ok() const { return true; }
};
inline Status::Status(const Status& rhs) {}
inline Status& Status::operator=(const Status& rhs) { return *this; }
inline Status& Status::operator=(Status&& rhs) noexcept { return *this; }
class Lock {
 public:
  explicit Lock(port::Mutex* mu) {}
  Lock(const Lock&) = delete;
};
class DBImpl {
 public:
  Status Write();
  void Run();
 private:
  port::Mutex mutex_;
  Status bg_error_ GUARDED_BY(mutex_);
};
";

const PORT_EXAMPLE_H: &str = "namespace port {
class Mutex {
 public:
  void Lock();
};
}
";

const DB_CC: &str = "#include \"db.h\"
Status DBImpl::Write() { return Status(); }
void DBImpl::Run() {
  mutex_.Lock();
  Lock l(&mutex_);
  Status s;
  s = Write();
  s = bg_error_;
  if (bg_error_.ok()) {}
}
";

/// In a method defined in the `.cc`: a field the `.h` declares types its
/// receiver, the `port::Mutex` an include reaches is the one, a deleted
/// constructor is no candidate, and `s = Write()` moves where `s = bg_error_`
/// copies.
#[test]
fn a_method_defined_in_the_source_file_reads_its_class() {
    let found = answers(&[
        ("db.h", DB_H),
        ("port_example.h", PORT_EXAMPLE_H),
        ("db.cc", DB_CC),
    ]);
    assert_eq!(
        on(&found, "db.cc", 4),
        vec!["db.h::port::Mutex::Lock [Some(InTree)] @None".to_string()]
    );
    assert_eq!(
        on(&found, "db.cc", 5),
        vec!["db.h::Lock::Lock [Some(InTree)] @Some(20)".to_string()]
    );
    assert!(
        on(&found, "db.cc", 7)
            .contains(&"db.h::Status::operator= [Some(InTree)] @Some(17)".to_string()),
        "{:?}",
        on(&found, "db.cc", 7)
    );
    assert_eq!(
        on(&found, "db.cc", 8),
        vec!["db.h::Status::operator= [Some(InTree)] @Some(16)".to_string()]
    );
    assert_eq!(
        on(&found, "db.cc", 9),
        vec!["db.h::Status::ok [Some(InTree)] @None".to_string()]
    );
}

const TEST_F_FIXTURE: &str = "class LogTest {
 public:
  LogTest() {}
};
TEST_F(LogTest, Empty) {
}
";

/// `TEST_F(LogTest, Empty)` builds a `LogTest`: its constructor runs.
#[test]
fn a_fixture_test_builds_its_fixture() {
    let found = answers(&[("log_test.cc", TEST_F_FIXTURE)]);
    assert_eq!(
        on(&found, "log_test.cc", 5),
        vec!["log_test.cc::LogTest::LogTest [Some(InTree)] @None".to_string()]
    );
}

const DOC_H: &str = "class XMLDocument {
 public:
  int Parse( const char* xml, int nBytes=-1 );
 private:
  void Parse();
};
";

const DOC_CPP: &str = "#include \"doc.h\"
int XMLDocument::Parse( const char* xml, int nBytes )
{
  return 0;
}
void XMLDocument::Parse()
{
}
void Use(XMLDocument& doc) {
  doc.Parse( \"<a/>\" );
}
";

/// `doc.Parse(xml)` reaches the two-parameter `Parse` defined in the `.cpp`:
/// its default is written on the declaration in the class body.
#[test]
fn a_default_the_class_body_writes_counts_for_the_definition() {
    let found = answers(&[("doc.h", DOC_H), ("doc.cpp", DOC_CPP)]);
    assert_eq!(
        on(&found, "doc.cpp", 10),
        vec!["doc.cpp::XMLDocument::Parse [Some(InTree)] @Some(2)".to_string()]
    );
}

const LUA_H: &str = "#define LUA_API extern
typedef struct lua_State lua_State;
LUA_API int   (lua_gettop) (lua_State *L);
";

const LAPI_C: &str = "#include \"lua.h\"
LUA_API int lua_gettop (lua_State *L) {
  return 0;
}
";

const LAUXLIB_C: &str = "#include \"lua.h\"
int aux (lua_State *L) {
  return lua_gettop(L);
}
";

/// `LUA_API int (lua_gettop) (lua_State *L);` declares `lua_gettop`: a call
/// from another file reaches its definition.
#[test]
fn a_c_name_declared_in_parentheses_is_declared() {
    let found = answers(&[
        ("lua.h", LUA_H),
        ("lapi.c", LAPI_C),
        ("lauxlib.c", LAUXLIB_C),
    ]);
    assert_eq!(
        on(&found, "lauxlib.c", 3),
        vec!["lapi.c::lua_gettop [Some(InTree)] @None".to_string()]
    );
}

/// `TEST(Snappy, Simple)` registers a factory building the class the macro
/// declares on that line: the call names the test's own line.
#[test]
fn a_test_registers_itself() {
    let found = answers(&[(
        "snappy_unittest.cc",
        "namespace snappy {\nTEST(Snappy, One) {\n  int x = 0;\n}\nTEST(Snappy, Two) {\n  int y = 0;\n}\n}\n",
    )]);
    assert_eq!(
        on(&found, "snappy_unittest.cc", 5),
        vec!["snappy_unittest.cc::snappy::TEST [Some(InTree)] @Some(5)".to_string()]
    );
}

const XMLTEST_ENUM: &str = "enum XMLError { XML_SUCCESS, XML_NO_ATTRIBUTE };
class XMLDocument {
 public:
  bool Error() const { return false; }
};
bool XMLTest (const char* testString, const char* expected, const char* found, bool echo=true )
{
  return true;
}
bool XMLTest(const char* testString, XMLError expected, XMLError found, bool echo = true)
{
  return true;
}
bool XMLTest(const char* testString, bool expected, bool found, bool echo = true)
{
  return true;
}
template< class T > bool XMLTest( const char* testString, T expected, T found, bool echo=true )
{
  return true;
}
void Use(XMLDocument& doc, XMLError queryResult) {
  XMLTest( \"Double whitespace\", false, doc.Error() );
  XMLTest( \"Query\", XML_SUCCESS, queryResult );
}
";

/// The arguments write the first parameters exactly, the rest defaulted:
/// `XMLTest("x", false, doc.Error())` is the `bool` overload, and an enum
/// variant, `XML_SUCCESS`, is an argument of its enum's type.
#[test]
fn an_overload_the_arguments_write_with_defaults_after() {
    let found = answers(&[("xmltest.cpp", XMLTEST_ENUM)]);
    assert!(
        on(&found, "xmltest.cpp", 23)
            .iter()
            .any(|a| a.ends_with("@Some(14)")),
        "{:?}",
        on(&found, "xmltest.cpp", 23)
    );
    assert!(
        on(&found, "xmltest.cpp", 24)
            .iter()
            .any(|a| a.ends_with("@Some(10)")),
        "{:?}",
        on(&found, "xmltest.cpp", 24)
    );
}

const XMLTEST_TEMPLATE: &str = "enum XMLError { XML_SUCCESS, XML_NO_ATTRIBUTE };
const char* Value();
bool XMLTest(const char* testString, const char* expected, const char* found, bool echo = true) {
  return true;
}
bool XMLTest(const char* testString, bool expected, bool found, bool echo = true) {
  return true;
}
template <class T> bool XMLTest(const char* testString, T expected, T found, bool echo = true) {
  return true;
}
namespace detail {
template <typename Char, typename OutputIt, typename F>
auto write_padded(OutputIt out, int size, int width, F&& f) -> OutputIt { return out; }
template <typename Char, typename OutputIt, typename F>
auto write_padded(OutputIt out, int size, F&& f) -> OutputIt { return out; }
template <typename OutputIt>
auto use(OutputIt out) -> OutputIt { return write_padded<char>(out, 1, 2); }
}
void Use(int* first, XMLError queryResult) {
  XMLTest(\"New element\", true, first != 0);
  XMLTest(\"Dream\", \"xml version\", Value());
  XMLTest(\"Query\", static_cast<int>(XML_SUCCESS), queryResult);
}
";

/// C++ chooses among a function and its template as clang does: a
/// comparison is a `bool`; a template's `T` fixed by one argument to the
/// function's own signature yields to the function; a `T` two arguments give
/// different types is not the one; a parameter of type `T` takes anything.
#[test]
fn a_function_and_its_template_are_told_apart() {
    let found = answers(&[("xml.cpp", XMLTEST_TEMPLATE)]);
    let at = |line| on(&found, "xml.cpp", line);
    assert!(
        at(18).iter().any(|a| a.ends_with("@Some(16)")),
        "{:?}",
        at(18)
    );
    assert!(
        at(21).iter().any(|a| a.ends_with("@Some(6)")),
        "{:?}",
        at(21)
    );
    assert!(
        at(22).iter().any(|a| a.ends_with("@Some(3)")),
        "{:?}",
        at(22)
    );
    assert!(
        at(23).iter().all(|a| !a.ends_with("@Some(9)")),
        "{:?}",
        at(23)
    );
}

const SYSTEM_CALLS: &str = "#include <zlib.h>
#include <cstdlib>
struct basic_fp { basic_fp(int) {} };
using fp = basic_fp;
void Use(z_stream* st) {
  const char* dir = getenv(\"srcdir\");
  deflateEnd(st);
  auto decode = [](int x) { return x; };
  decode(1);
  fp(2);
  ASSERT_OK(dir);
}
";

/// A C++ call to a name the tree never writes but as a call leaves the tree
/// through the header that is not here; a local lambda, a type alias and a
/// macro by its spelling are not such names.
#[test]
fn a_cpp_call_nothing_in_the_tree_names_leaves_it() {
    let found = answers(&[("use.cc", SYSTEM_CALLS)]);
    let at = |line| on(&found, "use.cc", line);
    assert!(
        at(6).iter().any(|a| a.contains("[Some(Outside)]")),
        "{:?}",
        at(6)
    );
    assert!(
        at(7).iter().any(|a| a.contains("[Some(Outside)]")),
        "{:?}",
        at(7)
    );
    for line in [9, 10, 11] {
        assert!(
            at(line).iter().all(|a| !a.contains("[Some(Outside)]")),
            "{line}: {:?}",
            at(line)
        );
    }
}

const TEMPLATE_WRITERS: &str = "namespace snappy {
class ArrayWriter {
 public:
  char* GetOutputPtr() { return nullptr; }
};
class IOVecWriter {
 public:
  char* GetOutputPtr() { return nullptr; }
};
class Decompressor {
 public:
  template <class Writer>
  void DecompressAllTags(Writer* writer) {
    auto op = writer->GetOutputPtr();
  }
};
}
";

/// `writer->GetOutputPtr()` on a `template <class Writer>` parameter reaches
/// the `GetOutputPtr` of each writer the file declares: the instantiations.
#[test]
fn a_call_on_a_template_parameter_reaches_the_files_classes() {
    let found = answers(&[("s.cc", TEMPLATE_WRITERS)]);
    let at = on(&found, "s.cc", 14);
    assert!(
        at.iter()
            .any(|a| a.starts_with("s.cc::snappy::ArrayWriter::GetOutputPtr [Some(InTree)]")),
        "{at:?}"
    );
    assert!(
        at.iter()
            .any(|a| a.starts_with("s.cc::snappy::IOVecWriter::GetOutputPtr [Some(InTree)]")),
        "{at:?}"
    );
}

const CONST_TWINS_H: &str = "class XMLElement;
class XMLNode {
 public:
  const XMLElement* FirstChildElement( const char* name = 0 ) const;
  XMLElement* FirstChildElement( const char* name = 0 ) {
    return 0;
  }
};
class XMLElement : public XMLNode {};
class XMLDocument : public XMLNode {
 public:
  XMLElement* RootElement() { return FirstChildElement(); }
  const XMLElement* RootElement() const { return FirstChildElement(); }
};
";

const CONST_TWINS_CPP: &str = "#include \"t.h\"
const XMLElement* XMLNode::FirstChildElement( const char* name ) const
{
  return 0;
}
int main() {
  XMLDocument doc;
  XMLElement* two = doc.RootElement()->FirstChildElement(\"two\");
  return 0;
}
";

/// A member declared `const` and not, with the same parameters, is chosen by
/// the object it is called on: `doc.RootElement()` on a plain `doc` is the
/// non-`const` one, which returns a non-`const` element, whose
/// `FirstChildElement` is the non-`const` one too — even where the `const`
/// one is defined in the `.cpp`. Inside each `RootElement`, the bare call
/// takes that method's own constness.
#[test]
fn a_const_member_and_its_twin_are_told_apart() {
    let found = answers(&[("t.h", CONST_TWINS_H), ("t.cpp", CONST_TWINS_CPP)]);
    let line = |file, n| on(&found, file, n);
    assert!(
        line("t.cpp", 8)
            .iter()
            .any(|a| a.starts_with("t.h::XMLNode::FirstChildElement") && a.ends_with("@Some(5)")),
        "{:?}",
        line("t.cpp", 8)
    );
    assert!(
        line("t.cpp", 8).iter().any(|a| a.ends_with("@Some(12)")),
        "{:?}",
        line("t.cpp", 8)
    );
    assert!(
        line("t.h", 12).iter().any(|a| a.ends_with("@Some(5)")),
        "{:?}",
        line("t.h", 12)
    );
    assert!(
        line("t.h", 13)
            .iter()
            .any(|a| a.starts_with("t.cpp::XMLNode::FirstChildElement") && a.ends_with("@Some(2)")),
        "{:?}",
        line("t.h", 13)
    );
}

const MOVED_H: &str = "class Context {
 public:
  Context();
  Context(void* workspace, int size);
  Context(Context&& other) noexcept;
  Context(const Context&) = delete;
};
class Status {
 public:
  Status() {}
  Status(Status&& rhs) noexcept {}
};
";

const MOVED_CC: &str = "#include \"moved.h\"
Context::Context() {}
Context::Context(void* workspace, int size) {}
Context::Context(Context&& other) noexcept {}
void Use() {
  Context heap;
  Context moved = std::move(heap);
  Status ok;
  Status ok2 = std::move(ok);
}
";

/// `Context moved = std::move(heap);` runs the move constructor, as snappy's
/// test writes it: the one of `Context`'s three that takes one argument. And
/// `Status ok2 = std::move(ok);`, as leveldb's `status_test.cc` writes it,
/// builds a `Status` whose constructors are in its class body. Each line had
/// only `std::move`, outside.
#[test]
fn a_declaration_initialised_by_std_move_runs_the_move_constructor() {
    let found = answers(&[("moved.h", MOVED_H), ("moved.cc", MOVED_CC)]);
    assert!(
        on(&found, "moved.cc", 7)
            .contains(&"moved.cc::Context::Context [Some(InTree)] @Some(4)".to_string()),
        "{:?}",
        on(&found, "moved.cc", 7)
    );
    assert!(
        on(&found, "moved.cc", 9)
            .iter()
            .any(|a| a.starts_with("moved.h::Status") && a.contains("InTree")),
        "{:?}",
        on(&found, "moved.cc", 9)
    );
}

const OPEN_H: &str = "namespace snappy {
class Source {
 public:
  Source() { }
  Source(const Source&) = delete;
  virtual int Available() const = 0;
};
class Sink {
 public:
  virtual void Append(const char* bytes, int n) = 0;
};
bool Uncompress(Source* compressed, Sink* uncompressed);
}
";

const OPEN_CC: &str = "#include \"open.h\"
namespace snappy {
bool Uncompress(Source* compressed, Sink* uncompressed) { return true; }
}
";

const OPEN_TEST_CC: &str = "#include \"open.h\"
#include <string>
namespace snappy {
bool Uncompress(const std::string& c, std::string* u) { return true; }
void Check(Source* source, Sink* sink) {
  std::string dest;
  std::string uncmp;
  Uncompress(dest, &uncmp);
  Uncompress(source, &uncmp);
}
}
";

/// snappy's test calls `Uncompress(dest, &uncmp)` with a `std::string dest`:
/// the library's `Uncompress(Source*, Sink*)` in the same namespace takes as
/// many arguments, and no `std::string` is a `Source*` — `Source` converts
/// nothing, its one-argument constructor taking a `Source` — so the test's
/// own overload is the call. Where the argument is the caller's `Source*`, the
/// types this does not compare would decide, and the call stays open.
#[test]
fn a_standard_value_rules_out_the_overload_taking_a_pointer() {
    let found = answers(&[
        ("open.h", OPEN_H),
        ("open.cc", OPEN_CC),
        ("open_test.cc", OPEN_TEST_CC),
    ]);
    assert_eq!(
        on(&found, "open_test.cc", 8),
        vec!["open_test.cc::snappy::Uncompress [Some(InTree)] @None".to_string()]
    );
    assert!(
        !on(&found, "open_test.cc", 9)
            .iter()
            .any(|a| a.contains("InTree")),
        "{:?}",
        on(&found, "open_test.cc", 9)
    );
}

const PARENTHESIZED: &str = "struct buffered_file {
  int descriptor() const { return 1; }
};
int use(buffered_file f) {
  int fd = (f.descriptor)();
  return fd;
}
";

/// `(f.descriptor)()` calls `f.descriptor`: fmt's `gtest-extra-test.cc`
/// parenthesises the name so a function-like macro of that name (`fileno` on
/// OpenBSD) cannot expand it, and muundo kept the parentheses in the callee
/// and answered `outside` — a call clang saw land on
/// `buffered_file::descriptor`, the bench's last false `outside`.
#[test]
fn a_parenthesised_name_is_the_call_it_names() {
    let found = answers(&[("a.cc", PARENTHESIZED)]);
    assert_eq!(
        on(&found, "a.cc", 5),
        vec!["a.cc::buffered_file::descriptor [Some(InTree)] @None"]
    );
}
