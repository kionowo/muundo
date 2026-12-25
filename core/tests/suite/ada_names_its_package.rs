//! Ada scopes a subprogram by its PACKAGE, and muundo was reading one segment
//! of it.
//!
//! `Util.Log.Loggers.Create (…)` names a package of three segments; the
//! receiver hint every other language shares keeps only the last, `Loggers`,
//! which scopes nothing in an Ada tree. And `Log.Error (…)`, where the source
//! wrote `Log : Util.Log.Loggers.Logger`, reaches that same package through
//! the type it writes.
//!
//! Measured against GNAT's own cross-references on ada-util: 600 calls placed
//! becomes 875, and precision rises from 0.990 to 0.994.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-ada-package-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// A package that declares one subprogram and one type, written in full.
fn a_logger_package(dir: &std::path::Path) {
    std::fs::write(
        dir.join("my-log-loggers.ads"),
        "package My.Log.Loggers is\n\
         \x20  type Logger is tagged private;\n\
         \x20  procedure Error (L : in Logger; Message : in String);\n\
         \x20  function Create (Name : in String) return Logger;\n\
         private\n\
         \x20  type Logger is tagged null record;\n\
         end My.Log.Loggers;\n",
    )
    .expect("write");
    std::fs::write(
        dir.join("my-log-loggers.adb"),
        "package body My.Log.Loggers is\n\
         \x20  procedure Error (L : in Logger; Message : in String) is\n\
         \x20  begin\n\
         \x20     null;\n\
         \x20  end Error;\n\
         \x20  function Create (Name : in String) return Logger is\n\
         \x20  begin\n\
         \x20     return L : Logger;\n\
         \x20  end Create;\n\
         end My.Log.Loggers;\n",
    )
    .expect("write");
}

#[test]
fn a_call_written_with_its_whole_package_reaches_it() {
    let dir = scratch();
    a_logger_package(&dir);
    std::fs::write(
        dir.join("use_it.adb"),
        "with My.Log.Loggers;\n\
         procedure Use_It is\n\
         \x20  L : My.Log.Loggers.Logger := My.Log.Loggers.Create (\"x\");\n\
         begin\n\
         \x20  L.Error (\"boom\");\n\
         end Use_It;\n",
    )
    .expect("write");

    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    let at = |line: u32| -> String {
        report
            .call_edges
            .iter()
            .filter(|e| e.file_path == "use_it.adb" && e.line_number == line)
            .map(|e| e.callee.clone())
            .collect::<Vec<_>>()
            .join(",")
    };
    assert!(
        at(3).contains("My.Log.Loggers::Create"),
        "the whole dotted package names the subprogram: {}",
        at(3),
    );
    assert!(
        at(5).contains("My.Log.Loggers::Error"),
        "and the type the source writes names the package: {}",
        at(5),
    );
    // THE BODY, not the spec: both declare it, and the body is what runs.
    assert!(
        at(5).contains(".adb::"),
        "the body is preferred over the spec: {}",
        at(5),
    );
    let _ = std::fs::remove_dir_all(&dir);
}
