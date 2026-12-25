//! The published language list has to be the list the build accepts.
//!
//! `README.md` claimed "Twelve grammars" and named twelve, while
//! `Language::supported_names()` returns thirteen — `typescript` and `tsx` are
//! separate tree-sitter grammars and the README named only one of them. A count
//! is the kind of claim a reader checks, and it was wrong.
//!
//! This test reads the published documents and requires every accepted name to
//! be accounted for. It deliberately does not parse prose: it looks for the
//! name, spelled the way a reader meets it, so the sentence around it stays
//! free to be rewritten.

use muundo_core::Language;

/// The documents that state the list. Paths are relative to this package.
const PUBLISHED: &[&str] = &["../README.md", "../docs/REFERENCE.md"];

/// Spelled-out counts. The documents write the number in words.
const WORDS: &[&str] = &[
    "zero",
    "one",
    "two",
    "three",
    "four",
    "five",
    "six",
    "seven",
    "eight",
    "nine",
    "ten",
    "eleven",
    "twelve",
    "thirteen",
    "fourteen",
    "fifteen",
    "sixteen",
    "seventeen",
    "eighteen",
    "nineteen",
    "twenty",
];

/// How a grammar name is spelled for a reader, where that differs from the
/// identifier the API accepts.
fn prose_spelling(name: &str) -> &'static str {
    match name {
        "csharp" => "C#",
        "cpp" => "C++",
        "javascript" => "JavaScript",
        "typescript" => "TypeScript",
        "tsx" => "TSX",
        _ => "",
    }
}

fn published() -> Vec<(&'static str, String)> {
    PUBLISHED
        .iter()
        .map(|p| {
            let text = std::fs::read_to_string(p).unwrap_or_else(|e| panic!("{p}: {e}"));
            (*p, text)
        })
        .collect()
}

#[test]
fn every_accepted_language_is_named_in_the_published_documents() {
    let accepted = Language::supported_names();
    assert!(
        !accepted.is_empty(),
        "no languages at all — check the parser"
    );

    for (path, text) in published() {
        let lower = text.to_lowercase();
        for name in &accepted {
            let prose = prose_spelling(name);
            let found =
                lower.contains(&name.to_lowercase()) || (!prose.is_empty() && text.contains(prose));
            assert!(
                found,
                "{path} does not name the `{name}` grammar, which this build \
                 accepts. Either add it or stop accepting it — a reader who \
                 counts the list must get the right number."
            );
        }
    }
}

#[test]
fn no_document_claims_a_grammar_count_that_is_wrong() {
    let n = Language::supported_names().len();
    let correct = WORDS.get(n).copied().unwrap_or("");
    assert!(!correct.is_empty(), "{n} grammars — extend WORDS");

    for (path, text) in published() {
        let lower = text.to_lowercase();
        for (i, word) in WORDS.iter().enumerate() {
            if i == n {
                continue;
            }
            for claim in [
                format!("{word} tree-sitter grammar"),
                format!("{word} grammar"),
            ] {
                assert!(
                    !lower.contains(&claim),
                    "{path} says \"{claim}\" and this build has {n}. \
                     The right word is \"{correct}\"."
                );
            }
        }
    }
}

