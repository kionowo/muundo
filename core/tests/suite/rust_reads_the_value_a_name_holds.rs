//! What a Rust name holds, read where the source writes it — each case a
//! wrong or missing answer against rustc on clap.
//!
//! A field of a local is the field of the local's type, not of the struct the
//! call is written in. A trait method without a body is no answer: the code
//! that runs is an implementation's. `std::slice::Iter` is the standard
//! library's, whatever the tree calls `Iter`. `Err(error)` holds the error,
//! which `-> ClapResult<()>` does not name. `use inner::Inner` in a module
//! file imports the `mod inner` that file writes. `.find(|x| …)` hands the
//! next closure the element, and `let cmd = self.cmd.clone()` the field.
//! A name bound from a path through itself is answered, not followed forever.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A crate of files, analysed: `(file, line, callee, resolution)` per edge.
fn answers(files: &[(&str, &str)]) -> Vec<(String, u32, String, String)> {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir: PathBuf = std::env::temp_dir().join(format!(
        "muundo-rust-holds-{}-{}",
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

const SETTINGS: &str = "\
pub struct ArgFlags;
impl ArgFlags {
    pub fn set(&mut self) {}
}
pub struct AppFlags;
impl AppFlags {
    pub fn set(&mut self) {}
}
pub struct KeyMap;
impl KeyMap {
    pub fn push(&mut self) {}
}
pub struct Arg {
    pub settings: ArgFlags,
}
pub struct Group {
    pub args: Vec<u32>,
}
pub struct Command {
    settings: AppFlags,
    args: KeyMap,
    all: Vec<Arg>,
    groups: Vec<Group>,
}
impl Command {
    pub fn build(&mut self) {
        for a in self.all.iter_mut() {
            a.settings.set();
        }
        if let Some(g) = self.groups.iter_mut().find(|g| g.args.is_empty()) {
            g.args.push(1);
        }
    }
}
";

/// `a.settings` is `Arg`'s where `a` is an `Arg`, and `g.args` is `Group`'s
/// `Vec`, though the call is written inside `Command`, whose own `settings`
/// and `args` have a `set` and a `push` of their own.
#[test]
fn a_field_of_a_local_is_the_field_of_its_type() {
    let found = answers(&[("src/lib.rs", SETTINGS)]);
    let named: Vec<&str> = found
        .iter()
        .map(|(_, _, callee, _)| callee.as_str())
        .collect();
    assert!(named.contains(&"src/lib.rs::ArgFlags::set"), "{named:?}");
    assert!(!named.contains(&"src/lib.rs::AppFlags::set"), "{named:?}");
    assert!(!named.contains(&"src/lib.rs::KeyMap::push"), "{named:?}");
}

/// A call on `impl Convert` reaches the implementation of whichever type is
/// passed: the one the crate writes, where it writes one; the trait's
/// bodiless declaration is no answer. A default body nothing overrides is.
/// Two name the trait's own method — the site names neither implementation.
#[test]
fn a_trait_method_without_a_body_reaches_its_one_implementation() {
    let with = |impls: &str| {
        let source = format!("pub trait Convert {{\n    fn convert(self) -> u8;\n    fn twice(self) -> u8 where Self: Sized {{ 2 }}\n}}\n{impls}pub fn run(c: impl Convert, d: impl Convert) -> u8 {{\n    c.convert() + d.twice()\n}}\n");
        let found = answers(&[("src/lib.rs", source.as_str())]);
        let line = on(&found, "src/lib.rs", 12);
        assert!(
            line.iter()
                .any(|edge| edge.ends_with("::Convert::twice [Some(InTree)]")),
            "{line:?}"
        );
        line.into_iter()
            .filter(|edge| edge.contains("convert") && edge.contains("InTree"))
            .collect::<Vec<String>>()
    };
    let one = with("impl Convert for u8 {\n    fn convert(self) -> u8 { self }\n}\n\n\n\n");
    assert_eq!(one, ["src/lib.rs::u8::convert [Some(InTree)]"]);
    let two = with("impl Convert for u8 {\n    fn convert(self) -> u8 { self }\n}\nimpl Convert for char {\n    fn convert(self) -> u8 { 0 }\n}\n");
    assert_eq!(two, ["src/lib.rs::Convert::convert [Some(InTree)]"]);
}

/// `keys: std::slice::Iter<'a, u8>` is the standard library's iterator:
/// `self.keys.next()` is not the `next` of the tree's own `Iter`.
#[test]
fn a_standard_library_path_is_not_a_type_of_the_tree() {
    let found = answers(&[(
        "src/lib.rs",
        "pub struct Iter<'a> {\n    keys: std::slice::Iter<'a, u8>,\n}\nimpl<'a> Iterator for Iter<'a> {\n    type Item = &'a u8;\n    fn next(&mut self) -> Option<&'a u8> {\n        self.keys.next()\n    }\n}\n",
    )]);
    let line = on(&found, "src/lib.rs", 7);
    assert!(line.iter().all(|edge| !edge.contains("InTree")), "{line:?}");
}

/// `if let Err(error) = p.get()` binds the error, which `-> Result<(),
/// Error>` names second: nothing says it left the tree.
#[test]
fn an_error_pattern_holds_no_type_the_call_names_first() {
    let found = answers(&[(
        "src/lib.rs",
        "pub struct Error;\nimpl Error {\n    pub fn use_stderr(&self) -> bool { true }\n}\npub type Res<T, E = Error> = Result<T, E>;\npub fn get() -> Res<()> { Ok(()) }\npub fn run() -> bool {\n    if let Err(error) = get() {\n        return error.use_stderr();\n    }\n    false\n}\n",
    )]);
    let line = on(&found, "src/lib.rs", 9);
    assert!(
        line.iter().all(|edge| !edge.contains("Outside")),
        "{line:?}"
    );
}

/// In `builder/str.rs`, `use inner::Inner;` imports the `mod inner` the file
/// writes — twice here, once per feature, as clap does.
#[test]
fn an_inline_module_of_a_module_file_is_the_trees() {
    let found = answers(&[
        ("src/lib.rs", "pub mod builder;\n"),
        ("src/builder/mod.rs", "pub mod str;\n"),
        (
            "src/builder/str.rs",
            "pub fn make() {\n    let _ = Inner::from_static_ref(\"x\");\n}\n\n#[cfg(feature = \"a\")]\npub(crate) mod inner {\n    pub(crate) struct Inner;\n    impl Inner {\n        pub(crate) fn from_static_ref(_: &'static str) -> Self { Inner }\n    }\n}\n\n#[cfg(not(feature = \"a\"))]\npub(crate) mod inner {\n    pub(crate) struct Inner;\n    impl Inner {\n        pub(crate) fn from_static_ref(_: &'static str) -> Self { Inner }\n    }\n}\n\npub(crate) use inner::Inner;\n",
        ),
    ]);
    let line = on(&found, "src/builder/str.rs", 2);
    assert!(
        line.iter().all(|edge| !edge.contains("Outside")),
        "{line:?}"
    );
    assert!(line.iter().any(|edge| edge.contains("InTree")), "{line:?}");
}

/// `.find(|sc| …)` hands `.map(|sc| …)` the element — and a method of the
/// tree called `find` taking a name does not; `let cmd = self.cmd.clone()`
/// holds the field.
#[test]
fn a_closure_after_find_and_a_cloned_field_are_typed() {
    let found = answers(&[(
        "src/lib.rs",
        "#[derive(Clone)]\npub struct Command { subs: Vec<Command>, args: Vec<Arg> }\npub struct Arg;\nimpl Arg {\n    pub fn hidden(&self) -> bool { true }\n}\npub struct Help<'c> { cmd: &'c Command }\nimpl Command {\n    pub fn get_subcommands(&self) -> impl Iterator<Item = &Self> { self.subs.iter() }\n    pub fn find(&self, _n: &str) -> Option<&Arg> { self.args.first() }\n    pub fn name(&self) -> &str { \"\" }\n    pub fn short(&self) -> bool { true }\n    pub fn build(&mut self) {}\n    pub fn b(&self) -> Option<&str> {\n        self.get_subcommands()\n            .find(|sc| sc.short())\n            .map(|sc| sc.name())\n    }\n    pub fn c(&self) -> bool {\n        self.find(\"x\").map(|a| a.hidden()).unwrap_or(false)\n    }\n}\nimpl<'c> Help<'c> {\n    pub fn go(&self) {\n        let mut cmd = self.cmd.clone();\n        cmd.build();\n    }\n}\n",
    )]);
    assert!(
        on(&found, "src/lib.rs", 17)
            .contains(&"src/lib.rs::Command::name [Some(InTree)]".to_string()),
        "{:?}",
        on(&found, "src/lib.rs", 17)
    );
    assert!(
        on(&found, "src/lib.rs", 20)
            .contains(&"src/lib.rs::Arg::hidden [Some(InTree)]".to_string()),
        "{:?}",
        on(&found, "src/lib.rs", 20)
    );
    assert_eq!(
        on(&found, "src/lib.rs", 26),
        ["src/lib.rs::Command::build [Some(InTree)]"]
    );
}

/// `let output = output.split_at_mut(1).1;` — pyo3's `inspect.rs` — asks what
/// `output` holds on the line that binds it, which asked the same question
/// again until the stack ran out and the whole analysis aborted.
#[test]
fn a_name_bound_from_a_path_through_itself_is_answered() {
    let found = answers(&[(
        "src/lib.rs",
        "pub fn f(output: &mut [u8]) {\n    let output = output.split_at_mut(1).1;\n    output.fill(0);\n}\n",
    )]);
    assert!(!on(&found, "src/lib.rs", 3).is_empty(), "{found:?}");
}

const TREE: &str = "\
use std::ops::Sub;
#[derive(Clone, Copy)]
pub struct TreeIndex(usize);
impl Sub<usize> for TreeIndex {
    type Output = TreeIndex;
    fn sub(self, rhs: usize) -> Self { TreeIndex(self.0 - rhs) }
}
pub struct Item { pub start: usize }
pub struct Node<T> { pub item: T }
pub struct Tree<T> { nodes: Vec<Node<T>> }
impl<T> std::ops::Index<TreeIndex> for Tree<T> {
    type Output = Node<T>;
    fn index(&self, ix: TreeIndex) -> &Self::Output { &self.nodes[ix.0] }
}
pub struct Parser { tree: Tree<Item> }
impl Parser {
    fn span(&self, start: TreeIndex, cur_ix: TreeIndex) -> usize {
        let end_ix = self.tree[cur_ix].item.start;
        end_ix - 1
    }
}
";

/// `let end_ix = self.tree[cur_ix].item.start;` holds `Item::start`, a
/// `usize`, as pulldown-cmark writes it: not the `start: TreeIndex` the
/// function takes, which the field's last segment spells. `end_ix - 1` is
/// no call of `TreeIndex::sub`.
#[test]
fn a_field_of_an_indexed_element_is_not_the_name_it_ends_with() {
    let found = answers(&[("src/lib.rs", TREE)]);
    assert!(
        !on(&found, "src/lib.rs", 19)
            .iter()
            .any(|a| a.contains("TreeIndex::sub")),
        "{:?}",
        on(&found, "src/lib.rs", 19)
    );
}

const STRINGS: &str = "\
#[derive(Clone, Copy)]
pub struct InlineStr { inner: [u8; 4] }
impl AsRef<str> for InlineStr {
    fn as_ref(&self) -> &str { \"\" }
}
pub enum CowStr<'a> { Borrowed(&'a str), Inlined(InlineStr) }
impl<'a> AsRef<str> for CowStr<'a> {
    fn as_ref(&self) -> &str { \"\" }
}
impl<'a> Clone for CowStr<'a> {
    fn clone(&self) -> Self { CowStr::Borrowed(\"\") }
}
impl<'a> From<CowStr<'a>> for String {
    fn from(s: CowStr<'a>) -> Self {
        match s {
            CowStr::Inlined(s) => s.as_ref().into(),
            CowStr::Borrowed(s) => s.into(),
        }
    }
}
pub struct HeadingAttributes<'a> { pub id: Option<CowStr<'a>>, pub classes: Vec<CowStr<'a>> }
pub struct Tag<'a> { pub id: Option<CowStr<'a>>, pub classes: Vec<CowStr<'a>> }
pub struct Allocs<'a> { h: Vec<HeadingAttributes<'a>> }
impl<'a> Allocs<'a> {
    pub fn index(&self, ix: usize) -> &HeadingAttributes<'a> { &self.h[ix] }
}
pub fn item_to_event<'a>(allocs: &Allocs<'a>) -> Tag<'a> {
    let HeadingAttributes { id, classes } = allocs.index(0);
    Tag {
        id: id.clone(),
        classes: classes.clone(),
    }
}
";

/// pulldown-cmark's `CowStr`: `CowStr::Inlined(s) => s.as_ref()` calls the
/// `InlineStr`'s, not the parameter `s: CowStr` the arm shadows; and
/// `id.clone()` on an `Option<CowStr>`, `classes.clone()` on a
/// `Vec<CowStr>`, are the wrapper's, which holds a `CowStr` and does not
/// dereference to one.
#[test]
fn an_arm_shadows_the_parameter_and_a_wrapper_keeps_its_own_methods() {
    let found = answers(&[("src/lib.rs", STRINGS)]);
    assert!(
        on(&found, "src/lib.rs", 16)
            .contains(&"src/lib.rs::InlineStr::as_ref [Some(InTree)]".to_string()),
        "{:?}",
        on(&found, "src/lib.rs", 16)
    );
    for line in [30, 31] {
        assert!(
            !on(&found, "src/lib.rs", line)
                .iter()
                .any(|a| a.contains("CowStr::clone")),
            "{line}: {:?}",
            on(&found, "src/lib.rs", line)
        );
    }
}
