//! What an Ada file can call without writing anything down.
//!
//! Ada's visibility is not a list of imports. A body sees its spec, a child
//! sees its parents, a generic's formals sit just outside it, and a nested
//! package comes with the unit that holds it — none of which appears in a
//! context clause. Every rule here was found by classifying the calls muundo
//! missed on ada-util and reading what they had in common.
//!
//! Together: 1 806 calls placed becomes 1 995 of 2 098, and the wrong answers
//! fall from 6 to 2.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-ada-visible-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// Write one file, making the directories it needs.
fn put(dir: &Path, name: &str, body: &str) {
    let path = dir.join(name);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("parent dir");
    }
    std::fs::write(path, body).expect("write");
}

/// Every callee muundo named on one line of one file.
fn at(report: &muundo_core::models::AnalysisReport, file: &str, line: u32) -> String {
    report
        .call_edges
        .iter()
        .filter(|e| e.file_path == file && e.line_number == line)
        .map(|e| format!("{} [{:?}]", e.callee, e.resolution))
        .collect::<Vec<_>>()
        .join(",")
}

/// Analyse a tree that only this test wrote.
fn analysed(dir: &Path) -> muundo_core::models::AnalysisReport {
    muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.to_path_buf(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds")
}

/// A generic package, instantiated in a spec, called from that spec's body —
/// where the body also renames a package of its own.
///
/// One `package UBO renames …` in a body used to hide every instantiation its
/// spec declares: the two maps were consulted in turn instead of together, and
/// the first one that existed won.
#[test]
fn a_renaming_in_the_body_does_not_hide_the_specs_instantiations() {
    let dir = scratch();
    put(
        &dir,
        "util-stacks.ads",
        "generic\n   type Element is private;\npackage Util.Stacks is\n\
         \x20  type Stack is tagged limited private;\n\
         \x20  procedure Push (Container : in out Stack);\n\
         private\n   type Stack is tagged limited null record;\nend Util.Stacks;\n",
    );
    put(
        &dir,
        "util-other.ads",
        "package Util.Other is\nend Util.Other;\n",
    );
    put(
        &dir,
        "util-io.ads",
        "with Util.Stacks;\npackage Util.Io is\n\
         \x20  type Writer is tagged limited private;\n\
         \x20  procedure Go (W : in out Writer);\n\
         private\n\
         \x20  package Node_Stack is new Util.Stacks (Element => Integer);\n\
         \x20  type Writer is tagged limited record\n\
         \x20     St : Node_Stack.Stack;\n\
         \x20  end record;\nend Util.Io;\n",
    );
    put(
        &dir,
        "util-io.adb",
        "with Util.Other;\npackage body Util.Io is\n\
         \x20  package UO renames Util.Other;\n\
         \x20  procedure Go (W : in out Writer) is\n\
         \x20  begin\n\
         \x20     Node_Stack.Push (W.St);\n\
         \x20  end Go;\nend Util.Io;\n",
    );

    let report = analysed(&dir);
    assert!(
        at(&report, "util-io.adb", 6).contains("Util.Stacks::Push"),
        "the spec's instantiation, past the body's own renaming: {}",
        at(&report, "util-io.adb", 6),
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `is new P and I with private` derives from BOTH, and a private extension is
/// a derivation like any other.
#[test]
fn a_private_extension_and_every_progenitor_are_parents() {
    let dir = scratch();
    put(
        &dir,
        "util-streams.ads",
        "package Util.Streams is\n   type Output is limited interface;\n\
         \x20  procedure Write (S : in out Output; V : in Integer) is abstract;\n\
         end Util.Streams;\n",
    );
    put(
        &dir,
        "util-io.ads",
        "with Util.Streams;\npackage Util.Io is\n\
         \x20  type Output is limited interface and Util.Streams.Output;\nend Util.Io;\n",
    );
    put(
        &dir,
        "util-csv.ads",
        "with Util.Io;\npackage Util.Csv is\n\
         \x20  type Print is tagged limited private;\n\
         \x20  type Output is new Print and Util.Io.Output with private;\n\
         \x20  procedure Cell (S : in out Output);\n\
         private\n\
         \x20  type Print is tagged limited null record;\n\
         \x20  type Output is new Print and Util.Io.Output with null record;\n\
         end Util.Csv;\n",
    );
    put(
        &dir,
        "util-csv.adb",
        "package body Util.Csv is\n\
         \x20  procedure Cell (S : in out Output) is\n\
         \x20  begin\n\
         \x20     S.Write (1);\n\
         \x20  end Cell;\nend Util.Csv;\n",
    );

    let report = analysed(&dir);
    assert!(
        at(&report, "util-csv.adb", 4).contains("Util.Streams::Write"),
        "two derivations and an interface away: {}",
        at(&report, "util-csv.adb", 4),
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A child unit sees what its parent declares, and writes no context clause.
#[test]
fn a_child_unit_sees_what_its_parent_declares() {
    let dir = scratch();
    put(
        &dir,
        "util-beans.ads",
        "package Util.Beans is\n\
         \x20  function To_Object (V : in Integer) return Integer;\nend Util.Beans;\n",
    );
    put(
        &dir,
        "util-beans-sets.ads",
        "package Util.Beans.Sets is\n   function Go return Integer;\nend Util.Beans.Sets;\n",
    );
    put(
        &dir,
        "util-beans-sets.adb",
        "package body Util.Beans.Sets is\n\
         \x20  function Go return Integer is\n\
         \x20  begin\n\
         \x20     return To_Object (1);\n\
         \x20  end Go;\nend Util.Beans.Sets;\n",
    );

    let report = analysed(&dir);
    assert!(
        at(&report, "util-beans-sets.adb", 4).contains("Util.Beans::To_Object"),
        "the parent's declaration: {}",
        at(&report, "util-beans-sets.adb", 4),
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A child unit also inherits its parents' context clauses.
#[test]
fn a_child_inherits_the_with_clauses_of_its_parents() {
    let dir = scratch();
    put(
        &dir,
        "util-strings.ads",
        "package Util.Strings is\n\
         \x20  function Index (S : in String; C : in Character) return Natural;\n\
         end Util.Strings;\n",
    );
    put(
        &dir,
        "util-files.ads",
        "with Util.Strings;\npackage Util.Files is\nend Util.Files;\n",
    );
    put(
        &dir,
        "util-files-filters.ads",
        "package Util.Files.Filters is\n\
         \x20  function Go (P : in String) return Natural;\nend Util.Files.Filters;\n",
    );
    put(
        &dir,
        "util-files-filters.adb",
        "package body Util.Files.Filters is\n\
         \x20  function Go (P : in String) return Natural is\n\
         \x20  begin\n\
         \x20     return Util.Strings.Index (P, '/');\n\
         \x20  end Go;\nend Util.Files.Filters;\n",
    );

    let report = analysed(&dir);
    assert!(
        at(&report, "util-files-filters.adb", 4).contains("Util.Strings::Index"),
        "withed by the parent, used by the child: {}",
        at(&report, "util-files-filters.adb", 4),
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// An instantiation declared in one spec, called from a file that declares
/// none of its own.
#[test]
fn an_instantiation_is_found_from_a_file_that_declares_none() {
    let dir = scratch();
    put(
        &dir,
        "util-discrete.ads",
        "generic\n   type Value is private;\npackage Util.Discrete is\n\
         \x20  function Get (V : in Value) return Value;\nend Util.Discrete;\n",
    );
    put(
        &dir,
        "util-basic.ads",
        "with Util.Discrete;\npackage Util.Basic is\n\
         \x20  package Bool_Prop is new Util.Discrete (Value => Boolean);\nend Util.Basic;\n",
    );
    put(
        &dir,
        "run.adb",
        "with Util.Basic;\nuse Util.Basic;\nprocedure Run is\n   B : Boolean;\nbegin\n\
         \x20  B := Bool_Prop.Get (True);\nend Run;\n",
    );

    let report = analysed(&dir);
    assert!(
        at(&report, "run.adb", 6).contains("Util.Discrete::Get"),
        "one alias in the tree carries that name: {}",
        at(&report, "run.adb", 6),
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A generic package's formals are declared beside it, and a formal package
/// names itself.
#[test]
fn a_generic_packages_formals_are_declared_beside_it() {
    let dir = scratch();
    put(
        &dir,
        "util-cmd.ads",
        "package Util.Cmd is\n\
         \x20  generic\n\
         \x20     with procedure Put (Text : in String);\n\
         \x20  package IO is\n\
         \x20     procedure Nothing;\n\
         \x20  end IO;\nend Util.Cmd;\n",
    );
    put(
        &dir,
        "util-cmd-text.ads",
        "generic\n   with package IO is new Util.Cmd.IO (<>);\n\
         package Util.Cmd.Text is\n   procedure Go;\nend Util.Cmd.Text;\n",
    );
    put(
        &dir,
        "util-cmd-text.adb",
        "package body Util.Cmd.Text is\n\
         \x20  procedure Go is\n\
         \x20  begin\n\
         \x20     IO.Put (\"x\");\n\
         \x20  end Go;\nend Util.Cmd.Text;\n",
    );

    let report = analysed(&dir);
    assert!(
        at(&report, "util-cmd-text.adb", 4).contains("::Put"),
        "the formal subprogram of the generic the formal package names: {}",
        at(&report, "util-cmd-text.adb", 4),
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A body sees its spec's file-scope declarations — a generic's own formals.
#[test]
fn a_body_sees_the_formals_written_before_its_spec() {
    let dir = scratch();
    put(
        &dir,
        "util-texts.ads",
        "generic\n   with procedure Put (Text : in String);\n\
         package Util.Texts is\n   procedure Go;\nend Util.Texts;\n",
    );
    put(
        &dir,
        "util-texts.adb",
        "package body Util.Texts is\n\
         \x20  procedure Go is\n\
         \x20  begin\n\
         \x20     Put (\"x\");\n\
         \x20  end Go;\nend Util.Texts;\n",
    );

    let report = analysed(&dir);
    let said = at(&report, "util-texts.adb", 4);
    assert!(
        said.contains("::Put") && said.contains("InTree"),
        "the formal declared before the package: {said}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// One spec, two bodies: a portable unit resolves to the spec both share.
#[test]
fn a_unit_with_two_bodies_resolves_to_its_spec() {
    let dir = scratch();
    put(
        &dir,
        "util-sys.ads",
        "package Util.Sys is\n   procedure Put_Raw (Text : in String);\nend Util.Sys;\n",
    );
    let body = "package body Util.Sys is\n\
                \x20  procedure Put_Raw (Text : in String) is\n\
                \x20  begin\n\
                \x20     null;\n\
                \x20  end Put_Raw;\nend Util.Sys;\n";
    put(&dir, "unix/util-sys.adb", body);
    put(&dir, "windows/util-sys.adb", body);
    put(
        &dir,
        "run.adb",
        "with Util.Sys;\nprocedure Run is\nbegin\n\
         \x20  Util.Sys.Put_Raw (\"x\");\nend Run;\n",
    );

    let report = analysed(&dir);
    assert_eq!(
        at(&report, "run.adb", 4),
        "util-sys.ads::Util.Sys::Put_Raw [Some(InTree)]",
        "the declaration both bodies implement",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A nested package is never named in a context clause: the unit holding it is.
#[test]
fn a_nested_package_needs_only_the_with_of_its_unit() {
    let dir = scratch();
    put(
        &dir,
        "util-roll.ads",
        "package Util.Roll is\n\
         \x20  generic\n\
         \x20     type Element is private;\n\
         \x20  package Prot is\n\
         \x20     protected type Handle is\n\
         \x20        procedure Openlog (Path : in String);\n\
         \x20     end Handle;\n\
         \x20  end Prot;\nend Util.Roll;\n",
    );
    put(
        &dir,
        "util-app.ads",
        "with Util.Roll;\npackage Util.App is\n\
         \x20  type Appender is tagged limited private;\n\
         \x20  procedure Go (S : in out Appender);\n\
         private\n\
         \x20  package Files is new Util.Roll.Prot (Element => Integer);\n\
         \x20  type Appender is tagged limited record\n\
         \x20     File : Files.Handle;\n\
         \x20  end record;\nend Util.App;\n",
    );
    put(
        &dir,
        "util-app.adb",
        "package body Util.App is\n\
         \x20  procedure Go (S : in out Appender) is\n\
         \x20  begin\n\
         \x20     S.File.Openlog (\"x\");\n\
         \x20  end Go;\nend Util.App;\n",
    );

    let report = analysed(&dir);
    assert!(
        at(&report, "util-app.adb", 4).contains("Prot::Openlog"),
        "the protected operation inside the withed unit: {}",
        at(&report, "util-app.adb", 4),
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A subtype is its base type for every operation.
///
/// `subtype Ref is IR.Ref;` inside a generic is how Ada re-exports a type from
/// the instantiation it wraps, and a call on a `Ref` reaches a primitive
/// declared two packages away.
#[test]
fn a_subtype_reaches_what_its_base_type_declares() {
    let dir = scratch();
    put(
        &dir,
        "util-inner.ads",
        "package Util.Inner is\n\
         \x20  type Handle is tagged private;\n\
         \x20  function Is_Null (H : in Handle) return Boolean;\n\
         private\n   type Handle is tagged null record;\nend Util.Inner;\n",
    );
    put(
        &dir,
        "util-refs.ads",
        "with Util.Inner;\npackage Util.Refs is\n\
         \x20  subtype Ref is Util.Inner.Handle;\nend Util.Refs;\n",
    );
    put(
        &dir,
        "run.adb",
        "with Util.Refs;\nprocedure Run is\n   R : Util.Refs.Ref;\n   B : Boolean;\n\
         begin\n   B := R.Is_Null;\nend Run;\n",
    );

    let report = analysed(&dir);
    assert!(
        at(&report, "run.adb", 6).contains("Util.Inner::Is_Null"),
        "through the subtype to its base: {}",
        at(&report, "run.adb", 6),
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A record may INHERIT the component a call reaches through.
#[test]
fn a_component_can_come_from_the_type_a_record_derives_from() {
    let dir = scratch();
    put(
        &dir,
        "util-aes.ads",
        "package Util.Aes is\n\
         \x20  type Encoder is tagged limited private;\n\
         \x20  procedure Set_Key (E : in out Encoder; Key : in String);\n\
         private\n   type Encoder is tagged limited null record;\nend Util.Aes;\n",
    );
    put(
        &dir,
        "util-base.ads",
        "with Util.Aes;\npackage Util.Base is\n\
         \x20  type Encoder_Stream is tagged limited record\n\
         \x20     Transform : Util.Aes.Encoder;\n\
         \x20  end record;\nend Util.Base;\n",
    );
    put(
        &dir,
        "util-aes_stream.ads",
        "with Util.Base;\nwith Util.Aes;\npackage Util.Aes_Stream is\n\
         \x20  type Encoding_Stream is new Util.Base.Encoder_Stream with null record;\n\
         \x20  procedure Go (Stream : in out Encoding_Stream);\nend Util.Aes_Stream;\n",
    );
    put(
        &dir,
        "util-aes_stream.adb",
        "package body Util.Aes_Stream is\n\
         \x20  procedure Go (Stream : in out Encoding_Stream) is\n\
         \x20  begin\n\
         \x20     Stream.Transform.Set_Key (\"k\");\n\
         \x20  end Go;\nend Util.Aes_Stream;\n",
    );

    let report = analysed(&dir);
    assert!(
        at(&report, "util-aes_stream.adb", 4).contains("Util.Aes::Set_Key"),
        "the component belongs to the type it derives from: {}",
        at(&report, "util-aes_stream.adb", 4),
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A package path may be written RELATIVE to an ancestor unit — and the whole
/// completed path has to exist, or the completion would go round visibility.
#[test]
fn a_package_path_may_start_one_segment_in() {
    let dir = scratch();
    put(
        &dir,
        "util-strings-formats.ads",
        "package Util.Strings.Formats is\n\
         \x20  procedure Format (Into : in out String; Message : in String);\n\
         end Util.Strings.Formats;\n",
    );
    put(
        &dir,
        "util-log-formatters.ads",
        "package Util.Log.Formatters is\n\
         \x20  procedure Go (Into : in out String);\nend Util.Log.Formatters;\n",
    );
    put(
        &dir,
        "util-log-formatters.adb",
        "with Util.Strings.Formats;\npackage body Util.Log.Formatters is\n\
         \x20  procedure Go (Into : in out String) is\n\
         \x20  begin\n\
         \x20     Strings.Formats.Format (Into, \"x\");\n\
         \x20  end Go;\nend Util.Log.Formatters;\n",
    );

    let report = analysed(&dir);
    assert!(
        at(&report, "util-log-formatters.adb", 5).contains("Util.Strings.Formats::Format"),
        "`Util` is an ancestor, so the path starts at `Strings`: {}",
        at(&report, "util-log-formatters.adb", 5),
    );
    let _ = std::fs::remove_dir_all(&dir);
}
