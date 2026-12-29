//! The unit of the build a file belongs to, found without a new analysis.
//!
//! A report names files, not the manifests that group them. The unit of a file
//! is therefore found where the manifests are: one directory listing for each
//! directory above a file, kept, so a tree of three thousand files costs one
//! listing per directory and no file is opened but the manifest a unit is
//! named from.

use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// File names that make the directory holding them a unit of the build.
const MANIFESTS: [&str; 12] = [
    "Cargo.toml",
    "package.json",
    "go.mod",
    "pyproject.toml",
    "setup.py",
    "pom.xml",
    "build.gradle",
    "build.gradle.kts",
    "composer.json",
    "CMakeLists.txt",
    "alire.toml",
    "oh-package.json5",
];

/// Extensions of manifests whose own name varies: `app.csproj`, `tool.gpr`.
const MANIFEST_EXTENSIONS: [&str; 2] = ["csproj", "gpr"];

/// The largest manifest read for a unit's name. A larger one names nothing.
const MAX_MANIFEST_BYTES: u64 = 1 << 20;

/// The id of the unit a root-level file belongs to when nothing groups it.
const ROOT_UNIT: &str = ".";

/// Whether a file name declares a unit of the build.
fn is_manifest(name: &str) -> bool {
    MANIFESTS.contains(&name)
        || Path::new(name)
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| MANIFEST_EXTENSIONS.contains(&extension))
}

/// The directory above a path, `.` for the root and nothing above it.
fn parent_of(path: &str) -> Option<&str> {
    if path == ROOT_UNIT {
        return None;
    }
    Some(
        path.rsplit_once('/')
            .map_or(ROOT_UNIT, |(parent, _)| parent),
    )
}

/// Which unit each file of a report belongs to, and what each unit is called.
#[derive(Debug, Default)]
pub(crate) struct UnitIndex {
    /// Unit id of every file asked about at construction.
    of_file: BTreeMap<String, String>,
    /// Display name of every unit that has a file.
    labels: BTreeMap<String, String>,
}

impl UnitIndex {
    /// Place `files` in units under `root`.
    ///
    /// With no `root` there is no manifest to find, and every file falls back
    /// to its first path segment.
    pub(crate) fn new<'a>(
        files: impl IntoIterator<Item = &'a str>,
        root: Option<&Path>,
        repository_name: &str,
    ) -> Self {
        let distinct: BTreeSet<&str> = files.into_iter().collect();
        let mut finder = Finder::new(root);
        let of_file: BTreeMap<String, String> = distinct
            .into_iter()
            .map(|file| (file.to_owned(), finder.unit_of(file)))
            .collect();
        let labels = of_file
            .values()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .map(|unit| (unit.clone(), label_of(root, unit, repository_name)))
            .collect();
        Self { of_file, labels }
    }

    /// The unit id of a file the index was built over.
    pub(crate) fn unit_of(&self, file: &str) -> Option<&str> {
        self.of_file.get(file).map(String::as_str)
    }

    /// The display name of a unit, its id where it has none.
    pub(crate) fn label<'a>(&'a self, unit: &'a str) -> &'a str {
        self.labels.get(unit).map_or(unit, String::as_str)
    }
}

/// The search for the nearest manifest, with what it learned kept.
struct Finder<'a> {
    /// The tree the report was made from, where manifests can be listed.
    root: Option<&'a Path>,
    /// Whether a directory holds a manifest, by directory.
    has_manifest: BTreeMap<String, bool>,
    /// The nearest directory at or above one that holds a manifest.
    nearest: BTreeMap<String, Option<String>>,
}

impl<'a> Finder<'a> {
    /// A finder that has listed nothing yet.
    fn new(root: Option<&'a Path>) -> Self {
        Self {
            root,
            has_manifest: BTreeMap::new(),
            nearest: BTreeMap::new(),
        }
    }

    /// The unit of a file: the nearest directory with a manifest, or else the
    /// first segment of its path.
    fn unit_of(&mut self, file: &str) -> String {
        let nearest = parent_of(file).and_then(|dir| self.nearest_manifest_dir(dir));
        nearest.unwrap_or_else(|| first_segment(file))
    }

