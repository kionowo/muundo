//! A tree analysed, then checked against an architecture its authors
//! declared: a forbidden dependency is named with its file and line, a rule
//! nothing crosses holds, and a rule an unplaced call might cross is not
//! excluded rather than held.

use muundo_core::architecture::check::{self, EdgeKind, Outcome, Verdict};
use muundo_core::architecture::{self, Format};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-architecture-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// The verdict on `files` against `declared`, written in `format`.
fn verdict(files: &[(&str, &str)], declared: &str, format: Format) -> Verdict {
    let dir = scratch();
    for (path, source) in files {
        let at = dir.join(path);
        std::fs::create_dir_all(at.parent().unwrap_or(Path::new("."))).expect("dirs");
        std::fs::write(at, source).expect("write");
    }
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        extract_boundary_contracts: true,
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    let _ = std::fs::remove_dir_all(&dir);
    let declaration = architecture::read(declared, format).expect("the declaration reads");
    check::check(&report, &declaration).expect("the check runs")
}

/// A web layer, an API with a persistence component, and a database.
const SHOP: &str = r#"
version = 1

[[container]]
name = "web"
paths = ["web/**"]

[[container]]
name = "api"
paths = ["api/**"]

[[component]]
name = "store"
container = "api"
paths = ["api/store/**"]

[[container]]
name = "db"
kind = "database"
tables = ["*"]

[[rule]]
id = "web-goes-through-the-api"
from = "web"
to = "store"
allowed = false

[[rule]]
id = "only-the-store-touches-the-database"
from = "*"
to = "db"
allowed = false
except = ["store"]
"#;

/// The store: the one place that writes SQL.
const STORE: (&str, &str) = (
    "api/store/orders.py",
    "\ndef load_orders():\n    return \"SELECT id FROM orders\"\n",
);

/// The API, calling its store.
const API: (&str, &str) = (
    "api/routes.py",
    "\nfrom api.store.orders import load_orders\n\ndef list_orders():\n    return load_orders()\n",
);

#[test]
fn a_tree_that_keeps_its_decisions_holds() {
    let web = ("web/page.py", "\ndef render_page():\n    return 1\n");
    let v = verdict(&[STORE, API, web], SHOP, Format::Toml);
    assert_eq!(v.verdict, Outcome::Held, "{v:#?}");
    assert!(v.rules.iter().all(|r| r.verdict == Outcome::Held), "{v:#?}");
}

#[test]
fn a_forbidden_call_is_named_with_its_file_and_line() {
    let web = (
        "web/page.py",
        "\nfrom api.store.orders import load_orders\n\ndef render_page():\n    return load_orders()\n",
    );
    let v = verdict(&[STORE, API, web], SHOP, Format::Toml);
    assert_eq!(v.verdict, Outcome::Violated);
    let rule = v
        .rules
        .iter()
        .find(|r| r.id == "web-goes-through-the-api")
        .expect("the rule is reported");
    assert_eq!(rule.verdict, Outcome::Violated);
    let call = rule
        .violations
        .iter()
        .find(|e| e.kind == EdgeKind::Call)
        .expect("the call is evidence");
    assert_eq!((call.file.as_str(), call.line), ("web/page.py", Some(5)));
    assert_eq!((call.from.as_str(), call.to.as_str()), ("web", "store"));
    assert!(call.placed_by.is_some());
    assert!(rule.violations.iter().any(|e| e.kind == EdgeKind::Import));
}

#[test]
fn sql_written_outside_the_store_violates_the_database_rule() {
    let api = (
        "api/report.py",
        "\ndef totals():\n    return \"SELECT total FROM orders\"\n",
    );
    let v = verdict(&[STORE, api], SHOP, Format::Toml);
    let rule = v
        .rules
        .iter()
        .find(|r| r.id == "only-the-store-touches-the-database")
        .expect("the rule is reported");
    assert_eq!(rule.verdict, Outcome::Violated, "{rule:#?}");
    assert!(rule
        .violations
        .iter()
        .all(|e| e.kind == EdgeKind::Table && e.file == "api/report.py"));
}

#[test]
fn a_call_muundo_could_not_place_keeps_the_rule_open() {
    // `repo.load_orders()` on an untyped parameter: nothing proves where it
    // lands, and the store declares a function of that name.
    let web = (
        "web/page.py",
        "\ndef render_page(repo):\n    return repo.load_orders()\n",
    );
    let v = verdict(&[STORE, API, web], SHOP, Format::Toml);
    let rule = v
        .rules
        .iter()
        .find(|r| r.id == "web-goes-through-the-api")
        .expect("the rule is reported");
    assert_eq!(rule.verdict, Outcome::NotExcluded, "{rule:#?}");
    assert_eq!(rule.reasons, vec!["unplaced_calls"]);
    assert_eq!(rule.possible_total, 1);
    assert_eq!(v.verdict, Outcome::NotExcluded);
}