/// The tests above are useless unless CI runs them when a document changes.
///
/// It did not. `rust-tests.yml` triggered on `**/*.rs`, manifests and the
/// Dockerfile — nothing that a README edit touches — so the guard on the
/// published language list never ran for the one kind of change it exists to
/// catch: someone editing the count in the document. Adding the two paths to
/// the workflow fixes that once; this test is what stops them drifting apart
/// again, because a new published document added to `PUBLISHED` is invisible to
/// CI until its path is in the trigger list too.
///
/// Only the `on:` block is read. The workflow also names these documents in a
/// job that decides whether a change is documents-only, and counting those
/// mentions would let a path in one trigger and not the other look correct.
#[test]
fn every_published_document_triggers_this_workflow() {
    const WORKFLOW: &str = "../.github/workflows/rust-tests.yml";
    let yaml =
        std::fs::read_to_string(WORKFLOW).unwrap_or_else(|e| panic!("cannot read {WORKFLOW}: {e}"));
    // Line endings, removed before anything is searched for. The markers below
    // are anchored on `\n`, and a Windows checkout hands this file back with
    // `\r\n` — so `find("\non:\n")` matched nothing and the test failed with
    // "has no `on:` block" about a file whose second line is `on:`. The
    // workflow's content is identical either way; only the bytes differ.
    let yaml = yaml.replace("\r\n", "\n");

    // The triggers: everything between `on:` and the first job.
    let start = yaml
        .find("\non:\n")
        .unwrap_or_else(|| panic!("{WORKFLOW} has no `on:` block"));
    let end = yaml
        .find("\njobs:\n")
        .unwrap_or_else(|| panic!("{WORKFLOW} has no `jobs:` block"));
    assert!(start < end, "`on:` must come before `jobs:` in {WORKFLOW}");
    let triggers = &yaml[start..end];

    // `push:` and `pull_request:` each carry their own list, and a path in one
    // but not the other leaves half the changes unchecked.
    let filters = triggers.matches("paths:").count();
    assert!(
        filters >= 2,
        "expected a path filter under both `push:` and `pull_request:`, found {filters}",
    );

    for doc in PUBLISHED {
        // `PUBLISHED` is relative to this package (`../README.md`); the
        // workflow's paths are relative to the repository root.
        let from_repo_root = doc.trim_start_matches("../");
        let entry = format!("\"{from_repo_root}\"");
        let occurrences = triggers.matches(entry.as_str()).count();
        assert_eq!(
            occurrences, filters,
            "{from_repo_root} is checked by this test file but appears {occurrences} \
             time(s) in the `on:` block of {WORKFLOW}, which has {filters} path \
             filter(s). A document CI never runs for is a guard that does not guard.",
        );
    }
}

