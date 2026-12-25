//! What else stands on a declaration or a file — the reviewer's question
//! before a change is trusted.
//!
//! # Why this is its own answer
//!
//! `callers` walks the call graph and stops there. A change also reaches the
//! files that IMPORT the one it touches, and the types that EXTEND the one it
//! touches, and neither of those is a call. A reviewer who asked `callers`,
//! then read the imports out of the report, then looked for subclasses by
//! hand, had three answers with three different boundaries and no single
//! statement of what was left out. `impact` is the one answer, with one
//! boundary.
//!
//! # What it says, and where it stops
//!
//! * **Callers**, to the depth asked, over calls placed in this tree — the
//!   same walk as `callers`, from every declaration the change covers.
//! * **Subtypes**: declarations that extend or implement a type the change
//!   covers. Inheritance is recorded as the name the source wrote, so a
//!   subtype is listed only when the name is unambiguous in this tree, or
//!   when the subtype's file imports the base's file. Every other candidate
//!   is counted, not listed.
//! * **Importers**: files whose import this analysis resolved to a file the
//!   change covers.
//! * **Dependencies**: what those files import in turn — the ground the change
//!   stands on.
//! * **Files to re-check**: every file named above, once.
//!
//! The answer is `complete` only when nothing could be missing from it: no
//! unplaced call spelled like something in it, no unresolved import spelled
//! like one of its files, no ambiguous subtype, no cut, and a snapshot that
//! read the whole tree.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use serde::Serialize;

use crate::index::{
    answer, one_hop, page, resolve_name, short_name, Answer, CallSite, Direction, Edges,
    IndexedDependency, IndexedEntity, NameError, QuerySpec, SnapshotIndex,
};
use crate::models::{DependencyResolution, DependencyType, EntityKind};
use crate::view::Truncation;

/// What a change to one declaration or one file reaches.
#[derive(Debug, Clone, Serialize)]
pub struct Impact {
    /// What was asked about: a qualified name, or a file as the report spells
    /// it.
    pub asked: String,
    /// The declarations the change covers: the one asked about and the ones
    /// declared inside it, or everything a file declares.
    pub targets: Vec<String>,
    /// Who calls them, to the depth asked.
    pub callers: Vec<CallSite>,
    /// Who extends or implements them.
    pub subtypes: Vec<Subtype>,
    /// Which files import the files they are declared in.
    pub importers: Vec<Importer>,
    /// What those files import.
    pub dependencies: Vec<IndexedDependency>,
    /// Every file above, once, sorted — the list to read again.
    pub files_to_recheck: Vec<String>,
}

/// A declaration that extends or implements one of the targets.
#[derive(Debug, Clone, Serialize)]
pub struct Subtype {
    /// The subtype.
    pub entity: String,
    /// The target it stands on.
    pub base: String,
    /// `extends` or `implements`.
    pub relation: &'static str,
    /// Where the subtype is declared.
    pub file_path: String,
    /// The line it starts on.
    pub line_number: u32,
}

/// A file whose import resolved to one of the targets' files.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Importer {
    /// The importing file.
    pub file: String,
    /// The file it imports, among the targets' files.
    pub imports: String,
    /// What its source wrote, once per spelling — a Rust `use` names each
    /// item it brings in, so one file can write several.
    pub writes: Vec<String>,
}

