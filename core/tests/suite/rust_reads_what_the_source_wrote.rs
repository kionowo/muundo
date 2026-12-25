//! Rust writes the type of most locals nowhere, and muundo needs no inference
//! to place a call on one.
//!
//! What the source DOES write is the expression that filled the name. The call
//! at the end of that expression, the type argument of what it returns, and
//! the `Self` an `impl` block gives meaning to are all written down — and each
//! of these was being walked past. Measured against rustc's debug info on
//! clap: 1 367 calls placed becomes 1 793 of 2 173.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-rust-reads-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src")).expect("scratch dir");
    dir
}

/// One crate, one file, analysed.
fn analysed(dir: &Path, body: &str) -> muundo_core::models::AnalysisReport {
    std::fs::write(dir.join("src/lib.rs"), body).expect("write");
    muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.to_path_buf(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds")
}

/// Every callee muundo named on one line.
fn at(report: &muundo_core::models::AnalysisReport, line: u32) -> String {
    report
        .call_edges
        .iter()
        .filter(|e| e.line_number == line)
        .map(|e| format!("{} [{:?}]", e.callee, e.resolution))
        .collect::<Vec<_>>()
        .join(",")
}

/// The type the caller's own declaration is in, when it returns `Self`.
#[test]
fn a_self_return_names_the_type_its_impl_is_on() {
    let dir = scratch();
    let report = analysed(
        &dir,
        "pub struct Styled { pub n: i32 }\n\
         impl Styled {\n\
         \x20   pub fn new() -> Self { Styled { n: 0 } }\n\
         \x20   pub fn with(mut self, v: i32) -> Self { self.n = v; self }\n\
         \x20   pub fn print(&self) -> i32 { self.n }\n\
         }\n\
         pub fn go() -> i32 {\n\
         \x20   let s = Styled::new().with(1);\n\
         \x20   s.print()\n\
         }\n",
    );
    assert!(
        at(&report, 9).contains("Styled::print"),
        "`-> Self` is the type the impl is on: {}",
        at(&report, 9),
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A method that hands its receiver back is not the end of the chain, and the
/// type argument of what the call before it returned is where the next call
/// lands.
#[test]
fn a_chain_looks_past_unwrap_and_into_the_option() {
    let dir = scratch();
    let report = analysed(
        &dir,
        "pub struct Range { pub lo: i32 }\n\
         impl Range {\n\
         \x20   pub fn min_values(&self) -> i32 { self.lo }\n\
         }\n\
         pub struct Arg { pub num: Option<Range> }\n\
         impl Arg {\n\
         \x20   pub fn get_num_args(&self) -> Option<Range> { None }\n\
         \x20   pub fn probe(&self) -> i32 {\n\
         \x20       self.get_num_args().expect(\"x\").min_values()\n\
         \x20   }\n\
         }\n",
    );
    assert!(
        at(&report, 9).contains("Range::min_values"),
        "past `expect`, into the `Option`: {}",
        at(&report, 9),
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `for x in …` and `|x| …` both bind what the receiver yields, and
/// `impl Iterator<Item = &Arg>` writes that element down.
#[test]
fn a_loop_and_a_closure_bind_what_the_receiver_yields() {
    let dir = scratch();
    let report = analysed(
        &dir,
        "pub struct Arg { pub id: u32 }\n\
         impl Arg {\n\
         \x20   pub fn get_id(&self) -> u32 { self.id }\n\
         \x20   pub fn is_set(&self) -> bool { true }\n\
         }\n\
         pub struct Cmd { pub args: Vec<Arg> }\n\
         impl Cmd {\n\
         \x20   pub fn get_arguments(&self) -> impl Iterator<Item = &Arg> + '_ { self.args.iter() }\n\
         \x20   pub fn probe(&self) -> u32 {\n\
         \x20       let mut n = 0;\n\
         \x20       for arg in self.get_arguments() {\n\
         \x20           n += arg.get_id();\n\
         \x20       }\n\
         \x20       n\n\
         \x20   }\n\
         \x20   pub fn any_set(&self) -> bool {\n\
         \x20       self.get_arguments().any(|a| a.is_set())\n\
         \x20   }\n\
         }\n",
    );
    assert!(
        at(&report, 12).contains("Arg::get_id"),
        "the loop binds the element: {}",
        at(&report, 12),
    );
    assert!(
        at(&report, 17).contains("Arg::is_set"),
        "the closure binds the same element: {}",
        at(&report, 17),
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A name bound to a FIELD holds that field's written type — and its element.
#[test]
fn a_name_bound_to_a_field_holds_what_the_field_holds() {
    let dir = scratch();
    let report = analysed(
        &dir,
        "pub struct Sub { pub n: i32 }\n\
         impl Sub {\n\
         \x20   pub fn build(&mut self) { self.n += 1; }\n\
         }\n\
         pub struct Cmd { pub subs: Vec<Sub> }\n\
         impl Cmd {\n\
         \x20   pub fn probe(&mut self) {\n\
         \x20       for sc in &mut self.subs {\n\
         \x20           sc.build();\n\
         \x20       }\n\
         \x20   }\n\
         }\n",
    );
    assert!(
        at(&report, 9).contains("Sub::build"),
        "`Vec<Sub>` says both the container and the element: {}",
        at(&report, 9),
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A chain written down the page is one chain, however many lines it takes.
#[test]
fn a_chain_written_down_the_page_is_walked_segment_by_segment() {
    let dir = scratch();
    let report = analysed(
        &dir,
        "pub struct Made { pub n: i32 }\n\
         impl Made {\n\
         \x20   pub fn run(&self) -> i32 { self.n }\n\
         }\n\
         pub struct Builder;\n\
         impl Builder {\n\
         \x20   pub fn new() -> Builder { Builder }\n\
         \x20   pub fn with(self) -> Builder { self }\n\
         \x20   pub fn create(self) -> Made { Made { n: 1 } }\n\
         }\n\
         pub fn go() -> i32 {\n\
         \x20   Builder::new()\n\
         \x20       .with()\n\
         \x20       .create()\n\
         \x20       .run()\n\
         }\n",
    );
    assert!(
        at(&report, 15).contains("Made::run"),
        "three links, four lines: {}",
        at(&report, 15),
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `crate::` and `super::` prove the target is in this crate, and the module
/// path between the root and the type is one this analysis does not record.
#[test]
fn a_path_written_from_the_crate_root_stays_in_the_crate() {
    let dir = scratch();
    let report = analysed(
        &dir,
        "pub mod err {\n\
         \x20   pub struct Error;\n\
         \x20   impl Error {\n\
         \x20       pub fn invalid(n: i32) -> Error { let _ = n; Error }\n\
         \x20   }\n\
         }\n\
         pub mod uses {\n\
         \x20   pub fn a() -> crate::err::Error { crate::err::Error::invalid(1) }\n\
         \x20   pub fn b() -> super::err::Error { super::err::Error::invalid(2) }\n\
         }\n",
    );
    for line in [8, 9] {
        assert!(
            at(&report, line).contains("Error::invalid") && at(&report, line).contains("InTree"),
            "rooted in this crate, so never outside it: {}",
            at(&report, line),
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// The code inside `assert!(…)` is code the author wrote, and so is the
/// closure that binds the receiver of a call in it.
#[test]
fn a_closure_inside_a_macro_binds_as_one_outside_it() {
    let dir = scratch();
    let report = analysed(
        &dir,
        "pub struct Arg { pub n: i32 }\n\
         impl Arg {\n\
         \x20   pub fn is_set(&self) -> bool { self.n > 0 }\n\
         }\n\
         pub struct Command { args: Vec<Arg> }\n\
         impl Command {\n\
         \x20   pub fn get_arguments(&self) -> impl Iterator<Item = &Arg> { self.args.iter() }\n\
         }\n\
         pub fn check(cmd: &Command) {\n\
         \x20   assert!(cmd.get_arguments().any(|x| x.is_set()), \"none set\");\n\
         }\n",
    );
    assert!(
        at(&report, 10).contains("Arg::is_set [Some(InTree)]"),
        "the closure in the macro binds `x` to an `Arg`: {}",
        at(&report, 10),
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `&'a self` is a receiver, as `&self` is: a method declaring a lifetime on
/// it takes the arguments its call passes.
#[test]
fn a_receiver_with_a_lifetime_is_not_an_argument() {
    let dir = scratch();
    let report = analysed(
        &dir,
        "pub struct Command { n: i32 }\n\
         impl Command {\n\
         \x20   pub fn groups_for<'a>(&'a self, id: i32) -> i32 { self.n + id }\n\
         }\n\
         pub fn go(cmd: &Command) -> i32 {\n\
         \x20   cmd.groups_for(1)\n\
         }\n",
    );
    assert!(
        at(&report, 6).contains("Command::groups_for [Some(InTree)]"),
        "one argument passed, one declared: {}",
        at(&report, 6),
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `Default::default()` as a field's value calls the `default` of the type the
/// struct declares for that field — when that type is one name. An
/// `Option<Flags>` field calls `Option`'s, which is not the tree's.
#[test]
fn a_default_in_a_struct_is_the_default_of_the_fields_type() {
    let dir = scratch();
    let report = analysed(
        &dir,
        "#[derive(Default)]\n\
         pub struct Flags(u32);\n\
         pub struct Settings { pub flags: Flags, pub maybe: Option<Flags>, pub n: u32 }\n\
         impl Default for Settings {\n\
         \x20   fn default() -> Self {\n\
         \x20       Self {\n\
         \x20           flags: Default::default(),\n\
         \x20           maybe: Default::default(),\n\
         \x20           n: 0,\n\
         \x20       }\n\
         \x20   }\n\
         }\n\
         pub fn make() -> Settings {\n\
         \x20   Settings {\n\
         \x20       n: 3,\n\
         \x20       ..Default::default()\n\
         \x20   }\n\
         }\n",
    );
    assert!(
        at(&report, 7).contains("Flags [Some(InTree)]"),
        "the field is a `Flags`, which derives `Default`: {}",
        at(&report, 7),
    );
    assert!(
        !at(&report, 8).contains("InTree"),
        "an `Option`'s default is not the tree's: {}",
        at(&report, 8),
    );
    assert!(
        at(&report, 16).contains("Settings::default [Some(InTree)]"),
        "the base is a `Settings`: {}",
        at(&report, 16),
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `if let Some((first, second)) = cmd.two_args_of()`: each name holds the
/// part of the tuple the declaration returns.
#[test]
fn a_tuple_pattern_holds_the_parts_the_call_returns() {
    let dir = scratch();
    let report = analysed(
        &dir,
        "pub struct Arg { pub n: i32 }\n\
         impl Arg {\n\
         \x20   pub fn get_id(&self) -> i32 { self.n }\n\
         }\n\
         pub struct Command { args: Vec<Arg> }\n\
         impl Command {\n\
         \x20   pub fn two_args_of(&self) -> Option<(&Arg, &Arg)> { Some((self.args.first()?, self.args.last()?)) }\n\
         }\n\
         pub fn go(cmd: &Command) -> i32 {\n\
         \x20   if let Some((first, second)) = cmd.two_args_of() {\n\
         \x20       return first.get_id() + second.get_id();\n\
         \x20   }\n\
         \x20   0\n\
         }\n",
    );
    assert_eq!(
        at(&report, 11)
            .matches("Arg::get_id [Some(InTree)]")
            .count(),
        2,
        "both parts are an `Arg`: {}",
        at(&report, 11),
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A return type is spelled in its own file: `OsStr` imported from `std` there
/// is not the tree's `OsStr`, however the calling file spells it.
#[test]
fn a_standard_type_returned_is_not_the_trees_namesake() {
    let dir = scratch();
    std::fs::write(
        dir.join("src/lex.rs"),
        "use std::ffi::OsStr;\n\
         pub struct Raw { items: Vec<&'static OsStr> }\n\
         impl Raw {\n\
         \x20   pub fn remaining(&self) -> impl Iterator<Item = &OsStr> { self.items.iter().copied() }\n\
         }\n",
    )
    .expect("write");
    let report = analysed(
        &dir,
        "pub mod lex;\n\
         pub struct OsStr { n: i32 }\n\
         impl OsStr {\n\
         \x20   pub fn to_os_string(&self) -> i32 { self.n }\n\
         }\n\
         pub fn go(raw: &lex::Raw) {\n\
         \x20   for v in raw.remaining() {\n\
         \x20       let _ = v.to_os_string();\n\
         \x20   }\n\
         }\n",
    );
    assert!(
        !at(&report, 8).contains("OsStr::to_os_string"),
        "`std::ffi::OsStr` is not this crate's `OsStr`: {}",
        at(&report, 8),
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `impl Default for &Flags` implements `Default` for `&Flags`: its method is
/// not a member of `Flags`, which derives `Default` and is what
/// `Flags::default()` runs.
#[test]
fn an_impl_for_a_reference_is_not_an_impl_for_the_type() {
    let dir = scratch();
    let report = analysed(
        &dir,
        "#[derive(Default)]\n\
         pub struct Flags(u32);\n\
         impl Default for &'_ Flags {\n\
         \x20   fn default() -> Self { static D: Flags = Flags(0); &D }\n\
         }\n\
         pub fn make() -> Flags {\n\
         \x20   Flags::default()\n\
         }\n",
    );
    assert!(
        report
            .entities
            .iter()
            .any(|e| e.qualified_name == "src/lib.rs::&Flags::default"),
        "the method is `&Flags`'s",
    );
    assert!(
        at(&report, 7).contains("src/lib.rs::Flags [Some(InTree)]"),
        "the call runs the derive: {}",
        at(&report, 7),
    );
    let _ = std::fs::remove_dir_all(&dir);
}
