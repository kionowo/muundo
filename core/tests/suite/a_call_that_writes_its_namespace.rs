//! A call that writes its own namespace out — `new N.M.Thing(…)`,
//! `N.M.Thing.Make(…)`.
//!
//! C#, Java and Kotlin all let a caller write the whole path instead of
//! importing it. muundo read those leading segments as a RECEIVER it had no
//! evidence for, so the call came back `outside` while naming a namespace this
//! tree declares. Found against Roslyn on Newtonsoft.Json, which writes
//! `new Newtonsoft.Json.JsonTextReader(…)` in its own test suite; against
//! javac on gson it recovered 351 call sites that had been `undetermined`.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use muundo_core::models::CallResolution;

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-namespace-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

#[test]
fn a_written_namespace_is_not_a_receiver() {
    let dir = scratch();
    std::fs::write(
        dir.join("c.cs"),
        "namespace Deep.Space;\n\
         public class Widget { public static int Make() { return 1; } }\n",
    )
    .expect("write");
    std::fs::write(
        dir.join("d.cs"),
        "namespace Other;\npublic class User {\n\
         \x20   public void Go() {\n\
         \x20       var w = new Deep.Space.Widget();\n\
         \x20       var n = Deep.Space.Widget.Make();\n\
         \x20   }\n}\n",
    )
    .expect("write");

    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");

    let here: Vec<(&str, Option<&CallResolution>)> = report
        .call_edges
        .iter()
        .filter(|e| e.file_path == "d.cs")
        .map(|e| (e.callee.as_str(), e.resolution.as_ref()))
        .collect();
    assert!(
        here.contains(&("c.cs::Widget", Some(&CallResolution::InTree))),
        "the construction names the type in the namespace it wrote: {here:?}"
    );
    assert!(
        here.contains(&("c.cs::Widget::Make", Some(&CallResolution::InTree))),
        "the static call names the method under that type: {here:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// And a namespace the file IMPORTS makes its names visible bare.
///
/// `using N;` in C#, `import a.b.*` in Java and Kotlin: the import names a
/// PACKAGE and not a symbol, so nothing bound until a bare name was looked
/// for inside it. Newtonsoft.Json's tests declare their fixtures in one
/// namespace and construct them from another; against Roslyn, this took the
/// calls muundo places from 4 113 to 7 750.
#[test]
fn an_imported_namespace_makes_its_names_visible() {
    let dir = scratch();
    std::fs::write(
        dir.join("fixtures.cs"),
        "namespace Tests.Fixtures;\npublic class Staff { public int Count() { return 1; } }\n",
    )
    .expect("write");
    std::fs::write(
        dir.join("use.cs"),
        "using Tests.Fixtures;\n\nnamespace Tests.Samples;\n\
         public class Sample { public int Go() { return new Staff().Count(); } }\n",
    )
    .expect("write");

    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");

    let built = report
        .call_edges
        .iter()
        .find(|e| e.file_path == "use.cs" && e.callee.ends_with("Staff"))
        .unwrap_or_else(|| panic!("no edge to Staff: {:?}", report.call_edges));
    assert_eq!(
        built.resolution,
        Some(CallResolution::InTree),
        "the namespace is imported and declares it: {}",
        built.callee
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Nothing is invented: a name the written namespace does not hold binds to
/// nothing, however plausible the path looks.
#[test]
fn a_name_the_namespace_does_not_hold_binds_nothing() {
    let dir = scratch();
    std::fs::write(
        dir.join("c.cs"),
        "namespace Deep.Space;\npublic class Widget { public static int Make() { return 1; } }\n",
    )
    .expect("write");
    std::fs::write(
        dir.join("d.cs"),
        "namespace Other;\npublic class User {\n\
         \x20   public int Go() { return Deep.Space.Absent.Make(); }\n}\n",
    )
    .expect("write");

    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");

    let bound = report
        .call_edges
        .iter()
        .find(|e| e.file_path == "d.cs")
        .expect("the call is extracted");
    assert_ne!(
        bound.resolution,
        Some(CallResolution::InTree),
        "`Deep.Space` declares no `Absent`, so this reaches nothing: {}",
        bound.callee
    );
    let _ = std::fs::remove_dir_all(&dir);
}