/// What a change to `asked` reaches: a declaration (any spelling `callers`
/// accepts) or a file of the snapshot.
pub fn impact(
    index: &SnapshotIndex,
    asked: &str,
    spec: &QuerySpec,
) -> Result<Answer<Impact>, NameError> {
    let asked = asked.trim();
    let (asked, targets) = if index.file_hashes.contains_key(asked) {
        (asked.to_string(), declared_in(index, asked))
    } else {
        let qualified = resolve_name(index, asked)?;
        let targets = with_members(index, &qualified);
        (qualified, targets)
    };
    let files: BTreeSet<String> = if index.file_hashes.contains_key(&asked) {
        [asked.clone()].into_iter().collect()
    } else {
        targets.iter().map(|e| e.file_path.clone()).collect()
    };
    let names: Vec<String> = targets.iter().map(|e| e.qualified_name.clone()).collect();

    let (callers, expanded) = walk_callers(index, &names, spec.depth);
    let (subtypes, ambiguous) = subtypes_of(index, &targets);
    let importers = importers_of(index, &files);
    let dependencies: Vec<IndexedDependency> = index
        .dependencies
        .iter()
        .filter(|d| d.kind == DependencyType::Imports && files.contains(&d.source))
        .cloned()
        .collect();
    let unresolved = unresolved_imports_towards(index, &files);

    let mut recheck: BTreeSet<String> = files.clone();
    recheck.extend(callers.iter().map(|c| c.file_path.clone()));
    recheck.extend(subtypes.iter().map(|s| s.file_path.clone()));
    recheck.extend(importers.iter().map(|i| i.file.clone()));

    let mut found = Impact {
        asked,
        targets: names,
        callers,
        subtypes,
        importers,
        dependencies,
        files_to_recheck: recheck.into_iter().collect(),
    };
    let truncated = cut(&mut found, spec);
    let mut answered = answer(index, found, Some(Direction::In), &expanded, truncated);
    let limits = &mut answered.limits;
    limits.unresolved_imports = Some(unresolved);
    limits.ambiguous_subtypes = Some(ambiguous);
    limits.complete = limits.complete && unresolved == 0 && ambiguous == 0;
    Ok(answered)
}

/// Everything a file declares.
fn declared_in<'a>(index: &'a SnapshotIndex, file: &str) -> Vec<&'a IndexedEntity> {
    index
        .entities
        .iter()
        .filter(|e| e.file_path == file)
        .collect()
}

/// A declaration and every declaration inside it: a change to a class is a
/// change to its methods' home.
fn with_members<'a>(index: &'a SnapshotIndex, qualified: &str) -> Vec<&'a IndexedEntity> {
    let inside = format!("{qualified}::");
    index
        .entities
        .iter()
        .filter(|e| e.qualified_name == qualified || e.qualified_name.starts_with(&inside))
        .collect()
}

/// The callers of every target, hop by hop, and the names whose callers were
/// looked for — the frontier the unplaced calls are counted against.
fn walk_callers(
    index: &SnapshotIndex,
    targets: &[String],
    depth: usize,
) -> (Vec<CallSite>, BTreeSet<String>) {
    let edges = Edges::of(index);
    let implemented = crate::dispatch::implemented(dispatch_of(index));
    let definers = definers_of(index);
    let mut seen: BTreeSet<String> = targets.iter().cloned().collect();
    let mut frontier = targets.to_vec();
    let mut sites = Vec::new();
    let mut expanded = BTreeSet::new();
    for hop in 1..=depth.max(1) {
        // A CHANGED IMPLEMENTATION is reached through the declared method it
        // implements: whoever calls `DiffHook::finish` may run `Replace`'s.
        // And a closure a closed holder hands back, through its site:
        // whoever calls `doParse` may run a `$reduceCallbacks` closure.
        let declared: Vec<String> = frontier
            .iter()
            .flat_map(|name| implemented.get(name.as_str()).into_iter().flatten())
            .filter(|d| seen.insert((**d).to_string()))
            .map(|d| (*d).to_string())
            .collect();
        frontier.extend(declared);
        // A CHANGED CLOSURE is reached through the function defining it:
        // whoever calls `outer` may run what `outer` declares inside it.
        let defining = the_definers_of(&frontier, definers, &mut seen);
        frontier.extend(defining);
        expanded.extend(frontier.iter().cloned());
        frontier = one_hop(&edges, &frontier, Direction::In, hop, &mut seen, &mut sites);
        if frontier.is_empty() {
            break;
        }
    }
    (sites, expanded)
}

