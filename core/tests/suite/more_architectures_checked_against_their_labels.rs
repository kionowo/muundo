//! Four more reference projects whose every edge between two elements was
//! labelled by hand (`EXPECTED.md` beside each) before the check ran on them:
//! `notes`, TypeScript declared in C4-PlantUML; `library`, Java declared in
//! Mermaid C4 inside Markdown, whose compiled classes `jdeps` read and found
//! the same twelve class dependencies; `orders`, C# declared in YAML, built
//! with `dotnet build`, whose calls Roslyn bound as the labels say; `depot`,
//! Go declared in JSON, built with `go build`, whose imports `go list` and
//! whose calls `callgraph` give as the labels say.

use muundo_core::architecture::check::{self, EdgeKind, Verdict};
use muundo_core::architecture::{self, Format};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// Where the reference projects live.
fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/architecture")
}

/// Copy `from` into `to`, keeping files with one of `extensions`.
fn copy(from: &Path, to: &Path, extensions: &[&str]) {
    std::fs::create_dir_all(to).expect("dir");
    for entry in std::fs::read_dir(from).expect("read").flatten() {
        let (path, target) = (entry.path(), to.join(entry.file_name()));
        if path.is_dir() {
            copy(&path, &target, extensions);
        } else if path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| extensions.contains(&e))
        {
            std::fs::copy(&path, &target).expect("copy");
        }
    }
}

