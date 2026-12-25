//! The reference shop (`fixtures/architecture/shop`), whose every edge
//! between two elements was labelled by hand in `EXPECTED.md` before the
//! check ran on it. Two things are measured against an authority that is not
//! muundo:
//!
//! - the Structurizr reader, against the model Structurizr's own CLI exported
//!   from the same `.dsl` (`shop.structurizr.json`, structurizr-cli
//!   2025.11.09);
//! - the verdict, against the labels: an edge muundo misses or adds fails.

use muundo_core::architecture::check::{self, EdgeKind, Outcome, Verdict};
use muundo_core::architecture::{self, End, Format, Kind, Level};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// Where the shop lives.
fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/architecture/shop")
}

/// The shop's source, copied alone under a fresh root, so that the labels,
/// the declarations and the export beside it are not analysed with it.
fn analysed_shop() -> muundo_core::models::AnalysisReport {
    static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let root = std::env::temp_dir().join(format!(
        "muundo-shop-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&root);
    copy_tree(&fixture().join("shop"), &root.join("shop"));
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: root.clone(),
        extract_boundary_contracts: true,
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    let _ = std::fs::remove_dir_all(&root);
    report
}

/// Copy a directory of source files.
fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).expect("dir");
    for entry in std::fs::read_dir(from).expect("read dir").flatten() {
        let path = entry.path();
        let target = to.join(entry.file_name());
        if path.is_dir() {
            copy_tree(&path, &target);
        } else if path.extension().is_some_and(|e| e == "py") {
            std::fs::copy(&path, &target).expect("copy");
        }
    }
}

/// The verdict on the shop against one of its declarations.
fn verdict(declaration: &str, format: Format) -> Verdict {
    let text = std::fs::read_to_string(fixture().join(declaration)).expect("declaration");
    let declared = architecture::read(&text, format).expect("the declaration reads");
    check::check(&analysed_shop(), &declared).expect("the check runs")
}

/// One labelled edge: kind, from, to, file, line.
type Label = (
    EdgeKind,
    &'static str,
    &'static str,
    &'static str,
    Option<u32>,
);

/// The edges that cross a rule, as `EXPECTED.md` lists them.
fn crossing(v: &Verdict, from: &str, to: &str) -> BTreeSet<String> {
    let rule = v
        .rules
        .iter()
        .find(|r| r.from == from && r.to == to)
        .unwrap_or_else(|| panic!("a rule {from} -> {to}: {:#?}", v.rules));
    assert_eq!(
        rule.violations_total,
        rule.violations.len(),
        "every violation is listed"
    );
    rule.violations
        .iter()
        .map(|e| format!("{:?} {} {} {} {:?}", e.kind, e.from, e.to, e.file, e.line))
        .collect()
}

/// A label, spelled as [`crossing`] spells an edge.
fn labels(edges: &[Label]) -> BTreeSet<String> {
    edges
        .iter()
        .map(|(kind, from, to, file, line)| format!("{kind:?} {from} {to} {file} {line:?}"))
        .collect()
}

const WEB_TO_STORE: &[Label] = &[
    (
        EdgeKind::Import,
        "web",
        "store",
        "shop/web/pages.py",
        Some(24),
    ),
    (
        EdgeKind::Call,
        "web",
        "store",
        "shop/web/pages.py",
        Some(26),
    ),
    (
        EdgeKind::Import,
        "web",
        "store",
        "shop/web/admin.py",
        Some(2),
    ),
    (EdgeKind::Call, "web", "store", "shop/web/admin.py", Some(6)),
];
const WEB_TO_DB: &[Label] = &[(EdgeKind::Table, "web", "db", "shop/web/admin.py", Some(10))];
const WORKER_TO_STRIPE: &[Label] = &[(
    EdgeKind::External,
    "worker",
    "stripe",
    "shop/worker/jobs.py",
    Some(2),
)];
const WORKER_TO_WEB: &[Label] = &[
    (
        EdgeKind::Import,
        "worker",
        "web",
        "shop/worker/jobs.py",
        Some(4),
    ),
    (
        EdgeKind::Call,
        "worker",
        "web",
        "shop/worker/jobs.py",
        Some(12),
    ),
];

#[test]
fn the_toml_declaration_finds_exactly_the_labelled_edges() {
    let v = verdict("shop.toml", Format::Toml);
    assert_eq!(crossing(&v, "web", "store"), labels(WEB_TO_STORE));
    assert_eq!(crossing(&v, "*", "db"), labels(WEB_TO_DB));
    assert_eq!(crossing(&v, "*", "stripe"), labels(WORKER_TO_STRIPE));
    assert_eq!(crossing(&v, "worker", "web"), labels(WORKER_TO_WEB));

    let web_to_store = v.rules.iter().find(|r| r.to == "store").expect("rule");
    let possible: Vec<(&str, Option<u32>, &str)> = web_to_store
        .possible
        .iter()
        .map(|e| (e.file.as_str(), e.line, e.target.as_str()))
        .collect();
    assert_eq!(
        possible,
        vec![("shop/web/pages.py", Some(30), "repo.save_order")]
    );
    for rule in v.rules.iter().filter(|r| r.to != "store") {
        assert_eq!(rule.possible_total, 0, "{rule:#?}");
    }

    let unruled: BTreeSet<(String, String, usize)> = v
        .unruled
        .iter()
        .map(|u| (u.from.clone(), u.to.clone(), u.edges))
        .collect();
    assert_eq!(
        unruled,
        BTreeSet::from([
            ("web".to_string(), "shared".to_string(), 2),
            ("web".to_string(), "worker".to_string(), 2),
        ])
    );
    assert_eq!(v.unassigned_examples, vec!["shop/__init__.py".to_string()]);
    assert!(v.warnings.is_empty(), "{:#?}", v.warnings);
}