/// The functions defining each name of a frontier not seen yet, up the
/// WHOLE chain: `outer::k::inner` changed is reached by `outer`'s callers
/// at the same hop, not one function per hop. See [`crate::defines`].
fn the_definers_of(
    frontier: &[String],
    definers: &BTreeMap<String, String>,
    seen: &mut BTreeSet<String>,
) -> Vec<String> {
    let mut found = Vec::new();
    for name in frontier {
        let mut at = name.as_str();
        while let Some(parent) = definers.get(at) {
            if seen.insert(parent.clone()) {
                found.push(parent.clone());
            }
            at = parent;
        }
    }
    found
}

/// What defines what in an indexed snapshot: worked out once per index.
fn definers_of(index: &SnapshotIndex) -> &BTreeMap<String, String> {
    index.definers.get_or_init(|| {
        let declared: Vec<crate::defines::Declared<'_>> = index
            .entities
            .iter()
            .map(|e| crate::defines::Declared {
                qualified_name: &e.qualified_name,
                kind: &e.kind,
                file_path: &e.file_path,
                lines: (e.line_number, e.end_line.unwrap_or(e.line_number)),
            })
            .collect();
        crate::defines::definers(&declared)
            .into_iter()
            .map(|(child, parent)| (child.to_string(), parent.to_string()))
            .collect()
    })
}

/// The dispatch relation of an indexed snapshot, as [`crate::dispatch`]
/// derives it from a report, with what its closed holders hand back:
/// worked out once per index, on first ask.
fn dispatch_of(index: &SnapshotIndex) -> &crate::dispatch::Dispatch {
    index.dispatch.get_or_init(|| {
        let mut followed = the_overrides_of(index);
        crate::dispatch::with_the_closed_holders(&mut followed, index.closed_holders.clone());
        followed
    })
}

/// The overrides of an indexed snapshot.
fn the_overrides_of(index: &SnapshotIndex) -> crate::dispatch::Dispatch {
    let declared: Vec<crate::dispatch::Declared<'_>> = index
        .entities
        .iter()
        .map(|e| crate::dispatch::Declared {
            qualified_name: &e.qualified_name,
            name: &e.name,
            file_path: &e.file_path,
            is_type: crate::dispatch::a_base_kind(&e.kind),
            is_static: false,
        })
        .collect();
    let derives: Vec<crate::dispatch::Derives<'_>> = index
        .dependencies
        .iter()
        .filter(|d| matches!(d.kind, DependencyType::Extends | DependencyType::Implements))
        .map(|d| crate::dispatch::Derives {
            sub: &d.source,
            written: &d.target,
            extends: d.kind == DependencyType::Extends,
        })
        .collect();
    crate::dispatch::derive(&declared, &derives, &imports_by_file(index)).overrides
}

/// Whether a declaration of this kind can be extended or implemented.
fn a_type(kind: &EntityKind) -> bool {
    !matches!(
        kind,
        EntityKind::Function | EntityKind::Method | EntityKind::Module
    )
}

/// The name a base is written under, without its generic arguments or its
/// path: `Base<T>` and `pkg.Base` are both `Base`.
fn base_name(written: &str) -> &str {
    let bare = written
        .split(['<', '(', '['])
        .next()
        .unwrap_or(written)
        .trim();
    short_name(bare)
}