/// Every document ANY test reads triggers CI, and the README-only fast path
/// skips nothing.
///
/// The test above covers this file's two documents and nothing else. Nine more
/// tests read `docs/REFERENCE.md` — refusal codes, limits, skip reasons, the
/// discovery rule — and two read `docs/DESIGN-DECISIONS.md`. The workflow's
/// fast path sent a REFERENCE.md edit to this file alone, and DESIGN-DECISIONS.md
/// was not a trigger at all: an edit to either could merge with the tests that
/// read it never run.
///
/// The documents are found by scanning the sources, not listed here, because a
/// hand-kept list is how the gap opened. What counts as a read is a string
/// literal naming `docs/<name>.md`, or `../README.md`. A bare `"README.md"` is
/// left out: it names a file inside whatever directory is being joined, and the
/// analyzer's discovery test writes one into a fixture tree.
#[test]
fn every_document_a_test_reads_triggers_the_suite() {
    const WORKFLOW: &str = "../.github/workflows/rust-tests.yml";
    const THIS_FILE: &str = "../core/tests/suite/documented_languages.rs";
    let yaml = std::fs::read_to_string(WORKFLOW)
        .unwrap_or_else(|e| panic!("cannot read {WORKFLOW}: {e}"))
        .replace("\r\n", "\n");

    // document (from the repository root) -> the files that read it
    let mut readers: std::collections::BTreeMap<String, Vec<String>> = Default::default();
    for crate_dir in ["../core", "../cli", "../server", "../python"] {
        let mut files = Vec::new();
        rust_files(std::path::Path::new(crate_dir), &mut files);
        for file in files {
            // A fixture that is not UTF-8 reads no document.
            let text = std::fs::read_to_string(&file).unwrap_or_default();
            let name = file.to_string_lossy().replace('\\', "/");
            for doc in documents_named_in(&text) {
                readers.entry(doc).or_default().push(name.clone());
            }
        }
    }
    // A scanner that finds nothing would pass everything below.
    for expected in ["README.md", "docs/REFERENCE.md"] {
        assert!(
            readers.contains_key(expected),
            "the scan found no reader of {expected}, which this file reads — \
             the scan is broken: {readers:?}",
        );
    }

    let start = yaml.find("\non:\n").expect("an `on:` block");
    let end = yaml.find("\njobs:\n").expect("a `jobs:` block");
    let triggers = &yaml[start..end];
    let filters = triggers.matches("paths:").count();
    assert!(
        filters >= 2,
        "expected `paths:` under push and pull_request"
    );
    for (doc, by) in &readers {
        let occurrences = triggers.matches(format!("\"{doc}\"").as_str()).count();
        assert_eq!(
            occurrences, filters,
            "{doc} is read by {by:?} but appears {occurrences} time(s) in the \
             `on:` block of {WORKFLOW}, which has {filters} path filter(s). An \
             edit to it alone would run none of those tests.",
        );
    }

    // The fast path: `docs_only='^…$'` in the `changed` job.
    let line = yaml
        .lines()
        .find(|l| l.trim_start().starts_with("docs_only='"))
        .unwrap_or_else(|| panic!("{WORKFLOW} has no `docs_only='…'` line"));
    let pattern = line
        .trim()
        .trim_start_matches("docs_only='")
        .trim_end_matches('\'');
    let inner = pattern
        .strip_prefix('^')
        .and_then(|p| p.strip_suffix('$'))
        .unwrap_or_else(|| panic!("docs_only must be anchored `^…$`: {pattern}"));
    let inner = inner
        .strip_prefix('(')
        .and_then(|p| p.strip_suffix(')'))
        .unwrap_or(inner);
    for alternative in inner.split('|') {
        let path = alternative.replace("\\.", ".");
        assert!(
            !path.contains(['*', '+', '?', '[', '(', '\\']),
            "docs_only holds more than literal paths ({pattern}); this test \
             only understands `^(a|b)$` — extend it before widening the pattern",
        );
        let others: Vec<&String> = readers
            .get(&path)
            .map(|by| by.iter().filter(|f| f.as_str() != THIS_FILE).collect())
            .unwrap_or_default();
        assert!(
            others.is_empty(),
            "{path} takes the workflow's fast path, which runs only this file, \
             but it is also read by {others:?}. Drop it from `docs_only` in \
             {WORKFLOW} so an edit to it runs the suite.",
        );
    }
}

/// Every `.rs` file under `dir`, skipping build output.
fn rust_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if entry.file_name() != "target" {
                rust_files(&path, out);
            }
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// The documents a source file names in a string literal, as paths from the
/// repository root. Deliberately crude — text between two quotes on one line —
/// because the shapes in use are all plain literals: a `const` list, a
/// `join("../docs/…")`, a `join("docs/…")` off the workspace root.
fn documents_named_in(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    for line in text.lines() {
        for literal in line.split('"').skip(1).step_by(2) {
            let from_root = literal.trim_start_matches("../");
            let climbed = from_root.len() < literal.len();
            let is_doc = from_root
                .strip_prefix("docs/")
                .and_then(|rest| rest.strip_suffix(".md"))
                .is_some_and(|name| {
                    !name.is_empty()
                        && name
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
                });
            if is_doc || (climbed && from_root == "README.md") {
                found.push(from_root.to_string());
            }
        }
    }
    found
}