#[test]
fn the_structurizr_declaration_reaches_the_same_verdict() {
    let v = verdict("shop.dsl", Format::Structurizr);
    assert_eq!(crossing(&v, "web", "store"), labels(WEB_TO_STORE));
    assert_eq!(crossing(&v, "web", "db"), labels(WEB_TO_DB));
    assert_eq!(crossing(&v, "worker", "stripe"), labels(WORKER_TO_STRIPE));
    assert_eq!(crossing(&v, "worker", "web"), labels(WORKER_TO_WEB));
    for (from, to) in [
        ("api", "db"),
        ("worker", "db"),
        ("web", "stripe"),
        ("api", "stripe"),
        ("shared", "stripe"),
    ] {
        let rule = v
            .rules
            .iter()
            .find(|r| r.from == from && r.to == to)
            .expect("rule");
        assert_eq!(rule.verdict, Outcome::Held, "{rule:#?}");
    }
}

#[test]
fn the_structurizr_reader_reads_what_structurizr_exports() {
    let exported: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(fixture().join("shop.structurizr.json")).expect("export"),
    )
    .expect("json");
    let mut want_elements = BTreeSet::new();
    let mut want_relations = BTreeSet::new();
    let mut ids = std::collections::BTreeMap::new();
    let systems = exported["model"]["softwareSystems"]
        .as_array()
        .expect("systems");
    let mut pending: Vec<(&serde_json::Value, Option<String>)> =
        systems.iter().map(|s| (s, None)).collect();
    let mut relations = Vec::new();
    while let Some((element, parent)) = pending.pop() {
        let id = element["properties"]["structurizr.dsl.identifier"]
            .as_str()
            .expect("identifier")
            .to_string();
        ids.insert(element["id"].as_str().expect("id").to_string(), id.clone());
        let tags: Vec<&str> = element["tags"].as_str().unwrap_or("").split(',').collect();
        let level = if tags.contains(&"External") {
            "External"
        } else if tags.contains(&"Component") {
            "Component"
        } else if tags.contains(&"Container") {
            "Container"
        } else {
            "System"
        };
        let mut muundo: Vec<String> = element["properties"]
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(k, _)| k.starts_with("muundo."))
            .map(|(k, v)| format!("{k}={}", v.as_str().unwrap_or("")))
            .collect();
        muundo.sort();
        want_elements.insert(format!(
            "{id} {level} database={} in {} {muundo:?}",
            tags.contains(&"Database"),
            parent.as_deref().unwrap_or("-")
        ));
        relations.extend(element["relationships"].as_array().into_iter().flatten());
        for key in ["containers", "components"] {
            for child in element[key].as_array().into_iter().flatten() {
                pending.push((child, Some(id.clone())));
            }
        }
    }
    // An implied relationship (`linkedRelationshipId`) is one Structurizr
    // derives for drawing — `shop -> stripe` from `billing -> stripe` — not
    // one a person declared, and the check does not read it.
    for r in relations
        .iter()
        .filter(|r| r.get("linkedRelationshipId").is_none())
    {
        let forbidden = r["tags"]
            .as_str()
            .unwrap_or("")
            .split(',')
            .any(|t| t == "forbidden");
        want_relations.insert(format!(
            "{} -> {} allowed={}",
            ids[r["sourceId"].as_str().expect("source")],
            ids[r["destinationId"].as_str().expect("destination")],
            !forbidden
        ));
    }

    let text = std::fs::read_to_string(fixture().join("shop.dsl")).expect("dsl");
    let d = architecture::read(&text, Format::Structurizr).expect("reads");
    let id = |e: Option<usize>| e.map_or("-".to_string(), |e| d.elements[e].id.clone());
    let got_elements: BTreeSet<String> = d
        .elements
        .iter()
        .map(|e| {
            let mut muundo: Vec<String> = [
                ("muundo.modules", &e.modules),
                ("muundo.paths", &e.paths),
                ("muundo.serves", &e.serves),
                ("muundo.tables", &e.tables),
            ]
            .iter()
            .filter(|(_, v)| !v.is_empty())
            .map(|(k, v)| format!("{k}={}", v.join(",")))
            .collect();
            muundo.sort();
            let level = match e.level {
                Level::External => "External",
                Level::Component => "Component",
                Level::Container => "Container",
                _ => "System",
            };
            format!(
                "{} {level} database={} in {} {muundo:?}",
                e.id,
                e.kind == Kind::Database,
                id(e.parent)
            )
        })
        .collect();
    let end = |end: End| match end {
        End::Any => "*".to_string(),
        End::Element(e) => d.elements[e].id.clone(),
    };
    let got_relations: BTreeSet<String> = d
        .relations
        .iter()
        .map(|r| format!("{} -> {} allowed={}", end(r.from), end(r.to), r.allowed))
        .collect();
    assert_eq!(got_elements, want_elements);
    assert_eq!(got_relations, want_relations);
}