/// The subtypes of the targets that are types, and how many more there might
/// be.
///
/// A source writes the name of what it extends, not where that is. When one
/// type of the tree carries the name, that type is the base. When several
/// do, the subtype is listed only if its file imports the target's file (or
/// is that file); otherwise it is counted as ambiguous.
fn subtypes_of(index: &SnapshotIndex, targets: &[&IndexedEntity]) -> (Vec<Subtype>, usize) {
    let types: Vec<&IndexedEntity> = targets
        .iter()
        .copied()
        .filter(|e| a_type(&e.kind))
        .collect();
    if types.is_empty() {
        return (Vec::new(), 0);
    }
    let imported = imports_by_file(index);
    let mut listed = Vec::new();
    let mut ambiguous = 0;
    for dep in index
        .dependencies
        .iter()
        .filter(|d| matches!(d.kind, DependencyType::Extends | DependencyType::Implements))
    {
        let name = base_name(&dep.target);
        for base in types.iter().filter(|t| t.name == name) {
            let Some(sub) = index.entity(&dep.source) else {
                continue;
            };
            let unique = index
                .entities
                .iter()
                .filter(|e| e.name == name && a_type(&e.kind))
                .count()
                == 1;
            let near = sub.file_path == base.file_path
                || imported.contains(&(sub.file_path.as_str(), base.file_path.as_str()));
            if !(unique || near) {
                ambiguous += 1;
                continue;
            }
            listed.push(Subtype {
                entity: sub.qualified_name.clone(),
                base: base.qualified_name.clone(),
                relation: if dep.kind == DependencyType::Extends {
                    "extends"
                } else {
                    "implements"
                },
                file_path: sub.file_path.clone(),
                line_number: sub.line_number,
            });
        }
    }
    (listed, ambiguous)
}

/// Every (importing file, imported file) pair the analysis resolved.
fn imports_by_file(index: &SnapshotIndex) -> HashSet<(&str, &str)> {
    index
        .dependencies
        .iter()
        .filter(|d| d.kind == DependencyType::Imports)
        .filter_map(|d| Some((d.source.as_str(), d.resolved_target.as_deref()?)))
        .collect()
}

/// The files that import one of `files`, each once per file imported.
fn importers_of(index: &SnapshotIndex, files: &BTreeSet<String>) -> Vec<Importer> {
    let mut found: BTreeMap<(&str, &str), BTreeSet<&str>> = BTreeMap::new();
    for d in index
        .dependencies
        .iter()
        .filter(|d| d.kind == DependencyType::Imports)
        .filter(|d| d.resolution == Some(DependencyResolution::InTree))
        .filter(|d| !files.contains(&d.source))
    {
        if let Some(to) = d
            .resolved_target
            .as_deref()
            .filter(|to| files.contains(*to))
        {
            found
                .entry((d.source.as_str(), to))
                .or_default()
                .insert(d.target.as_str());
        }
    }
    found
        .into_iter()
        .map(|((file, imports), writes)| Importer {
            file: file.to_string(),
            imports: imports.to_string(),
            writes: writes.into_iter().map(str::to_string).collect(),
        })
        .collect()
}

/// The name a module path ends in: `./near` → `near`, `pkg.mod` → `mod`,
/// `crate::a::b` → `b`, `src/near.ts` → `near`.
fn last_segment(path: &str) -> &str {
    let tail = path
        .trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\', ':'])
        .next()
        .unwrap_or(path);
    match tail.split_once('.') {
        // A dotted module path names its last part; a file name its stem.
        Some((stem, rest)) if !rest.contains('.') && path.contains(['/', '\\']) => stem,
        _ => tail.rsplit('.').next().unwrap_or(tail),
    }
}

/// The names an import could use for a file: its stem, and the directory
/// name for a file that stands for its directory (`mod.rs`, `index.ts`,
/// `__init__.py`).
fn names_of(file: &str) -> Vec<&str> {
    let stem = last_segment(file);
    let mut names = vec![stem];
    if matches!(stem, "mod" | "index" | "__init__" | "lib" | "main") {
        let dir = file.rsplit_once('/').map_or("", |(dir, _)| dir);
        if let Some(parent) = dir.rsplit('/').next().filter(|d| !d.is_empty()) {
            names.push(parent);
        }
    }
    names
}

/// Imports the analysis could not follow whose last segment is spelled like
/// one of `files`. Each might be an importer this answer is missing.
fn unresolved_imports_towards(index: &SnapshotIndex, files: &BTreeSet<String>) -> usize {
    let names: HashSet<&str> = files.iter().flat_map(|f| names_of(f)).collect();
    index
        .dependencies
        .iter()
        .filter(|d| d.kind == DependencyType::Imports)
        .filter(|d| d.resolution == Some(DependencyResolution::Unresolved))
        .filter(|d| !files.contains(&d.source))
        .filter(|d| names.contains(last_segment(&d.target)))
        .count()
}

