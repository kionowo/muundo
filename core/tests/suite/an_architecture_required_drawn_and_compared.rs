//! Three things a declared architecture does beyond forbidding, measured on
//! the reference projects whose edges were labelled by hand:
//!
//! - a REQUIRED relationship is held exactly where a labelled edge makes it,
//!   violated where the labels say no edge exists and nothing could hide one,
//!   and not excluded where something could;
//! - a DRAWING reads back as the declaration it was drawn from, in every
//!   language it is drawn in, and the check on it answers the same — the
//!   relationships drawn from the code do not become permissions;
//! - a CHANGE names the edges it adds between elements, and the verdicts it
//!   moves.

use muundo_core::architecture::check::{self, Outcome, Verdict};
use muundo_core::architecture::{self, change, draw, Declaration, End, Format};
use muundo_core::models::AnalysisReport;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// Where the reference projects live.
fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/architecture")
}

/// A fresh directory for one analysis.
fn scratch(tag: &str) -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let root = std::env::temp_dir().join(format!(
        "muundo-arch-{tag}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&root);
    root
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

/// Analyse a reference project's source alone, with `extra` files written
/// over it.
fn analysed(
    project: &str,
    sources: &[&str],
    contracts: bool,
    extra: &[(&str, &str)],
) -> AnalysisReport {
    let root = scratch(project);
    let here = fixtures().join(project);
    copy(&here, &root, sources);
    for config in ["tsconfig.json", "go.mod"] {
        if here.join(config).is_file() {
            std::fs::copy(here.join(config), root.join(config)).expect("configuration");
        }
    }
    for (path, text) in extra {
        std::fs::write(root.join(path), text).expect("extra file");
    }
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: root.clone(),
        extract_boundary_contracts: contracts,
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    let _ = std::fs::remove_dir_all(&root);
    report
}

/// A declaration, read from a file of a reference project.
fn declared(project: &str, file: &str) -> Declaration {
    let path = fixtures().join(project).join(file);
    let format = Format::of_path(&path).expect("a known extension");
    let text = std::fs::read_to_string(path).expect("declaration");
    architecture::read(&text, format).expect("the declaration reads")
}

/// The shop's declaration with some rules appended.
fn shop_with(rules: &str) -> Declaration {
    let text = std::fs::read_to_string(fixtures().join("shop/shop.toml")).expect("toml");
    architecture::read(&format!("{text}\n{rules}"), Format::Toml).expect("the declaration reads")
}

/// The verdict of each requirement, by id.
fn requirements(v: &Verdict) -> BTreeMap<String, (Outcome, usize, Vec<&'static str>)> {
    v.requirements
        .iter()
        .map(|r| (r.id.clone(), (r.verdict, r.edges_total, r.reasons.clone())))
        .collect()
}

const REQUIRED: &str = r#"
[[rule]]
id = "web-calls-the-api"
from = "web"
to = "api"
required = true

[[rule]]
id = "the-api-reaches-the-database"
from = "api"
to = "db"
required = true

[[rule]]
id = "billing-uses-stripe"
from = "billing"
to = "stripe"
required = true

[[rule]]
id = "the-worker-formats"
from = "worker"
to = "shared"
required = true

[[rule]]
id = "shared-reads-the-database"
from = "shared"
to = "db"
required = true
"#;

#[test]
fn a_requirement_is_held_by_a_labelled_edge_and_violated_where_none_can_be() {
    let v = check::check(&analysed("shop", &["py"], true, &[]), &shop_with(REQUIRED))
        .expect("the check runs");
    let found = requirements(&v);
    let expect = |id: &str, verdict: Outcome, edges: usize| {
        let (got, total, reasons) = &found[id];
        assert_eq!((*got, *total), (verdict, edges), "{id}: {reasons:?}");
    };
    // EXPECTED.md: the route `GET /api/orders` from pages.py:16, and the four
    // edges to `store`, which is inside `api`.
    expect("web-calls-the-api", Outcome::Held, 5);
    // The two `orders` tables of store, which is inside api.
    expect("the-api-reaches-the-database", Outcome::Held, 2);
    // The import of `stripe` in pay.py.
    expect("billing-uses-stripe", Outcome::Held, 1);
    // No labelled edge, no unplaced call naming what shared declares, every
    // file read, contracts extracted: the absence is proven.
    expect("the-worker-formats", Outcome::Violated, 0);
    expect("shared-reads-the-database", Outcome::Violated, 0);
    assert_eq!(v.verdict, Outcome::Violated);
}

#[test]
fn every_pair_the_shop_labels_is_a_crossing_and_no_other() {
    let v = check::check(
        &analysed("shop", &["py"], true, &[]),
        &declared("shop", "shop.toml"),
    )
    .expect("the check runs");
    let got: Vec<(&str, &str, usize, bool)> = v
        .crossings
        .iter()
        .map(|c| (c.from.as_str(), c.to.as_str(), c.edges, c.allowed))
        .collect();
    // EXPECTED.md, both tables, pair by pair. The route web -> api went
    // missing until a route was compared without its leading slash.
    let mut want = vec![
        ("billing", "stripe", 1, true),
        ("store", "db", 2, true),
        ("web", "api", 1, true),
        ("web", "db", 1, false),
        ("web", "shared", 2, true),
        ("web", "store", 4, false),
        ("web", "worker", 2, true),
        ("worker", "stripe", 1, false),
        ("worker", "web", 2, false),
    ];
    want.sort();
    let mut got = got;
    got.sort();
    assert_eq!(got, want);
}

#[test]
fn a_requirement_on_tables_never_extracted_is_not_excluded() {
    let v = check::check(&analysed("shop", &["py"], false, &[]), &shop_with(REQUIRED))
        .expect("the check runs");
    let (verdict, _, reasons) = &requirements(&v)["shared-reads-the-database"];
    assert_eq!(*verdict, Outcome::NotExcluded);
    assert_eq!(reasons, &vec!["contracts_not_extracted"]);
}

#[test]
fn a_requirement_is_read_in_every_language_and_refused_where_it_cannot_hold() {
    let toml = shop_with(REQUIRED);
    let required = |d: &Declaration| {
        d.relations
            .iter()
            .filter(|r| r.required && r.allowed)
            .count()
    };
    assert_eq!(required(&toml), 5);
    let plantuml = "@startuml\nContainer(a, \"A\")\nContainer(b, \"B\")\nRel(a, b, \"uses\", $tags=\"required\")\n' muundo require * b\n@enduml\n";
    assert_eq!(
        required(&architecture::read(plantuml, Format::PlantUml).expect("reads")),
        2
    );
    let dsl = "workspace {\n properties {\n  \"muundo.rule.1\" \"require * b\"\n }\n model {\n  s = softwareSystem \"S\" {\n   a = container \"A\"\n   b = container \"B\"\n  }\n  a -> b \"uses\" \"\" \"required\"\n }\n}\n";
    assert_eq!(
        required(&architecture::read(dsl, Format::Structurizr).expect("reads")),
        2
    );
    // Required and forbidden at once, and between an element and one inside
    // it: each is a declaration that cannot mean anything.
    let both = "version = 1\n[[container]]\nname = \"a\"\n[[container]]\nname = \"b\"\n[[rule]]\nfrom = \"a\"\nto = \"b\"\nallowed = false\nrequired = true\n";
    let problems = architecture::read(both, Format::Toml).expect_err("refused");
    assert_eq!(problems[0].code, "invalid_value");
    let inside = "version = 1\n[[container]]\nname = \"a\"\n[[component]]\nname = \"b\"\ncontainer = \"a\"\n[[rule]]\nfrom = \"b\"\nto = \"a\"\nrequired = true\n";
    let problems = architecture::read(inside, Format::Toml).expect_err("refused");
    assert_eq!(problems[0].code, "invalid_value");
    let neither = "version = 1\n[[container]]\nname = \"a\"\n[[rule]]\nfrom = \"a\"\nto = \"*\"\n";
    assert_eq!(
        architecture::read(neither, Format::Toml).expect_err("refused")[0].code,
        "invalid_value"
    );
}

/// What a declaration says, with every name spelt out and no relationship
/// name: a diagram keeps relationships, not what they were called.
fn model(d: &Declaration) -> (Vec<String>, Vec<String>, String) {
    let name = |end: End| match end {
        End::Any => "*".to_string(),
        End::Element(at) => d.elements[at].id.clone(),
    };
    let mut elements: Vec<String> = d
        .elements
        .iter()
        .map(|e| {
            let parent = e.parent.map(|p| d.elements[p].id.clone());
            format!(
                "{} {:?} {:?} {parent:?} {:?} {:?} {:?} {:?}",
                e.id, e.level, e.kind, e.paths, e.tables, e.serves, e.modules
            )
        })
        .collect();
    elements.sort();
    let mut relations: Vec<String> = d
        .relations
        .iter()
        .map(|r| {
            format!(
                "{} -> {} allowed={} required={}",
                name(r.from),
                name(r.to),
                r.allowed,
                r.required
            )
        })
        .collect();
    relations.sort();
    (elements, relations, format!("{:?}", d.unruled))
}

/// What a verdict says, without the names a diagram does not keep.
fn answer(v: &Verdict) -> Vec<String> {
    let mut out: Vec<String> = v
        .rules
        .iter()
        .map(|r| {
            format!(
                "forbid {} -> {} {:?} {} {}",
                r.from, r.to, r.verdict, r.violations_total, r.possible_total
            )
        })
        .chain(v.requirements.iter().map(|r| {
            format!(
                "require {} -> {} {:?} {}",
                r.from, r.to, r.verdict, r.edges_total
            )
        }))
        .chain(v.crossings.iter().map(|c| {
            format!(
                "crossing {} -> {} {} {:?} {}",
                c.from, c.to, c.edges, c.kinds, c.allowed
            )
        }))
        .collect();
    out.sort();
    out.push(format!("{:?}", v.verdict));
    out
}

/// Every reference project, its sources and its declaration.
const PROJECTS: &[(&str, &[&str], &str)] = &[
    ("shop", &["py"], "shop.toml"),
    ("shop", &["py"], "shop.dsl"),
    ("notes", &["ts"], "notes.puml"),
    ("library", &["java"], "ARCHITECTURE.md"),
    ("orders", &["cs"], "orders.yaml"),
    ("depot", &["go"], "depot.json"),
];

#[test]
fn every_drawing_reads_back_as_its_declaration_and_answers_the_same() {
    let mut drawn = 0;
    for (project, sources, file) in PROJECTS {
        let report = analysed(project, sources, true, &[]);
        let declaration = declared(project, file);
        let verdict = check::check(&report, &declaration).expect("the check runs");
        for format in [
            Format::Mermaid,
            Format::PlantUml,
            Format::Structurizr,
            Format::Markdown,
        ] {
            let diagram = match draw::draw(&declaration, &verdict, format) {
                Ok(diagram) => diagram,
                Err(problems) => panic!("{project}/{file} as {format:?}: {problems:?}"),
            };
            // For a renderer to check by hand: `MUUNDO_DRAWINGS_DIR=…`.
            if let Some(dir) = std::env::var_os("MUUNDO_DRAWINGS_DIR") {
                let stem = file.replace('.', "-");
                let extension = match format {
                    Format::Mermaid => "mmd",
                    Format::PlantUml => "puml",
                    Format::Structurizr => "dsl",
                    _ => "md",
                };
                std::fs::write(
                    Path::new(&dir).join(format!("{project}-{stem}.{extension}")),
                    &diagram,
                )
                .expect("drawing written");
            }
            let back = architecture::read(&diagram, format).unwrap_or_else(|p| {
                panic!("{project}/{file} as {format:?} reads back: {p:?}\n{diagram}")
            });
            assert_eq!(
                model(&back),
                model(&declaration),
                "{project}/{file} as {format:?}\n{diagram}"
            );
            let again = check::check(&report, &back).expect("the check runs");
            assert_eq!(
                answer(&again),
                answer(&verdict),
                "{project}/{file} as {format:?}"
            );
            let observed = diagram.matches("muundo_observed").count();
            assert!(
                observed >= verdict.crossings.len(),
                "{project}/{file} as {format:?} draws every crossing"
            );
            drawn += 1;
        }
    }
    assert_eq!(drawn, PROJECTS.len() * 4);
}

#[test]
fn a_drawing_says_which_observed_edges_break_the_declaration() {
    let report = analysed("shop", &["py"], true, &[]);
    let declaration = declared("shop", "shop.toml");
    let verdict = check::check(&report, &declaration).expect("the check runs");
    let mermaid = draw::draw(&declaration, &verdict, Format::Mermaid).expect("drawn");
    // EXPECTED.md: worker -> web crosses `the-worker-does-not-render` by an
    // import and a call; web -> shared is declared nowhere.
    assert!(
        mermaid.contains("Rel(worker, web, \"observed: 1 call, 1 import — violates the-worker-does-not-render\", $tags=\"muundo_observed+muundo_violated\")"),
        "{mermaid}"
    );
    assert!(mermaid.contains("UpdateRelStyle(worker, web, $textColor=\"red\", $lineColor=\"red\")"));
    assert!(mermaid.contains("Rel(web, shared, \"observed: 1 call, 1 import — declared nowhere\", $tags=\"muundo_observed\")"), "{mermaid}");
    assert!(mermaid.contains("%% muundo forbid * db"), "{mermaid}");
}

#[test]
fn what_a_diagram_cannot_hold_is_refused_not_drawn_approximately() {
    let report = analysed("shop", &["py"], true, &[]);
    let text = "version = 1\n[[container]]\nname = \"web-app\"\npaths = [\"web/**\"]\n[[container]]\nname = \"api\"\npaths = [\"api/{a,b}/**\"]\n";
    let declaration = architecture::read(text, Format::Toml).expect("reads");
    let verdict = check::check(&report, &declaration).expect("the check runs");
    let problems = draw::draw(&declaration, &verdict, Format::Mermaid).expect_err("refused");
    let named: Vec<&str> = problems.iter().map(|p| p.code).collect();
    assert_eq!(named, ["not_drawable", "not_drawable"], "{problems:?}");
    // A container outside any system is not Structurizr.
    let problems = draw::draw(&declaration, &verdict, Format::Structurizr).expect_err("refused");
    assert!(
        problems
            .iter()
            .any(|p| p.message.contains("container inside nothing")),
        "{problems:?}"
    );
    assert_eq!(
        draw::draw(&declaration, &verdict, Format::Toml).expect_err("refused")[0].code,
        "not_drawable"
    );
}

#[test]
fn a_change_names_the_edges_it_adds_between_elements_and_the_verdicts_it_moves() {
    let report = "from shop.shared.fmt import money\nfrom shop.web.pages import render_title\n\n\ndef report(cents):\n    return render_title() + money(cents)\n";
    let before = analysed("shop", &["py"], true, &[]);
    let after = analysed("shop", &["py"], true, &[("shop/worker/report.py", report)]);
    let declaration = shop_with("[[rule]]\nid = \"the-worker-formats\"\nfrom = \"worker\"\nto = \"shared\"\nrequired = true\n");
    let changed = change::compare(&before, &after, &declaration, 20).expect("compared");
    let pairs: BTreeMap<(String, String), (usize, usize, usize, bool)> = changed
        .pairs
        .iter()
        .map(|p| {
            (
                (p.from.clone(), p.to.clone()),
                (p.before, p.after, p.added, p.allowed),
            )
        })
        .collect();
    let pair = |from: &str, to: &str| pairs[&(from.to_string(), to.to_string())];
    // A pair the change creates: no edge before, an import and a call after.
    assert_eq!(pair("worker", "shared"), (0, 2, 2, true));
    // A pair it grows, against a rule already violated.
    assert_eq!(pair("worker", "web"), (2, 4, 2, false));
    assert_eq!(pairs.len(), 2, "{:#?}", changed.pairs);
    assert_eq!(changed.forbidden_added, 2);
    let added = &changed
        .pairs
        .iter()
        .find(|p| p.to == "web")
        .expect("worker -> web")
        .added_edges;
    assert!(
        added.iter().all(|e| e.file == "shop/worker/report.py"),
        "{added:?}"
    );
    // The requirement moved; the rule it grew against did not.
    let moved: Vec<(&str, &str, Outcome, Outcome)> = changed
        .rules
        .iter()
        .map(|r| (r.id.as_str(), r.kind, r.before, r.after))
        .collect();
    assert_eq!(
        moved,
        [(
            "the-worker-formats",
            "require",
            Outcome::Violated,
            Outcome::Held
        )]
    );
    // Nothing changed is nothing to say.
    let same = change::compare(&before, &before, &declaration, 20).expect("compared");
    assert!(same.pairs.is_empty() && same.rules.is_empty());
}

/// One labelled pair: from, to, how many edges, whether allowed.
type Pair = (&'static str, &'static str, usize, bool);

#[test]
fn every_pair_the_other_projects_label_is_a_crossing_and_no_other() {
    // Each project's EXPECTED.md, both tables, as `from to edges allowed`.
    // `notes` lost its route `ui -> api` (`/api/notes`, src/ui/page.ts:12) the
    // same way the shop did, until routes were compared without the slash.
    let labelled: &[(&str, &[Pair])] = &[
        (
            "notes",
            &[
                ("billing", "stripe", 1, true),
                ("jobs", "repo", 2, true),
                ("jobs", "stripe", 1, false),
                ("jobs", "ui", 2, false),
                ("repo", "db", 2, true),
                ("ui", "api", 2, true),
                ("ui", "db", 1, false),
                ("ui", "jobs", 2, true),
                ("ui", "lib", 2, true),
                ("ui", "repo", 6, false),
            ],
        ),
        (
            "library",
            &[
                ("batch", "jdbc", 1, false),
                ("batch", "web", 3, false),
                ("store", "db", 1, true),
                ("store", "jdbc", 1, true),
                ("web", "batch", 2, true),
                ("web", "common", 2, true),
                ("web", "db", 1, false),
                ("web", "service", 3, true),
                ("web", "store", 10, false),
            ],
        ),
        (
            "orders",
            &[
                ("batch", "ado", 1, false),
                ("batch", "web", 3, false),
                ("store", "ado", 1, true),
                ("store", "db", 1, true),
                ("web", "batch", 2, true),
                ("web", "common", 2, true),
                ("web", "db", 1, false),
                ("web", "service", 3, true),
                ("web", "store", 13, false),
            ],
        ),
        (
            "depot",
            &[
                ("batch", "sqldb", 1, false),
                ("batch", "web", 2, false),
                ("cmd", "batch", 2, true),
                ("cmd", "web", 1, true),
                ("store", "db", 1, true),
                ("store", "sqldb", 1, true),
                ("web", "common", 2, true),
                ("web", "db", 1, false),
                ("web", "service", 2, true),
                ("web", "store", 10, false),
            ],
        ),
    ];
    for (project, want) in labelled {
        let (_, sources, file) = PROJECTS
            .iter()
            .find(|(p, ..)| p == project)
            .expect("a project");
        let v = check::check(
            &analysed(project, sources, true, &[]),
            &declared(project, file),
        )
        .expect("the check runs");
        let mut got: Vec<(&str, &str, usize, bool)> = v
            .crossings
            .iter()
            .map(|c| (c.from.as_str(), c.to.as_str(), c.edges, c.allowed))
            .collect();
        got.sort();
        assert_eq!(got, want.to_vec(), "{project}");
    }
}

/// A person says which containers they use: read by people and drawn, never
/// a rule — and a drawing reads back with the person still using them.
#[test]
fn a_person_uses_what_they_say_drawn_and_read_back() {
    let text = r#"
version = 1

[[person]]
name = "player"
uses = ["web"]

[[system]]
name = "lottery"

[[container]]
name = "web"
system = "lottery"
paths = ["web/**"]
"#;
    let declaration = architecture::read(text, Format::Toml).expect("the declaration reads");
    let uses = |d: &Declaration| -> Vec<(String, String)> {
        d.elements
            .iter()
            .flat_map(|e| {
                e.uses
                    .iter()
                    .map(|&at| (e.id.clone(), d.elements[at].id.clone()))
            })
            .collect()
    };
    assert_eq!(
        uses(&declaration),
        vec![("player".to_string(), "web".to_string())]
    );
    assert!(declaration.relations.is_empty(), "a use is not a rule");
    let root = scratch("uses");
    std::fs::create_dir_all(root.join("web")).expect("dir");
    std::fs::write(root.join("web/app.py"), "def run():\n    return 1\n").expect("source");
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: root.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    let _ = std::fs::remove_dir_all(&root);
    let verdict = check::check(&report, &declaration).expect("the check runs");
    for format in [
        Format::Mermaid,
        Format::PlantUml,
        Format::Structurizr,
        Format::Markdown,
    ] {
        let diagram = draw::draw(&declaration, &verdict, format).expect("drawn");
        assert!(diagram.contains("muundo_uses"), "{format:?}\n{diagram}");
        let back = architecture::read(&diagram, format).expect("reads back");
        assert_eq!(uses(&back), uses(&declaration), "{format:?}\n{diagram}");
        assert!(back.relations.is_empty(), "{format:?}: still not a rule");
    }
    let refused = architecture::read(
        "version = 1\n[[container]]\nname = \"web\"\nuses = [\"api\"]\n[[container]]\nname = \"api\"\n",
        Format::Toml,
    )
    .expect_err("only a person uses");
    assert_eq!(refused[0].code, "invalid_value");
}
