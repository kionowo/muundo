//! Four ways Ada declares something callable that muundo did not read.
//!
//! A call whose declaration was never extracted cannot be placed by any rule:
//! every one of them is looking for something that does not exist. These four
//! were found by filing ada-util's misses under `undeclared`, and by reading
//! what the oracle said the `no_edge` ones reach.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-ada-declares-{}-{}",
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

/// A protected `entry` is a declaration, and the protected type holding it is
/// a type — so a component of that type leads to its entries.
#[test]
fn a_protected_entry_is_a_declaration_on_a_type() {
    let dir = scratch();
    put(
        &dir,
        "util-fifos.ads",
        "package Util.Fifos is\n\
         \x20  protected type Protected_Fifo is\n\
         \x20     entry Enqueue (Item : in Integer);\n\
         \x20  end Protected_Fifo;\n\
         \x20  type Fifo is tagged limited record\n\
         \x20     Buffer : Protected_Fifo;\n\
         \x20  end record;\n\
         \x20  procedure Add (Into : in out Fifo; Item : in Integer);\n\
         end Util.Fifos;\n",
    );
    put(
        &dir,
        "util-fifos.adb",
        "package body Util.Fifos is\n\
         \x20  procedure Add (Into : in out Fifo; Item : in Integer) is\n\
         \x20  begin\n\
         \x20     Into.Buffer.Enqueue (Item);\n\
         \x20  end Add;\nend Util.Fifos;\n",
    );

    let report = analysed(&dir);
    assert!(
        at(&report, "util-fifos.adb", 4).contains("Util.Fifos::Enqueue"),
        "the entry of the protected type the component is: {}",
        at(&report, "util-fifos.adb", 4),
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// An expression function is a declaration — Ada 2012's one-line form.
#[test]
fn an_expression_function_is_a_declaration() {
    let dir = scratch();
    put(
        &dir,
        "util-walk.ads",
        "package Util.Walk is\n   function Go (V : in Integer) return Boolean;\nend Util.Walk;\n",
    );
    put(
        &dir,
        "util-walk.adb",
        "package body Util.Walk is\n\
         \x20  function Is_Excluded (V : in Integer) return Boolean\n\
         \x20    is (V > 0);\n\
         \x20  function Go (V : in Integer) return Boolean is\n\
         \x20  begin\n\
         \x20     return Is_Excluded (V);\n\
         \x20  end Go;\nend Util.Walk;\n",
    );

    let report = analysed(&dir);
    assert!(
        at(&report, "util-walk.adb", 6).contains("::Is_Excluded"),
        "the one-line function two lines above: {}",
        at(&report, "util-walk.adb", 6),
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A library-level instantiation writes its whole path, and the prefix of that
/// path is the package a caller reaches it through.
#[test]
fn a_library_level_instantiation_writes_its_whole_path() {
    let dir = scratch();
    put(
        &dir,
        "util-kdf.ads",
        "generic\n   Length : Natural;\npackage Util.Kdf is\n\
         \x20  procedure Derive (Password : in String);\nend Util.Kdf;\n",
    );
    put(
        &dir,
        "util-kdf-pbkdf2.ads",
        "with Util.Kdf;\nprocedure Util.Kdf.Pbkdf2 is\n  new Util.Kdf.Derive;\n",
    );
    put(
        &dir,
        "run.adb",
        "with Util.Kdf.Pbkdf2;\nprocedure Run is\nbegin\n\
         \x20  Pbkdf2 (\"secret\");\nend Run;\n",
    );

    let report = analysed(&dir);
    assert!(
        at(&report, "run.adb", 4).contains("::Pbkdf2"),
        "the unit is named by its last segment: {}",
        at(&report, "run.adb", 4),
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A `use` clause may sit in any declarative part, not only at the top.
#[test]
fn a_use_clause_inside_a_subprogram_still_makes_a_name_visible() {
    let dir = scratch();
    put(
        &dir,
        "util-strings.ads",
        "package Util.Strings is\n\
         \x20  function Index (Source : in String; Ch : in Character) return Natural;\n\
         end Util.Strings;\n",
    );
    put(
        &dir,
        "util-http.ads",
        "package Util.Http is\n   function Go (S : in String) return Natural;\nend Util.Http;\n",
    );
    put(
        &dir,
        "util-http.adb",
        "with Util.Strings;\npackage body Util.Http is\n\
         \x20  function Go (S : in String) return Natural is\n\
         \x20     use Util.Strings;\n\
         \x20  begin\n\
         \x20     return Index (S, '=');\n\
         \x20  end Go;\nend Util.Http;\n",
    );

    let report = analysed(&dir);
    assert!(
        at(&report, "util-http.adb", 6).contains("Util.Strings::Index"),
        "the `use` written inside the function: {}",
        at(&report, "util-http.adb", 6),
    );
    let _ = std::fs::remove_dir_all(&dir);
}