#[test]
fn an_element_that_owns_no_file_keeps_its_rules_open() {
    let declared = SHOP.replace("paths = [\"web/**\"]", "paths = [\"frontend/**\"]");
    let web = ("web/page.py", "\ndef render_page():\n    return 1\n");
    let v = verdict(&[STORE, API, web], &declared, Format::Toml);
    let rule = v
        .rules
        .iter()
        .find(|r| r.id == "web-goes-through-the-api")
        .expect("the rule is reported");
    assert_eq!(rule.verdict, Outcome::NotExcluded);
    assert!(rule.reasons.contains(&"empty_element"));
    assert!(v
        .warnings
        .iter()
        .any(|w| w.code == "empty_element" && w.element == "web"));
    assert_eq!(v.unassigned_files, 1);
}

#[test]
fn under_a_whitelist_every_undeclared_dependency_is_a_violation() {
    let declared = "version = 1\n[[container]]\nname = \"web\"\npaths = [\"web/**\"]\n[[container]]\nname = \"api\"\npaths = [\"api/**\"]\n[policy]\nunruled = \"forbid\"\n";
    let web = (
        "web/page.py",
        "\nfrom api.store.orders import load_orders\n\ndef render_page():\n    return load_orders()\n",
    );
    let v = verdict(&[STORE, web], declared, Format::Toml);
    let rule = v
        .rules
        .iter()
        .find(|r| r.id == "unruled")
        .expect("the whitelist rule");
    assert_eq!(rule.verdict, Outcome::Violated);
    assert_eq!(v.unruled.len(), 1);
    assert_eq!(
        (v.unruled[0].from.as_str(), v.unruled[0].to.as_str()),
        ("web", "api")
    );
}

#[test]
fn the_same_decision_drawn_in_mermaid_finds_the_same_call() {
    let declared = "C4Container\nContainer(web, \"Web\")\nContainer_Boundary(api, \"API\") {\n  Component(store, \"Store\")\n}\nRel(web, store, \"reads\", $tags=\"forbidden\")\n%% muundo web paths web/**\n%% muundo api paths api/**\n%% muundo store paths api/store/**\n";
    let web = (
        "web/page.py",
        "\nfrom api.store.orders import load_orders\n\ndef render_page():\n    return load_orders()\n",
    );
    let v = verdict(&[STORE, API, web], declared, Format::Mermaid);
    assert_eq!(v.verdict, Outcome::Violated);
    assert_eq!(v.rules[0].id, "web -> store");
}

#[test]
fn two_owners_for_one_file_are_refused() {
    let declared = "version = 1\n[[container]]\nname = \"a\"\npaths = [\"src/**\"]\n[[container]]\nname = \"b\"\npaths = [\"src/*.py\"]\n";
    let dir = scratch();
    std::fs::create_dir_all(dir.join("src")).expect("dirs");
    std::fs::write(dir.join("src/x.py"), "\ndef f():\n    pass\n").expect("write");
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    let _ = std::fs::remove_dir_all(&dir);
    let declaration = architecture::read(declared, Format::Toml).expect("reads");
    let problems = check::check(&report, &declaration).expect_err("refused");
    assert_eq!(problems[0].code, "ambiguous_owner");
}

#[test]
fn a_report_made_without_contracts_cannot_hold_a_database_rule() {
    let dir = scratch();
    for (path, source) in [STORE, API] {
        let at = dir.join(path);
        std::fs::create_dir_all(at.parent().expect("parent")).expect("dirs");
        std::fs::write(at, source).expect("write");
    }
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    let _ = std::fs::remove_dir_all(&dir);
    let declaration = architecture::read(SHOP, Format::Toml).expect("reads");
    let v = check::check(&report, &declaration).expect("runs");
    let rule = v
        .rules
        .iter()
        .find(|r| r.id == "only-the-store-touches-the-database")
        .expect("the rule is reported");
    assert_eq!(rule.verdict, Outcome::NotExcluded);
    assert!(rule.reasons.contains(&"contracts_not_extracted"));
}

#[test]
fn a_function_handed_down_is_the_dependency_of_whoever_handed_it() {
    // The web layer passes its own callback to the store; the store calls
    // it. The source dependency is web -> store, which the rule allows.
    let declared = "version = 1\n[[container]]\nname = \"web\"\npaths = [\"web/**\"]\n[[container]]\nname = \"store\"\npaths = [\"store/**\"]\n[[rule]]\nfrom = \"store\"\nto = \"web\"\nallowed = false\n";
    let store = ("store/run.py", "\ndef run(on_done):\n    on_done()\n");
    let web = (
        "web/page.py",
        "\nfrom store.run import run\n\ndef notify():\n    pass\n\ndef render():\n    run(notify)\n",
    );
    let v = verdict(&[store, web], declared, Format::Toml);
    assert_eq!(v.rules[0].violations_total, 0, "{:#?}", v.rules[0]);
}

