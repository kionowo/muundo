//! A program built on the command line: a language of its own, a global
//! argument, a check before the engine, a field in `info`, a hidden
//! subcommand, and its name in every report.
//!
//! `harness = false`: this binary is both the tests and the program they run.
//! Started with `PROGRAM_UNDER_TEST` set, it is the program — `run_with`
//! reads its arguments and leaves with its exit code; started without, it runs
//! every test below against copies of itself, one process per command, since
//! a program registers its languages once per process.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use muundo_cli::{Invocation, Program, Refused};
use muundo_core::languages::{
    self, entity, qualified_name, ExtractInput, FileFacts, LanguageModule,
};
use muundo_core::{AnalysisReport, AnalyzeOptions, EntityKind};

/// The program's language: Python's grammar under another name and `.tlx`,
/// with a `*` line written as a comment before the grammar reads it.
struct Pretend;

impl LanguageModule for Pretend {
    fn name(&self) -> &'static str {
        "testlang"
    }
    fn extensions(&self) -> &'static [&'static str] {
        &["tlx"]
    }
    fn grammar(&self) -> languages::tree_sitter::Language {
        tree_sitter_python::LANGUAGE.into()
    }
    fn version(&self) -> &'static str {
        "1.0.0+test"
    }
    fn grammar_version(&self) -> &'static str {
        "0.0.0-test"
    }
    fn extract(&self, input: &ExtractInput<'_>, out: &mut FileFacts) {
        let root = input.tree.root_node();
        let mut cursor = root.walk();
        for node in root.children(&mut cursor) {
            if node.kind() != "function_definition" {
                continue;
            }
            let name = node.child_by_field_name("name").unwrap();
            let name = input.source[name.byte_range()].to_string();
            let qname = qualified_name(input.file_path, None, &name);
            out.entities.push(entity(
                name,
                qname,
                EntityKind::Function,
                input.file_path,
                node,
                input.original,
            ));
        }
    }
    fn prepare(&self, source: &str, _file_path: &str) -> Option<String> {
        let written = source
            .split_inclusive('\n')
            .map(|line| match line.strip_prefix('*') {
                Some(rest) => format!("#{rest}"),
                None => line.to_string(),
            })
            .collect();
        Some(written)
    }
}

/// The licence gate: a tree holding `testlang` files, read by a command that
/// analyses it, needs `--licence`. It walks the tree the way the engine will —
/// which it can only do because the languages are registered by now.
fn licence_gate(invocation: &mut Invocation<'_>) -> Result<(), Refused> {
    let licence = invocation.matches.get_one::<String>("licence").cloned();
    if let Some(licence) = &licence {
        invocation.record("application", format!("licensed by {licence}"));
    }
    let Some(root) = invocation.root.clone() else {
        return Ok(());
    };
    if invocation.command != "analyze" || licence.is_some() {
        return Ok(());
    }
    let files = muundo_core::discover_source_files(&AnalyzeOptions {
        root,
        languages: invocation.languages.clone(),
        ..AnalyzeOptions::default()
    })
    .map_err(|e| Refused::new("discovery_failed", e.to_string()))?
    .files;
    let paid = files.iter().filter(|f| f.ends_with(".tlx")).count();
    if paid == 0 {
        return Ok(());
    }
    Err(Refused::new(
        "licence_missing",
        format!("{paid} testlang file(s) need a licence"),
    )
    .with_exit_code(5))
}

/// What `info` adds: the licence it was given.
fn licence_info(matches: &clap::ArgMatches) -> serde_json::Map<String, serde_json::Value> {
    let mut fields = serde_json::Map::new();
    let path = matches.get_one::<String>("licence").cloned();
    fields.insert("licence".into(), serde_json::json!({ "path": path }));
    // `muundo` writes `name` itself; this one is ignored.
    fields.insert("name".into(), serde_json::json!("overridden"));
    fields
}

/// The added subcommand: print the licence it was given.
fn show_licence(matches: &clap::ArgMatches) -> i32 {
    let path = matches.get_one::<String>("licence").cloned();
    println!(
        "{}",
        serde_json::json!({ "ok": true, "data": { "path": path } })
    );
    0
}

/// Run as the program.
fn run_program() {
    muundo_cli::run_with(
        Program::new("pretend-pro", "9.9.9")
            .language(Box::new(Pretend))
            .global_arg(clap::Arg::new("licence").long("licence").value_name("PATH"))
            .before_run(licence_gate)
            .info(licence_info)
            .hide("install")
            .hide("uninstall")
            .hide("no-such-subcommand")
            .command(clap::Command::new("licence"), show_licence),
    );
}