/// Each list paged as `spec` asks, and every cut said.
fn cut(found: &mut Impact, spec: &QuerySpec) -> Vec<Truncation> {
    let mut truncated = Vec::new();
    macro_rules! keep {
        ($list:ident) => {
            found.$list = page(
                std::mem::take(&mut found.$list),
                stringify!($list),
                spec,
                &mut truncated,
            );
        };
    }
    keep!(callers);
    keep!(subtypes);
    keep!(importers);
    keep!(dependencies);
    keep!(files_to_recheck);
    truncated
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> std::path::PathBuf {
        static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "muundo-impact-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).expect("a scratch dir");
        dir
    }

    fn indexed(dir: &std::path::Path, files: &[(&str, &str)]) -> SnapshotIndex {
        for (name, body) in files {
            std::fs::write(dir.join(name), body).unwrap();
        }
        let report = crate::analyze(&crate::AnalyzeOptions {
            root: dir.to_path_buf(),
            ..crate::AnalyzeOptions::default()
        })
        .expect("analysis succeeds");
        SnapshotIndex::build(&report)
    }

    const A: &str = "export class Base { run(): number { return 1 } }\n\
                     export function helper(): number { return 2 }\n";
    const B: &str = "import { Base, helper } from \"./a\";\n\
                     import express from \"express\";\n\
                     export class Sub extends Base { go() { return helper() } }\n\
                     export function top() { return new Sub().go() }\n";

    const NESTED: &str = "function outer() {\n  const o = {\n    k() {\n      const inner = () => z();\n      return inner;\n    },\n  };\n  return o;\n}\nfunction z() {}\nfunction top() {\n  return outer();\n}\n";

    const ROUTED: &str = "const express = require('express');\nfunction helper() {}\nfunction createApp() {\n  const app = express();\n  app.get('/', (req, res) => {\n    helper();\n  });\n  return app;\n}\nfunction main() {\n  createApp();\n}\n";

    /// A change deep in nested functions reaches the callers of the outermost
    /// at the first hop: `inner` in `k` in `outer` is run by whoever calls
    /// `outer`. A route callback named at the top of its file is defined by
    /// the function holding it.
    #[test]
    fn a_nested_change_climbs_the_whole_chain_of_definers() {
        let dir = scratch("nested");
        let index = indexed(&dir, &[("src/c.js", NESTED), ("src/r.js", ROUTED)]);
        let spec = QuerySpec {
            depth: 1,
            max_items: None,
            offset: 0,
        };
        let callers = |target: &str| -> BTreeSet<String> {
            impact(&index, target, &spec)
                .expect("an answer")
                .result
                .callers
                .iter()
                .map(|c| c.entity.clone())
                .collect()
        };
        let nested = callers("src/c.js::outer::k::inner");
        assert!(nested.contains("src/c.js::top"), "{nested:?}");
        let routed = callers("src/r.js::<route_handler#1>");
        assert!(routed.contains("src/r.js::main"), "{routed:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The four things a change reaches, in one answer.
    #[test]
    fn a_class_reaches_its_subtypes_and_its_importers() {
        let dir = scratch("class");
        let index = indexed(&dir, &[("src/a.ts", A), ("src/b.ts", B)]);
        let found = impact(&index, "Base", &QuerySpec::default()).expect("an answer");
        let r = &found.result;
        assert_eq!(r.asked, "src/a.ts::Base");
        assert!(
            r.targets.contains(&"src/a.ts::Base::run".to_string()),
            "{r:?}"
        );
        assert_eq!(
            r.subtypes
                .iter()
                .map(|s| s.entity.as_str())
                .collect::<Vec<_>>(),
            vec!["src/b.ts::Sub"],
        );
        assert_eq!(r.importers.len(), 1, "{:?}", r.importers);
        assert_eq!(r.importers[0].file, "src/b.ts");
        assert_eq!(r.importers[0].writes, vec!["./a"]);
        assert_eq!(r.files_to_recheck, vec!["src/a.ts", "src/b.ts"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A file is a target too: everything it declares, and who stands on it.
    #[test]
    fn a_file_reaches_the_callers_of_what_it_declares() {
        let dir = scratch("file");
        let index = indexed(&dir, &[("src/a.ts", A), ("src/b.ts", B)]);
        let spec = QuerySpec {
            depth: 2,
            max_items: None,
            offset: 0,
        };
        let found = impact(&index, "src/a.ts", &spec).expect("an answer");
        let callers: BTreeSet<(usize, &str)> = found
            .result
            .callers
            .iter()
            .map(|c| (c.depth, c.entity.as_str()))
            .collect();
        assert!(callers.contains(&(1, "src/b.ts::Sub::go")), "{callers:?}");
        assert!(callers.contains(&(2, "src/b.ts::top")), "{callers:?}");
        assert!(
            found.result.dependencies.is_empty(),
            "a.ts imports nothing: {:?}",
            found.result.dependencies,
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// What the files stand on is part of the answer.
    #[test]
    fn the_dependencies_are_what_the_files_import() {
        let dir = scratch("deps");
        let index = indexed(&dir, &[("src/a.ts", A), ("src/b.ts", B)]);
        let found = impact(&index, "src/b.ts::top", &QuerySpec::default()).expect("an answer");
        let written: Vec<&str> = found
            .result
            .dependencies
            .iter()
            .map(|d| d.target.as_str())
            .collect();
        assert_eq!(written, vec!["./a", "express"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// AN IMPORT NOBODY COULD FOLLOW, SPELLED LIKE THE FILE, IS A HOLE.
    #[test]
    fn an_unresolved_import_towards_the_file_makes_it_a_lower_bound() {
        let dir = scratch("hole");
        let index = indexed(
            &dir,
            &[
                ("src/a.ts", A),
                (
                    "src/c.ts",
                    "import { helper } from \"../gone/a\";\nexport const x = 1;\n",
                ),
            ],
        );
        let found = impact(&index, "src/a.ts", &QuerySpec::default()).expect("an answer");
        assert_eq!(
            found.limits.unresolved_imports,
            Some(1),
            "{:?}",
            found.limits
        );
        assert!(!found.limits.complete);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Two types share a name, and nothing says which one a subclass means.
    #[test]
    fn a_base_name_two_types_carry_is_counted_not_guessed() {
        let dir = scratch("ambiguous");
        let index = indexed(
            &dir,
            &[
                ("src/a.ts", A),
                ("src/d.ts", "export class Base {}\n"),
                ("src/e.ts", "class Sub extends Base {}\n"),
            ],
        );
        let found = impact(&index, "src/a.ts::Base", &QuerySpec::default()).expect("an answer");
        assert!(
            found.result.subtypes.is_empty(),
            "{:?}",
            found.result.subtypes
        );
        assert_eq!(found.limits.ambiguous_subtypes, Some(1));
        assert!(!found.limits.complete);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A cut is declared, list by list.
    #[test]
    fn each_list_cut_is_declared() {
        let dir = scratch("cut");
        let index = indexed(&dir, &[("src/a.ts", A), ("src/b.ts", B)]);
        let spec = QuerySpec {
            depth: 1,
            max_items: Some(1),
            offset: 0,
        };
        let found = impact(&index, "src/b.ts::top", &spec).expect("an answer");
        assert!(found
            .limits
            .truncated
            .iter()
            .any(|t| t.field == "dependencies" && t.kept == 1 && t.total == 2));
        assert!(!found.limits.complete);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_module_path_ends_in_its_last_name() {
        assert_eq!(last_segment("./near"), "near");
        assert_eq!(last_segment("pkg.mod"), "mod");
        assert_eq!(last_segment("crate::a::b"), "b");
        assert_eq!(last_segment("src/near.ts"), "near");
        assert_eq!(names_of("src/util/index.ts"), vec!["index", "util"]);
        assert_eq!(base_name("pkg.Base<T>"), "Base");
    }
}
