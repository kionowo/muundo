//! What `build.rs` derives the engine's identity from: the exact version of
//! every grammar crate and of the tree-sitter runtime, and the digest that
//! keys the parse cache.
//!
//! A module of its own, with no dependency, so `build.rs` includes it by path
//! and the crate's unit tests include it again (`lib.rs`, under `cfg(test)`):
//! a build script has no test harness of its own, and this logic decides
//! whether the shared parse cache can serve one grammar's facts to another.
//!
//! Two sources, in order:
//!
//! 1. **The workspace `Cargo.lock`**, beside the crate's directory, in a
//!    checkout of muundo (or a git dependency on it).
//! 2. **This crate's own manifest**, built from crates.io, where no lock is
//!    beside the crate. `cargo package` writes the manifest it publishes with
//!    every `{ workspace = true }` dependency replaced by the workspace's entry,
//!    and the workspace pins every grammar and the runtime with `=x.y.z`: the
//!    published manifest names the exact version, and Cargo cannot resolve any
//!    other, whatever the consumer's lock says.
//!
//! A version is the whole version, pre-release and build metadata included:
//! `0.23.2-muundo.1` from the lock or the pin, `1.1.6+spec-1.1.0` from a lock.
//! A requirement that is not an exact `=` pin gives nothing, never a guess.

use std::hash::{Hash, Hasher};

/// Each grammar crate, by its package name, and the variable its exact
/// version is emitted as.
///
/// One list for both sources, so a crate added to one is never missing from
/// the other: `MUUNDO_LOCK_TS_PHP` was, and the crate built from crates.io did
/// not compile.
pub const GRAMMAR_CRATES: [(&str, &str); 15] = [
    ("tree-sitter", "MUUNDO_LOCK_TS_RUNTIME"),
    ("tree-sitter-python", "MUUNDO_LOCK_TS_PYTHON"),
    ("tree-sitter-javascript", "MUUNDO_LOCK_TS_JAVASCRIPT"),
    // The three grammars muundo patches are published under its name.
    ("muundo-tree-sitter-typescript", "MUUNDO_LOCK_TS_TYPESCRIPT"),
    ("tree-sitter-rust", "MUUNDO_LOCK_TS_RUST"),
    ("tree-sitter-go", "MUUNDO_LOCK_TS_GO"),
    ("tree-sitter-java", "MUUNDO_LOCK_TS_JAVA"),
    ("tree-sitter-c-sharp", "MUUNDO_LOCK_TS_CSHARP"),
    ("tree-sitter-c", "MUUNDO_LOCK_TS_C"),
    ("tree-sitter-cpp", "MUUNDO_LOCK_TS_CPP"),
    ("tree-sitter-ada", "MUUNDO_LOCK_TS_ADA"),
    ("muundo-tree-sitter-kotlin-ng", "MUUNDO_LOCK_TS_KOTLIN"),
    ("muundo-tree-sitter-arkts", "MUUNDO_LOCK_TS_ARKTS"),
    ("tree-sitter-yaml", "MUUNDO_LOCK_TS_YAML"),
    ("tree-sitter-php", "MUUNDO_LOCK_TS_PHP"),
];