#[test]
fn the_most_precise_pattern_owns_a_file() {
    // "The framework is everything but its SaaS layer", written the way a
    // person writes it: one broad pattern, one narrow one.
    let declared = "version: 1\ncontainers:\n  - name: framework\n    paths: [\"lib/**\"]\n  - name: saas\n    paths: [\"lib/saas/**\"]\nrules:\n  - { from: framework, to: saas, allowed: false }\n";
    let saas = ("lib/saas/billing.py", "\ndef charge():\n    pass\n");
    let core = (
        "lib/core.py",
        "\nfrom lib.saas.billing import charge\n\ndef run():\n    charge()\n",
    );
    let v = verdict(&[saas, core], declared, Format::Yaml);
    assert_eq!(v.rules[0].verdict, Outcome::Violated, "{v:#?}");
    assert!(v.rules[0]
        .violations
        .iter()
        .any(|e| e.file == "lib/core.py" && e.line == Some(5)));
}

/// A Python API, a TypeScript site, a TypeScript library the site uses and a
/// Rust extension the API loads.
const POLYGLOT: &str = r#"
version = 1

[[container]]
name = "api"
paths = ["api/**"]

[[container]]
name = "site"
paths = ["site/**"]

[[container]]
name = "ui"
paths = ["ui/**"]

[[container]]
name = "engine"
paths = ["engine/**"]

[[rule]]
id = "the-api-never-calls-the-site"
from = "api"
to = "site"
allowed = false

[[rule]]
id = "the-site-does-not-use-the-ui-kit"
from = "site"
to = "ui"
allowed = false

[[rule]]
id = "the-api-does-not-load-the-engine"
from = "api"
to = "engine"
allowed = false
"#;

/// The API's handler, calling methods on a parameter nothing types.
const HANDLER: (&str, &str) = (
    "api/handler.py",
    "\ndef handle(repo):\n    repo.render_page()\n    return repo.score()\n",
);

/// The site's page, with a function of the name the handler calls.
const PAGE: (&str, &str) = (
    "site/page.ts",
    "\nexport function render_page(): string {\n  return 'page';\n}\n",
);

/// The UI kit.
const BUTTON: (&str, &str) = (
    "ui/button.ts",
    "\nexport function button(): string {\n  return 'button';\n}\n",
);

/// The engine, with a function of the other name the handler calls.
const ENGINE: (&str, &str) = ("engine/src/lib.rs", "\npub fn score() -> u32 {\n    1\n}\n");

/// The rule of that name.
fn rule<'v>(v: &'v Verdict, id: &str) -> &'v check::RuleVerdict {
    v.rules
        .iter()
        .find(|r| r.id == id)
        .unwrap_or_else(|| panic!("{id} is reported"))
}

#[test]
fn an_unplaced_call_cannot_land_in_a_language_it_cannot_call() {
    let v = verdict(&[HANDLER, PAGE, BUTTON, ENGINE], POLYGLOT, Format::Toml);
    // Python cannot call a TypeScript function, whatever its name.
    let site = rule(&v, "the-api-never-calls-the-site");
    assert_eq!(site.verdict, Outcome::Held, "{site:#?}");
    assert_eq!(site.possible_total, 0);
    // It can call native code, through an extension module.
    let engine = rule(&v, "the-api-does-not-load-the-engine");
    assert_eq!(engine.verdict, Outcome::NotExcluded, "{engine:#?}");
    assert_eq!(engine.reasons, vec!["unplaced_calls"]);
    assert_eq!(engine.possible_total, 1);
}

#[test]
fn a_file_read_around_a_syntax_error_keeps_open_only_the_rules_it_bears_on() {
    let broken = (
        "site/broken.ts",
        "\nexport function broken(): string {\n  const = ;\n  return 'x';\n}\n",
    );
    let v = verdict(
        &[HANDLER, PAGE, BUTTON, ENGINE, broken],
        POLYGLOT,
        Format::Toml,
    );
    // The site may call the UI kit from what was not read.
    let ui = rule(&v, "the-site-does-not-use-the-ui-kit");
    assert_eq!(ui.verdict, Outcome::NotExcluded, "{ui:#?}");
    assert_eq!(ui.reasons, vec!["analysis_partial"]);
    // The Python API cannot call into it, so the rule still holds.
    let site = rule(&v, "the-api-never-calls-the-site");
    assert_eq!(site.verdict, Outcome::Held, "{site:#?}");
    assert!(!v.report.complete);
}
