//! Ada the way PragmARC and aaa write it — each case a call muundo missed
//! against GNAT's cross-references.
//!
//! `Text + Other` on a `Block` calls the `function "+"` the package declares
//! for `Block`, and `I + 1` on an `Integer` calls nothing. A child procedure
//! `Aaa_Tests.Processes.Run` sees what its parent `Aaa_Tests` declares. A
//! contract, `with Pre => not From.Is_Empty`, calls what it names.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A tree of files, analysed: `(file, line, callee, resolution)` per edge.
fn answers(files: &[(&str, &str)]) -> Vec<(String, u32, String, String)> {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir: PathBuf = std::env::temp_dir().join(format!(
        "muundo-ada-operators-{}-{}",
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

/// The answers on one line of one file.
fn on(found: &[(String, u32, String, String)], file: &str, line: u32) -> Vec<String> {
    let mut named: Vec<String> = found
        .iter()
        .filter(|(f, l, _, _)| f == file && *l == line)
        .map(|(_, _, c, r)| format!("{c} [{r}]"))
        .collect();
    named.sort();
    named
}

const BLOCKS_ADS: &str = "package Blocks is\n   type Block is array (0 .. 3) of Integer;\n   procedure Encrypt (Text : in out Block; Other : Block);\nend Blocks;\n";

const BLOCKS_ADB: &str = "package body Blocks is\n   procedure Encrypt (Text : in out Block; Other : Block) is\n      function \"+\" (Left : Block; Right : Block) return Block is (Left);\n      I : Integer := 0;\n   begin\n      Text := Text + Other;\n      I := I + 1;\n   end Encrypt;\nend Blocks;\n";

/// `Text + Other` on two `Block`s is the `"+"` declared for `Block`; `I + 1`
/// on an `Integer` is the language's and no edge at all.
#[test]
fn an_operator_the_package_declares_for_the_type_is_a_call() {
    let found = answers(&[("blocks.ads", BLOCKS_ADS), ("blocks.adb", BLOCKS_ADB)]);
    assert_eq!(
        on(&found, "blocks.adb", 6),
        vec!["blocks.adb::Blocks::\"+\" [Some(InTree)]".to_string()]
    );
    assert!(
        on(&found, "blocks.adb", 7).is_empty(),
        "{:?}",
        on(&found, "blocks.adb", 7)
    );
}

/// `procedure Aaa_Tests.Processes.Run` calls `Assert`, which its ancestor
/// `Aaa_Tests` declares, with no `with`.
#[test]
fn a_child_procedure_sees_what_its_parent_declares() {
    let found = answers(&[
        ("aaa_tests.ads", "package Aaa_Tests is\n   procedure Assert (Cond : Boolean);\nend Aaa_Tests;\n"),
        ("aaa_tests-processes.ads", "package Aaa_Tests.Processes is\nend Aaa_Tests.Processes;\n"),
        ("aaa_tests-processes-run.adb", "procedure Aaa_Tests.Processes.Run is\nbegin\n   Assert (True);\nend Aaa_Tests.Processes.Run;\n"),
    ]);
    assert_eq!(
        on(&found, "aaa_tests-processes-run.adb", 3),
        vec!["aaa_tests.ads::Aaa_Tests::Assert [Some(InTree)]".to_string()]
    );
}

const STACKS_ADS: &str = "package Stacks is\n   type Handle is tagged limited private;\n   function Is_Empty (Stack : in Handle) return Boolean;\n   procedure Pop (From : in out Handle) with\n      Pre  => not From.Is_Empty;\nprivate\n   type Handle is tagged limited null record;\nend Stacks;\n";

const STACKS_ADB: &str = "package body Stacks is\n   function Is_Empty (Stack : in Handle) return Boolean is (True);\n   procedure Pop (From : in out Handle) is null;\nend Stacks;\n";

/// `with Pre => not From.Is_Empty` on a declaration in the spec is a call the
/// subprogram's contract makes: it reaches `Is_Empty`.
#[test]
fn a_contract_calls_what_it_names() {
    let found = answers(&[("stacks.ads", STACKS_ADS), ("stacks.adb", STACKS_ADB)]);
    assert_eq!(
        on(&found, "stacks.ads", 5),
        vec!["stacks.adb::Stacks::Is_Empty [Some(InTree)]".to_string()]
    );
}

/// `procedure Check` nested in the child procedure `Aaa_Tests.Strings.Run`
/// sees what `Aaa_Tests` declares; `Empty_Vector.Append (…)` under `use
/// Strs;` is the `Append` of the package that declares `Empty_Vector`.
#[test]
fn a_nested_subprogram_and_a_used_constant() {
    let found = answers(&[
        ("aaa_tests.ads", "package Aaa_Tests is\n   procedure Assert (Cond : Boolean);\nend Aaa_Tests;\n"),
        ("aaa_tests-strings.ads", "package Aaa_Tests.Strings is\nend Aaa_Tests.Strings;\n"),
        (
            "strs.ads",
            "package Strs is\n   type Vector is tagged null record;\n   function Append (V : Vector; S : String) return Vector;\n   Empty_Vector : constant Vector;\nprivate\n   Empty_Vector : constant Vector := (null record);\nend Strs;\n",
        ),
        ("strs.adb", "package body Strs is\n   function Append (V : Vector; S : String) return Vector is (V);\nend Strs;\n"),
        (
            "aaa_tests-strings-run.adb",
            "with Strs; use Strs;\nprocedure Aaa_Tests.Strings.Run is\n   procedure Check is\n      A : constant Vector := Empty_Vector.Append (\"A\");\n   begin\n      Assert (True);\n   end Check;\nbegin\n   Check;\nend Aaa_Tests.Strings.Run;\n",
        ),
    ]);
    assert_eq!(
        on(&found, "aaa_tests-strings-run.adb", 6),
        vec!["aaa_tests.ads::Aaa_Tests::Assert [Some(InTree)]".to_string()]
    );
    assert_eq!(
        on(&found, "aaa_tests-strings-run.adb", 4),
        vec!["strs.adb::Strs::Append [Some(InTree)]".to_string()]
    );
}

const VECTORS_ADS: &str = "generic\n   type Index is range <>;\n   type Element is private;\n   type Fixed is array (Index range <>) of Element;\n   with function \"=\" (Left : in Element; Right : in Element) return Boolean is <>;\npackage Conversions is\n   function To_Fixed (Count : in Index) return Fixed with\n      Post => (for all I in To_Fixed'Result'Range => To_Fixed'Result (I) = To_Fixed'Result (I));\n   function Same (List : in Fixed; Other : in Fixed) return Boolean is\n      (for all I in List'Range => List (I) = Other (I));\nend Conversions;\n";

/// `To_Fixed'Result (I) = …` and `List (I) = …` compare two `Element`s —
/// elements of a `Fixed`, `array (Index range <>) of Element` — and call the
/// generic's formal `"="`.
#[test]
fn an_element_of_an_array_is_an_operand_of_its_component_type() {
    let found = answers(&[("conversions.ads", VECTORS_ADS)]);
    assert!(
        on(&found, "conversions.ads", 8)
            .iter()
            .any(|a| a.contains("\"=\" [Some(InTree)]")),
        "{:?}",
        on(&found, "conversions.ads", 8)
    );
    assert!(
        on(&found, "conversions.ads", 10)
            .iter()
            .any(|a| a.contains("\"=\" [Some(InTree)]")),
        "{:?}",
        on(&found, "conversions.ads", 10)
    );
}
