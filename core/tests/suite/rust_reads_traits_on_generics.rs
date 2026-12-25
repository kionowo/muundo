//! Rust calls the way similar and textwrap write them — each case a call
//! muundo missed or misplaced against rustc.
//!
//! A trait the tree gives `Vec` does not take a `Vec`'s own `len`; `[]`
//! calls `Index::index`, not a method named `index`. A call on a parameter
//! bounded by a trait reaches the one implementation the crate writes — its
//! own method, or the trait's default where it writes none — and indexing
//! such a parameter the one `impl Index` of the crate; with several, the
//! call names the trait's own method. `for (i, x) in v.iter().enumerate()`
//! and `I: IntoIterator<Item = Word>` say what a loop takes; a local shadows a
//! field of its name; a `Word` that derefs to `str` takes `str`'s `len`
//! through its `deref`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// One crate of files, analysed: `(file, line, callee, resolution)` per edge.
fn answers(files: &[(&str, &str)]) -> Vec<(String, u32, String, String)> {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir: PathBuf = std::env::temp_dir().join(format!(
        "muundo-rust-traits-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let manifest = "[package]\nname = \"r\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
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

const OPS: &str = "\
pub struct Op(u8);
pub trait OpsStore {
    fn len(&self) -> usize;
    fn index(&self, at: usize) -> &Op;
    fn seek(&mut self, at: usize) {}
}
impl OpsStore for Vec<Op> {
    fn len(&self) -> usize { Vec::len(self) }
    fn index(&self, at: usize) -> &Op { &self[at] }
}
pub struct Buffer { front: Vec<Op> }
impl OpsStore for Buffer {
    fn len(&self) -> usize { self.front.len() }
    fn index(&self, at: usize) -> &Op { &self.front[at] }
    fn seek(&mut self, _at: usize) {}
}
pub fn shift<S>(ops: &mut S) -> usize
where
    S: OpsStore,
{
    ops.seek(0);
    ops.len()
}
";

/// `self.front.len()` on a `Vec` is `Vec::len`, and `&self[at]` the
/// standard `Index`; `ops.len()` on `S: OpsStore`, with two implementations,
/// names the trait's `len` — the caller's type picks the one that runs — and
/// `ops.seek(0)` the trait's `seek`. With `Vec`'s alone, both are its.
#[test]
fn a_bound_reaches_its_one_implementation_and_a_vec_keeps_its_own_methods() {
    let found = answers(&[("src/lib.rs", OPS)]);
    let file = "src/lib.rs";
    assert!(
        on(&found, file, 9)
            .iter()
            .all(|edge| !edge.contains("InTree")),
        "{:?}",
        on(&found, file, 9)
    );
    assert!(
        on(&found, file, 13)
            .iter()
            .all(|edge| !edge.contains("InTree")),
        "{:?}",
        on(&found, file, 13)
    );
    assert_eq!(
        on(&found, file, 21),
        vec!["src/lib.rs::OpsStore::seek [Some(InTree)]".to_string()]
    );
    assert_eq!(
        on(&found, file, 22),
        vec!["src/lib.rs::OpsStore::len [Some(InTree)]".to_string()]
    );
    let alone = OPS.replace("impl OpsStore for Buffer {", "impl Buffer {");
    let alone = answers(&[("src/lib.rs", alone.as_str())]);
    assert_eq!(
        on(&alone, file, 21),
        vec!["src/lib.rs::OpsStore::seek [Some(InTree)]".to_string()]
    );
    assert_eq!(
        on(&alone, file, 22),
        vec!["src/lib.rs::Vec::len [Some(InTree)]".to_string()]
    );
}

/// `old[i]` on `old: &Old` with `Old: Index<usize>` runs the `index` of the
/// crate's `impl Index`, and `new[i] == old[j]` the `eq` the crate writes.
#[test]
fn indexing_and_comparing_a_generic_reaches_the_crates_impls() {
    let found = answers(&[(
        "src/lib.rs",
        "use std::ops::Index;\npub struct Key(u8);\nimpl PartialEq for Key {\n    fn eq(&self, other: &Self) -> bool { self.0 == other.0 }\n}\npub struct Lookup { keys: Vec<Key> }\nimpl Index<usize> for Lookup {\n    type Output = Key;\n    fn index(&self, at: usize) -> &Key { &self.keys[at] }\n}\npub fn same<Old, New>(old: &Old, new: &New) -> bool\nwhere\n    Old: Index<usize, Output = Key> + ?Sized,\n    New: Index<usize, Output = Key> + ?Sized,\n{\n    new[0] == old[1]\n}\n",
    )]);
    let line = on(&found, "src/lib.rs", 16);
    assert!(
        line.contains(&"src/lib.rs::Lookup::index [Some(InTree)]".to_string()),
        "{line:?}"
    );
    assert!(
        line.contains(&"src/lib.rs::Key::eq [Some(InTree)]".to_string()),
        "{line:?}"
    );
}

/// `for (idx, fragment) in fragments.iter().enumerate()` with `fragments:
/// &[T]` and `T: Fragment`; `for word in words` with `I: IntoIterator<Item =
/// Word>`; `line_numbers` a local where the struct has a field of that name;
/// `word.len()` on a `Word` that derefs to `str`.
#[test]
fn what_a_loop_takes_and_what_a_local_holds() {
    let found = answers(&[(
        "src/lib.rs",
        "use std::ops::Deref;\npub trait Fragment { fn width(&self) -> f64; }\npub struct Word<'a> { word: &'a str }\nimpl Fragment for Word<'_> { fn width(&self) -> f64 { 1.0 } }\nimpl Deref for Word<'_> {\n    type Target = str;\n    fn deref(&self) -> &Self::Target { self.word }\n}\npub fn fit<T: Fragment>(fragments: &[T]) -> f64 {\n    let mut width = 0.0;\n    for (_idx, fragment) in fragments.iter().enumerate() {\n        width += fragment.width();\n    }\n    width\n}\npub fn count<'a, I>(words: I) -> usize\nwhere\n    I: IntoIterator<Item = Word<'a>>,\n{\n    let mut n = 0;\n    for word in words {\n        n += word.len();\n    }\n    n\n}\nstruct LineNumbers { line_numbers: Vec<usize> }\nimpl LineNumbers {\n    fn new() -> Self { LineNumbers { line_numbers: vec![] } }\n    fn get(&self, i: usize) -> usize { self.line_numbers[i] }\n}\npub fn lines() -> usize {\n    let line_numbers = LineNumbers::new();\n    line_numbers.get(0)\n}\n",
    )]);
    let file = "src/lib.rs";
    assert!(
        on(&found, file, 12).contains(&"src/lib.rs::Word::width [Some(InTree)]".to_string()),
        "{:?}",
        on(&found, file, 12)
    );
    assert!(
        on(&found, file, 22).contains(&"src/lib.rs::Word::deref [Some(InTree)]".to_string()),
        "{:?}",
        on(&found, file, 22)
    );
    assert!(
        on(&found, file, 33).contains(&"src/lib.rs::LineNumbers::get [Some(InTree)]".to_string()),
        "{:?}",
        on(&found, file, 33)
    );
}

/// `ast: ast::ParserBuilder` names the `ParserBuilder` of `ast.rs`, and the
/// crate declares another in `lib.rs`: cut to its last segment, the path read
/// as the caller's own and `self.ast.nest_limit(limit)` called itself; the
/// path leads to one, and that is the answer. A path whose last segment
/// names one type of the crate still names it.
#[test]
fn a_field_typed_by_a_path_is_not_the_callers_namesake() {
    let found = answers(&[
        (
            "src/lib.rs",
            "mod ast;\n\npub struct ParserBuilder {\n    ast: ast::ParserBuilder,\n    other: ast::Other,\n}\n\nimpl ParserBuilder {\n    pub fn nest_limit(&mut self, limit: u32) -> &mut ParserBuilder {\n        self.ast.nest_limit(limit);\n        self.other.go();\n        self\n    }\n}\n",
        ),
        (
            "src/ast.rs",
            "pub struct ParserBuilder {\n    limit: u32,\n}\n\nimpl ParserBuilder {\n    pub fn nest_limit(&mut self, limit: u32) -> &mut ParserBuilder {\n        self.limit = limit;\n        self\n    }\n}\n\npub struct Other;\n\nimpl Other {\n    pub fn go(&self) {}\n}\n",
        ),
    ]);
    let file = "src/lib.rs";
    assert_eq!(
        on(&found, file, 10),
        vec!["src/ast.rs::ParserBuilder::nest_limit [Some(InTree)]".to_string()]
    );
    assert_eq!(
        on(&found, file, 11),
        vec!["src/ast.rs::Other::go [Some(InTree)]".to_string()]
    );
}

/// `fn ranges(&self) -> &[Range]` hands back a SLICE: `rs.len()` is the
/// slice's, not the `len` its element declares; `r.len()` on the `Range`
/// `one()` returns is the element's own.
#[test]
fn a_slice_a_method_returns_is_not_its_element() {
    let found = answers(&[(
        "src/lib.rs",
        "pub struct Range(u32);\nimpl Range {\n    pub fn len(&self) -> usize { 1 }\n}\npub struct Set { set: Vec<Range> }\nimpl Set {\n    pub fn ranges(&self) -> &[Range] { &self.set }\n    pub fn one(&self) -> Range { Range(0) }\n    pub fn literal(&self) -> bool {\n        let rs = self.ranges();\n        let r = self.one();\n        rs.len() == r.len()\n    }\n}\n",
    )]);
    let in_tree: Vec<String> = on(&found, "src/lib.rs", 12)
        .into_iter()
        .filter(|a| a.contains("InTree"))
        .collect();
    assert_eq!(
        in_tree,
        vec!["src/lib.rs::Range::len [Some(InTree)]".to_string()]
    );
}

/// `rhs: &Self` is a `Pre`, and `let Some(rhs) = rhs.next()` in the loop
/// makes it a `&str`: `rhs.bytes()` there is `str`'s, not reached through
/// `Pre`'s `deref`. Above the loop, `rhs.bytes()` is still `Pre`'s.
#[test]
fn a_pattern_binding_shadows_the_parameter_it_names() {
    let found = answers(&[(
        "src/lib.rs",
        "use std::ops::Deref;\npub struct Pre { s: String }\nimpl Deref for Pre {\n    type Target = str;\n    fn deref(&self) -> &Self::Target { self.s.as_str() }\n}\nimpl Pre {\n    pub fn cmp(&self, rhs: &Self) -> bool {\n        let n = rhs.bytes().count();\n        let mut parts = rhs.split('.');\n        for _ in 0..n {\n            let Some(rhs) = parts.next() else { return false };\n            if rhs.bytes().all(|b| b.is_ascii_digit()) { return true; }\n        }\n        false\n    }\n}\n",
    )]);
    let deref = "src/lib.rs::Pre::deref [Some(InTree)]".to_string();
    assert!(
        on(&found, "src/lib.rs", 9).contains(&deref),
        "{:?}",
        on(&found, "src/lib.rs", 9)
    );
    assert!(
        !on(&found, "src/lib.rs", 13).contains(&deref),
        "{:?}",
        on(&found, "src/lib.rs", 13)
    );
}

/// `use std::slice::Iter;` then `iter: Iter<'a, u8>`: the standard iterator,
/// though the crate declares an `Iter` of its own — `self.iter.next()` is not
/// that one's. Where the file does not import it, `iter: Iter` is the crate's.
#[test]
fn a_name_the_file_imports_from_std_is_not_the_crates_namesake() {
    let own =
        "pub struct Iter;\nimpl Iter {\n    pub fn next(&mut self) -> Option<u8> { None }\n}\n";
    let ids = |import: &str| {
        format!("{import}pub struct Ids<'a> {{\n    iter: Iter<'a>,\n}}\nimpl<'a> Ids<'a> {{\n    pub fn next(&mut self) -> Option<u8> {{\n        self.iter.next()\n    }}\n}}\n")
    };
    let with = ids("use std::slice::Iter;\n");
    let found = answers(&[
        ("src/lib.rs", "mod own;\nmod ids;\n"),
        ("src/own.rs", own),
        ("src/ids.rs", with.as_str()),
    ]);
    let at = on(&found, "src/ids.rs", 7);
    assert!(
        at.iter().all(|a| !a.contains("src/own.rs::Iter::next")),
        "{at:?}"
    );
    let without = ids("use crate::own::Iter;\n");
    let found = answers(&[
        ("src/lib.rs", "mod own;\nmod ids;\n"),
        ("src/own.rs", own),
        ("src/ids.rs", without.as_str()),
    ]);
    assert_eq!(
        on(&found, "src/ids.rs", 7),
        vec!["src/own.rs::Iter::next [Some(InTree)]".to_string()]
    );
}

/// `fn ranges(&self) -> &[R]` is a slice of `R`: what a loop over it, or a
/// closure over its `.iter()`, takes is an `R`, and `r.start()` is `R`'s.
/// Read as the bare collection, both calls lost their element.
#[test]
fn an_element_of_a_returned_slice_is_its_element_type() {
    let found = answers(&[(
        "src/lib.rs",
        "pub struct R(u8);\nimpl R {\n    pub fn start(&self) -> u8 { self.0 }\n}\npub struct C { set: Vec<R> }\nimpl C {\n    pub fn ranges(&self) -> &[R] { &self.set }\n}\npub fn contains(c: &C, b: u8) -> bool {\n    c.ranges().iter().any(|r| r.start() <= b)\n}\npub fn looped(c: &C) -> u8 {\n    let mut n = 0;\n    for r in c.ranges() {\n        n += r.start();\n    }\n    n\n}\n",
    )]);
    let start = "src/lib.rs::R::start [Some(InTree)]".to_string();
    for line in [10, 15] {
        let at = on(&found, "src/lib.rs", line);
        assert!(at.contains(&start), "{line}: {at:?}");
    }
}

/// A `let` hides the parameter it rebinds from the statement after its own
/// on, however the signature is laid out: `let x = x.into_b(); x.go()` is
/// `B`'s `go` on a one-line signature, and `let x = x.clone(); x.go()` keeps
/// `A`'s, `x.clone()` included, on a signature written over three lines.
#[test]
fn a_let_rebinding_a_parameter_hides_it_by_binding_and_not_by_layout() {
    let found = answers(&[(
        "src/lib.rs",
        "#[derive(Clone)]\npub struct A;\nimpl A {\n    pub fn into_b(self) -> B { B }\n    pub fn go(&self) {}\n}\npub struct B;\nimpl B {\n    pub fn go(&self) {}\n}\npub fn one_line(x: A) {\n    let x = x.into_b();\n    x.go()\n}\npub fn two_lines(\n    x: &A,\n) {\n    let x = x.clone();\n    x.go()\n}\n",
    )]);
    let file = "src/lib.rs";
    assert_eq!(
        on(&found, file, 13),
        vec!["src/lib.rs::B::go [Some(InTree)]".to_string()]
    );
    assert!(
        on(&found, file, 18).iter().all(|a| !a.contains("Outside")),
        "{:?}",
        on(&found, file, 18)
    );
    assert_eq!(
        on(&found, file, 19),
        vec!["src/lib.rs::A::go [Some(InTree)]".to_string()]
    );
}