fn main() {
    match std::env::var("PROGRAM_UNDER_TEST").as_deref() {
        Ok("program") => run_program(),
        Ok("read-first") => {
            // The trap: a check made BEFORE `run_with` reads the list of
            // languages while none is registered.
            let early = tree("read-first", &[("x.tlx", "def f():\n    pass\n")]);
            let _ = muundo_core::discover_source_files(&AnalyzeOptions {
                root: early,
                ..AnalyzeOptions::default()
            });
            run_program();
        }
        _ => run_tests(),
    }
}

/// Every test, in order; a failure panics and fails the binary.
fn run_tests() {
    let tests: [(&str, fn()); 8] = [
        (
            "the_global_argument_reaches_every_command",
            the_global_argument_reaches_every_command,
        ),
        (
            "the_check_refuses_before_the_engine_with_its_own_code",
            the_check_refuses_before_the_engine_with_its_own_code,
        ),
        (
            "a_json_request_meets_the_same_check",
            a_json_request_meets_the_same_check,
        ),
        (
            "a_check_made_before_run_with_is_refused_by_name",
            a_check_made_before_run_with_is_refused_by_name,
        ),
        (
            "info_carries_what_the_program_adds",
            info_carries_what_the_program_adds,
        ),
        (
            "a_hidden_subcommand_is_refused_as_unknown",
            a_hidden_subcommand_is_refused_as_unknown,
        ),
        (
            "every_report_names_the_program_and_its_id_does_not",
            every_report_names_the_program_and_its_id_does_not,
        ),
        (
            "plain_muundo_names_no_program",
            plain_muundo_names_no_program,
        ),
    ];
    for (name, test) in tests {
        test();
        println!("test {name} ... ok");
    }
    println!("test result: ok. {} passed", tests.len());
}

/// Run the program — `mode` `program`, or `read-first` — with `args`.
fn program(mode: &str, args: &[&str]) -> Output {
    Command::new(std::env::current_exe().unwrap())
        .env("PROGRAM_UNDER_TEST", mode)
        .args(args)
        .output()
        .expect("the program runs")
}

/// A fresh tree holding `files`, that belongs to exactly this call.
fn tree(tag: &str, files: &[(&str, &str)]) -> PathBuf {
    static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-cli-program-{tag}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    for (name, body) in files {
        std::fs::write(dir.join(name), body).unwrap();
    }
    dir
}

/// A tree with a `testlang` file and a Python one.
fn paid_tree(tag: &str) -> PathBuf {
    tree(
        tag,
        &[
            ("a.tlx", "def f():\n* a comment once rewritten\n    pass\n"),
            ("b.py", "def g():\n    pass\n"),
        ],
    )
}

