//! Ada writes short names for long packages, and reaches through records.
//!
//! `package Bool_Prop renames Util.Properties.Basic.Boolean_Property;` and
//! `package Mgr is new Util.Files.Rolling.Protected_Manager (…);` both give a
//! local name to a package that exists nowhere in the tree under that
//! spelling. `Self.File.Openlog (…)` reaches a primitive of whatever the
//! COMPONENT `File` is, which is not what a local variable of the same name
//! three lines above would say.
//!
//! `Initialize (Factory, …)` IS `Factory.Initialize (…)`: Ada finds a
//! primitive operation through the type of its FIRST PARAMETER, and the
//! prefixed spelling is sugar for the other. `with Util.Streams.Files;` makes
//! `Util.Streams` visible too, because Ada withs a child unit's parents with
//! it. And `procedure Free is new Ada.Unchecked_Deallocation (…);` declares
//! `Free`, which no body anywhere does.
//!
//! Measured against GNAT's own cross-references on ada-util: 875 calls placed
//! becomes 1 790, precision 0.990 -> 0.995.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-ada-renames-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// Every callee muundo named on one line of one file.
fn at(report: &muundo_core::models::AnalysisReport, file: &str, line: u32) -> String {
    report
        .call_edges
        .iter()
        .filter(|e| e.file_path == file && e.line_number == line)
        .map(|e| e.callee.clone())
        .collect::<Vec<_>>()
        .join(",")
}

