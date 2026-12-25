//! A call on an ELEMENT of a collection reaches a member of the type the
//! collection's type names: `for _, c := range cmd.Commands()` then
//! `c.IsAvailableCommand()`, `cmds[0].Name()`, `first := cmds[0]`. The
//! collection's type is read as its element wherever a type is read
//! (`[]*Command` is `Command`), a struct's fields are indexed by their
//! struct, and a Go composite literal under `&` is the construction it is.
//!
//! A subscript on a named slice type reaches the element its declaration
//! spells: `s[i].Name()` on `type byName []*Command` is `Command.Name`.
//!
//! What stays undetermined: a loop variable rewritten inside its loop (`for
//! p := c; p != nil; p = p.Parent()`).

use muundo_core::models::CallResolution;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-element-{}-{}",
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
fn a_go_range_variable_an_index_and_a_composite_literal_reach_the_element_type() {
    let dir = scratch();
    std::fs::write(
        dir.join("a.go"),
        "package cobra\n\
         \n\
         type Command struct {\n\
         \tcommands    []*Command\n\
         \thelpCommand *Command\n\
         }\n\
         \n\
         func (c *Command) Commands() []*Command { return c.commands }\n\
         func (c *Command) IsAvailableCommand() bool { return true }\n\
         func (c *Command) Name() string { return \"\" }\n\
         func (c *Command) AddCommand(cmds ...*Command) {}\n\
         \n\
         type byName []*Command\n\
         \n\
         func (s byName) Less(i, j int) bool { return s[i].Name() < s[j].Name() }\n\
         \n\
         func (c *Command) walk() {\n\
         \tfor _, sub := range c.Commands() {\n\
         \t\tsub.IsAvailableCommand()\n\
         \t}\n\
         \tfor _, command := range c.commands {\n\
         \t\tcommand.Name()\n\
         \t}\n\
         \tcompletionCmd := &Command{}\n\
         \tcompletionCmd.AddCommand(c)\n\
         \tcmds := c.Commands()\n\
         \tcmds[0].Name()\n\
         \tfirst := cmds[0]\n\
         \tfirst.Name()\n\
         \ty := c.helpCommand\n\
         \ty.Name()\n\
         }\n",
    )
    .unwrap();
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    let in_tree = |line: u32, leaf: &str| {
        let found = at(&report, "a.go", line);
        assert!(
            found
                .iter()
                .any(|(c, r)| c.ends_with(leaf) && *r == Some(CallResolution::InTree)),
            "line {line}: expected an in-tree edge to {leaf}, got {found:?}"
        );
    };
    in_tree(19, "::Command::IsAvailableCommand"); // range over a call's result
    in_tree(22, "::Command::Name"); // range over a field
    in_tree(25, "::Command::AddCommand"); // `&Command{}`
    in_tree(27, "::Command::Name"); // `cmds[0].Name()`
    in_tree(29, "::Command::Name"); // `first := cmds[0]`
    in_tree(31, "::Command::Name"); // a local holding `c.helpCommand`

    // `s[i]` on a named slice type: the element its declaration spells.
    in_tree(15, "::Command::Name");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_cpp_subscript_on_a_pointer_is_not_an_operator_call() {
    let dir = scratch();
    std::fs::write(
        dir.join("s.cc"),
        "struct Slice {\n\
         \x20 const char* data() const { return d_; }\n\
         \x20 char operator[](int n) const { return d_[n]; }\n\
         \x20 const char* d_;\n\
         };\n\
         int count(const Slice* keys, int n) {\n\
         \x20 int total = 0;\n\
         \x20 for (int i = 0; i < n; i++) {\n\
         \x20   total += keys[i].data()[0];\n\
         \x20 }\n\
         \x20 Slice one{nullptr};\n\
         \x20 return total + one[0];\n\
         }\n",
    )
    .unwrap();
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    let line9 = at(&report, "s.cc", 9);
    assert!(
        line9
            .iter()
            .any(|(c, r)| c.ends_with("::Slice::data") && *r == Some(CallResolution::InTree)),
        "keys[i].data() reaches Slice::data: {line9:?}"
    );
    assert!(
        !line9.iter().any(|(c, _)| c.ends_with("operator[]")),
        "keys[i] on a pointer is the language's subscript: {line9:?}"
    );
    let line12 = at(&report, "s.cc", 12);
    assert!(
        line12
            .iter()
            .any(|(c, r)| c.ends_with("::Slice::operator[]") && *r == Some(CallResolution::InTree)),
        "one[0] on a Slice reaches its operator[]: {line12:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_cpp_object_declared_without_arguments_is_built_by_its_one_constructor() {
    let dir = scratch();
    std::fs::write(
        dir.join("s.h"),
        "namespace db {\n\
         class Status {\n\
         \x20public:\n\
         \x20 Status() noexcept : state_(nullptr) {}\n\
         \x20 bool ok() const { return state_ == nullptr; }\n\
         \x20private:\n\
         \x20 const char* state_;\n\
         };\n\
         class Handle {\n\
         \x20public:\n\
         \x20 Handle();\n\
         \x20 int offset() const { return 0; }\n\
         };\n\
         inline Handle::Handle() {}\n\
         inline bool build(Status* out) {\n\
         \x20 Status s;\n\
         \x20 Handle handle;\n\
         \x20 Status* pointer;\n\
         \x20 return s.ok() && handle.offset() == 0 && pointer == out;\n\
         }\n\
         }\n",
    )
    .unwrap();
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    let callees = |line: u32| -> Vec<String> {
        at(&report, "s.h", line)
            .into_iter()
            .filter(|(_, r)| *r == Some(CallResolution::InTree))
            .map(|(c, _)| c)
            .collect()
    };
    assert_eq!(
        callees(16),
        vec!["s.h::db::Status::Status".to_string()],
        "`Status s;` runs the constructor"
    );
    // The constructor DEFINED below the class is the one named, not the class.
    assert_eq!(callees(17), vec!["s.h::db::Handle::Handle".to_string()]);
    // A pointer declares no object.
    assert!(callees(18).is_empty(), "{:?}", at(&report, "s.h", 18));
    let _ = std::fs::remove_dir_all(&dir);
}