/// The JSON a command printed on stdout.
fn stdout_json(output: &Output) -> serde_json::Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|e| {
        panic!(
            "stdout is JSON ({e}): {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

/// The refusal envelope a command printed on stderr.
fn stderr_json(output: &Output) -> serde_json::Value {
    serde_json::from_slice(&output.stderr).unwrap_or_else(|e| {
        panic!(
            "stderr is a refusal ({e}): {}",
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

/// The report an `analyze` printed.
fn report_of(output: &Output) -> AnalysisReport {
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_value(stdout_json(output)["data"].clone()).expect("a report")
}

fn root_arg(root: &Path) -> String {
    root.display().to_string()
}

fn the_global_argument_reaches_every_command() {
    let shown = program("program", &["licence", "--licence", "/keys/l.json"]);
    assert_eq!(shown.status.code(), Some(0));
    assert_eq!(stdout_json(&shown)["data"]["path"], "/keys/l.json");

    // Accepted by `muundo`'s own commands too, before or after the subcommand.
    let root = paid_tree("global");
    let root = root_arg(&root);
    for args in [
        vec![
            "analyze",
            "--root",
            &root,
            "--no-parse-cache",
            "--licence",
            "L",
        ],
        vec![
            "--licence",
            "L",
            "analyze",
            "--root",
            &root,
            "--no-parse-cache",
        ],
    ] {
        let report = report_of(&program("program", &args));
        assert!(
            report
                .entities
                .iter()
                .any(|e| e.qualified_name == "a.tlx::f"),
            "the module read its file"
        );
    }
}

fn the_check_refuses_before_the_engine_with_its_own_code() {
    let root = paid_tree("gate");
    let root = root_arg(&root);
    let refused = program("program", &["analyze", "--root", &root, "--no-parse-cache"]);
    assert_eq!(refused.status.code(), Some(5), "the program's exit code");
    assert!(refused.stdout.is_empty(), "no report is written");
    let envelope = stderr_json(&refused);
    assert_eq!(envelope["ok"], false);
    assert_eq!(envelope["reason"], "licence_missing");
    // The gate counted the module's file: the languages were registered
    // before it ran, not fixed empty by its walk.
    assert_eq!(envelope["error"], "1 testlang file(s) need a licence");

    // `--languages` leaving the paid language out passes the same gate.
    let free = program(
        "program",
        &[
            "analyze",
            "--root",
            &root,
            "--languages",
            "python",
            "--no-parse-cache",
        ],
    );
    let report = report_of(&free);
    assert!(report.entities.iter().all(|e| e.file_path == "b.py"));
}

fn a_json_request_meets_the_same_check() {
    let root = paid_tree("json");
    let request = root.join("request.json");
    std::fs::write(
        &request,
        serde_json::json!({ "command": "analyze", "root": root }).to_string(),
    )
    .unwrap();
    let request = root_arg(&request);
    let refused = program("program", &["--input", &request]);
    assert_eq!(refused.status.code(), Some(5));
    assert_eq!(stderr_json(&refused)["reason"], "licence_missing");
}

fn a_check_made_before_run_with_is_refused_by_name() {
    let refused = program("read-first", &["info"]);
    assert_eq!(refused.status.code(), Some(2));
    let envelope = stderr_json(&refused);
    assert_eq!(envelope["reason"], "invalid_configuration");
    let message = envelope["error"].as_str().unwrap();
    assert!(message.contains("Program::before_run"), "{message}");
}

fn info_carries_what_the_program_adds() {
    let info = program("program", &["info", "--licence", "/keys/l.json"]);
    assert_eq!(info.status.code(), Some(0));
    let data = &stdout_json(&info)["data"];
    assert_eq!(data["name"], "pretend-pro", "muundo's own key is kept");
    assert_eq!(data["version"], "9.9.9");
    assert_eq!(data["licence"]["path"], "/keys/l.json");
    assert_eq!(data["language_modules"]["testlang"], "1.0.0+test");
}

fn a_hidden_subcommand_is_refused_as_unknown() {
    let refused = program("program", &["install", "claude", "--dry-run"]);
    assert_eq!(refused.status.code(), Some(2));
    let said = String::from_utf8_lossy(&refused.stderr);
    assert!(said.contains("unrecognized subcommand 'install'"), "{said}");
    let help = program("program", &["--help"]);
    let help = String::from_utf8_lossy(&help.stdout);
    assert!(!help.contains("install"), "{help}");
    assert!(
        help.contains("licence") && help.contains("analyze"),
        "{help}"
    );
}

fn every_report_names_the_program_and_its_id_does_not() {
    let root = paid_tree("report");
    let root = root_arg(&root);
    let report = report_of(&program(
        "program",
        &[
            "analyze",
            "--root",
            &root,
            "--no-parse-cache",
            "--licence",
            "L",
        ],
    ));
    let named = report
        .analyzer_provenance
        .program
        .clone()
        .expect("the report names the program");
    assert_eq!(
        (named.name.as_str(), named.version.as_str()),
        ("pretend-pro", "9.9.9")
    );
    assert_eq!(named.details["application"], "licensed by L");

    let mut unnamed = report.clone();
    unnamed.analyzer_provenance.program = None;
    assert_eq!(
        report.snapshot_id.as_deref(),
        Some(muundo_core::snapshot::snapshot_id(&unnamed).as_str()),
        "the program is not an input of the analysis",
    );
}

fn plain_muundo_names_no_program() {
    let root = tree("plain", &[("b.py", "def g():\n    pass\n")]);
    let output = Command::new(env!("CARGO_BIN_EXE_muundo"))
        .args(["analyze", "--root", &root_arg(&root), "--no-parse-cache"])
        .output()
        .expect("muundo runs");
    assert_eq!(output.status.code(), Some(0));
    let provenance = &stdout_json(&output)["data"]["analyzer_provenance"];
    assert!(provenance.get("program").is_none(), "{provenance}");
    let info = Command::new(env!("CARGO_BIN_EXE_muundo"))
        .arg("info")
        .output()
        .expect("muundo runs");
    let data = &stdout_json(&info)["data"];
    assert_eq!(data["name"], "muundo");
    assert!(data.get("licence").is_none());
}
