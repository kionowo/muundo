//! Composer's `autoload` map: which file holds a PHP class.
//!
//! A PHP project says where its classes live in `composer.json`, and
//! Composer's autoloader is what loads them: under `"psr-4": {"Ramsey\\Uuid\\":
//! "src/"}`, `Ramsey\Uuid\Uuid` is `src/Uuid.php`, and nothing else is.
//! Matching a namespace's tail against file paths found two `Uuid.php` and
//! named neither.
//!
//! Each directory of PHP source is governed by the nearest `composer.json`
//! within the root, the walk `go.mod` gets: read under the configuration guard
//! and budget, recorded as a `composer_json` input, and the places it looked
//! and found none recorded in `composer_selections`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::{normalize, ConfigProbe, ImportResolver, ResolutionContext, Selection, TsConfig};

/// A `composer.json`: its directory, and the PSR-4 prefixes of its `autoload`
/// and `autoload-dev`, longest first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Composer {
    /// The directory holding the `composer.json`, natively.
    pub dir: PathBuf,
    /// `("Ramsey.Uuid.", ["src/"])`: a namespace prefix, its `\` written `.`,
    /// and the directories, relative to [`Self::dir`], its classes are in.
    /// The empty prefix is Composer's fallback, which every class matches.
    pub prefixes: Vec<(String, Vec<String>)>,
}

/// The PSR-4 prefixes a `composer.json` declares, longest first, as Composer
/// tries them; `None` for text that is not a JSON object.
fn psr4_prefixes(text: &str) -> Option<Vec<(String, Vec<String>)>> {
    let manifest: serde_json::Value = serde_json::from_str(text).ok()?;
    manifest.as_object()?;
    let mut prefixes: Vec<(String, Vec<String>)> = Vec::new();
    for section in ["autoload", "autoload-dev"] {
        let Some(map) = manifest
            .get(section)
            .and_then(|s| s.get("psr-4"))
            .and_then(|m| m.as_object())
        else {
            continue;
        };
        for (prefix, dirs) in map {
            let dirs: Vec<String> = match dirs {
                serde_json::Value::String(dir) => vec![dir.clone()],
                serde_json::Value::Array(all) => all
                    .iter()
                    .filter_map(|d| d.as_str().map(str::to_string))
                    .collect(),
                _ => continue,
            };
            let dotted = prefix.replace('\\', ".");
            match prefixes.iter_mut().find(|(known, _)| *known == dotted) {
                Some((_, known)) => known.extend(dirs),
                None => prefixes.push((dotted, dirs)),
            }
        }
    }
    prefixes.sort_by_key(|(prefix, _)| std::cmp::Reverse(prefix.len()));
    Some(prefixes)
}

impl ResolutionContext {
    /// The `composer.json` decision recorded for `dir`, if the walk has made
    /// one.
    pub fn composer_selection_for(&self, dir: &Path) -> Option<Selection> {
        self.composer_selections.borrow().get(dir).cloned()
    }

    /// Record how the nearest `composer.json` was decided for one directory.
    fn record_composer_selection(&self, dir: &Path, selection: Selection) {
        self.composer_selections
            .borrow_mut()
            .entry(dir.to_path_buf())
            .or_insert(selection);
    }
}

impl<'a> ImportResolver<'a> {
    /// The `composer.json` governing a directory: the nearest one above it,
    /// never crossing the containment root. Memoized per directory.
    pub(super) fn composer_for(&self, dir: &Path) -> Option<Arc<Composer>> {
        let composer = self.composer_unnoted(dir);
        crate::reads::asked(
            || crate::reads::Question::of_path(crate::reads::Question::Composer, dir),
            || crate::reads::digest_of_debug(&composer),
        );
        composer
    }

    /// [`Self::composer_for`], without noting the lookup.
    pub(super) fn composer_unnoted(&self, dir: &Path) -> Option<Arc<Composer>> {
        if let Some(found) = self.ctx.composers.borrow().get(dir) {
            return found.clone();
        }
        let found = self.nearest_composer(dir);
        self.ctx
            .composers
            .borrow_mut()
            .insert(dir.to_path_buf(), found.clone());
        found
    }

