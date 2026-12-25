//! A throwaway directory must belong to exactly one call.
//!
//! Two tests once chose the same label for their temp directory. The helper
//! built the path from that label and the process id, so both got the same
//! directory — and the helper deletes it when it is done. The loser of the
//! race analysed a directory the winner had just removed, and reported
//! `Cannot resolve root path`, inside a test whose subject is C++ namespaces.
//! It failed roughly once in ten and passed the other nine times, which is the
//! worst shape a failure can have: it looks like the analyser is wrong.
//!
//! The three rules below are what makes the label a label again. They are
//! checked against the source because nothing in the type system says a
//! directory name has to be unique.
//!
//! Benchmarks are not scanned: criterion runs them one at a time, in one
//! process, so their fixed names cannot race.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

/// Every Rust source file under `dir`, recursively.
fn sources(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let p = e.path();
        if p.is_dir() {
            sources(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs")
            // This file names the pattern it looks for, in a string. Scanning
            // itself would report its own detector as a fault.
            && p.file_name() != Some(std::ffi::OsStr::new("temp_dir_names_are_unique.rs"))
        {
            out.push(p);
        }
    }
}

/// The `temp_dir().join(` sites in one crate, as (file, line, literal, window).
fn sites(root: &Path, dirs: &[&str]) -> Vec<(String, usize, String, String)> {
    let mut files = Vec::new();
    for d in dirs {
        sources(&root.join(d), &mut files);
    }
    files.sort();
    let mut out = Vec::new();
    for f in files {
        let text = fs::read_to_string(&f).unwrap_or_default();
        let mut from = 0usize;
        while let Some(rel) = text[from..].find("temp_dir()") {
            let at = from + rel;
            from = at + 10;
            let after = &text[at..(at + 40).min(text.len())];
            // `.join(` may be on the next line; a bare `temp_dir()` used as a
            // value (not to build a directory) is not our business.
            if !after
                .replace([' ', '\n'], "")
                .starts_with("temp_dir().join(")
            {
                continue;
            }
            let window = text[at..(at + 320).min(text.len())].to_string();
            let literal = window
                .split_once('"')
                .and_then(|(_, r)| r.split_once('"'))
                .map(|(l, _)| l.to_string())
                .unwrap_or_default();
            let line = text[..at].matches('\n').count() + 1;
            out.push((f.display().to_string(), line, literal, window));
        }
    }
    out
}

#[test]
fn a_throwaway_directory_belongs_to_exactly_one_call() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    // One entry per test binary: names only collide inside a binary, because
    // that is the unit cargo runs threads in.
    let crates: [(&str, &[&str]); 2] = [
        ("muundo-core", &["core/src", "core/tests"]),
        ("muundo-cli", &["cli/src", "cli/tests"]),
    ];

    let mut faults = Vec::new();
    for (name, dirs) in crates {
        let found = sites(root, dirs);
        assert!(
            found.len() > 5,
            "{name}: the scan found {} sites — it is looking in the wrong place",
            found.len()
        );

        let mut by_literal: HashMap<&str, Vec<(&str, usize)>> = HashMap::new();
        for (file, line, literal, window) in &found {
            // 1. Two processes must not share a directory. Without this a
            //    second `cargo test` — or the mutation sweep, which runs many —
            //    deletes the directory the first one is reading.
            if !window.contains("process::id()") {
                faults.push(format!("{file}:{line} — the name carries no process id"));
            }
            // 2. A name built from an argument is a label the caller chose, and
            //    two callers may choose the same one. Only a counter makes it
            //    this call's own.
            let parameterised =
                literal.contains("{name}") || literal.contains("{tag}") || literal.contains("{n}");
            if parameterised && !window.contains("fetch_add") {
                faults.push(format!(
                    "{file}:{line} — `{literal}` is built from an argument and has no counter"
                ));
            }
            // 3. Two call sites must not spell the same fixed name. `line!()`
            //    already makes a site unique, so it is excused.
            if !parameterised && !window.contains("line!()") {
                by_literal.entry(literal).or_default().push((file, *line));
            }
        }
        for (literal, at) in by_literal {
            if at.len() > 1 {
                let where_ = at
                    .iter()
                    .map(|(f, l)| format!("{f}:{l}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                faults.push(format!("{name}: `{literal}` is used by {where_}"));
            }
        }
    }

    assert!(
        faults.is_empty(),
        "a temp directory can be shared by two calls:\n  {}",
        faults.join("\n  ")
    );
}
