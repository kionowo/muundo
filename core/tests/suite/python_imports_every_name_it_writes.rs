//! `import os, sys` imports two modules, and `import pkg.mod as m` imports
//! `pkg.mod`: every name of an import statement is an edge, and an alias's
//! edge names its module, not the text `pkg.mod as m`.

use muundo_core::models::DependencyResolution;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch(name: &str) -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-imports-{name}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("pkg")).expect("dirs");
    dir
}

/// `(target, resolution)` of every import `main.py` writes.
fn imports_of(main: &str, name: &str) -> Vec<(String, Option<DependencyResolution>)> {
    let dir = scratch(name);
    std::fs::write(dir.join("pkg/__init__.py"), "").expect("write");
    std::fs::write(dir.join("pkg/mod.py"), "def f():\n    pass\n").expect("write");
    std::fs::write(dir.join("main.py"), main).expect("write");
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    let _ = std::fs::remove_dir_all(&dir);
    let mut out: Vec<_> = report
        .dependencies
        .iter()
        .filter(|d| d.source == "main.py")
        .map(|d| (d.target.clone(), d.resolution))
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

#[test]
fn every_module_of_one_statement_is_an_edge() {
    let got = imports_of("import os, sys\n", "two");
    let targets: Vec<&str> = got.iter().map(|(t, _)| t.as_str()).collect();
    assert_eq!(targets, vec!["os", "sys"]);
}

#[test]
fn an_aliased_import_names_its_module() {
    let got = imports_of(
        "import pkg.mod as m\n\ndef g():\n    return m.f()\n",
        "alias",
    );
    assert_eq!(
        got,
        vec![("pkg.mod".to_string(), Some(DependencyResolution::InTree))]
    );
}

#[test]
fn aliases_and_plain_names_mix_in_one_statement() {
    let got = imports_of("import json as j, pkg.mod as m, os\n", "mixed");
    let targets: Vec<&str> = got.iter().map(|(t, _)| t.as_str()).collect();
    assert_eq!(targets, vec!["json", "os", "pkg.mod"]);
}
