//! Rust calls read the way rustc compiles them, on regex-syntax and
//! pulldown-cmark — each case a call muundo missed, misplaced or sent out of
//! the tree.
//!
//! A glob import opens a module to its bare names. Writing through an index
//! calls `index_mut`. A trait method without a body reaches every
//! implementation a crate keeps to its own types, from a type parameter
//! bounded by the trait as from the trait itself. A crate of the workspace
//! that the caller's does not depend on is out of its reach. What a value
//! holds is read off a struct literal, a match arm, a loop over a type of the
//! tree, and the first argument of a `Result`. A crate's tests name it as
//! another crate does, and a crate re-exported whole is followed to the
//! module that declares the name.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A tree of files, analysed: `(file, line, callee, resolution)` per edge.
fn answers_in(manifest: &str, files: &[(&str, &str)]) -> Vec<(String, u32, String, String)> {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir: PathBuf = std::env::temp_dir().join(format!(
        "muundo-rust-generics-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    for (path, body) in [("Cargo.toml", manifest)].iter().chain(files) {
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

/// One crate of files, analysed.
fn answers(files: &[(&str, &str)]) -> Vec<(String, u32, String, String)> {
    answers_in(
        "[package]\nname = \"r\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        files,
    )
}

/// The callees on one line of one file, with their answers.
fn on(found: &[(String, u32, String, String)], file: &str, line: u32) -> Vec<String> {
    let mut named: Vec<String> = found
        .iter()
        .filter(|(f, l, _, _)| f == file && *l == line)
        .map(|(_, _, callee, answer)| format!("{callee} [{answer}]"))
        .collect();
    named.sort();
    named
}

/// `use crate::{scanners::*, …}` makes `scan_eol()` the module's function.
#[test]
fn a_glob_in_a_use_list_opens_the_module() {
    let found = answers(&[
        ("src/lib.rs", "mod scanners;\nmod parse;\n"),
        (
            "src/scanners.rs",
            "pub(crate) fn scan_eol() -> usize {\n    0\n}\n",
        ),
        (
            "src/parse.rs",
            "use crate::{scanners::*};\n\npub(crate) fn go() -> usize {\n    scan_eol()\n}\n",
        ),
    ]);
    assert_eq!(
        on(&found, "src/parse.rs", 4),
        vec!["src/scanners.rs::scan_eol [Some(InTree)]".to_string()]
    );
}

/// `self.tree[ix].end = 1` writes through the index: `IndexMut::index_mut`.
/// `self.tree[ix].end` read is `Index::index`.
#[test]
fn writing_through_an_index_calls_index_mut() {
    let found = answers(&[(
        "src/lib.rs",
        "use std::ops::{Index, IndexMut};\npub struct Node { pub end: usize }\npub struct Tree { nodes: Vec<Node> }\nimpl Index<usize> for Tree {\n    type Output = Node;\n    fn index(&self, ix: usize) -> &Node { &self.nodes[ix] }\n}\nimpl IndexMut<usize> for Tree {\n    fn index_mut(&mut self, ix: usize) -> &mut Node { &mut self.nodes[ix] }\n}\npub struct Parser { tree: Tree }\nimpl Parser {\n    pub fn go(&mut self, ix: usize) -> usize {\n        self.tree[ix].end = 1;\n        self.tree[ix].end\n    }\n}\n",
    )]);
    assert!(on(&found, "src/lib.rs", 14)
        .contains(&"src/lib.rs::Tree::index_mut [Some(InTree)]".to_string()));
    assert!(on(&found, "src/lib.rs", 15)
        .contains(&"src/lib.rs::Tree::index [Some(InTree)]".to_string()));
}

/// `impl Tree<Item>` in `parse.rs` calls `self.cur()`, declared on `Tree<T>`
/// in `tree.rs`; `FirstPass { … }` and `let (mut tree, n) = …` type the names
/// they bind; `Event::Text(s) =>` binds `s` to the variant's part.
#[test]
fn what_a_name_holds_is_read_off_literals_tuples_and_arms() {
    let found = answers(&[
        ("src/lib.rs", "mod tree;\nmod parse;\n"),
        (
            "src/tree.rs",
            "pub(crate) struct Tree<T> {\n    pub(crate) nodes: Vec<T>,\n}\nimpl<T: Default> Tree<T> {\n    pub(crate) fn cur(&self) -> Option<usize> { None }\n    pub(crate) fn reset(&mut self) {}\n}\n",
        ),
        (
            "src/parse.rs",
            "use crate::tree::Tree;\n#[derive(Default)]\npub(crate) struct Item;\nimpl Tree<Item> {\n    fn is_x(&self) -> bool { self.cur().is_some() }\n}\nstruct FirstPass { n: usize }\nimpl FirstPass {\n    fn run(self) -> (Tree<Item>, usize) { (Tree { nodes: Vec::new() }, self.n) }\n}\nfn first() -> (Tree<Item>, usize) {\n    let first_pass = FirstPass { n: 1 };\n    first_pass.run()\n}\nfn go() {\n    let (mut tree, _n) = first();\n    tree.reset();\n}\npub struct CowStr;\nimpl CowStr {\n    pub fn into_static(self) -> CowStr { self }\n}\npub enum Event { Text(CowStr) }\npub enum Outer { Inner(Event) }\npub fn arm(o: Outer) -> CowStr {\n    match o {\n        Outer::Inner(Event::Text(s)) => s.into_static(),\n    }\n}\n",
        ),
    ]);
    let file = "src/parse.rs";
    assert!(on(&found, file, 5).contains(&"src/tree.rs::Tree::cur [Some(InTree)]".to_string()));
    assert!(
        on(&found, file, 13).contains(&"src/parse.rs::FirstPass::run [Some(InTree)]".to_string())
    );
    assert!(on(&found, file, 17).contains(&"src/tree.rs::Tree::reset [Some(InTree)]".to_string()));
    assert!(on(&found, file, 27)
        .contains(&"src/parse.rs::CowStr::into_static [Some(InTree)]".to_string()));
}

/// `Interval::lower` has no body: inside `IntervalSet<I: Interval>`, on
/// `self.ranges[0]` and on `Self::default()` in the trait's own method, the
/// call reaches the one implementation the crate writes. With two, which one
/// runs is the caller's type, which the site does not write: the call names
/// the trait's declared method, the call the source writes.
#[test]
fn a_required_trait_method_reaches_its_one_implementation_else_the_trait() {
    let trait_and_a = "pub trait Interval: Default {\n    fn lower(&self) -> u32;\n    fn width(&self) -> u32 {\n        let int = Self::default();\n        int.lower()\n    }\n}\n#[derive(Default)]\npub struct A(u32);\n#[derive(Default)]\npub struct B(u32);\nimpl Interval for A {\n    fn lower(&self) -> u32 { self.0 }\n}\n";
    let set = "pub struct Set<I> { ranges: Vec<I> }\nimpl<I: Interval> Set<I> {\n    pub fn first(&self) -> u32 {\n        self.ranges[0].lower()\n    }\n    pub fn kept(&self) -> u32 {\n        let r = self.ranges[0].lower();\n        r\n    }\n}\n";
    let one = format!("{trait_and_a}\n\n\n{set}");
    let one = answers(&[("src/lib.rs", one.as_str())]);
    let a = vec!["src/lib.rs::A::lower [Some(InTree)]".to_string()];
    assert_eq!(on(&one, "src/lib.rs", 5), a);
    assert_eq!(on(&one, "src/lib.rs", 21), a);
    let two = format!(
        "{trait_and_a}impl Interval for B {{\n    fn lower(&self) -> u32 {{ self.0 }}\n}}\n{set}"
    );
    let two = answers(&[("src/lib.rs", two.as_str())]);
    let declared = vec!["src/lib.rs::Interval::lower [Some(InTree)]".to_string()];
    assert_eq!(on(&two, "src/lib.rs", 5), declared);
    assert_eq!(on(&two, "src/lib.rs", 21), declared);
}

/// Two crates of one workspace each declare `Hir`, and the second writes an
/// `impl Index` for the standard `Vec`: the first crate, which depends on
/// neither, reaches its own `Hir` and indexes its `Vec`s itself.
#[test]
fn a_crate_reaches_its_own_types_and_not_another_crates() {
    let found = answers_in(
        "[workspace]\nmembers = [\"syntax\", \"lite\"]\n",
        &[
            (
                "syntax/Cargo.toml",
                "[package]\nname = \"syntax\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            (
                "syntax/src/lib.rs",
                "pub struct Hir;\nimpl Hir {\n    pub fn kind(&self) -> u8 { 0 }\n}\npub fn go(hir: &Hir, v: Vec<u8>) -> u8 {\n    hir.kind() + v[0]\n}\n",
            ),
            (
                "lite/Cargo.toml",
                "[package]\nname = \"lite\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            (
                "lite/src/lib.rs",
                "pub struct Hir;\nimpl Hir {\n    pub fn kind(&self) -> u8 { 1 }\n}\npub struct Ix;\nimpl<T> core::ops::Index<Ix> for Vec<T> {\n    type Output = T;\n    fn index(&self, _: Ix) -> &T { unimplemented!() }\n}\n",
            ),
        ],
    );
    assert_eq!(
        on(&found, "syntax/src/lib.rs", 6),
        vec!["syntax/src/lib.rs::Hir::kind [Some(InTree)]".to_string()]
    );
}

/// `-> Result<Option<Frame>, Error>` hands back a `Frame` once `?` and
/// `Some(x)` take it out — never the error; `.into()` makes whatever the
/// caller needs; `Default::default()` may be a derived `Default` of the tree.
/// None of these is proof the call left the tree.
#[test]
fn what_a_wrapper_holds_is_not_proof_of_leaving() {
    let found = answers(&[(
        "src/lib.rs",
        "pub struct Frame;\nimpl Frame {\n    pub fn child(&self) -> u8 { 0 }\n}\npub struct Error;\npub struct Walk;\nimpl Walk {\n    fn induct(&self) -> Result<Option<Frame>, Error> { Ok(None) }\n    pub fn go(&self) -> Result<u8, Error> {\n        if let Some(x) = self.induct()? {\n            return Ok(x.child());\n        }\n        Ok(0)\n    }\n}\n#[derive(Default)]\npub struct Stack { n: u8 }\npub fn make() -> Stack {\n    let s = Default::default();\n    s\n}\npub struct Cow;\nimpl From<String> for Cow {\n    fn from(_: String) -> Self { Cow }\n}\npub fn conv<I: Into<Cow>>(input: I) -> usize {\n    let input = input.into();\n    input.as_bytes().len()\n}\n",
    )]);
    assert!(on(&found, "src/lib.rs", 11)
        .contains(&"src/lib.rs::Frame::child [Some(InTree)]".to_string()));
    for line in [19, 28] {
        let named = on(&found, "src/lib.rs", line);
        assert!(
            named.iter().all(|edge| !(edge.contains("Outside")
                && (edge.contains("default") || edge.contains("as_bytes")))),
            "line {line}: {named:?}"
        );
    }
}

/// `for range in cls.iter()` takes what `ClassIter` iterates; `matches!(v,
/// Kind::A(_))` writes a pattern and calls nothing; `x == &y` compares
/// references; `ParserBuilder::default()` in the file that declares a
/// `ParserBuilder` is that one.
#[test]
fn loops_patterns_and_names_the_file_declares() {
    let found = answers(&[
        ("src/lib.rs", "mod other;\nmod parser;\n"),
        (
            "src/other.rs",
            "pub struct ParserBuilder;\nimpl Default for ParserBuilder {\n    fn default() -> Self { ParserBuilder }\n}\n",
        ),
        (
            "src/parser.rs",
            "#[derive(Default, PartialEq)]\npub struct ParserBuilder;\npub struct Range;\nimpl Range {\n    pub fn start(&self) -> u8 { 0 }\n}\npub struct ClassIter<'a>(std::slice::Iter<'a, Range>);\nimpl<'a> Iterator for ClassIter<'a> {\n    type Item = &'a Range;\n    fn next(&mut self) -> Option<&'a Range> { self.0.next() }\n}\npub struct Class { ranges: Vec<Range> }\nimpl Class {\n    pub fn iter(&self) -> ClassIter<'_> { ClassIter(self.ranges.iter()) }\n}\npub enum Kind { A(u8) }\npub fn go(cls: &Class, k: Kind, x: &ParserBuilder, y: ParserBuilder) -> bool {\n    for range in cls.iter() {\n        range.start();\n    }\n    let _ = ParserBuilder::default();\n    matches!(k, Kind::A(_)) && x == &y\n}\n",
        ),
    ]);
    let file = "src/parser.rs";
    assert!(
        on(&found, file, 19).contains(&"src/parser.rs::Range::start [Some(InTree)]".to_string())
    );
    assert!(
        on(&found, file, 21)
            .iter()
            .all(|edge| !edge.contains("src/other.rs")),
        "{:?}",
        on(&found, file, 21)
    );
    assert!(
        on(&found, file, 22)
            .iter()
            .all(|edge| !edge.contains("InTree")),
        "{:?}",
        on(&found, file, 22)
    );
}

/// A crate's own tests name it as any other crate would: `use outer::Command;`
/// and `outer::Command::new(…)` reach the `Command` its `lib.rs` declares.
#[test]
fn a_crate_s_own_tests_name_it() {
    let found = answers_in(
        "[package]\nname = \"outer\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        &[
            (
                "src/lib.rs",
                "pub struct Command;\nimpl Command {\n    pub fn new(n: &str) -> Self { Command }\n    pub fn arg(self, a: &str) -> Self { self }\n}\n",
            ),
            (
                "tests/t.rs",
                "use outer::Command;\n\n#[test]\nfn t() {\n    let c = Command::new(\"x\").arg(\"y\");\n    outer::Command::new(\"z\");\n}\n",
            ),
        ],
    );
    assert_eq!(
        on(&found, "tests/t.rs", 5),
        vec![
            "src/lib.rs::Command::arg [Some(InTree)]".to_string(),
            "src/lib.rs::Command::new [Some(InTree)]".to_string(),
        ]
    );
    assert_eq!(
        on(&found, "tests/t.rs", 6),
        vec!["src/lib.rs::Command::new [Some(InTree)]".to_string()]
    );
}

/// clap's `lib.rs` is `pub use clap_builder::*;`, and clap_builder's
/// `builder/mod.rs` is `mod command; pub use command::Command;` beside other
/// files called `command.rs`. `clap::Command` is the one clap_builder's own
/// module holds; a crate that depends on neither cannot name it.
#[test]
fn a_crate_re_exported_whole_is_followed_into_its_modules() {
    let command =
        "pub struct Command;\nimpl Command {\n    pub fn new(n: &str) -> Self { Command }\n}\n";
    let found = answers_in(
        "[workspace]\nmembers = [\"inner\", \"apart\"]\n\n[package]\nname = \"outer\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\ninner = { path = \"inner\" }\n",
        &[
            ("src/lib.rs", "pub use inner::*;\n"),
            (
                "tests/t.rs",
                "use outer::Command;\n\n#[test]\nfn t() {\n    Command::new(\"x\");\n}\n",
            ),
            (
                "inner/Cargo.toml",
                "[package]\nname = \"inner\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            ("inner/src/lib.rs", "pub use crate::builder::Command;\npub mod builder;\n"),
            ("inner/src/builder/mod.rs", "mod command;\npub use command::Command;\n"),
            ("inner/src/builder/command.rs", command),
            (
                "apart/Cargo.toml",
                "[package]\nname = \"apart\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            ("apart/src/lib.rs", "mod command;\n\npub fn go() {\n    inner::Command::new(\"y\");\n}\n"),
            ("apart/src/command.rs", command),
        ],
    );
    assert_eq!(
        on(&found, "tests/t.rs", 5),
        vec!["inner/src/builder/command.rs::Command::new [Some(InTree)]".to_string()]
    );
    let apart = on(&found, "apart/src/lib.rs", 4);
    assert!(
        apart.iter().all(|edge| !edge.contains("inner/src")),
        "{apart:?}"
    );
}
