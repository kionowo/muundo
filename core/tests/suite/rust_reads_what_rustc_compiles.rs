//! Calls rustc compiles that a reader of the source has to work out — each
//! case a call on clap that muundo left without an answer, against rustc.
//!
//! The declaration the default features build, of two under `#[cfg]`. A
//! turbofish. What a tree's own iterator yields, its `Index` hands back and
//! a mapping closure returns. `if` and `match` values, a shadowing `let`, a
//! module path, a macro that unwraps. The derived `eq` and `clone`, a closure
//! typed by the `Fn` bound it is given to, a part of a tuple, a `for` loop's
//! `next`, and an operator's `index`.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A crate of files, analysed: every edge as `callee [resolution]`, and the
/// declaration line an edge names.
fn analysed(files: &[(&str, &str)]) -> muundo_core::models::AnalysisReport {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir: PathBuf = std::env::temp_dir().join(format!(
        "muundo-rust-rustc-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let manifest = "[package]\nname = \"r\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[features]\ndefault = [\"color\"]\ncolor = []\n";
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
}

/// Every callee placed in the tree.
fn in_tree(report: &muundo_core::models::AnalysisReport) -> BTreeSet<String> {
    report
        .call_edges
        .iter()
        .filter(|e| e.resolution == Some(muundo_core::models::CallResolution::InTree))
        .map(|e| e.callee.clone())
        .collect()
}

/// `print` written twice, under `color` and under its `not`: the default
/// features turn `color` on, and the call names that declaration's line.
#[test]
fn the_default_features_choose_between_two_cfg_declarations() {
    let report = analysed(&[(
        "src/lib.rs",
        "pub struct Colorizer;\nimpl Colorizer {\n    #[cfg(feature = \"color\")]\n    pub fn print(&self) {}\n    #[cfg(not(feature = \"color\"))]\n    pub fn print(&self) {}\n}\npub fn go(c: &Colorizer) {\n    c.print();\n}\n",
    )]);
    let line = report
        .call_edges
        .iter()
        .find(|e| e.callee.ends_with("Colorizer::print"))
        .and_then(|e| e.declaration_line);
    assert_eq!(line, Some(4), "{:?}", report.call_edges);
}

/// A turbofish, a mapping closure, `if` and shadowing `let`s, a module path,
/// an unwrapping macro and a field element's tuple part.
#[test]
fn values_read_through_what_the_source_writes_around_them() {
    let report = analysed(&[
        (
            "src/lib.rs",
            "macro_rules! some {\n    ($e:expr) => {\n        match $e {\n            Some(v) => v,\n            None => {\n                return None;\n            }\n        }\n    };\n}\npub mod util;\n#[derive(Clone)]\npub struct Styled(String);\nimpl Styled {\n    pub fn wrap(&mut self) {}\n    pub fn as_str(&self) -> &str { &self.0 }\n}\npub struct Ranged<T>(Option<T>);\nimpl<T> Ranged<T> {\n    pub fn new() -> Self { Ranged(None) }\n    pub fn range(self) -> Self { self }\n}\npub struct Arg;\nimpl Arg {\n    pub fn hidden(&self) -> bool { true }\n}\npub struct Command { about: Option<Styled>, args: Vec<Arg>, subs: Vec<Command>, aliases: Vec<(Styled, bool)> }\nimpl Command {\n    pub fn get_about(&self) -> Option<&Styled> { self.about.as_ref() }\n    pub fn find(&self, i: usize) -> Option<&Arg> { self.args.get(i) }\n    pub fn flag(&self) -> bool { true }\n    pub fn a(&self) -> Option<bool> {\n        let _ = Ranged::<i64>::new().range();\n        let _ = (0..2).filter_map(|i| self.find(i)).map(|x| x.hidden());\n        let about = if self.flag() { self.get_about().or_else(|| self.get_about()) } else { self.get_about() };\n        if let Some(output) = about {\n            let mut output = output.clone();\n            output.wrap();\n        }\n        let _ = crate::util::truthy(\"y\");\n        let _ = self.aliases.iter().map(|a| a.0.as_str());\n        let sc = some!(self.subs.iter().find(|s| s.flag()));\n        Some(sc.flag())\n    }\n}\n",
        ),
        ("src/util/mod.rs", "mod truthy;\npub(crate) use self::truthy::truthy;\n"),
        ("src/util/truthy.rs", "pub(crate) fn truthy(v: &str) -> bool {\n    v == \"y\"\n}\n"),
    ]);
    let named = in_tree(&report);
    for wanted in [
        "src/lib.rs::Ranged::new",
        "src/lib.rs::Ranged::range",
        "src/lib.rs::Arg::hidden",
        "src/lib.rs::Styled",
        "src/lib.rs::Styled::wrap",
        "src/util/truthy.rs::truthy",
        "src/lib.rs::Styled::as_str",
        "src/lib.rs::Command::flag",
    ] {
        assert!(named.contains(wanted), "{wanted}: {named:?}");
    }
}

/// What a tree's own types hand back: the tuple its `Iterator` yields, read
/// through the type's arguments; its `Index`'s `Output`, with the call to
/// `index` itself; the `next` a `for` loop calls on it.
#[test]
fn a_trees_iterator_and_index_say_what_they_hand_back() {
    let report = analysed(&[(
        "src/lib.rs",
        "use std::ops::Index;\npub struct Id;\npub struct Matched;\nimpl Matched {\n    pub fn check(&self) -> bool { true }\n    pub fn is_ok(&self) -> bool { true }\n}\npub struct Iter<'a, K, V> { k: std::slice::Iter<'a, K>, v: std::slice::Iter<'a, V> }\nimpl<'a, K, V> Iterator for Iter<'a, K, V> {\n    type Item = (&'a K, &'a V);\n    fn next(&mut self) -> Option<(&'a K, &'a V)> { Some((self.k.next()?, self.v.next()?)) }\n}\npub struct Map { keys: Vec<Id>, values: Vec<Matched> }\nimpl Map {\n    pub fn iter(&self) -> Iter<'_, Id, Matched> { Iter { k: self.keys.iter(), v: self.values.iter() } }\n    pub fn pairs(&self) -> Iter<'_, Id, Matched> { self.iter() }\n    pub fn itself(&self) -> &Map { self }\n}\nimpl Index<usize> for Map {\n    type Output = Matched;\n    fn index(&self, i: usize) -> &Matched { &self.values[i] }\n}\npub fn go(m: &Map) -> usize {\n    let last = &m.itself()[0];\n    let _ = last.is_ok();\n    for (_, v) in m.iter() {\n        let _ = v;\n    }\n    m.pairs().filter(|(_, v)| v.check()).count()\n}\n",
    )]);
    let named = in_tree(&report);
    for wanted in [
        "src/lib.rs::Matched::check",
        "src/lib.rs::Map::index",
        "src/lib.rs::Iter::next",
    ] {
        assert!(named.contains(wanted), "{wanted}: {named:?}");
    }
}

/// `Id == Id` is the derived `eq`, though `Id` writes `PartialEq<&str>`; a
/// closure takes what its function's `Fn` bound says; `a.clone()` on a
/// parameter written `&Self` is the derived `clone` of the impl's type.
#[test]
fn derived_traits_and_closures_given_to_the_trees_functions() {
    let report = analysed(&[(
        "src/lib.rs",
        "#[derive(Clone, PartialEq)]\npub struct Id(String);\nimpl PartialEq<&str> for Id {\n    fn eq(&self, o: &&str) -> bool { self.0 == *o }\n}\npub struct Arg { pub id: Id }\nimpl Arg {\n    pub fn long(&self) -> bool { true }\n}\nimpl From<&Self> for Id {\n    fn from(a: &Self) -> Self {\n        a.clone()\n    }\n}\npub struct Command { args: Vec<Arg> }\nimpl Command {\n    pub fn long(&self) -> bool { false }\n    pub fn two_of<F>(&self, f: F) -> usize\n    where\n        F: Fn(&Arg) -> bool,\n    {\n        self.args.iter().filter(|a| f(a)).count()\n    }\n    pub fn has(&self, g: &Id) -> bool {\n        self.args.iter().any(|a| a.id == *g) && self.two_of(|x| x.long()) > 1\n    }\n}\n",
    )]);
    let named = in_tree(&report);
    assert!(named.contains("src/lib.rs::Id"), "{named:?}");
    assert!(named.contains("src/lib.rs::Arg::long"), "{named:?}");
    assert!(!named.contains("src/lib.rs::Command::long"), "{named:?}");
}
