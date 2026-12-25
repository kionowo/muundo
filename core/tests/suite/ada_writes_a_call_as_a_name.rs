//! Ada writes a parameterless call as a bare name, and so writes a variable
//! read. Both readings are kept until one of them cannot be completed.
//!
//! `Len := Get_Length;` calls `Get_Length`. `Len := Total;` reads `Total`.
//! Nothing in the line tells them apart, and GNAT's cross-references say 76 of
//! ada-util's 1 975 call sites are written the first way — muundo saw none of
//! them.
//!
//! The rule has two halves and neither invents anything. The parser drops
//! every name the file declares as an OBJECT, which is what a variable read
//! is; the analyser resolves what is left exactly as a written call, and keeps
//! only a name that reaches a subprogram OF THIS TREE. A name that reaches
//! nothing — a type, a constant from elsewhere — leaves no edge at all, so no
//! `undetermined` noise is added either.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use muundo_core::models::CallResolution;

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-ada-bare-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src")).expect("scratch dir");
    dir
}

#[test]
fn a_bare_name_that_reaches_a_subprogram_is_a_call() {
    let dir = scratch();
    std::fs::write(
        dir.join("src/helper.ads"),
        "package Helper is\n   function Ration return Integer;\nend Helper;\n",
    )
    .expect("write");
    std::fs::write(
        dir.join("src/helper.adb"),
        "package body Helper is\n   function Ration return Integer is\n   begin\n\
         \x20     return 5;\n   end Ration;\nend Helper;\n",
    )
    .expect("write");
    std::fs::write(
        dir.join("src/main.adb"),
        "with Helper; use Helper;\nprocedure Main is\n   N : Integer;\n\
         \x20  Total : Integer := 7;\n   function Local_One return Integer is\n   begin\n\
         \x20     return 1;\n   end Local_One;\nbegin\n   N := Local_One;\n\
         \x20  N := Ration;\n   N := Helper.Ration;\n   N := Total;\nend Main;\n",
    )
    .expect("write");

    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");

    let from_main: Vec<(u32, &str)> = report
        .call_edges
        .iter()
        .filter(|e| e.file_path == "src/main.adb")
        .map(|e| (e.line_number, e.callee.as_str()))
        .collect();
    assert!(
        from_main.contains(&(10, "src/main.adb::Local_One")),
        "a parameterless call to a subprogram of this file: {from_main:?}"
    );
    assert!(
        from_main.contains(&(11, "src/helper.adb::Helper::Ration")),
        "and to one a `use` clause makes visible: {from_main:?}"
    );
    assert!(
        from_main.contains(&(12, "src/helper.adb::Helper::Ration")),
        "and to one written with its package: {from_main:?}"
    );
    assert!(
        !from_main.iter().any(|(line, _)| *line == 13),
        "`N := Total;` reads a variable and calls nothing: {from_main:?}"
    );
    for (_, callee) in &from_main {
        assert!(callee.contains("::"), "no raw name survives: {callee}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// `Obj.Name` is `Name (Obj)`, and reaches a `with`'d package without a `use`.
#[test]
fn prefixed_notation_reaches_a_with_ed_package() {
    let dir = scratch();
    std::fs::write(
        dir.join("src/util-streams-parts.ads"),
        "package Util.Streams.Parts is
   type Part is null record;
            function Is_Eob (S : in Part) return Boolean;
end Util.Streams.Parts;
",
    )
    .expect("write");
    std::fs::write(
        dir.join("src/util-streams-parts.adb"),
        "package body Util.Streams.Parts is
            function Is_Eob (S : in Part) return Boolean is
   begin
               return True;
   end Is_Eob;
end Util.Streams.Parts;
",
    )
    .expect("write");
    // `with`, and deliberately NO `use`: a bare `Is_Eob` would not be visible,
    // and `Stream.Is_Eob` is.
    std::fs::write(
        dir.join("src/main.adb"),
        "with Util.Streams.Parts;
procedure Main is
            Stream : Util.Streams.Parts.Part;
begin
            while not Stream.Is_Eob loop
      null;
   end loop;
end Main;
",
    )
    .expect("write");

    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");

    let reached = report
        .call_edges
        .iter()
        .find(|e| e.file_path == "src/main.adb")
        .unwrap_or_else(|| panic!("no edge from main: {:?}", report.call_edges));
    assert_eq!(
        reached.callee, "src/util-streams-parts.adb::Util.Streams.Parts::Is_Eob",
        "prefixed notation reaches the primitive operation, under its package"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A bare name that reaches nothing leaves NO edge — not an undetermined one.
#[test]
fn a_bare_name_that_reaches_nothing_leaves_no_edge() {
    let dir = scratch();
    std::fs::write(
        dir.join("src/main.adb"),
        "procedure Main is\n   N : Integer;\nbegin\n   N := Integer'Last;\n\
         \x20  N := Somewhere_Else;\nend Main;\n",
    )
    .expect("write");

    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");

    assert!(
        !report
            .call_edges
            .iter()
            .any(|e| e.resolution != Some(CallResolution::InTree) && e.file_path == "src/main.adb"),
        "a name this tree does not declare asserts no call: {:?}",
        report.call_edges
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// What LOOKS like a call and is not: an attribute, a generic's actual, a
/// pragma's argument, and a record component read through its object.
///
/// Every one of these was published as a call edge, and none of them is at a
/// line GNAT's cross-references list — so the measured precision did not move
/// when they were wrong. They were found by reading a sample by hand.
#[test]
fn four_shapes_that_look_like_calls_and_are_not() {
    let dir = scratch();
    std::fs::write(
        dir.join("src/pkg.ads"),
        "package Pkg is\n   type Info_Type is record\n      Test_Name : Integer;\n\
         \x20  end record;\n   type Scope_Type is (A, B);\n\
         \x20  procedure To_Unsigned_32;\n   procedure Basic;\nend Pkg;\n",
    )
    .expect("write");
    std::fs::write(
        dir.join("src/pkg.adb"),
        "package body Pkg is\n   procedure To_Unsigned_32 is null;\n\
         \x20  procedure Basic is null;\nend Pkg;\n",
    )
    .expect("write");
    std::fs::write(
        dir.join("src/main.adb"),
        "with Pkg; use Pkg;\nprocedure Main is\n   Info : Pkg.Info_Type;\n\
         \x20  S : Pkg.Scope_Type := A;\n   N : Integer;\n\
         \x20  pragma Inline_Always (To_Unsigned_32);\n\
         \x20  procedure Other is new Pkg.Basic (Basic);\nbegin\n\
         \x20  N := Scope_Type'Pos (S);\n   N := Info.Test_Name;\nend Main;\n",
    )
    .expect("write");

    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");

    let here: Vec<(u32, &str)> = report
        .call_edges
        .iter()
        .filter(|e| e.file_path == "src/main.adb")
        .map(|e| (e.line_number, e.callee.as_str()))
        .collect();
    assert!(
        here.is_empty(),
        "an attribute, a generic's actual, a pragma's argument and a component \
         read are not calls: {here:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
