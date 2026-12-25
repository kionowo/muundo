//! The published design record has to be checkable, or it rots.
//!
//! `docs/DESIGN-DECISIONS.md` is prose about deliberate choices, and prose
//! about a choice does not drift: a decision is a fact about what was decided,
//! and changing the decision changes the code and the sentence in the same
//! commit. What DOES drift is everything the prose says about the code around
//! the choice — a default value, an environment variable, the file a mechanism
//! lives in. Those are checked here, so the document cannot quietly describe a
//! program that no longer exists.
//!
//! The split is the point. A guard cannot tell whether "we decline to resolve
//! `node_modules`" is still true; a reader has to. It CAN tell that
//! `MUUNDO_MAX_FILE_SIZE` still exists and is still 2 MiB, and that is the half
//! that goes wrong silently.

use std::path::{Path, PathBuf};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("the crate sits inside the workspace")
        .to_path_buf()
}

fn decisions() -> String {
    std::fs::read_to_string(repo_root().join("docs/DESIGN-DECISIONS.md"))
        .expect("the published design record is beside this crate")
}

/// Every `.rs` file the document points at.
fn cited_paths(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for chunk in text.split('`').skip(1).step_by(2) {
        if chunk.ends_with(".rs") && chunk.contains('/') && !chunk.contains(' ') {
            out.push(chunk.to_string());
        }
    }
    out.sort();
    out.dedup();
    out
}

/// Every `MUUNDO_*` / `DEFAULT_*` name the document uses.
fn cited_names(text: &str, prefix: &str) -> Vec<String> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while let Some(at) = text[i..].find(prefix) {
        let start = i + at;
        let mut end = start;
        while end < bytes.len()
            && (bytes[end].is_ascii_uppercase()
                || bytes[end] == b'_'
                || bytes[end].is_ascii_digit())
        {
            end += 1;
        }
        out.push(text[start..end].to_string());
        i = end;
    }
    out.sort();
    out.dedup();
    out
}

/// Every line of Rust in the workspace, as one string. Reading the source is
/// what lets this check the SERVER's constants without depending on a binary
/// crate.
fn all_rust() -> String {
    fn walk(dir: &Path, out: &mut String) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                if let Ok(text) = std::fs::read_to_string(&path) {
                    out.push_str(&text);
                    out.push('\n');
                }
            }
        }
    }
    let mut out = String::new();
    for crate_dir in ["core/src", "cli/src", "server/src", "python/src"] {
        walk(&repo_root().join(crate_dir), &mut out);
    }
    out
}

/// `2 * 1024 * 1024` → 2097152. The only arithmetic a default is written with.
fn eval_const(expr: &str) -> Option<u64> {
    expr.split('*')
        .map(|part| part.trim().replace('_', "").parse::<u64>().ok())
        .try_fold(1u64, |acc, part| part.map(|p| acc * p))
}

/// The value of `const NAME: T = …;` as the source declares it.
fn constant(source: &str, name: &str) -> Option<u64> {
    let at = source.find(&format!("const {name}:"))?;
    let line = source[at..].lines().next()?;
    let rhs = line.split_once('=')?.1.trim().trim_end_matches(';');
    eval_const(rhs)
}

/// `2 MiB` → 2097152, `50 000` → 50000, `4 (concurrent …)` → 4.
fn published_value(cell: &str) -> Option<u64> {
    let cell = cell.trim();
    let number: String = cell
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == ' ' || *c == '\u{a0}')
        .filter(|c| c.is_ascii_digit())
        .collect();
    let n: u64 = number.parse().ok()?;
    Some(match () {
        _ if cell.contains("GiB") => n * 1024 * 1024 * 1024,
        _ if cell.contains("MiB") => n * 1024 * 1024,
        _ if cell.contains("KiB") => n * 1024,
        _ => n,
    })
}

#[test]
fn every_file_the_design_record_points_at_exists() {
    let text = decisions();
    let paths = cited_paths(&text);
    assert!(paths.len() >= 4, "the document names files: {paths:?}");
    for path in paths {
        // Written full (`core/src/parser/kotlin.rs`) or short (`parser/kotlin.rs`)
        // — both name one file, and a name that resolves under no crate root is
        // wrong either way.
        let found = repo_root().join(&path).exists()
            || ["core/src", "cli/src", "server/src", "python/src", "core"]
                .iter()
                .any(|root| repo_root().join(root).join(&path).exists());
        assert!(
            found,
            "the design record points at `{path}`, which does not exist — a mechanism \
             moved and the sentence explaining it stayed behind",
        );
    }
}

#[test]
fn every_name_the_design_record_uses_is_a_name_the_code_has() {
    let text = decisions();
    let source = all_rust();
    for env in cited_names(&text, "MUUNDO_") {
        assert!(
            source.contains(&format!("\"{env}\"")),
            "the design record documents `{env}`, which nothing reads: either the \
             setting is gone or it is spelled differently now",
        );
    }
    for konst in cited_names(&text, "DEFAULT_") {
        assert!(
            source.contains(&format!("const {konst}")),
            "the design record names the constant `{konst}`, which no longer exists",
        );
    }
}

/// The table of defaults says what an operator gets when they set nothing. It
/// is seven numbers copied from seven constants, and a copy is a thing that
/// drifts — silently, because a wrong default reads exactly like a right one.
#[test]
fn the_published_defaults_are_the_defaults_the_code_uses() {
    let text = decisions();
    let source = all_rust();

    let mut checked = 0;
    for line in text.lines() {
        let cells: Vec<&str> = line.split('|').map(str::trim).collect();
        // | `MUUNDO_X` | `DEFAULT_Y` | 2 MiB |
        if cells.len() < 5 || !cells[1].starts_with("`MUUNDO_") {
            continue;
        }
        let konst = cells[2].trim_matches('`');
        if !konst.starts_with("DEFAULT_") {
            // The row documents a value with no named constant behind it (the
            // server reads it straight from the environment); the name check
            // above already covers the variable itself.
            continue;
        }
        let published = published_value(cells[3])
            .unwrap_or_else(|| panic!("cannot read the published value `{}`", cells[3]));
        let actual = constant(&source, konst)
            .unwrap_or_else(|| panic!("cannot read `const {konst}` from the source"));
        assert_eq!(
            published, actual,
            "the design record publishes {konst} as `{}` and the code says {actual}",
            cells[3],
        );
        checked += 1;
    }
    assert!(
        checked >= 5,
        "the table of defaults was not read at all ({checked} rows) — its shape changed \
         and this guard is now checking nothing",
    );
}
