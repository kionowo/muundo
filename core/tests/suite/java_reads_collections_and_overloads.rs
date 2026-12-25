//! Java calls the way jsoup, commons-cli and gson write them — each case a
//! call muundo missed, or sent out of the tree, against javac.
//!
//! What a collection hands back is the type argument it was written with: on
//! the name, on the method that returned it, on the class of the tree that
//! extends it, and on an array. A loop variable has its written type. A local
//! is in scope from its declaration. A qualified type picks among classes of
//! one name. A field is found on a base class. An overload is picked by the
//! arguments a call passes. A nested `Builder`'s method returning `Builder`
//! returns its own class.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A tree of files, analysed: `(file, line, callee, resolution)` per edge.
fn answers(files: &[(&str, &str)]) -> Vec<(String, u32, String, String)> {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir: PathBuf = std::env::temp_dir().join(format!(
        "muundo-java-collections-{}-{}",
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
        )
    })
    .collect()
}

/// Does one line of one file reach this declaration in the tree?
fn reaches(found: &[(String, u32, String, String)], file: &str, line: u32, callee: &str) -> bool {
    found
        .iter()
        .any(|(f, l, c, r)| f == file && *l == line && c == callee && r == "Some(InTree)")
}

/// The answers on one line, for a failing assertion's message.
fn on(found: &[(String, u32, String, String)], file: &str, line: u32) -> Vec<String> {
    found
        .iter()
        .filter(|(f, l, _, _)| f == file && *l == line)
        .map(|(_, _, c, r)| format!("{c} [{r}]"))
        .collect()
}

const TEXT_NODE: &str =
    "package p;\npublic class TextNode {\n    public String text() { return \"\"; }\n}\n";

/// `textNodes.get(0).text()` on a `List<TextNode>`, a `Map<String,
/// TextNode>`'s `get`, a method returning `List<TextNode>`, an `Elements`
/// that extends `Nodes<TextNode>` over `ArrayList<T>`, an array and a loop.
#[test]
fn a_collection_hands_back_the_type_it_was_written_with() {
    let found = answers(&[
        ("p/TextNode.java", TEXT_NODE),
        (
            "p/Nodes.java",
            "package p;\nimport java.util.ArrayList;\npublic class Nodes<T> extends ArrayList<T> { }\n",
        ),
        ("p/Elements.java", "package p;\npublic class Elements extends Nodes<TextNode> { }\n"),
        (
            "p/Use.java",
            "package p;\nimport java.util.List;\nimport java.util.Map;\npublic class Use {\n    List<TextNode> nodes() { return null; }\n    TextNode[] all() { return null; }\n    void run(Elements els, Map<String, TextNode> byName, List<TextNode> textNodes) {\n        textNodes.get(0).text();\n        byName.get(\"a\").text();\n        nodes().get(1).text();\n        els.get(2).text();\n        all()[0].text();\n        for (TextNode t : textNodes) {\n            t.text();\n        }\n    }\n}\n",
        ),
    ]);
    for line in [8, 9, 10, 11, 12, 14] {
        assert!(
            reaches(
                &found,
                "p/Use.java",
                line,
                "p/TextNode.java::TextNode::text"
            ),
            "line {line}: {:?}",
            on(&found, "p/Use.java", line)
        );
    }
}

/// A `String json` declared below a lambda taking `json` does not type the
/// lambda's parameter: the call on it is no proof of leaving the tree.
#[test]
fn a_local_is_in_scope_from_its_declaration() {
    let found = answers(&[
        ("p/TextNode.java", TEXT_NODE),
        (
            "p/Use.java",
            "package p;\nimport java.util.function.Function;\npublic class Use {\n    void run() {\n        Function<TextNode, String> f = (json) -> {\n            return json.text();\n        };\n        String json = \"{}\";\n    }\n}\n",
        ),
    ]);
    let line = on(&found, "p/Use.java", 6);
    assert!(
        line.iter().all(|edge| !edge.contains("Outside")),
        "{line:?}"
    );
}

/// `Connection.KeyVal kv` where `HttpConnection` nests a `KeyVal` too, and
/// `startTag.tagName` where `StartTag` inherits the field from `Tag`.
#[test]
fn a_qualified_type_and_an_inherited_field_name_their_class() {
    let found = answers(&[
        (
            "p/Connection.java",
            "package p;\npublic interface Connection {\n    interface KeyVal {\n        String key();\n    }\n}\n",
        ),
        (
            "p/HttpConnection.java",
            "package p;\npublic class HttpConnection {\n    public static class KeyVal implements Connection.KeyVal {\n        public String key() { return \"\"; }\n        public static KeyVal create() { return new KeyVal(); }\n    }\n}\n",
        ),
        (
            "p/Token.java",
            "package p;\nabstract class Token {\n    static class TokenData { String value() { return \"\"; } }\n    static abstract class Tag extends Token {\n        protected TokenData tagName = new TokenData();\n    }\n    static final class StartTag extends Tag { }\n}\n",
        ),
        (
            "p/Use.java",
            "package p;\nclass Use {\n    void run(Token.StartTag startTag) {\n        Connection.KeyVal kv = HttpConnection.KeyVal.create();\n        kv.key();\n        String tagName = startTag.tagName.value();\n    }\n}\n",
        ),
    ]);
    assert!(
        reaches(
            &found,
            "p/Use.java",
            5,
            "p/Connection.java::Connection::KeyVal::key"
        ),
        "{:?}",
        on(&found, "p/Use.java", 5)
    );
    assert!(
        reaches(
            &found,
            "p/Use.java",
            6,
            "p/Token.java::Token::TokenData::value"
        ),
        "{:?}",
        on(&found, "p/Use.java", 6)
    );
}

/// `text("New")` is `Element text(String)`, where `String text()` takes
/// none; `Option.builder().hasArg().get()` is `Option.Builder`'s `get`,
/// though another class nests a `Builder` with one.
#[test]
fn an_overload_and_a_nested_builder_are_picked_by_the_call() {
    let found = answers(&[
        (
            "p/Element.java",
            "package p;\npublic class Element {\n    public String text() { return \"\"; }\n    public Element text(String text) { return this; }\n    public Element attr(String k, String v) { return this; }\n}\n",
        ),
        (
            "p/Option.java",
            "package p;\nimport java.util.function.Supplier;\npublic class Option {\n    public static final class Builder implements Supplier<Option> {\n        public Option get() { return new Option(); }\n        public Builder hasArg() { return this; }\n    }\n    public static Builder builder() { return new Builder(); }\n}\n",
        ),
        (
            "p/Other.java",
            "package p;\nimport java.util.function.Supplier;\npublic class Other {\n    public static final class Builder implements Supplier<Other> {\n        public Other get() { return new Other(); }\n    }\n}\n",
        ),
        (
            "p/Use.java",
            "package p;\nclass Use {\n    void run(Element e) {\n        e.text(\"New\").attr(\"id\", \"x\");\n        Option.builder().hasArg().get();\n    }\n}\n",
        ),
    ]);
    assert!(
        reaches(&found, "p/Use.java", 4, "p/Element.java::Element::attr"),
        "{:?}",
        on(&found, "p/Use.java", 4)
    );
    assert!(
        reaches(
            &found,
            "p/Use.java",
            5,
            "p/Option.java::Option::Builder::get"
        ),
        "{:?}",
        on(&found, "p/Use.java", 5)
    );
}