/// The verdict on one reference project: its source alone under a fresh root,
/// against its declaration.
fn verdict(project: &str, sources: &[&str], declaration: &str, format: Format) -> Verdict {
    static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let root = std::env::temp_dir().join(format!(
        "muundo-labels-{project}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&root);
    let here = fixtures().join(project);
    copy(&here, &root, sources);
    for config in ["tsconfig.json", "go.mod"] {
        if here.join(config).is_file() {
            std::fs::copy(here.join(config), root.join(config)).expect("configuration");
        }
    }
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: root.clone(),
        extract_boundary_contracts: true,
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    let _ = std::fs::remove_dir_all(&root);
    let text = std::fs::read_to_string(here.join(declaration)).expect("declaration");
    let declared = architecture::read(&text, format).expect("the declaration reads");
    check::check_listing(&report, &declared, 1000).expect("the check runs")
}

/// What crosses the rule `from -> to`, as `kind file line`, with the files
/// shortened by `prefix`; and what may.
fn crossing(
    v: &Verdict,
    from: &str,
    to: &str,
    prefix: &str,
) -> (BTreeSet<String>, BTreeSet<String>) {
    let rule = v
        .rules
        .iter()
        .find(|r| r.from == from && r.to == to)
        .unwrap_or_else(|| panic!("a rule {from} -> {to}"));
    let spell = |e: &check::Evidence| {
        format!(
            "{:?} {} {:?}",
            e.kind,
            e.file.trim_start_matches(prefix),
            e.line
        )
    };
    (
        rule.violations.iter().map(spell).collect(),
        rule.possible.iter().map(spell).collect(),
    )
}

/// Labels spelled as [`crossing`] spells evidence.
fn labels(edges: &[(EdgeKind, &str, Option<u32>)]) -> BTreeSet<String> {
    edges
        .iter()
        .map(|(kind, file, line)| format!("{kind:?} {file} {line:?}"))
        .collect()
}

/// The pairs no relationship decides, with how many edges each.
fn unruled(v: &Verdict) -> BTreeSet<(String, String, usize)> {
    v.unruled
        .iter()
        .map(|u| (u.from.clone(), u.to.clone(), u.edges))
        .collect()
}

#[test]
fn the_notes_app_finds_exactly_its_labels() {
    use EdgeKind::*;
    let v = verdict("notes", &["ts"], "notes.puml", Format::PlantUml);
    let (proven, possible) = crossing(&v, "ui", "repo", "src/");
    assert_eq!(
        proven,
        labels(&[
            (Call, "ui/page.ts", Some(20)),
            (Import, "ui/admin.ts", Some(2)),
            (Call, "ui/admin.ts", Some(5)),
            (Import, "ui/types.ts", Some(2)),
            (Import, "ui/lazy.ts", Some(3)),
            (Call, "ui/lazy.ts", Some(4)),
        ])
    );
    assert_eq!(possible, labels(&[(Call, "ui/untyped.ts", Some(3))]));
    assert_eq!(
        crossing(&v, "ui", "db", "src/").0,
        labels(&[(Table, "ui/admin.ts", Some(9))])
    );
    assert_eq!(
        crossing(&v, "jobs", "stripe", "src/").0,
        labels(&[(External, "jobs/cleanup.ts", Some(2))])
    );
    assert_eq!(
        crossing(&v, "jobs", "ui", "src/").0,
        labels(&[
            (Import, "jobs/cleanup.ts", Some(4)),
            (Call, "jobs/cleanup.ts", Some(15))
        ])
    );
    for rule in &v.rules {
        let crossed = ["repo", "db", "stripe", "ui"].contains(&rule.to.as_str())
            && [
                ("ui", "repo"),
                ("ui", "db"),
                ("jobs", "stripe"),
                ("jobs", "ui"),
            ]
            .contains(&(rule.from.as_str(), rule.to.as_str()));
        if !crossed {
            assert_eq!(rule.violations_total, 0, "{rule:#?}");
        }
    }
    assert_eq!(
        unruled(&v),
        BTreeSet::from([
            ("ui".to_string(), "jobs".to_string(), 2),
            ("ui".to_string(), "lib".to_string(), 2),
            ("jobs".to_string(), "repo".to_string(), 2),
        ])
    );
}

#[test]
fn the_library_finds_exactly_its_labels() {
    use EdgeKind::*;
    let v = verdict("library", &["java"], "ARCHITECTURE.md", Format::Markdown);
    let p = "src/main/java/com/lib/";
    let (proven, possible) = crossing(&v, "web", "store", p);
    assert_eq!(
        proven,
        labels(&[
            (Import, "web/Admin.java", Some(3)),
            (Call, "web/Admin.java", Some(8)),
            (Call, "web/Report.java", Some(6)),
            (Import, "web/Audit.java", Some(3)),
            (Call, "web/Audit.java", Some(8)),
            (Import, "web/Search.java", Some(3)),
            (Call, "web/Search.java", Some(8)),
            (Inheritance, "web/LegacyStore.java", Some(4)),
            (Call, "web/Cast.java", Some(6)),
        ])
    );
    assert!(possible.is_empty(), "{possible:?}");
    assert_eq!(
        crossing(&v, "web", "db", p).0,
        labels(&[(Table, "web/Users.java", Some(6))])
    );
    assert_eq!(
        crossing(&v, "batch", "jdbc", p).0,
        labels(&[(External, "batch/Job.java", Some(3))])
    );
    assert_eq!(
        crossing(&v, "batch", "web", p).0,
        labels(&[
            (Import, "batch/Job.java", Some(5)),
            (Call, "batch/Job.java", Some(12))
        ])
    );
    assert_eq!(
        unruled(&v),
        BTreeSet::from([
            ("web".to_string(), "batch".to_string(), 2),
            ("web".to_string(), "common".to_string(), 2),
        ])
    );
}

#[test]
fn the_orders_service_finds_exactly_its_labels() {
    use EdgeKind::*;
    let v = verdict("orders", &["cs"], "orders.yaml", Format::Yaml);
    let (proven, possible) = crossing(&v, "web", "store", "src/");
    assert_eq!(
        proven,
        labels(&[
            (Import, "Web/Admin.cs", Some(1)),
            (Call, "Web/Admin.cs", Some(10)),
            (Import, "Web/Alias.cs", Some(1)),
            (Call, "Web/Alias.cs", Some(10)),
            (Call, "Web/Report.cs", Some(8)),
            (Import, "Web/Search.cs", Some(1)),
            (Call, "Web/Search.cs", Some(10)),
            (Import, "Web/Fake.cs", Some(1)),
            (Inheritance, "Web/Fake.cs", Some(6)),
            (Inheritance, "Web/Legacy.cs", Some(4)),
            (Import, "Web/Totals.cs", Some(1)),
            (Call, "Web/Totals.cs", Some(10)),
        ])
    );
    // `dynamic` is honestly open: which `All` runs is decided at run time.
    assert_eq!(possible, labels(&[(Call, "Web/Loose.cs", Some(8))]));
    assert_eq!(
        crossing(&v, "*", "db", "src/").0,
        labels(&[(Table, "Web/Users.cs", Some(8))])
    );
    assert_eq!(
        crossing(&v, "*", "ado", "src/").0,
        labels(&[(External, "Batch/Job.cs", Some(2))])
    );
    // `new Page().Title()`: `Page` is a partial class written in two files,
    // one type — the construction and the call on it are both proven.
    let (batch, maybe) = crossing(&v, "batch", "web", "src/");
    assert_eq!(
        batch,
        labels(&[
            (Import, "Batch/Job.cs", Some(3)),
            (Call, "Batch/Job.cs", Some(14))
        ])
    );
    assert!(maybe.is_empty(), "{maybe:?}");
    assert_eq!(
        unruled(&v),
        BTreeSet::from([
            ("web".to_string(), "batch".to_string(), 2),
            ("web".to_string(), "common".to_string(), 2),
        ])
    );
}

#[test]
fn the_depot_reads_its_go_mod_and_finds_its_labels() {
    use EdgeKind::*;
    let v = verdict("depot", &["go"], "depot.json", Format::Json);
    let (proven, possible) = crossing(&v, "web", "store", "");
    assert_eq!(
        proven,
        labels(&[
            (Import, "web/admin.go", Some(3)),
            (Call, "web/admin.go", Some(12)),
            (Import, "web/alias.go", Some(3)),
            (Call, "web/alias.go", Some(7)),
            (Call, "web/admin.go", Some(7)),
            (Import, "web/dot.go", Some(3)),
            (Call, "web/dot.go", Some(7)),
            (Import, "web/blank.go", Some(4)),
            (Import, "web/legacy.go", Some(3)),
            // `type Legacy struct { store.OrderStore }`: embedding, Go's
            // inheritance, proven by the import beside it.
            (Inheritance, "web/legacy.go", Some(6)),
        ])
    );
    // The interface value is honestly open: which `All` runs is decided at
    // run time.
    assert_eq!(possible, labels(&[(Call, "web/loose.go", Some(5))]));
    assert_eq!(
        crossing(&v, "*", "db", "").0,
        labels(&[(Table, "web/users.go", Some(5))])
    );
    assert_eq!(
        crossing(&v, "*", "sqldb", "").0,
        labels(&[(External, "batch/job.go", Some(5))])
    );
    assert_eq!(
        crossing(&v, "batch", "web", "").0,
        labels(&[
            (Import, "batch/job.go", Some(7)),
            (Call, "batch/job.go", Some(15))
        ])
    );
    assert_eq!(
        unruled(&v),
        BTreeSet::from([
            ("web".to_string(), "common".to_string(), 2),
            ("cmd".to_string(), "web".to_string(), 1),
            ("cmd".to_string(), "batch".to_string(), 2),
        ])
    );
}
