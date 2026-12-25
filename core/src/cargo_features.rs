//! The features a Rust crate is built with when nothing asks for others, and
//! what a `#[cfg(…)]` predicate says under them.
//!
//! clap writes `Colorizer::print` twice, under `#[cfg(feature = "color")]` and
//! `#[cfg(not(feature = "color"))]`: one qualified name, two declarations, and
//! a call to it named neither. `cargo build` compiles the crate's DEFAULT
//! features, and so does the oracle muundo is measured against; the
//! declaration a call reaches is the one those features keep.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// The default features of the crate this manifest describes, with every
/// feature they turn on in turn. `dep:x` and `x/y` name dependencies and are
/// left out.
pub(crate) fn default_features(manifest: &str) -> HashSet<String> {
    let Ok(doc) = toml::from_str::<toml::Table>(manifest) else {
        return HashSet::new();
    };
    let Some(features) = doc.get("features").and_then(|f| f.as_table()) else {
        return HashSet::new();
    };
    let mut on = HashSet::new();
    let mut waiting = vec!["default".to_string()];
    while let Some(name) = waiting.pop() {
        if !on.insert(name.clone()) {
            continue;
        }
        let turned_on = features.get(&name).and_then(|v| v.as_array());
        for enabled in turned_on.into_iter().flatten().filter_map(|v| v.as_str()) {
            if !enabled.contains([':', '/']) {
                waiting.push(enabled.to_string());
            }
        }
    }
    on
}

/// The name a crate is used under in Rust source: its `[lib]` name, or the
/// package name with `-` written `_`, as `regex-automata` is `regex_automata`.
pub(crate) fn crate_name(manifest: &str) -> Option<String> {
    let doc = toml::from_str::<toml::Table>(manifest).ok()?;
    let package = doc.get("package")?.as_table()?;
    let name = doc
        .get("lib")
        .and_then(|lib| lib.get("name"))
        .or_else(|| package.get("name"))?
        .as_str()?;
    Some(name.replace('-', "_"))
}

/// The name of the package the manifest describes, as Cargo spells it.
pub(crate) fn package_name(manifest: &str) -> Option<String> {
    let doc = toml::from_str::<toml::Table>(manifest).ok()?;
    let name = doc.get("package")?.get("name")?.as_str()?;
    Some(name.to_string())
}

/// Where the crate's library root sits, from the manifest's directory: its
/// `[lib]` path, else `src/lib.rs`.
pub(crate) fn library_root(manifest: &str) -> String {
    toml::from_str::<toml::Table>(manifest)
        .ok()
        .and_then(|doc| Some(doc.get("lib")?.get("path")?.as_str()?.to_string()))
        .unwrap_or_else(|| "src/lib.rs".to_string())
}

/// The nearest `Cargo.toml` declaring a package above `file`, inside `root`.
pub(crate) fn the_manifest_above(root: &Path, file: &Path) -> Option<PathBuf> {
    let mut dir = file.parent()?.to_path_buf();
    while dir.starts_with(root) {
        let manifest = dir.join("Cargo.toml");
        let a_package = crate::witness::read_to_string(&manifest)
            .is_ok_and(|text| text.lines().any(|line| line.trim() == "[package]"));
        if a_package {
            return Some(manifest);
        }
        dir = dir.parent()?.to_path_buf();
    }
    None
}

/// Whether the manifest lists `package` among its dependencies of any kind,
/// under its own name or renamed with `package = "…"`. `-` and `_` are the
/// same character here, as Cargo reads them.
pub(crate) fn depends_on(manifest: &str, package: &str) -> bool {
    let Ok(doc) = toml::from_str::<toml::Table>(manifest) else {
        return false;
    };
    let wanted = package.replace('-', "_");
    let names = |table: &toml::Table| {
        table
            .iter()
            .map(|(key, spec)| {
                spec.get("package")
                    .and_then(|p| p.as_str())
                    .unwrap_or(key)
                    .replace('-', "_")
            })
            .collect::<Vec<_>>()
    };
    let kinds = ["dependencies", "dev-dependencies", "build-dependencies"];
    let mut tables: Vec<&toml::Table> = kinds
        .iter()
        .filter_map(|kind| doc.get(*kind).and_then(|t| t.as_table()))
        .collect();
    let targets = doc.get("target").and_then(|t| t.as_table());
    for target in targets.into_iter().flat_map(|t| t.values()) {
        tables.extend(
            kinds
                .iter()
                .filter_map(|kind| target.get(*kind).and_then(|t| t.as_table())),
        );
    }
    tables
        .into_iter()
        .any(|table| names(table).contains(&wanted))
}