#[test]
fn a_renamed_package_and_a_record_component_both_lead_somewhere() {
    let dir = scratch();
    std::fs::write(
        dir.join("my-files.ads"),
        "package My.Files is\n\
         \x20  type Handle is tagged private;\n\
         \x20  procedure Openlog (H : in out Handle);\n\
         private\n\
         \x20  type Handle is tagged null record;\n\
         end My.Files;\n",
    )
    .expect("write");
    std::fs::write(
        dir.join("my-app.ads"),
        "with My.Files;\n\
         package My.App is\n\
         \x20  type Appender is tagged record\n\
         \x20     File : My.Files.Handle;\n\
         \x20  end record;\n\
         \x20  procedure Append (Self : in out Appender);\n\
         end My.App;\n",
    )
    .expect("write");
    std::fs::write(
        dir.join("my-app.adb"),
        "with My.Files;\n\
         package body My.App is\n\
         \x20  package Shortcut renames My.Files;\n\
         \x20  procedure Append (Self : in out Appender) is\n\
         \x20     File : Integer := 0;\n\
         \x20  begin\n\
         \x20     Self.File.Openlog;\n\
         \x20     Shortcut.Openlog (Self.File);\n\
         \x20  end Append;\n\
         end My.App;\n",
    )
    .expect("write");

    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    assert!(
        at(&report, "my-app.adb", 7).contains("My.Files::Openlog"),
        "the COMPONENT's type, not the local `File` above it: {}",
        at(&report, "my-app.adb", 7),
    );
    assert!(
        at(&report, "my-app.adb", 8).contains("My.Files::Openlog"),
        "the renamed package: {}",
        at(&report, "my-app.adb", 8),
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_bare_call_finds_its_package_through_the_first_argument() {
    let dir = scratch();
    std::fs::write(
        dir.join("my-loaders.ads"),
        "package My.Loaders is\n\
         \x20  type Loader is tagged private;\n\
         \x20  procedure Initialize (L : in out Loader; Path : in String);\n\
         private\n\
         \x20  type Loader is tagged null record;\n\
         end My.Loaders;\n",
    )
    .expect("write");
    // A CHILD UNIT, so the `with` below never names `My.Loaders` itself.
    std::fs::write(
        dir.join("my-loaders-files.ads"),
        "package My.Loaders.Files is\n\
         \x20  procedure Nothing;\n\
         end My.Loaders.Files;\n",
    )
    .expect("write");
    std::fs::write(
        dir.join("run.adb"),
        "with My.Loaders.Files; use My.Loaders;\n\
         procedure Run is\n\
         \x20  Factory : My.Loaders.Loader;\n\
         begin\n\
         \x20  Initialize (Factory, \"samples/\");\n\
         end Run;\n",
    )
    .expect("write");

    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    assert!(
        at(&report, "run.adb", 5).contains("My.Loaders::Initialize"),
        "the first argument's type names the package: {}",
        at(&report, "run.adb", 5),
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `procedure Free is new Ada.Unchecked_Deallocation (…);` declares `Free`.
#[test]
fn an_instantiated_subprogram_is_a_declaration() {
    let dir = scratch();
    std::fs::write(
        dir.join("run.adb"),
        "with Ada.Unchecked_Deallocation;\n\
         procedure Run is\n\
         \x20  type Thing is null record;\n\
         \x20  type Thing_Access is access Thing;\n\
         \x20  procedure Free is\n\
         \x20     new Ada.Unchecked_Deallocation (Thing, Thing_Access);\n\
         \x20  P : Thing_Access;\n\
         begin\n\
         \x20  Free (P);\n\
         end Run;\n",
    )
    .expect("write");

    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    let declared: Vec<&str> = report
        .entities
        .iter()
        .filter(|x| x.name == "Free")
        .map(|x| x.qualified_name.as_str())
        .collect();
    assert!(
        !declared.is_empty(),
        "the instantiation declares it: {:?}",
        report.entities.iter().map(|x| &x.name).collect::<Vec<_>>(),
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A DERIVED TYPE inherits its parent's primitives, and a spec may declare a
/// subprogram by RENAMING another or as a GENERIC FORMAL.
#[test]
fn a_derived_type_reaches_what_its_parent_declares() {
    let dir = scratch();
    std::fs::write(
        dir.join("my-base.ads"),
        "package My.Base is\n\
         \x20  type Stream is tagged private;\n\
         \x20  procedure Write (S : in out Stream; Text : in String);\n\
         private\n\
         \x20  type Stream is tagged null record;\n\
         end My.Base;\n",
    )
    .expect("write");
    std::fs::write(
        dir.join("my-csv.ads"),
        "with My.Base;\n\
         package My.Csv is\n\
         \x20  type Out_Stream is new My.Base.Stream with null record;\n\
         \x20  procedure Cell (S : in out Out_Stream);\n\
         end My.Csv;\n",
    )
    .expect("write");
    std::fs::write(
        dir.join("my-csv.adb"),
        "package body My.Csv is\n\
         \x20  procedure Cell (S : in out Out_Stream) is\n\
         \x20  begin\n\
         \x20     S.Write (\"x\");\n\
         \x20  end Cell;\n\
         end My.Csv;\n",
    )
    .expect("write");

    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    assert!(
        at(&report, "my-csv.adb", 4).contains("My.Base::Write"),
        "the parent's primitive: {}",
        at(&report, "my-csv.adb", 4),
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Ada lets two subprograms differ by their RESULT TYPE alone, and the
/// declaration that receives the result is the only thing telling them apart.
///
/// Found by translating the Ada to Java and watching muundo resolve it there:
/// the Java version carried a static import and the Ada version carried
/// `L : constant Logger`, which is the same evidence written differently and
/// which muundo was reading in one language and not the other.
#[test]
fn a_declared_result_type_picks_the_overload() {
    let dir = scratch();
    std::fs::write(
        dir.join("my-log.ads"),
        "package My.Log is\n\
         \x20  type Logger is tagged private;\n\
         \x20  function Create (Name : in String) return Logger;\n\
         private\n\
         \x20  type Logger is tagged null record;\n\
         end My.Log;\n",
    )
    .expect("write");
    std::fs::write(
        dir.join("my-files.ads"),
        "package My.Files is\n\
         \x20  type Handle is tagged private;\n\
         \x20  function Create (Name : in String) return Handle;\n\
         private\n\
         \x20  type Handle is tagged null record;\n\
         end My.Files;\n",
    )
    .expect("write");
    std::fs::write(
        dir.join("run.adb"),
        "with My.Log; use My.Log;\n\
         with My.Files; use My.Files;\n\
         procedure Run is\n\
         \x20  L : constant Logger := Create (\"log\");\n\
         begin\n\
         \x20  null;\n\
         end Run;\n",
    )
    .expect("write");

    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    assert!(
        at(&report, "run.adb", 4).contains("My.Log::Create"),
        "the one returning a Logger, not the one returning a Handle: {}",
        at(&report, "run.adb", 4),
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Ada calls a parameterless function by writing its name, and the prefix is
/// the only thing that says which one. `C.Describe` is a call; `H.Part.Deep`
/// is a call through a record component — and neither carries a parenthesis to
/// mark it.
///
/// `Run` withs `Child` and never `Parent`, which is correct Ada: a derived type
/// carries its parent's primitives, so only the type the file names has to be
/// visible.
#[test]
fn a_call_without_parentheses_keeps_its_prefix() {
    let dir = scratch();
    std::fs::write(
        dir.join("parent.ads"),
        "package Parent is\n\
         \x20  type T is tagged private;\n\
         \x20  function Describe (X : in T) return Integer;\n\
         private\n\
         \x20  type T is tagged null record;\n\
         end Parent;\n",
    )
    .expect("write");
    std::fs::write(
        dir.join("child.ads"),
        "with Parent;\n\
         package Child is\n\
         \x20  type T is new Parent.T with null record;\n\
         \x20  function Other (X : in T) return Integer;\n\
         end Child;\n",
    )
    .expect("write");
    std::fs::write(
        dir.join("run.adb"),
        "with Child;\n\
         procedure Run is\n\
         \x20  C : Child.T;\n\
         \x20  N : Integer;\n\
         begin\n\
         \x20  N := C.Describe;\n\
         end Run;\n",
    )
    .expect("write");

    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    assert!(
        at(&report, "run.adb", 6).contains("Parent::Describe"),
        "the parent's primitive, with only the child withed: {}",
        at(&report, "run.adb", 6),
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Three segments: the record component in the middle carries the type.
#[test]
fn a_component_of_a_record_answers_a_three_segment_call() {
    let dir = scratch();
    std::fs::write(
        dir.join("inner.ads"),
        "package Inner is\n\
         \x20  type T is tagged private;\n\
         \x20  function Deep (X : in T) return Integer;\n\
         private\n\
         \x20  type T is tagged null record;\n\
         end Inner;\n",
    )
    .expect("write");
    std::fs::write(
        dir.join("holder.ads"),
        "with Inner;\n\
         package Holder is\n\
         \x20  type T is tagged record\n\
         \x20     Part : Inner.T;\n\
         \x20  end record;\n\
         \x20  function Go (H : in T) return Integer;\n\
         end Holder;\n",
    )
    .expect("write");
    std::fs::write(
        dir.join("holder.adb"),
        "package body Holder is\n\
         \x20  function Go (H : in T) return Integer is\n\
         \x20  begin\n\
         \x20     return H.Part.Deep;\n\
         \x20  end Go;\n\
         end Holder;\n",
    )
    .expect("write");

    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    assert!(
        at(&report, "holder.adb", 4).contains("Inner::Deep"),
        "through the component's type: {}",
        at(&report, "holder.adb", 4),
    );
    let _ = std::fs::remove_dir_all(&dir);
}