/// Every grammar crate's exact version, by the variable it is emitted as, and
/// whether every one of them came from the lock.
///
/// A crate the lock does not name — or every crate, when there is no lock —
/// takes the exact pin of `manifest`'s `[dependencies]`; one neither names is
/// empty.
pub fn grammar_versions(
    lock: Option<&str>,
    manifest: Option<&str>,
) -> (bool, Vec<(&'static str, String)>) {
    let mut all_from_lock = lock.is_some();
    let versions = GRAMMAR_CRATES
        .iter()
        .map(|&(crate_name, env_var)| {
            let locked = lock.and_then(|lock| version_in_lock(lock, crate_name));
            if locked.is_none() {
                all_from_lock = false;
            }
            let version = locked
                .or_else(|| manifest.and_then(|m| exact_pin(m, "dependencies", crate_name)))
                .unwrap_or_default();
            (env_var, version)
        })
        .collect();
    (all_from_lock, versions)
}

/// The version `Cargo.lock` resolved for `crate_name`, build metadata
/// included; `None` when the lock has no such package.
pub fn version_in_lock(lock: &str, crate_name: &str) -> Option<String> {
    let needle = format!("name = \"{crate_name}\"");
    for block in lock.split("[[package]]") {
        let mut has_name = false;
        let mut version = None;
        for line in block.lines() {
            let line = line.trim();
            if line == needle {
                has_name = true;
            } else if let Some(rest) = line.strip_prefix("version = ") {
                version = quoted(rest).map(str::to_string);
            }
        }
        if has_name {
            return version;
        }
    }
    None
}

/// The version `manifest` pins `crate_name` at with `=`, in its `table`
/// (`dependencies`, or `workspace.dependencies` for the workspace's own).
///
/// The dependency is found by package name: under its own key, or under a
/// rename whose `package` names it — `tree-sitter-typescript = { package =
/// "muundo-tree-sitter-typescript", … }`. Both spellings are read: a table per
/// dependency (`[dependencies.tree-sitter]`, what `cargo package` writes) and
/// a line per dependency (`tree-sitter = "=0.27.1"`, or an inline table).
///
/// `None` for anything but an exact pin — a caret, a `workspace = true` the
/// manifest has not resolved, a crate the table does not hold — because only
/// an exact pin says which version Cargo will build.
pub fn exact_pin(manifest: &str, table: &str, crate_name: &str) -> Option<String> {
    let mut found = None;
    for (key, entry) in dependencies(manifest, table) {
        let package = field(&entry, "package").unwrap_or_else(|| key.clone());
        if package != crate_name {
            continue;
        }
        let requirement = if entry.trim_start().starts_with('"') {
            quoted(&entry).map(str::to_string)
        } else {
            field(&entry, "version")
        };
        found = requirement.as_deref().and_then(exact_version);
    }
    found
}

/// The digest that keys the parse cache: every file's name and bytes, then
/// every grammar version.
///
/// The versions are hashed even where the lock that names them is one of the
/// files: built from crates.io neither the lock nor the vendored grammars are
/// there, and the versions are what tells one grammar from another.
///
/// `DefaultHasher::new()` uses fixed keys, so the same input gives the same
/// digest on every build made by the same toolchain; a digest that moves with
/// the toolchain only costs a cold cache.
pub fn fingerprint<I>(files: I, versions: &[(&str, String)]) -> u64
where
    I: IntoIterator<Item = (String, Vec<u8>)>,
{
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for (name, bytes) in files {
        name.hash(&mut hasher);
        bytes.hash(&mut hasher);
    }
    for (env_var, version) in versions {
        env_var.hash(&mut hasher);
        version.hash(&mut hasher);
    }
    hasher.finish()
}

/// Every dependency of `table`, as `(key, entry)`: for a line `key = value`
/// the value, for a table `[table.key]` its lines joined by `,`.
fn dependencies(manifest: &str, table: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    // `Some(true)` inside `[table]`, `Some(false)` inside `[table.<key>]`
    // (whose entry is the last of `out`), `None` elsewhere.
    let mut inside: Option<bool> = None;
    let lines = manifest.lines().map(|line| strip_comment(line).trim());
    for line in lines.filter(|line| !line.is_empty()) {
        if let Some(header) = line.strip_prefix('[') {
            inside = open_table(header, table, &mut out);
        } else if let Some(whole_table) = inside {
            add_line(line, whole_table, &mut out);
        }
    }
    out
}

/// What the header `[header` opens: `Some(true)` for `table` itself,
/// `Some(false)` for `table.<key>` — whose entry it starts in `out` — and
/// `None` for any other table.
fn open_table(header: &str, table: &str, out: &mut Vec<(String, String)>) -> Option<bool> {
    let header = header.trim_end_matches(']').trim();
    if header == table {
        return Some(true);
    }
    let key = header.strip_prefix(table)?.strip_prefix('.')?;
    out.push((unquote_key(key), String::new()));
    Some(false)
}

/// Add one line of a dependency table to `out`: a dependency of its own in
/// `[table]`, a part of the last one in `[table.<key>]`.
fn add_line(line: &str, whole_table: bool, out: &mut Vec<(String, String)>) {
    if whole_table {
        if let Some((key, value)) = line.split_once('=') {
            out.push((unquote_key(key), value.trim().to_string()));
        }
    } else if let Some((_, entry)) = out.last_mut() {
        entry.push_str(line);
        entry.push(',');
    }
}

/// The string `name = "…"` holds in `entry`, a list of `key = value` pairs
/// separated by `,`, with or without the braces of an inline table.
fn field(entry: &str, name: &str) -> Option<String> {
    let entry = entry.trim().trim_start_matches('{').trim_end_matches('}');
    entry.split(',').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        if unquote_key(key) != name {
            return None;
        }
        quoted(value.trim()).map(str::to_string)
    })
}

