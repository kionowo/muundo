//! `def_contains` must be filled by every language that has assignments.
//!
//! An unfilled field and an absent construct look identical — both are empty —
//! so the only way to tell them apart is to run one fixture through every
//! extractor and read what comes out. Every language here spells the same
//! function: a variable composed from a parameter, a local, and a member of the
//! receiver. Every one of them must report all three.
//!
//! The assertions are on the SHAPE, not on spellings. Naming conventions differ
//! per language and the fixtures follow each language's own, so requiring exact
//! strings would encode the fixture rather than the contract.

use std::path::Path;

use muundo_core::parser::parse_file;

/// Every fixture, and the member path its `cache_key` is built from.
const FIXTURES: &[(&str, &str)] = &[
    ("sample.py", "self.tenant_id"),
    ("sample.js", "this.tenantId"),
    ("sample.ts", "this.tenantId"),
    ("sample.rs", "self.tenant_id"),
    ("sample.go", "c.tenantID"),
    ("Sample.java", "this.tenantId"),
    ("sample.kt", "this.tenantId"),
    ("Sample.cs", "this.tenantId"),
    ("sample.c", "cfg->tenant_id"),
    ("sample.cpp", "this->tenant_id"),
    ("sample.adb", "Cfg.Tenant_Id"),
];

/// The chain for the composed variable, whatever the language spells it.
fn composed_chain(path: &Path) -> Vec<String> {
    let parsed = parse_file(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    for entity in &parsed.entities {
        let Some(features) = entity.body_features.as_ref() else {
            continue;
        };
        for chain in &features.use_def_chains {
            if chain.variable.to_lowercase().replace('_', "") == "cachekey" {
                return chain.def_contains.clone();
            }
        }
    }
    panic!("{}: no chain for the composed variable", path.display());
}

#[test]
fn every_language_records_what_a_variable_was_built_from() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/def_contains");
    // Every language is checked before anything fails. Stopping at the first
    // gap hides the other ten, which is the failure mode this fixture exists
    // to remove.
    let mut gaps: Vec<String> = Vec::new();

    for (file, member) in FIXTURES {
        let contains = composed_chain(&dir.join(file));
        let lowered: Vec<String> = contains.iter().map(|s| s.to_lowercase()).collect();
        let mut note = |what: &str| gaps.push(format!("{file}: {what}, got {contains:?}"));

        if contains.is_empty() {
            note("def_contains is empty — the extractor does not fill it");
            continue;
        }

        // The parameter and the local: two plain names, no member syntax.
        for name in ["methods", "parts"] {
            if !lowered.iter().any(|s| s.contains(name) && !s.contains('.')) {
                note(&format!("`{name}…` missing"));
            }
        }

        // The member access, kept whole beside its base.
        let base = member.split(['.', '-']).next().unwrap().to_lowercase();
        if !lowered.contains(&base) {
            note(&format!("the receiver `{base}` missing"));
        }
        if !lowered.iter().any(|s| s.contains('.') && s != &base) {
            note(
                "no full access path — only the base was recorded, so WHICH \
                 member is unanswerable",
            );
        }
    }

    assert!(gaps.is_empty(), "\n{}", gaps.join("\n"));
}

#[test]
fn a_value_built_from_nothing_reports_nothing() {
    // Empty means "not built from any identifier", not "unknown". A literal is
    // the clearest case, and it is what keeps an unfilled extractor from
    // hiding behind a plausible-looking blank. (Parameters never appear in
    // `use_def_chains` at all — see "Not folded into `use_def_chains`" in
    // DESIGN-DECISIONS.md.)
    let dir = std::env::temp_dir().join(format!(
        "muundo_def_contains_literal-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let file = dir.join("literal.py");
    std::fs::write(&file, "def f(n):\n    limit = 42\n    return limit + n\n").expect("write");

    let parsed = parse_file(&file).expect("parse");
    let chain = parsed
        .entities
        .iter()
        .filter_map(|e| e.body_features.as_ref())
        .flat_map(|f| &f.use_def_chains)
        .find(|c| c.variable == "limit")
        .expect("the local has a chain");

    assert!(
        chain.def_contains.is_empty(),
        "a literal names no input, got {:?}",
        chain.def_contains
    );
}
