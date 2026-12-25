//! C++ the way tinyxml2 writes it — each case a call muundo missed against
//! clang.
//!
//! A chain written with `->` is a member of what its last call returns. A bare
//! call in a subclass's method reaches the member its base declares. Of a
//! member written twice, in the class body and in the `.cpp`, the count of
//! arguments tells which. A name the caller takes as a parameter has the
//! parameter's type, and `a ? "x" : "y"` is a string.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A tree of files, analysed: `(file, line, callee, resolution, declaration
/// line)` per edge.
fn answers(files: &[(&str, &str)]) -> Vec<(String, u32, String, String, Option<u32>)> {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir: PathBuf = std::env::temp_dir().join(format!(
        "muundo-cpp-chains-{}-{}",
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

const CHAIN_H: &str = "namespace tinyxml2 {
class XMLElement;
class XMLNode {
 public:
  const XMLNode* LastChild() const { return 0; }
  XMLNode* LastChild() { return 0; }
  const XMLElement* LastChildElement( const char* name = 0 ) const;
  XMLElement* LastChildElement( const char* name = 0 ) { return 0; }
};
class XMLElement : public XMLNode {
 public:
  const char* GetText() const;
};
class XMLDocument : public XMLNode {};
}
";

const CHAIN_CPP: &str = "#include \"c.h\"
namespace tinyxml2 {
const XMLElement* XMLNode::LastChildElement( const char* name ) const { return 0; }
const char* XMLElement::GetText() const { return 0; }
}
using namespace tinyxml2;
int main() {
  XMLDocument doc;
  const char* t = doc.LastChild()->LastChild()->LastChildElement()->GetText();
  const char* u = doc.LastChildElement()->GetText();
  XMLNode* n = doc.LastChild();
  const char* v = n->LastChildElement()->GetText();
  XMLElement* el = doc.LastChildElement();
  const char* w = el->GetText();
  return 0;
}
";

/// `doc.LastChildElement()->GetText()` calls `GetText` on what
/// `LastChildElement` returns, an `XMLElement` — not on `doc`.
#[test]
fn a_chain_written_with_arrows_is_a_member_of_its_last_call() {
    let found = answers(&[("c.h", CHAIN_H), ("c.cpp", CHAIN_CPP)]);
    for line in [9, 10, 12, 14] {
        let at = on(&found, "c.cpp", line);
        assert!(
            at.iter()
                .any(|a| a.starts_with("c.cpp::tinyxml2::XMLElement::GetText [Some(InTree)]")),
            "{line}: {at:?}"
        );
    }
}

const INHERITED_H: &str = "namespace tinyxml2 {
class XMLNode {
 public:
  const XMLNode* FirstChild() const { return 0; }
  XMLNode* FirstChild() { return 0; }
};
class XMLElement : public XMLNode {
 public:
  void SetText(const char* t);
};
class XMLHandle {
 public:
  XMLHandle FirstChild() { return *this; }
};
}
";

const INHERITED_CPP: &str = "#include \"h.h\"
namespace tinyxml2 {
void XMLElement::SetText(const char* t) {
  if (FirstChild()) {}
}
}
";

/// `FirstChild()` in `XMLElement::SetText` is its base `XMLNode`'s — the
/// non-`const` one, as `SetText` is not `const` — and not `XMLHandle`'s.
#[test]
fn a_bare_call_in_a_subclass_reaches_the_base_member() {
    let found = answers(&[("h.h", INHERITED_H), ("h.cpp", INHERITED_CPP)]);
    let at = on(&found, "h.cpp", 4);
    assert!(
        at.iter().any(
            |a| a.starts_with("h.h::tinyxml2::XMLNode::FirstChild [Some(InTree)]")
                && a.ends_with("@Some(5)")
        ),
        "{at:?}"
    );
}

const PRINTER_H: &str = "#include <cstring>
namespace tinyxml2 {
class XMLPrinter {
 public:
  void PrintSpace(int depth);
 protected:
  void Write(const char* data, size_t size);
  inline void Write(const char* data) { Write(data, strlen(data)); }
};
class XMLNode {
 public:
  const XMLNode* FirstChild() const { return 0; }
  XMLNode* FirstChild() { return 0; }
  void DeleteChildren();
  int Count() const;
};
}
";

const PRINTER_CPP: &str = "#include \"p.h\"
namespace tinyxml2 {
void XMLPrinter::Write(const char* data, size_t size) {}
void XMLPrinter::PrintSpace(int depth) {
  for (int i = 0; i < depth; ++i) {
    Write(\"    \");
  }
}
void XMLNode::DeleteChildren() {
  XMLNode* n = FirstChild();
}
int XMLNode::Count() const {
  const XMLNode* n = FirstChild();
  return 0;
}
}
";

/// `Write("    ")` takes one argument: the `Write(const char*)` the class
/// body writes, not the `Write(data, size)` the `.cpp` defines.
#[test]
fn a_member_written_in_two_files_is_told_by_its_arguments() {
    let found = answers(&[("p.h", PRINTER_H), ("p.cpp", PRINTER_CPP)]);
    let at = on(&found, "p.cpp", 6);
    assert!(
        at.iter()
            .any(|a| a.starts_with("p.h::tinyxml2::XMLPrinter::Write [Some(InTree)]")),
        "{at:?}"
    );
}

const TO_STR: &str = "struct XMLUtil {
  static void ToStr(int v, char* buffer, int bufferSize);
  static void ToStr(unsigned v, char* buffer, int bufferSize);
  static void ToStr(bool v, char* buffer, int bufferSize);
};
void XMLUtil::ToStr(int v, char* buffer, int bufferSize) {}
void XMLUtil::ToStr(unsigned v, char* buffer, int bufferSize) {}
void XMLUtil::ToStr(bool v, char* buffer, int bufferSize) {}
bool Check(const char* s, const char* e, const char* f) { return true; }
bool Check(const char* s, bool e, bool f) {
  return Check(s, e ? \"true\" : \"false\", f ? \"true\" : \"false\");
}
void SetText(unsigned v) {
  char buf[200];
  XMLUtil::ToStr(v, buf, 200);
}
";

/// `ToStr(v, …)` inside `SetText(unsigned v)` is the `unsigned` overload;
/// `e ? "true" : "false"` is a string, so the call is the `const char*`
/// overload.
#[test]
fn a_parameter_and_a_choice_of_literals_are_typed() {
    let found = answers(&[("u.cpp", TO_STR)]);
    let to_str = on(&found, "u.cpp", 15);
    assert!(
        to_str
            .iter()
            .any(|a| a.contains("ToStr") && a.ends_with("@Some(7)")),
        "{to_str:?}"
    );
    let check = on(&found, "u.cpp", 11);
    assert!(
        check
            .iter()
            .any(|a| a.contains("Check") && a.ends_with("@Some(9)")),
        "{check:?}"
    );
}
