//! Things measured on clap, each a false or a missing edge until it was
//! written down.
//!
//! A struct's fields are indexed by their struct, so `a.settings.set(…)` with
//! `a: &Arg` reads `Arg.settings` and not the `settings` another struct in
//! the file declares. A field typed for the whole file does not type a local
//! of the same name the scope binds. `.find(…)` on an iterator is the
//! iterator's, whatever it yields. And `use inner::Inner` imports from a
//! `mod` written in the same file, not from a crate called `inner`. An
//! operator calls the method of the trait it stands for, and `T::from(x)` the
//! `impl From` whose parameter is `x`'s type. A method called on an `Option`
//! or a `Vec` is the `Option`'s or the `Vec`'s, not the held type's. `Id ==
//! *o.get_id()` is the derived `PartialEq`, and two references compared run
//! `core`'s.

use muundo_core::models::CallResolution;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-clap-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// Every edge at a line: `(callee, resolution)`.
fn at(
    report: &muundo_core::models::AnalysisReport,
    file: &str,
    line: u32,
) -> Vec<(String, Option<CallResolution>)> {
    report
        .call_edges
        .iter()
        .filter(|e| e.file_path == file && e.line_number == line)
        .map(|e| (e.callee.clone(), e.resolution))
        .collect()
}

#[test]
fn a_rust_field_is_its_structs_a_local_shadows_a_field_and_an_iterator_keeps_its_find() {
    let dir = scratch();
    std::fs::write(
        dir.join("command.rs"),
        "mod inner {\n\
         \x20   pub enum Inner { Static(&'static str) }\n\
         \x20   impl Inner { pub fn from_static_ref(s: &'static str) -> Self { Inner::Static(s) } }\n\
         }\n\
         use inner::Inner;\n\
         pub struct AppFlags(u32);\n\
         impl AppFlags { pub fn set(&mut self, _f: u32) {} }\n\
         pub struct ArgFlags(u32);\n\
         impl ArgFlags { pub fn set(&mut self, _f: u32) {} }\n\
         pub struct Arg { settings: ArgFlags }\n\
         pub struct Command { settings: AppFlags, args: Vec<Arg>, subcommands: Vec<Command> }\n\
         impl Command {\n\
         \x20   pub fn find(&self, _n: &str) -> Option<&Command> { None }\n\
         \x20   pub fn aliases_to(&self, _n: &str) -> bool { true }\n\
         \x20   pub fn get_subcommands(&self) -> impl Iterator<Item = &Command> { self.subcommands.iter() }\n\
         \x20   pub fn walk(&mut self, a: &mut Arg, name: &str) {\n\
         \x20       a.settings.set(1);\n\
         \x20       self.settings.set(2);\n\
         \x20       let mut args: Vec<&Arg> = Vec::new();\n\
         \x20       args.push(a);\n\
         \x20       let _ = self.get_subcommands().find(|s| s.aliases_to(name));\n\
         \x20       let _ = Inner::from_static_ref(\"x\");\n\
         \x20   }\n\
         }\n",
    )
    .unwrap();
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    let one = |line: u32, leaf: &str| {
        at(&report, "command.rs", line)
            .into_iter()
            .find(|(c, _)| c.ends_with(leaf) || c == leaf)
            .unwrap_or_else(|| {
                panic!(
                    "no edge {leaf} at line {line}: {:?}",
                    at(&report, "command.rs", line)
                )
            })
    };
    assert!(
        one(17, "set").0.ends_with("::ArgFlags::set"),
        "a.settings is Arg's field: {:?}",
        one(17, "set")
    );
    assert!(
        one(18, "set").0.ends_with("::AppFlags::set"),
        "self.settings is Command's field: {:?}",
        one(18, "set")
    );
    // `args` is a local Vec here, not the `args` field: a Vec's `push` is
    // nobody's in this tree.
    assert_ne!(
        one(20, "push").1,
        Some(CallResolution::InTree),
        "{:?}",
        one(20, "push")
    );
    // `.find` on an iterator of Commands is the iterator's, not `Command::find`.
    assert_ne!(
        one(21, "find").1,
        Some(CallResolution::InTree),
        "{:?}",
        at(&report, "command.rs", 21)
    );
    assert!(
        at(&report, "command.rs", 21).iter().any(
            |(c, r)| c.ends_with("::Command::aliases_to") && *r == Some(CallResolution::InTree)
        ),
        "the closure's parameter is a Command: {:?}",
        at(&report, "command.rs", 21)
    );
    assert_eq!(
        one(22, "from_static_ref"),
        (
            "command.rs::Inner::from_static_ref".to_string(),
            Some(CallResolution::InTree)
        ),
        "a use of a module written in this file"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// clap's `self.groups.iter().any(|grp| grp.check())`: a loop variable and a
/// closure parameter receive what the collection holds, through `.iter()`,
/// from a field, a slice parameter or an `impl IntoIterator<Item = …>`. A
/// `let` holding `.iter()` holds the iterator, which declares no `find` here.
#[test]
fn a_loop_or_a_closure_over_iter_receives_the_element() {
    let dir = scratch();
    std::fs::write(
        dir.join("lib.rs"),
        "pub struct Group { pub id: u32 }\n\
         impl Group {\n\
         \x20   pub fn check(&self) -> bool { true }\n\
         \x20   pub fn find(&self) -> bool { true }\n\
         }\n\
         pub struct Cmd { groups: Vec<Group> }\n\
         impl Cmd {\n\
         \x20   pub fn a(&self) -> bool { self.groups.iter().any(|g| g.check()) }\n\
         \x20   pub fn b(&self) { for g in self.groups.iter() { g.check(); } }\n\
         \x20   pub fn c(&self, list: &[Group]) -> usize { list.iter().filter(|g| g.check()).count() }\n\
         \x20   pub fn d(&self) -> bool { let mut it = self.groups.iter(); it.find(|_| true).is_some() }\n\
         }\n\
         pub fn e<'a>(subs: impl IntoIterator<Item = &'a mut Group>) { subs.into_iter().for_each(|s| { s.check(); }); }\n\
         impl Cmd {\n\
         \x20   pub fn g(&self) -> usize { self.groups.iter().filter(|_| true).rev().filter(|g| g.check()).count() }\n\
         \x20   pub fn h(&self) -> bool { let mut it = self.groups.iter().filter(|_| true); it.find(|_| true).is_some() }\n\
         }\n",
    )
    .unwrap();
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    for line in [8, 9, 10, 13, 15] {
        assert!(
            at(&report, "lib.rs", line)
                .iter()
                .any(|(c, r)| c.ends_with("::Group::check") && *r == Some(CallResolution::InTree)),
            "line {line}: {:?}",
            at(&report, "lib.rs", line)
        );
    }
    assert!(
        !at(&report, "lib.rs", 11)
            .iter()
            .any(|(c, _)| c.ends_with("::Group::find")),
        "`it` is the iterator, not a Group: {:?}",
        at(&report, "lib.rs", 11)
    );
    assert!(
        !at(&report, "lib.rs", 16)
            .iter()
            .any(|(c, _)| c.ends_with("::Group::find")),
        "a `let` holding `filter(…)` holds the adapter: {:?}",
        at(&report, "lib.rs", 16)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `grp.id == *g` calls `Id`'s derived `eq`, and `n != *m` the `eq` an impl
/// writes; `k == 3` and `s == "x"` are the language's and leave no edge. A
/// loop over `&mut self.subcommands` reads the field on ITS struct, where
/// another struct declares a `groups` of another type, and `Vec<Self>` holds
/// the struct.
#[test]
fn a_comparison_calls_the_trees_eq_and_a_field_path_types_its_elements() {
    let dir = scratch();
    std::fs::write(
        dir.join("lib.rs"),
        "#[derive(PartialEq, Clone)]\n\
         pub struct Id(String);\n\
         pub struct Name(String);\n\
         impl PartialEq for Name { fn eq(&self, o: &Self) -> bool { self.0 == o.0 } }\n\
         pub struct ArgGroup { pub id: Id, pub name: Name }\n\
         pub struct Arg { pub groups: Vec<Id> }\n\
         pub struct Cmd { groups: Vec<ArgGroup>, subs: Vec<Self>, args: Vec<Arg> }\n\
         impl Cmd {\n\
         \x20   pub fn get_name(&self) -> bool { true }\n\
         \x20   pub fn a(&mut self, g: &Id, m: &Name, k: u32, s: &str) -> bool {\n\
         \x20       let found = self.groups.iter_mut().find(|grp| grp.id == *g).is_some();\n\
         \x20       let other = self.groups.iter().any(|grp| grp.name != *m);\n\
         \x20       let plain = k == 3 && s == \"x\";\n\
         \x20       for sc in &mut self.subs { sc.get_name(); }\n\
         \x20       found && other && plain\n\
         \x20   }\n\
         }\n",
    )
    .unwrap();
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    let reaches = |line: u32, suffix: &str| {
        at(&report, "lib.rs", line)
            .iter()
            .any(|(c, r)| c.ends_with(suffix) && *r == Some(CallResolution::InTree))
    };
    assert!(reaches(11, "::Id"), "{:?}", at(&report, "lib.rs", 11));
    assert!(reaches(12, "::Name::eq"), "{:?}", at(&report, "lib.rs", 12));
    assert!(
        at(&report, "lib.rs", 13).is_empty(),
        "comparing integers or strings is no call: {:?}",
        at(&report, "lib.rs", 13)
    );
    assert!(
        reaches(14, "::Cmd::get_name"),
        "{:?}",
        at(&report, "lib.rs", 14)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// clap's `self.args.iter().filter(|(_, matched)| matched.check_explicit(…))`:
/// a map field yields `(key, value)` pairs, and each name of the pair holds its
/// part, read from `args: FlatMap<Id, MatchedArg>`. `|&arg|` binds the name
/// inside the reference. A lone `|x|` over the map is a pair, never the key.
#[test]
fn a_pair_over_a_map_field_holds_its_parts() {
    let dir = scratch();
    std::fs::write(
        dir.join("lib.rs"),
        "pub struct Id(String);\n\
         impl Id { pub fn show(&self) -> bool { true } }\n\
         pub struct Matched;\n\
         impl Matched { pub fn check_explicit(&self) -> bool { true } }\n\
         pub struct FlatMap<K, V> { keys: Vec<K>, values: Vec<V> }\n\
         pub struct Matcher { args: FlatMap<Id, Matched>, ids: Vec<Id> }\n\
         impl Matcher {\n\
         \x20   pub fn a(&self) -> bool { self.args.iter().any(|(_, matched)| matched.check_explicit()) }\n\
         \x20   pub fn b(&self) -> bool { self.args.iter().any(|(id, _)| id.show()) }\n\
         \x20   pub fn c(&self) -> bool { self.ids.iter().any(|&id| id.show()) }\n\
         \x20   pub fn d(&self) -> bool { self.args.iter().any(|x| x.show()) }\n\
         }\n",
    )
    .unwrap();
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    let reaches = |line: u32, suffix: &str| {
        at(&report, "lib.rs", line)
            .iter()
            .any(|(c, r)| c.ends_with(suffix) && *r == Some(CallResolution::InTree))
    };
    assert!(
        reaches(8, "::Matched::check_explicit"),
        "{:?}",
        at(&report, "lib.rs", 8)
    );
    assert!(reaches(9, "::Id::show"), "{:?}", at(&report, "lib.rs", 9));
    assert!(reaches(10, "::Id::show"), "{:?}", at(&report, "lib.rs", 10));
    assert!(
        !reaches(11, "::Id::show"),
        "a lone name over a map holds a pair: {:?}",
        at(&report, "lib.rs", 11)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `self.settings | self.g_settings` calls the `bitor` of `impl BitOr for
/// AppFlags`, and `flags += more` its `add_assign`; `n | 4` on a `u32` is the
/// language's and leaves no edge. `Default::default()` ending `fn new() ->
/// Self` is the `default` of the type the `impl` is for.
#[test]
fn an_operator_calls_the_trees_method_and_a_returned_default_is_the_types() {
    let dir = scratch();
    std::fs::write(
        dir.join("lib.rs"),
        "#[derive(Clone, Copy)]\n\
         pub struct AppFlags(u32);\n\
         impl std::ops::BitOr for AppFlags { type Output = Self; fn bitor(self, r: Self) -> Self { AppFlags(self.0 | r.0) } }\n\
         impl std::ops::AddAssign for AppFlags { fn add_assign(&mut self, r: Self) { self.0 += r.0; } }\n\
         pub struct Cmd { settings: AppFlags, g_settings: AppFlags }\n\
         impl Cmd {\n\
         \x20   pub fn build(&mut self, more: AppFlags, n: u32) -> u32 {\n\
         \x20       self.settings = self.settings | self.g_settings;\n\
         \x20       self.settings += more;\n\
         \x20       n | 4\n\
         \x20   }\n\
         }\n\
         pub struct FlatMap { keys: Vec<u32> }\n\
         impl Default for FlatMap { fn default() -> Self { FlatMap { keys: Vec::new() } } }\n\
         impl FlatMap { pub fn new() -> Self { Default::default() } }\n",
    )
    .unwrap();
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    let reaches = |line: u32, suffix: &str| {
        at(&report, "lib.rs", line)
            .iter()
            .any(|(c, r)| c.ends_with(suffix) && *r == Some(CallResolution::InTree))
    };
    assert!(
        reaches(8, "::AppFlags::bitor"),
        "{:?}",
        at(&report, "lib.rs", 8)
    );
    assert!(
        reaches(9, "::AppFlags::add_assign"),
        "{:?}",
        at(&report, "lib.rs", 9)
    );
    assert!(
        at(&report, "lib.rs", 10).is_empty(),
        "an operator on an integer is no call: {:?}",
        at(&report, "lib.rs", 10)
    );
    assert!(
        reaches(15, "::FlatMap::default"),
        "{:?}",
        at(&report, "lib.rs", 15)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `StyledStr` has four `impl From`, all named `StyledStr::from`. The call
/// names the one whose parameter is the argument's type: `*name` with `name:
/// &&'static str` is the `&'static str` one, a `Cow` arm binds a `&str` or a
/// `String`. A value whose type the source does not write names none.
#[test]
fn a_from_names_the_impl_its_argument_type_picks() {
    let dir = scratch();
    std::fs::write(
        dir.join("lib.rs"),
        "use std::borrow::Cow;\n\
         pub struct StyledStr(String);\n\
         impl From<String> for StyledStr {\n\
         \x20   fn from(name: String) -> Self { StyledStr(name) }\n\
         }\n\
         impl From<&'static str> for StyledStr {\n\
         \x20   fn from(name: &'static str) -> Self { StyledStr(name.to_owned()) }\n\
         }\n\
         impl From<&'_ &'static str> for StyledStr {\n\
         \x20   fn from(name: &'_ &'static str) -> Self { Self::from(*name) }\n\
         }\n\
         impl From<Cow<'static, str>> for StyledStr {\n\
         \x20   fn from(cow: Cow<'static, str>) -> Self {\n\
         \x20       match cow {\n\
         \x20           Cow::Borrowed(s) => Self::from(s),\n\
         \x20           Cow::Owned(s) => Self::from(s),\n\
         \x20       }\n\
         \x20   }\n\
         }\n\
         pub fn made() -> StyledStr { let s = String::new(); StyledStr::from(s) }\n",
    )
    .unwrap();
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    let named = |line: u32| {
        report
            .call_edges
            .iter()
            .filter(|e| e.line_number == line && e.callee.ends_with("::StyledStr::from"))
            .map(|e| e.declaration_line)
            .collect::<Vec<_>>()
    };
    assert_eq!(named(10), vec![Some(7)]);
    assert_eq!(named(15), vec![Some(7)]);
    assert_eq!(named(16), vec![Some(4)]);
    assert_eq!(named(20), vec![None], "a `let` writes no type");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_method_on_an_option_or_a_vec_is_not_the_held_types() {
    let dir = scratch();
    std::fs::write(
        dir.join("lib.rs"),
        "#[derive(Clone, PartialEq)]\n\
         pub struct Range { n: u32 }\n\
         impl Range {\n\
         \x20   pub fn as_ref(&self) -> &u32 { &self.n }\n\
         }\n\
         pub struct Holder { range: Option<Range>, ranges: Vec<Range> }\n\
         impl Holder {\n\
         \x20   fn get(&self) -> Option<Range> { None }\n\
         \x20   pub fn work(&self, kept: Option<Range>) -> bool {\n\
         \x20       let a = self.range.as_ref();\n\
         \x20       let b = self.ranges.clone();\n\
         \x20       let c = self.range == None;\n\
         \x20       let d = self.get().as_ref().is_some();\n\
         \x20       let e = kept.as_ref();\n\
         \x20       let f = self.get().unwrap().as_ref();\n\
         \x20       a.is_some() && b.is_empty() && c && d && e.is_some() && *f == 0\n\
         \x20   }\n\
         }\n",
    )
    .unwrap();
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    let on_range = |line: u32| {
        at(&report, "lib.rs", line)
            .iter()
            .any(|(callee, _)| callee == "lib.rs::Range" || callee == "lib.rs::Range::as_ref")
    };
    for line in 10..=14 {
        assert!(
            !on_range(line),
            "line {line}: {:?}",
            at(&report, "lib.rs", line)
        );
    }
    assert!(on_range(15), "an unwrapped `Option` hands on its `Range`");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_getter_types_the_right_of_a_comparison_and_references_compare_in_core() {
    let dir = scratch();
    std::fs::write(
        dir.join("lib.rs"),
        "#[derive(Clone, PartialEq)]\n\
         pub struct Id(String);\n\
         impl PartialEq<str> for Id {\n\
         \x20   fn eq(&self, other: &str) -> bool { self.0 == other }\n\
         }\n\
         pub struct Arg { id: Id }\n\
         impl Arg {\n\
         \x20   pub fn get_id(&self) -> &Id { &self.id }\n\
         }\n\
         pub fn same(a: &Arg, o: &Arg) -> bool { a.id == *o.get_id() }\n\
         pub fn refs(one: &Id, two: &Id) -> bool { one == two }\n",
    )
    .unwrap();
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    let compared = |line: u32| {
        report
            .call_edges
            .iter()
            .filter(|e| e.line_number == line && matches!(e.wrote.as_deref(), Some("==")))
            .map(|e| e.callee.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(compared(10), vec!["lib.rs::Id".to_string()]);
    assert!(compared(11).is_empty(), "{:?}", compared(11));
    let _ = std::fs::remove_dir_all(&dir);
}