    /// Uncached body of [`Self::composer_for`], recording the walk: the
    /// places examined and found empty, and the file that decided.
    fn nearest_composer(&self, dir: &Path) -> Option<Arc<Composer>> {
        let candidate = dir.join("composer.json");
        let mut examined: Vec<PathBuf> = Vec::new();
        match TsConfig::probe_config(&candidate, &self.containment_root, self.ctx) {
            ConfigProbe::Found(canon) => {
                if let Some(composer) = self.load_composer(&canon) {
                    self.ctx.record_composer_selection(
                        dir,
                        Selection {
                            candidates: examined,
                            selected: Some(canon),
                        },
                    );
                    return Some(composer);
                }
            }
            ConfigProbe::Absent => examined.push(candidate),
            ConfigProbe::Outside => self.ctx.note_config_failure(
                &candidate,
                "resolves outside the containment boundary, so it was not used — the \
                 files this directory's classes are looked for in may not be the ones recorded"
                    .to_string(),
            ),
            ConfigProbe::Unusable(cause) => self.ctx.note_config_failure(
                &candidate,
                format!(
                    "could not be resolved ({cause}), so it was not used — the files this \
                     directory's classes are looked for in may not be the ones recorded"
                ),
            ),
        }
        let parent = dir
            .parent()
            .filter(|p| crate::verify_path::is_beneath(&self.containment_root, p));
        let (found, inherited) = match parent {
            Some(parent) => (
                self.composer_for(parent),
                self.ctx.composer_selection_for(parent).unwrap_or_default(),
            ),
            None => (None, Selection::default()),
        };
        examined.extend(inherited.candidates);
        self.ctx.record_composer_selection(
            dir,
            Selection {
                candidates: examined,
                selected: inherited.selected,
            },
        );
        found
    }

    /// Read a `composer.json` under the same guard and budget as any
    /// configuration. One that is not a JSON object decided nothing, and is
    /// reported as a failure; one with no PSR-4 map governs with none.
    fn load_composer(&self, path: &Path) -> Option<Arc<Composer>> {
        let raw = self.read_config_bounded(path)?;
        let Some(prefixes) = psr4_prefixes(&raw.text) else {
            self.ctx
                .note_config_failure(path, "is not a JSON object".to_string());
            return None;
        };
        raw.reservation.commit();
        self.ctx.note_config_input(path, &raw.text);
        Some(Arc::new(Composer {
            dir: path.parent()?.to_path_buf(),
            prefixes,
        }))
    }

    /// Make sure a `composer.json` decision is on record for the directory
    /// holding `source_file`, as [`Self::ensure_module_selection`] does for a
    /// `go.mod`.
    pub fn ensure_composer_selection(&self, source_file: &str) {
        if let Some(dir) = self.native(source_file).parent() {
            let _ = self.composer_for(dir);
        }
    }

    /// What the `composer.json` governing `source_file` says of the class
    /// `target` (`Ramsey.Uuid.Uuid`): `Some(Some(file))` for the file a prefix
    /// claiming it maps it to, the longest prefix first; `Some(None)` when a
    /// prefix claims it and no file of the tree is where it says; `None`
    /// when no prefix claims it.
    pub(super) fn a_class_composer_places(
        &self,
        target: &str,
        source_file: &str,
    ) -> Option<Option<usize>> {
        let composer = self.composer_for(self.native(source_file).parent()?)?;
        let mut claimed = false;
        for (prefix, dirs) in &composer.prefixes {
            let Some(rest) = target.strip_prefix(prefix.as_str()) else {
                continue;
            };
            claimed = true;
            let file = format!("{}.php", rest.replace('.', "/"));
            let found = dirs
                .iter()
                .find_map(|dir| self.lookup_abs(&normalize(&composer.dir.join(dir).join(&file))));
            if found.is_some() {
                return Some(found);
            }
        }
        claimed.then_some(None)
    }

    /// Whether a prefix of the governing `composer.json` other than the
    /// fallback claims `target`: a class this tree says is its own.
    pub(super) fn composer_claims(&self, target: &str, source_file: &str) -> bool {
        let Some(composer) = self
            .native(source_file)
            .parent()
            .and_then(|dir| self.composer_for(dir))
        else {
            return false;
        };
        composer
            .prefixes
            .iter()
            .any(|(prefix, _)| !prefix.is_empty() && target.starts_with(prefix.as_str()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_psr4_prefixes_of_both_maps_are_read_longest_first() {
        let text = r#"{
            "autoload": {"psr-4": {"Acme\\": "src/", "Acme\\Util\\": ["lib/", "util/"]}},
            "autoload-dev": {"psr-4": {"Acme\\": "tests/", "": "fallback/"}}
        }"#;
        assert_eq!(
            psr4_prefixes(text).unwrap(),
            [
                (
                    "Acme.Util.".to_string(),
                    vec!["lib/".to_string(), "util/".to_string()]
                ),
                (
                    "Acme.".to_string(),
                    vec!["src/".to_string(), "tests/".to_string()]
                ),
                (String::new(), vec!["fallback/".to_string()]),
            ]
        );
    }

    #[test]
    fn a_manifest_without_autoload_has_no_prefix_and_text_that_is_no_object_none() {
        assert_eq!(psr4_prefixes(r#"{"name": "acme/x"}"#), Some(Vec::new()));
        assert_eq!(psr4_prefixes("[1, 2]"), None);
        assert_eq!(psr4_prefixes("not json"), None);
    }
}