/// Whether a `cfg` predicate holds under these features, where features alone
/// decide it: `feature = "x"`, and `not`, `all`, `any` over those. `None`
/// for anything the target or the profile decides — `unix`, `test`,
/// `target_os = …` — which leaves every declaration standing.
pub(crate) fn holds(predicate: &str, on: &HashSet<String>) -> Option<bool> {
    let predicate = predicate.trim();
    if let Some(name) = predicate
        .strip_prefix("feature")
        .map(str::trim_start)
        .and_then(|rest| rest.strip_prefix('='))
    {
        return Some(on.contains(name.trim().trim_matches('"')));
    }
    let (operator, inside) = predicate.split_once('(')?;
    let inside = inside.strip_suffix(')')?;
    let parts: Vec<Option<bool>> = top_level_parts(inside)
        .into_iter()
        .map(|part| holds(part, on))
        .collect();
    match operator.trim() {
        "not" => match parts.as_slice() {
            [one] => one.map(|held| !held),
            _ => None,
        },
        "all" => parts
            .into_iter()
            .try_fold(true, |all, part| Some(all && part?)),
        "any" => parts
            .into_iter()
            .try_fold(false, |any, part| Some(any || part?)),
        _ => None,
    }
}

/// The comma-separated parts of a predicate list, at the outer level only.
fn top_level_parts(list: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let (mut depth, mut start, mut quoted) = (0i32, 0, false);
    for (at, ch) in list.char_indices() {
        match ch {
            '"' => quoted = !quoted,
            '(' if !quoted => depth += 1,
            ')' if !quoted => depth -= 1,
            ',' if !quoted && depth == 0 => {
                parts.push(list[start..at].trim());
                start = at + 1;
            }
            _ => {}
        }
    }
    parts.push(list[start..].trim());
    parts.retain(|part| !part.is_empty());
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_defaults_and_what_they_turn_on() {
        let on = default_features(
            "[features]\ndefault = [\"std\", \"suggestions\"]\nstd = [\"anstyle/std\"]\n\
             suggestions = [\"dep:strsim\", \"error-context\"]\nerror-context = []\nwrap = []\n",
        );
        for name in ["default", "std", "suggestions", "error-context"] {
            assert!(on.contains(name), "{name}: {on:?}");
        }
        assert!(!on.contains("wrap"));
        assert!(!on.contains("dep:strsim"));
    }

    #[test]
    fn a_crate_is_named_as_the_source_writes_it() {
        let name = crate_name("[package]\nname = \"regex-automata\"\nversion = \"0.4.0\"\n");
        assert_eq!(name.as_deref(), Some("regex_automata"));
        assert_eq!(crate_name("[workspace]\nmembers = []\n"), None);
    }

    #[test]
    fn a_dependency_is_found_under_any_kind_and_any_name() {
        let manifest = "[package]\nname = \"regex-syntax\"\n[dependencies]\narbitrary = \"1\"\n\
                        [dev-dependencies]\nlex = { package = \"clap-lex\", path = \"../lex\" }\n\
                        [target.'cfg(unix)'.dependencies]\nlibc = \"0.2\"\n";
        assert!(depends_on(manifest, "arbitrary"));
        assert!(depends_on(manifest, "clap_lex"));
        assert!(depends_on(manifest, "libc"));
        assert!(!depends_on(manifest, "regex-automata"));
    }

    #[test]
    fn a_predicate_over_features_is_told_and_any_other_is_not() {
        let on: HashSet<String> = ["color".to_string()].into();
        assert_eq!(holds("feature = \"color\"", &on), Some(true));
        assert_eq!(holds("not(feature = \"color\")", &on), Some(false));
        assert_eq!(
            holds("all(feature = \"color\", not(feature = \"x\"))", &on),
            Some(true)
        );
        assert_eq!(
            holds("any(feature = \"x\", feature = \"y\")", &on),
            Some(false)
        );
        assert_eq!(holds("unix", &on), None);
        assert_eq!(holds("all(unix, feature = \"color\")", &on), None);
    }
}