/// `.h` belongs to the language its CONTENT says, and the filter is applied to
/// that answer.
///
/// C and C++ share the extension, and the table has to give it one language, so
/// it gives it C. `--languages cpp` then discovered no `.h` at all: a C++
/// project whose headers are named that way was analysed without its
/// declarations, and the report said nothing about the files it never walked.
/// Widening discovery alone would be the same defect facing the other way — a
/// `--languages c` run carrying C++ headers — so the filter is asked again,
/// after the parse, of the language that came out.
#[test]
fn an_ambiguous_header_lands_in_the_run_its_content_belongs_to() {
    use muundo_core::{analyze, AnalyzeOptions};

    let dir = std::env::temp_dir().join(format!(
        "muundo-ambiguous-h-{}-{}",
        std::process::id(),
        line!()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    // C++ by construction: `namespace` and a class with an inline method are
    // not valid C.
    std::fs::write(
        dir.join("widget.h"),
        "#pragma once\nnamespace app {\nclass Widget {\npublic:\n  int size() const { return 1; }\n};\n}\n",
    )
    .unwrap();
    // C by construction: a plain declaration.
    std::fs::write(
        dir.join("plain.h"),
        "#pragma once\nint plain_add(int a, int b);\n",
    )
    .unwrap();

    let files_under = |language: &str| -> Vec<String> {
        let report = analyze(&AnalyzeOptions {
            root: dir.clone(),
            languages: vec![language.to_string()],
            ..AnalyzeOptions::default()
        })
        .expect("analysis succeeds");
        let mut files: Vec<String> = report.file_hashes.keys().cloned().collect();
        files.sort();
        files
    };

    assert_eq!(
        files_under("cpp"),
        vec!["widget.h".to_string()],
        "a C++ header must be IN a C++ run — it used to be discovered by neither",
    );
    assert_eq!(
        files_under("c"),
        vec!["plain.h".to_string()],
        "and OUT of a C run, which widening discovery alone would have broken",
    );
    // Every accepted spelling of the language answers the same way — the rule
    // is about the LANGUAGE, not about the token that named it.
    assert_eq!(files_under("hpp"), vec!["widget.h".to_string()]);
    assert_eq!(files_under("cc"), vec!["widget.h".to_string()]);

    let _ = std::fs::remove_dir_all(&dir);
}

/// A report of a real Rust tree passes muundo's own verification.
///
/// It did not. Every extractor took the callee from the source text of the
/// expression being called, so a method chain arrived as a paragraph of code in
/// a field that names things — 13 % of the edges of a real tree — and a chain
/// that merely mentions `::` was read by the qualified-name rule as
/// `<file>::<name>`. `verify` then demanded a file called `qn.split("` and
/// refused the report: `analyze` produced documents its own `verify` would not
/// accept, on any Rust project.
///
/// The fixture is small and the shapes are the ones that broke it.
#[test]
fn a_rust_tree_with_method_chains_verifies_against_itself() {
    use muundo_core::{analyze, AnalyzeOptions};

    let dir = std::env::temp_dir().join(format!(
        "muundo-selfverify-{}-{}",
        std::process::id(),
        line!()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("m.rs"),
        r##"
use std::path::PathBuf;

pub fn names(v: Vec<String>) -> Vec<String> {
    v.iter()
        .map(|s| s.trim().to_string())
        .collect()
}

pub fn qualified(qn: &str) -> Option<&str> {
    qn.split("::").nth(1)
}

pub fn typed(raw: &str) -> Option<u64> {
    raw.trim_matches('"').parse::<u64>().ok()
}

pub fn where_to(name: &str) -> PathBuf {
    PathBuf::from("/tmp").join(name)
}
"##,
    )
    .unwrap();

    let report = analyze(&AnalyzeOptions {
        root: dir.clone(),
        ..AnalyzeOptions::default()
    })
    .expect("analysis succeeds");

    // Every callee is a NAME: no newline, no bracket, no quote.
    for edge in &report.call_edges {
        assert!(
            !edge.callee.contains(['\n', '(', ')', '"']),
            "a callee must name something, not quote the source: {:?}",
            edge.callee,
        );
    }
    // The resolution that WAS possible is kept whole.
    assert!(
        report
            .call_edges
            .iter()
            .any(|e| e.callee == "std::path::PathBuf::from"),
        "a resolved qualified callee survives: {:?}",
        report
            .call_edges
            .iter()
            .map(|e| &e.callee)
            .collect::<Vec<_>>(),
    );
    // And the report is verifiable, which is the whole point.
    report
        .check_verifiable()
        .expect("muundo must be able to verify its own report of Rust code");

    let _ = std::fs::remove_dir_all(&dir);
}

/// A glob `use` must not turn a call into a piece of its own type argument.
///
/// The resolver reads a callee by cutting at its last `::` — scope in front,
/// name behind. On `serde_json::from_str::<crate::models::Report>` that cut
/// landed inside the type argument, so the name it looked for was `Report>`
/// and the scope `crate::models`; a glob `use` in the same file made that
/// scope resolvable, and the two were joined into `crate::models::Report>`.
///
/// The call to `from_str` was then absent from the graph — its fan-out gone,
/// its callee's fan-in short by one — and a node naming nothing stood where it
/// had been. Found on a real SDK, where seven such calls had been replaced.
#[test]
fn a_type_argument_never_becomes_the_name_of_the_call() {
    use muundo_core::{analyze, AnalyzeOptions};

    let dir =
        std::env::temp_dir().join(format!("muundo-typearg-{}-{}", std::process::id(), line!()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("lib.rs"),
        r#"
use crate::models::*;

pub mod models {
    pub struct Report;
}

pub fn read(text: &str) {
    let _ = serde_json::from_str::<crate::models::Report>(text);
}
"#,
    )
    .unwrap();

    let report = analyze(&AnalyzeOptions {
        root: dir.clone(),
        ..AnalyzeOptions::default()
    })
    .expect("analysis succeeds");

    let callees: Vec<&str> = report
        .call_edges
        .iter()
        .map(|e| e.callee.as_str())
        .collect();
    assert!(
        callees.contains(&"serde_json::from_str"),
        "the call that is written is the call that is recorded: {callees:?}",
    );
    assert!(
        !callees.iter().any(|c| c.contains('>')),
        "no callee is a fragment of a type argument: {callees:?}",
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// The caller of a call inside a method is that method.
///
/// A call edge joins to an entity by name, and every fan count, hotspot score
/// and reachability answer is computed over that join. Three separate pieces of
/// code decided what an enclosing function is called — one walking parents, one
/// naming a caller, one tracking scopes in a single pass for five languages —
/// and they disagreed about Go: the method was the entity
/// `file.go::Service::Do` while its own calls were filed under `file.go::Do`.
/// 108 edges in one real file named a caller that did not exist.
#[test]
fn every_call_names_a_caller_that_is_an_entity() {
    use muundo_core::{analyze, AnalyzeOptions};

    let dir = std::env::temp_dir().join(format!(
        "muundo-callerjoin-{}-{}",
        std::process::id(),
        line!()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("svc.go"),
        r#"package svc

import "strings"

type Service struct{ name string }

func (s *Service) Do() string {
	return strings.TrimSpace(s.name)
}

func Helper(v string) string {
	return strings.ToUpper(v)
}
"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("m.rs"),
        r#"pub struct Engine;

impl Engine {
    pub fn run(&self, v: &str) -> String {
        v.trim().to_string()
    }
}
"#,
    )
    .unwrap();

    let report = analyze(&AnalyzeOptions {
        root: dir.clone(),
        ..AnalyzeOptions::default()
    })
    .expect("analysis succeeds");

    let names: std::collections::HashSet<&str> = report
        .entities
        .iter()
        .map(|e| e.qualified_name.as_str())
        .collect();
    let orphans: Vec<&str> = report
        .call_edges
        .iter()
        .map(|e| e.caller.as_str())
        .filter(|c| !names.contains(c) && !c.ends_with("::<module>"))
        .collect();
    assert!(
        orphans.is_empty(),
        "a caller that is not an entity is an edge joined to nothing: {orphans:?}",
    );

    // And the method really does carry what it belongs to, in both languages.
    assert!(
        names.contains("svc.go::Service::Do"),
        "a Go receiver is the method's scope: {names:?}",
    );
    assert!(
        names.contains("m.rs::Engine::run"),
        "a Rust impl type is the method's scope: {names:?}",
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// A callable bound to a property is an entity, in JavaScript and TypeScript.
///
/// `handler: (v) => …` in an object literal and `onClick = () => …` on a class
/// are the ordinary shapes in this language, and call attribution already
/// NAMED them: a call inside one is filed under `file::Outer::handler`. Only
/// the entity was missing, so that name joined to nothing — no metric, no
/// hotspot, and a caller the graph could not resolve. 42 edges in one real
/// tree pointed at a caller that did not exist.
#[test]
fn a_callable_bound_to_a_property_is_an_entity() {
    use muundo_core::{analyze, AnalyzeOptions};

    let dir =
        std::env::temp_dir().join(format!("muundo-boundfn-{}-{}", std::process::id(), line!()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("a.ts"),
        r#"export const helper = (x: number) => x + 1;

export function build() {
  return {
    bound: (v: string) => helper(v.length),
  };
}

class Widget {
  onClick = (v: string) => helper(v.length);
}
"#,
    )
    .unwrap();

    let report = analyze(&AnalyzeOptions {
        root: dir.clone(),
        ..AnalyzeOptions::default()
    })
    .expect("analysis succeeds");

    let names: std::collections::HashSet<&str> = report
        .entities
        .iter()
        .map(|e| e.qualified_name.as_str())
        .collect();
    for expected in ["a.ts::build::bound", "a.ts::Widget::onClick"] {
        assert!(names.contains(expected), "{expected} is missing: {names:?}");
    }

    let orphans: Vec<&str> = report
        .call_edges
        .iter()
        .map(|e| e.caller.as_str())
        .filter(|c| !names.contains(c) && !c.ends_with("::<module>"))
        .collect();
    assert!(orphans.is_empty(), "callers with no entity: {orphans:?}");

    let _ = std::fs::remove_dir_all(&dir);
}

/// Two callables reached by different property paths are two entities.
///
/// An API client is written as one nested object — `{ tenants: { list: … },
/// workspaces: { list: … } }` — and naming a callable by its last key alone
/// made every `list` in it the same name. In one real console 20 qualified
/// names covered two or three different functions each, and
/// `metrics_by_entity` is keyed by that name, so one of them kept a row and
/// the rest had none.
#[test]
fn a_property_path_is_part_of_what_a_callable_is_called() {
    use muundo_core::{analyze, AnalyzeOptions};

    let dir = std::env::temp_dir().join(format!(
        "muundo-propertypath-{}-{}",
        std::process::id(),
        line!()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("api.ts"),
        r#"function request(u: string) { return u; }

export function createApiClient(prefix: string) {
  return {
    tenants: {
      list: () => request(`${prefix}/tenants`),
    },
    workspaces: {
      list: () => request(`${prefix}/workspaces`),
    },
  };
}
"#,
    )
    .unwrap();

    let report = analyze(&AnalyzeOptions {
        root: dir.clone(),
        ..AnalyzeOptions::default()
    })
    .expect("analysis succeeds");

    let names: std::collections::HashSet<&str> = report
        .entities
        .iter()
        .map(|e| e.qualified_name.as_str())
        .collect();
    for expected in [
        "api.ts::createApiClient::tenants::list",
        "api.ts::createApiClient::workspaces::list",
    ] {
        assert!(names.contains(expected), "{expected} is missing: {names:?}");
    }

    // The caller of each call is built from the same value, so the two agree.
    let orphans: Vec<&str> = report
        .call_edges
        .iter()
        .map(|e| e.caller.as_str())
        .filter(|c| !names.contains(c) && !c.ends_with("::<module>"))
        .collect();
    assert!(orphans.is_empty(), "callers with no entity: {orphans:?}");

    let _ = std::fs::remove_dir_all(&dir);
}