/// The version an exact requirement names: `=0.27.1` → `0.27.1`. `None` for
/// any other requirement.
fn exact_version(requirement: &str) -> Option<String> {
    let version = requirement.trim().strip_prefix('=')?.trim();
    let starts_with_digit = version.chars().next().is_some_and(|c| c.is_ascii_digit());
    let simple = !version.contains([',', ' ', '*', '<', '>', '^', '~']);
    (starts_with_digit && simple).then(|| version.to_string())
}

/// The text between the first two `"` of `text`.
fn quoted(text: &str) -> Option<&str> {
    let rest = text.trim().strip_prefix('"')?;
    rest.find('"').map(|end| &rest[..end])
}

/// A key as written, without its quotes: `"tree-sitter"` → `tree-sitter`.
fn unquote_key(key: &str) -> String {
    key.trim().trim_matches('"').trim_matches('\'').to_string()
}

/// `line` without a `#` comment outside a string.
fn strip_comment(line: &str) -> &str {
    let mut in_string = false;
    for (i, c) in line.char_indices() {
        match c {
            '"' => in_string = !in_string,
            '#' if !in_string => return &line[..i],
            _ => {}
        }
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What `cargo package` writes for muundo-core: each `{ workspace = true }`
    /// dependency becomes a table holding the workspace's requirement, the
    /// rename kept, the path dropped.
    const PUBLISHED: &str = r#"
[package]
edition = "2021"
name = "muundo-core"
version = "0.1.0"
build = "build.rs"

[dependencies.anyhow]
version = "1"

[dependencies.tree-sitter]
version = "=0.27.1"

[dependencies.tree-sitter-python]
version = "=0.25.0"

[dependencies.tree-sitter-typescript]
version = "=0.23.2-muundo.1"
package = "muundo-tree-sitter-typescript"

[dependencies.toml]
version = "1.1.6"
features = [
    "std",
    "serde",
]
default-features = false

[dev-dependencies.tree-sitter-rust]
version = "=9.9.9"
"#;

    #[test]
    fn a_published_manifest_names_each_exact_version() {
        assert_eq!(
            exact_pin(PUBLISHED, "dependencies", "tree-sitter").as_deref(),
            Some("0.27.1")
        );
        assert_eq!(
            exact_pin(PUBLISHED, "dependencies", "tree-sitter-python").as_deref(),
            Some("0.25.0")
        );
        // Found by its package name, not the key it is renamed to; the
        // pre-release that names muundo's patch is kept.
        assert_eq!(
            exact_pin(PUBLISHED, "dependencies", "muundo-tree-sitter-typescript").as_deref(),
            Some("0.23.2-muundo.1")
        );
        assert_eq!(
            exact_pin(PUBLISHED, "dependencies", "tree-sitter-typescript"),
            None
        );
    }

    #[test]
    fn anything_but_an_exact_pin_gives_nothing() {
        // A caret requirement: Cargo picks the version, so this cannot.
        assert_eq!(exact_pin(PUBLISHED, "dependencies", "anyhow"), None);
        assert_eq!(exact_pin(PUBLISHED, "dependencies", "toml"), None);
        // Absent from the table.
        assert_eq!(exact_pin(PUBLISHED, "dependencies", "tree-sitter-go"), None);
        // Only in another table.
        assert_eq!(
            exact_pin(PUBLISHED, "dependencies", "tree-sitter-rust"),
            None
        );
        // The workspace's own manifest, before `cargo package` resolves it.
        let unresolved = "[dependencies]\ntree-sitter = { workspace = true }\n";
        assert_eq!(exact_pin(unresolved, "dependencies", "tree-sitter"), None);
        // Requirements that look exact and are not.
        for requirement in ["\">=0.27\"", "\"=0.27, <0.28\"", "\"=0.27.*\"", "\"=\""] {
            let manifest = format!("[dependencies]\ntree-sitter = {requirement}\n");
            assert_eq!(
                exact_pin(&manifest, "dependencies", "tree-sitter"),
                None,
                "{requirement}"
            );
        }
    }

    #[test]
    fn a_line_per_dependency_is_read_too() {
        let manifest = r#"
[workspace.dependencies]
serde = { version = "1", features = ["derive"] }
tree-sitter = "=0.27.1" # the runtime
# Vendored.
tree-sitter-kotlin-ng = { package = "muundo-tree-sitter-kotlin-ng", path = "grammars/k", version = "=1.1.0-muundo.2" }

[workspace.lints.rust]
unsafe_code = "warn"
"#;
        let pin = |name| exact_pin(manifest, "workspace.dependencies", name);
        assert_eq!(pin("tree-sitter").as_deref(), Some("0.27.1"));
        assert_eq!(
            pin("muundo-tree-sitter-kotlin-ng").as_deref(),
            Some("1.1.0-muundo.2")
        );
        assert_eq!(pin("serde"), None);
        // `[workspace.lints.rust]` is not a dependency called `lints.rust`.
        assert_eq!(
            exact_pin(manifest, "workspace.dependencies", "unsafe_code"),
            None
        );
    }

    #[test]
    fn the_lock_gives_the_whole_version() {
        let lock = r#"
[[package]]
name = "toml"
version = "1.1.6+spec-1.1.0"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[package]]
name = "muundo-tree-sitter-typescript"
version = "0.23.2-muundo.1"
"#;
        assert_eq!(
            version_in_lock(lock, "toml").as_deref(),
            Some("1.1.6+spec-1.1.0")
        );
        assert_eq!(
            version_in_lock(lock, "muundo-tree-sitter-typescript").as_deref(),
            Some("0.23.2-muundo.1")
        );
        assert_eq!(version_in_lock(lock, "tree-sitter"), None);
    }

    #[test]
    fn without_a_lock_the_manifest_names_every_grammar_it_pins() {
        let (all_from_lock, versions) = grammar_versions(None, Some(PUBLISHED));
        assert!(!all_from_lock);
        assert_eq!(versions.len(), GRAMMAR_CRATES.len());
        let get = |var: &str| {
            versions
                .iter()
                .find(|(v, _)| *v == var)
                .map(|(_, version)| version.as_str())
        };
        assert_eq!(get("MUUNDO_LOCK_TS_RUNTIME"), Some("0.27.1"));
        assert_eq!(get("MUUNDO_LOCK_TS_TYPESCRIPT"), Some("0.23.2-muundo.1"));
        // Not pinned in that manifest: empty, not a guess.
        assert_eq!(get("MUUNDO_LOCK_TS_GO"), Some(""));
        // Neither source: every version empty.
        let (_, none) = grammar_versions(None, None);
        assert!(none.iter().all(|(_, version)| version.is_empty()));
    }

    #[test]
    fn a_lock_that_misses_a_grammar_leaves_it_to_the_manifest() {
        let lock = "[[package]]\nname = \"tree-sitter\"\nversion = \"0.27.1\"\n";
        let (all_from_lock, versions) = grammar_versions(Some(lock), Some(PUBLISHED));
        assert!(!all_from_lock, "one grammar came from the manifest");
        assert!(versions.contains(&("MUUNDO_LOCK_TS_RUNTIME", "0.27.1".to_string())));
        assert!(versions.contains(&("MUUNDO_LOCK_TS_PYTHON", "0.25.0".to_string())));
    }

    #[test]
    fn the_fingerprint_moves_with_a_grammar_version() {
        let files = || vec![("core/src/lib.rs".to_string(), b"fn main() {}".to_vec())];
        let (_, versions) = grammar_versions(None, Some(PUBLISHED));
        let base = fingerprint(files(), &versions);
        assert_eq!(base, fingerprint(files(), &versions), "deterministic");

        let patched = PUBLISHED.replace("=0.23.2-muundo.1", "=0.23.2-muundo.2");
        let (_, moved) = grammar_versions(None, Some(&patched));
        assert_ne!(
            base,
            fingerprint(files(), &moved),
            "a grammar patch is another engine"
        );

        let mut other = files();
        other[0].1.push(b' ');
        assert_ne!(base, fingerprint(other, &versions), "the source is in it");
    }

    /// The workspace pins every grammar and the runtime exactly, at the version
    /// the lock resolved: that is what lets the published manifest name them.
    #[test]
    fn the_workspace_pins_every_grammar_at_the_locked_version() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("core/ has a parent");
        let manifest = std::fs::read_to_string(root.join("Cargo.toml")).expect("root manifest");
        let lock = std::fs::read_to_string(root.join("Cargo.lock")).expect("root lock");
        for (crate_name, _) in GRAMMAR_CRATES {
            let pinned = exact_pin(&manifest, "workspace.dependencies", crate_name);
            assert!(
                pinned.is_some(),
                "Cargo.toml's [workspace.dependencies] must pin {crate_name} with `=x.y.z`"
            );
            assert_eq!(
                pinned,
                version_in_lock(&lock, crate_name),
                "{crate_name}: the pin and the lock disagree"
            );
        }
    }
}