    /// The nearest directory at or above `dir` that holds a manifest.
    fn nearest_manifest_dir(&mut self, dir: &str) -> Option<String> {
        if let Some(known) = self.nearest.get(dir) {
            return known.clone();
        }
        let found = if self.holds_manifest(dir) {
            Some(dir.to_owned())
        } else {
            parent_of(dir).and_then(|parent| self.nearest_manifest_dir(parent))
        };
        self.nearest.insert(dir.to_owned(), found.clone());
        found
    }

    /// Whether `dir` holds a manifest, listed once.
    fn holds_manifest(&mut self, dir: &str) -> bool {
        if let Some(known) = self.has_manifest.get(dir) {
            return *known;
        }
        let answer = self
            .root
            .filter(|_| !dir.split('/').any(|part| part == ".."))
            .is_some_and(|root| lists_a_manifest(&root.join(dir)));
        self.has_manifest.insert(dir.to_owned(), answer);
        answer
    }
}

/// The first path segment of a file, or the root unit for a root-level file.
fn first_segment(file: &str) -> String {
    file.split_once('/')
        .map_or(ROOT_UNIT, |(first, _)| first)
        .to_owned()
}

/// Whether a directory on disk lists a manifest. An unreadable one lists none.
fn lists_a_manifest(dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    entries
        .flatten()
        .any(|entry| entry.file_name().to_str().is_some_and(is_manifest))
}

/// What a unit is called: the name its manifest declares, else its directory.
fn label_of(root: Option<&Path>, unit: &str, repository_name: &str) -> String {
    let declared = root.and_then(|root| declared_name(&root.join(unit)));
    declared.unwrap_or_else(|| directory_name(unit, repository_name))
}

/// The last segment of a unit's path; the repository's name for the root.
fn directory_name(unit: &str, repository_name: &str) -> String {
    if unit == ROOT_UNIT {
        return repository_name.to_owned();
    }
    unit.rsplit('/').next().unwrap_or(unit).to_owned()
}

/// The name the first readable manifest of `dir` declares.
fn declared_name(dir: &Path) -> Option<String> {
    let readers: [fn(&Path) -> Option<String>; 4] = [
        cargo_name,
        package_json_name,
        go_module_name,
        pyproject_name,
    ];
    readers.iter().find_map(|read| read(dir))
}

/// A manifest's text, when it is small enough to be one.
fn read_small(path: &Path) -> Option<String> {
    let size = std::fs::metadata(path).ok()?.len();
    if size > MAX_MANIFEST_BYTES {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

/// A string found along `path` in a parsed TOML table.
fn toml_text(table: &toml::Table, path: &[&str]) -> Option<String> {
    let (last, parents) = path.split_last()?;
    let mut current = table;
    for key in parents {
        current = current.get(*key)?.as_table()?;
    }
    current.get(*last)?.as_str().map(str::to_owned)
}

/// `[package] name` of a `Cargo.toml`.
fn cargo_name(dir: &Path) -> Option<String> {
    let table = toml::from_str::<toml::Table>(&read_small(&dir.join("Cargo.toml"))?).ok()?;
    toml_text(&table, &["package", "name"])
}

/// `"name"` of a `package.json`.
fn package_json_name(dir: &Path) -> Option<String> {
    let value: Value = serde_json::from_str(&read_small(&dir.join("package.json"))?).ok()?;
    value.get("name")?.as_str().map(str::to_owned)
}

/// The `module` line of a `go.mod`.
fn go_module_name(dir: &Path) -> Option<String> {
    let text = read_small(&dir.join("go.mod"))?;
    let line = text
        .lines()
        .find_map(|line| line.trim().strip_prefix("module "))?;
    Some(line.trim().trim_matches('"').to_owned())
}

/// `[project] name`, or `[tool.poetry] name`, of a `pyproject.toml`.
fn pyproject_name(dir: &Path) -> Option<String> {
    let table = toml::from_str::<toml::Table>(&read_small(&dir.join("pyproject.toml"))?).ok()?;
    toml_text(&table, &["project", "name"])
        .or_else(|| toml_text(&table, &["tool", "poetry", "name"]))
}
