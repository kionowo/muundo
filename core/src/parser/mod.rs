//! Tree-sitter language dispatch and source file parsing.

pub mod ada;
pub mod boundary;
pub mod c_lang;
mod c_repair;
pub(crate) mod call_text;
pub mod cpp;
pub mod csharp;
pub mod go;
pub mod import_resolver;
pub mod java;
pub mod javascript;
pub mod kotlin;
pub mod language_module;
pub(crate) mod parents;
pub mod php;
mod position_map;
pub mod python;
pub mod rust_lang;
pub mod symbols;
pub mod typescript;
pub mod yaml;

use crate::cpp_macro_syntax::SyntaxMacros;
use crate::parser::parents::Up;
#[cfg(unix)]
use crate::verify_path::is_same_file;
use std::borrow::Cow;
use std::collections::HashMap;
use std::path::Path;

use crate::error::{Error, Result};
use crate::models::{
    BoundaryContract, BridgeNode, CallEdge, Dependency, Entity, MatchTier, StateFlowPoint,
    UseDefChain,
};
// Used on every platform: a file refused for nesting too deep says so with it,
// whichever read path opened it.
use crate::models::SkipReason;

/// Pinned tree-sitter runtime version, matching the workspace `Cargo.toml`.
///
/// This is the COMPATIBILITY pin, major.minor, and it is what
/// `verify_versions()` checks the lock against. It is not what a report says
/// it was parsed with — see [`tree_sitter_runtime_version`].
pub const TREE_SITTER_VERSION: &str = "0.27";

/// Pinned grammar crate versions, matching the workspace `Cargo.toml`.
/// Kept in sync manually; `Cargo.lock` is the authoritative exact version.
pub const GRAMMAR_VERSION_PYTHON: &str = "0.25";
pub const GRAMMAR_VERSION_JAVASCRIPT: &str = "0.25";
pub const GRAMMAR_VERSION_TYPESCRIPT: &str = "0.23";
pub const GRAMMAR_VERSION_RUST: &str = "0.24";
pub const GRAMMAR_VERSION_GO: &str = "0.25";
pub const GRAMMAR_VERSION_JAVA: &str = "0.23";
pub const GRAMMAR_VERSION_CSHARP: &str = "0.25";
pub const GRAMMAR_VERSION_C: &str = "0.24";
pub const GRAMMAR_VERSION_CPP: &str = "0.23";
pub const GRAMMAR_VERSION_ADA: &str = "0.9";
pub const GRAMMAR_VERSION_KOTLIN: &str = "1.1";
pub const GRAMMAR_VERSION_ARKTS: &str = "0.3";
pub const GRAMMAR_VERSION_YAML: &str = "0.7";
pub const GRAMMAR_VERSION_PHP: &str = "0.25";

/// Ceiling on how deep a hand-written recursive extractor may descend into
/// attacker-controlled nesting before it stops.
///
/// The shared tree walkers are iterative and cannot overflow. A few helpers
/// recurse once per nesting level of their own construct — a `use a::{a::{…}}`
/// tree, a `#[cfg(all(all(…)))]` predicate, a `((("x")))` docstring. On the
/// 2 MiB stacks that rayon and `spawn_blocking` give their threads, a hostile
/// file nested tens of thousands deep overflowed the guard page and **aborted
/// the whole process** — every in-flight request on the server, or the user's
/// Python interpreter. A stack overflow is not a catchable panic, so the only
/// defence is not to reach it.
///
/// Real code nests these constructs in the low tens; 256 is far beyond any of
/// them and far below the ~6 000 frames that fit on a 2 MiB stack. At the
/// ceiling a guarded helper stops descending and returns its conservative
/// answer (no dependency past the cap, "not a constant string", "could be
/// either"), so a realistic file is unaffected and a pathological one is
/// truncated rather than fatal.
pub(crate) const MAX_NESTING_DEPTH: usize = 256;

/// The exact versions this binary was built with, injected by `build.rs`:
/// from the workspace `Cargo.lock` in a checkout, from the exact `=x.y.z`
/// pins of the crate's own manifest when it is built from crates.io. Either
/// names the version Cargo built — the workspace pins every grammar exactly,
/// so no consumer's lock can resolve another. Compared against the pinned
/// `GRAMMAR_VERSION_*` constants by `verify_versions()`.
const LOCKED_TS_RUNTIME: &str = env!("MUUNDO_LOCK_TS_RUNTIME");
const LOCKED_TS_PYTHON: &str = env!("MUUNDO_LOCK_TS_PYTHON");
const LOCKED_TS_JAVASCRIPT: &str = env!("MUUNDO_LOCK_TS_JAVASCRIPT");
const LOCKED_TS_TYPESCRIPT: &str = env!("MUUNDO_LOCK_TS_TYPESCRIPT");
const LOCKED_TS_RUST: &str = env!("MUUNDO_LOCK_TS_RUST");
const LOCKED_TS_GO: &str = env!("MUUNDO_LOCK_TS_GO");
const LOCKED_TS_JAVA: &str = env!("MUUNDO_LOCK_TS_JAVA");
const LOCKED_TS_CSHARP: &str = env!("MUUNDO_LOCK_TS_CSHARP");
const LOCKED_TS_C: &str = env!("MUUNDO_LOCK_TS_C");
const LOCKED_TS_CPP: &str = env!("MUUNDO_LOCK_TS_CPP");
const LOCKED_TS_ADA: &str = env!("MUUNDO_LOCK_TS_ADA");
const LOCKED_TS_KOTLIN: &str = env!("MUUNDO_LOCK_TS_KOTLIN");
const LOCKED_TS_ARKTS: &str = env!("MUUNDO_LOCK_TS_ARKTS");
const LOCKED_TS_YAML: &str = env!("MUUNDO_LOCK_TS_YAML");
const LOCKED_TS_PHP: &str = env!("MUUNDO_LOCK_TS_PHP");
/// Whether every version above came from the workspace `Cargo.lock`. `false`
/// for a crate built from crates.io, which has no lock beside it: the versions
/// are then the manifest's exact pins, and one the manifest does not pin
/// exactly is empty rather than guessed.
const LOCK_READ: bool = matches!(env!("MUUNDO_LOCK_READ").as_bytes(), b"1");

/// Return the major.minor prefix of a semver version string, e.g. "0.25.10" → "0.25".
fn major_minor(v: &str) -> String {
    let mut parts = v.split('.');
    match (parts.next(), parts.next()) {
        (Some(a), Some(b)) => format!("{}.{}", a, b),
        _ => v.to_string(),
    }
}

/// Verify that pinned `TREE_SITTER_VERSION` / `GRAMMAR_VERSION_*` constants
/// match the actual versions resolved in `Cargo.lock` at build time. Returns
/// `Err(Error::VersionMismatch)` listing every mismatch. Called from
/// `analyzer::analyze()` at startup so drift fails execution rather than
/// silently producing misleading provenance.
///
/// Built from crates.io, no lock was read: the versions the manifest pins
/// are checked the same way, and one it does not name is not — Cargo resolved
/// it from an exact pin all the same.
pub fn verify_versions() -> Result<()> {
    if !LOCK_READ {
        let named: Vec<_> = version_pairs()
            .iter()
            .copied()
            .filter(|(_, _, built)| !built.is_empty())
            .collect();
        return check_version_pairs(&named);
    }
    check_version_pairs(version_pairs())
}

/// Every `(crate, pinned, locked)` triple `verify_versions` checks.
///
/// Named, so a test can hold the LIST itself. The check failing is not the
/// risk worth guarding — a lock that agrees can never make it fail. The risk
/// is a grammar added to the parser and forgotten here: it then drifts with
/// nothing watching, and every answer that grammar produces is silently from
/// a version nobody pinned.
fn version_pairs() -> &'static [(&'static str, &'static str, &'static str)] {
    &[
        ("tree-sitter", TREE_SITTER_VERSION, LOCKED_TS_RUNTIME),
        (
            "tree-sitter-python",
            GRAMMAR_VERSION_PYTHON,
            LOCKED_TS_PYTHON,
        ),
        (
            "tree-sitter-javascript",
            GRAMMAR_VERSION_JAVASCRIPT,
            LOCKED_TS_JAVASCRIPT,
        ),
        (
            "tree-sitter-typescript",
            GRAMMAR_VERSION_TYPESCRIPT,
            LOCKED_TS_TYPESCRIPT,
        ),
        ("tree-sitter-rust", GRAMMAR_VERSION_RUST, LOCKED_TS_RUST),
        ("tree-sitter-go", GRAMMAR_VERSION_GO, LOCKED_TS_GO),
        ("tree-sitter-java", GRAMMAR_VERSION_JAVA, LOCKED_TS_JAVA),
        (
            "tree-sitter-c-sharp",
            GRAMMAR_VERSION_CSHARP,
            LOCKED_TS_CSHARP,
        ),
        ("tree-sitter-c", GRAMMAR_VERSION_C, LOCKED_TS_C),
        ("tree-sitter-cpp", GRAMMAR_VERSION_CPP, LOCKED_TS_CPP),
        ("tree-sitter-ada", GRAMMAR_VERSION_ADA, LOCKED_TS_ADA),
        (
            "tree-sitter-kotlin-ng",
            GRAMMAR_VERSION_KOTLIN,
            LOCKED_TS_KOTLIN,
        ),
        ("tree-sitter-arkts", GRAMMAR_VERSION_ARKTS, LOCKED_TS_ARKTS),
        ("tree-sitter-yaml", GRAMMAR_VERSION_YAML, LOCKED_TS_YAML),
        ("tree-sitter-php", GRAMMAR_VERSION_PHP, LOCKED_TS_PHP),
    ]
}

/// Pure aggregation core of [`verify_versions`]: given `(name, pinned, locked)`
/// triples, return `Err(VersionMismatch)` listing every entry whose `locked`
/// value is empty (build.rs could not read Cargo.lock) or whose `major.minor`
/// diverges from the pinned constant. Split out from `verify_versions` — which
/// can only feed the real compile-time constants and thus has no failing
/// branch to exercise — so the drift/empty detection is testable with injected
/// data.
fn check_version_pairs(pairs: &[(&str, &str, &str)]) -> Result<()> {
    let mut mismatches: Vec<String> = Vec::new();
    for (name, pinned, locked) in pairs {
        if locked.is_empty() {
            mismatches.push(format!(
                "{}: no resolved version found in Cargo.lock (build.rs could not read it)",
                name
            ));
            continue;
        }
        if major_minor(locked) != *pinned {
            mismatches.push(format!(
                "{}: pinned constant = {}, Cargo.lock resolved = {}",
                name, pinned, locked
            ));
        }
    }

    if !mismatches.is_empty() {
        return Err(Error::VersionMismatch(format!(
            "analyzer/grammar version mismatch detected ({} issue(s)): {}",
            mismatches.len(),
            mismatches.join("; ")
        )));
    }
    Ok(())
}

/// Return a map of language name → the grammar version this binary was BUILT
/// with, exactly as `Cargo.lock` resolved it.
///
/// The RESOLVED version, not the pinned one. The `GRAMMAR_VERSION_*` constants
/// are major.minor because that is the compatibility rule the build enforces —
/// but a report saying `0.25` cannot tell 0.25.10 from 0.25.11, and a grammar
/// patch changes what the parser sees. Two analyses that disagree would then
/// carry identical provenance, which is the one thing provenance exists to
/// prevent.
///
/// A language a module registered is listed under its name, at the version
/// its module states.
///
/// `verify_versions()` still compares major.minor and fails start-up on a
/// mismatch, so in a workspace build these are never empty. Built from
/// crates.io they are the exact pins of the published manifest, the same
/// strings; a version neither source named is the pinned major.minor written
/// `0.25.x`: what Cargo guarantees, and no more.
pub fn grammar_versions() -> std::collections::BTreeMap<String, String> {
    let mut m = locked_grammar_versions();
    for (language, locked) in m.iter_mut() {
        if locked.is_empty() {
            *locked = format!("{}.x", pinned_grammar_version(language));
        }
    }
    m.extend(language_module::registered_grammar_versions());
    m
}

/// The pinned major.minor of a language's grammar, by the name
/// [`grammar_versions`] gives it.
fn pinned_grammar_version(language: &str) -> &'static str {
    const PINNED: &[(&str, &str)] = &[
        ("python", GRAMMAR_VERSION_PYTHON),
        ("javascript", GRAMMAR_VERSION_JAVASCRIPT),
        ("typescript", GRAMMAR_VERSION_TYPESCRIPT),
        ("tsx", GRAMMAR_VERSION_TYPESCRIPT),
        ("rust", GRAMMAR_VERSION_RUST),
        ("go", GRAMMAR_VERSION_GO),
        ("java", GRAMMAR_VERSION_JAVA),
        ("csharp", GRAMMAR_VERSION_CSHARP),
        ("c", GRAMMAR_VERSION_C),
        ("cpp", GRAMMAR_VERSION_CPP),
        ("ada", GRAMMAR_VERSION_ADA),
        ("kotlin", GRAMMAR_VERSION_KOTLIN),
        ("arkts", GRAMMAR_VERSION_ARKTS),
        ("yaml", GRAMMAR_VERSION_YAML),
        ("php", GRAMMAR_VERSION_PHP),
    ];
    PINNED
        .iter()
        .find(|(named, _)| *named == language)
        .map_or("", |(_, pinned)| pinned)
}

/// Each language's grammar as the lock resolved it, empty where none was read.
fn locked_grammar_versions() -> std::collections::BTreeMap<String, String> {
    let mut m = std::collections::BTreeMap::new();
    m.insert("python".into(), LOCKED_TS_PYTHON.into());
    m.insert("javascript".into(), LOCKED_TS_JAVASCRIPT.into());
    m.insert("typescript".into(), LOCKED_TS_TYPESCRIPT.into());
    m.insert("tsx".into(), LOCKED_TS_TYPESCRIPT.into());
    m.insert("rust".into(), LOCKED_TS_RUST.into());
    m.insert("go".into(), LOCKED_TS_GO.into());
    m.insert("java".into(), LOCKED_TS_JAVA.into());
    m.insert("csharp".into(), LOCKED_TS_CSHARP.into());
    m.insert("c".into(), LOCKED_TS_C.into());
    m.insert("cpp".into(), LOCKED_TS_CPP.into());
    m.insert("ada".into(), LOCKED_TS_ADA.into());
    m.insert("kotlin".into(), LOCKED_TS_KOTLIN.into());
    m.insert("arkts".into(), LOCKED_TS_ARKTS.into());
    m.insert("yaml".into(), LOCKED_TS_YAML.into());
    m.insert("php".into(), LOCKED_TS_PHP.into());
    m
}

/// The tree-sitter runtime this binary was actually built against, exactly as
/// `Cargo.lock` resolved it — or, built from crates.io, as the manifest pins it.
///
/// The same distinction as [`grammar_versions`]: `TREE_SITTER_VERSION` is the
/// compatibility pin the build checks, this is the version a report names.
pub fn tree_sitter_runtime_version() -> &'static str {
    static WRITTEN: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    match LOCKED_TS_RUNTIME {
        "" => WRITTEN.get_or_init(|| format!("{TREE_SITTER_VERSION}.x")),
        built => built,
    }
}

/// Parser-level options, passed to language extractors that support variants.
///
/// Kept minimal so parse_file's API remains stable. Currently toggles the
/// TypeScript state-flow strategy; defaults to Evidence.
#[derive(Debug, Clone, Copy)]
pub struct ParseOptions {
    pub ts_stateflow_strategy: TsStateflowStrategy,
    /// Compute per-entity cyclomatic complexity during THIS parse and carry it in
    /// `ParsedFile.cyclomatic`, instead of re-walking every retained tree later in
    /// the analysis phase. The parse phase runs in parallel (rayon) with the tree
    /// and source already hot, so folding the metric in here removes a redundant
    /// full traversal per file from the serial metric pass. The analyzer sets this
    /// `false` for the fragility fast plan, which never reads cyclomatic.
    pub compute_cyclomatic: bool,
    /// Extract call edges. Gating only the downstream analysis STAGE still paid
    /// for this per-file extraction; a plan that never reads the call graph
    /// turns it off so the work is not done at all.
    pub extract_calls: bool,
    /// Extract HTTP state-flow points (and, for TS, run the strategy pass).
    pub extract_state_flow: bool,
    /// Extract module-scope use-def chains.
    pub extract_module_chains: bool,
    /// Extract the contracts this file names with the world outside it — HTTP
    /// routes, today. Off by default in `analyze()`: it is the one family most
    /// consumers never read, and a fact family nobody reads is payload every
    /// caller pays for. On, it costs nothing extra — the tree is already hot.
    pub extract_boundary_contracts: bool,
    /// Drop the syntax tree (replace with an empty tombstone) once this file's
    /// per-file facts are materialized, for languages no later pass needs a tree
    /// for. The `analyze()` pipeline sets this so the parallel parse never leaves
    /// every file's AST resident through resolution (peak RSS). Standalone
    /// `parse_file*` callers leave it `false` and receive the real tree.
    pub drop_tree_after_facts: bool,
    /// How many bytes of call text one file may keep — see
    /// `call_text`. A call past it keeps only its own name, and the file
    /// says how many did in [`ParsedFile::calls_cut`].
    pub max_call_text_bytes: u64,
}

impl Default for ParseOptions {
    /// Everything on, for a standalone `parse_file*` caller; only `analyze()`
    /// turns passes off or asks for the tree to be dropped.
    fn default() -> Self {
        Self {
            ts_stateflow_strategy: TsStateflowStrategy::default(),
            // Standalone `parse_file*` callers get everything by default,
            // matching the behaviour before these flags existed.
            compute_cyclomatic: true,
            extract_calls: true,
            extract_state_flow: true,
            extract_module_chains: true,
            extract_boundary_contracts: true,
            // Standalone callers get the real tree; only `analyze()` opts in.
            drop_tree_after_facts: false,
            max_call_text_bytes: crate::analyzer::DEFAULT_MAX_CALL_TEXT_BYTES,
        }
    }
}

/// How TypeScript state-flow points are found: from framework evidence
/// (`Evidence`, the default) or by inverting request-shaped reads
/// (`Inversion`, advisory only).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TsStateflowStrategy {
    #[default]
    Evidence,
    Inversion,
}

impl TsStateflowStrategy {
    /// The name this variant is spelled with, everywhere it is written: the
    /// CLI flag, the HTTP field, and the report's configuration block. One
    /// source, so `parse_opt` and what a report says can never disagree.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Evidence => "evidence",
            Self::Inversion => "inversion",
        }
    }

    /// Parse an optional strategy string, shared by every interface (CLI, HTTP,
    /// Python). `None`/empty → the default (`Evidence`); a recognised name
    /// (case-insensitive) → that variant; any other non-empty value is
    /// **rejected** with a message rather than silently coerced to `Evidence`,
    /// so a typo (`MUUNDO_TS_STATEFLOW_STRATEGY=inverison`) surfaces as a config
    /// error instead of masking a misconfiguration on every subsequent request.
    pub fn parse_opt(s: Option<&str>) -> std::result::Result<Self, String> {
        match s.map(str::trim).filter(|v| !v.is_empty()) {
            None => Ok(Self::Evidence),
            Some(v) => match v.to_ascii_lowercase().as_str() {
                "evidence" => Ok(Self::Evidence),
                "inversion" => Ok(Self::Inversion),
                other => Err(format!(
                    "unknown TypeScript state-flow strategy '{}'. Expected 'evidence' or 'inversion'",
                    other
                )),
            },
        }
    }
}

/// Supported languages for analysis.
///
/// The fourteen built-in languages, and [`Language::External`] for one a
/// module registers from another crate. Non-exhaustive so a built-in language
/// can be added without a breaking release.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[non_exhaustive]
pub enum Language {
    Python,
    JavaScript,
    TypeScript,
    Tsx,
    Rust,
    Go,
    Java,
    CSharp,
    C,
    Cpp,
    Ada,
    Kotlin,
    /// ArkTS, the language of HarmonyOS applications.
    ///
    /// A strict SUPERSET of TypeScript: the grammar declares the same 177
    /// named node kinds plus nine, removes none, and the extras are ArkUI's
    /// (`struct_declaration`, `arkui_component_expression`, …) plus
    /// annotations and lazy imports. So it is read by the TypeScript
    /// extractor, and only the extras need naming.
    ArkTs,
    Yaml,
    /// PHP, read from its `<?php` tags: the HTML around them is not code.
    Php,
    /// A language registered by a module — see [`language_module`].
    External(language_module::ExternalLanguage),
}

/// What the parser knows about one language: the name it is reported under
/// and the file extensions that select it.
struct LanguageRecord {
    language: Language,
    name: &'static str,
    extensions: &'static [&'static str],
}

/// One record per language, IN THE DECLARATION ORDER OF [`Language`]:
/// [`Language::record`] indexes this table by the variant's position, so a
/// language added to the enum is added here at the same place.
///
/// One table rather than three `match`es, because `from_extension`, `name` and
/// `extensions` are three views of the same facts and used to be three copies
/// of them. An extension appears in exactly one record, so the first match
/// `from_extension` finds is the only one.
const LANGUAGE_RECORDS: &[LanguageRecord] = &[
    LanguageRecord {
        language: Language::Python,
        name: "python",
        extensions: &["py"],
    },
    LanguageRecord {
        language: Language::JavaScript,
        name: "javascript",
        extensions: &["js", "jsx", "mjs"],
    },
    LanguageRecord {
        language: Language::TypeScript,
        name: "typescript",
        extensions: &["ts"],
    },
    LanguageRecord {
        language: Language::Tsx,
        name: "tsx",
        extensions: &["tsx"],
    },
    LanguageRecord {
        language: Language::Rust,
        name: "rust",
        extensions: &["rs"],
    },
    LanguageRecord {
        language: Language::Go,
        name: "go",
        extensions: &["go"],
    },
    LanguageRecord {
        language: Language::Java,
        name: "java",
        extensions: &["java"],
    },
    LanguageRecord {
        language: Language::CSharp,
        name: "csharp",
        extensions: &["cs"],
    },
    LanguageRecord {
        language: Language::C,
        name: "c",
        extensions: &["c", "h"],
    },
    LanguageRecord {
        language: Language::Cpp,
        name: "cpp",
        extensions: &["cpp", "cc", "cxx", "hpp", "hxx"],
    },
    LanguageRecord {
        language: Language::Ada,
        name: "ada",
        extensions: &["adb", "ads"],
    },
    LanguageRecord {
        language: Language::Kotlin,
        name: "kotlin",
        extensions: &["kt", "kts"],
    },
    LanguageRecord {
        language: Language::ArkTs,
        name: "arkts",
        extensions: &["ets"],
    },
    LanguageRecord {
        language: Language::Yaml,
        name: "yaml",
        extensions: &["yml", "yaml"],
    },
    LanguageRecord {
        language: Language::Php,
        name: "php",
        extensions: &["php"],
    },
];

/// The tree-sitter grammar of every language, in the same order as
/// [`LANGUAGE_RECORDS`]. Built once per process: a grammar is a static table
/// inside its crate, so the handles are shared by every parse.
static GRAMMARS: std::sync::LazyLock<[tree_sitter::Language; 15]> =
    std::sync::LazyLock::new(|| {
        [
            tree_sitter_python::LANGUAGE.into(),
            tree_sitter_javascript::LANGUAGE.into(),
            tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            tree_sitter_typescript::LANGUAGE_TSX.into(),
            tree_sitter_rust::LANGUAGE.into(),
            tree_sitter_go::LANGUAGE.into(),
            tree_sitter_java::LANGUAGE.into(),
            tree_sitter_c_sharp::LANGUAGE.into(),
            tree_sitter_c::LANGUAGE.into(),
            tree_sitter_cpp::LANGUAGE.into(),
            tree_sitter_ada::LANGUAGE.into(),
            tree_sitter_kotlin_ng::LANGUAGE.into(),
            tree_sitter_arkts::LANGUAGE.into(),
            tree_sitter_yaml::LANGUAGE.into(),
            tree_sitter_php::LANGUAGE_PHP.into(),
        ]
    });

impl Language {
    /// This language's position in [`Language::ALL`], or `None` for one a
    /// module registered.
    pub(crate) fn built_in_position(self) -> Option<usize> {
        Self::ALL.iter().position(|&language| language == self)
    }

    /// This language's row of [`LANGUAGE_RECORDS`], or `None` for one a module
    /// registered.
    fn record(self) -> Option<&'static LanguageRecord> {
        self.built_in_position().map(|i| &LANGUAGE_RECORDS[i])
    }

    /// The tree-sitter grammar that reads this language.
    fn grammar(self) -> &'static tree_sitter::Language {
        match self {
            Language::External(language) => language.grammar(),
            built_in => {
                &GRAMMARS[built_in
                    .built_in_position()
                    .expect("every built-in language is in Language::ALL")]
            }
        }
    }

    /// Is this a language a module registered?
    pub fn is_external(self) -> bool {
        matches!(self, Language::External(_))
    }

    /// Is this language read by the TypeScript extractor?
    ///
    /// Named once because eleven sites matched
    /// `Language::TypeScript | Language::Tsx` by hand. ArkTS added to some of
    /// them and not others parses, yields entities, and then silently loses
    /// its imports or its state-flow points at whichever site was missed.
    pub fn is_typescript_family(self) -> bool {
        matches!(self, Language::TypeScript | Language::Tsx | Language::ArkTs)
    }

    /// Detect language from file extension.
    pub fn from_extension(ext: &str) -> Option<Self> {
        LANGUAGE_RECORDS
            .iter()
            .find(|record| record.extensions.contains(&ext))
            .map(|record| record.language)
            .or_else(|| language_module::by_extension(ext).map(Language::External))
    }

    /// File extensions that map to this language. Inverse of
    /// [`from_extension`](Self::from_extension); kept in sync with it so the
    /// `--languages` filter validation can be derived from the `Language` enum.
    pub fn extensions(&self) -> &'static [&'static str] {
        match self {
            Language::External(language) => language.extensions(),
            built_in => built_in.record().map_or(&[], |record| record.extensions),
        }
    }

    /// The built-in languages, in a stable order.
    ///
    /// The single source of truth for the languages this crate reads by
    /// itself — add new languages here and downstream surfaces pick them up
    /// automatically. [`Language::all`] adds the ones modules registered.
    pub const ALL: &'static [Language] = &[
        Language::Python,
        Language::JavaScript,
        Language::TypeScript,
        Language::Tsx,
        Language::Rust,
        Language::Go,
        Language::Java,
        Language::CSharp,
        Language::C,
        Language::Cpp,
        Language::Ada,
        Language::Kotlin,
        Language::ArkTs,
        Language::Yaml,
        Language::Php,
    ];

    /// Every language this binary reads: [`Language::ALL`], then the ones
    /// modules registered, in registration order.
    pub fn all() -> Vec<Language> {
        Self::ALL
            .iter()
            .copied()
            .chain(
                language_module::registered()
                    .iter()
                    .copied()
                    .map(Language::External),
            )
            .collect()
    }

    /// Public list of supported language display names (for info endpoints).
    pub fn supported_names() -> Vec<&'static str> {
        Self::all().iter().map(|l| l.name()).collect()
    }

    /// Get the display name for this language.
    pub fn name(&self) -> &'static str {
        match self {
            Language::External(language) => language.name(),
            built_in => built_in.record().map_or("", |record| record.name),
        }
    }

    /// Resolve a display name (the inverse of [`name`](Self::name)) back to a
    /// language, so a `--languages` token like `csharp`/`kotlin`/`cpp` — the
    /// name a user naturally types, not just the file extension — is accepted.
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|l| l.name() == name)
            .or_else(|| language_module::by_name(name).map(Language::External))
    }
}

/// Result of parsing a single source file with tree-sitter.
pub struct ParsedFile {
    pub language: Language,
    pub file_path: String,
    /// BLAKE3 hex digest of the raw source bytes, computed at parse time.
    pub source_hash: String,
    /// Source decoded to text exactly once at parse time. The raw `Vec<u8>` is
    /// not retained: tree-sitter consumes the bytes during the parse call, the
    /// hash is computed before that, and every downstream pass needs only the
    /// UTF-8 text. An external module may have explicitly blanked invalid
    /// non-semantic bytes without changing positions; source_hash remains raw.
    pub source_text: String,
    pub tree: tree_sitter::Tree,
    pub entities: Vec<Entity>,
    pub dependencies: Vec<Dependency>,
    pub call_edges: Vec<CallEdge>,
    /// FFI bridge nodes (PyO3 `#[pyclass]`, `#[pyfunction]`, `#[pymodule]`).
    pub bridge_nodes: Vec<BridgeNode>,
    /// HTTP state-flow points (extensions_mut().insert, headers().get, etc.).
    pub state_flow_points: Vec<StateFlowPoint>,
    /// Module-scope use-def chains. One entry per top-level
    /// variable. Empty when the language extractor has not wired it.
    pub module_chains: Vec<UseDefChain>,
    /// The contracts this file names with the world outside it (HTTP routes).
    /// Empty when the parse was not asked for them — see
    /// [`ParseOptions::extract_boundary_contracts`].
    pub boundary_contracts: Vec<BoundaryContract>,
    /// The string constants this file declares, by bare name and, where one
    /// exists, by `Owner.NAME`.
    ///
    /// Published so a later pass can finish a contract whose name lives in
    /// ANOTHER file — `RdbPredicates(DbTableConst.BOOKMARKS_TABLE)`, which is
    /// how one real port names all twenty-four of its tables.
    pub declared_constants: std::collections::BTreeMap<String, String>,
    /// Per-entity cyclomatic complexity, keyed by `qualified_name`, computed at
    /// parse time (see [`ParseOptions::compute_cyclomatic`]) so the analysis phase
    /// does not re-walk this file's tree for the metric. Empty when the parse was
    /// asked to skip it (fragility fast plan) or the language has no control flow
    /// (e.g. YAML).
    pub cyclomatic: HashMap<String, u32>,
    /// Cross-file resolution facts pre-materialized in the parse worker so the
    /// tree can be dropped before the serial resolution passes (see
    /// [`PrematFacts`]).
    pub(crate) facts: PrematFacts,
    /// Syntax tree-sitter could not read, when it recovered and produced a tree
    /// anyway. `None` means the file parsed clean.
    ///
    /// A recovered tree is a PARTIAL read: whatever sits under an ERROR node is
    /// not extracted, so entities, calls and chains from that region are
    /// missing. Reporting the file as fully analysed would let evidence omit
    /// code with nothing to say it did.
    pub parse_recovery: Option<ParseRecovery>,
    /// Calls made after this file's call-text budget was spent: each kept
    /// only its own name, so what it was called on was not read. Zero almost
    /// always — see [`ParseOptions::max_call_text_bytes`].
    pub calls_cut: usize,
}

/// What a recovered parse could not read.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ParseRecovery {
    /// Number of ERROR nodes tree-sitter inserted.
    pub error_nodes: usize,
    /// Number of MISSING nodes it invented to keep going.
    pub missing_nodes: usize,
    /// 1-based line of the first unreadable region, for a reader to start at.
    pub first_line: u32,
}

/// Count the ERROR and MISSING nodes in a parsed tree.
///
/// Walks only while something is still wrong: `has_error` is a per-node flag,
/// so a clean subtree is skipped whole and a clean FILE costs one check.
///
/// A MISSING token of a HIDDEN symbol (`_semi`, `_newline`,
/// `_class_member_semi`…) is in no child list the API shows: its parent says
/// `has_error` and no child it shows does. It is counted as one missing
/// token at that parent, so a recovered parse never reports zero of both —
/// a note saying the parser recovered from nothing is a contradiction a
/// reader cannot act on.
pub(crate) fn parse_recovery_of(tree: &tree_sitter::Tree) -> Option<ParseRecovery> {
    let root = tree.root_node();
    if !root.has_error() {
        return None;
    }
    let mut rec = ParseRecovery {
        error_nodes: 0,
        missing_nodes: 0,
        first_line: u32::MAX,
    };
    let mut cursor = root.walk();
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if node.is_error() {
            rec.note(&node, false);
            continue; // its subtree is part of the same unreadable region
        }
        if node.is_missing() {
            rec.note(&node, true);
            continue;
        }
        let pending = stack.len();
        stack.extend(
            node.children(&mut cursor)
                .filter(|c| c.has_error() || c.is_missing()),
        );
        if stack.len() == pending {
            // Flagged, yet no child it shows is: a hidden token was invented.
            rec.note(&node, true);
        }
    }
    if rec.first_line == u32::MAX {
        rec.first_line = 1;
    }
    Some(rec)
}

impl ParseRecovery {
    /// Count one unreadable region found at `node`.
    fn note(&mut self, node: &tree_sitter::Node<'_>, missing: bool) {
        if missing {
            self.missing_nodes += 1;
        } else {
            self.error_nodes += 1;
        }
        self.first_line = self.first_line.min(node.start_position().row as u32 + 1);
    }
}

/// Parse a source file using tree-sitter, extracting entities, dependencies, and call edges.
pub fn parse_file(path: &Path) -> Result<ParsedFile> {
    parse_file_with_options(path, ParseOptions::default())
}

/// Parse a source file with explicit options controlling extractor variants.
pub fn parse_file_with_options(path: &Path, options: ParseOptions) -> Result<ParsedFile> {
    parse_file_contained(path, options, None, None, None, None)
}

/// An Ada operator written in an expression: `(caller, "op", line, left
/// name, right name)`.
pub(crate) type AdaOperatorUse = (String, String, u32, Option<String>, Option<String>);

/// Sentinel "exported name" for a default import — resolved to the target
/// module's actual default-export declaration name at call-resolution time.
pub(crate) const DEFAULT_EXPORT_SENTINEL: &str = "\u{0}default";

/// Per-file import bindings for call resolution, split by role.
#[derive(Default, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct ImportBindings {
    /// CALLABLE symbol bindings: `local name → (exported name | DEFAULT sentinel,
    /// module)`. A bare `local(...)` call resolves through this map.
    pub symbols: std::collections::HashMap<String, (String, String)>,
    /// RECEIVER bindings: `receiver alias → module`. A namespace import
    /// (`import * as ns`) or a module alias (`import M as N`, Python
    /// `import a.b as c`) binds a receiver whose `recv.x()` calls resolve `x` in
    /// that module's file — kept separate from callable symbols.
    pub receivers: std::collections::HashMap<String, String>,
    /// LOCAL EXPORT ALIASES: `exported name → the local name it renames`.
    ///
    /// `export { renderApp as render };` says a file's `render` IS its own
    /// `renderApp`. An importer asks the file for `render`, the file declares no
    /// such thing, and the call reached nothing — 266 of excalidraw's calls to one
    /// test helper. Separate from `symbols`, which maps a name this file IMPORTED;
    /// this one maps a name this file PUBLISHES.
    pub exported_as: std::collections::HashMap<String, String>,
    /// WHOLE FILES REPUBLISHED: the modules an `export * from "…"` names.
    ///
    /// A barrel that lists nothing. The name an importer asks for is declared in
    /// one of these, and which one is only known by looking — so they are kept as
    /// a list and searched when every named route has failed.
    pub star_exports: Vec<String>,
    /// WHOLE MODULES IMPORTED: the modules a Python `from M import *`
    /// names, in source order. Every public top-level name of `M` — or the
    /// ones its literal `__all__` lists — is bound in the importing file, the
    /// last import winning.
    pub star_imports: Vec<String>,
    /// Explicit CommonJS properties, or None when the file does not write CommonJS exports.
    pub commonjs_members: Option<std::collections::HashMap<String, String>>,
    /// A whole-module forwarding assignment not superseded by another export write.
    pub commonjs_forward: Option<String>,
    /// Names whose reassignment or local shadowing prevents a file-wide CommonJS binding.
    pub commonjs_shadowed: std::collections::HashSet<String>,
}

/// One `#include` directive: the path as written, and whether it was QUOTED
/// (`"x.h"`, resolved relative to the including file first) or angled
/// (`<x.h>`, resolved against include roots only).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct CInclude {
    pub target: String,
    pub quoted: bool,
}

/// A write to an attribute, as Python spells one: `self.x = …` or `obj.x = …`.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct AttributeWrite {
    /// The attribute written: `x`.
    pub attribute: String,
    /// The line the assignment starts on.
    pub line: u32,
    /// For a write on `self` inside a method: the class's scope path
    /// (`Outer::Cls`) and the method's name. `None` for a write on anything
    /// else, or on a `self` outside any method.
    pub written_in: Option<(String, String)>,
    /// What the write puts there.
    pub held: AttributeValue,
}

/// What a write puts in an attribute.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum AttributeValue {
    /// `None` or a literal (`[]`, `{}`, `"x"`, `0`): calling it raises, so a
    /// call that runs reached something else.
    Nothing,
    /// A plain name, a bound method (`self.on_click`), or what a call
    /// returned — the same reading as a name's binding.
    Filled {
        /// The name or the expression, or the call whose result it holds.
        produced_by: String,
        /// Whether `produced_by` is a call.
        from_a_call: bool,
    },
    /// Anything this reader does not follow: an expression, `+=`, one of
    /// several targets.
    Unknown,
}

/// Per-file facts the post-parse resolution passes derive from the syntax tree,
/// PRE-MATERIALIZED in the parallel parse worker (`parse_file_contained`) WHILE
/// the tree is hot — so the (large) tree can be dropped before the serial passes
/// run, instead of retaining every file's AST through call-edge resolution.
/// This is the same doctrine as the folded `cyclomatic` computation, extended to
/// every cross-file fact call resolution needs. Empty for languages that do not
/// produce a given fact.
#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct PrematFacts {
    /// Symbol/receiver import bindings (Python, Rust, JS/TS/TSX).
    pub import_bindings: ImportBindings,
    /// The module's DEFAULT-export declaration name (JS/TS/TSX), so a default
    /// import resolves to the entity rather than the literal `default`.
    pub default_export: Option<String>,
    /// Declared package / namespace (Go `package`, Java/Kotlin `package`, C#
    /// `namespace`) — the cross-file visibility key for those languages.
    pub file_package: Option<String>,
    /// What a Kotlin file declares at its top level — classes, objects and
    /// functions, by name. A Kotlin file is named after nothing in
    /// particular, so this is how `import lib.helper` finds its file.
    #[serde(default)]
    pub top_level: Vec<String>,
    /// Ada context clauses: `with Pkg` (qualified visibility) and `use Pkg`
    /// (bare visibility). Leaf names only.
    pub ada_withs: std::collections::HashSet<String>,
    /// Every name whose TYPE the source writes, with the region it holds in:
    /// `(start line, end line, name, type)`. What tells `w.value(1)` from
    /// `r.value(1)` without tracking a single value.
    pub typed_names: Vec<(u32, u32, String, String)>,
    /// Every declaration's PARAMETER COUNTS: `(line, name, arity)`. A call
    /// passing fewer arguments than `fewest` cannot be that declaration.
    pub declaration_arities: Vec<(u32, String, Arity)>,
    /// Every declaration's RETURN TYPE: `(line, name, type)`. What tells
    /// `parseString(json).getAsJsonArray()` which class the second call is on.
    pub declaration_returns: Vec<(u32, String, String)>,
    /// The first type ARGUMENT of that return type, where it has one:
    /// `Option<ValueRange>` records `ValueRange` here and `Option` above.
    pub declaration_inner_returns: Vec<(u32, String, String)>,
    /// `(Elements, ArrayList, Element)` for a Java class whose superclass is
    /// a generic collection — what `get` on an instance hands back — and for
    /// a C# class each generic base and the first argument it passes.
    #[serde(default)]
    pub generic_supertypes: Vec<(String, String, String)>,
    /// `(start, end, yaml, call line, Serialize)` for `var yaml =
    /// serializer.Serialize(x);`: a C# local a call fills.
    #[serde(default)]
    pub call_bound_names: Vec<(u32, u32, String, u32, String)>,
    /// `(BuilderSkeleton, TBuilder)`: the first type parameter of each C#
    /// generic class.
    #[serde(default)]
    pub class_type_parameters: Vec<(String, String)>,
    /// `(line, updateScene, App, updateScene)`: a TypeScript class field
    /// written with an indexed access type.
    #[serde(default)]
    pub indexed_annotations: Vec<(u32, String, String, String)>,
    /// `(start, end, kv, Connection.KeyVal)`: a Java name declared with a
    /// qualified type, the qualifier kept.
    #[serde(default)]
    pub qualified_typed_names: Vec<(u32, u32, String, String)>,
    /// What ITERATING a declaration's result yields, where its return type is
    /// a container of one named type (Python): `-> list[Item]` records `Item`
    /// here, and `list` among the returns.
    pub declaration_elements: Vec<(u32, String, String)>,
    /// What each Python generator yields by name: `(line, generator, name)`.
    pub yielded_names: Vec<(u32, String, String)>,
    /// The Python module's constants: `(name, the constant as a slot key)`.
    pub module_constants: Vec<(String, String)>,
    /// What each Python comprehension's variable iterates, where only the
    /// analysis can type it: see [`python::ComprehensionSource`].
    pub comprehension_sources: Vec<python::ComprehensionSource>,
    /// The names a Python file binds where its symbol table does not look: a
    /// comprehension's variable, a `match` pattern's capture, a `global` or
    /// `nonlocal` declaration. Sorted, once each.
    pub names_bound_beside_the_table: Vec<String>,
    /// Every call site's ARGUMENT COUNT: `(line, name, count)`. What tells two
    /// declarations sharing a name apart when a receiver's written type is not
    /// enough — `WriteEnd()` is the base class's, `WriteEnd(token)` the
    /// subclass's.
    pub call_arities: Vec<(u32, String, usize)>,
    /// `(line, the name called, the PLAIN-NAME arguments by position)`.
    ///
    /// An empty string where that argument is not a plain name — a literal, an
    /// expression, a keyword argument. The position is what matters, so the
    /// blanks have to be kept rather than skipped.
    ///
    /// This is what says which function a callback parameter holds. click passes
    /// `_is_binary_reader` to a function whose parameter is called `is_binary`,
    /// and the call `is_binary(stream, False)` inside it is unplaceable without
    /// looking at the caller.
    pub call_arguments: Vec<(u32, String, Vec<String>)>,
    /// Every declaration's PARAMETER TYPES, as written and without their type
    /// arguments: `(line, name, the types by position)`, blank where the
    /// source writes none. What tells `f(int)` from `f(String)`.
    pub declaration_parameter_types: Vec<(u32, String, Vec<String>)>,
    /// Every call site's ARGUMENT SHAPES by position: `(line, name, shapes)`.
    /// A literal has a type, a construction names one, a plain name may have
    /// one written two lines up — and an overload whose parameter cannot
    /// take it is not the one the call reaches.
    pub call_argument_shapes: Vec<(u32, String, Vec<ArgumentShape>)>,
    /// The traits each Rust struct, enum or union derives: `(the type, the
    /// traits)`. `x.clone()` on an `Id` that derives `Clone` reaches `Id`.
    pub rust_derives: Vec<(String, Vec<String>)>,
    /// How many TYPE ARGUMENTS each call writes: `(line, name, count)`.
    /// `DeserializeObject<Foo>(json)` reaches a generic declaration and no
    /// other; a call that writes none lets the language infer and says nothing.
    pub call_type_arguments: Vec<(u32, String, usize)>,
    /// How many type parameters each declaration has: `(line, name, count)`.
    pub declaration_type_parameters: Vec<(u32, String, usize)>,
    /// C# generic methods whose type parameters no call can infer, because no
    /// parameter type mentions them: `(line, name, true)`.
    pub uninferable_generics: Vec<(u32, String, bool)>,
    /// Every function a container literal or a slot assignment puts in a slot:
    /// `(line, the container's name, the key, the function's name)`. Python's
    /// dispatch table, written as `d = {"a": func1}` or `a = [func1, func2]`.
    /// The plain NAME each function hands back: `(line, the function, the name)`.
    /// `def make(): return handler` is a factory, and Python declares no type
    /// that says so.
    pub returned_names: Vec<(u32, String, String)>,
    /// Every write to an attribute (Python): see [`AttributeWrite`].
    pub attribute_writes: Vec<AttributeWrite>,
    /// Proven dispatch reads, kept per occurrence until the resolver's
    /// line-based public edges are matched. Conflicting same-line reads abstain.
    /// With them, the tables each call passes and each `return` hands back.
    pub subscript_reads: python::dispatch::Facts,
    /// Every decorated Python `def`, with its decorators top first.
    pub decorations: Vec<python::Decoration>,
    /// What calling a function's result hands back, from its return
    /// annotation: `(def line, function, class)` (Python).
    #[serde(default)]
    pub applied_returns: Vec<(u32, String, String)>,
    /// The classes built inside a `cast(…)`, which stand in for the type it
    /// names (Python).
    #[serde(default)]
    pub cast_classes: Vec<String>,
    /// The items a `#[cfg(…)]` gates: `(first line, last line, predicate)`
    /// (Rust).
    #[serde(default)]
    pub cfg_regions: Vec<(u32, u32, String)>,
    /// The trait each type parameter is bounded by, where the item that
    /// declares it spans: `(first line, last line, parameter, trait)` —
    /// `impl<I: Interval> IntervalSet<I>` gives `I` → `Interval` (Rust).
    #[serde(default)]
    pub generic_bounds: Vec<(u32, u32, String, String)>,
    /// The names a Python module both defines and assigns at module level,
    /// one binding or the other chosen when it runs.
    #[serde(default)]
    pub rebound_names: Vec<String>,
    /// The Python functions that hand back a method of `self` looked up by
    /// a name built at run time, with the literal start of that name:
    /// `(get_visitor, visit_)`.
    #[serde(default)]
    pub getattr_prefixes: Vec<(String, String)>,
    /// Whether a Python class of the file gives its instances attributes
    /// named at run time (`setattr(self, key, …)`, `self.__dict__.update`).
    #[serde(default)]
    pub writes_attributes_by_name: bool,
    /// What a Python class's methods fill an attribute with: `(Frame,
    /// symbols, Symbols)` for `self.symbols = Symbols(…)`.
    #[serde(default)]
    pub constructed_fields: Vec<(String, String, String)>,
    /// Python `@overload`s: `(name, first argument's annotation, returned)`.
    #[serde(default)]
    pub overload_returns: Vec<(String, String, String)>,
    /// Python calls passing a literal first: `(line, callee, its type)`.
    #[serde(default)]
    pub first_literal_arguments: Vec<(u32, String, String)>,
    /// What each type of the file iterates as a tuple, in its own type
    /// parameters: `(type, "K,V", "K,V")` (Rust).
    #[serde(default)]
    pub iterator_items: Vec<(String, String, String)>,
    /// What indexing each type of the file hands back: `(type, Output)`
    /// (Rust).
    #[serde(default)]
    pub index_outputs: Vec<(String, String)>,
    /// The macros the file defines to unwrap what they are given, as `?`
    /// does (Rust).
    #[serde(default)]
    pub unwrapping_macros: Vec<String>,
    /// What each `==` or `!=` compares with: `(line, operator column, right
    /// operand)` (Rust).
    #[serde(default)]
    pub comparisons: Vec<(u32, u32, String)>,
    /// The type of the one argument of each `T::from(x)`, where the source
    /// makes it certain: `(line, column of the call, type)` (Rust).
    #[serde(default)]
    pub conversion_arguments: Vec<(u32, u32, String)>,
    /// What each `fn from` accepts: `(line it starts on, its parameter's
    /// type)` (Rust).
    #[serde(default)]
    pub conversion_parameters: Vec<(u32, String)>,
    /// Each method call or operator written directly on a value of a standard
    /// type the source writes: `(line, column, callee as written, type)`, the
    /// callee empty for an operator (Rust).
    #[serde(default)]
    pub standard_receivers: Vec<(u32, u32, String, String)>,
    /// What a language module's file exports and which of its calls name a
    /// symbol — see [`language_module::FileFacts::link_call`]. Empty for a
    /// built-in language.
    #[serde(default)]
    pub(crate) module_links: language_module::ModuleLinks,
    /// Verified same-file module exports, materialized while entities are
    /// still held by this file. The analyzer moves them into the report before
    /// the import resolver runs; the parse cache carries these names instead.
    #[serde(default)]
    pub(crate) declared_import_modules: Vec<String>,
    /// Sorted unique keys of explicitly qualified exported types, verified
    /// against actual same-file declarations before entities are drained.
    #[serde(default)]
    pub(crate) qualified_import_types: Vec<String>,
    /// Actual same-file type names for conservative bare-reference shadow
    /// and ambiguity checks. Only collected for the separate imported-type
    /// reference opt-in, not ordinary language analyses.
    #[serde(default)]
    pub(crate) local_type_names: Vec<String>,
    /// What each function's closure parameters are given, from their `Fn`
    /// bounds: `(line, function, "0:Arg")` (Rust).
    #[serde(default)]
    pub closure_parameters: Vec<(u32, String, String)>,
    /// The package's variables a call of the package's own function fills:
    /// `(variable, function)` (Go).
    #[serde(default)]
    pub go_package_vars: Vec<(String, String)>,
    /// The names of the C# EXTENSION METHODS this file declares.
    ///
    /// `public static string FormatWith(this string format, …)` is called as
    /// `"{0}".FormatWith(…)`, so no rule that looks inside the receiver's type
    /// can find it — the method belongs to a static class somewhere else.
    /// Newtonsoft.Json calls that one alone 333 times.
    ///
    /// `(name, the type the `this` parameter writes)`. The TYPE is not optional:
    /// this corpus reimplements LINQ in `LinqBridge.cs`, so `ToList`, `Select` and
    /// `Where` are all declared here as extensions while nearly every call to them
    /// reaches the framework. Claiming a name without matching the receiver sent
    /// 378 calls to the wrong declaration for 138 right ones.
    pub extension_methods: Vec<(String, String)>,
    /// Kotlin's extension functions and C#'s extension methods, with the line
    /// each is declared on: `(line, name, the receiver type)`. Two extensions
    /// of one name in one file share a qualified name and differ only here.
    pub extension_lines: Vec<(u32, String, String)>,
    /// Kotlin's trailing lambdas that have a receiver, and where it is read
    /// from: a bare call inside one asks that receiver first.
    pub lambda_receivers: Vec<kotlin::LambdaReceiver>,
    /// Java: the body of each anonymous class, and the methods it declares.
    #[serde(default)]
    pub java_anonymous_bodies: Vec<java::AnonymousBody>,
    /// Kotlin functions whose last parameter is `T.() -> U`: `(name, T)`.
    pub receiver_lambda_parameters: Vec<(String, String)>,
    /// Kotlin classes and the interfaces they delegate with `by`.
    pub delegations: Vec<(String, String)>,
    /// Kotlin extension functions' bodies and the dotted type each extends.
    pub extension_bodies: Vec<kotlin::ExtensionBody>,
    /// Every Kotlin lambda, with where its implicit `it` is typed from.
    pub it_lambdas: Vec<kotlin::ItLambda>,
    /// Kotlin functions whose last parameter is `(X) -> R`: `(name, X)`.
    pub it_parameters: Vec<(String, String)>,
    /// Every Kotlin function and whether its last parameter takes a lambda.
    pub trailing_lambda_takers: Vec<(String, bool)>,
    /// A Python module's `__all__`: `None` where it writes none, the names
    /// where it assigns a literal list or tuple of strings, and an empty list
    /// where it assigns anything else — nothing is then provably public.
    pub dunder_all: Option<Vec<String>>,
    /// Go named collection types and their element: `(type, element)`.
    pub collection_types: Vec<(String, String)>,
    /// TypeScript members typed `typeof X`: `(line, type, member, X)`.
    pub typeof_members: Vec<(u32, String, String, String)>,
    /// Every member name a TypeScript file declares that may hold a function
    /// no entity is — a class field, a member of an interface or a type, an
    /// object's key, `obj.x = …` — with the named type it holds where only
    /// that type can say. See [`typescript::collect_member_names`].
    pub member_names: Vec<(String, Option<String>)>,
    /// The type aliases a TypeScript file writes as a function's type.
    pub function_types: Vec<String>,
    /// Where an Ada declaration writes the type of what it is INITIALISED
    /// with: `(line, type mark)` for `L : constant Logger := Create (…)`.
    pub ada_initialised_types: Vec<(u32, String)>,
    /// Ada types that derive from another: `(the type, the type it extends)`.
    pub ada_derived_types: Vec<(String, String)>,
    /// The first argument of every bare Ada call: `(line, name, argument)`.
    pub ada_first_arguments: Vec<(u32, String, String)>,
    /// Fields of a class or an interface: `(the type it belongs to, the field,
    /// the field's own type)`. TypeScript and its dialects; Ada keeps its own
    /// below, under the name its grammar uses.
    pub fields: Vec<(String, String, String)>,
    /// Ada record components: `(the record's type, the component, its type)`.
    pub ada_components: Vec<(String, String, String)>,
    /// Ada's local names for other packages: `(alias, the package it names)`.
    pub ada_package_aliases: Vec<(String, String)>,
    /// Ada bare names that might be parameterless calls: `(caller, name, line)`.
    pub ada_bare_names: Vec<(String, String, u32, bool)>,
    /// Ada operators written in expressions: `(caller, "op", line, left
    /// name, right name)`.
    pub ada_operators: Vec<AdaOperatorUse>,
    /// Ada array types: `(type, component type)`.
    pub ada_array_types: Vec<(String, String)>,
    /// Every name this Ada file declares as an object, lowercased. A SPEC's
    /// set is what tells a prefixed call from a record component read.
    pub ada_objects: std::collections::HashSet<String>,
    pub ada_uses: std::collections::HashSet<String>,
    /// C/C++ function names DECLARED or DEFINED in the file (prototypes in
    /// headers + definitions) — the declaration-visibility evidence for the
    /// cross-TU call gate.
    pub c_decl_names: std::collections::HashSet<String>,
    /// `#include` directives of a C/C++ file, with the quote style preserved so
    /// the resolver can try a QUOTED include relative to the including file
    /// first (the C rule) before any workspace-wide fallback.
    pub c_includes: Vec<CInclude>,
    /// C++ `using namespace X;` directives (namespace path + leaf).
    pub cpp_using_namespaces: std::collections::HashSet<String>,
    /// C++ `using X::y;` declarations (full path + leaf).
    pub cpp_using_symbols: std::collections::HashSet<String>,
    /// C++ fully-qualified scope declarations (`a::b::C` → Type, `a::b` →
    /// Namespace) for workspace ownership resolution (2c).
    pub cpp_scope_declarations: Vec<(String, cpp::CppScopeKind)>,
    /// C++ inline namespaces by the path a call writes them at, each inline
    /// namespace around them left out: `api::v1`.
    pub cpp_inline_namespaces: Vec<String>,
    /// Where each inline namespace is written: `(path, first line, last
    /// line)`, a macro's included — what keeps, per declaration, the inline
    /// namespace it is a member of.
    #[serde(default)]
    pub cpp_inline_spans: Vec<(String, u32, u32)>,
    /// C++ qualified out-of-line definition sites `(qualified_name,
    /// lexical_scope, qualifier)` for ownership resolution (2c).
    pub cpp_qualified_sites: Vec<(String, Option<String>, String)>,
    /// C and C++ function-like macros: `(name, the names its body calls)`.
    pub c_macros: Vec<(String, Vec<String>)>,
    /// The macros that stand for C++ syntax — `FMT_BEGIN_NAMESPACE`,
    /// `FMT_TRY` — as this C or C++ file defines them.
    pub cpp_syntax_macros: Vec<(String, crate::cpp_macro_syntax::MacroSyntax)>,
    /// Every macro this C or C++ file defines, and whether its body is
    /// decoration: the tree's table of decoration macros is made of these
    /// — see [`crate::c_decoration`].
    #[serde(default)]
    pub c_macro_defs: Vec<crate::c_decoration::MacroDef>,
    /// The file imports a WHOLE MODULE where every bare name may come from:
    /// Java's `import a.b.*`, Kotlin's `import a.b.*`, a C# `using` that is
    /// not an alias. Python, Go and Rust say the same with
    /// `import_bindings.star_imports`, Ada with `ada_uses` and C++ with
    /// `cpp_using_namespaces`.
    pub imports_whole_modules: bool,
    /// C++ type aliases: `(alias, the type it names)`, the type qualified by
    /// the namespaces the alias is declared in — `using json =
    /// basic_json<>;` in `namespace nlohmann` is `("json",
    /// "nlohmann::basic_json", false)`, and so is a `typedef`. The flag says
    /// the alias is declared inside a function, where it holds alone.
    pub cpp_type_aliases: Vec<(String, String, bool)>,
    /// The line spans of a C++ file's `template <…>` declarations, outermost
    /// only: where a call's target depends on an instantiation the source
    /// does not write.
    pub cpp_template_spans: Vec<(u32, u32)>,
    /// The class templates a C++ file SPECIALIZES, by name: `template
    /// <typename F> class file_print_buffer<F, enable_if_t<…>>` gives
    /// `file_print_buffer`. Which declaration a use of the template reaches
    /// is then the template arguments', which the analysis does not weigh.
    pub cpp_specialized: Vec<String>,
    /// The same names as `typed_names`, typed by the first type ARGUMENT
    /// of what the source wrote: `Option<ArgAction>` records `ArgAction`.
    pub inner_typed_names: Vec<(u32, u32, String, String)>,
    /// Names bound to what an expression produced: `let x = f();` in Rust,
    /// `const x = f();` at the top of a TypeScript or JavaScript module.
    pub value_bindings: Vec<rust_lang::Binding>,
    /// Rust: `(line, name, parts)` of every function that returns a tuple,
    /// directly or inside an `Option`, a `Result` or an iterator's `Item` —
    /// each part's type name, comma-separated, empty where it is not one name.
    #[serde(default)]
    pub tuple_returns: Vec<(u32, String, String)>,
    /// Python: `(def line, name, what it provides)` of every pytest fixture
    /// whose returns — or yields — all construct one name.
    #[serde(default)]
    pub pytest_fixtures: Vec<(u32, String, String)>,
    /// TypeScript: the modules a file declares the types of itself, `declare
    /// module "png-chunk-text" { … }`.
    #[serde(default)]
    pub ambient_modules: Vec<String>,
    /// TypeScript: the members of the object a function returns, each naming
    /// a function declared inside it — `(the function, the key, the name the
    /// key holds)` for `return { getSnapshot, read: readDraft }`.
    #[serde(default)]
    pub returned_objects: Vec<(String, String, String)>,
    /// TypeScript: what a function or a name holds is what another function
    /// returns — `(start, end, the name, the function)`. A function written
    /// `(): ReturnType<typeof f>` or `return f()` covers the line it is
    /// declared on; a name annotated `ReturnType<typeof f>`, or with an alias
    /// of it, covers its region.
    #[serde(default)]
    pub returns_of: Vec<(u32, u32, String, String)>,
    /// PHP: the closures a class keeps in an array a property holds, and the
    /// calls of an element of such an array — what types a closure's
    /// parameters by the one site that calls it.
    #[serde(default)]
    pub php_kept_closures: Vec<php::KeptClosure>,
    /// See `php_kept_closures`.
    #[serde(default)]
    pub php_element_calls: Vec<php::ElementCall>,
    /// PHP: every write of a property a closed holder reads — see
    /// `crate::closed_holder`.
    #[serde(default)]
    pub php_holder_writes: Vec<php::HolderWrite>,
    /// PHP: `(class, property, hidden)` for each property declared, hidden
    /// where it is `private` or `protected` — see `crate::closed_holder`.
    #[serde(default)]
    pub php_declared_properties: Vec<(String, String, bool)>,
    /// PHP: what each function returns, by the whole name of its class —
    /// `(line, name, PhpParser.Builder.Function_)` — where
    /// `declaration_returns` keeps only its last segment.
    #[serde(default)]
    pub php_whole_returns: Vec<(u32, String, String)>,
    /// PHP: the methods whose every `return` hands back `$this` — `(line,
    /// name, "$this")`. A call of one is what its receiver was.
    #[serde(default)]
    pub php_this_handed_back: Vec<(u32, String, String)>,
    /// PHP: every write of an array a property holds, and every use of one
    /// that may write it — what decides the class of its elements.
    #[serde(default)]
    pub php_array_writes: Vec<php::arrays::ArrayWrite>,
    /// PHP: the methods written without a body, `(line, name, "abstract")`.
    #[serde(default)]
    pub php_bodiless: Vec<(u32, String, String)>,
    /// PHP: how many `namespace` declarations the file makes; the first is
    /// `file_package`.
    #[serde(default)]
    pub php_namespaces: usize,
    /// PHP: the type declarations written under a condition, `(line, name,
    /// "conditional")`.
    #[serde(default)]
    pub php_conditional_classes: Vec<(u32, String, String)>,
    /// PHP: the aliases the file's top level gives classes, `(alias,
    /// class)`, both whole: `class_alias(UseItem::class, Stmt\UseUse::class)`.
    #[serde(default)]
    pub php_class_aliases: Vec<(String, String)>,
    /// PHP: what each anonymous class extends or implements, whole.
    #[serde(default)]
    pub php_anonymous_bases: Vec<String>,
    /// PHP: the variables that hold an element of such an array wherever
    /// their callable binds them.
    #[serde(default)]
    pub php_element_reads: Vec<php::arrays::ElementRead>,
    /// Start lines of Python `def`/`class` definitions whose body's first
    /// statement is a docstring — documentation classification decided from the
    /// TREE at parse time (see [`python::collect_documented_definitions`]),
    /// keyed the same way as `Entity::line_number`.
    pub python_documented_lines: std::collections::HashSet<u32>,
    /// The file's scopes, the names each binds and what they hold where —
    /// see [`symbols`]. What a call's receiver IS at the call's own position,
    /// which the facts above answer only file-wide.
    pub symbols: symbols::FileSymbols,
}

/// Declared package / namespace name from a file's top-level nodes (Go / Java /
/// Kotlin / C#). The cross-file visibility key for those languages.
fn extract_file_package(
    tree: &tree_sitter::Tree,
    source: &str,
    language: Language,
) -> Option<String> {
    let kind_wanted: &[&str] = match language {
        Language::Go => &["package_clause"],
        Language::Java => &["package_declaration"],
        Language::Kotlin => &["package_header"],
        Language::CSharp => &["namespace_declaration", "file_scoped_namespace_declaration"],
        _ => return None,
    };
    let root = tree.root_node();
    let mut cur = root.walk();
    for child in root.named_children(&mut cur) {
        if !kind_wanted.contains(&child.kind()) {
            continue;
        }
        let name_node = child
            .child_by_field_name("name")
            .or_else(|| child.named_child(0));
        if let Some(n) = name_node {
            let text: String = source[n.byte_range()].split_whitespace().collect();
            if !text.is_empty() {
                return Some(text);
            }
        }
    }
    None
}

/// Ada context clauses (`with Pkg` / `use Pkg`) → leaf package names.
fn extract_ada_context(
    tree: &tree_sitter::Tree,
    source: &str,
) -> (
    std::collections::HashSet<String>,
    std::collections::HashSet<String>,
) {
    let mut withs = std::collections::HashSet::new();
    let mut uses = std::collections::HashSet::new();
    let root = tree.root_node();
    let mut cur = root.walk();
    let mut stack: Vec<tree_sitter::Node> = root.named_children(&mut cur).collect();
    while let Some(n) = stack.pop() {
        match n.kind() {
            "with_clause" | "use_clause" => {
                let mut c2 = n.walk();
                for id in n.named_children(&mut c2) {
                    if matches!(id.kind(), "identifier" | "selected_component") {
                        let text = &source[id.byte_range()];
                        let into = if n.kind() == "with_clause" {
                            &mut withs
                        } else {
                            &mut uses
                        };
                        // EVERY ANCESTOR, not only the leaf. `with
                        // Util.Streams.Files;` makes `Util.Streams` and `Util`
                        // visible too — Ada withs a child unit's parents with
                        // it, and 154 of ada-util's calls are written against
                        // a parent nobody names in a context clause.
                        into.extend(
                            text.split('.')
                                .map(|part| part.trim().to_string())
                                .filter(|part| !part.is_empty()),
                        );
                        // AND THE WHOLE PATH, which tells two packages of one
                        // leaf apart: PragmARC has a dozen `….Unprotected`.
                        if text.contains('.') {
                            into.insert(text.split_whitespace().collect());
                        }
                    }
                }
            }
            // EVERYWHERE, not only at the top of the file. Ada lets a `use`
            // clause sit in any declarative part, and `util-http-headers.adb`
            // writes `use Util.Strings;` inside the function that needs it —
            // descending only into `compilation_unit` saw none of those, and
            // every bare call they make came back unplaced.
            _ => {
                let mut c3 = n.walk();
                stack.extend(n.named_children(&mut c3));
            }
        }
    }
    (withs, uses)
}

/// The trailing identifier of a (possibly qualified/pointer) C/C++ declarator:
/// `A::B::foo` → `foo`, `*bar` → `bar`. `None` for operator/anonymous forms.
fn trailing_identifier(text: &str) -> Option<String> {
    let tail = text.rsplit("::").next().unwrap_or(text);
    let ident: String = tail
        .chars()
        .rev()
        .take_while(|c| c.is_alphanumeric() || *c == '_')
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    if ident.is_empty() || ident.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        None
    } else {
        Some(ident)
    }
}

/// The `::`-qualified scope a node sits in, innermost last: the enclosing
/// namespaces and class/struct/union bodies. Used to qualify a declaration so
/// `A::foo` and a global `foo` are distinguishable — a basename alone let a
/// declaration in ANY namespace satisfy a call into a different one.
pub(crate) fn c_cpp_enclosing_scope(node: tree_sitter::Node, source: &str) -> Vec<String> {
    let mut parts: Vec<String> = Vec::new();
    let mut cur = node.up();
    while let Some(n) = cur {
        if matches!(
            n.kind(),
            "namespace_definition" | "class_specifier" | "struct_specifier" | "union_specifier"
        ) && !an_inline_namespace(n)
        {
            if let Some(name) = n.child_by_field_name("name") {
                let text = source[name.byte_range()].trim();
                if !text.is_empty() {
                    parts.push(text.to_string());
                }
            }
        }
        cur = n.up();
    }
    parts.reverse();
    parts
}

/// Walk a C/C++ tree collecting the cross-TU call-gate evidence: function names
/// declared/defined (prototypes + definitions), and — for C++ — `using
/// namespace X;` / `using X::y;`. The `using` split is on node TEXT so it is
/// robust to grammar node-naming.
fn collect_c_cpp_evidence(
    tree: &tree_sitter::Tree,
    source: &str,
    names: &mut std::collections::HashSet<String>,
    using_ns: &mut std::collections::HashSet<String>,
    using_sym: &mut std::collections::HashSet<String>,
    includes: &mut Vec<CInclude>,
) {
    names.extend(names_declared_in_parentheses(source));
    let mut stack = vec![tree.root_node()];
    while let Some(n) = stack.pop() {
        match n.kind() {
            "preproc_include" => record_c_include(n, source, includes),
            "function_declarator" => record_c_declared_function(n, source, names),
            "using_declaration" => record_cpp_using(n, source, using_ns, using_sym),
            _ => {}
        }
        let mut cur = n.walk();
        for ch in n.named_children(&mut cur) {
            stack.push(ch);
        }
    }
}

/// Every function-like macro a C or C++ file defines, with the names its body
/// calls: `#define lua_pop(L,n) lua_settop(L, -(n)-1)` calls `lua_settop`.
///
/// clang reads the expansion, so `lua_pop(L, 1)` is a call to `lua_settop`
/// at that line, and a macro is no call at all. lua writes most of its calls
/// through macros: 3 939 of the calls clang records were written that way.
fn collect_c_macros(tree: &tree_sitter::Tree, source: &str) -> Vec<(String, Vec<String>)> {
    let mut found = Vec::new();
    walk_tree(tree.root_node(), &mut |node| {
        if node.kind() != "preproc_function_def" {
            return;
        }
        let Some(name) = node.child_by_field_name("name") else {
            return;
        };
        let parameters: Vec<&str> = node
            .child_by_field_name("parameters")
            .map(|p| {
                node_text(p, source)
                    .trim_matches(['(', ')'])
                    .split(',')
                    .map(str::trim)
                    .collect()
            })
            .unwrap_or_default();
        let body = node
            .child_by_field_name("value")
            .map(|v| node_text(v, source))
            .unwrap_or_default();
        found.push((
            node_text(name, source).to_string(),
            names_called_in(body, &parameters),
        ));
    });
    found
}

/// The identifiers a macro body writes before a `(`: what it calls, its own
/// parameters and the language's keywords aside.
fn names_called_in(body: &str, parameters: &[&str]) -> Vec<String> {
    const NOT_CALLS: &[&str] = &[
        "if",
        "while",
        "for",
        "switch",
        "return",
        "sizeof",
        "defined",
        "_Generic",
        "do",
        "alignof",
        "_Alignof",
        "offsetof",
        "typeof",
        "__typeof__",
        "cast",
    ];
    let mut found: Vec<String> = Vec::new();
    for (start, word) in words_of(body) {
        let after = &body[start + word.len()..];
        let called = after.trim_start().starts_with('(');
        let member = body[..start].trim_end().ends_with(['.', '>']);
        let a_name = !NOT_CALLS.contains(&word) && !parameters.contains(&word);
        if called && !member && a_name && !found.iter().any(|f| f == word) {
            found.push(word.to_string());
        }
    }
    found
}

/// Every identifier of a text, with where it starts.
fn words_of(text: &str) -> Vec<(usize, &str)> {
    let mut words = Vec::new();
    let mut start: Option<usize> = None;
    for (at, c) in text
        .char_indices()
        .chain(std::iter::once((text.len(), ' ')))
    {
        let in_word = c.is_ascii_alphanumeric() || c == '_';
        match (start, in_word) {
            (None, true) if !c.is_ascii_digit() => start = Some(at),
            (Some(from), false) => {
                words.push((from, &text[from..at]));
                start = None;
            }
            _ => {}
        }
    }
    words
}

/// The names a C header declares in parentheses, read off the text:
/// `LUA_API lua_Number (lua_version) (lua_State *L);`.
///
/// With a typedef for a return type, the grammar cannot tell that line from a
/// call of a call — `lua_Number(lua_version)(…)` — and reads the call. The
/// convention is lua's own, so that no function-like macro of the same name
/// can expand there, and what it writes is a declaration: a name alone in
/// parentheses, then the parameter list, then `;`.
fn names_declared_in_parentheses(source: &str) -> Vec<String> {
    source
        .lines()
        .filter_map(a_name_declared_in_parentheses)
        .collect()
}

/// The name one such line declares.
fn a_name_declared_in_parentheses(line: &str) -> Option<String> {
    let line = line.trim();
    if !line.ends_with(");") || line.starts_with('#') {
        return None;
    }
    let open = line.find('(')?;
    let close = open + line[open..].find(')')?;
    let name = line[open + 1..close].trim();
    let a_name = !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    let params_follow = line[close + 1..].trim_start().starts_with('(');
    let typed_before = line[..open]
        .trim_end()
        .ends_with(|c: char| c.is_ascii_alphanumeric() || c == '_' || c == '*');
    (a_name && params_follow && typed_before).then(|| name.to_string())
}

/// Record one `#include` directive with its quote style.
fn record_c_include(n: tree_sitter::Node, source: &str, includes: &mut Vec<CInclude>) {
    if let Some(path_node) = n.child_by_field_name("path") {
        let raw = &source[path_node.byte_range()];
        // `"x.h"` → quoted (search the including file's dir first);
        // `<x.h>` → angled (include roots only).
        let quoted = raw.starts_with('"');
        let target = raw
            .trim_matches(|c| c == '<' || c == '>' || c == '"')
            .to_string();
        if !target.is_empty() {
            includes.push(CInclude { target, quoted });
        }
    }
}

/// Record the scope-qualified name a `function_declarator` declares.
fn record_c_declared_function(
    n: tree_sitter::Node,
    source: &str,
    names: &mut std::collections::HashSet<String>,
) {
    let Some(decl) = n.child_by_field_name("declarator") else {
        return;
    };
    // `LUA_API int (lua_gettop) (lua_State *L);` — a name in parentheses, so
    // a function-like macro of that name cannot expand there. Read as written,
    // the declaration named nothing, and every call lua makes across its files
    // to such a function was refused as leaving the tree: 899 of them.
    let decl_text = source[decl.byte_range()]
        .trim()
        .trim_start_matches('(')
        .trim_end_matches(')')
        .trim();
    if let Some(leaf) = trailing_identifier(decl_text) {
        // Qualify with the enclosing namespaces/classes, plus any
        // qualifier written on the declarator itself
        // (`void A::foo()` out-of-line).
        let mut parts = c_cpp_enclosing_scope(n, source);
        if decl_text.contains("::") {
            // Qualifier segments written on the declarator, in
            // source order, excluding the trailing identifier.
            let segs: Vec<&str> = decl_text.split("::").collect();
            for seg in &segs[..segs.len() - 1] {
                if let Some(id) = trailing_identifier(seg) {
                    parts.push(id);
                }
            }
        }
        parts.push(leaf);
        names.insert(parts.join("::"));
    }
}

/// Record a C++ `using namespace X;` or `using X::y;` as its full path.
fn record_cpp_using(
    n: tree_sitter::Node,
    source: &str,
    using_ns: &mut std::collections::HashSet<String>,
    using_sym: &mut std::collections::HashSet<String>,
) {
    let body = source[n.byte_range()]
        .trim()
        .trim_start_matches("using")
        .trim();
    // Store the FULL path only. Inserting the leaf as an alias made
    // `using namespace X::A` indistinguishable from `using
    // namespace A`, so it wrongly authorized a call into an
    // unrelated top-level `A` — and `using B::foo` authorized any
    // `foo`. The consumer compares complete paths instead.
    if let Some(rest) = body.strip_prefix("namespace") {
        let path = rest.trim().trim_end_matches(';').trim();
        if !path.is_empty() {
            using_ns.insert(path.to_string());
        }
    } else {
        let path = body.trim_end_matches(';').trim();
        if !path.is_empty() {
            using_sym.insert(path.to_string());
        }
    }
}

/// Pre-materialize every per-file fact the serial resolution passes need from
/// the tree, so the tree can be dropped afterward (see [`PrematFacts`]). Called
/// in the parallel parse worker while the tree is hot.
/// The type `new T(…)` names, for a declaration that writes `var`.
///
/// `var reader = new JsonTextReader(sr)` writes its type as plainly as
/// `JsonTextReader reader = …` does — on the other side of the `=`. Reading
/// only the left side left 1 084 of Newtonsoft.Json's calls with no receiver
/// type at all.
pub(crate) fn constructed_type_name(node: tree_sitter::Node, source: &str) -> Option<String> {
    let value = initializer_of(node)?;
    // `x as T` and `x satisfies T` WRITE THE TYPE, as plainly as `x: T` does.
    // TypeScript uses them where a literal cannot carry its own annotation —
    // `const opts = {...} as InitOptions` — and reading only the left side left
    // those receivers with no type.
    if matches!(value.kind(), "as_expression" | "satisfies_expression") {
        let mut cursor = value.walk();
        let asserted = value.named_children(&mut cursor).last()?;
        return bare_type_name(asserted, source);
    }
    if !matches!(
        value.kind(),
        "object_creation_expression" | "new_expression"
    ) {
        return None;
    }
    let created = value
        .child_by_field_name("type")
        .or_else(|| value.child_by_field_name("constructor"))?;
    // `new commander.Command()` builds the `Command` of the module bound to
    // `commander`: kept dotted, for the resolver to follow the import.
    if created.kind() == "member_expression"
        && created
            .child_by_field_name("object")
            .is_some_and(|o| o.kind() == "identifier")
    {
        return Some(node_text(created, source).to_string());
    }
    bare_type_name(created, source)
}

/// What a declarator is initialised with, past the `=`.
fn initializer_of(node: tree_sitter::Node) -> Option<tree_sitter::Node> {
    let mut cursor = node.walk();
    let last = node.named_children(&mut cursor).last()?;
    if last.kind() != "equals_value_clause" {
        return Some(last);
    }
    let mut inner = last.walk();
    last.named_children(&mut inner).last()
}

/// How many arguments each call passes, and how many each declaration takes.
///
/// ONE WALK, EVERY GRAMMAR. A call is a node holding an argument list and a
/// declaration is a node holding a parameter list; every tree-sitter grammar
/// spells those with `argument` and `parameter` in the node's name. Counting
/// their named children needs no per-language code, which is why this is not
/// six functions like [`typed_names_of`] above.
#[allow(clippy::type_complexity)]
fn arities_of(tree: &tree_sitter::Tree, source: &str, language: Language) -> CountedCalls {
    let mut counted = CountedCalls::default();
    let mut cursor = tree.walk();
    // THE ANCESTORS TRAVEL WITH THE WALK. `Node::parent` descends again from
    // the root, so asking it for every call made a file nested 128 deep cost
    // 120 times what eight files nested 16 deep did. `up` holds the ancestors
    // of the node being read, outermost first; each node carries its depth,
    // and popping one cuts `up` back to the path that leads to it.
    let mut stack = vec![(tree.root_node(), 0usize)];
    let mut up: Vec<tree_sitter::Node> = Vec::new();
    // Ranked on the first lambda an argument list passes, never before.
    let lambdas = python::LambdaNames::of(tree.root_node());
    while let Some((node, depth)) = stack.pop() {
        up.truncate(depth);
        count_one_list(node, &up, source, language, &mut counted, &lambdas);
        up.push(node);
        for child in node.children(&mut cursor) {
            stack.push((child, depth + 1));
        }
    }
    counted
}

/// What one node adds to [`arities_of`]: a call's argument list, a call's
/// type arguments, or a declaration's parameter list, read with the node's
/// ancestors.
fn count_one_list(
    node: tree_sitter::Node,
    up: &[tree_sitter::Node],
    source: &str,
    language: Language,
    counted: &mut CountedCalls,
    lambdas: &python::LambdaNames<'_>,
) {
    if counted_as_a_construction(node, up, source, language, counted) {
        return;
    }
    let kind = node.kind();
    // `write<char>(out, 3)` holds TWO lists whose kind says `argument`:
    // the template arguments and the call's. Counting both gave the line
    // two different answers for one name, so it gave none.
    let is_types = kind.contains("type_argument") || kind.contains("template_argument");
    if kind.contains("argument") && !is_types {
        let lambda = language == Language::Kotlin && a_trailing_lambda(up).is_some();
        if let Some(site) = one_call_arity(node, up, lambda, source) {
            counted
                .4
                .extend(one_call_arguments(node, &site, source, lambdas));
            counted.6.extend(one_call_argument_shapes(
                node, &site, lambda, source, language,
            ));
            counted.0.push(site);
        }
    } else if matches!(kind, "type_argument_list" | "type_arguments") {
        counted.7.extend(one_call_type_arguments(node, up, source));
    } else if names_a_parameter_list(node, up.last().copied()) {
        if let Some(declared) = declaration_and_name(node, up, source) {
            counted
                .1
                .extend(one_declaration_arity(node, &declared, source, language));
            counted
                .2
                .extend(one_declaration_return(node, &declared, source, language));
            counted
                .3
                .extend(one_declaration_inner_return(&declared, source, language));
            counted
                .5
                .extend(one_declaration_parameter_types(node, &declared, up, source));
            counted.8.extend(one_declaration_type_parameters(&declared));
        }
    }
}

/// Whether the list is a C++ construction's, counted under its type's name.
fn counted_as_a_construction(
    node: tree_sitter::Node,
    up: &[tree_sitter::Node],
    source: &str,
    language: Language,
    counted: &mut CountedCalls,
) -> bool {
    let site = (language == Language::Cpp)
        .then(|| cpp::a_construction_arity(node, up, source))
        .flatten();
    site.map(|site| counted.0.push(site)).is_some()
}

/// The `(line, name, count)` of the type arguments a call writes:
/// `DeserializeObject<Foo>(json)` in C#, `tag<Annotation>(x)` in Kotlin. The
/// name is the identifier just before the list, under the node holding both.
fn one_call_type_arguments(
    list: tree_sitter::Node,
    up: &[tree_sitter::Node],
    source: &str,
) -> Option<(u32, String, usize)> {
    let holder = *up.last()?;
    if !matches!(holder.kind(), "generic_name" | "call_expression") {
        return None;
    }
    let before = named_sibling_before(list, holder)?;
    let name = match before.kind() {
        "identifier" | "simple_identifier" => node_text(before, source).to_string(),
        "navigation_expression" => called_expression_text(before, source)
            .rsplit('.')
            .next()
            .unwrap_or_default()
            .to_string(),
        _ => return None,
    };
    if name.is_empty() {
        return None;
    }
    Some((
        holder.start_position().row as u32 + 1,
        name,
        list.named_child_count(),
    ))
}

/// The `(line, name, count)` of a declaration's own type parameters: the
/// `<T>` on the declaration itself, not on the classes around it.
fn one_declaration_type_parameters(declared: &Declared) -> Option<(u32, String, usize)> {
    let (declaration, name) = (declared.node, declared.name.clone());
    // C++ WRITES THEM AROUND IT: `template <class T> bool XMLTest(…)` is a
    // `template_declaration` whose `parameters` list them.
    let around = declared
        .above
        .iter()
        .rev()
        .take_while(|n| {
            !matches!(
                n.kind(),
                "compound_statement" | "field_declaration_list" | "declaration_list"
            )
        })
        .find(|n| n.kind() == "template_declaration")
        .and_then(|t| t.child_by_field_name("parameters"));
    let count = declaration
        .child_by_field_name("type_parameters")
        .or_else(|| {
            a_small_nodes_children(declaration)
                .find(|c| matches!(c.kind(), "type_parameters" | "type_parameter_list"))
        })
        .or(around)
        .map_or(0, |list| list.named_child_count());
    Some((declaration.start_position().row as u32 + 1, name, count))
}

/// The `(line, name, first type ARGUMENT)` of what a declaration returns.
///
/// `fn get_num_args(&self) -> Option<ValueRange>` returns an `Option`, and
/// `Option` is declared in no tree measured here — what a call on the result
/// reaches is the `ValueRange` inside it. Both are recorded and the member
/// being looked for decides which one answers.
fn one_declaration_inner_return(
    declared: &Declared,
    source: &str,
    language: Language,
) -> Option<(u32, String, String)> {
    if language == Language::Java {
        return a_java_collection_returned(declared, source);
    }
    if language != Language::Rust {
        return None;
    }
    let (declaration, name) = (declared.node, declared.name.clone());
    let written = node_text(declaration.child_by_field_name("return_type")?, source);
    // A SLICE HOLDS ITS ELEMENT: `-> &[ClassUnicodeRange]` is read as the
    // collection `[ClassUnicodeRange]` by [`rust_returned_type`], and what a
    // loop or an `.iter()` over it hands on is the range.
    let element = rust_returned_type(written)
        .and_then(|outer| Some(outer.strip_prefix('[')?.strip_suffix(']')?.to_string()))
        .filter(|element| !element.is_empty());
    let held = match element {
        Some(element) => element,
        None => last_type_word(the_value_a_rust_type_holds(written)?)?,
    };
    Some((declaration.start_position().row as u32 + 1, name, held))
}

/// `List<TextNode> textNodes()`: `(line, textNodes, TextNode)`. Only a
/// collection of ONE type argument — a `Map`'s first is its key, not what
/// `get` hands back.
fn a_java_collection_returned(declared: &Declared, source: &str) -> Option<(u32, String, String)> {
    const ONE_ARGUMENT: &[&str] = &[
        "List",
        "ArrayList",
        "LinkedList",
        "Collection",
        "Iterable",
        "Iterator",
        "ListIterator",
        "Set",
        "HashSet",
        "LinkedHashSet",
        "SortedSet",
        "TreeSet",
        "Deque",
        "ArrayDeque",
        "Queue",
        "Optional",
        "Stream",
    ];
    let declaration = declared.node;
    let written = node_text(declaration.child_by_field_name("type")?, source);
    let outer = strip_type_arguments(written).trim();
    if !ONE_ARGUMENT.contains(&outer.rsplit('.').next().unwrap_or(outer)) {
        return None;
    }
    let inner = strip_type_arguments(first_type_argument(inside_the_type_arguments(written)?));
    let inner = inner.trim().rsplit('.').next()?.to_string();
    Some((
        declaration.start_position().row as u32 + 1,
        declared.name.clone(),
        inner,
    ))
}

/// What a Rust return type holds, past the wrappers a caller takes it out
/// of: the FIRST type argument, through `Option`, `Result`, `Box` and their
/// kind. `Result<Option<Frame<'a>>, V::Err>` holds a `Frame` — `?` and
/// `Some(x)` take it out — and never the error, which the last argument names.
fn the_value_a_rust_type_holds(written: &str) -> Option<&str> {
    const WRAPPERS: &[&str] = &[
        "Option", "Result", "Box", "Rc", "Arc", "Cow", "RefCell", "Cell",
    ];
    let mut inner = first_type_argument(inside_the_type_arguments(written)?);
    while let Some(next) = inside_the_type_arguments(inner) {
        let outer = strip_type_arguments(inner.trim().trim_start_matches('&').trim());
        let outer = outer.rsplit("::").next().unwrap_or(outer).trim();
        if !WRAPPERS.contains(&outer) {
            break;
        }
        inner = first_type_argument(next);
    }
    Some(inner)
}

/// The first of a list of type arguments, at the outer level:
/// `Option<Frame<'a>>` of `Option<Frame<'a>>, V::Err`. Lifetimes are passed.
fn first_type_argument(arguments: &str) -> &str {
    let mut depth = 0i32;
    let mut start = 0;
    for (at, ch) in arguments.char_indices() {
        match ch {
            '<' | '(' | '[' => depth += 1,
            '>' | ')' | ']' => depth -= 1,
            ',' if depth == 0 => {
                let part = arguments[start..at].trim();
                if !part.starts_with('\'') {
                    return part;
                }
                start = at + 1;
            }
            _ => {}
        }
    }
    arguments[start..].trim()
}

/// The declaration a parameter list belongs to, and the name it gives.
///
/// Up to three levels, because a grammar may wrap the list: TypeScript writes
/// `get: (u: string) => Prom` as a function TYPE inside an annotation inside
/// the member, and the name is on the member.
///
/// Read once per list from the ancestors of the walk, and handed to the five
/// readings of the declaration.
fn declaration_and_name<'t, 'u>(
    params: tree_sitter::Node<'t>,
    up: &'u [tree_sitter::Node<'t>],
    source: &str,
) -> Option<Declared<'t, 'u>> {
    let found = |at: usize, name: String| Declared {
        node: up[at],
        name,
        above: &up[..at],
    };
    let parent = up.len().checked_sub(1)?;
    if let Some(name) = name_before(up[parent], params, source) {
        return Some(found(parent, name));
    }
    for at in (parent.saturating_sub(3)..parent).rev() {
        if let Some(name) = declared_name(up[at], params, source) {
            return Some(found(at, name));
        }
    }
    None
}

/// The declaration a parameter list belongs to, the name it gives, and the
/// ancestors above it.
struct Declared<'t, 'u> {
    /// The declaration.
    node: tree_sitter::Node<'t>,
    /// The name it gives.
    name: String,
    /// Its ancestors, outermost first.
    above: &'u [tree_sitter::Node<'t>],
}

/// The name a declaration gives, whether it is written just before the
/// parameter list or BOUND to it.
///
/// `const makeArrow = (): Inst => …` writes `=` between the two, so reading
/// backwards from the `(` found the sign and stopped — and every arrow
/// function in TypeScript and JavaScript reported no name, so its return type
/// and its arity were recorded against nothing.
fn declared_name(
    declaration: tree_sitter::Node,
    params: tree_sitter::Node,
    source: &str,
) -> Option<String> {
    name_before(declaration, params, source).or_else(|| {
        declaration
            .child_by_field_name("name")
            .filter(|named| named.kind().contains("identifier"))
            .map(|named| node_text(named, source).to_string())
    })
}

/// What a declaration writes between its parameter list and its body.
///
/// The `=` that ends it is the one of `fn f() = expr`, NOT the one inside
/// `impl Iterator<Item = &Arg>`: cutting at that one read the return type of
/// every iterator-returning Rust function as `Item`.
fn before_the_body(tail: &str) -> &str {
    let mut depth = 0i32;
    let mut previous = ' ';
    for (at, ch) in tail.char_indices() {
        match ch {
            '<' => depth += 1,
            // `->` ends with a `>` and closes nothing.
            '>' if previous != '-' => depth -= 1,
            // `=>` IS NOT A BODY. `get: (input: string) => ResponsePromise` and
            // `const f = (): T => …` both write one, and cutting at that `=`
            // threw the return type away.
            '=' if depth == 0 && tail[at..].starts_with("=>") => {}
            '{' | ';' | '=' if depth == 0 => return &tail[..at],
            _ => {}
        }
        previous = ch;
    }
    tail
}

/// What the first `<…>` of a written type holds, brackets balanced.
fn inside_the_type_arguments(text: &str) -> Option<&str> {
    let open = text.find('<')?;
    let mut depth = 0i32;
    for (at, ch) in text[open..].char_indices() {
        depth += i32::from(ch == '<') - i32::from(ch == '>');
        if depth == 0 && ch == '>' {
            return Some(&text[open + 1..open + at]);
        }
    }
    None
}

/// What one walk of a tree counts: the calls, what each declaration takes, and
/// what each declaration returns.
type CountedCalls = (
    Vec<(u32, String, usize)>,
    Vec<(u32, String, Arity)>,
    Vec<(u32, String, String)>,
    Vec<(u32, String, String)>,
    Vec<(u32, String, Vec<String>)>,
    Vec<(u32, String, Vec<String>)>,
    Vec<(u32, String, Vec<ArgumentShape>)>,
    Vec<(u32, String, usize)>,
    Vec<(u32, String, usize)>,
);

/// What one argument of a call IS, as far as its syntax says: enough to
/// refuse an overload whose parameter cannot take it.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub(crate) enum ArgumentShape {
    /// A plain name, whose type the declaration two lines up may write.
    Name(String),
    /// A literal, and the type a literal of that spelling has: `String`,
    /// `int`, `long`, `double`, `float`, `char`, `boolean`, `null`.
    Literal(&'static str),
    /// A construction or a cast, with the type as written.
    Typed(String),
    /// A call, by the name it calls: its type is what the declaration the
    /// call reached says it returns.
    Call(String),
    /// `this` or `self`: the type the caller sits in.
    This,
    /// `JsonNull.INSTANCE`: a static field of a named type, whose type the
    /// type's own file wrote.
    Static(String, String),
    /// A lambda, a closure, a method reference: a function with no name,
    /// which no closed type and no `Object` parameter takes.
    Lambda,
    /// `*modifiers`, `...args`, `xs...`: a collection spread over a variadic
    /// parameter, which only a variadic declaration takes.
    Spread,
    /// Anything else: an expression the syntax does not type.
    Unknown,
}

/// [`ArgumentShape`] as the parse cache reads it back.
///
/// The derive cannot read `ArgumentShape` itself: serde treats a `&'static str`
/// field as BORROWED from the input, and would implement it for input that
/// lives forever only. A literal's type is read owned here, then interned.
#[derive(serde::Deserialize)]
enum StoredArgumentShape {
    Name(String),
    Literal(String),
    Typed(String),
    Call(String),
    This,
    Static(String, String),
    Lambda,
    Spread,
    Unknown,
}

impl<'de> serde::Deserialize<'de> for ArgumentShape {
    /// Read the owned form, then intern a literal's type.
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        Ok(
            match <StoredArgumentShape as serde::Deserialize>::deserialize(deserializer)? {
                StoredArgumentShape::Name(name) => ArgumentShape::Name(name),
                StoredArgumentShape::Literal(name) => ArgumentShape::Literal(
                    interned_literal(name).map_err(serde::de::Error::custom)?,
                ),
                StoredArgumentShape::Typed(name) => ArgumentShape::Typed(name),
                StoredArgumentShape::Call(name) => ArgumentShape::Call(name),
                StoredArgumentShape::This => ArgumentShape::This,
                StoredArgumentShape::Static(owner, name) => ArgumentShape::Static(owner, name),
                StoredArgumentShape::Lambda => ArgumentShape::Lambda,
                StoredArgumentShape::Spread => ArgumentShape::Spread,
                StoredArgumentShape::Unknown => ArgumentShape::Unknown,
            },
        )
    }
}

/// The node kinds that spread a collection over a variadic parameter.
const SPREAD_ARGUMENTS: &[&str] = &[
    "spread_expression",
    "spread_element",
    "list_splat",
    "variadic_argument",
];

/// The node kinds that are a function written in place, as an argument.
const LAMBDA_ARGUMENTS: &[&str] = &[
    "lambda_expression",
    "method_reference",
    "arrow_function",
    "function_expression",
    "closure_expression",
    "lambda_literal",
    "anonymous_method_expression",
    "lambda",
];

/// The node kinds that are a call, as an argument.
const CALL_ARGUMENTS: &[&str] = &[
    "method_invocation",
    "call_expression",
    "invocation_expression",
    "call",
];

/// The type a string literal has in each language: `"x"` is a `String` in
/// Java, a `&str` in Rust, a `char*` in C.
pub(crate) fn string_literal_type(language: Language) -> &'static str {
    match language {
        Language::Java | Language::Kotlin | Language::Ada => "String",
        Language::CSharp
        | Language::Go
        | Language::JavaScript
        | Language::TypeScript
        | Language::Tsx
        | Language::ArkTs
        | Language::Yaml
        | Language::Php
        | Language::External(_) => "string",
        Language::Rust | Language::Python => "str",
        Language::C | Language::Cpp => "char*",
    }
}

/// A literal's type, read back from the parse cache as the `&'static str` the
/// extractor hands out.
///
/// Each distinct spelling is leaked once and shared after that, so reading a
/// cache entry never grows memory past the handful of type names literals have.
/// A spelling longer than any of them is refused, which turns a damaged entry
/// into a cache miss instead of an allocation.
fn interned_literal(name: String) -> std::result::Result<&'static str, &'static str> {
    static NAMES: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<&'static str>>> =
        std::sync::OnceLock::new();
    if name.len() > 32 {
        return Err("not a literal type");
    }
    let mut names = NAMES
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(&known) = names.get(name.as_str()) {
        return Ok(known);
    }
    let leaked: &'static str = Box::leak(name.into_boxed_str());
    names.insert(leaked);
    Ok(leaked)
}

/// Whether a numeric literal's type is written in its spelling. Rust infers
/// it from the parameter — `1` is whatever integer the callee takes — so a
/// Rust literal refuses no overload.
fn numeric_literals_are_typed(language: Language) -> bool {
    !matches!(language, Language::Rust | Language::Python)
}

/// The type a boolean literal has in each language.
fn boolean_literal_type(language: Language) -> &'static str {
    match language {
        Language::Java
        | Language::Kotlin
        | Language::JavaScript
        | Language::TypeScript
        | Language::Tsx
        | Language::ArkTs
        | Language::Ada => "boolean",
        _ => "bool",
    }
}

/// The shape of one argument node.
fn argument_shape(node: tree_sitter::Node, source: &str, language: Language) -> ArgumentShape {
    let Some(node) = unwrapped_argument(node) else {
        return ArgumentShape::Unknown;
    };
    let text = source.get(node.byte_range()).unwrap_or("").trim();
    if let Some(literal) = literal_type(node.kind(), text, language) {
        return ArgumentShape::Literal(literal);
    }
    if let Some(shape) = an_argument_shape_beyond_a_name(node, source, language) {
        return shape;
    }
    match node.kind() {
        "this" | "self" => ArgumentShape::This,
        // Kotlin's `this`; a labelled `this@Outer` names another receiver.
        "this_expression" if text == "this" => ArgumentShape::This,
        "identifier" | "simple_identifier" | "field_identifier" => {
            ArgumentShape::Name(text.to_string())
        }
        "object_creation_expression" | "new_expression" | "cast_expression" => {
            a_construction_or_a_cast(node, source)
        }
        _ => ArgumentShape::Unknown,
    }
}

/// A construction or a cast, typed as it is written.
fn a_construction_or_a_cast(node: tree_sitter::Node, source: &str) -> ArgumentShape {
    node.child_by_field_name("type")
        .or_else(|| node.child_by_field_name("constructor"))
        .map(|t| ArgumentShape::Typed(type_spelling(source.get(t.byte_range()).unwrap_or(""))))
        .unwrap_or(ArgumentShape::Unknown)
}

/// The argument itself, out of the node Kotlin and C# wrap each one in.
fn unwrapped_argument(node: tree_sitter::Node) -> Option<tree_sitter::Node> {
    match node.kind() {
        // C#'s `this` is an unnamed keyword: `Visit(this)` has an argument
        // with no named child, and the keyword is the argument.
        "value_argument" | "argument" => last_named_child(node).or_else(|| {
            node.child(node.child_count().checked_sub(1)?)
                .filter(|keyword| keyword.kind() == "this")
        }),
        _ => Some(node),
    }
}

/// The shapes beyond a name, a literal and a construction: a call, a lambda,
/// `X.class`, a field of `this`, a string concatenation, a parenthesised
/// expression.
fn an_argument_shape_beyond_a_name(
    node: tree_sitter::Node,
    source: &str,
    language: Language,
) -> Option<ArgumentShape> {
    let kind = node.kind();
    if LAMBDA_ARGUMENTS.contains(&kind) {
        return Some(ArgumentShape::Lambda);
    }
    if SPREAD_ARGUMENTS.contains(&kind) {
        return Some(ArgumentShape::Spread);
    }
    if CALL_ARGUMENTS.contains(&kind) {
        return Some(a_cpp_named_cast(node, source).unwrap_or_else(|| {
            ArgumentShape::Call(node_text(call_site_name(node), source).to_string())
        }));
    }
    match kind {
        "parenthesized_expression" => node
            .named_child(0)
            .map(|inner| argument_shape(inner, source, language)),
        // `String.class` is a `Class`, Kotlin's `Strictfp::class` a `KClass`.
        "class_literal" | "callable_reference" | "navigation_expression"
            if a_class_reference(node, source).is_some() =>
        {
            a_class_reference(node, source)
        }
        "typeof_expression" => Some(ArgumentShape::Typed("Type".into())),
        "field_access" | "member_expression" | "member_access_expression" => {
            a_field_as_an_argument(node, source)
        }
        "binary_expression" | "unary_expression" | "conditional_expression" => {
            an_operation(node, source, language)
        }
        _ => None,
    }
}

/// `static_cast<int>(XML_SUCCESS)` is an `int`: a C++ named cast is of the
/// type it writes.
fn a_cpp_named_cast(node: tree_sitter::Node, source: &str) -> Option<ArgumentShape> {
    const CASTS: &[&str] = &[
        "static_cast",
        "reinterpret_cast",
        "const_cast",
        "dynamic_cast",
    ];
    let function = node.child_by_field_name("function")?;
    if function.kind() != "template_function" {
        return None;
    }
    let name = function.child_by_field_name("name")?;
    if !CASTS.contains(&node_text(name, source)) {
        return None;
    }
    let written = function.child_by_field_name("arguments")?.named_child(0)?;
    Some(ArgumentShape::Typed(type_spelling(node_text(
        written, source,
    ))))
}

/// An operation as an argument: `first != 0` is a `bool` in C++, whatever
/// `first` is, and a choice between two literals of one type has that type;
/// `"a" + b` is a string in the languages whose `+` concatenates one.
fn an_operation(
    node: tree_sitter::Node,
    source: &str,
    language: Language,
) -> Option<ArgumentShape> {
    if node.kind() == "conditional_expression" {
        return (language == Language::Cpp)
            .then(|| a_choice_of_one_type(node, source, language))
            .flatten();
    }
    let truth = (language == Language::Cpp)
        .then(|| a_cpp_truth_value(node, source))
        .flatten();
    truth.or_else(|| {
        (node.kind() == "binary_expression")
            .then(|| a_string_concatenation(node, source, language))
            .flatten()
    })
}

/// `expected ? "true" : "false"` is of the type both branches share, where
/// each is a literal or itself such a choice.
fn a_choice_of_one_type(
    node: tree_sitter::Node,
    source: &str,
    language: Language,
) -> Option<ArgumentShape> {
    let branch = |field: &str| {
        let written = node.child_by_field_name(field)?;
        match argument_shape(written, source, language) {
            ArgumentShape::Literal(typed) if typed != "null" => Some(typed),
            _ => None,
        }
    };
    let (yes, no) = (branch("consequence")?, branch("alternative")?);
    (yes == no).then_some(ArgumentShape::Literal(yes))
}

/// A C++ comparison, a logical `&&`, `||` or `!`: a `bool`. Any other
/// operator — `+`, `<<`, `*` — says nothing of its type.
fn a_cpp_truth_value(node: tree_sitter::Node, source: &str) -> Option<ArgumentShape> {
    const TRUTH: &[&str] = &[
        "==", "!=", "<", ">", "<=", ">=", "&&", "||", "!", "and", "or", "not",
    ];
    let operator = node.child_by_field_name("operator")?;
    TRUTH
        .contains(&node_text(operator, source))
        .then_some(ArgumentShape::Literal("bool"))
}

/// `this.name` is the field, whose type the class wrote; `JsonNull.INSTANCE`
/// a static field of a named type. A field of anything else is not read.
fn a_field_as_an_argument(node: tree_sitter::Node, source: &str) -> Option<ArgumentShape> {
    // Java's `field_access` names its halves `object` and `field`; C#'s
    // `member_access_expression` names them `expression` and `name`.
    let object = node
        .child_by_field_name("object")
        .or_else(|| node.child_by_field_name("expression"))?;
    let field = node
        .child_by_field_name("field")
        .or_else(|| node.child_by_field_name("property"))
        .or_else(|| node.child_by_field_name("name"))?;
    let field = node_text(field, source).to_string();
    match object.kind() {
        "this" | "self" => Some(ArgumentShape::Name(field)),
        "identifier" => Some(ArgumentShape::Static(
            node_text(object, source).to_string(),
            field,
        )),
        _ => None,
    }
}

/// A `+` with a string literal on either side, in a language where that
/// makes a string.
fn a_string_concatenation(
    node: tree_sitter::Node,
    source: &str,
    language: Language,
) -> Option<ArgumentShape> {
    if !matches!(
        language,
        Language::Java | Language::CSharp | Language::Kotlin | Language::TypeScript | Language::Tsx
    ) {
        return None;
    }
    let operator = node.child_by_field_name("operator")?;
    if node_text(operator, source) != "+" {
        return None;
    }
    let (left, right) = (
        node.child_by_field_name("left")?,
        node.child_by_field_name("right")?,
    );
    let a_string = |n: tree_sitter::Node| {
        STRING_LITERALS.contains(&n.kind())
            || (n.kind() == "binary_expression"
                && a_string_concatenation(n, source, language).is_some())
    };
    (a_string(left) || a_string(right))
        .then(|| ArgumentShape::Literal(string_literal_type(language)))
}

/// The node kinds that are an integer literal.
const INTEGER_LITERALS: &[&str] = &[
    "decimal_integer_literal",
    "hex_integer_literal",
    "octal_integer_literal",
    "binary_integer_literal",
    "integer_literal",
    "integer",
    "int_literal",
];
/// The node kinds that are a floating-point literal.
const FLOAT_LITERALS: &[&str] = &[
    "decimal_floating_point_literal",
    "hex_floating_point_literal",
    "float_literal",
    "float",
    "real_literal",
];
/// The node kinds that are a string literal.
const STRING_LITERALS: &[&str] = &[
    "string",
    "string_literal",
    "template_string",
    "interpreted_string_literal",
    "raw_string_literal",
    "verbatim_string_literal",
    "interpolated_string_expression",
    "concatenated_string",
];

/// The type a literal node has, or `None` where the node is not a literal
/// or the language leaves a literal's type to the parameter it is passed to.
fn literal_type(kind: &str, text: &str, language: Language) -> Option<&'static str> {
    let typed_numbers = numeric_literals_are_typed(language);
    if STRING_LITERALS.contains(&kind) {
        return Some(string_literal_type(language));
    }
    if INTEGER_LITERALS.contains(&kind) {
        if language == Language::CSharp {
            return Some(csharp_integer_literal_type(text));
        }
        return typed_numbers.then(|| integer_literal_type(text));
    }
    if FLOAT_LITERALS.contains(&kind) {
        return typed_numbers.then(|| float_literal_type(text));
    }
    match kind {
        "number_literal" | "number" => typed_numbers.then(|| number_literal_type(text)),
        "character_literal" | "char_literal" => Some("char"),
        "true" | "false" | "boolean_literal" | "boolean" => Some(boolean_literal_type(language)),
        "null" | "null_literal" | "nil" | "none" | "nullptr" => Some("null"),
        _ => None,
    }
}

/// A node's last named child.
pub(crate) fn last_named_child(node: tree_sitter::Node) -> Option<tree_sitter::Node> {
    let last = node.named_child_count().checked_sub(1)?;
    node.named_child(u32::try_from(last).ok()?)
}

/// `1` is an `int`, `1L` a `long`.
fn integer_literal_type(text: &str) -> &'static str {
    if text.ends_with(['l', 'L']) {
        "long"
    } else {
        "int"
    }
}

/// C#'s integer suffixes: `9UL` is a `ulong`, `9U` a `uint`, `9L` a `long`.
/// Read as Java's, `9UL` was a `long`, and once a `uint` stopped fitting
/// `long`-only rows it named `WriteValue(long)` for it.
fn csharp_integer_literal_type(text: &str) -> &'static str {
    let suffix: String = text
        .chars()
        .rev()
        .take_while(|c| matches!(c, 'u' | 'U' | 'l' | 'L'))
        .map(|c| c.to_ascii_lowercase())
        .collect();
    match (suffix.contains('u'), suffix.contains('l')) {
        (true, true) => "ulong",
        (true, false) => "uint",
        (false, true) => "long",
        (false, false) => "int",
    }
}

/// A grammar that spells every number one way: the text says which.
fn number_literal_type(text: &str) -> &'static str {
    if text.contains(['.', 'e', 'E']) && !text.starts_with("0x") {
        float_literal_type(text)
    } else {
        integer_literal_type(text)
    }
}

/// `1.0` is a `double`, `1.0f` a `float`.
fn float_literal_type(text: &str) -> &'static str {
    if text.ends_with(['f', 'F']) {
        "float"
    } else if text.ends_with(['m', 'M']) {
        // C#'s `1.1m` is a `decimal`, which no `double` parameter takes.
        "decimal"
    } else {
        "double"
    }
}

/// A type as the overload rule compares it: no whitespace, no type arguments,
/// no C++ qualifiers or references, and a TypeScript annotation without its
/// colon.
pub(crate) fn type_spelling(written: &str) -> String {
    let compact: String = written.split_whitespace().collect();
    let compact = compact.trim_start_matches(':');
    // `KClass<*>?` IS A NULLABLE `KClass`: the arguments sit before the mark,
    // and stripping only from a trailing `>` kept them, so the type matched
    // nothing spelled `KClass`. The mark is put back: a nullable value type
    // is still told from its value (`a_nullable_value_refuses`).
    let (body, nullable) = match compact.strip_suffix('?') {
        Some(body) if body.ends_with('>') => (body, true),
        _ => (compact, false),
    };
    let stripped = strip_type_arguments(body);
    let spelled = without_rust_lifetimes(stripped)
        .replace("const", "")
        .replace("mut", "")
        .replace("&&", "")
        .replace('&', "")
        .trim_end_matches("...")
        .to_string();
    if nullable {
        spelled + "?"
    } else {
        spelled
    }
}

/// `&'static str` without its `'static`: a lifetime says nothing about which
/// overload a call reaches.
fn without_rust_lifetimes(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut skipping = false;
    for c in text.chars() {
        if c == '\'' {
            skipping = true;
            continue;
        }
        if skipping && (c.is_alphanumeric() || c == '_') {
            continue;
        }
        skipping = false;
        out.push(c);
    }
    out
}

/// The `(line, name, parameter types)` of the declaration a parameter list
/// belongs to, each type as [`type_spelling`] writes it and blank where the
/// source writes none.
fn one_declaration_parameter_types(
    params: tree_sitter::Node,
    declared: &Declared,
    up: &[tree_sitter::Node],
    source: &str,
) -> Option<(u32, String, Vec<String>)> {
    let (declaration, name) = (declared.node, declared.name.clone());
    let generic = type_parameters_in_scope(up, source);
    let types: Vec<String> = parameter_entries(params, source)
        .into_iter()
        .map(|(child, _, _)| child)
        .filter(|child| {
            !matches!(child.kind(), "comment" | "self_parameter")
                && !is_not_an_argument(source.get(child.byte_range()).unwrap_or(""))
        })
        .map(|child| {
            let written = parameter_type(child, source);
            // A TYPE PARAMETER TAKES ANYTHING, and is spelled so: `UInt n`
            // under `template <typename UInt>`, `T item` under `<T>`.
            let bare = written.rsplit(['.', ':']).next().unwrap_or(&written);
            let bare = bare.trim_end_matches(['*', '&', '[', ']']);
            if generic.iter().any(|g| g == bare) {
                "?".to_string()
            } else {
                written
            }
        })
        .collect();
    Some((declaration.start_position().row as u32 + 1, name, types))
}

/// The named children of a node that has few of them — a declaration's
/// header — and none of a node that has many, which is a module or a body
/// and holds no type parameter list of its own.
fn a_small_nodes_children(node: tree_sitter::Node) -> impl Iterator<Item = tree_sitter::Node> {
    let few = node.named_child_count() <= 16;
    let mut cursor = node.walk();
    let children: Vec<tree_sitter::Node> = if few {
        node.named_children(&mut cursor).collect()
    } else {
        Vec::new()
    };
    children.into_iter()
}

/// The type parameters the declarations around a parameter list bring into
/// scope: a Java, C#, Kotlin or TypeScript `<T, U extends X>`, on the
/// declaration and on every class around it.
///
/// NOT a C++ `template <typename T>`: a template parameter is decided at
/// instantiation, by deduction and by `enable_if`, and spelling it as "takes
/// anything" made 38 of fmt's overload sets ambiguous that the written
/// spelling told apart. There it stays the name it is written as.
fn type_parameters_in_scope(up: &[tree_sitter::Node], source: &str) -> Vec<String> {
    const LISTS: &[&str] = &["type_parameters"];
    const NAMES: &[&str] = &["type_identifier", "identifier", "simple_identifier"];
    let mut found = Vec::new();
    for &scope in up.iter().rev() {
        // THE FIELD, never a scan of the children: a module of 26 000
        // functions is an ancestor of every parameter list in it, and scanning
        // its children once per function read 700 million nodes.
        // C++ WRITES ITS OWN: `template <class T>` is a `template_declaration`
        // whose `parameters` are a `template_parameter_list`.
        let cpp = (scope.kind() == "template_declaration")
            .then(|| scope.child_by_field_name("parameters"))
            .flatten();
        let lists = scope
            .child_by_field_name("type_parameters")
            .into_iter()
            .chain(cpp)
            .chain(a_small_nodes_children(scope).filter(|c| LISTS.contains(&c.kind())));
        for list in lists {
            let mut inner = list.walk();
            for parameter in list.named_children(&mut inner) {
                // The parameter's own name is its first name; a bound
                // (`extends X`) comes after it.
                let named = match parameter.kind() {
                    k if NAMES.contains(&k) => Some(parameter),
                    _ => first_of_kind(parameter, NAMES),
                };
                if let Some(n) = named {
                    found.push(node_text(n, source).to_string());
                }
            }
        }
    }
    found
}

/// The type a parameter node writes: its `type` field, or the first child the
/// grammar calls a type.
fn parameter_type(param: tree_sitter::Node, source: &str) -> String {
    let typed = param
        .child_by_field_name("type")
        .or_else(|| first_type_child(param));
    let Some(mut typed) = typed else {
        return String::new();
    };
    if typed.kind() == "type_annotation" {
        if let Some(inner) = typed.named_child(0) {
            typed = inner;
        }
    }
    type_spelling(source.get(typed.byte_range()).unwrap_or(""))
}

/// The first child a grammar calls a type.
fn first_type_child(param: tree_sitter::Node) -> Option<tree_sitter::Node> {
    let mut cursor = param.walk();
    let found = param.named_children(&mut cursor).find(|c| {
        c.kind().ends_with("type")
            || c.kind().ends_with("type_identifier")
            || c.kind() == "type_annotation"
    });
    found
}

/// The `(line, name, argument shapes)` of one call.
fn one_call_argument_shapes(
    args: tree_sitter::Node,
    site: &(u32, String, usize),
    lambda: bool,
    source: &str,
    language: Language,
) -> Option<(u32, String, Vec<ArgumentShape>)> {
    let (line, name, count) = site.clone();
    if count == 0 {
        return None;
    }
    let mut cursor = args.walk();
    let mut shapes: Vec<ArgumentShape> = args
        .named_children(&mut cursor)
        .filter(|c| c.kind() != "comment")
        .map(|child| argument_shape(child, source, language))
        .collect();
    if lambda {
        shapes.push(ArgumentShape::Lambda);
    }
    Some((line, name, shapes))
}

/// The `(line, name, returned type)` of the declaration a parameter list
/// belongs to.
fn one_declaration_return(
    params: tree_sitter::Node,
    declared: &Declared,
    source: &str,
    language: Language,
) -> Option<(u32, String, String)> {
    let (declaration, name) = (declared.node, Some(declared.name.clone()));
    let returned = returned_type(declared, params, source, language)?;
    Some((declaration.start_position().row as u32 + 1, name?, returned))
}

/// The type a declaration says it returns.
///
/// Languages put it on BOTH sides of the parameter list: after it in Rust
/// (`-> i32`), Kotlin and TypeScript (`: Int`), Go and C++ with a trailing
/// return; before the name in Java, C# and ordinary C++ (`public String
/// describe()`). Both are read, the near side first.
fn returned_type(
    declared: &Declared,
    params: tree_sitter::Node,
    source: &str,
    language: Language,
) -> Option<String> {
    after_the_parameters(declared.node, params, source, language)
        // Only Java, C# and C/C++ write a type before the name. Elsewhere what
        // stands there is a keyword: Python's `def`, and TypeScript's
        // `function`, which read as a type made every call on what an
        // unannotated `function createStore()` returns leave the tree.
        .or_else(|| {
            matches!(
                language,
                Language::Java | Language::CSharp | Language::C | Language::Cpp
            )
            .then(|| before_the_name(declared, params, source))
            .flatten()
        })
        // `function createUseBuilder($name) { return new Builder\Use_($name); }`
        // in PHP writes no return type, and every return builds the class.
        .or_else(|| {
            (language == Language::Php)
                .then(|| php::what_every_return_builds(declared.node, source))
                .flatten()
        })
        .or_else(|| {
            (language == Language::JavaScript)
                .then(|| {
                    the_jsdoc_return(declared.node, source)
                        .or_else(|| the_local_a_function_builds_and_returns(declared.node, source))
                })
                .flatten()
        })
        .map(|found| the_class_this_names(found, declared, source, language))
        .filter(|found| !NOT_A_TYPE.contains(&found.as_str()))
}

/// `command(name: string): this;` RETURNS THE CLASS IT IS DECLARED IN — the
/// way every chainable method of a TypeScript declaration file is written.
/// Read as a type named `this`, the chain stopped at the first link.
/// PHP's `: static` and `: self` name it too.
fn the_class_this_names(
    found: String,
    declared: &Declared,
    source: &str,
    language: Language,
) -> String {
    let names_the_class = match language {
        Language::Php => matches!(found.as_str(), "self" | "static"),
        _ => {
            found == "this" && (language.is_typescript_family() || language == Language::JavaScript)
        }
    };
    if !names_the_class {
        return found;
    }
    declared
        .above
        .iter()
        .rev()
        .find(|n| {
            matches!(
                n.kind(),
                "class_declaration"
                    | "abstract_class_declaration"
                    | "interface_declaration"
                    | "class"
                    | "trait_declaration"
                    | "enum_declaration"
            )
        })
        .and_then(|class| class.child_by_field_name("name"))
        .map(|name| node_text(name, source).to_string())
        .unwrap_or(found)
}

/// The type a JavaScript function returns where it always returns one local
/// that `new` built: `const program = new commander.Command(); …; return
/// program;` — how a test file writes its `makeCommand()`.
fn the_local_a_function_builds_and_returns(
    function: tree_sitter::Node,
    source: &str,
) -> Option<String> {
    let body = function.child_by_field_name("body")?;
    let mut returned: Option<String> = None;
    let mut declarators = Vec::new();
    let mut stack = vec![body];
    while let Some(node) = stack.pop() {
        match node.kind() {
            // A NESTED FUNCTION RETURNS FOR ITSELF.
            "function_declaration"
            | "function_expression"
            | "arrow_function"
            | "method_definition" => continue,
            "return_statement" => {
                let value = node.named_child(0).filter(|v| v.kind() == "identifier")?;
                let name = node_text(value, source).to_string();
                if returned.get_or_insert_with(|| name.clone()) != &name {
                    return None;
                }
            }
            "variable_declarator" => declarators.push(node),
            _ => {}
        }
        let mut cursor = node.walk();
        stack.extend(node.named_children(&mut cursor));
    }
    let returned = returned?;
    let mut built = declarators.into_iter().filter(|d| {
        d.child_by_field_name("name")
            .is_some_and(|n| node_text(n, source) == returned)
    });
    let declarator = built.next()?;
    if built.next().is_some() {
        return None;
    }
    // THE CLASS BY ITS OWN NAME: `commander.Command` names it through a
    // namespace the caller of the function does not import.
    let built = constructed_type_name(declarator, source)?;
    Some(built.rsplit('.').next().unwrap_or(&built).to_string())
}

/// The type a JSDoc comment says a JavaScript function returns: `@return
/// {Command} \`this\` command for chaining`, `@returns Command`.
///
/// The TypeScript checker reads JSDoc in a `.js` file as it reads an
/// annotation, and commander.js writes one on every method of `Command`: read
/// as nothing, every call chained on `program.option(…)` was unplaced.
fn the_jsdoc_return(declaration: tree_sitter::Node, source: &str) -> Option<String> {
    let holder = declaration
        .up()
        .filter(|p| p.kind() == "export_statement")
        .unwrap_or(declaration);
    let comment = holder
        .prev_named_sibling()
        .filter(|c| c.kind() == "comment")?;
    let text = node_text(comment, source);
    let after = text
        .split("@returns")
        .nth(1)
        .or_else(|| text.split("@return").nth(1))?
        .trim_start();
    let written = match after.strip_prefix('{') {
        Some(rest) => rest.split('}').next()?,
        None => after.split_whitespace().next()?,
    };
    the_one_type_or_nothing(written.trim())
}

/// Words that stand where a type would and name none.
const NOT_A_TYPE: &[&str] = &[
    "void",
    "auto",
    "var",
    "new",
    "return",
    "class",
    "struct",
    "record",
    "enum",
    "interface",
    "operator",
    "public",
    "private",
    "protected",
    "static",
    "final",
    "abstract",
    "override",
    "virtual",
    "inline",
    "constexpr",
    "async",
    "unsafe",
    "extern",
    "pub",
    "fn",
    "fun",
    "func",
    "def",
    "template",
    "typename",
    "friend",
    "explicit",
    "synchronized",
    "native",
    "default",
    "sealed",
    "partial",
    "readonly",
    "const",
    "volatile",
    "mutable",
    "suspend",
    "internal",
    "open",
    "get",
    "set",
    "init",
];

/// The return type of a language whose grammar names it, `None` for the
/// others.
///
/// PYTHON'S BODY FOLLOWS A COLON, which the cut in [`after_the_parameters`]
/// does not know: read as text, the "type" was the last word of the
/// function's body, right only where the body happened to end `return
/// TaskConfig()`. A RUST `where` CLAUSE FOLLOWS THE RETURN TYPE, and its last
/// word is a bound: `-> ClassUnicode where I: IntoIterator<Item =
/// ClassUnicodeRange>` returns a `ClassUnicode`. PHP's `: ?UuidInterface`
/// too, where a union names a class only with `null` beside it.
fn the_return_type_the_grammar_names(
    declaration: tree_sitter::Node,
    source: &str,
    language: Language,
) -> Option<Option<String>> {
    let read: fn(&str) -> Option<String> = match language {
        Language::Python => python_returned_type,
        Language::Rust => rust_returned_type,
        Language::Php => php::returned_class,
        _ => return None,
    };
    Some(
        declaration
            .child_by_field_name("return_type")
            .and_then(|written| read(node_text(written, source))),
    )
}

/// `-> T`, `: T` or Go's bare `T`, written after the parameter list.
fn after_the_parameters(
    declaration: tree_sitter::Node,
    params: tree_sitter::Node,
    source: &str,
    language: Language,
) -> Option<String> {
    if let Some(named) = the_return_type_the_grammar_names(declaration, source, language) {
        return named;
    }
    // WHAT FOLLOWS `)` IS ONLY A TYPE WHERE THE LANGUAGE PUTS IT THERE. C++
    // writes a member-initialiser list after `)` with the same `:`, and Java
    // writes `throws IOException` — reading either as a return type names a
    // class the declaration does not return. Decided before the text is read:
    // what parse recovery makes of `x()()()…` in Java is thousands of
    // declarations, each followed by the rest of the chain.
    let opens: &[&str] = match language {
        Language::Rust | Language::Cpp => &["->"],
        // `get: (input: string) => ResponsePromise` — a FUNCTION TYPE writes
        // its result after an arrow, and that is how a TypeScript interface
        // declares a callable member.
        Language::Kotlin | Language::TypeScript | Language::Tsx | Language::ArkTs => &[":", "=>"],
        Language::Go => &[""],
        // `function Create (Name : in String) return Logger` — Ada writes the
        // word out.
        Language::Ada => &["return"],
        _ => return None,
    };
    let tail = source.get(params.end_byte()..declaration.end_byte())?;
    let tail = before_the_body(tail).trim();
    let written = opens.iter().find_map(|open| tail.strip_prefix(open))?;
    if language.is_typescript_family() {
        // `ReturnType<this['createCommand']>` IS WHAT A METHOD OF THE CLASS
        // RETURNS, which a declaration file uses to let a subclass's factory
        // decide: read as the class itself, a chain on `command(…)` goes on.
        if written.trim_start().starts_with("ReturnType<this[") {
            return Some("this".to_string());
        }
        return the_one_type_or_nothing(written);
    }
    last_type_word(written)
}

/// The one type a TypeScript return annotation names, `null` and `undefined`
/// aside: `getRoot(): RootMenu | null` returns a `RootMenu` or nothing. Read
/// as text, the last word was `null`, and every call made on the result was
/// said to leave the tree. Two real members name two possible declarations,
/// and that is refused.
pub(crate) fn the_one_type_or_nothing(written: &str) -> Option<String> {
    let (mut depth, mut start, mut members) = (0i32, 0usize, Vec::new());
    for (at, c) in written.char_indices() {
        match c {
            '<' | '(' | '[' | '{' => depth += 1,
            '>' | ')' | ']' | '}' => depth -= 1,
            '|' if depth == 0 => {
                members.push(&written[start..at]);
                start = at + 1;
            }
            _ => {}
        }
    }
    members.push(&written[start..]);
    let mut real = members
        .into_iter()
        .map(str::trim)
        .filter(|m| !m.is_empty() && !matches!(*m, "null" | "undefined"));
    let only = real.next()?;
    real.next()
        .is_none()
        .then(|| last_type_word(only))
        .flatten()
}

/// The one type a Python return annotation names.
///
/// `-> TaskConfig | None` and `-> Optional[TaskConfig]` return a
/// `TaskConfig` or nothing, and a call made on the result reached the
/// `TaskConfig` — calling a method on `None` raises. Read as text, the last
/// word was `None` or `Optional`, and every call chained onto such a result
/// was answered as leaving the tree. Two real members, `-> A | B`, name two
/// possible declarations: that is refused, where the last word picked `B`.
fn python_returned_type(written: &str) -> Option<String> {
    let written = written.trim();
    if let Some(inner) = written
        .strip_prefix("Optional[")
        .or_else(|| written.strip_prefix("typing.Optional["))
        .and_then(|rest| rest.strip_suffix(']'))
    {
        return python_returned_type(inner);
    }
    let mut members = Vec::new();
    let (mut depth, mut start) = (0i32, 0usize);
    for (at, c) in written.char_indices() {
        match c {
            '[' | '(' => depth += 1,
            ']' | ')' => depth -= 1,
            '|' if depth == 0 => {
                members.push(&written[start..at]);
                start = at + 1;
            }
            _ => {}
        }
    }
    members.push(&written[start..]);
    let mut real = members
        .into_iter()
        .map(str::trim)
        .filter(|m| !matches!(*m, "None" | "'None'" | "\"None\""));
    let only = real.next()?;
    if real.next().is_some() {
        return None;
    }
    // `list[Step]` IS A LIST. Its argument says what an element is, which a
    // call on the list itself does not reach.
    let named = last_type_word(only.split('[').next().unwrap_or(only))?;
    // `-> Any` SAYS NOTHING. Read as a type, a call on the result was
    // answered as leaving the tree, when it may well reach a class of it.
    (!matches!(named.as_str(), "Any" | "object")).then_some(named)
}

/// `public String describe`, written before the name: the identifier just
/// before it.
///
/// CLIMBING, because the node that holds the parameter list is not always the
/// node that holds the type. C++ nests `parameter_list` under a
/// `function_declarator` that starts at the name, and the `Inner` of
/// `Inner make()` is one level further out — so every C++ return type read
/// this way came back empty.
fn before_the_name(declared: &Declared, params: tree_sitter::Node, source: &str) -> Option<String> {
    std::iter::once(declared.node)
        .chain(declared.above.iter().rev().copied())
        .take(3)
        .find_map(|node| type_before(node, params, source))
}

/// The type written between one node's start and the declaration's name.
fn type_before(node: tree_sitter::Node, params: tree_sitter::Node, source: &str) -> Option<String> {
    let head = source.get(node.start_byte()..params.start_byte())?;
    let head = strip_type_arguments(head.trim_end());
    // Drop the declaration's own name; what is left ends with its type. The
    // character that ends it may be several bytes long, so the slice ends
    // after its last byte, not its first.
    let (at, ends) = head
        .trim_end()
        .char_indices()
        .rev()
        .find(|(_, c)| !(c.is_alphanumeric() || *c == '_'))?;
    last_type_word(without_the_owner(&head[..at + ends.len_utf8()]))
}

/// A C++ member defined outside its class names the class before its own
/// name: `const char* XMLElement::GetText()` returns a `const char*`, and the
/// `XMLElement::` in front of the name is the owner, not the type.
fn without_the_owner(head: &str) -> &str {
    let mut rest = head.trim_end();
    while let Some(owner) = rest.strip_suffix("::") {
        rest = owner
            .trim_end()
            .trim_end_matches(|c: char| c.is_alphanumeric() || c == '_')
            .trim_end();
    }
    rest
}

/// What a Rust `-> T` returns, by name: [`last_type_word`], except that a
/// SLICE OR AN ARRAY is not its element. regex-syntax's `fn ranges(&self)
/// -> &[ClassUnicodeRange]`, read to its last word, made `rs.len()` the
/// range's own `len` instead of the slice's. It is kept as `[T]`, which the
/// analysis reads as a collection; a tuple names no one type.
fn rust_returned_type(text: &str) -> Option<String> {
    let mut bare = text.trim();
    loop {
        let before = bare;
        bare = bare.trim_start_matches('&').trim_start();
        if let Some(rest) = bare.strip_prefix('\'') {
            bare = rest
                .trim_start_matches(|c: char| c.is_alphanumeric() || c == '_')
                .trim_start();
        }
        bare = bare.strip_prefix("mut ").unwrap_or(bare).trim_start();
        if bare == before {
            break;
        }
    }
    if bare.starts_with('(') {
        return None;
    }
    let Some(inner) = bare.strip_prefix('[') else {
        return last_type_word(text);
    };
    let element = inner
        .split(';')
        .next()
        .unwrap_or(inner)
        .trim_end_matches(']');
    Some(format!("[{}]", last_type_word(element).unwrap_or_default()))
}

/// The last type name in a fragment: `const std::vector<int>&` → `vector`.
fn last_type_word(text: &str) -> Option<String> {
    let text = strip_type_arguments(text.trim().trim_end_matches(['&', '*', '?']).trim_end());
    // `byte[] HexToBytes(…)` RETURNS AN ARRAY, which the overload pass must
    // see: `WriteValue(byte[])` takes it and `WriteValue(byte)` does not.
    let brackets = if text.ends_with("[]") { "[]" } else { "" };
    // A TYPE SITS A FEW SEPARATORS FROM THE END — `[]`, `*`, `&`, spaces —
    // and each separator is one empty part here. Without a bound, a fragment
    // of nothing but punctuation was read back to its first word: thousands
    // of the declarations parse recovery makes of `x()()()…` each read the
    // whole chain.
    let word = text
        .rsplit(|c: char| !(c.is_alphanumeric() || c == '_'))
        .take(256)
        .find(|part| !part.is_empty())?;
    (!word.is_empty() && !word.chars().next()?.is_numeric()).then(|| format!("{word}{brackets}"))
}

/// Is this node the whole parameter list of a declaration?
///
/// Ada calls it `formal_part` and every other grammar here spells it with
/// `parameter` in the name. Its CHILDREN are `parameter_specification`, which
/// also matches, so the child is left to the list it belongs to — otherwise
/// `function Create (Name : in String) return Logger` was read from the one
/// parameter outward and its `return` never came into view.
fn names_a_parameter_list(node: tree_sitter::Node, parent: Option<tree_sitter::Node>) -> bool {
    let kind = node.kind();
    if kind == "formal_part" {
        return true;
    }
    // A FUNCTION TYPE'S OWN LIST is not the declaration's: `builderAction:
    // CodeWriter.() -> Unit` holds a `function_type_parameters` of none, and
    // reading it gave the declaration a second arity of zero.
    if !kind.contains("parameter")
        || kind.contains("type_parameter")
        || kind == "function_type_parameters"
    {
        return false;
    }
    // A `catch (IOException e)` IS NOT A DECLARATION'S PARAMETER LIST. Its
    // node is spelled like one, nothing names it, and the walk that looks for
    // a name climbed to the enclosing METHOD — so every method with a handler
    // in its body was recorded a second time, with the handler's one
    // parameter as its own.
    if kind.starts_with("catch") || parent.is_some_and(|p| p.kind().starts_with("catch")) {
        return false;
    }
    // A PARAMETER IS NOT A PARAMETER LIST. TypeScript spells one
    // `required_parameter`, which contains the word — so `head(u: string):
    // Prom` was read once from its list and again from `u`, and the second
    // reading said the declaration returns `head`. Two answers for one name is
    // no answer, and every interface member lost its return type.
    parent.is_none_or(|p| p.kind() != "formal_part" && !p.kind().contains("parameter"))
}

/// What a declaration's parameter list accepts: `(declared, fewest, most)`.
///
/// `most` is [`usize::MAX`] for a variadic. The three differ because a
/// defaulted parameter is declared and need not be passed, and a call that
/// passes fewer than `fewest` cannot be this declaration — which is the only
/// thing this is asked.
pub(crate) type Arity = (usize, usize, usize);

/// The `(line, name, arity)` of the declaration a parameter list belongs to.
fn one_declaration_arity(
    params: tree_sitter::Node,
    declared: &Declared,
    source: &str,
    language: Language,
) -> Option<(u32, String, Arity)> {
    let (declaration, name) = (declared.node, Some(declared.name.clone()));
    Some((
        declaration.start_position().row as u32 + 1,
        name?,
        arity_of(params, source, language),
    ))
}

/// Read a parameter list: how many, how many may be left out, is it variadic.
fn arity_of(params: tree_sitter::Node, source: &str, language: Language) -> Arity {
    // EACH variadic entry may take nothing: `render(self, *args, **kwargs)`
    // is called with no argument at all, and subtracting one of the two left
    // it requiring one.
    let (mut declared, mut optional, mut variadic) = (0usize, 0usize, 0usize);
    for (child, takes_any, left_out) in parameter_entries(params, source) {
        let text = source
            .get(child.start_byte()..child.end_byte())
            .unwrap_or("");
        // `int leaf_fn(void)` TAKES NOTHING. C spells an empty parameter list
        // that way, and counting the `void` as a parameter made every call to
        // it look like it passed one too few.
        //
        // A RECEIVER IS NOT AN ARGUMENT. Python declares `self` and Rust
        // `&self` in the parameter list, and `obj.m(a)` passes one argument to
        // a declaration that names two — ten of click's probes were refused
        // for that alone. Rust's grammar names the receiver itself, which is
        // what catches `&'a self` and `self: Box<Self>`: read as text they
        // looked like an argument, and every method declaring a lifetime on
        // its receiver seemed to take one more than any call passed.
        if child.kind() == "comment" || child.kind() == "self_parameter" || is_not_an_argument(text)
        {
            continue;
        }
        declared += parameters_in(child, language);
        if takes_any {
            variadic += 1;
        } else if left_out {
            optional += 1;
        }
    }
    // JAVASCRIPT DOES NOT CHECK THE COUNT. A missing argument is `undefined`
    // and an extra one reaches `arguments`, so neither bound means anything
    // there — saying so is what keeps 28 of excalidraw's calls placed.
    if language.is_typescript_family() || language == Language::JavaScript {
        return (declared, 0, usize::MAX);
    }
    let most = if variadic > 0 { usize::MAX } else { declared };
    (declared, declared.saturating_sub(optional + variadic), most)
}

/// How many parameters one entry of a parameter list declares.
///
/// GO GROUPS NAMES UNDER ONE TYPE. `func configEnvVar(name, suffix string)` is
/// one `parameter_declaration` holding two parameters, and counting it once
/// made every two-argument call to it look like one too many: cobra's
/// `configEnvVar` was refused at every call. Every other entry is one.
fn parameters_in(entry: tree_sitter::Node, language: Language) -> usize {
    if language != Language::Go || entry.kind() != "parameter_declaration" {
        return 1;
    }
    let mut names = entry.walk();
    entry
        .children_by_field_name("name", &mut names)
        .count()
        .max(1)
}

/// The parameters of a list, each with whether it takes any number of
/// arguments and whether a call may leave it out.
///
/// KOTLIN WRITES THE MODIFIER AND THE DEFAULT BESIDE THE PARAMETER. Its
/// grammar flattens `vararg args: Any?` into a `parameter_modifiers` node
/// followed by the `parameter`, and `nonWrapping: Boolean = false` into the
/// `parameter` followed by the expression — three named children for two
/// parameters, so `add(format, vararg args)` counted three and took exactly
/// three, and 182 of KotlinPoet's calls fitted no declaration.
fn parameter_entries<'t>(
    params: tree_sitter::Node<'t>,
    source: &str,
) -> Vec<(tree_sitter::Node<'t>, bool, bool)> {
    let mut cursor = params.walk();
    let flattened = params.kind() == "function_value_parameters";
    let mut entries: Vec<(tree_sitter::Node<'t>, bool, bool)> = Vec::new();
    let mut variadic_next = false;
    for child in params.named_children(&mut cursor) {
        let text = source.get(child.byte_range()).unwrap_or("");
        match child.kind() {
            // C# WRITES `params JsonConverter[] converters` STRAIGHT INTO THE
            // LIST: a type and a name with no `parameter` around them, which
            // counted as two parameters of their own. The type is the one
            // variadic parameter; the name that follows it is its name.
            "array_type" if params.kind() == "parameter_list" => {
                entries.push((child, true, false));
            }
            "identifier" if params.kind() == "parameter_list" => {}
            _ if !flattened => {
                entries.push((child, takes_any_number(text), may_be_left_out(child, text)))
            }
            "parameter_modifiers" => variadic_next = text.contains("vararg"),
            "parameter" => {
                entries.push((child, variadic_next, false));
                variadic_next = false;
            }
            "comment" => {}
            // The default value, written after the parameter it belongs to.
            _ => {
                if let Some(last) = entries.last_mut() {
                    last.2 = true;
                }
            }
        }
    }
    entries
}

/// C's empty parameter list, and the receiver a declaration names but no call
/// site passes.
fn is_not_an_argument(text: &str) -> bool {
    // `this string format` is the RECEIVER of a C# extension method, which
    // `"…".FormatWith(provider, a, b)` writes before the dot and never passes.
    text.trim().starts_with("this ")
        || matches!(
            text.trim(),
            "void" | "self" | "&self" | "&mut self" | "mut self" | "cls"
        )
}

/// `...` is C, C++, Java and TypeScript; `params` is C#; a leading `*` is
/// Python. Each takes any number of arguments, including none.
fn takes_any_number(text: &str) -> bool {
    text.contains("...") || text.starts_with("params ") || text.starts_with('*')
}

/// `=` is a default in every grammar here; a node the grammar itself calls
/// optional is the other spelling. A `?` in the text is NOT read: C# spells a
/// nullable type that way and it is required all the same.
fn may_be_left_out(child: tree_sitter::Node, text: &str) -> bool {
    text.contains('=') || child.kind().contains("optional")
}

/// The `(line, name, count)` of the call an argument list belongs to.
fn one_call_arity(
    args: tree_sitter::Node,
    up: &[tree_sitter::Node],
    lambda: bool,
    source: &str,
) -> Option<(u32, String, usize)> {
    let mut outward = up.iter().rev().copied();
    let mut call = outward.next()?;
    let mut name = name_before(call, args, source);
    if name.is_none() {
        // Kotlin writes `f(x)` as `call_expression(identifier, call_suffix(
        // value_arguments))`, so the argument list's parent starts where the
        // arguments do and the name is one level further out.
        call = outward.next()?;
        name = name_before(call, args, source);
    }
    // A COMMENT IS NO ARGUMENT: `checknext(ls, '{' /*}*/)` passes two, and
    // counted as three it fitted no declaration of `checknext`.
    let mut cursor = args.walk();
    let passed = args
        .named_children(&mut cursor)
        .filter(|a| !a.kind().contains("comment"))
        .count();
    Some((
        call.start_position().row as u32 + 1,
        name?,
        passed + usize::from(lambda),
    ))
}

/// Kotlin's trailing lambda: `buildCodeString(codeWriter) { … }` passes two
/// arguments, and the grammar writes the second as an `annotated_lambda`
/// beside the parenthesised list rather than inside it.
fn a_trailing_lambda<'t>(up: &[tree_sitter::Node<'t>]) -> Option<tree_sitter::Node<'t>> {
    // `f(x) { … }` is `call_expression(call_expression(f, (x)), lambda)` in
    // this grammar: the lambda is the sibling of the call that holds the list.
    let (&call, rest) = up.split_last()?;
    named_sibling_after(call, *rest.last()?).filter(|next| next.kind() == "annotated_lambda")
}

/// The named sibling just after `node`, read from its parent's children:
/// `Node::next_named_sibling` asks for the parent, which descends from the
/// root.
fn named_sibling_after<'t>(
    node: tree_sitter::Node<'t>,
    parent: tree_sitter::Node<'t>,
) -> Option<tree_sitter::Node<'t>> {
    let mut cursor = parent.walk();
    let mut siblings = parent.named_children(&mut cursor);
    siblings.find(|s| s.id() == node.id())?;
    siblings.next()
}

/// The named sibling just before `node`, read from its parent's children.
fn named_sibling_before<'t>(
    node: tree_sitter::Node<'t>,
    parent: tree_sitter::Node<'t>,
) -> Option<tree_sitter::Node<'t>> {
    let mut cursor = parent.walk();
    let mut before = None;
    for sibling in parent.named_children(&mut cursor) {
        if sibling.id() == node.id() {
            return before;
        }
        before = Some(sibling);
    }
    None
}

/// The plain names one call passes, by position.
///
/// A blank where the argument is not a plain name. Only the leading run matters
/// in practice — a callback is passed early — but the blanks keep every later
/// position honest.
fn one_call_arguments(
    args: tree_sitter::Node,
    site: &(u32, String, usize),
    source: &str,
    lambdas: &python::LambdaNames<'_>,
) -> Option<(u32, String, Vec<String>)> {
    let (line, name, count) = site.clone();
    if count == 0 {
        return None;
    }
    let mut cursor = args.walk();
    let passed: Vec<String> = args
        .named_children(&mut cursor)
        .map(|child| match child.kind() {
            "identifier" | "simple_identifier" | "field_identifier" => {
                source[child.byte_range()].trim().to_string()
            }
            // `b=func3`: the keyword and the plain name it passes, as one
            // token the reader splits at `=`.
            "keyword_argument" => a_keyword_passing_a_name(child, source),
            // A lambda passed where a function is: the name its entity has.
            "lambda" => lambdas.name_of(child),
            // Python's `func2()` with no arguments, and `i.m2`: spelled as
            // written, for a reader that can tell what each holds.
            "call" | "attribute" => python_argument_spelling(child, source),
            _ => String::new(),
        })
        .collect();
    passed
        .iter()
        .any(|arg| !arg.is_empty())
        .then_some((line, name, passed))
}

/// A Python argument that is a call of a plain name with no arguments
/// (`func2()`) or one attribute of a plain name (`i.m2`), as written; anything
/// else as nothing.
fn python_argument_spelling(child: tree_sitter::Node, source: &str) -> String {
    let plain = |n: Option<tree_sitter::Node>| n.is_some_and(|n| n.kind() == "identifier");
    let fits = match child.kind() {
        "call" => {
            plain(child.child_by_field_name("function"))
                && child.child_by_field_name("arguments").is_some_and(|args| {
                    args.kind() == "argument_list" && args.named_child_count() == 0
                })
        }
        "attribute" => {
            plain(child.child_by_field_name("object"))
                && plain(child.child_by_field_name("attribute"))
        }
        _ => false,
    };
    if fits {
        node_text(child, source).split_whitespace().collect()
    } else {
        String::new()
    }
}

/// The type a class reference has: Java's `String.class` is a `Class`;
/// Kotlin's `Strictfp::class` a `KClass`, which no `Class<*>` or `ClassName`
/// parameter takes — KotlinPoet's `addAnnotation` has all three.
/// tree-sitter-kotlin-ng reads the Kotlin one as a navigation through `::`.
fn a_class_reference(node: tree_sitter::Node, source: &str) -> Option<ArgumentShape> {
    match node.kind() {
        "class_literal" => Some(ArgumentShape::Typed("Class".into())),
        _ if node_text(node, source).trim_end().ends_with("::class") => {
            Some(ArgumentShape::Typed("KClass".into()))
        }
        _ => None,
    }
}

/// `b=func3` as `b=func3`, and a keyword passing anything but a plain name as
/// nothing.
fn a_keyword_passing_a_name(child: tree_sitter::Node, source: &str) -> String {
    let (Some(name), Some(value)) = (
        child.child_by_field_name("name"),
        child.child_by_field_name("value"),
    ) else {
        return String::new();
    };
    if value.kind() != "identifier" {
        return String::new();
    }
    format!("{}={}", node_text(name, source), node_text(value, source))
}

/// `write<Char, int>` → `write`. A balanced `<…>` at the end, or the text
/// unchanged when there is none.
fn strip_type_arguments(text: &str) -> &str {
    if !text.ends_with('>') {
        return text;
    }
    let mut depth = 0i32;
    for (at, c) in text.char_indices().rev() {
        match c {
            '>' => depth += 1,
            '<' => {
                depth -= 1;
                if depth == 0 {
                    return &text[..at];
                }
            }
            // A `;` or `{` inside means this `>` closed nothing — it is a
            // comparison, not a type argument list.
            ';' | '{' | '}' => return text,
            _ => {}
        }
    }
    text
}

/// The identifier a call writes immediately before its arguments.
fn name_before(call: tree_sitter::Node, args: tree_sitter::Node, source: &str) -> Option<String> {
    let text = source.get(call.start_byte()..args.start_byte())?;
    // `!` for a Rust macro, `?` and `\`` for what a grammar may leave behind.
    let tail = text.trim_end_matches(|c: char| c.is_whitespace() || "!?`".contains(c));
    // `write<Char>(out, v)` NAMES `write`. The explicit type arguments sit
    // between the name and the call, and reading backwards from the `(` found
    // the `>` and stopped — so a templated call reported no name at all, and
    // every fmt call written that way went uncounted.
    let tail = strip_type_arguments(tail);
    // FROM THE END: the text runs from the call's start, which is the start
    // of the whole chain before it, so reading it forwards made a chain of n
    // calls cost n² characters.
    let start = tail
        .char_indices()
        .rev()
        .find(|(_, c)| !(c.is_alphanumeric() || *c == '_'))
        .map_or(0, |(at, c)| at + c.len_utf8());
    let name = &tail[start..];
    (!name.is_empty()).then(|| name.to_string())
}

/// The types the source writes, for the six languages that write them.
///
/// In one place rather than a line in each arm of `prematerialize_facts`,
/// which every one of them already fills with something else: the extra
/// branch took that function past the complexity ceiling for what is a list.
fn typed_names_of(
    tree: &tree_sitter::Tree,
    source: &str,
    language: Language,
) -> Vec<(u32, u32, String, String)> {
    WRITES_ITS_TYPES
        .iter()
        .find(|(spoken, _)| *spoken == language)
        .map(|(_, collect)| collect(tree, source))
        .unwrap_or_default()
}

/// What one language's collector looks like.
type TypedNames = fn(&tree_sitter::Tree, &str) -> Vec<(u32, u32, String, String)>;

/// The languages that write their types, and who reads each one.
///
/// A TABLE, not a chain of `match` arms: the dispatch has nine entries and as
/// a `match` its length alone put the function over the complexity ceiling,
/// which measures decisions and cannot tell a decision from a list.
const WRITES_ITS_TYPES: &[(Language, TypedNames)] = &[
    (Language::Java, java::collect_typed_names),
    (Language::Rust, rust_lang::collect_typed_names),
    (Language::CSharp, csharp::collect_typed_names),
    (Language::Kotlin, kotlin::collect_typed_names),
    // C++ is read with its qualified rows, in one walk of the tree: see
    // `cpp::collect_typed_rows`.
    (Language::TypeScript, typescript::collect_typed_names),
    (Language::Tsx, typescript::collect_typed_names),
    (Language::ArkTs, typescript::collect_typed_names),
    // JAVASCRIPT WRITES NO TYPE, AND BUILDS ONE: `const app = new Koa()` is
    // read by the same collector, and was not asked — every call on a value
    // `new` built in a `.js` file was left unplaced.
    (Language::JavaScript, javascript::collect_typed_names),
    (Language::Go, go::collect_typed_names),
    (Language::Ada, ada::collect_typed_names),
    (Language::Python, python::collect_typed_names),
    (Language::Php, php::collect_typed_names),
];

/// Pre-materialize every per-file fact the serial resolution passes need from
/// the tree, so the tree can be dropped afterward (see [`PrematFacts`]).
/// Called in the parallel parse worker while the tree is hot.
pub(crate) fn prematerialize_facts(
    tree: &tree_sitter::Tree,
    source: &str,
    file_path: &str,
    language: Language,
) -> PrematFacts {
    // The facts below read node kinds by name, and a module's grammar may use
    // the same names for other things. Its calls resolve without them.
    if language.is_external() {
        return PrematFacts::default();
    }
    let (
        call_arities,
        declaration_arities,
        declaration_returns,
        declaration_inner_returns,
        call_arguments,
        declaration_parameter_types,
        call_argument_shapes,
        call_type_arguments,
        declaration_type_parameters,
    ) = arities_of(tree, source, language);
    let mut facts = PrematFacts {
        typed_names: typed_names_of(tree, source, language),
        symbols: symbols::build::build(tree, source, language),
        call_arities,
        declaration_arities,
        declaration_returns,
        declaration_inner_returns,
        call_arguments,
        declaration_parameter_types,
        call_argument_shapes,
        call_type_arguments,
        declaration_type_parameters,
        ..Default::default()
    };
    fill_what_the_language_needs(&mut facts, tree, source, file_path, language);
    facts.imports_whole_modules = imports_whole_modules(tree, source, language);
    facts.symbols.shrink_to_fit();
    for list in [
        &mut facts.call_arities,
        &mut facts.call_type_arguments,
        &mut facts.declaration_type_parameters,
    ] {
        list.shrink_to_fit();
    }
    facts.declaration_arities.shrink_to_fit();
    facts.declaration_returns.shrink_to_fit();
    facts.declaration_inner_returns.shrink_to_fit();
    // The lists inside each entry too: one collected through a filter
    // reserves four places for its first element.
    for (_, _, inner) in facts
        .call_arguments
        .iter_mut()
        .chain(&mut facts.declaration_parameter_types)
    {
        inner.shrink_to_fit();
    }
    for (_, _, shapes) in &mut facts.call_argument_shapes {
        shapes.shrink_to_fit();
    }
    facts.call_arguments.shrink_to_fit();
    facts.declaration_parameter_types.shrink_to_fit();
    facts.call_argument_shapes.shrink_to_fit();
    facts.typed_names.shrink_to_fit();
    facts
}

/// The facts one language needs and the others do not.
///
/// Split in two only to stay under the complexity ceiling: a match with an arm
/// per language IS the branching, so the halves are the two shapes a language
/// takes here — one that names the unit its declarations belong to, one that
/// names what it imported.
fn fill_what_the_language_needs(
    facts: &mut PrematFacts,
    tree: &tree_sitter::Tree,
    source: &str,
    file_path: &str,
    language: Language,
) {
    if !a_language_that_names_its_unit(facts, tree, source, file_path, language) {
        a_language_that_names_its_imports(facts, tree, source, file_path, language);
    }
}

/// Java, Kotlin, Go, C# and Ada: a declaration belongs to a named unit, and the
/// name of that unit is what a call from elsewhere is written against. Answers
/// whether this language was one of them.
fn a_language_that_names_its_unit(
    facts: &mut PrematFacts,
    tree: &tree_sitter::Tree,
    source: &str,
    file_path: &str,
    language: Language,
) -> bool {
    match language {
        Language::Java => {
            facts.file_package = extract_file_package(tree, source, language);
            facts.import_bindings = java::collect_java_import_bindings(tree, source);
            facts.fields = java::collect_fields(tree, source);
            facts.inner_typed_names = java::collect_inner_typed_names(tree, source);
            facts.generic_supertypes = java::collect_generic_supertypes(tree, source);
            facts.qualified_typed_names = java::collect_qualified_typed_names(tree, source);
            facts.java_anonymous_bodies = java::collect_anonymous_bodies(tree, source, file_path);
        }
        Language::Kotlin => {
            facts.file_package = extract_file_package(tree, source, language);
            facts.top_level = kotlin::top_level_names(tree, source);
            facts.value_bindings = kotlin::collect_bindings(tree, source);
            facts.fields = kotlin::collect_fields(tree, source);
            facts.extension_lines = kotlin::collect_extension_methods(tree, source);
            facts.lambda_receivers = kotlin::collect_lambda_receivers(tree, source);
            facts.receiver_lambda_parameters =
                kotlin::collect_receiver_lambda_parameters(tree, source);
            facts.delegations = kotlin::collect_delegations(tree, source);
            facts.it_lambdas = kotlin::collect_it_lambdas(tree, source);
            facts.extension_bodies = kotlin::collect_extension_bodies(tree, source);
            facts.it_parameters = kotlin::collect_it_parameters(tree, source);
            facts.trailing_lambda_takers = kotlin::collect_trailing_lambda_takers(tree, source);
            facts.extension_methods = facts
                .extension_lines
                .iter()
                .map(|(_, name, receiver)| (name.clone(), receiver.clone()))
                .collect();
        }
        Language::CSharp => {
            facts.file_package = extract_file_package(tree, source, language);
            facts.extension_lines = csharp::collect_extension_methods(tree, source);
            facts.extension_methods = facts
                .extension_lines
                .iter()
                .map(|(_, name, receiver)| (name.clone(), receiver.clone()))
                .collect();
            facts.uninferable_generics = csharp::collect_uninferable_generics(tree, source);
            facts.generic_supertypes = csharp::collect_generic_supertypes(tree, source);
            facts.call_bound_names = csharp::collect_call_bound_names(tree, source);
            facts.class_type_parameters = csharp::collect_class_type_parameters(tree, source);
            facts.fields = csharp::collect_fields(tree, source);
            // A FIELD OR PROPERTY HOLDING A DELEGATE is called like a method:
            // `contract.DefaultCreator()` where it is a `Func<object>`.
            // One of the framework's delegates is one at once; a delegate the
            // tree declares, in any file, is matched against the tree's
            // function types once every file is read.
            facts.function_types = csharp::collect_delegate_types(tree, source);
            facts.member_names = facts
                .fields
                .iter()
                .map(|(_, name, held)| {
                    let held = held.trim_end_matches('?');
                    let framework = csharp::DELEGATE_TYPES.contains(&held);
                    (name.clone(), (!framework).then(|| held.to_string()))
                })
                .collect();
        }
        Language::Go => {
            facts.file_package = extract_file_package(tree, source, language);
            facts.go_package_vars = go::collect_package_vars(tree, source);
            facts.import_bindings = go::collect_go_import_bindings(tree, source);
            facts.fields = go::collect_fields(tree, source);
            facts.collection_types = go::collect_collection_types(tree, source);
        }
        Language::Php => {
            facts.file_package = php::file_namespace(tree, source);
            facts.import_bindings = php::import_bindings(tree, source);
            facts.fields = php::collect_fields(tree, source);
            // `: IntegerObject` under `use …\Integer as IntegerObject;`
            // returns an `Integer`.
            php::under_their_own_names(tree, source, &mut facts.declaration_returns);
            facts.value_bindings = php::collect_bindings(tree, source);
            facts.php_kept_closures = php::collect_kept_closures(tree, source);
            (
                facts.php_element_calls,
                facts.php_holder_writes,
                facts.php_declared_properties,
            ) = php::collect_closure_facts(tree, source, file_path);
            facts.php_whole_returns = php::collect_whole_returns(tree, source);
            facts.php_this_handed_back = php::collect_this_handed_back(tree, source);
            facts.php_array_writes = php::arrays::collect_array_writes(tree, source);
            facts.php_bodiless = php::collect_bodiless_methods(tree, source);
            facts.php_namespaces = php::namespaces_declared(tree);
            facts.php_conditional_classes = php::collect_conditional_classes(tree, source);
            facts.php_class_aliases = php::collect_class_aliases(tree, source);
            facts.php_anonymous_bases = php::collect_anonymous_bases(tree, source);
            // The whole class of each typed name, beside its last segment
            // in `typed_names`; Java keeps its qualified types here too.
            facts.qualified_typed_names = php::collect_whole_typed_names(tree, source);
            facts.php_element_reads = php::arrays::collect_element_reads(tree, source);
        }
        Language::Ada => {
            facts.ada_package_aliases = ada::collect_package_aliases(tree, source);
            facts.ada_components = ada::collect_record_components(tree, source);
            facts.ada_first_arguments = ada::collect_first_arguments(tree, source);
            facts.ada_derived_types = ada::collect_derived_types(tree, source);
            facts.ada_initialised_types = ada::collect_initialised_types(tree, source);
            let (withs, uses) = extract_ada_context(tree, source);
            facts.ada_withs = withs;
            facts.ada_bare_names = ada::collect_bare_names(tree, source, file_path);
            facts.ada_operators = ada::collect_operators(tree, source, file_path);
            facts.ada_array_types = ada::collect_array_types(source);
            facts.ada_objects = ada::collect_object_names(tree, source);
            facts.ada_uses = uses;
        }
        _ => return false,
    }
    true
}

/// Does a Java, Kotlin or C# file import a whole package or namespace? See
/// [`PrematFacts::imports_whole_modules`].
fn imports_whole_modules(tree: &tree_sitter::Tree, source: &str, language: Language) -> bool {
    let wanted = match language {
        Language::Java => "import_declaration",
        Language::Kotlin => "import",
        Language::CSharp => "using_directive",
        _ => return false,
    };
    let mut found = false;
    walk_tree(tree.root_node(), &mut |node| {
        if found || node.kind() != wanted {
            return;
        }
        let text = node_text(node, source);
        found = match language {
            Language::CSharp => !text.contains('='),
            _ => text
                .trim_end()
                .trim_end_matches(';')
                .trim_end()
                .ends_with('*'),
        };
    });
    found
}

/// Python, Rust, the TypeScript family, C and C++: a file reaches another by
/// importing or including it, so what it imported is the fact to keep.
fn a_language_that_names_its_imports(
    facts: &mut PrematFacts,
    tree: &tree_sitter::Tree,
    source: &str,
    file_path: &str,
    language: Language,
) {
    match language {
        Language::Python => {
            facts.import_bindings = python::collect_python_import_bindings(tree, source);
            facts.value_bindings = python::collect_bindings(tree, source);
            facts.returned_names = python::collect_returned_names(tree, source);
            facts.declaration_elements = python::collect_returned_elements(tree, source);
            facts
                .declaration_returns
                .extend(python::collect_constructed_returns(tree, source));
            facts.pytest_fixtures = python::collect_pytest_fixtures(tree, source);
            facts.fields = python::collect_property_fields(tree, source);
            facts.yielded_names = python::collect_yielded_names(tree, source);
            facts.module_constants = python::collect_module_constants(tree, source);
            facts.comprehension_sources = python::collect_comprehension_sources(tree, source);
            facts.names_bound_beside_the_table =
                python::collect_names_bound_beside_the_table(tree, source);
            facts.attribute_writes = python::collect_attribute_writes(tree, source);
            facts.subscript_reads = python::collect_subscript_reads(tree, source);
            // `@dec` above `def f` is the call `dec(f)`, written with no
            // argument list: its argument row says so.
            facts.decorations = python::collect_decorations(tree, source);
            facts.applied_returns = python::collect_applied_returns(tree, source);
            facts.cast_classes = python::collect_cast_classes(tree, source);
            let passed = facts
                .decorations
                .iter()
                .flat_map(python::Decoration::passes);
            facts.call_arguments.extend(passed);
            // Documentation classification must happen HERE, while the tree is
            // alive — the worker tombstones it right after.
            facts.python_documented_lines = python::collect_documented_definitions(tree, source);
            facts.dunder_all = python::collect_dunder_all(tree, source);
            facts.rebound_names = python::collect_rebound_names(tree, source);
            facts.getattr_prefixes = python::collect_getattr_prefixes(tree, source);
            facts.writes_attributes_by_name = python::writes_attributes_by_name(tree, source);
            facts.constructed_fields = python::collect_constructed_fields(tree, source);
            facts.overload_returns = python::collect_overload_returns(tree, source);
            facts.tuple_returns = python::collect_tuple_returns(tree, source);
            facts.first_literal_arguments = python::collect_first_literal_arguments(tree, source);
            // `-> _env_bound` where `_env_bound = TypeVar(…, bound="Environment")`
            // returns an `Environment`, or one of its subclasses.
            let bounds = python::type_var_bounds(tree, source);
            for (_, _, returned) in facts.declaration_returns.iter_mut() {
                if let Some(bound) = bounds.get(returned.as_str()) {
                    *returned = bound.clone();
                }
            }
        }
        Language::Rust => {
            facts.import_bindings = rust_lang::collect_rust_import_bindings(tree, source);
            facts.value_bindings = rust_lang::collect_bindings(tree, source);
            facts.inner_typed_names = rust_lang::collect_inner_typed_names(tree, source);
            facts.fields = rust_lang::collect_fields(tree, source);
            facts.rust_derives = rust_lang::collect_derives(tree, source);
            facts.tuple_returns = rust_lang::collect_tuple_returns(tree, source);
            facts.cfg_regions = rust_lang::collect_cfg_regions(tree, source);
            facts.generic_bounds = rust_lang::collect_generic_bounds(tree, source);
            facts.iterator_items = rust_lang::collect_iterator_items(tree, source);
            facts.index_outputs = rust_lang::collect_index_outputs(tree, source);
            facts.unwrapping_macros = rust_lang::collect_unwrapping_macros(tree, source);
            facts.comparisons = rust_lang::collect_comparisons(tree, source);
            facts.conversion_arguments = rust_lang::collect_conversion_arguments(tree, source);
            facts.conversion_parameters = rust_lang::collect_conversion_parameters(tree, source);
            facts.standard_receivers = rust_lang::collect_standard_receivers(tree, source);
            facts.closure_parameters = rust_lang::collect_closure_parameters(tree, source);
        }
        Language::JavaScript | Language::TypeScript | Language::Tsx | Language::ArkTs => {
            facts.import_bindings = typescript::collect_ts_import_bindings(tree, source);
            facts.default_export = typescript::default_export_name(tree, source);
            facts.value_bindings = typescript::collect_bindings(tree, source);
            facts.fields = typescript::collect_fields(tree, source);
            facts.typeof_members = typescript::collect_typeof_members(tree, source);
            facts.member_names = typescript::collect_member_names(tree, source);
            facts.function_types = typescript::collect_function_types(tree, source);
            facts.ambient_modules = typescript::collect_ambient_modules(tree, source);
            facts.returned_objects = typescript::collect_returned_objects(tree, source);
            facts.returns_of = typescript::collect_returns_of(tree, source);
            facts.returned_names = typescript::collect_returned_names(tree, source);
            facts.indexed_annotations = typescript::collect_indexed_annotations(tree, source);
        }
        Language::C | Language::Cpp => {
            collect_c_cpp_evidence(
                tree,
                source,
                &mut facts.c_decl_names,
                &mut facts.cpp_using_namespaces,
                &mut facts.cpp_using_symbols,
                &mut facts.c_includes,
            );
            facts.c_macros = collect_c_macros(tree, source);
            // A header of macros alone reads as C: it is where they are defined.
            facts.cpp_syntax_macros = crate::cpp_macro_syntax::defined_in(source);
            facts.c_macro_defs = crate::c_decoration::defined_macros(source);
            if language == Language::Cpp {
                // Ownership-resolution inputs (2c), so the C++ tree can be
                // dropped in the worker like every other language.
                facts.cpp_scope_declarations = cpp::collect_cpp_scope_declarations(tree, source);
                facts.cpp_inline_namespaces = cpp::collect_cpp_inline_namespaces(tree, source);
                facts.cpp_inline_spans = cpp::collect_cpp_inline_spans(tree, source);
                facts.cpp_template_spans = cpp::template_spans(tree);
                facts.cpp_type_aliases = cpp::type_aliases(tree, source);
                facts.cpp_qualified_sites = cpp::qualified_function_sites(tree, source, file_path);
                facts.fields = cpp::collect_fields(tree, source);
                // One walk for the three: see `cpp::collect_typed_rows`.
                (
                    facts.typed_names,
                    facts.qualified_typed_names,
                    facts.cpp_specialized,
                ) = cpp::collect_typed_rows(tree, source);
            }
        }
        Language::Yaml => {}
        _ => {}
    }
}

/// Test-only seams inside the budget's cleanup path.
#[cfg(test)]
pub(crate) mod test_hooks {
    use std::sync::atomic::{AtomicU64, Ordering};

    /// Milliseconds to pause BETWEEN the two halves of an abandoned
    /// reservation's cleanup (observed share, then capacity). Lets a test hold
    /// the cleanup half-done and prove a concurrent reader cannot observe that
    /// intermediate state.
    static ABANDON_PAUSE_MS: AtomicU64 = AtomicU64::new(0);

    // A pause for THIS thread, run INSIDE the locked transition that makes a
    // reservation's first observed bytes visible.
    //
    // A race is proven by widening its window, not by re-running until it
    // shows. Held here, a test can keep a reader mid-transition and assert a
    // waiter sees the whole thing or none of it.
    thread_local! {
        static OBSERVE_PAUSE: std::cell::RefCell<Option<Box<dyn FnMut()>>> =
            const { std::cell::RefCell::new(None) };
    }

    pub(crate) fn set_observe_pause(f: Box<dyn FnMut()>) {
        OBSERVE_PAUSE.with(|h| *h.borrow_mut() = Some(f));
    }

    pub(crate) fn clear_observe_pause() {
        OBSERVE_PAUSE.with(|h| *h.borrow_mut() = None);
    }

    pub(crate) fn run_observe_pause() {
        // Taken out and put back, so a pause that itself touches the budget
        // cannot re-enter this borrow.
        let hook = OBSERVE_PAUSE.with(|h| h.borrow_mut().take());
        if let Some(mut f) = hook {
            f();
            OBSERVE_PAUSE.with(|h| *h.borrow_mut() = Some(f));
        }
    }

    pub(crate) fn set_abandon_pause_ms(ms: u64) {
        ABANDON_PAUSE_MS.store(ms, Ordering::Relaxed);
    }

    pub(crate) fn abandon_pause() {
        let ms = ABANDON_PAUSE_MS.load(Ordering::Relaxed);
        if ms > 0 {
            std::thread::sleep(std::time::Duration::from_millis(ms));
        }
    }
}

/// Registry of live budgets, so a cancellation can wake readers parked on
/// capacity instead of leaving them to the wait timeout. Weak handles mean a
/// finished analysis's budget drops out on its own.
static LIVE_BUDGETS: std::sync::Mutex<Vec<std::sync::Weak<ByteBudget>>> =
    std::sync::Mutex::new(Vec::new());

/// Register a budget so cancellation can wake its waiters.
pub(crate) fn register_budget(budget: &std::sync::Arc<ByteBudget>) {
    let mut live = LIVE_BUDGETS.lock().unwrap_or_else(|e| e.into_inner());
    live.retain(|w| w.strong_count() > 0);
    live.push(std::sync::Arc::downgrade(budget));
}

/// Wake every reader waiting on budget capacity. Called when a request is
/// cancelled: those readers wait for memory the request no longer needs, so
/// leaving them to time out only adds latency to teardown.
pub(crate) fn wake_capacity_waiters() {
    let live = LIVE_BUDGETS.lock().unwrap_or_else(|e| e.into_inner());
    for weak in live.iter() {
        if let Some(b) = weak.upgrade() {
            b.notify_capacity();
        }
    }
}

/// Shared, thread-safe reservation counter for the aggregate source-byte budget.
///
/// The whole-workload cap is enforced in the READ path: each file reserves its
/// actual stream length here BEFORE its source string, syntax tree, and
/// extracted collections are built (and retained for the rest of the analysis).
/// The reservation is what bounds retained memory — a post-parse check can only
/// observe exhaustion after the memory has already been committed. `reserve`
/// fails the instant a reservation would cross the cap; the analyzer trips the
/// cancellation token on that failure so in-flight Rayon workers wind down.
///
/// SCOPE: this bounds SOURCE bytes, NOT total analysis memory. The syntax tree
/// and the extracted collections (entities, edges, use-def chains, …) are a
/// language-dependent MULTIPLE of the source size and are retained per file for
/// the whole analysis; peak RSS is therefore several times `max_total_bytes`.
/// Treat this as an admission gate on input size, not as a memory ceiling — the
/// server additionally caps concurrency (its permit) to bound how many such
/// per-file footprints coexist.
pub struct ByteBudget {
    /// Bytes PROVEN to belong to the workload: actually delivered by a read and
    /// still held (whether or not the reader has committed yet). Only these can
    /// prove the cap is genuinely exceeded — a speculative claim cannot, and
    /// keying the proof on `committed` alone left bytes that had been READ but
    /// not yet committed proving nothing, so readers waited for capacity that
    /// would never come.
    observed: std::sync::atomic::AtomicU64,
    /// Bytes handed to the caller's retained memory. Diagnostics only.
    committed: std::sync::atomic::AtomicU64,
    /// ALL bytes currently accounted for — speculative claims and committed
    /// bytes alike. This is the single quantity the cap is enforced on, and it
    /// is what `in_flight()` reports.
    ///
    /// Committing does NOT move bytes between counters: an earlier version
    /// incremented `committed` and then decremented a separate `provisional`,
    /// and a sampler landing between those two atomics saw the same bytes
    /// counted TWICE — the observable ceiling appeared breached when it was not.
    total: std::sync::atomic::AtomicU64,
    max: u64,
    /// Sticky: latched ONLY on a proven breach — committed bytes plus the
    /// smallest window a reader still needs cannot fit. Contention between two
    /// SPECULATIVE claims must never latch it: two readers over-declaring
    /// against a budget that both would fit inside is a transient conflict, and
    /// failing the workload for it turned a valid analysis into a permanent
    /// LimitExceeded.
    blown: std::sync::atomic::AtomicBool,
    /// Wakeup for readers waiting on capacity. Every release/commit notifies, so
    /// a waiter is woken by real progress instead of spinning a fixed number of
    /// times and then failing a workload that was never over budget.
    capacity_lock: std::sync::Mutex<()>,
    capacity_changed: std::sync::Condvar,
    /// How many live reservations currently hold OBSERVED bytes — bytes a read
    /// actually delivered, which only their owner can give back.
    holders: std::sync::atomic::AtomicU64,
    /// How many of those holders are parked inside [`ByteBudget::acquire`]
    /// waiting for capacity.
    ///
    /// The pair is what turns "another reservation might hand its bytes back"
    /// from a possibility into a question with an answer. A parked holder
    /// cannot hand anything back until it returns, and it cannot return until
    /// capacity moves — so when EVERY holder is parked, the observed bytes are
    /// immovable in fact, and a claim that cannot fit beside them is a proven
    /// breach rather than contention.
    parked_holders: std::sync::atomic::AtomicU64,
}

impl ByteBudget {
    /// An empty budget that admits at most `max` source bytes in total.
    pub fn new(max: u64) -> Self {
        Self {
            observed: std::sync::atomic::AtomicU64::new(0),
            committed: std::sync::atomic::AtomicU64::new(0),
            total: std::sync::atomic::AtomicU64::new(0),
            holders: std::sync::atomic::AtomicU64::new(0),
            parked_holders: std::sync::atomic::AtomicU64::new(0),
            max,
            blown: std::sync::atomic::AtomicBool::new(false),
            capacity_lock: std::sync::Mutex::new(()),
            capacity_changed: std::sync::Condvar::new(),
        }
    }

    /// Capacity available for a new claim right now.
    pub fn available(&self) -> u64 {
        self.max
            .saturating_sub(self.total.load(std::sync::atomic::Ordering::Acquire))
    }

    /// Claim `n` bytes that are KNOWN to exist — already observed on the wire,
    /// or about to be within a window this caller has proven is there.
    ///
    /// This is the only path that may latch the sticky breach: bytes we have
    /// SEEN and cannot account for prove the workload exceeds the cap. It waits
    /// while the shortfall is merely other readers' in-flight claims.
    /// `own_observed` is what the CALLER already holds as observed bytes. It
    /// counts towards the proof because a reader cannot abandon its own claim
    /// while waiting on it — without this, a single reader whose file outgrew
    /// the cap would park forever waiting for itself.
    /// Private: this is the ONLY way observed bytes and a holder come into
    /// existence, and both are half of an invariant whose other half is
    /// released by `BudgetReservation`'s `commit` or `Drop`. A caller able to
    /// reach it directly can create a holder with no owner to retire it — a
    /// phantom that permanently disables the all-holders-parked proof, which is
    /// exactly what `grow_observed(0)` did before it became a no-op.
    ///
    /// Claiming observed bytes goes through `BudgetReservation::grow_observed`,
    /// which owns the whole lifecycle.
    fn reserve_observed(
        &self,
        n: u64,
        own_observed: u64,
        cancel: Option<&crate::cancel::CancellationToken>,
    ) -> Result<()> {
        // Nothing claimed, nothing to register. `grow_observed(0)` used to
        // count as a reservation's FIRST observed claim — a holder with no
        // bytes — and `Drop` then looked at the reservation's own `observed`,
        // saw zero, and deregistered nothing. The count stayed one too high for
        // the life of the process, so `parked_holders >= holders` could never
        // hold again and the all-holders-parked proof stopped firing: the
        // deadlock it exists to break came back, silently, after any reader had
        // claimed nothing.
        if n == 0 {
            return Ok(());
        }
        self.acquire(n, own_observed, cancel)?;
        // ONE locked transition, and the holder is registered BEFORE its bytes
        // count. Split in two, there was a window where a reservation's bytes
        // were in the global `observed` while the reservation itself was not in
        // `holders` — so a parked waiter saw every REGISTERED holder parked,
        // added bytes belonging to a live reader that was about to register,
        // and latched a breach that had not happened. A valid analysis was
        // condemned by an interleaving.
        self.observe_as_holder(n, own_observed == 0);
        Ok(())
    }

    /// Count `n` observed bytes, joining the holder set in the same locked
    /// transition when they are the reservation's first.
    ///
    /// Under `capacity_lock`, which is the lock `acquire` evaluates its proof
    /// under, so a waiter sees the whole transition or none of it. Holder
    /// first: a registered holder that is NOT parked makes
    /// `parked_holders >= holders` false, which is exactly what must stop a
    /// waiter concluding anything while this reader is still alive.
    fn observe_as_holder(&self, n: u64, first: bool) {
        use std::sync::atomic::Ordering;
        let _guard = self.capacity_lock.lock().unwrap_or_else(|e| e.into_inner());
        if first {
            self.holders.fetch_add(1, Ordering::AcqRel);
        }
        #[cfg(test)]
        test_hooks::run_observe_pause();
        self.add_observed(n);
        self.capacity_changed.notify_all();
    }

    /// Claim up to `n` SPECULATIVE bytes — a guess (a declared length, a read
    /// window) that may never materialise.
    ///
    /// Grants what capacity allows, returning the amount actually claimed, which
    /// may be less than `n` and may be zero. It NEVER latches the breach flag:
    /// a chunk size we invented says nothing about the workload. The previous
    /// version asked for a fixed 64 KiB window and treated the refusal as proof
    /// of a breach, so a file that grew by ONE byte against a budget with a few
    /// bytes left failed the whole analysis.
    /// Private for the same reason as `reserve_observed`: it moves `total`
    /// without an owner to give it back. `BudgetReservation::grow_speculative`
    /// is the owned form.
    fn reserve_speculative(&self, n: u64) -> u64 {
        use std::sync::atomic::Ordering;
        // A blown budget grants nothing. Without this the sticky failure could
        // be side-stepped entirely: a small file whose whole content fit in the
        // leftover capacity never needed an OBSERVED claim, so it never
        // consulted the latch and parsed as if the workload were still valid.
        if n == 0 || self.blown.load(Ordering::Acquire) {
            return 0;
        }
        loop {
            let total = self.total.load(Ordering::Acquire);
            let grant = n.min(self.max.saturating_sub(total));
            if grant == 0 {
                return 0;
            }
            if self
                .total
                .compare_exchange_weak(total, total + grant, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
            {
                return grant;
            }
        }
    }

    /// Acquire capacity for bytes that have been OBSERVED. Speculation goes
    /// through [`reserve_speculative`](Self::reserve_speculative), which is
    /// granted-or-not and can never prove a breach.
    fn acquire(
        &self,
        n: u64,
        own_observed: u64,
        cancel: Option<&crate::cancel::CancellationToken>,
    ) -> Result<()> {
        use std::sync::atomic::Ordering;

        let mut parked: Option<ParkedHolder> = None;

        loop {
            self.refuse_if_blown()?;
            self.refuse_immovable_breach(n, own_observed)?;
            let total = self.total.load(Ordering::Acquire);
            if total + n <= self.max {
                if self
                    .total
                    .compare_exchange_weak(total, total + n, Ordering::AcqRel, Ordering::Relaxed)
                    .is_ok()
                {
                    return Ok(());
                }
                continue; // raced; re-read and retry
            }
            // Observed bytes, blocked only by other readers' in-flight claims:
            // wait for one to shrink or finish. A condition variable replaces a
            // fixed spin count, which could not tell capacity contention from a
            // real breach and eventually failed a valid workload outright.
            refuse_if_wait_cancelled(cancel)?;
            // Registered as a parked holder BEFORE the lock, so the proof below
            // — taken by this thread or by another under the same lock — counts
            // it. The guard deregisters on every exit from `acquire`, including
            // the error paths.
            if own_observed > 0 && parked.is_none() {
                self.parked_holders.fetch_add(1, Ordering::AcqRel);
                parked = Some(ParkedHolder(self));
            }
            let guard = self.capacity_lock.lock().unwrap_or_else(|e| e.into_inner());
            // Re-check under the lock so a release between the load above and
            // the wait cannot be missed.
            if self.total.load(Ordering::Acquire) + n <= self.max
                || self.blown.load(Ordering::Acquire)
            {
                continue;
            }
            self.refuse_breach_among_parked_holders(n)?;
            // Timed wait so cancellation is still observed promptly.
            // Bounded wait: a cancellation that cannot notify this condvar is
            // still observed within the timeout on the next loop.
            let _unused = self
                .capacity_changed
                .wait_timeout(guard, std::time::Duration::from_millis(5))
                .map(|(g, _)| g);
        }
    }

    /// Refuse at once when an earlier claim already proved the workload over
    /// the cap: the breach is sticky.
    fn refuse_if_blown(&self) -> Result<()> {
        if self.blown.load(std::sync::atomic::Ordering::Acquire) {
            return Err(Error::LimitExceeded {
                kind: crate::LimitKind::TotalBytes,
                detail: format!(
                    "aggregate source bytes already exceeded max_total_bytes {} earlier in \
                     this workload (raise MUUNDO_MAX_TOTAL_BYTES)",
                    self.max
                ),
            });
        }
        Ok(())
    }

    /// Latch and refuse a breach proven by bytes that cannot go away: those
    /// already committed plus what the caller itself holds.
    fn refuse_immovable_breach(&self, n: u64, own_observed: u64) -> Result<()> {
        use std::sync::atomic::Ordering;
        // A PROVEN breach rests on bytes that CANNOT go away: those already
        // committed, plus what this caller itself holds. Observed bytes held
        // by ANOTHER live reservation are not proof — that reservation may
        // still fail or be cancelled and hand them back, and latching on
        // them condemned workloads for bytes that ceased to exist moments
        // later.
        let immovable = self
            .committed
            .load(Ordering::Acquire)
            .saturating_add(own_observed);
        if immovable.saturating_add(n) > self.max {
            // Confirm under the capacity lock: an abandoned reservation
            // returns its observed share and its capacity as ONE locked
            // transition, so this cannot land on a half-applied cleanup.
            let _guard = self.capacity_lock.lock().unwrap_or_else(|e| e.into_inner());
            let immovable = self
                .committed
                .load(Ordering::Acquire)
                .saturating_add(own_observed);
            if immovable.saturating_add(n) > self.max {
                self.blown.store(true, Ordering::Release);
                return Err(self.limit_error(immovable.saturating_add(n)));
            }
        }
        Ok(())
    }

    /// Latch and refuse a claim that cannot fit beside the observed bytes when
    /// every holder of them is parked waiting. The caller holds
    /// `capacity_lock`, which is what makes the holder counts a stable answer.
    fn refuse_breach_among_parked_holders(&self, n: u64) -> Result<()> {
        use std::sync::atomic::Ordering;
        // EVERY holder of observed bytes is parked here. None of them can
        // give a byte back without first returning from this function, and
        // none can return until capacity moves — which only they could
        // cause. So the observed bytes are immovable in fact, not merely in
        // this caller's own accounting, and a claim that cannot fit beside
        // them is a proven breach.
        //
        // Without this the two states were indistinguishable and both
        // waited: two readers whose files grew after being measured each
        // held a share that fitted on its own, neither could prove
        // anything, and both waited for capacity only the other could
        // release. Nothing was cancelled, so nothing ever woke —
        // `two_grown_readers_do_not_wait_for_each_other_forever` times out
        // on the code before this block.
        //
        // Speculative contention is untouched: a reader that has observed
        // nothing is not a holder, and two over-declared claims against a
        // budget they would both fit inside still wait for each other and
        // still succeed.
        let holders = self.holders.load(Ordering::Acquire);
        if holders > 0 && self.parked_holders.load(Ordering::Acquire) >= holders {
            let real = self.observed.load(Ordering::Acquire).saturating_add(n);
            if real > self.max {
                self.blown.store(true, Ordering::Release);
                self.capacity_changed.notify_all();
                return Err(self.limit_error(real));
            }
        }
        Ok(())
    }

    /// A reservation stopped holding observed bytes — it committed or gave them
    /// back. Wakes the waiters: one fewer holder can change whether every
    /// holder is parked, which is the condition a waiter's proof rests on.
    fn holder_left(&self) {
        self.holders
            .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
        let _guard = self.capacity_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.capacity_changed.notify_all();
    }

    /// Record `n` bytes as OBSERVED: a read delivered them.
    /// Not public, and not to be made public: `observed` and `holders` are two
    /// halves of one invariant, and a caller that can move one without the
    /// other can leave a holder with no bytes or bytes with no holder. Both are
    /// what the all-holders-parked proof reads. The transitions that keep them
    /// in step are [`ByteBudget::observe_as_holder`] and
    /// [`ByteBudget::release_abandoned`]; this is their shared primitive.
    fn add_observed(&self, n: u64) {
        if n > 0 {
            self.observed
                .fetch_add(n, std::sync::atomic::Ordering::AcqRel);
        }
    }

    /// Un-record observed bytes whose reader gave them back (a failed read).
    /// Private for the same reason as [`ByteBudget::add_observed`].
    fn drop_observed(&self, n: u64) {
        if n > 0 {
            self.observed
                .fetch_sub(n, std::sync::atomic::Ordering::AcqRel);
        }
    }

    /// Give back EVERYTHING an abandoned reservation held — its capacity and its
    /// observed share — as ONE locked transition.
    ///
    /// Order and atomicity both matter. Releasing the capacity first (and
    /// notifying) while the observed bytes were still counted let a woken waiter
    /// see a half-applied cleanup: capacity free, but `observed` still including
    /// bytes that no longer exist. Its own byte then looked like a PROVEN breach
    /// and latched the budget for the whole workload — a false failure caused
    /// purely by cleanup ordering.
    ///
    /// The lock is the same one `acquire` re-checks the breach under, so a
    /// waiter can only ever see the before or the after state.
    pub(crate) fn release_abandoned(&self, held: u64, observed: u64) {
        use std::sync::atomic::Ordering;
        let _guard = self.capacity_lock.lock().unwrap_or_else(|e| e.into_inner());
        // Observed FIRST: while these bytes are still counted they can prove a
        // breach, so they must stop counting before their capacity is offered
        // to anyone else.
        if observed > 0 {
            self.drop_observed(observed);
        }
        #[cfg(test)]
        test_hooks::abandon_pause();
        if held > 0 {
            self.total.fetch_sub(held, Ordering::AcqRel);
        }
        self.capacity_changed.notify_all();
    }

    /// Wake every reader parked on this budget's capacity.
    pub(crate) fn notify_capacity(&self) {
        let _guard = self.capacity_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.capacity_changed.notify_all();
    }

    /// Bytes actually delivered by reads and still held.
    pub fn observed(&self) -> u64 {
        self.observed.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Return claimed bytes that were not used (a short or failed read).
    /// Private: capacity is returned by the reservation that took it.
    fn release(&self, n: u64) {
        if n > 0 {
            self.total.fetch_sub(n, std::sync::atomic::Ordering::AcqRel);
            // Wake anyone blocked on capacity: this IS the progress they wait for.
            let _guard = self.capacity_lock.lock().unwrap_or_else(|e| e.into_inner());
            self.capacity_changed.notify_all();
        }
    }

    /// Mark claimed bytes as COMMITTED: the read succeeded and the caller
    /// retains them for the rest of the analysis.
    ///
    /// Only `committed` moves — the bytes were already inside `total` and stay
    /// there, so the observable ceiling never blips.
    /// Private: committing is `BudgetReservation::commit`, which also
    /// retires the holder.
    fn commit(&self, n: u64) {
        if n > 0 {
            self.committed
                .fetch_add(n, std::sync::atomic::Ordering::AcqRel);
        }
    }

    /// Bytes accounted for right now, speculative and committed alike. This is
    /// the memory ceiling observable: it never exceeds `max`.
    pub fn in_flight(&self) -> u64 {
        self.total.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Bytes proven to belong to the workload.
    pub fn committed(&self) -> u64 {
        self.committed.load(std::sync::atomic::Ordering::Acquire)
    }

    /// The refusal for a proven breach of `total` bytes against this cap.
    fn limit_error(&self, total: u64) -> Error {
        Error::LimitExceeded {
            kind: crate::LimitKind::TotalBytes,
            detail: format!(
                "aggregate source bytes {} exceed max_total_bytes {} (raise MUUNDO_MAX_TOTAL_BYTES)",
                total, self.max
            ),
        }
    }
}

/// Refuse a capacity wait whose request was cancelled.
fn refuse_if_wait_cancelled(cancel: Option<&crate::cancel::CancellationToken>) -> Result<()> {
    // Cancellation is checked against BOTH the explicitly-passed request
    // token (live during the read) and the thread-local scope (live
    // during extraction), so no phase is left unable to bail out.
    if cancel.is_some_and(|c| c.is_cancelled()) || crate::cancel::current_is_cancelled() {
        return Err(Error::Cancelled);
    }
    Ok(())
}

/// Deregisters this thread as a parked holder however `acquire` exits,
/// and wakes the others: one fewer parked holder changes the answer to
/// "is every holder parked", which is what their proof rests on.
struct ParkedHolder<'b>(&'b ByteBudget);

impl Drop for ParkedHolder<'_> {
    /// Leave the parked set and wake every waiter so they re-evaluate it.
    fn drop(&mut self) {
        self.0
            .parked_holders
            .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
        let _guard = self
            .0
            .capacity_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.0.capacity_changed.notify_all();
    }
}

/// An in-flight claim on a [`ByteBudget`], grown INCREMENTALLY as bytes are read
/// and released automatically on drop.
///
/// The read path used to slurp the whole file and charge the budget afterwards,
/// so N workers could each allocate a full file before any of them accounted for
/// it: aggregate in-flight allocation overshot the configured cap by roughly
/// `workers x file size`. Every byte is now reserved BEFORE the buffer that
/// holds it grows.
pub struct BudgetReservation<'a> {
    budget: Option<&'a ByteBudget>,
    /// The request's cancellation token, so a reader parked waiting for
    /// capacity gives up when the request does. The thread-local
    /// [`crate::cancel::CancelScope`] alone was not enough: it is installed for
    /// the extraction phase, i.e. AFTER the read, so during the read — the only
    /// place a capacity wait happens — the wait saw no token at all.
    cancel: Option<&'a crate::cancel::CancellationToken>,
    held: u64,
    /// How much of `held` has been PROVEN by an actual read. Speculative bytes
    /// that later arrive are promoted here by `shrink_to`.
    observed: u64,
}

impl<'a> BudgetReservation<'a> {
    /// An empty claim on `budget` (none: unbounded), with no cancellation token.
    pub fn new(budget: Option<&'a ByteBudget>) -> Self {
        Self {
            budget,
            cancel: None,
            held: 0,
            observed: 0,
        }
    }

    /// Attach the request's cancellation token to this reservation's waits.
    pub fn with_cancel(
        budget: Option<&'a ByteBudget>,
        cancel: Option<&'a crate::cancel::CancellationToken>,
    ) -> Self {
        Self {
            budget,
            cancel,
            held: 0,
            observed: 0,
        }
    }

    /// Claim `n` bytes that are KNOWN to exist (already observed on the wire).
    /// A shortfall here can prove a breach; see `ByteBudget::reserve_observed`.
    pub fn grow_observed(&mut self, n: u64) -> Result<()> {
        if n == 0 {
            return Ok(());
        }
        if let Some(b) = self.budget {
            // `reserve_observed` performs the whole transition, holder
            // registration included: doing it here, after the call, is what
            // left the window this comment's fix closed.
            b.reserve_observed(n, self.observed, self.cancel)?;
        }
        self.held = self.held.saturating_add(n);
        self.observed = self.observed.saturating_add(n);
        Ok(())
    }

    /// Claim up to `n` SPECULATIVE bytes, returning what was granted (possibly
    /// less, possibly zero). Never proves anything about the workload.
    pub fn grow_speculative(&mut self, n: u64) -> u64 {
        let granted = match self.budget {
            Some(b) => b.reserve_speculative(n),
            None => n,
        };
        self.held = self.held.saturating_add(granted);
        granted
    }

    /// Capacity available for a further claim right now (unbounded when there is
    /// no budget).
    pub fn available(&self) -> u64 {
        self.budget.map(|b| b.available()).unwrap_or(u64::MAX)
    }

    /// Shrink the claim to `actual` bytes, returning the surplus (a read that
    /// came in shorter than the file's declared length).
    /// Crate-private: every caller is `read_capped`, and the operation only
    /// makes sense to something that just finished a read it had already
    /// claimed capacity for.
    ///
    /// It is not a way to GROW a claim. Given an `actual` above `held` it used
    /// to fall through to the promotion below and record observed bytes nobody
    /// had capacity for — leaving `observed` above `held`, which a later
    /// `commit` then carried into the budget's totals for the rest of the
    /// analysis. Growing goes through `grow_observed`, which asks first.
    pub(crate) fn shrink_to(&mut self, actual: u64) {
        // Refused BEFORE anything is mutated, so a caller that gets this wrong
        // leaves the counters exactly as they were. Loud rather than silent —
        // it is a mistake in this crate, and the alternative was recording
        // bytes nobody had capacity for.
        if actual > self.held {
            tracing::warn!(
                "shrink_to({}) above the {} bytes held is not a way to grow a \
                 claim and was ignored; growing goes through grow_observed, \
                 which asks the budget first",
                actual,
                self.held,
            );
            return;
        }
        if actual < self.held {
            let surplus = self.held - actual;
            if let Some(b) = self.budget {
                b.release(surplus);
            }
            self.held = actual;
        }
        // Whatever is still held HAS now been delivered by a read, so it stops
        // being speculation and becomes proof: a later claim that cannot fit
        // beside it is a genuine breach.
        if actual > self.observed {
            if let Some(b) = self.budget {
                // Same one-transition rule as `reserve_observed`: these bytes
                // and the holder they belong to become visible together.
                b.observe_as_holder(actual - self.observed, self.observed == 0);
            }
            self.observed = actual;
        }
    }

    /// Promote the claim to COMMITTED: the bytes are proven read and retained
    /// for the rest of the analysis, so they now count against the cap for real
    /// rather than as a speculative in-flight claim.
    pub fn commit(mut self) {
        // The invariant this type exists to keep. `observed` above `held` means
        // bytes were recorded that no capacity was ever taken for, and
        // committing carries that error into the budget's totals for the whole
        // analysis — where nothing can tell it from a real workload.
        debug_assert!(
            self.observed <= self.held,
            "committing {} observed bytes against {} held",
            self.observed,
            self.held,
        );
        if let Some(b) = self.budget {
            b.commit(self.held);
            if self.observed > 0 {
                // Committed bytes are immovable by anyone, so this reservation
                // stops being the thing that could give them back.
                b.holder_left();
            }
        }
        // The bytes stay accounted (and stay observed) for the whole analysis.
        self.held = 0;
        self.observed = 0;
    }
}

impl Drop for BudgetReservation<'_> {
    /// Give back whatever a failed or abandoned read still holds.
    fn drop(&mut self) {
        // Anything still held here belongs to a read that failed or was
        // abandoned — return it so one bad file does not permanently consume
        // budget. A TRUE breach stays latched in `blown`, so this cannot
        // resurrect an over-budget workload.
        if let Some(b) = self.budget {
            let was_holding = self.observed > 0;
            b.release_abandoned(self.held, self.observed);
            if was_holding {
                b.holder_left();
            }
        }
    }
}

/// Read at most `max_bytes`, reserving budget BEFORE any byte is allocated.
///
/// `declared_len` is the file's length as the freshly-opened handle reports it;
/// it is a HINT, never trusted as the real size (the file can grow between stat
/// and read — the very race the per-file cap exists for). It lets the common
/// case claim exactly what it needs instead of a fixed chunk, which would fail
/// spuriously whenever the budget is smaller than the chunk.
///
/// Beyond the hint the reader probes ONE byte at a time to detect EOF, and only
/// claims a full chunk once it knows more data exists. Reading everything and
/// charging afterwards let concurrent workers each hold a whole file before any
/// of them counted it.
fn read_capped<R: std::io::Read>(
    mut r: R,
    max_bytes: Option<u64>,
    declared_len: Option<u64>,
    reservation: &mut BudgetReservation<'_>,
) -> Result<Vec<u8>> {
    // Never read past `max_bytes + 1`: the extra byte is what proves the file
    // grew past the per-file cap.
    let hard_cap = max_bytes.map(|m| m.saturating_add(1));

    let mut buf: Vec<u8> = Vec::new();
    if read_declared_length(&mut r, &mut buf, declared_len, hard_cap, reservation)? {
        return finish_capped(buf, max_bytes); // EOF inside the declared range
    }
    read_past_declared_length(&mut r, &mut buf, hard_cap, reservation)?;
    finish_capped(buf, max_bytes)
}

/// Claim step for a file that turned out LONGER than it declared.
const GROWTH_CHUNK: usize = 64 * 1024;

/// Bytes still allowed into a buffer holding `len`, under the per-file hard cap
/// (`max_bytes + 1`); unbounded without one.
fn bytes_left_under_cap(hard_cap: Option<u64>, len: usize) -> u64 {
    match hard_cap {
        Some(cap) => cap.saturating_sub(len as u64),
        None => u64::MAX,
    }
}

/// Fill a claimed window, returning how many bytes actually arrived.
///
/// The buffer is grown by `want` first and cut back to what was read, on
/// success and on error alike, so it never holds bytes that did not arrive.
fn fill_window<R: std::io::Read>(
    r: &mut R,
    buf: &mut Vec<u8>,
    want: usize,
) -> std::io::Result<usize> {
    let start = buf.len();
    buf.resize(start + want, 0);
    let mut filled = 0usize;
    while filled < want {
        match r.read(&mut buf[start + filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                buf.truncate(start + filled);
                return Err(e);
            }
        }
    }
    buf.truncate(start + filled);
    Ok(filled)
}

/// Step 1 of [`read_capped`]: read up to the length the handle declared.
/// Returns `true` when the stream ended inside that range.
fn read_declared_length<R: std::io::Read>(
    r: &mut R,
    buf: &mut Vec<u8>,
    declared_len: Option<u64>,
    hard_cap: Option<u64>,
    reservation: &mut BudgetReservation<'_>,
) -> Result<bool> {
    // 1. The declared length, claimed SPECULATIVELY: it is only what the handle
    //    says, and the file may read short. The claim is sized to whatever
    //    capacity exists — asking for the full declared length and treating a
    //    refusal as a breach failed workloads whose real bytes fit comfortably.
    let Some(len) = declared_len.filter(|l| *l > 0) else {
        return Ok(false);
    };
    let mut left = len.min(bytes_left_under_cap(hard_cap, 0));
    while left > 0 {
        let want = reservation.grow_speculative(left.min(reservation.available()));
        if want == 0 {
            break; // no capacity for speculation; the probe loop takes over
        }
        let filled = fill_window(r, buf, want as usize).map_err(|e| {
            reservation.shrink_to(buf.len() as u64);
            Error::IoError(e)
        })?;
        // Return the surplus of an over-declared file at once, so peers
        // waiting on capacity are unblocked as early as possible.
        reservation.shrink_to(buf.len() as u64);
        if (filled as u64) < want {
            return Ok(true);
        }
        left -= want;
    }
    Ok(false)
}

/// Step 2 of [`read_capped`]: read what lies past the declared length, one
/// probed byte and then one granted chunk at a time, until EOF or the hard cap.
fn read_past_declared_length<R: std::io::Read>(
    r: &mut R,
    buf: &mut Vec<u8>,
    hard_cap: Option<u64>,
    reservation: &mut BudgetReservation<'_>,
) -> Result<()> {
    // 2. Past the declared length. EOF is probed on the STACK — reading one byte
    //    into a local costs no aggregate budget, so a file that ends exactly at
    //    the cap is not refused for want of a byte to look ahead with. Only once
    //    a byte has actually been OBSERVED is it charged, and only that charge
    //    can prove a breach.
    loop {
        if bytes_left_under_cap(hard_cap, buf.len()) == 0 {
            break;
        }
        let Some(byte) = probe_one_byte(r, buf.len(), reservation)? else {
            break; // EOF — no budget was needed to find out
        };
        // A real byte exists: account for it before retaining it.
        reservation.grow_observed(1)?;
        buf.push(byte);

        // Bulk-read what capacity allows, never more than the file's own cap.
        let want = bytes_left_under_cap(hard_cap, buf.len())
            .min(GROWTH_CHUNK as u64)
            .min(reservation.available());
        if want == 0 {
            continue; // byte-at-a-time until capacity frees up or EOF
        }
        let granted = reservation.grow_speculative(want);
        if granted == 0 {
            continue;
        }
        let filled = fill_window(r, buf, granted as usize).map_err(|e| {
            reservation.shrink_to(buf.len() as u64);
            Error::IoError(e)
        })?;
        reservation.shrink_to(buf.len() as u64);
        if (filled as u64) < granted {
            break; // EOF
        }
    }
    Ok(())
}

/// Read one byte into a local, charging no budget: `None` at EOF. A read error
/// first shrinks the claim to the `held_len` bytes actually retained.
fn probe_one_byte<R: std::io::Read>(
    r: &mut R,
    held_len: usize,
    reservation: &mut BudgetReservation<'_>,
) -> Result<Option<u8>> {
    let mut probe = [0u8; 1];
    loop {
        match r.read(&mut probe) {
            Ok(0) => return Ok(None),
            Ok(_) => return Ok(Some(probe[0])),
            Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                reservation.shrink_to(held_len as u64);
                return Err(Error::IoError(e));
            }
        }
    }
}

/// Enforce the per-file cap on the ACTUAL bytes read.
///
/// [`read_capped`] reads one byte past the cap, so an over-limit file is
/// detected from the ACTUAL stream, not a (possibly stale) discovery-time
/// `metadata()` size — closing the window where a file grows between admission
/// and read. Over-cap is a soft skip error (`ParseError`), matching the
/// discovery-time size gate; `LimitExceeded` stays reserved for the hard
/// aggregate/count caps.
fn finish_capped(buf: Vec<u8>, max_bytes: Option<u64>) -> Result<Vec<u8>> {
    if let Some(max) = max_bytes {
        if buf.len() as u64 > max {
            return Err(Error::parse(format!(
                "file grew past max_file_size ({} bytes) between discovery and read",
                max
            )));
        }
    }
    Ok(buf)
}

/// What a guarded open's failure MEANS, as a code.
///
/// Only a proven containment event may carry a containment code: those make a
/// server answer a security refusal (422) and page whoever owns the deployment.
/// A file deleted between discovery and the read, or one this process may not
/// read, is ordinary partiality — the report says the file is missing from it
/// and the analysis carries on.
///
/// `ELOOP` is the one that IS a containment event on Unix: `O_NOFOLLOW` returns
/// it when the final component is a symlink, which is exactly the policy this
/// open exists to enforce. `ENOENT`/`ENOTDIR` mean the path no longer resolves;
/// everything else — permissions, storage, a device that went away — is a read
/// this process could not do.
#[cfg(not(windows))]
fn open_failure_code(error: &std::io::Error) -> SkipReason {
    #[cfg(unix)]
    match error.raw_os_error() {
        Some(libc::ELOOP) => return SkipReason::ContainmentOpenRefused,
        Some(libc::ENOENT) | Some(libc::ENOTDIR) => return SkipReason::UnresolvablePath,
        _ => {}
    }
    match error.kind() {
        std::io::ErrorKind::NotFound => SkipReason::UnresolvablePath,
        _ => SkipReason::Unreadable,
    }
}

/// Read a source file's bytes, enforcing containment on the file handle that is
/// actually read (not on a separate path check before a fresh `std::fs::read`).
///
/// When `containment_root` is `Some`, on Unix the file is opened with
/// `O_NOFOLLOW`, so the open FAILS if the final path component is a symlink —
/// the read-time swap of an admitted file to an escaping symlink is rejected AT
/// OPEN, and the bytes are then read from THAT handle, leaving no TOCTOU window
/// on the file itself. A canonical containment re-check guards a parent-component
/// swap. Without a containment root (direct callers), it is a plain read.
fn read_source_bytes(
    path: &Path,
    containment_root: Option<&Path>,
    max_bytes: Option<u64>,
    reservation: &mut BudgetReservation<'_>,
) -> Result<Vec<u8>> {
    let Some(root) = containment_root else {
        let file = std::fs::File::open(path).map_err(Error::IoError)?;
        let declared = file.metadata().ok().map(|m| m.len());
        return read_capped(file, max_bytes, declared, reservation);
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        // O_NONBLOCK: discovery admitted a REGULAR file, but the path can be
        // swapped for a FIFO before this open — a writer-less FIFO blocks a
        // plain open(2) forever, parking the worker (and its capacity) for
        // good. Non-blocking open + the regular-file check on the handle
        // below turn that swap into a prompt rejection. O_NONBLOCK has no
        // effect on regular-file reads.
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(path)
            .map_err(|e| {
                Error::refused(
                    path,
                    open_failure_code(&e),
                    format!(
                        "refusing to open {} under containment (O_NOFOLLOW): {}",
                        path.display(),
                        e
                    ),
                )
            })?;
        // Validate the OPENED HANDLE, not just the path. O_NOFOLLOW only refuses
        // a final-component symlink, so a PARENT-directory symlink could still
        // make open() read outside the tree. So: (a) confirm the path
        // canonicalizes inside the root, AND (b) confirm the inode we ACTUALLY
        // opened IS that in-tree file — a parent-swap that redirected the open
        // (even one reverted before the canonicalize) yields a dev/ino mismatch
        // and is rejected. This binds containment to the handle, not to a path
        // check that can race the read.
        let opened = file.metadata().map_err(Error::IoError)?;
        // Authoritative type check on the LIVE handle: anything but a regular
        // file (FIFO, device, directory) is refused before any read.
        if !opened.is_file() {
            return Err(Error::refused(
                path,
                SkipReason::NotARegularFile,
                format!(
                    "refusing to read {}: not a regular file at open time",
                    path.display()
                ),
            ));
        }
        // The file existed a moment ago — it was open. If it cannot be
        // resolved NOW it was deleted or moved under us, which is a race with
        // whoever owns the tree and not a sandbox event.
        let canonical = path
            .canonicalize()
            .map_err(|e| Error::refused(path, open_failure_code(&e), e.to_string()))?;
        if !crate::verify_path::is_beneath(root, &canonical) {
            return Err(Error::refused(
                path,
                SkipReason::ContainmentEscape,
                format!(
                    "{} resolves to {} outside containment root {} at read time",
                    path.display(),
                    canonical.display(),
                    root.display()
                ),
            ));
        }
        let in_tree = std::fs::metadata(&canonical)
            .map_err(|e| Error::refused(path, open_failure_code(&e), e.to_string()))?;
        if !is_same_file((opened.dev(), opened.ino()), (in_tree.dev(), in_tree.ino())) {
            return Err(Error::refused(
                path,
                SkipReason::ContainmentSwap,
                format!(
                    "{}: opened handle (dev={}, ino={}) does not match the in-tree file \
                 (dev={}, ino={}) — possible symlink swap; refusing to read",
                    path.display(),
                    opened.dev(),
                    opened.ino(),
                    in_tree.dev(),
                    in_tree.ino()
                ),
            ));
        }
        read_capped(file, max_bytes, Some(opened.len()), reservation)
    }
    #[cfg(windows)]
    {
        // ONE containment primitive for both read paths. This used to open by
        // name and check the NAME afterwards, so the handle it read from was
        // never the thing that had been checked. See
        // `verify_path::open_beneath_windows` for what Windows can and cannot
        // refuse, and for the parent-component limit that remains.
        // The typed error is what makes this classifiable at all: on Windows
        // BOTH policy refusals (a reparse point, a handle that landed outside
        // the root) and an ordinary ACL denial come back as
        // `PermissionDenied`, so an `io::Error` cannot tell a sandbox event
        // from a file somebody locked.
        let file = crate::verify_path::open_beneath_windows(root, path).map_err(|e| {
            Error::refused(
                path,
                e.code(),
                format!(
                    "{} is not readable under {}: {e}",
                    path.display(),
                    root.display()
                ),
            )
        })?;
        let declared = file.metadata().ok().map(|m| m.len());
        read_capped(file, max_bytes, declared, reservation)
    }
    #[cfg(not(any(unix, windows)))]
    {
        // Neither `openat2` nor a handle-identity primitive: reject a symlink
        // and re-check containment immediately before the read (narrower-but-
        // nonzero window; best effort on a platform we cannot do better on).
        let meta = std::fs::symlink_metadata(path).map_err(Error::IoError)?;
        if meta.file_type().is_symlink() {
            return Err(Error::refused(
                path,
                SkipReason::ContainmentOpenRefused,
                format!(
                    "refusing to read symlink at read time (containment): {}",
                    path.display()
                ),
            ));
        }
        let canonical = path
            .canonicalize()
            .map_err(|e| Error::refused(path, open_failure_code(&e), e.to_string()))?;
        if !crate::verify_path::is_beneath(root, &canonical) {
            return Err(Error::refused(
                path,
                SkipReason::ContainmentEscape,
                format!(
                    "{} resolves outside containment root {} at read time",
                    path.display(),
                    root.display()
                ),
            ));
        }
        let file = std::fs::File::open(&canonical).map_err(Error::IoError)?;
        let declared = file.metadata().ok().map(|m| m.len());
        read_capped(file, max_bytes, declared, reservation)
    }
}

/// Like [`parse_file_with_options`] but, when `containment_root` is `Some`,
/// enforces containment on the file handle that is actually read (see
/// `read_source_bytes`) — closing the discovery→read TOCTOU window. Between the
/// analyzer admitting a file and this open, a component could be swapped for a
/// symlink escaping the sandbox; the `O_NOFOLLOW` open rejects that at open time
/// and the bytes come from that same handle.
pub fn parse_file_contained(
    path: &Path,
    options: ParseOptions,
    containment_root: Option<&Path>,
    max_file_size: Option<u64>,
    budget: Option<&ByteBudget>,
    cancel: Option<&crate::cancel::CancellationToken>,
) -> Result<ParsedFile> {
    // The public entry derives the identity from the path it was given, and
    // validates it. It does NOT take one: an `Option<&str>` here let any caller
    // name a file whatever it liked — `a::b.py` included — which is the refusal
    // this crate enforces everywhere else, undone from inside.
    let identity = crate::source_path::to_report_path(path)
        .map_err(|rejection| Error::parse_at(path, rejection.to_string()))?;
    parse_file_contained_with_identity(
        path,
        &identity,
        options,
        containment_root,
        max_file_size,
        budget,
        cancel,
        None,
    )
}

/// [`parse_file_contained`], for a caller that already knows what the file is
/// CALLED in the report — the analyzer, whose identities are relative to the
/// analysis anchor rather than derived from the absolute path.
///
/// Takes a [`SourceIdentity`](crate::source_path::SourceIdentity), which only
/// the validating conversions can construct, so "already validated" is a fact
/// the type carries rather than a promise the call site makes.
#[allow(clippy::too_many_arguments)]
pub(crate) fn parse_file_contained_with_identity(
    path: &Path,
    identity: &crate::source_path::SourceIdentity,
    options: ParseOptions,
    containment_root: Option<&Path>,
    max_file_size: Option<u64>,
    budget: Option<&ByteBudget>,
    cancel: Option<&crate::cancel::CancellationToken>,
    cache: Option<&crate::parse_cache::ParseCache>,
) -> Result<ParsedFile> {
    // Cooperative cancellation: check on entry (before the read/parse) and again
    // after the parse (before the O(N) extraction pipeline). A timed-out request
    // therefore stops WITHIN a file, not only between files — bounding how long a
    // detached blocking thread (and its concurrency permit) keeps running.
    check_cancelled(cancel)?;
    let language = language_of_path(path)?;

    // The aggregate budget is claimed INSIDE the read, chunk by chunk, before
    // each chunk is allocated — so the bytes a worker holds are always already
    // accounted for and concurrent workers cannot collectively overshoot the
    // cap. A failed or short read returns its surplus automatically (the
    // reservation is RAII); a TRUE breach latches the budget so the whole
    // workload fails. `commit` hands the claim to the retained source below.
    // Installed HERE, before the read, and held for the whole read / parse /
    // extraction lifetime — NOT only for extraction, or a reader parked on
    // budget capacity cannot see the request's cancellation, which is the one
    // place a wait can actually be long.
    let _cancel_scope = crate::cancel::CancelScope::install(cancel);
    let source_bytes =
        read_committed_source(path, containment_root, max_file_size, budget, cancel)?;
    let source_hash = blake3::hash(&source_bytes).to_hex().to_string();

    // This one string becomes the file component of every entity's qualified
    // name (`<file>::<name>`), the key of every per-file map the analyzer
    // builds, and the path in the emitted report — so it is derived HERE, once,
    // and identifiers and lookups agree with each other in a way normalising at
    // any single downstream site would not achieve.
    //
    // POSIX separators on every platform. On Windows it carried `\`, and the
    // consequences were not cosmetic: a report consumer matching
    // `gc/lib.go::Helper` matched nothing, and same-directory package visibility
    // compared a `\`-spelled path against a `/`-spelled one and concluded the two
    // files were unrelated. Callers open these paths again; `/` is accepted by
    // Windows APIs, so nothing downstream loses the ability to read the file.
    //
    // It was `to_string_lossy()`, which cannot fail and therefore could not
    // refuse: two paths differing only in bytes that are not UTF-8 came back as
    // ONE string, and the second file to be parsed took the first one's place in
    // every map keyed by it. `source_path::to_report_path` refuses instead. The
    // analyzer drops such a file at discovery with a `SkippedFile`; this is the
    // gate for `parse_file` called directly, where there is no report to record
    // a skip in.
    // What this file is CALLED. The analyzer supplies the path relative to the
    // analysis anchor; deriving it here from the ABSOLUTE path instead put every
    // directory above the project into the name, so a checkout under `~/a::b/`
    // produced qualified names nothing could split and, once the spelling was
    // validated, no analysable files at all.
    let file_path = identity.as_str().to_string();
    let (source_bytes, normalized_digest) =
        normalize_external_bytes(path, language, &file_path, source_bytes)?;

    parse_read_source(
        ReadSource {
            path,
            language,
            file_path,
            source_bytes,
            source_hash,
            normalized_digest,
        },
        options,
        None,
        cancel,
        cache,
    )
}

/// One file's bytes, read through every gate, and what the file is called.
struct ReadSource<'p> {
    /// Where it was read from.
    path: &'p Path,
    /// The language its extension names.
    language: Language,
    /// What the report calls it.
    file_path: String,
    /// Its position-preserving UTF-8 representation, validated as UTF-8.
    source_bytes: Vec<u8>,
    /// Digest of the raw bytes, before optional external normalization.
    source_hash: String,
    /// Digest of the normalized bytes when a module opted in.
    normalized_digest: Option<String>,
}

/// Read `pf` again with the tree's syntax macros, from the bytes it kept:
/// no second read, so none of the gates a read passed is passed twice and the
/// budget is not charged again.
///
/// THE READING WITH FEWER ERRORS WINS, as between the readings of a file's
/// `#if` branches. A namespace written back is a brace the grammar now counts,
/// and where `#if` branches each open one, both read as one: nlohmann's
/// amalgamated `json.hpp` went from 92 errors to 258 and nested `nlohmann`
/// in itself three deep. Its headers, each with a balanced namespace, read as
/// well as before and keep the second reading.
pub(crate) fn parse_again_with(
    path: &Path,
    pf: ParsedFile,
    options: ParseOptions,
    macros: &SyntaxMacros,
    cancel: Option<&crate::cancel::CancellationToken>,
    cache: Option<&crate::parse_cache::ParseCache>,
) -> Result<ParsedFile> {
    let _cancel_scope = crate::cancel::CancelScope::install(cancel);
    let read = ReadSource {
        path,
        language: language_of_path(path)?,
        file_path: pf.file_path.clone(),
        source_bytes: pf.source_text.clone().into_bytes(),
        source_hash: pf.source_hash.clone(),
        // Syntax macro re-parsing is for C/C++ (built-in strict UTF-8).
        normalized_digest: None,
    };
    let again = parse_read_source(read, options, Some(macros), cancel, cache)?;
    let errors = |p: &ParsedFile| {
        p.parse_recovery
            .as_ref()
            .map_or(0, |r| r.error_nodes + r.missing_nodes)
    };
    Ok(if errors(&again) <= errors(&pf) {
        again
    } else {
        pf
    })
}

/// The inline namespaces a C++ file opens through its syntax macros, which
/// the grammar never sees: `FMT_BEGIN_NAMESPACE` opens `fmt::v12`.
///
/// Where each is written too: the namespace the macro line is written back
/// as spans the inline one it opens, `FMT_BEGIN_NAMESPACE` to
/// `FMT_END_NAMESPACE`.
fn add_the_inline_namespaces_macros_open(
    facts: &mut PrematFacts,
    macros: Option<&SyntaxMacros>,
    language: Language,
    (tree, source): (&tree_sitter::Tree, &str),
) {
    let (Some(macros), Language::Cpp) = (macros, language) else {
        return;
    };
    facts
        .cpp_inline_namespaces
        .extend(macros.inline_namespaces_opened(source));
    let lines: Vec<&str> = source.lines().collect();
    walk_tree(tree.root_node(), &mut |n| {
        let row = n.start_position().row;
        let opened = (n.kind() == "namespace_definition")
            .then(|| lines.get(row))
            .flatten()
            .and_then(|line| macros.inline_namespaces_of_a_line(line));
        for path in opened.into_iter().flatten() {
            let end = n.end_position().row as u32 + 1;
            facts
                .cpp_inline_spans
                .push((path.clone(), row as u32 + 1, end));
        }
    });
}

/// The facts of bytes already read: from the cache where they are there,
/// else parsed and stored.
fn parse_read_source(
    read: ReadSource,
    options: ParseOptions,
    macros: Option<&SyntaxMacros>,
    cancel: Option<&crate::cancel::CancellationToken>,
    cache: Option<&crate::parse_cache::ParseCache>,
) -> Result<ParsedFile> {
    let ReadSource {
        path,
        language,
        file_path,
        source_bytes,
        source_hash,
        normalized_digest,
    } = read;
    // A language module may rewrite the text before its grammar reads it;
    // the key holds the rewrite too, and the file keeps its own bytes.
    let prepared = prepared_by_module(path, language, &file_path, &source_bytes)?;
    // READ, THEN ASK THE CACHE. The bytes went through the same containment,
    // size and budget gates as a parse, and the key holds their digest — so a
    // hit is the facts of exactly these bytes, under exactly this name.
    let cached = cache.map(|c| {
        let prepared_digest = prepared.as_ref().map(|p| p.digest.as_str());
        let normalized_key = normalized_digest.as_ref().map(|d| {
            format!(
                "raw-normalized:{d}:prepared:{}",
                prepared_digest.unwrap_or("")
            )
        });
        let rewritten = normalized_key.as_deref().or(prepared_digest);
        let key = crate::parse_cache::key(&source_hash, &file_path, options, macros, rewritten);
        (c, key)
    });
    if let Some(entry) = cached.as_ref().and_then(|(c, key)| c.load(key)) {
        let read = ReadSource {
            path,
            language,
            file_path,
            source_bytes,
            source_hash,
            normalized_digest,
        };
        return reuse_cached_parse(read, entry, options, macros, cancel, prepared);
    }
    // Under a position map, what the module extracts is brought back to the
    // file before anything else reads it.
    let (prepared, translation) = position_map::Rewrite::split(prepared);

    let language = header_language_from_text(language, path, &source_bytes);
    // A `.h` of functions between namespace macros has no C++ in its own text.
    // Written back, a namespace is what it holds, and no C grammar reads one.
    let opens_a_namespace = macros.is_some_and(|m| {
        source_bytes
            .split_inclusive(|b| *b == b'\n')
            .any(|l| m.line_written(l).is_some())
    });
    let language = if language == Language::C && is_ambiguous_header(path) && opens_a_namespace {
        Language::Cpp
    } else {
        language
    };
    let parsed_bytes = prepared.as_deref().unwrap_or(&source_bytes);
    let tree = parse_with_grammar(path, language, parsed_bytes, macros, cancel)?;
    let (language, tree) = header_language_from_tree(language, path, tree, &source_bytes, cancel);
    if nests_deeper_than(&tree, MAX_NESTING) {
        return Err(Error::refused(
            path,
            SkipReason::NestedTooDeep,
            format!(
                "refusing to analyse {}: its code nests more than {MAX_NESTING} levels deep",
                path.display()
            ),
        ));
    }

    // The parse is done and the `Tree` owns its own data, so CONSUME the byte
    // buffer into the retained source string. It was validated as UTF-8 above,
    // so `from_utf8` reuses the Vec's allocation (zero-copy) — only ONE copy of
    // the source is ever alive, unlike `from_utf8_lossy(&bytes).into_owned()`
    // which allocated a second copy while `source_bytes` was still held.
    let written = macros
        .and_then(|m| with_the_namespaces_written(&source_bytes, m))
        .or(prepared);
    let source_str =
        String::from_utf8(source_bytes).expect("source_bytes validated as UTF-8 above");
    // The extractors read the names the tree holds from the text the grammar
    // read: where a macro line was written as the namespace it opens, the
    // namespace is named `fmt` and not by the bytes of `FMT_BEGIN_NAMESPACE`
    // under it. A language module's rewrite is read the same way. The file
    // keeps its own text, so a file read with its syntax macros, or through a
    // rewrite, holds a second copy while it is extracted.
    let written = written.map(|w| String::from_utf8(w).expect("checked as UTF-8 when written"));
    let read_as = written.as_deref().unwrap_or(&source_str);

    // Parse done; check cancellation before the extraction pipeline so a
    // timed-out request abandons this file without running its extractors.
    check_cancelled(cancel)?;

    // Install the token for the current thread so the shared `walk_tree*` walkers
    // — invoked deep inside the per-language extractors, whose signatures carry no
    // token — can poll it and bail out mid-walk on a pathologically large file.
    // (The cancellation scope was installed before the read and is still active.)
    let input = ExtractionInput {
        tree: &tree,
        source: read_as,
        file_path: &file_path,
        options,
    };
    // Every node's parent, recorded while this tree is read: the extractors
    // climb from node to node, and tree-sitter finds a parent by walking down
    // from the root.
    let parents = parents::Parents::install(&tree);
    let call_text = call_text::CallTextBudget::install(options.max_call_text_bytes, read_as);
    A_PART_NESTS_TOO_DEEP.set(false);
    let FileExtraction {
        mut entities,
        dependencies,
        call_edges,
        bridge_nodes,
        state_flow_points,
        boundary_contracts,
        declared_constants,
        module_chains,
        cyclomatic,
        module_links,
    } = extract_through(language, input, &source_str, translation.as_ref());

    // A `walk_tree*` walker may have bailed out mid-extraction on cancellation,
    // leaving partial vectors. Surface cancellation so the caller discards this
    // file rather than emitting a truncated (misleading) ParsedFile.
    check_cancelled(cancel)?;
    if A_PART_NESTS_TOO_DEEP.replace(false) {
        return Err(Error::refused(
            path,
            SkipReason::NestedTooDeep,
            format!(
                "refusing to analyse {}: code inside a macro nests more than {MAX_NESTING} levels deep",
                path.display()
            ),
        ));
    }

    mark_the_anonymous(&mut entities);
    let cyclomatic =
        cyclomatic.unwrap_or_else(|| cyclomatic_when_asked(input, language, &entities));
    check_cancelled(cancel)?;

    // Pre-materialize the per-file facts the serial resolution passes need from
    // the tree (import bindings, package/namespace, Ada with/use, C/C++
    // evidence) WHILE the tree is hot on this worker — same doctrine as the
    // folded `cyclomatic` above. This lets the analyzer drop the tree before the
    // serial passes run instead of retaining every file's AST (peak RSS).
    let mut facts = prematerialize_facts(&tree, read_as, &file_path, language);
    record_declared_import_facts(&mut facts, language, &entities, &module_links, &file_path);
    facts.module_links = module_links;
    add_the_inline_namespaces_macros_open(&mut facts, macros, language, (&tree, &source_str));

    // Read BEFORE the tombstone swap: an empty tree has no errors to report.
    let parse_recovery = recovery_in_the_file(&tree, translation.as_deref());
    let calls_cut = call_text.cut();
    drop(call_text);
    drop(parents);
    let tree = retained_tree(tree, options, language, translation.is_some());

    normalise_argument_flow_callees(&mut entities);
    for entity in &mut entities {
        entity.shrink_to_fit();
    }
    entities.shrink_to_fit();

    let parsed = ParsedFile {
        language,
        file_path,
        source_hash,
        source_text: source_str,
        tree,
        entities,
        dependencies,
        call_edges,
        bridge_nodes,
        state_flow_points,
        module_chains,
        boundary_contracts,
        declared_constants,
        cyclomatic,
        facts,
        parse_recovery,
        calls_cut,
    };
    // A walker that sees the cancellation stops mid-file and leaves partial
    // facts behind, and nothing after `prematerialize_facts` checks for it. The
    // analysis discards them; the cache must not keep them.
    if let Some((cache, key)) = &cached {
        if check_cancelled(cancel).is_ok() {
            cache.store(key, &parsed);
        }
    }
    Ok(parsed)
}

/// Retain only verified declarations from a registered module's exports,
/// together with its opt-in type evidence. Mapped extraction has already
/// discarded synthetic entities; nothing here may invent a module or type.
fn record_declared_import_facts(
    facts: &mut PrematFacts,
    language: Language,
    entities: &[crate::models::Entity],
    module_links: &language_module::ModuleLinks,
    file_path: &str,
) {
    if let Language::External(module) = language {
        if let Some(case) = module.module().declared_module_imports() {
            // Mapped extraction already discarded synthetic/inserted entities.
            // Only symbols offered for real module declarations of this very
            // file can name it in a later import; reject a dangling export.
            let declarations: std::collections::HashSet<&str> = entities
                .iter()
                .filter(|entity| {
                    entity.file_path == file_path
                        && entity.entity_type == crate::models::EntityKind::Module
                })
                .map(|entity| entity.qualified_name.as_str())
                .collect();
            facts.declared_import_modules = module_links
                .exports
                .iter()
                .filter(|export| {
                    !export.symbol.is_empty() && declarations.contains(export.entity.as_str())
                })
                .map(|export| export.symbol.clone())
                .collect();
            if module.module().qualified_type_references() {
                facts.qualified_import_types = verified_qualified_type_exports(
                    entities,
                    module_links,
                    &facts.declared_import_modules,
                    file_path,
                    case,
                );
                if module.module().imported_type_references() {
                    facts.local_type_names = entities
                        .iter()
                        .filter(|entity| {
                            entity.file_path == file_path
                                && matches!(
                                    entity.entity_type,
                                    crate::models::EntityKind::Class
                                        | crate::models::EntityKind::Struct
                                        | crate::models::EntityKind::Interface
                                )
                        })
                        .map(|entity| entity.name.clone())
                        .collect();
                }
            }
        }
    }
}

/// The text a language module rewrote a file to before its grammar reads it
/// (`LanguageModule::prepare`, `LanguageModule::prepare_mapped`), with its
/// position map when it has one, or `None` for a built-in language and for
/// a file the module reads as written.
///
/// A rewrite in place that moves a position, or a map that does not hold, is
/// refused HERE, before anything is parsed: the file is skipped as
/// `parse_error` rather than reported at lines and columns it does not hold.
fn prepared_by_module(
    path: &Path,
    language: Language,
    file_path: &str,
    source_bytes: &[u8],
) -> Result<Option<position_map::Rewrite>> {
    let Language::External(module) = language else {
        return Ok(None);
    };
    let source = std::str::from_utf8(source_bytes).map_err(|_| {
        Error::parse_at(path, format!("skipping non-UTF8 source file: {file_path}"))
    })?;
    module
        .prepared(source, file_path)
        .map_err(|why| Error::parse_at(path, why))
}

/// [`extract_file_facts`], brought back to the file when a language module
/// rewrote it under a position map: the map is in force while the module
/// extracts, so `languages::entity` reads its snippets from the file, and
/// every position is translated once it is done.
fn extract_through(
    language: Language,
    input: ExtractionInput<'_>,
    original: &str,
    translation: Option<&std::rc::Rc<position_map::Translation>>,
) -> FileExtraction {
    let Some(translation) = translation else {
        return extract_file_facts(language, input, original);
    };
    let in_force = position_map::InForce::install(std::rc::Rc::clone(translation));
    let mut out = extract_file_facts(language, input, original);
    drop(in_force);
    translation.bring_back(&mut out);
    out
}

/// What the parser recovered from, its first line in the file: brought back
/// through the position map a rewrite has.
fn recovery_in_the_file(
    tree: &tree_sitter::Tree,
    translation: Option<&position_map::Translation>,
) -> Option<ParseRecovery> {
    let recovery = parse_recovery_of(tree)?;
    Some(match translation {
        Some(t) => t.recovery(recovery),
        None => recovery,
    })
}

/// The parsed file a cache entry stands for, completed from the bytes just
/// read.
///
/// `prepared` is what a language module rewrote the file to: the grammar
/// reads it again, and the file keeps its own text.
///
/// No extractor runs. The tree is rebuilt only where something still reads
/// it — the same rule [`retained_tree`] applies to a fresh parse — and then
/// from the grammar alone, with the language the entry recorded, so a `.h`
/// is not told apart a second time.
fn reuse_cached_parse(
    read: ReadSource,
    entry: crate::parse_cache::Entry,
    options: ParseOptions,
    macros: Option<&SyntaxMacros>,
    cancel: Option<&crate::cancel::CancellationToken>,
    prepared: Option<position_map::Rewrite>,
) -> Result<ParsedFile> {
    // The entry recorded the language, so a `.h` is not told apart again.
    let ReadSource {
        path,
        file_path,
        source_bytes,
        source_hash,
        ..
    } = read;
    let language = entry.language;
    let (prepared, translation) = position_map::Rewrite::split(prepared);
    let tree = if translation.is_some()
        || (options.drop_tree_after_facts && !tree_needed_after_parse(language))
    {
        tombstone_tree()
    } else {
        let parsed_bytes = prepared.as_deref().unwrap_or(&source_bytes);
        parse_with_grammar(path, language, parsed_bytes, macros, cancel)?
    };
    check_cancelled(cancel)?;
    let source_text =
        String::from_utf8(source_bytes).expect("source_bytes validated as UTF-8 above");
    Ok(entry.into_parsed(file_path, source_hash, source_text, tree))
}

/// Return the request's cancellation as an error, when there is a token and it
/// has fired.
fn check_cancelled(cancel: Option<&crate::cancel::CancellationToken>) -> Result<()> {
    if let Some(c) = cancel {
        c.check()?;
    }
    Ok(())
}

/// The language a path's extension selects, or the refusal for a path that
/// has no extension or one no grammar reads.
fn language_of_path(path: &Path) -> Result<Language> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .ok_or_else(|| Error::UnsupportedLanguage(format!("no extension: {}", path.display())))?;

    Language::from_extension(ext)
        .ok_or_else(|| Error::UnsupportedLanguage(format!("unsupported extension: .{}", ext)))
}

/// Read the file under the aggregate byte budget and commit the claim, so the
/// bytes returned are already accounted for.
fn read_committed_source(
    path: &Path,
    containment_root: Option<&Path>,
    max_file_size: Option<u64>,
    budget: Option<&ByteBudget>,
    cancel: Option<&crate::cancel::CancellationToken>,
) -> Result<Vec<u8>> {
    let mut reservation = BudgetReservation::with_cancel(budget, cancel);
    let source_bytes = read_source_bytes(path, containment_root, max_file_size, &mut reservation)?;
    reservation.commit();
    Ok(source_bytes)
}

/// Only an external language may explicitly blank invalid non-semantic bytes.
/// No valid source byte can change, and the raw source hash is untouched.
fn normalize_external_bytes(
    path: &Path,
    language: Language,
    file_path: &str,
    raw: Vec<u8>,
) -> Result<(Vec<u8>, Option<String>)> {
    if std::str::from_utf8(&raw).is_ok() {
        return Ok((raw, None));
    }
    if let Language::External(module) = language {
        if let Some(normalized) = module.module().normalize_invalid_utf8(&raw, file_path) {
            if valid_byte_normalization(&raw, &normalized) {
                let digest = blake3::hash(&normalized).to_hex().to_string();
                return Ok((normalized, Some(digest)));
            }
            return Err(Error::parse_at(
                path,
                format!(
                    "language module '{}' invalid UTF-8 normalization for {file_path} must replace only invalid bytes with spaces and preserve every valid byte",
                    module.name()
                ),
            ));
        }
    }
    refuse_non_utf8(path, &raw)?;
    Ok((raw, None))
}

/// Compare whole valid regions and each invalid UTF-8 sequence. This also
/// proves line endings and byte positions are unchanged.
fn valid_byte_normalization(raw: &[u8], normalized: &[u8]) -> bool {
    if raw.len() != normalized.len() || std::str::from_utf8(normalized).is_err() {
        return false;
    }
    let mut at = 0;
    while at < raw.len() {
        match std::str::from_utf8(&raw[at..]) {
            Ok(_) => return raw[at..] == normalized[at..],
            Err(err) => {
                let invalid = at + err.valid_up_to();
                let end = invalid + err.error_len().unwrap_or(raw.len() - invalid);
                if raw[at..invalid] != normalized[at..invalid]
                    || !normalized[invalid..end].iter().all(|&b| b == b' ')
                {
                    return false;
                }
                at = end;
            }
        }
    }
    true
}

/// Refuse a file whose bytes are not UTF-8.
fn refuse_non_utf8(path: &Path, source_bytes: &[u8]) -> Result<()> {
    // Non-UTF8 files (e.g. encrypted blobs masquerading as .py/.ts) must
    // not reach the tree-sitter extractors. tree-sitter emits byte offsets
    // into the raw bytes, but `from_utf8_lossy` inserts 3-byte replacement
    // chars for each invalid sequence, which drifts the offsets vs the
    // UTF-8 string and causes char-boundary panics inside the extractors.
    // Fail cleanly so callers can skip the file.
    if std::str::from_utf8(source_bytes).is_err() {
        return Err(Error::parse_at(
            path,
            format!("skipping non-UTF8 source file: {}", path.display()),
        ));
    }
    Ok(())
}

/// Route a `.h` whose text carries an explicit C++ marker to C++; every other
/// language is returned as it came.
fn header_language_from_text(language: Language, path: &Path, source_bytes: &[u8]) -> Language {
    // `.h` is genuinely ambiguous — C and C++ share it, and it is the MOST
    // common extension for C++ headers. Mapping it to C by extension alone
    // parses `class`/`namespace`/inline methods with the C grammar, which
    // yields WRONG entities (a namespace surfaces as a function, a class as a
    // function) and silently drops every method declared in the header. Since
    // the header's own content settles the question, decide from the content.
    //
    // A `.c` is NOT ambiguous and must never be re-routed. The test below reads
    // `::` anywhere in the file, comments included, and sds.c documents
    // `sdstrim` with the example string `"AA...aHelloWorld     :::"`. Those
    // three colons switched 1 300 lines of C to the C++ grammar — and with it
    // every rule that asks what language a file is.
    match language {
        Language::C if is_ambiguous_header(path) && looks_like_cpp_header(source_bytes) => {
            Language::Cpp
        }
        other => other,
    }
}

/// Is this the one extension C and C++ share? `.hpp`/`.hxx` already map to C++
/// and `.c`/`.cpp` each name their own language.
fn is_ambiguous_header(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("h"))
}

/// The C# preprocessor keywords, which is what tells a directive from a `#`
/// that happens to start a line inside a string.
const CSHARP_DIRECTIVES: &[&str] = &[
    "if",
    "elif",
    "else",
    "endif",
    "region",
    "endregion",
    "pragma",
    "nullable",
    "define",
    "undef",
    "line",
    "warning",
    "error",
];

/// C# only: blank every preprocessor line, byte for byte.
///
/// `#if HAVE_DATE_TIME_OFFSET` written inside a method body defeats the C#
/// grammar: the class node ENDS at the directive, and every declaration after
/// it in the file is parsed as though it sat at top level. 67 of
/// Newtonsoft.Json's methods lost the class they belong to that way, so
/// `reader.Read()` on a `JsonTextReader` found no `Read` under that class and
/// answered with whatever the base declared.
///
/// Only the directive LINES go — never the code between them — and each is
/// replaced by as many spaces as it had bytes, so every offset, every line
/// number and every span after it is exactly what it was.
fn mask_preprocessor_lines(
    language: Language,
    source_bytes: &[u8],
    macros: Option<&SyntaxMacros>,
) -> Option<Vec<u8>> {
    if matches!(language, Language::Cpp | Language::C) {
        let exported = mask_export_macros(source_bytes);
        let bare = mask_bare_macro_lines(exported.as_deref().unwrap_or(source_bytes), macros);
        let masked = bare.or(exported);
        return match macros {
            Some(macros) => {
                let mut written = masked.unwrap_or_else(|| source_bytes.to_vec());
                macros.write_the_keywords(&mut written);
                Some(written)
            }
            None => masked,
        };
    }
    if language != Language::CSharp {
        return None;
    }
    let mut out = source_bytes.to_vec();
    let mut at = 0usize;
    for line in source_bytes.split_inclusive(|b| *b == b'\n') {
        if is_csharp_directive(line) {
            for byte in &mut out[at..at + line.len()] {
                if *byte != b'\n' && *byte != b'\r' {
                    *byte = b' ';
                }
            }
        }
        at += line.len();
    }
    Some(out)
}

/// Blank a line that is nothing but a macro invocation: `FMT_BEGIN_NAMESPACE`,
/// `FMT_PRAGMA_GCC(push_options)`, `Q_OBJECT`.
///
/// A name in CAPITALS alone on its line, with or without an argument list and
/// with no `;` after it, is a macro that expands to a declaration or a
/// namespace, and no grammar can read what it expands to: tree-sitter reads
/// `FMT_BEGIN_NAMESPACE` followed by a declaration as one broken declaration,
/// and the error it recovers from swallows what follows. fmt's `core.h` lost
/// 183 regions that way. Spaces replace the line byte for byte, so every
/// position in the report still points where it did.
///
/// A macro the tree defines as opening or closing namespaces is written as
/// what it opens or closes instead — `namespace fmt {`, `}` — over the same
/// bytes (see [`crate::cpp_macro_syntax`]).
fn mask_bare_macro_lines(source_bytes: &[u8], macros: Option<&SyntaxMacros>) -> Option<Vec<u8>> {
    let mut out: Option<Vec<u8>> = None;
    let mut at = 0usize;
    for line in source_bytes.split_inclusive(|b| *b == b'\n') {
        let blanked = if is_a_bare_macro_line(line) {
            Some(line.len())
        } else {
            a_macro_before_a_typed_declaration(line)
        };
        if let Some(end) = blanked {
            let masked = out.get_or_insert_with(|| source_bytes.to_vec());
            for byte in &mut masked[at..at + end] {
                if *byte != b'\n' && *byte != b'\r' {
                    *byte = b' ';
                }
            }
            if let Some((from, text)) = macros.and_then(|m| m.line_written(line)) {
                masked[at + from..at + from + text.len()].copy_from_slice(text.as_bytes());
            }
        }
        at += line.len();
    }
    out
}

/// A text with only its namespace macro lines written as what they open or
/// close, or `None` where it holds none.
fn with_the_namespaces_written(source_bytes: &[u8], macros: &SyntaxMacros) -> Option<Vec<u8>> {
    let mut out: Option<Vec<u8>> = None;
    let mut at = 0usize;
    for line in source_bytes.split_inclusive(|b| *b == b'\n') {
        if macros.line_written(line).is_some() {
            let written = out.get_or_insert_with(|| source_bytes.to_vec());
            write_the_namespace(&mut written[at..at + line.len()], macros);
        }
        at += line.len();
    }
    out
}

/// Write a line holding one namespace macro alone as what it opens or
/// closes, over the line's own bytes, the rest blank. Any other line is left.
fn write_the_namespace(line: &mut [u8], macros: &SyntaxMacros) {
    let Some((from, text)) = macros.line_written(line) else {
        return;
    };
    let text = text.as_bytes();
    for byte in line.iter_mut().filter(|b| **b != b'\n' && **b != b'\r') {
        *byte = b' ';
    }
    line[from..from + text.len()].copy_from_slice(text);
}

/// Where the macro ends in `LUAI_FUNC lua_Unsigned luaH_getn (lua_State *L,
/// Table *t);` — a name in capitals with an `_`, then a type, a name and its
/// `(`. Read as written, `LUAI_FUNC` was the type and `lua_Unsigned` the name
/// declared: lua's every function returning a typedef was declared nowhere,
/// and each call to one was said to leave the tree.
fn a_macro_before_a_typed_declaration(line: &[u8]) -> Option<usize> {
    let (start, end) = word_after(line, 0)?;
    if !is_in_capitals(&line[start..end]) || !line[start..end].contains(&b'_') || end - start < 3 {
        return None;
    }
    let (_, type_end) = word_after(line, end)?;
    let mut at = type_end;
    while line
        .get(at)
        .is_some_and(|b| b.is_ascii_whitespace() || *b == b'*')
    {
        at += 1;
    }
    let paren = line.get(at) == Some(&b'(');
    let (_, name_end) = if paren {
        (at, at)
    } else {
        word_after(line, at)?
    };
    let opens = paren || line[name_end..].trim_ascii_start().starts_with(b"(");
    opens.then_some(end)
}

/// `NAME` or `NAME(anything)` and nothing else on the line, the name in
/// capitals, digits and underscores, at least three characters long.
fn is_a_bare_macro_line(line: &[u8]) -> bool {
    let text = String::from_utf8_lossy(line);
    let text = text.trim();
    let name_end = text
        .find(|c: char| !(c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_'))
        .unwrap_or(text.len());
    let name = &text[..name_end];
    if name.len() < 3 || !name.starts_with(|c: char| c.is_ascii_uppercase()) {
        return false;
    }
    let rest = text[name_end..].trim_start();
    rest.is_empty() || one_parenthesised_group(rest)
}

/// Whether a text is exactly one `( … )`, its first parenthesis closing on
/// its last character: `(push_options)` is, `(void) cJSON_Delete(cJSON *item)`
/// is not — that is a declaration whose return type a macro writes.
fn one_parenthesised_group(text: &str) -> bool {
    if !text.starts_with('(') || !text.ends_with(')') || text.contains([';', '{']) {
        return false;
    }
    let mut depth = 0i32;
    for (at, c) in text.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return at + 1 == text.len();
                }
            }
            _ => {}
        }
    }
    false
}

/// Blank the visibility macro a library writes between `class` and the name.
///
/// `class LEVELDB_EXPORT Status { … };` is how every C++ library with a
/// published ABI declares a type, and no grammar can know that
/// `LEVELDB_EXPORT` is an attribute: tree-sitter reads the whole declaration as
/// a FUNCTION whose type is a class called `LEVELDB_EXPORT`, so the class, its
/// methods and every call to them disappear. On leveldb that is most of the
/// public API.
///
/// What is blanked: an identifier in CAPITALS between `class`/`struct`/`union`
/// and the type's own name, with the arguments it is given: fmt writes
/// `class FMT_SO_VISIBILITY("default") format_error`, and the brace the
/// grammar lost there closed `fmt` itself a little further on. `class FOO;`
/// keeps its name — nothing follows it — and `enum class Kind {` has no
/// capitals to blank. Spaces replace it byte for byte, so every line and
/// column in the report still points where it did.
fn mask_export_macros(source_bytes: &[u8]) -> Option<Vec<u8>> {
    let mut out: Option<Vec<u8>> = None;
    for (at, keyword) in keyword_positions(source_bytes) {
        let after = at + keyword;
        let Some((macro_at, name_end)) = word_after(source_bytes, after) else {
            continue;
        };
        let macro_end = arguments_after(source_bytes, name_end).unwrap_or(name_end);
        if !is_in_capitals(&source_bytes[macro_at..name_end])
            || word_after(source_bytes, macro_end).is_none()
        {
            continue;
        }
        let masked = out.get_or_insert_with(|| source_bytes.to_vec());
        for byte in &mut masked[macro_at..macro_end] {
            *byte = b' ';
        }
    }
    out
}

/// Where the `( … )` written right after a macro's name ends, when one is:
/// on one line, and holding no statement or block.
fn arguments_after(bytes: &[u8], from: usize) -> Option<usize> {
    let open = from
        + bytes[from..]
            .iter()
            .position(|b| !matches!(b, b' ' | b'\t'))?;
    if bytes[open] != b'(' {
        return None;
    }
    let mut depth = 0usize;
    for (offset, byte) in bytes[open..].iter().enumerate() {
        match byte {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(open + offset + 1);
                }
            }
            b'\n' | b';' | b'{' | b'}' => return None,
            _ => {}
        }
    }
    None
}

/// Where `class`, `struct` and `union` are written as words of their own.
fn keyword_positions(bytes: &[u8]) -> Vec<(usize, usize)> {
    let mut found = Vec::new();
    for keyword in [&b"class"[..], &b"struct"[..], &b"union"[..]] {
        let mut at = 0;
        while let Some(hit) = bytes[at..]
            .windows(keyword.len())
            .position(|window| window == keyword)
        {
            let start = at + hit;
            let before = start.checked_sub(1).map(|b| bytes[b]);
            if before.is_none_or(|b| !crate::c_decoration::is_word(b)) {
                found.push((start, keyword.len()));
            }
            at = start + keyword.len();
            if at + keyword.len() > bytes.len() {
                break;
            }
        }
    }
    found
}

/// The next identifier after a position, skipping whitespace only.
fn word_after(bytes: &[u8], from: usize) -> Option<(usize, usize)> {
    let start = from
        + bytes[from..]
            .iter()
            .position(|b| !b.is_ascii_whitespace())?;
    if !bytes[start].is_ascii_alphabetic() && bytes[start] != b'_' {
        return None;
    }
    let end = start
        + bytes[start..]
            .iter()
            .position(|b| !crate::c_decoration::is_word(*b))?;
    (end > start).then_some((start, end))
}

/// Is every letter of this word a capital, and is there at least one?
fn is_in_capitals(word: &[u8]) -> bool {
    word.iter().any(u8::is_ascii_uppercase)
        && !word.iter().any(u8::is_ascii_lowercase)
        && word.len() > 1
}

/// Is this line `#` followed by one of the directive keywords?
fn is_csharp_directive(line: &[u8]) -> bool {
    let after_hash = match line.iter().position(|b| !b.is_ascii_whitespace()) {
        Some(at) if line[at] == b'#' => &line[at + 1..],
        _ => return false,
    };
    let word = String::from_utf8_lossy(after_hash);
    let word = word.trim_start();
    CSHARP_DIRECTIVES.iter().any(|d| {
        word.strip_prefix(d)
            .is_some_and(|rest| rest.is_empty() || !rest.starts_with(char::is_alphanumeric))
    })
}

/// Parse the source with `language`'s grammar, aborting on cancellation.
fn parse_with_grammar(
    path: &Path,
    language: Language,
    source_bytes: &[u8],
    macros: Option<&SyntaxMacros>,
    cancel: Option<&crate::cancel::CancellationToken>,
) -> Result<tree_sitter::Tree> {
    let mut parser = tree_sitter::Parser::new();

    parser
        .set_language(language.grammar())
        .map_err(|e| Error::parse_at(path, format!("failed to set language: {}", e)))?;

    let masked = mask_preprocessor_lines(language, source_bytes, macros);
    let source_bytes = masked.as_deref().unwrap_or(source_bytes);
    match parse_cancellable(&mut parser, source_bytes, cancel) {
        Some(t) if matches!(language, Language::Cpp | Language::C) && t.root_node().has_error() => {
            Ok(c_repair::recover(
                &mut parser,
                source_bytes,
                cancel,
                t,
                language,
                macros.map(SyntaxMacros::tree),
            ))
        }
        Some(t) => Ok(t),
        None => {
            // Aborted by the progress callback → surface cancellation; a `None`
            // for any other reason is a real parse failure.
            check_cancelled(cancel)?;
            Err(Error::parse_at(
                path,
                format!("failed to parse: {}", path.display()),
            ))
        }
    }
}

/// A C or C++ tree read again with its conditional directives blanked,
/// where that reads with fewer errors.
///
/// `#if !defined(NDEBUG)` inside a constructor's initialiser list defeats the
/// grammar: snappy's `SnappyIOVecWriter` broke there, and every declaration
/// after it in `snappy.cc` lost the namespace and the class around it. Both
/// branches of every `#if` are then read as one, which is wrong where they
/// open a brace each — so the second reading is kept only when it holds
/// fewer errors than the first.
///
/// C++ is read a third time with the macros that open a declaration blanked
/// too — see [`blank_declaration_macros`] — and the reading with the fewest
/// errors wins. It returns the bytes that reading was made from, `None` for
/// the source as it came, for [`c_repair`] to go on from.
fn without_the_conditionals(
    parser: &mut tree_sitter::Parser,
    source_bytes: &[u8],
    cancel: Option<&crate::cancel::CancellationToken>,
    first: tree_sitter::Tree,
    language: Language,
) -> (tree_sitter::Tree, Option<Vec<u8>>) {
    let conditionals = blank_conditional_directives(source_bytes);
    let cpp = language == Language::Cpp;
    let macros = cpp
        .then(|| blank_declaration_macros(source_bytes))
        .flatten();
    let both = conditionals
        .as_deref()
        .filter(|_| cpp)
        .and_then(blank_declaration_macros);
    let mut best = first;
    let mut fewest = errors_in(&best);
    let mut text: Option<Vec<u8>> = None;
    for blanked in [conditionals, macros, both].into_iter().flatten() {
        if let Some(tree) = parse_cancellable(parser, &blanked, cancel) {
            let errors = errors_in(&tree);
            if errors < fewest {
                (best, fewest, text) = (tree, errors, Some(blanked));
            }
        }
    }
    (best, text)
}

/// The source with the macros in CAPITALS that open a line before a
/// declaration replaced by spaces, byte for byte; `None` where there are none.
///
/// `FMT_CONSTEXPR typed_node(const Arg& arg) : value(arg) {}` is a constructor
/// to the compiler and a function returning a `FMT_CONSTEXPR` to the grammar,
/// which then cannot read the initialiser list: the class around it closed
/// there, and the rest of fmt's `args.h` sat in the wrong scope. A macro is
/// blanked when its name holds an `_`, and what follows it is a declaration
/// keyword or a name and its `(`.
fn blank_declaration_macros(source_bytes: &[u8]) -> Option<Vec<u8>> {
    let mut out: Option<Vec<u8>> = None;
    for (from, to) in macro_statements_at_file_scope(source_bytes) {
        let blanked = out.get_or_insert_with(|| source_bytes.to_vec());
        for byte in &mut blanked[from..to] {
            if *byte != b'\n' && *byte != b'\r' {
                *byte = b' ';
            }
        }
    }
    let mut at = 0usize;
    for line in source_bytes.split_inclusive(|b| *b == b'\n') {
        let opening = macros_opening_a_declaration(line)
            .or_else(|| macros_alone_on_a_line(line))
            .map(|end| (0, end));
        let annotations = annotations_after_the_parameters(line)
            .into_iter()
            .chain(an_annotation_after_a_field(line));
        for (from, to) in opening.into_iter().chain(annotations) {
            let blanked = out.get_or_insert_with(|| source_bytes.to_vec());
            for byte in &mut blanked[at + from..at + to] {
                if *byte != b'\n' && *byte != b'\r' {
                    *byte = b' ';
                }
            }
        }
        at += line.len();
    }
    out
}

/// The spans of the macro calls in CAPITALS written as statements at the
/// start of a line, outside any indentation: `SNAPPY_FLAG(int32_t, bytes,
/// 10485760, "…");`. Each expands to a declaration the grammar cannot read
/// from the call — a negative literal where a parameter goes — and the
/// error swallowed the rest of `snappy_test_tool.cc`, namespace included. A
/// call followed by a body, `TEST(Suite, Name) {`, is a definition and stays.
fn macro_statements_at_file_scope(source: &[u8]) -> Vec<(usize, usize)> {
    let mut found = Vec::new();
    let mut at = 0usize;
    for line in source.split_inclusive(|b| *b == b'\n') {
        let start = at;
        at += line.len();
        let name_end = line
            .iter()
            .position(|b| !(b.is_ascii_uppercase() || b.is_ascii_digit() || *b == b'_'));
        let Some(name_end) = name_end.filter(|end| *end > 0 && line[..*end].contains(&b'_')) else {
            continue;
        };
        if line[name_end] != b'(' || !line[0].is_ascii_uppercase() {
            continue;
        }
        let Some(close) = closing_parenthesis(source, start + name_end) else {
            continue;
        };
        let after = source[close + 1..]
            .iter()
            .position(|b| !b.is_ascii_whitespace());
        if after.is_some_and(|i| source[close + 1 + i] == b';') {
            found.push((start, close + 1 + after.unwrap_or(0) + 1));
        }
    }
    found
}

/// The spans of the macros a declaration writes after its parameters:
/// `void Lock() EXCLUSIVE_LOCK_FUNCTION() {`, `void Change(ReaderState s)
/// LOCKS_EXCLUDED(mu_) {`. Clang reads them as attributes; the grammar loses
/// the method, and every `mutex_.Lock()` in leveldb then reached a class
/// declaring no `Lock`, which read as a call leaving the tree.
fn annotations_after_the_parameters(line: &[u8]) -> Vec<(usize, usize)> {
    const QUALIFIERS: &[&[u8]] = &[b"const", b"noexcept", b"override", b"final"];
    // `if (!ok) ASSERT_TRUE(Get(k));` is a statement: the macro holds calls.
    const STATEMENTS: &[&[u8]] = &[
        b"if", b"while", b"for", b"switch", b"else", b"return", b"case", b"do",
    ];
    let mut found = Vec::new();
    if word_after(line, 0).is_some_and(|(start, end)| STATEMENTS.contains(&&line[start..end])) {
        return found;
    }
    for (close, _) in line.iter().enumerate().filter(|(_, b)| **b == b')') {
        let mut at = close + 1;
        while let Some((start, end)) = word_after(line, at) {
            let word = &line[start..end];
            if QUALIFIERS.contains(&word) {
                at = end;
                continue;
            }
            let Some(shut) = is_a_macro_name(word)
                .then(|| closing_parenthesis(line, end))
                .flatten()
            else {
                break;
            };
            found.push((start, shut + 1));
            at = shut + 1;
        }
    }
    found
}

/// The span of the macro a field declaration writes after its name:
/// `Status bg_error_ GUARDED_BY(mutex_);`. Read as written, the field had no
/// type, and every call on `bg_error_` in leveldb was left unplaced.
fn an_annotation_after_a_field(line: &[u8]) -> Option<(usize, usize)> {
    let mut at = 0;
    let mut previous: Option<&[u8]> = None;
    while let Some(start) = line[at..]
        .iter()
        .position(|b| b.is_ascii_alphabetic() || *b == b'_')
    {
        let start = at + start;
        let end = start
            + line[start..]
                .iter()
                .position(|b| !crate::c_decoration::is_word(*b))?;
        let word = &line[start..end];
        let after_a_name = previous.is_some_and(|p| !is_a_macro_name(p))
            && line[..start]
                .trim_ascii_end()
                .last()
                .is_some_and(|b| crate::c_decoration::is_word(*b));
        if after_a_name && is_a_macro_name(word) {
            let shut = closing_parenthesis(line, end)?;
            let rest = line[shut + 1..].trim_ascii_start();
            return rest.starts_with(b";").then_some((start, shut + 1));
        }
        previous = Some(word);
        at = end;
    }
    None
}

/// Where the `(` right after `from` closes, on the same line.
fn closing_parenthesis(line: &[u8], from: usize) -> Option<usize> {
    let open = from + line[from..].iter().position(|b| !b.is_ascii_whitespace())?;
    if line[open] != b'(' {
        return None;
    }
    let mut depth = 0usize;
    for (at, byte) in line.iter().enumerate().skip(open) {
        match byte {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(at);
                }
            }
            _ => {}
        }
    }
    None
}

/// Where the run of macros opening this line ends, when a declaration follows.
fn macros_opening_a_declaration(line: &[u8]) -> Option<usize> {
    const OPENS_A_DECLARATION: &[&[u8]] = &[
        b"template",
        b"class",
        b"struct",
        b"union",
        b"auto",
        b"inline",
        b"constexpr",
        b"static",
        b"virtual",
        b"explicit",
        b"friend",
        b"void",
        b"bool",
        b"int",
        b"char",
        b"const",
    ];
    let mut end = 0;
    let mut next = word_after(line, 0)?;
    while is_a_macro_name(&line[next.0..next.1]) {
        end = next.1;
        next = word_after(line, end)?;
    }
    let word = &line[next.0..next.1];
    let called = line[next.1..].trim_ascii_start().starts_with(b"(");
    (end > 0 && (OPENS_A_DECLARATION.contains(&word) || called)).then_some(end)
}

/// Where a line of macros in CAPITALS ends, when it holds nothing else — or
/// nothing but a `:` after them.
///
/// `NLOHMANN_BASIC_JSON_TPL_DECLARATION` above `class basic_json …` is a
/// `template <…>` to the compiler and a stray name to the grammar, and so
/// is `NLOHMANN_JSON_NAMESPACE_BEGIN`; `JSON_PRIVATE_UNLESS_TESTED:` is a
/// `private:`. Read as written they made `json.hpp` one error from its first
/// line to its last, and every member of `basic_json` a free function.
fn macros_alone_on_a_line(line: &[u8]) -> Option<usize> {
    let mut end;
    let mut at = word_after(line, 0)?;
    loop {
        if !is_a_macro_name(&line[at.0..at.1]) {
            return None;
        }
        end = at.1;
        match word_after(line, end) {
            Some(more) => at = more,
            None => break,
        }
    }
    let rest = line[end..].trim_ascii();
    (rest.is_empty() || rest == b":")
        .then(|| end + (line[end..].len() - line[end..].trim_ascii_start().len()) + rest.len())
}

/// A name in CAPITALS with an `_` in it, as macros are written.
fn is_a_macro_name(word: &[u8]) -> bool {
    is_in_capitals(word) && word.len() >= 3 && word.contains(&b'_')
}

/// How much of the source a tree reads as errors: the bytes its error
/// nodes cover, and one for each missing node.
///
/// THE SIZE, NOT THE COUNT. nlohmann's `json.hpp` read as written is one
/// error node from its first line to its last; with its declaration macros
/// blanked it is 199 small ones around the class. Counted, the first reading
/// won, and every member of `basic_json` was read as a free function.
fn errors_in(tree: &tree_sitter::Tree) -> usize {
    let mut covered = 0;
    let mut stack = vec![tree.root_node()];
    while let Some(node) = stack.pop() {
        if node.is_missing() {
            covered += 1;
        } else if node.is_error() {
            covered += node.end_byte() - node.start_byte();
            continue;
        }
        let mut cursor = node.walk();
        stack.extend(node.children(&mut cursor));
    }
    covered
}

/// The source with every `#if`, `#ifdef`, `#ifndef`, `#elif`, `#else` and
/// `#endif` line replaced by spaces, byte for byte; `None` where it has none.
fn blank_conditional_directives(source_bytes: &[u8]) -> Option<Vec<u8>> {
    const CONDITIONALS: &[&[u8]] = &[b"if", b"ifdef", b"ifndef", b"elif", b"else", b"endif"];
    let mut out: Option<Vec<u8>> = None;
    let mut at = 0usize;
    for line in source_bytes.split_inclusive(|b| *b == b'\n') {
        let trimmed = line.trim_ascii_start();
        let word: Vec<u8> = trimmed
            .strip_prefix(b"#")
            .map(|rest| {
                rest.trim_ascii_start()
                    .iter()
                    .copied()
                    .take_while(|b| b.is_ascii_alphabetic())
                    .collect()
            })
            .unwrap_or_default();
        if CONDITIONALS.contains(&word.as_slice()) {
            let blanked = out.get_or_insert_with(|| source_bytes.to_vec());
            for byte in &mut blanked[at..at + line.len()] {
                if *byte != b'\n' && *byte != b'\r' {
                    *byte = b' ';
                }
            }
        }
        at += line.len();
    }
    out
}

/// Run `parser` over the source with a progress callback that aborts on
/// cancellation. `None` when the parse was aborted or failed.
fn parse_cancellable(
    parser: &mut tree_sitter::Parser,
    source_bytes: &[u8],
    cancel: Option<&crate::cancel::CancellationToken>,
) -> Option<tree_sitter::Tree> {
    // Parse with a progress callback so a long parse of a single large/pathological
    // file is ABORTED promptly on cancellation instead of running to completion on
    // a detached blocking thread (holding a concurrency permit). tree-sitter calls
    // the callback periodically during parsing; returning `Break` aborts the parse
    // (which then yields `None`). The caller disambiguates that from a genuine
    // parse failure by re-checking the token.
    let mut read = |offset: usize, _pos: tree_sitter::Point| -> &[u8] {
        source_bytes.get(offset..).unwrap_or(&[])
    };
    let mut on_progress = |_state: &tree_sitter::ParseState| {
        if cancel.is_some_and(|c| c.is_cancelled()) {
            std::ops::ControlFlow::Break(())
        } else {
            std::ops::ControlFlow::Continue(())
        }
    };
    let opts = tree_sitter::ParseOptions::new().progress_callback(&mut on_progress);
    parser.parse_with_options(&mut read, None, Some(opts))
}

/// The line a CALL is written on — where its NAME is, not where its receiver
/// starts.
///
/// `x\n    .trim()\n    .len()` is one call expression that starts at `x`, so
/// every call in a chain came back on the chain's first line. Measured against
/// rustc on `clap_builder`: 525 of the 719 call sites the compiler had and
/// muundo appeared to have missed were this and nothing else — a twenty-line
/// builder chain reporting twenty calls at one line.
///
/// One helper for all eleven extractors, because the shape is the same in each:
/// find what is being called, then walk down to the name inside it.
pub(crate) fn call_site_line(call: tree_sitter::Node) -> u32 {
    call_site_name(call).start_position().row as u32 + 1
}

/// The COLUMN that same name starts at, 1-based.
///
/// Read off the same node as the line, so the two together point at one token.
pub(crate) fn call_site_column(call: tree_sitter::Node) -> u32 {
    call_site_name(call).start_position().column as u32 + 1
}

/// The token that NAMES what a call expression calls.
fn call_site_name(call: tree_sitter::Node) -> tree_sitter::Node {
    let callee = call
        .child_by_field_name("function")
        .or_else(|| call.child_by_field_name("name"))
        .or_else(|| call.named_child(0))
        .unwrap_or(call);
    innermost_name(callee)
}

/// Walk a callee expression down to the identifier that names what is called.
fn innermost_name(node: tree_sitter::Node) -> tree_sitter::Node {
    let mut current = node;
    for _ in 0..32 {
        let inner = match current.kind() {
            "field_expression"
            | "member_expression"
            | "attribute"
            | "selector_expression"
            | "navigation_expression"
            | "member_access_expression" => current
                .child_by_field_name("field")
                .or_else(|| current.child_by_field_name("property"))
                .or_else(|| current.child_by_field_name("attribute"))
                .or_else(|| current.child_by_field_name("name"))
                .or_else(|| last_named_child(current)),
            "scoped_identifier"
            | "qualified_identifier"
            | "scoped_type_identifier"
            | "generic_function"
            | "selected_component" => current
                .child_by_field_name("name")
                .or_else(|| current.child_by_field_name("function"))
                .or_else(|| last_named_child(current)),
            "call_expression" | "method_invocation" | "invocation_expression" => current
                .child_by_field_name("function")
                .or_else(|| current.child_by_field_name("name")),
            // `await chain.json<T>()` parses, in tree-sitter-typescript, as a
            // call whose function is the AWAIT of the member — so the name is
            // one level inside, and so for a `!` or a pair of parentheses.
            "instantiation_expression"
            | "await_expression"
            | "non_null_expression"
            | "parenthesized_expression" => current
                .child_by_field_name("function")
                .or_else(|| current.named_child(0)),
            _ => None,
        };
        match inner {
            Some(next) if next.id() != current.id() => current = next,
            _ => break,
        }
    }
    current
}

/// Give an ambiguous `.h` read as C a second chance as C++ when its TREE shows a
/// member function, which no C header can contain.
fn header_language_from_tree(
    language: Language,
    path: &Path,
    tree: tree_sitter::Tree,
    source_bytes: &[u8],
    cancel: Option<&crate::cancel::CancellationToken>,
) -> (Language, tree_sitter::Tree) {
    // Second chance for an ambiguous `.h`: the textual check above catches the
    // explicit C++ markers, but some C++-only shapes have none — a member
    // function inside a struct/union (`union U { void store(); };`) is valid
    // C++, invalid C, and has no keyword to key on. tree-sitter-c is permissive
    // enough to accept it silently, so a parse-error criterion does not fire
    // either. Look for the STRUCTURE instead (see `c_tree_has_member_function`)
    // and re-parse with C++ when it is present.
    if language == Language::C
        && is_ambiguous_header(path)
        && c_tree_has_member_function(tree.root_node())
    {
        match reparse_as_cpp(source_bytes, cancel) {
            Some(cpp_tree) => (Language::Cpp, cpp_tree),
            None => (language, tree),
        }
    } else {
        (language, tree)
    }
}

/// The parsed file every extractor reads, and which optional passes to run.
#[derive(Clone, Copy)]
struct ExtractionInput<'a> {
    tree: &'a tree_sitter::Tree,
    source: &'a str,
    file_path: &'a str,
    options: ParseOptions,
}

/// Everything the language extractors produce for one file.
#[derive(Default)]
struct FileExtraction {
    entities: Vec<Entity>,
    dependencies: Vec<Dependency>,
    call_edges: Vec<CallEdge>,
    bridge_nodes: Vec<BridgeNode>,
    state_flow_points: Vec<StateFlowPoint>,
    module_chains: Vec<UseDefChain>,
    boundary_contracts: Vec<BoundaryContract>,
    declared_constants: std::collections::BTreeMap<String, String>,
    /// The complexity a module counted for its language; `None` for a built-in
    /// language, whose complexity the engine counts itself.
    cyclomatic: Option<HashMap<String, u32>>,
    /// What a module's file exports and links; empty for a built-in language.
    module_links: language_module::ModuleLinks,
}

/// The languages whose extractors look for HTTP state flow. Every other
/// language goes through [`extract_structure_only`].
const STATE_FLOW_LANGUAGES: &[Language] = &[
    Language::Python,
    Language::JavaScript,
    Language::TypeScript,
    Language::Tsx,
    Language::Rust,
    Language::Go,
    Language::Java,
    Language::CSharp,
];

/// Run `language`'s extractors over one parsed file. `original` is the
/// file's own text, which a language module may have rewritten into
/// `input.source` before its grammar read it.
fn extract_file_facts(
    language: Language,
    input: ExtractionInput<'_>,
    original: &str,
) -> FileExtraction {
    let mut out = FileExtraction::default();
    // For the high-traffic languages, entities / imports / inheritance /
    // calls are node-local facts collected by a SINGLE composite traversal
    // (`extract_core_facts`) instead of one walk per fact family.
    // State-flow, module-chain, and FFI-bridge extraction stay focused:
    // they use different walkers (parent-tracking / pruned) and subtree
    // strategies that don't fold into a per-node dispatch.
    // Boundary contracts come first because they need nothing from the
    // language dispatch: one implementation reads them for all fourteen.
    if input.options.extract_boundary_contracts {
        extract_boundary(input.tree, input.source, input.file_path, &mut out);
        out.declared_constants = boundary::file_constants(input.tree, input.source);
    }
    if let Language::External(language) = language {
        extract_with_module(language, input, original, &mut out);
    } else if STATE_FLOW_LANGUAGES.contains(&language) {
        extract_with_state_flow(language, input, &mut out);
    } else {
        extract_structure_only(language, input, &mut out);
    }
    out
}

/// A module's language: its module reads the file.
///
/// What the module was not asked for is dropped, so a module that always
/// extracts everything still honours the options.
fn extract_with_module(
    language: language_module::ExternalLanguage,
    input: ExtractionInput<'_>,
    original: &str,
    out: &mut FileExtraction,
) {
    let ExtractionInput {
        tree,
        source,
        file_path,
        options,
    } = input;
    let request = language_module::ExtractInput {
        tree,
        source,
        original,
        file_path,
        calls: options.extract_calls,
        module_chains: options.extract_module_chains,
        cyclomatic: options.compute_cyclomatic,
    };
    let mut facts = language_module::FileFacts::default();
    language.module().extract(&request, &mut facts);
    if !options.extract_calls {
        facts.call_edges.clear();
    }
    if !options.extract_module_chains {
        facts.module_chains.clear();
    }
    if !options.compute_cyclomatic {
        facts.cyclomatic.clear();
    }
    out.entities = facts.entities;
    out.dependencies = facts.dependencies;
    out.call_edges = facts.call_edges;
    out.module_chains = facts.module_chains;
    out.cyclomatic = Some(facts.cyclomatic);
    out.module_links = language_module::ModuleLinks {
        exports: facts.exports,
        links: facts.links,
        types: facts.types,
        members: facts.members,
    };
}

/// Dispatch for [`STATE_FLOW_LANGUAGES`].
fn extract_with_state_flow(
    language: Language,
    input: ExtractionInput<'_>,
    out: &mut FileExtraction,
) {
    match language {
        Language::Python => extract_python(input, out),
        Language::JavaScript => extract_javascript(input, out),
        // ArkTS is TypeScript plus nine node kinds, so the TypeScript
        // extractor reads it. What it does not yet know is
        // `struct_declaration` — ArkUI's component — which is handled there.
        Language::TypeScript | Language::Tsx | Language::ArkTs => extract_typescript(input, out),
        Language::Rust => extract_rust(input, out),
        Language::Go => extract_go(input, out),
        Language::Java => extract_java(input, out),
        Language::CSharp => extract_csharp(input, out),
        // Not a state-flow language: `extract_file_facts` sends those to
        // `extract_structure_only`, never here. Named rather than `_`, so a
        // new language fails to compile until it is given an extractor.
        Language::C
        | Language::Cpp
        | Language::Ada
        | Language::Kotlin
        | Language::Yaml
        | Language::Php
        | Language::External(_) => {}
    }
}

/// Dispatch for the languages outside [`STATE_FLOW_LANGUAGES`].
fn extract_structure_only(
    language: Language,
    input: ExtractionInput<'_>,
    out: &mut FileExtraction,
) {
    match language {
        Language::C => extract_c(input, out),
        Language::Cpp => extract_cpp(input, out),
        Language::Ada => extract_ada(input, out),
        Language::Kotlin => extract_kotlin(input, out),
        // ArkTS is a state-flow language (it goes through extract_typescript),
        // so it never reaches here — named so the match stays exhaustive and
        // the next language added cannot silently fall through to it.
        Language::ArkTs => extract_typescript(input, out),
        Language::Php => extract_php(input, out),
        Language::Yaml => {
            yaml::extract_entities(input.tree, input.source, input.file_path, &mut out.entities);
            // YAML has no imports, calls, or control flow in the tree-sitter sense.
        }
        // A state-flow language: `extract_file_facts` sends those to
        // `extract_with_state_flow`, never here. Named rather than `_`, for
        // the same reason as in `extract_with_state_flow`.
        Language::Python
        | Language::JavaScript
        | Language::TypeScript
        | Language::Tsx
        | Language::Rust
        | Language::Go
        | Language::Java
        | Language::CSharp => {}
        // A module's language: `extract_file_facts` hands it to its module.
        Language::External(_) => {}
    }
}

/// Python: core facts, state flow, module chains.
fn extract_python(input: ExtractionInput<'_>, out: &mut FileExtraction) {
    let ExtractionInput {
        tree,
        source,
        file_path,
        options,
    } = input;
    python::extract_core_facts(
        tree,
        source,
        file_path,
        &mut out.entities,
        &mut out.dependencies,
        options.extract_calls.then_some(&mut out.call_edges),
    );
    if options.extract_state_flow {
        python::extract_state_flow(tree, source, file_path, &mut out.state_flow_points);
    }
    if options.extract_module_chains {
        python::extract_module_chains(tree, source, &mut out.module_chains);
    }
}

/// The boundary contracts of any language.
///
/// One implementation for all fourteen, because the question — what does this
/// file agree with the outside about? — is the same everywhere, and the
/// evidence is the call site's own text rather than a per-language node kind.
fn extract_boundary(
    tree: &tree_sitter::Tree,
    source: &str,
    file_path: &str,
    out: &mut FileExtraction,
) {
    boundary::extract(tree, source, file_path, &mut out.boundary_contracts);
}

/// JavaScript: core facts, state flow, module chains.
fn extract_javascript(input: ExtractionInput<'_>, out: &mut FileExtraction) {
    let ExtractionInput {
        tree,
        source,
        file_path,
        options,
    } = input;
    javascript::extract_core_facts(
        tree,
        source,
        file_path,
        &mut out.entities,
        &mut out.dependencies,
        options.extract_calls.then_some(&mut out.call_edges),
    );
    if options.extract_state_flow {
        javascript::extract_state_flow(tree, source, file_path, &mut out.state_flow_points);
    }
    if options.extract_module_chains {
        javascript::extract_module_chains(tree, source, &mut out.module_chains);
    }
}

/// TypeScript and TSX: core facts, module chains (the JavaScript extractor's),
/// and state flow by the configured strategy.
fn extract_typescript(input: ExtractionInput<'_>, out: &mut FileExtraction) {
    let ExtractionInput {
        tree,
        source,
        file_path,
        options,
    } = input;
    typescript::extract_core_facts(
        tree,
        source,
        file_path,
        &mut out.entities,
        &mut out.dependencies,
        options.extract_calls.then_some(&mut out.call_edges),
    );
    if options.extract_module_chains {
        javascript::extract_module_chains(tree, source, &mut out.module_chains);
    }
    if options.extract_state_flow {
        match options.ts_stateflow_strategy {
            TsStateflowStrategy::Evidence => {
                typescript::extract_state_flow_evidence(
                    tree,
                    source,
                    file_path,
                    &mut out.state_flow_points,
                );
            }
            TsStateflowStrategy::Inversion => {
                typescript::extract_state_flow_inversion(
                    tree,
                    source,
                    file_path,
                    &mut out.state_flow_points,
                );
            }
        }
    }
}

/// Rust: core facts, FFI bridges, state flow, module chains.
fn extract_rust(input: ExtractionInput<'_>, out: &mut FileExtraction) {
    let ExtractionInput {
        tree,
        source,
        file_path,
        options,
    } = input;
    rust_lang::extract_core_facts(
        tree,
        source,
        file_path,
        &mut out.entities,
        &mut out.dependencies,
        options.extract_calls.then_some(&mut out.call_edges),
    );
    rust_lang::extract_ffi_bridges(tree, source, file_path, &mut out.bridge_nodes);
    if options.extract_state_flow {
        rust_lang::extract_state_flow(tree, source, file_path, &mut out.state_flow_points);
    }
    if options.extract_module_chains {
        rust_lang::extract_module_chains(tree, source, &mut out.module_chains);
    }
}

/// Go: core facts, state flow, module chains.
fn extract_go(input: ExtractionInput<'_>, out: &mut FileExtraction) {
    let ExtractionInput {
        tree,
        source,
        file_path,
        options,
    } = input;
    go::extract_core_facts(
        tree,
        source,
        file_path,
        &mut out.entities,
        &mut out.dependencies,
        options.extract_calls.then_some(&mut out.call_edges),
    );
    if options.extract_state_flow {
        go::extract_state_flow(tree, source, file_path, &mut out.state_flow_points);
    }
    if options.extract_module_chains {
        go::extract_module_chains(tree, source, &mut out.module_chains);
    }
}

/// Java: core facts, state flow, module chains.
fn extract_java(input: ExtractionInput<'_>, out: &mut FileExtraction) {
    let ExtractionInput {
        tree,
        source,
        file_path,
        options,
    } = input;
    java::extract_core_facts(
        tree,
        source,
        file_path,
        &mut out.entities,
        &mut out.dependencies,
        options.extract_calls.then_some(&mut out.call_edges),
    );
    if options.extract_state_flow {
        java::extract_state_flow(tree, source, file_path, &mut out.state_flow_points);
    }
    if options.extract_module_chains {
        java::extract_module_chains(tree, source, &mut out.module_chains);
    }
}

/// C#: core facts, state flow, module chains.
fn extract_csharp(input: ExtractionInput<'_>, out: &mut FileExtraction) {
    let ExtractionInput {
        tree,
        source,
        file_path,
        options,
    } = input;
    csharp::extract_core_facts(
        tree,
        source,
        file_path,
        &mut out.entities,
        &mut out.dependencies,
        options.extract_calls.then_some(&mut out.call_edges),
    );
    if options.extract_state_flow {
        csharp::extract_state_flow(tree, source, file_path, &mut out.state_flow_points);
    }
    if options.extract_module_chains {
        csharp::extract_module_chains(tree, source, &mut out.module_chains);
    }
}

/// C: core facts and module chains.
fn extract_c(input: ExtractionInput<'_>, out: &mut FileExtraction) {
    let ExtractionInput {
        tree,
        source,
        file_path,
        options,
    } = input;
    c_lang::extract_core_facts(
        tree,
        source,
        file_path,
        &mut out.entities,
        &mut out.dependencies,
        options.extract_calls.then_some(&mut out.call_edges),
    );
    if options.extract_module_chains {
        c_lang::extract_module_chains(tree, source, &mut out.module_chains);
    }
}

/// C++: core facts, and module chains from the C extractor.
fn extract_cpp(input: ExtractionInput<'_>, out: &mut FileExtraction) {
    let ExtractionInput {
        tree,
        source,
        file_path,
        options,
    } = input;
    cpp::extract_core_facts(
        tree,
        source,
        file_path,
        &mut out.entities,
        &mut out.dependencies,
        options.extract_calls.then_some(&mut out.call_edges),
    );
    if options.extract_module_chains {
        c_lang::extract_module_chains(tree, source, &mut out.module_chains);
    }
}

/// Ada: core facts and module chains.
fn extract_ada(input: ExtractionInput<'_>, out: &mut FileExtraction) {
    let ExtractionInput {
        tree,
        source,
        file_path,
        options,
    } = input;
    ada::extract_core_facts(
        tree,
        source,
        file_path,
        &mut out.entities,
        &mut out.dependencies,
        options.extract_calls.then_some(&mut out.call_edges),
    );
    if options.extract_module_chains {
        ada::extract_module_chains(tree, source, &mut out.module_chains);
    }
}

/// PHP: core facts.
fn extract_php(input: ExtractionInput<'_>, out: &mut FileExtraction) {
    let ExtractionInput {
        tree,
        source,
        file_path,
        options,
    } = input;
    php::extract_core_facts(
        tree,
        source,
        file_path,
        &mut out.entities,
        &mut out.dependencies,
        options.extract_calls.then_some(&mut out.call_edges),
    );
}

/// Kotlin: core facts and module chains.
fn extract_kotlin(input: ExtractionInput<'_>, out: &mut FileExtraction) {
    let ExtractionInput {
        tree,
        source,
        file_path,
        options,
    } = input;
    kotlin::extract_core_facts(
        tree,
        source,
        file_path,
        &mut out.entities,
        &mut out.dependencies,
        options.extract_calls.then_some(&mut out.call_edges),
    );
    if options.extract_module_chains {
        kotlin::extract_module_chains(tree, source, &mut out.module_chains);
    }
}

/// Mark each entity the source wrote no name for: `metadata.anonymous`.
///
/// Python's `<lambda1>` and JavaScript's `<route_handler#3>` are entities
/// with a name muundo made up. Doc coverage, the risk's function count and
/// the test surface read them as their parent's part, not as declarations
/// someone wrote and could document.
fn mark_the_anonymous(entities: &mut [Entity]) {
    for entity in entities
        .iter_mut()
        .filter(|e| crate::synthetic::is_anonymous_name(&e.name))
    {
        entity
            .metadata
            .insert("anonymous".to_string(), serde_json::Value::Bool(true));
    }
}

/// Whether an entity is anonymous: see [`mark_the_anonymous`].
pub(crate) fn is_anonymous(entity: &Entity) -> bool {
    entity
        .metadata
        .get("anonymous")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
}

/// Per-entity cyclomatic complexity for this file, or nothing when the parse
/// was asked not to compute it.
fn cyclomatic_when_asked(
    input: ExtractionInput<'_>,
    language: Language,
    entities: &[Entity],
) -> HashMap<String, u32> {
    // Fold cyclomatic complexity into THIS parse (tree + source already hot, and
    // the parse phase is parallel) rather than re-walking every retained tree in
    // the serial metric pass. Honors the same `CancelScope` the extractors do, so
    // a pathological file still bails mid-walk.
    if input.options.compute_cyclomatic {
        let anonymous: Vec<crate::metrics::cyclomatic::AnonymousSpan<'_>> = entities
            .iter()
            .filter(|e| is_anonymous(e))
            .filter(|e| {
                matches!(
                    e.entity_type,
                    crate::models::EntityKind::Function | crate::models::EntityKind::Method
                )
            })
            .map(|e| {
                (
                    e.line_number,
                    e.end_line.unwrap_or(e.line_number),
                    e.qualified_name.as_str(),
                )
            })
            .collect();
        crate::metrics::cyclomatic::compute_all_cyclomatic_with(
            input.tree,
            input.source,
            input.file_path,
            language,
            &anonymous,
        )
    } else {
        HashMap::new()
    }
}

/// The tree a [`ParsedFile`] keeps: the real one, or an empty tombstone when
/// the caller asked for it to be dropped and no later pass needs it — or
/// when it is the tree of a rewrite under a position map (`mapped`), whose
/// ranges are not the file's.
fn retained_tree(
    tree: tree_sitter::Tree,
    options: ParseOptions,
    language: Language,
    mapped: bool,
) -> tree_sitter::Tree {
    if mapped {
        return tombstone_tree();
    }
    // Drop the AST NOW (replace with an empty tombstone) for languages whose
    // only post-parse tree consumers are the facts just materialized. TS/TSX and
    // C++ keep it for their cross-file passes (the analyzer tombstones those
    // after 2c). This keeps the aggregate `parsed_files` from ever retaining
    // every file's AST at once — the dominant peak-RSS term.
    if options.drop_tree_after_facts && !tree_needed_after_parse(language) {
        tombstone_tree()
    } else {
        tree
    }
}

/// Cut every argument flow's callee down to a name, by [`callee_name`].
fn normalise_argument_flow_callees(entities: &mut [Entity]) {
    // ONE RULE, ONE PLACE — for the flows, which nothing downstream re-reads.
    //
    // Call EDGES are normalised later, after resolution: the resolver reads the
    // receiver out of the raw text (`PathBuf::from("/tmp").join` → the hint
    // `PathBuf`, expanded through the file's `use` bindings into
    // `std::path::PathBuf::join`), so cutting the expression down to a name
    // HERE would take away what it works from. An argument flow has no such
    // pass; its callee is published as extracted.
    for entity in entities {
        if let Some(features) = &mut entity.body_features {
            for flow in &mut features.argument_flows {
                let name = callee_name(&flow.callee);
                // Compared, not measured — see `cut_callees_to_names`.
                if name != flow.callee {
                    flow.callee = name.to_string();
                }
            }
        }
    }
}

/// Words that may stand in front of a call without being part of what is
/// called.
///
/// `await invoke<T>("cmd")` is a call to `invoke`. The generic form is what
/// exposed this: tree-sitter hands the plain `await invoke(x)` back as the call
/// alone, but on `await invoke<T>(x)` the `await` comes with it, so 23 edges
/// across two real trees were calls to `await invoke` and `await request` —
/// names that exist nowhere, in the async code that is most of a modern
/// codebase.
const CALL_PREFIX_KEYWORDS: &[&str] = &["await", "yield", "new", "typeof", "void", "delete"];

/// Drop those words from the front, however many there are (`await new X`).
fn strip_call_prefix(text: &str) -> &str {
    let mut s = text.trim_start();
    while let Some(at) = s.find(char::is_whitespace) {
        if !CALL_PREFIX_KEYWORDS.contains(&&s[..at]) {
            break;
        }
        s = s[at..].trim_start();
    }
    s
}

/// The callee reduced to the path a call resolves through: no leading operator
/// word, no type argument, nothing else changed.
///
/// [`callee_name`] cuts a chain down to its last segment, which is only right
/// once resolution has had its turn at the receiver. This half is right BEFORE
/// resolution: neither an `await` nor a type argument is part of the path, and
/// leaving the argument there puts a `::` inside the brackets for the
/// resolver's own "scope, then name" cut to land in.
pub fn callee_path_for_resolution(text: &str) -> &str {
    strip_turbofish(strip_call_prefix(text.trim_end()))
}

/// The name of an immediately-invoked closure, which has none of its own.
///
/// This engine already gives an anonymous route callback a name that says
/// where it is rather than what it is called — `file::<route_handler#N>` — and
/// an anonymous closure called on the spot got a PARAGRAPH OF SOURCE instead,
/// in a field the reference calls a name. Eleven of them in 185 000 edges, each
/// a few hundred characters of code where a consumer expects an identifier.
///
/// The name is not invented: it says the one true thing about the callee, that
/// it is a closure and has no name.
pub const ANONYMOUS_CLOSURE: &str = "<closure>";

/// A callee is a NAME. This is the rule that makes that true.
///
/// Every extractor takes the callee from the source text of the expression
/// being called, and for a method chain that text is the WHOLE receiver:
///
/// ```text
/// v.iter()
///     .map(|x| x + 1)
///     .collect()          →  callee = "v.iter()\n    .map(|x| x + 1)\n    .collect"
/// ```
///
/// Three things went wrong with that, and none of them looked like a defect.
/// Thirteen per cent of the call edges of a real Rust tree named no entity that
/// exists, so fan-out, hotspot scores and the reachable set counted them. The
/// same text landed in `argument_flows`, where it was a third of the report's
/// bytes. And a chain that merely mentions `::` — `qn.split("::").nth` — is
/// read by the qualified-name rule as `<file>::<name>`, so `verify` demanded a
/// file called `qn.split("` and refused the whole report: muundo could not
/// verify its own analysis of any Rust project, its own included.
///
/// WHAT IS KEPT. A text that is already a name — identifiers joined by `::` or
/// `.`, plus a trailing `!` for a macro — is returned whole: `express.Router`,
/// `std::path::PathBuf::from`, `self.inner.get`. That form is what pattern
/// rules match on and it is not touched.
///
/// WHAT IS CUT. Anything else is an expression, and the only part of an
/// expression that names what is called is the segment after its last
/// TOP-LEVEL `.` or `::` — top-level meaning outside any brackets, so the dots
/// inside `map(|x| x.y)` do not count. `v.iter().map(…).collect` is a call to
/// `collect`.
///
/// WHAT IS REFUSED. When that segment is still not a name, the original text is
/// returned unchanged. Inventing a name for something this rule cannot read
/// would be worse than a caller seeing the expression and knowing it did not
/// parse into one. The shape that lands there is an immediately-invoked
/// closure — `(|| { … })()`, `(() => { … })()` — which genuinely has no name;
/// ten of them in 43 000 edges across three real projects.
pub fn callee_name(text: &str) -> &str {
    let trimmed = strip_turbofish(strip_call_prefix(text.trim()));
    if is_name_like(trimmed) {
        return trimmed;
    }
    // A CLOSURE CALLED ON THE SPOT, and only that. Anything else that is not a
    // name is handed back as it came: saying `<closure>` about a fragment
    // would name it wrongly, and "I could not name this" is the honest answer
    // for a shape nobody has looked at yet.
    //
    // BEFORE the tail rule, not after. Go's `func() int { … }()` reduces under
    // it to `func` — a keyword, handed out as if it were a function's name —
    // and `function () { … }()` to `function`. Both are indistinguishable in a
    // report from a real call, and a Go corpus has thousands of them.
    if is_immediately_invoked_closure(trimmed) {
        return ANONYMOUS_CLOSURE;
    }
    let tail = strip_turbofish(tail_after_top_level_separator(trimmed));
    let tail = strip_turbofish(strip_trailing_group(tail));
    if is_name_like(tail) {
        return tail;
    }
    trimmed
}

/// Is this expression a function literal — `|| { … }`, `() => …`,
/// `function () { … }`, `func() int { … }`, `lambda: …`, `async || …`?
///
/// The parentheses are OPTIONAL. Rust, JavaScript and Python need them to
/// invoke a literal on the spot, so the rule was written as if every language
/// did; Go does not, and `func() int { … }()` is ordinary Go.
fn is_immediately_invoked_closure(text: &str) -> bool {
    let inner = text
        .strip_prefix('(')
        .and_then(|t| t.strip_suffix(')'))
        .unwrap_or(text)
        .trim_start();
    let inner = inner.strip_prefix("async").map_or(inner, str::trim_start);
    let inner = inner.strip_prefix("move").map_or(inner, str::trim_start);
    starts_a_function_literal(inner)
}

/// The head of a function literal, in every spelling the supported languages
/// use for one.
///
/// The four words are RESERVED in the languages that spell a literal with
/// them, so a call to something of that name cannot exist there — and a call
/// that is simply named `func` never reaches this test, because a bare name is
/// returned before it. The character after the word must not continue it, or
/// `functionalize(x)()` would be read as a closure — nor be a `.` or a `::`:
/// in a language where the word is free, `function.child(…)` is a variable
/// named `function`, and a call on it.
fn starts_a_function_literal(inner: &str) -> bool {
    if inner.starts_with('|') || inner.starts_with("()") {
        return true;
    }
    ["function", "func", "fn", "lambda"].iter().any(|word| {
        inner.strip_prefix(word).is_some_and(|rest| {
            !rest.starts_with(|c: char| c.is_alphanumeric() || c == '_' || c == '.')
                && !rest.starts_with("::")
        })
    })
}

/// `v.parse::<u64>` → `v.parse`, `decode_as<nlohmann::json>` → `decode_as`.
///
/// The TYPE a call is instantiated with is not part of what it is called:
/// `collect::<Vec<_>>` and `collect::<HashSet<_>>` are the same function, and
/// keeping the argument makes them two names — and keeps a `<` in a field the
/// qualified-name rule reads as `<file>::<name>`.
///
/// **This used to look for `::<`, which is Rust's spelling and nobody else's.**
/// C++, C#, Java, Kotlin and TypeScript write `Name<T>`, so their calls carried
/// the argument: in one C++ SDK `detail::decode_as` appeared under sixty
/// different names, and in one C# SDK `_client.SendAsync` under fifteen. The
/// rule was written down and honoured for one language of the twelve.
///
/// The match is BALANCED, so `Dictionary<string, List<int>>` goes in one step
/// and a lone `>` with no opener — which is what a partially captured
/// expression looks like — is left exactly as it came.
fn strip_turbofish(s: &str) -> &str {
    let mut s = s.trim_end();
    while s.ends_with('>') {
        let bytes = s.as_bytes();
        let mut depth = 0i32;
        let mut open = None;
        let mut i = bytes.len();
        while i > 0 {
            i -= 1;
            match bytes[i] {
                b'>' => depth += 1,
                b'<' => {
                    depth -= 1;
                    if depth == 0 {
                        open = Some(i);
                        break;
                    }
                }
                _ => {}
            }
        }
        let Some(at) = open else { break };
        let head = &s[..at];
        // Rust writes the separator before the argument; everyone else does not.
        let head = head.strip_suffix("::").unwrap_or(head);
        // A type argument follows a NAME. `a < b` is a comparison, and `<T>`
        // standing alone names nothing — neither is a call this can rename.
        if !head.ends_with(|c: char| c.is_alphanumeric() || c == '_') {
            break;
        }
        s = head;
    }
    s
}

/// Identifiers joined by `::` or `.`, optionally ending in `!` (a macro).
///
/// A segment may also be a FILE, because that is what a resolved callee is
/// made of: `analyzer.rs::analyze`, `pkg/a.go::helper`, `src/parser/mod.rs::f`.
/// Refusing a slash here cut every resolved cross-file edge down to its bare
/// method name — the resolution, discarded a second time.
fn is_name_like(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    let body = s.strip_suffix('!').unwrap_or(s);
    if body.is_empty() {
        return false;
    }
    // A LITERAL IS NOT AN IDENTIFIER. `2_u64.pow`, `60u16.min` and
    // `/Alchemy/i.test` are calls to `pow`, `min` and `test` on a literal
    // receiver, and reading the whole thing as a name gave each literal its own
    // node — so the method's fan-in counted every OTHER caller and not these.
    //
    // Only the first segment, and only when there is no `::`: a resolved
    // callee is `<file>::<name>`, and a source file may legitimately be called
    // `2fa.py`. Refusing that one would cut a cross-file edge down to a bare
    // method name, which is the regression this rule already carries a scar
    // from.
    if !body.contains("::") && !starts_like_identifier(body) {
        return false;
    }
    segments_are_names(body)
}

/// Does `s` start the way an identifier does — a letter, `_` or `$`?
fn starts_like_identifier(s: &str) -> bool {
    s.starts_with(|c: char| c.is_alphabetic() || c == '_' || c == '$')
}

/// A character that may sit inside one segment of a name, a file path segment
/// included.
fn is_name_segment_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '-' || c == '/'
}

/// Non-empty segments joined by `::` or `.`, and nothing else.
fn segments_are_names(body: &str) -> bool {
    let mut chars = body.chars().peekable();
    let mut segment_len = 0usize;
    while let Some(c) = chars.next() {
        if is_name_segment_char(c) {
            segment_len += 1;
            continue;
        }
        if c == ':' {
            // `::`, never a single colon.
            if chars.next() != Some(':') || segment_len == 0 {
                return false;
            }
        } else if c == '.' {
            if segment_len == 0 {
                return false;
            }
        } else {
            return false;
        }
        segment_len = 0;
    }
    segment_len > 0
}

/// Everything after the last `.` or `::` that sits outside every bracket.
fn tail_after_top_level_separator(s: &str) -> &str {
    let bytes = s.as_bytes();
    let mut scan = SeparatorScan::default();
    let mut i = 0;
    while i < bytes.len() {
        i = match scan.in_str {
            Some(quote) => scan.step_in_string(bytes, i, quote),
            None => scan.step_in_code(bytes, i),
        };
    }
    match scan.cut {
        Some(at) if at <= s.len() && s.is_char_boundary(at) => &s[at..],
        _ => s,
    }
}

/// The state of [`tail_after_top_level_separator`]'s left-to-right byte scan.
#[derive(Default)]
struct SeparatorScan {
    /// Bracket nesting at the current byte; separators count only at 0.
    depth: i32,
    /// Byte index just past the last top-level separator seen.
    cut: Option<usize>,
    /// The quote of the string literal the scan is inside, if any.
    in_str: Option<u8>,
}

impl SeparatorScan {
    /// Consume one byte inside a string literal; returns the next index.
    fn step_in_string(&mut self, bytes: &[u8], i: usize, quote: u8) -> usize {
        let c = bytes[i];
        if c == b'\\' {
            return i + 2;
        }
        if c == quote {
            self.in_str = None;
        }
        i + 1
    }

    /// Consume one byte of code, skipping a whole literal when one starts
    /// here; returns the next index.
    fn step_in_code(&mut self, bytes: &[u8], i: usize) -> usize {
        let c = bytes[i];
        let last = match c {
            // ONLY the double quote opens a string. A single quote is a
            // lifetime in Rust (`&'a str`) or an apostrophe in a comment ("the
            // project's default"), and reading either as a string swallowed the
            // rest of the expression — including the `.` before the method
            // actually being called.
            // A RAW STRING carries whatever it likes, quotes included:
            // `r#"(?i)\b{}\s*:"#`. Skipped whole, or its contents are read as
            // structure.
            b'r' if matches!(bytes.get(i + 1), Some(b'#') | Some(b'"')) => {
                raw_string_end(bytes, i).unwrap_or(i)
            }
            b'"' => {
                self.in_str = Some(c);
                i
            }
            // A CHAR LITERAL is skipped whole, because it can contain the very
            // characters this scan is counting: `.trim_matches('"')` ends the
            // chain with a double quote inside a char.
            b'\'' => char_literal_end(bytes, i).unwrap_or(i),
            _ => self.note_structure(bytes, i),
        };
        last + 1
    }

    /// Track brackets and top-level separators at byte `i`; returns the index
    /// of the last byte consumed (`i + 1` for a two-byte separator).
    fn note_structure(&mut self, bytes: &[u8], i: usize) -> usize {
        match bytes[i] {
            b'(' | b'[' | b'{' => self.depth += 1,
            b')' | b']' | b'}' => self.depth -= 1,
            b'.' if self.depth == 0 => self.cut = Some(i + 1),
            // `->` IS C AND C++ MEMBER ACCESS, and does the same job as `.`.
            // Without it `it->is_null` was the name of the call, so the same
            // method reached through a pointer and through a reference were two
            // different functions in the graph.
            //
            // At depth 0 only: a C++ trailing return type (`auto f() -> int`)
            // and a closure with a declared return type both sit inside the
            // parentheses or braces this counts.
            b'-' if self.depth == 0 && bytes.get(i + 1) == Some(&b'>') => {
                self.cut = Some(i + 2);
                return i + 1;
            }
            b':' if self.depth == 0 && bytes.get(i + 1) == Some(&b':') => {
                self.cut = Some(i + 2);
                return i + 1;
            }
            _ => {}
        }
        i
    }
}

/// The index of the closing quote of a Rust raw string starting at `at`, if
/// one starts there. `r"…"`, `r#"…"#`, `r##"…"##`.
fn raw_string_end(bytes: &[u8], at: usize) -> Option<usize> {
    let mut i = at + 1;
    let hashes = {
        let start = i;
        while bytes.get(i) == Some(&b'#') {
            i += 1;
        }
        i - start
    };
    if bytes.get(i) != Some(&b'"') {
        return None;
    }
    i += 1;
    // The terminator is a quote followed by the same number of hashes.
    while i < bytes.len() {
        if bytes[i] == b'"' {
            let mut seen = 0;
            while seen < hashes && bytes.get(i + 1 + seen) == Some(&b'#') {
                seen += 1;
            }
            if seen == hashes {
                return Some(i + hashes);
            }
        }
        i += 1;
    }
    None
}

/// The index just past a Rust char literal starting at `at`, if one starts
/// there. `None` for a lifetime or an apostrophe, which are not literals and
/// must not swallow anything.
fn char_literal_end(bytes: &[u8], at: usize) -> Option<usize> {
    // `'x'` or `'\n'` or `'\u{1F600}'` — short, and always closed.
    let mut i = at + 1;
    if bytes.get(i) == Some(&b'\\') {
        // THE ESCAPED BYTE IS SKIPPED FIRST: in `'\''` it is the quote itself,
        // and stopping there closed the literal one byte early.
        i += 2;
        // An escape can be long (`\u{...}`); stop at the closing quote.
        while i < bytes.len() && bytes[i] != b'\'' && i - at < 12 {
            i += 1;
        }
    } else {
        // One character, which may be multi-byte UTF-8.
        while i < bytes.len() && (bytes[i] & 0b1100_0000) == 0b1000_0000 {
            i += 1;
        }
        i += 1;
    }
    (bytes.get(i) == Some(&b'\'')).then_some(i)
}

/// `json!({…})` → `json!`. A name followed by the arguments it was called with.
fn strip_trailing_group(s: &str) -> &str {
    let s = s.trim();
    let Some(open) = s.find(['(', '[', '{']) else {
        return s;
    };
    if s.ends_with([')', ']', '}']) {
        &s[..open]
    } else {
        s
    }
}

#[cfg(test)]
mod callee_prefix_tests {
    use super::callee_name;

    /// `await` is not part of what is called.
    ///
    /// tree-sitter hands `await invoke(x)` back as the call alone, so this was
    /// invisible until a call took a type argument: on `await invoke<T>(x)` the
    /// keyword came with it. 23 edges across two real trees were calls to
    /// `await invoke` and `await request`, names that exist nowhere — in the
    /// async code that is most of a modern codebase.
    #[test]
    fn a_leading_operator_word_is_not_part_of_the_name() {
        assert_eq!(callee_name("await invoke"), "invoke");
        assert_eq!(callee_name("await invoke<T>"), "invoke");
        assert_eq!(callee_name("await client.send<Payload>"), "client.send");
        assert_eq!(callee_name("yield build"), "build");
        assert_eq!(callee_name("await new Widget"), "Widget");
    }

    /// A word that merely starts with one of them is left alone.
    #[test]
    fn a_name_that_looks_like_a_keyword_is_still_a_name() {
        for kept in ["awaiter", "newBuilder", "voided.run"] {
            assert_eq!(callee_name(kept), kept, "{kept}");
        }
    }
}

#[cfg(test)]
mod callee_literal_receiver_tests {
    use super::callee_name;

    /// A method called on a literal is a call to that method.
    #[test]
    fn a_literal_receiver_is_not_part_of_the_name() {
        assert_eq!(callee_name("2_u64.pow"), "pow");
        assert_eq!(callee_name("60u16.min"), "min");
        assert_eq!(callee_name("1.5.floor"), "floor");
        // A regex literal, which the file-path allowance let through as a name.
        assert_eq!(callee_name("/Alchemy/i.test"), "test");
    }

    /// A file whose name starts with a digit still qualifies its own edge.
    ///
    /// A resolved callee is `<file>::<name>`, and cutting it back to the name
    /// discards the resolution — which this rule has done before.
    #[test]
    fn a_resolved_edge_from_a_file_named_with_a_digit_keeps_its_file() {
        for kept in ["2fa.py::check", "pkg/2fa.go::Check", "3d/mesh.rs::build"] {
            assert_eq!(callee_name(kept), kept, "{kept}");
        }
    }
}

#[cfg(test)]
mod callee_type_argument_tests {
    use super::callee_name;

    /// A type argument is not part of a call's name, in every language that
    /// has one.
    ///
    /// The rule was published and implemented for Rust's `::<T>` only. C++,
    /// C#, Java, Kotlin and TypeScript write `Name<T>`, so a single generic
    /// helper appeared once per instantiation: `detail::decode_as` under sixty
    /// names in one C++ SDK, `_client.SendAsync` under fifteen in one C# SDK.
    /// Each of those is a separate node in the graph and a separate row in
    /// `metrics_by_entity`, for one function.
    #[test]
    fn a_type_argument_is_not_part_of_the_name() {
        for (written, expected) in [
            // Rust, which already worked.
            ("v.parse::<u64>", "v.parse"),
            (
                "serde_json::from_str::<crate::models::Report>",
                "serde_json::from_str",
            ),
            // Everyone else, which did not.
            ("Decode<T>", "Decode"),
            (
                "JsonSerializer.Deserialize<T>",
                "JsonSerializer.Deserialize",
            ),
            ("detail::decode_as<nlohmann::json>", "detail::decode_as"),
            ("std::make_unique<Error>", "std::make_unique"),
            // Nested arguments go in one step, not one bracket at a time.
            (
                "_client.SendAsync<Dictionary<string, JsonElement>>",
                "_client.SendAsync",
            ),
            (
                "detail::decode_as<std::map<std::string, nlohmann::json>>",
                "detail::decode_as",
            ),
        ] {
            assert_eq!(callee_name(written), expected, "{written}");
        }
    }

    /// A `>` that closes nothing is left alone, and a comparison is not a call.
    ///
    /// A partially captured expression ends in a stray `>`. Trimming to the
    /// last `<` there would invent a name out of whatever preceded it.
    #[test]
    fn an_unbalanced_or_bare_angle_bracket_is_not_a_type_argument() {
        for unchanged in ["crate::models::Report>", "a > b", "<T>"] {
            assert_eq!(callee_name(unchanged), unchanged, "{unchanged}");
        }
    }

    /// `->` reaches a member through a pointer, exactly as `.` does through a
    /// reference, so the call is named the same either way.
    #[test]
    fn an_arrow_names_the_member_and_not_the_pointer() {
        assert_eq!(callee_name("it->is_null"), "is_null");
        assert_eq!(callee_name("obj->inner->run"), "run");
        assert_eq!(callee_name("ptr->method<T>"), "method");
        // The one place `->` is not member access is a declared return type,
        // and that only ever appears inside a group this already counts — so
        // the expression stays whole and is named for what it is, a closure.
        assert_eq!(callee_name("(|x| -> u8 { x })"), super::ANONYMOUS_CLOSURE);
    }
}

#[cfg(test)]
mod callee_name_tests {
    use super::callee_name;

    /// What is already a name is left exactly as it is.
    #[test]
    fn a_name_survives_untouched() {
        for name in [
            "collect",
            "express.Router",
            "self.inner.get",
            "std::path::PathBuf::from",
            // A RESOLVED callee: the file is part of the name.
            "analyzer.rs::analyze",
            "pkg/a.go::helper",
            "src/parser/mod.rs::callee_name",
            // A macro keeps its bang.
            "format!",
            "serde_json::json!",
        ] {
            assert_eq!(callee_name(name), name, "{name} is already a name");
        }
    }

    /// An expression is cut down to the thing it calls.
    #[test]
    fn an_expression_is_cut_down_to_the_call() {
        for (expression, expected) in [
            // The shape that started this: a method chain, across lines.
            ("v.iter()\n    .map(|x| x + 1)\n    .collect", "collect"),
            // The dots INSIDE the closure are not separators.
            ("items.filter(|i| i.name.len() > 0).count", "count"),
            // A turbofish is not part of the name: `collect::<Vec<_>>` and
            // `collect::<HashSet<_>>` are one function.
            ("v.parse::<u64>", "v.parse"),
            ("xs.iter().collect::<Vec<_>>", "collect"),
            // A char literal can hold the characters this scan counts.
            ("raw.trim_matches('\"').to_string", "to_string"),
            // So can a raw string.
            // The raw string holds a quote, which a naive scan reads as the
            // start of another string.
            ("regex::Regex::new(r#\"a\"b\"#).ok", "ok"),
            // A macro called on the result of something.
            ("serde_json::json!({\"a\": 1})", "json!"),
        ] {
            assert_eq!(callee_name(expression), expected, "reading {expression:?}",);
        }
    }

    /// What cannot be read as a name is handed back whole rather than invented.
    #[test]
    fn an_anonymous_call_is_named_for_what_it_is() {
        // A closure called on the spot has no name of its own. This engine
        // already names an anonymous route callback `<route_handler#N>` — for
        // where it is, not what it is called — and this one used to be handed
        // back as its own SOURCE: a few hundred characters of code in a field
        // the reference calls a name, eleven times in 185 000 edges.
        for iife in [
            "(|| {\n    let x = 1;\n    x\n})",
            "(async || fetch(u))",
            "(() => 1)",
            "(function () { return 1; })",
            // WITHOUT the parentheses, which is how Go writes it — and how
            // JavaScript and Python write it once the extractor has already
            // taken the inside of the group.
            "func() int { return 1 }",
            "function () { return 1; }",
            "() => 2",
            "(lambda: 3)",
            "lambda x: x + 1",
        ] {
            assert_eq!(super::callee_name(iife), super::ANONYMOUS_CLOSURE, "{iife}");
        }

        // And ONLY that. A parenthesised expression that is not a function
        // literal names something this rule has not learned to read, and
        // saying `<closure>` about it would name it wrongly.
        let alternatives = "(analyzer or _analyze_with_muundo)";
        assert_eq!(super::callee_name(alternatives), alternatives);

        // And a name that merely BEGINS with one of the four words is a name.
        for real in ["functionalize", "funcs.build", "fnv::hash", "lambdas.get"] {
            assert_eq!(super::callee_name(real), real, "{real}");
        }
    }
}

/// Check if a file extension is supported for analysis.
pub fn is_supported_extension(ext: &str) -> bool {
    Language::from_extension(ext).is_some()
}

/// Is this a language whose imports a `tsconfig.json` / `jsconfig.json` can
/// re-point?
///
/// ONE definition, because two places have to agree on it and they are far
/// apart: the analyzer records a configuration decision for every directory
/// holding such a file, and `AnalysisReport::check_verifiable`
/// derives from the manifest
/// which directories must therefore HAVE one. A second copy of this list is a
/// copy that drifts, and the failure it produces is a verifier refusing every
/// report of a language somebody added on one side only.
pub fn is_config_governed(language: Language) -> bool {
    // ArkTS is deliberately absent although it is a TypeScript dialect: a
    // HarmonyOS module is described by `build-profile.json5` and
    // `oh-package.json5`, not by a `tsconfig.json`. Including it here would
    // make the verifier refuse every ArkTS report for want of a file those
    // projects do not have.
    matches!(
        language,
        Language::TypeScript | Language::Tsx | Language::JavaScript
    )
}

/// The same question asked of a file's extension, for a caller that has a path
/// and not a parsed file.
pub fn is_config_governed_extension(ext: &str) -> bool {
    Language::from_extension(ext).is_some_and(is_config_governed)
}

/// The process-wide empty tree every tombstone is cloned from.
///
/// `tree_sitter::Tree` is `Send + Sync` and its `Clone` is `ts_tree_copy` (a
/// refcount bump), so ONE parse of the empty string serves every file. Building
/// a fresh `Parser`, loading a grammar into it and re-parsing `""` per file —
/// which is what this used to do, once per non-TS file plus once per TS file in
/// the analyzer — is pure overhead on small-file workloads, where it competes
/// with the real parse it is meant to replace.
static EMPTY_TOMBSTONE: std::sync::OnceLock<tree_sitter::Tree> = std::sync::OnceLock::new();

/// Count of tombstone SOURCE parses actually performed. Exactly one per process;
/// the benchmark asserts it does not scale with file count.
static TOMBSTONE_PARSES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How many empty-tree parses were needed for the tombstones (see
/// `TOMBSTONE_PARSES`). Diagnostics / benchmarks.
pub fn tombstone_parser_constructions() -> u64 {
    TOMBSTONE_PARSES.load(std::sync::atomic::Ordering::Relaxed)
}

/// A minimal empty syntax tree used as a memory *tombstone*. Once a file's
/// per-file facts are pre-materialized ([`prematerialize_facts`]) and the last
/// pass that needs its real AST has run, the tree is replaced with a clone of
/// the shared empty one, freeing the (large) parsed AST while the field stays a
/// valid `Tree`. Any grammar works (C is already a dep).
pub(crate) fn tombstone_tree() -> tree_sitter::Tree {
    EMPTY_TOMBSTONE
        .get_or_init(|| {
            TOMBSTONE_PARSES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let mut parser = tree_sitter::Parser::new();
            parser
                .set_language(&tree_sitter_c::LANGUAGE.into())
                .expect("set C grammar for the empty tombstone tree");
            parser
                .parse("", None)
                .expect("parsing an empty source yields a tree")
        })
        .clone()
}

/// Does any post-parse pass still need this language's real syntax tree?
/// Only TS/TSX, for the cross-file Request-shape state-flow RE-RUN (2b), which
/// re-walks the tree with the workspace-wide request-shaped set and therefore
/// cannot be pre-materialized per file. Every other language's facts (including
/// C++ ownership inputs) are materialized in the worker, so its tree is dropped
/// there.
pub(crate) fn tree_needed_after_parse(language: Language) -> bool {
    language.is_typescript_family()
}

/// Human-friendly language aliases accepted by the `--languages` filter on top
/// of the raw file extensions. These mirror the alias arms in the analyzer's
/// `matches_filter`; raw extensions are validated separately via
/// [`is_supported_extension`].
pub const LANGUAGE_FILTER_ALIASES: &[&str] = &[
    "py",
    "python",
    "js",
    "javascript",
    "ts",
    "typescript",
    "rs",
    "rust",
];

/// Whether a `--languages` filter token is recognized — i.e. it is either a
/// known alias or a supported file extension. A token that is neither can only
/// ever yield an empty file set, so callers can reject it up front instead of
/// silently producing an empty result.
pub fn is_known_language_filter(token: &str) -> bool {
    let t = token.to_ascii_lowercase();
    LANGUAGE_FILTER_ALIASES.contains(&t.as_str())
        || is_supported_extension(&t)
        || Language::from_name(&t).is_some()
}

/// Whether a `--languages` filter `token` selects files with extension `ext`.
///
/// The token is either an alias (`python`/`js`/`ts`/`rust`) or a raw extension;
/// either way it resolves to a language and matches that language's FULL
/// extension set. So `--languages cpp` (or `cc`/`hpp`) selects every C++ file,
/// not just `.cpp`, and `--languages c` selects `.h` too — fixing the silent
/// under-match where a multi-extension language was filtered by one extension.
/// The four alias families keep their existing multi-extension behavior. This is
/// the single matching authority shared by the analyzer's `matches_filter`.
pub fn language_filter_matches_ext(token: &str, ext: &str) -> bool {
    // `.h` IS C AND C++ UNTIL SOMETHING READS IT.
    //
    // It is the most common extension for a C++ header, and the extension
    // table has to give it ONE language, so it gives it C. A `--languages cpp`
    // run then never discovered a single `.h` — a C++ project whose headers are
    // named that way was analysed without its declarations, and the report said
    // nothing about the ones it never walked.
    //
    // So discovery admits it under EITHER filter. What settles the question is
    // the file's own content, which `parse_file_contained_with_identity` reads,
    // and the filter is applied again afterwards to the language that came out
    // — see `language_filter_matches`. Widening discovery alone would put C++
    // headers in a C-only run, which is the same defect facing the other way.
    if ext == AMBIGUOUS_HEADER_EXT {
        let lowered = token.to_ascii_lowercase();
        if Language::from_extension(&lowered)
            .or_else(|| Language::from_name(&lowered))
            .is_some_and(|l| matches!(l, Language::C | Language::Cpp))
        {
            return true;
        }
    }
    match token.to_ascii_lowercase().as_str() {
        "py" | "python" => ext == "py",
        "js" | "javascript" => matches!(ext, "js" | "jsx" | "mjs"),
        "ts" | "typescript" => matches!(ext, "ts" | "tsx"),
        "rs" | "rust" => ext == "rs",
        other => Language::from_extension(other)
            .or_else(|| Language::from_name(other))
            .is_some_and(|l| l.extensions().contains(&ext)),
    }
}

/// The extension C and C++ share, and the reason a filter cannot be settled at
/// discovery time. Named once: three places reason about it and a bare `"h"`
/// in any of them is a fact nobody can find.
pub const AMBIGUOUS_HEADER_EXT: &str = "h";

/// Does `token` name the language a file TURNED OUT to be?
///
/// The counterpart of [`language_filter_matches_ext`], asked after the parse
/// instead of before it. Discovery admits an ambiguous `.h` under both the C
/// and the C++ filter because nothing yet knows which it is; this is what keeps
/// a `--languages c` run from carrying the C++ headers that widening let in.
///
/// The ambiguous extension is deliberately NOT consulted here — it is what
/// makes both answers true, and this function exists to give one.
pub fn language_filter_matches(token: &str, language: Language) -> bool {
    language
        .extensions()
        .iter()
        .any(|ext| *ext != AMBIGUOUS_HEADER_EXT && language_filter_matches_ext(token, ext))
}

/// The set of recognized `--languages` tokens, for error messages. Combines
/// the aliases with every supported extension, deduplicated and sorted.
pub fn known_language_filters() -> Vec<&'static str> {
    let mut all: Vec<&'static str> = LANGUAGE_FILTER_ALIASES.to_vec();
    for lang in Language::all() {
        all.push(lang.name());
        all.extend(lang.extensions());
    }
    all.sort_unstable();
    all.dedup();
    all
}

/// Where each named parameter is read inside a function body.
///
/// One implementation for every language, because it needs nothing
/// language-specific: a parameter is read wherever an `identifier` node carries
/// its name. `p->count`, `p.count` and `p[i]` all put `p` in an identifier node
/// of its own, so a member or index access counts as a read — which is the
/// point. A parameter used only through a field would otherwise look untouched,
/// and that false "never read" is worse than no signal at all.
///
/// Deliberately NOT folded into `use_def_chains`: those key on the whole path
/// (`p.count` is the variable, not `p`), and mixing the two would either invent
/// variables the code does not have or split a path's reads in half. This is a
/// second, additive view.
///
/// Lines are 1-indexed, sorted and deduplicated. A parameter that appears
/// nowhere gets an empty list — declared, never read.
pub(crate) fn parameter_use_lines(
    body: tree_sitter::Node,
    source: &str,
    parameters: &[String],
) -> Vec<crate::models::UseDefChain> {
    use std::collections::{BTreeMap, BTreeSet};

    let wanted: BTreeSet<&str> = parameters
        .iter()
        .filter(|p| !p.is_empty())
        .map(|p| p.as_str())
        .collect();
    if wanted.is_empty() {
        return Vec::new();
    }

    let mut lines: BTreeMap<&str, BTreeSet<u32>> = BTreeMap::new();
    walk_tree(body, &mut |n| {
        if n.kind() != "identifier" && n.kind() != "simple_identifier" {
            return;
        }
        let text = node_text(n, source);
        if let Some(name) = wanted.get(text) {
            lines
                .entry(name)
                .or_default()
                .insert(n.start_position().row as u32 + 1);
        }
    });

    // Every parameter gets an entry, in declaration order, including the ones
    // with no reads: absent and empty must not look the same.
    parameters
        .iter()
        .filter(|p| !p.is_empty())
        .map(|p| crate::models::UseDefChain {
            variable: p.clone(),
            def_line: body.start_position().row as u32 + 1,
            use_lines: lines
                .get(p.as_str())
                .map(|s| s.iter().copied().collect())
                .unwrap_or_default(),
            // A parameter is not defined from an expression — it arrives from
            // the caller. Empty here is the answer, not a gap.
            def_contains: Vec::new(),
        })
        .collect()
}

/// The use-def chains of one scope, from the three maps every language's
/// collector fills while it walks: where each name is first defined, what the
/// definition was built from, and every line it is read on. Ordered by
/// definition line then name, each with its read lines sorted and
/// de-duplicated.
///
/// Six collectors (Ada, C-family, C#, Go, Java, Kotlin) used to carry this
/// body as six copies; the maps are the same shape in all of them, so the
/// ordering rule lives in one place and cannot drift between languages.
pub(crate) fn use_def_chains_from_maps(
    defs: HashMap<String, u32>,
    mut def_sources: HashMap<String, Vec<String>>,
    mut uses: HashMap<String, Vec<u32>>,
) -> Vec<UseDefChain> {
    let mut chains: Vec<UseDefChain> = defs
        .into_iter()
        .map(|(variable, def_line)| {
            let mut use_lines = uses.remove(&variable).unwrap_or_default();
            use_lines.sort_unstable();
            use_lines.dedup();
            let def_contains = def_sources.remove(&variable).unwrap_or_default();
            UseDefChain {
                variable,
                def_line,
                use_lines,
                def_contains,
            }
        })
        .collect();
    chains.sort_by(|a, b| {
        a.def_line
            .cmp(&b.def_line)
            .then(a.variable.cmp(&b.variable))
    });
    chains
}

/// Every identifier a definition's source expression is built from, with
/// the full access path kept beside its base.
///
/// `def_line` and `use_lines` say WHERE a value is written and read. They never
/// say what it was made OF, so a reader asking "which inputs decide this
/// string?" has to go back to the source. This closes that gap, in one place,
/// for every language: the caller supplies its own grammar (its
/// contained-identifier collector, its dotted-path builder, and the node kinds
/// that spell a member access) and gets back one sorted, de-duplicated list.
///
/// Both halves of a member access are recorded. The collectors keep only the
/// object — `obj.x` contributes `obj` — because a taint question asks "does
/// this touch `obj`?"; a provenance question asks the other half, WHICH part of
/// `obj`. Recording one and making every caller reconstruct the other is how
/// the two drift apart.
pub(crate) fn contained_with_paths<C, D>(
    value: tree_sitter::Node,
    source: &str,
    collect: C,
    dotted: D,
    member_kinds: &[&str],
) -> Vec<String>
where
    C: Fn(tree_sitter::Node, &str) -> Vec<String>,
    D: Fn(tree_sitter::Node, &str) -> Option<String>,
{
    let mut out = collect(value, source);
    walk_tree(value, &mut |n| {
        if !member_kinds.contains(&n.kind()) {
            return;
        }
        // Outermost only: `a.b.c` is one path, not three.
        if n.up()
            .map(|p| member_kinds.contains(&p.kind()))
            .unwrap_or(false)
        {
            return;
        }
        if let Some(path) = dotted(n, source) {
            // The receiver too. A collector keeps only `identifier` nodes, so
            // `self` reaches it and `this` does not — a difference in the
            // grammar, not in the code being read. Taking the root off the path
            // makes every language answer the same way.
            if let Some(root) = path.split('.').next() {
                out.push(root.to_string());
            }
            out.push(path);
        }
    });
    out.sort();
    out.dedup();
    out
}

/// Record the names one definition introduces, and attach its source
/// expression to each.
///
/// A destructuring target list (`a, b = f(x)`, `let [a, b] = f(x)`, an Ada
/// or C multi-declarator) shares one right-hand side, and every name in it was
/// built from the whole of it — narrowing per target would need to know which
/// component each name takes, which the grammar does not say.
///
/// `collect` adds the definition's names, each at its line, to the map it is
/// given. They are collected apart and then merged, so a name defined earlier
/// keeps its first line and its first definition's sources, matching
/// `or_insert` — and the names already defined are never copied. Copying them
/// for every definition cost the cube of a function's definitions: twenty
/// thousand chained assignments ran for minutes.
pub(crate) fn define_with_sources(
    defs: &mut HashMap<String, u32>,
    def_sources: &mut HashMap<String, Vec<String>>,
    sources: Vec<String>,
    collect: impl FnOnce(&mut HashMap<String, u32>),
) {
    let mut introduced = HashMap::new();
    collect(&mut introduced);
    for (name, line) in introduced {
        if let std::collections::hash_map::Entry::Vacant(slot) = defs.entry(name) {
            if !sources.is_empty() {
                def_sources.insert(slot.key().clone(), sources.clone());
            }
            slot.insert(line);
        }
    }
}

/// How deep a file's syntax tree may go before the file is left out.
///
/// The deepest file in a few thousand files of real code measured 206 levels:
/// a router whose every `.route(…)` sits one level below the last. Fifty times
/// that leaves room for generated code, and stops a file built to nest a
/// hundred thousand levels before every pass over it pays for that depth.
pub(crate) const MAX_NESTING: usize = 10_000;

thread_local! {
    /// Whether a tree parsed from part of the file being read on this thread
    /// — a Rust macro's arguments — nested past [`MAX_NESTING`].
    static A_PART_NESTS_TOO_DEEP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether a tree parsed from part of a file nests past [`MAX_NESTING`]; the
/// file is then left out as [`SkipReason::NestedTooDeep`], as it is when the
/// file's own tree does. A macro's arguments are one flat list in the file's
/// tree, so `foo!(x()()()…)` only nests once they are read as code.
pub(crate) fn a_part_nests_too_deep(tree: &tree_sitter::Tree) -> bool {
    let deep = nests_deeper_than(tree, MAX_NESTING);
    if deep {
        A_PART_NESTS_TOO_DEEP.set(true);
    }
    deep
}

/// Whether some node of `tree` sits more than `limit` levels below its root.
///
/// A cursor walk, so it costs one visit per node and stops at the first node
/// past the limit.
pub(crate) fn nests_deeper_than(tree: &tree_sitter::Tree, limit: usize) -> bool {
    let mut cursor = tree.walk();
    let mut depth = 0usize;
    loop {
        if cursor.goto_first_child() {
            depth += 1;
            if depth > limit {
                return true;
            }
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return false;
            }
            depth -= 1;
        }
    }
}

/// The text of the expression being called, with the whitespace BETWEEN its
/// parts taken out.
///
/// [`node_text`] hands back the raw source span, so a chain formatted across
/// lines arrives with its newlines and its indentation inside it. Nothing
/// downstream reads a receiver through that: the edge was cut to its bare last
/// word, which every receiver rule refuses on purpose.
///
/// The tree says where the parts are, so no character has to be classified. A
/// node is split into its children only when they cover every byte of it apart
/// from whitespace — `br#"{"version":1}"#.to_vec` has delimiters belonging to no
/// child, and splitting that one lost them. Where they do cover it, the gaps go
/// and ONE space is put back where two WORDS would otherwise run together:
/// `new ArrayList` is two of them, and joining those cost 3 278 of gson's
/// resolved edges when this was done by scanning characters.
pub(crate) fn called_expression_text(node: tree_sitter::Node, source: &str) -> String {
    // A leaf is its own text, and belongs to this call alone; anything larger
    // is charged to the file's budget before it is built.
    if node.child_count() == 0 {
        return CalledText::new(node).render(source).text;
    }
    if !call_text::spend(node.byte_range().len()) {
        return called_name_alone(node, source);
    }
    // Built already, inside the text of a longer call of the same chain.
    if let Some(text) = call_text::recall(source, node, |built| {
        (built.lead != call_text::Lead::Unknown).then(|| built.text().to_string())
    })
    .flatten()
    {
        return text;
    }
    let rendered = CalledText::new(node).render(source);
    let whole: std::rc::Rc<str> = std::rc::Rc::from(rendered.text);
    call_text::remember(source, &whole, rendered.inside);
    whole.to_string()
}

/// One step of [`CalledText`]'s walk.
enum Step<'t> {
    /// Place this node, or read its children.
    Visit(tree_sitter::Node<'t>),
    /// Every piece of the node opened as this frame has been placed.
    Close(usize),
}

/// One node whose children are being read: where its text starts on `out`,
/// and how it begins once its first piece is placed.
struct Frame<'t> {
    node: tree_sitter::Node<'t>,
    start: usize,
    lead: Option<call_text::Lead>,
}

/// The walk that builds a called expression's text — see
/// [`called_expression_text`].
struct CalledText<'t> {
    out: String,
    todo: Vec<Step<'t>>,
    frames: Vec<Frame<'t>>,
    /// The frames no piece has been placed in yet, innermost last.
    undecided: Vec<usize>,
}

/// What [`CalledText::render`] built: the text, and the text of each node
/// read inside it, as a range of that text and how the range begins.
struct RenderedCall<'t> {
    text: String,
    inside: Vec<(
        tree_sitter::Node<'t>,
        std::ops::Range<usize>,
        call_text::Lead,
    )>,
}

impl<'t> CalledText<'t> {
    /// A walk of `node`, nothing placed yet.
    fn new(node: tree_sitter::Node<'t>) -> Self {
        Self {
            out: String::with_capacity(node.byte_range().len()),
            todo: vec![Step::Visit(node)],
            frames: Vec::new(),
            undecided: Vec::new(),
        }
    }

    /// Walk to the end. An explicit stack, so a deeply nested expression
    /// cannot overflow.
    fn render(mut self, source: &str) -> RenderedCall<'t> {
        let mut inside = Vec::new();
        while let Some(step) = self.todo.pop() {
            match step {
                Step::Visit(here) => self.visit(here, source),
                Step::Close(frame) => inside.extend(self.close(frame)),
            }
        }
        RenderedCall {
            text: self.out,
            inside,
        }
    }

    /// Place `here`, or open it as a frame and read its children.
    fn visit(&mut self, here: tree_sitter::Node<'t>, source: &str) {
        let before = self.out.len();
        match place_piece(here, source, &mut self.out) {
            Piece::Placed(lead) => self.decide(before, lead),
            Piece::Dropped => {}
            Piece::Split => {
                let frame = self.frames.len();
                self.frames.push(Frame {
                    node: here,
                    start: before,
                    lead: None,
                });
                self.undecided.push(frame);
                self.todo.push(Step::Close(frame));
                let mut cursor = here.walk();
                let parts: Vec<tree_sitter::Node> = here.children(&mut cursor).collect();
                self.todo.extend(parts.into_iter().rev().map(Step::Visit));
            }
        }
    }

    /// A piece was placed from `before` on: it begins every frame still
    /// waiting for its first. A space it put before itself belongs to what
    /// came earlier, not to those frames. A piece that placed nothing leaves
    /// the next to meet whatever comes before, so how they begin is unknown.
    fn decide(&mut self, before: usize, lead: call_text::Lead) {
        let placed = &self.out[before..];
        let (start, lead) = match placed.strip_prefix(' ') {
            _ if placed.is_empty() => (before, call_text::Lead::Unknown),
            Some(_) if matches!(lead, call_text::Lead::Checked(_)) => (before + 1, lead),
            _ => (before, lead),
        };
        for frame in self.undecided.drain(..) {
            self.frames[frame].start = start;
            self.frames[frame].lead = Some(lead);
        }
    }

    /// The node of `frame` is placed whole: its range, when how it begins is
    /// known.
    fn close(
        &mut self,
        frame: usize,
    ) -> Option<(
        tree_sitter::Node<'t>,
        std::ops::Range<usize>,
        call_text::Lead,
    )> {
        if self.undecided.last() == Some(&frame) {
            self.undecided.pop();
        }
        let Frame { node, start, lead } = self.frames[frame];
        match lead {
            Some(lead) if lead != call_text::Lead::Unknown => {
                Some((node, start..self.out.len(), lead))
            }
            _ => None,
        }
    }
}

/// One piece of [`CalledText`]'s walk.
enum Piece {
    /// Text was placed, beginning as this says.
    Placed(call_text::Lead),
    /// Nothing is placed for it: a comment.
    Dropped,
    /// Its children are read instead.
    Split,
}

/// Place `here` on `out` whole when it is one piece, or say to read its
/// children.
fn place_piece(here: tree_sitter::Node, source: &str, out: &mut String) -> Piece {
    // Literal contents are data, including their whitespace and delimiters.
    // Keep interpolated literals whole as well: their text is not an identity.
    if here.kind().contains("string")
        || matches!(here.kind(), "char_literal" | "character_literal" | "regex")
    {
        out.push_str(node_text(here, source));
        return Piece::Placed(call_text::Lead::Literal);
    }
    if here.kind().contains("comment") {
        return Piece::Dropped;
    }
    // Built already for an earlier call of the same chain.
    if here.child_count() > 0 {
        if let Some(lead) =
            call_text::recall(source, here, |built| place_built(built, out)).flatten()
        {
            return Piece::Placed(lead);
        }
    }
    if !children_cover_it(here, source) {
        let text = node_text(here, source);
        let first = text.chars().next();
        if two_words_meet(out.chars().next_back(), first) {
            out.push(' ');
        }
        push_without_its_line_breaks(out, text);
        return Piece::Placed(call_text::Lead::Checked(first));
    }
    Piece::Split
}

/// Place a text built earlier on `out`, as the walk would have placed it:
/// `None` when how it begins is not known, and the node is read again.
fn place_built(built: &call_text::Rendered, out: &mut String) -> Option<call_text::Lead> {
    match built.lead {
        call_text::Lead::Unknown => return None,
        call_text::Lead::Checked(first) if two_words_meet(out.chars().next_back(), first) => {
            out.push(' ');
        }
        _ => {}
    }
    out.push_str(built.text());
    Some(built.lead)
}

/// What a call keeps once its file's call-text budget is spent: its own name
/// behind [`call_text::CUT`] — `<cut>.route` — when the expression ends in one,
/// and `<cut>` alone when it does not (`f()()`).
fn called_name_alone(node: tree_sitter::Node, source: &str) -> String {
    match last_named_child(node) {
        Some(last) if last.kind().ends_with("identifier") => {
            format!("{}.{}", call_text::CUT, node_text(last, source))
        }
        _ => call_text::CUT.to_string(),
    }
}

/// Append a piece the tree could not split, with its own whitespace runs
/// collapsed.
///
/// This is the residue: a macro's token tree, a raw string's delimiters, a
/// comment between two links. The grammar keeps that text in one node, so the
/// only way to take a line break out of it is to look at the characters — and
/// only here, on that residue, rather than over every callee in the tree.
///
/// A run of whitespace between two WORDS becomes one space and every other run
/// disappears. Literal nodes bypass this helper: their whitespace is data.
pub(crate) fn push_without_its_line_breaks(out: &mut String, text: &str) {
    let mut gap = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            gap = true;
            continue;
        }
        if gap && two_words_meet(out.chars().next_back(), Some(ch)) {
            out.push(' ');
        }
        gap = false;
        out.push(ch);
    }
}

/// Does every byte of this node belong to one of its children, apart from
/// whitespace?
///
/// Where it does not, the node is taken whole: a raw string's delimiters, a
/// comment written between two links, anything the grammar keeps in the parent's
/// span and in no child of it.
fn children_cover_it(node: tree_sitter::Node, source: &str) -> bool {
    if node.child_count() == 0 {
        return false;
    }
    let mut at = node.start_byte();
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.start_byte() < at || !source[at..child.start_byte()].trim().is_empty() {
            return false;
        }
        at = child.end_byte();
    }
    at <= node.end_byte() && source[at..node.end_byte()].trim().is_empty()
}

/// Would joining these two pieces run two words together?
fn two_words_meet(before: Option<char>, after: Option<char>) -> bool {
    let word = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
    word(before) && word(after)
}

/// Helper: walk a tree-sitter node tree, calling `visitor` on each node.
///
/// Iterative pre-order traversal with an explicit heap stack. A recursive walk
/// overflows the (fixed) call stack on pathologically deep input — e.g. a source
/// file that is thousands of nested parens/blocks — which is a denial-of-service
/// vector on the OSS/server analysis path. The explicit stack is bounded only by
/// available memory (and the per-file byte cap enforced in the analyzer), so deep
/// input yields a slow analysis rather than a crash. Children are pushed in
/// reverse so they pop left-to-right, preserving the original visit order.
pub(crate) fn walk_tree(node: tree_sitter::Node, visitor: &mut dyn FnMut(tree_sitter::Node)) {
    // Cursor-based pre-order DFS. Same visit order (root, then each child's
    // subtree left-to-right) as a stack walk, but with ZERO per-node allocation
    // — the old version collected a `Vec` of children at every single node.
    // One reused cursor for the whole subtree; no recursion and no growing
    // stack, so arbitrarily deep trees cannot overflow.
    let root_id = node.id();
    let mut cursor = node.walk();
    // Cooperative cancellation: poll the current-thread token (installed by
    // `parse_file_contained` via `CancelScope`) every 1024 nodes. The check is a
    // thread-local read plus one atomic load, amortised to ~nothing across a 1024
    // node stride, so a pathologically large tree stops mid-walk instead of
    // running to completion on a detached blocking thread. `walk_tree` returns
    // `()`; the partial result is safe because the caller discards the whole file
    // once cancellation is surfaced (see `parse_file_contained`).
    let mut ticks: u32 = 0;
    loop {
        if walk_cancelled(&mut ticks) {
            return;
        }
        visitor(cursor.node());
        if cursor.goto_first_child() {
            continue;
        }
        // Leaf reached: ascend to the next sibling without leaving `node`'s
        // subtree (stop if we climb all the way back to the root).
        if !advance_to_next_sibling(&mut cursor, root_id) {
            return;
        }
    }
}

/// Like [`walk_tree`] but LIFETIME-GENERIC: the nodes handed to the visitor
/// keep the TREE's lifetime, so the visitor may collect them (the `dyn FnMut`
/// version erases the lifetime and nodes cannot escape the closure). Same
/// pre-order visit order and cancellation polling.
pub(crate) fn walk_tree_collect<'t, F: FnMut(tree_sitter::Node<'t>)>(
    node: tree_sitter::Node<'t>,
    visitor: &mut F,
) {
    let root_id = node.id();
    let mut cursor = node.walk();
    let mut ticks: u32 = 0;
    loop {
        if walk_cancelled(&mut ticks) {
            return;
        }
        visitor(cursor.node());
        if cursor.goto_first_child() {
            continue;
        }
        if !advance_to_next_sibling(&mut cursor, root_id) {
            return;
        }
    }
}

/// Scope/function attribution maintained BY THE TRAVERSAL instead of being
/// recomputed per node.
///
/// `find_enclosing_function_qualified` / `find_enclosing_scope` walk EVERY
/// ancestor of EVERY matched call/entity node and rebuild the scope-name
/// chain each time — O(nodes × depth) with a string join per query, i.e.
/// per-node cost that GROWS with nesting depth. The tracker replaces that
/// with state carried by the walk itself:
///
/// - a running `prefix` of enclosing scope names (appended on scope entry,
///   truncated on exit) — so a scope chain is never re-derived;
/// - one PREBUILT qualified name per NAMED FUNCTION node, built from the
///   O(1)-available prefix at push time — so attributing a call is a stack
///   scan of the (few) open entries plus one clone, independent of depth.
///
/// Name extraction on push matches the helpers exactly: the `name_field`
/// child first, else [`expression_callable_name`] (JS/TS binding shapes).
/// Queries EXCLUDE the queried node itself (the helpers start at
/// `node.up()`), which matters when the query target is itself a scope
/// node already on the stack.
pub(crate) struct ScopeTracker<'s> {
    source: &'s str,
    file_path: &'s str,
    function_kinds: &'s [&'s str],
    name_field: &'s str,
    scope_kinds: &'s [&'s str],
    /// Open ancestor entries, outermost first.
    stack: Vec<TrackedScope>,
    /// `::`-joined names of the open entries that are in `scope_kinds` and
    /// named — the CURRENT enclosing-scope chain, maintained incrementally.
    prefix: String,
    /// The node kind a function with no name is written as, when each one is
    /// a caller of its own named `<lambdaN>`: Python's `lambda`. See
    /// [`Self::naming_lambdas`].
    lambda_kind: Option<&'s str>,
    /// How many of them the walk has entered: the next one's `N` minus one.
    lambdas_seen: u32,
    /// The node kinds a function with no name is written as, each with the
    /// label of its name, when each one is a caller of its own named
    /// `parent::<label#N>`: see [`Self::naming_closures`].
    closure_kinds: &'s [(&'s str, &'static str)],
    /// The names given to them, by the one generator every closure shares.
    closure_names: crate::synthetic::ClosureNames,
    /// How a function node is named where the shared rule cannot name it:
    /// see [`Self::naming_functions_with`].
    function_namer: Option<FunctionNamer>,
}

/// `(node, source, file)` → the qualified name of the function written at
/// `node`, for a language that names its functions its own way.
pub(crate) type FunctionNamer = fn(tree_sitter::Node, &str, &str) -> Option<String>;

/// One open entry of a [`ScopeTracker`]: a tracked node the walk is still inside.
struct TrackedScope {
    node_id: usize,
    end_byte: usize,
    /// `prefix` length before this entry appended its own name (restored on pop).
    prefix_len_before: usize,
    /// Qualified name (`file::Scope::name`) when this entry is a NAMED
    /// function — prebuilt once, cloned per attributed call.
    function_qualified: Option<String>,
    /// Where the code the function owns starts: its node's start, but a
    /// lambda's body's — its defaults are evaluated by the code around it.
    owns_from: usize,
    /// Whether it is a closure opened by [`ScopeTracker::naming_closures`].
    closure: bool,
}

impl<'s> ScopeTracker<'s> {
    /// A tracker positioned before any node, for one file and one language's
    /// function and scope node kinds.
    pub(crate) fn new(
        source: &'s str,
        file_path: &'s str,
        function_kinds: &'s [&'s str],
        name_field: &'s str,
        scope_kinds: &'s [&'s str],
    ) -> Self {
        Self {
            source,
            file_path,
            function_kinds,
            name_field,
            scope_kinds,
            stack: Vec::new(),
            prefix: String::new(),
            lambda_kind: None,
            lambdas_seen: 0,
            closure_kinds: &[],
            closure_names: Default::default(),
            function_namer: None,
        }
    }

    /// The same tracker, naming each function node with `namer` instead of
    /// the shared rule.
    ///
    /// C++ NAMES A FUNCTION FROM ITS DECLARATOR: leveldb's out-of-line `Status
    /// DBImpl::Get(…) { … }` is `leveldb::DBImpl::Get`, the qualifier written
    /// in the declarator joined to the namespaces around it, which no `name`
    /// field holds. The entity and the caller of its calls are named so, and
    /// a lambda in it is named under it.
    pub(crate) fn naming_functions_with(mut self, namer: FunctionNamer) -> Self {
        self.function_namer = Some(namer);
        self
    }

    /// The same tracker, opening a function at each NAMED node of a kind in
    /// `kinds`, named `parent::<label#N>` by
    /// [`crate::synthetic::ClosureNames`]: its parent is the function around
    /// it, else the type whose property or `init {}` holds it, else the file.
    ///
    /// A CALL IN A CLOSURE IS THE CLOSURE'S. In KotlinPoet's
    /// `CodeBlock.Builder`, `args.forEach { arg -> addArgument(format, c,
    /// arg) }` was the method's call, and nothing the lambda calls was
    /// reached through it. A closure does not
    /// extend the scope chain: what is declared inside it keeps the name the
    /// source gives it, so no edge's callee moves.
    pub(crate) fn naming_closures(mut self, kinds: &'s [(&'s str, &'static str)]) -> Self {
        self.closure_kinds = kinds;
        self
    }

    /// The qualified name of the closure `node` opened, when it opened one.
    pub(crate) fn closure_opened_here(&self, node: tree_sitter::Node) -> Option<&str> {
        self.stack
            .last()
            .filter(|top| top.closure && top.node_id == node.id())
            .and_then(|top| top.function_qualified.as_deref())
    }

    /// Open the anonymous function written at `node`, where it is one: a
    /// Python lambda, or a closure of [`Self::naming_closures`].
    fn opened_an_anonymous_function(&mut self, node: tree_sitter::Node) -> bool {
        // The NAMED node: the keyword `lambda` is a node of that kind too.
        if !node.is_named() {
            return false;
        }
        let kind = node.kind();
        if self.lambda_kind == Some(kind) {
            self.open_a_lambda(node);
            return true;
        }
        match self.closure_kinds.iter().find(|(k, _)| *k == kind) {
            Some(&(_, label)) => {
                self.open_a_closure(node, label);
                true
            }
            None => false,
        }
    }

    /// Open the next closure at `node`, ranked among those of its parent.
    fn open_a_closure(&mut self, node: tree_sitter::Node, label: &'static str) {
        let parent = self.closure_parent(node, label);
        let name = self
            .closure_names
            .next_labelled(label, self.file_path, parent.as_deref());
        // A C++ init-capture, `[p = Lookup()]() { … }`, is evaluated where
        // the lambda is written, by the function around it: the closure owns
        // its body. A language with no body field owns the whole node.
        let owns_from = node
            .child_by_field_name("body")
            .map_or(node.start_byte(), |body| body.start_byte());
        self.stack.push(TrackedScope {
            node_id: node.id(),
            end_byte: node.end_byte(),
            prefix_len_before: self.prefix.len(),
            function_qualified: Some(name),
            owns_from,
            closure: true,
        });
    }

    /// The parent a closure written at `node` is named under: the function
    /// around it, else the type whose property or `init {}` holds it, else
    /// none — the file.
    fn closure_parent(&self, node: tree_sitter::Node, label: &str) -> Option<String> {
        // AS A CALL IS ATTRIBUTED: `[q = [] { … }()]() { … }` evaluates the
        // inner lambda in the function around, before the outer one's body
        // begins, so it is that function's closure.
        self.stack
            .iter()
            .rev()
            .filter(|e| node.start_byte() >= e.owns_from)
            .find_map(|e| e.function_qualified.clone())
            .or_else(|| {
                // `init { … }` or `val handler = { … }` in a class: `this` is
                // the instance, and the class is the parent.
                (!self.prefix.is_empty()).then(|| {
                    let class = qualified_name(self.file_path, None, &self.prefix);
                    match companion_around(node, self.source).filter(|_| label == "init") {
                        Some(companion) => format!("{class}::{companion}"),
                        None => class,
                    }
                })
            })
    }

    /// The closure a call CALLS WHERE IT WRITES IT, by the name it is about
    /// to take, `called` being the call's function, parentheses and all.
    ///
    /// cobra's `runShellCheck` runs `go func() { … stdin.Write(…) … }()`,
    /// and the call's callee was `<closure>`, answered `outside`: a closure
    /// of the tree, read as code that had left it. Nothing between the call and the closure opens a function,
    /// so the next name of its parent is its own.
    pub(crate) fn closure_called_on_the_spot(&self, called: tree_sitter::Node) -> Option<String> {
        let mut at = called;
        while at.kind() == "parenthesized_expression" {
            at = at.named_child(0)?;
        }
        let &(_, label) = self.closure_kinds.iter().find(|(k, _)| *k == at.kind())?;
        let parent = self.closure_parent(at, label);
        Some(
            self.closure_names
                .peek_labelled(label, self.file_path, parent.as_deref()),
        )
    }

    /// The same tracker, opening a function at each NAMED node of `kind`, the
    /// `N`-th of the file in pre-order named `<lambdaN>` under the scope
    /// chain around it — the spelling PyCG's call graphs use.
    ///
    /// A CALL IN A LAMBDA IS THE LAMBDA'S. In click's
    /// `Option::prompt_for_value`, `value_proc=lambda x:
    /// self.process_value(ctx, x)` was the method's call, and the lambda, an
    /// entity, called nothing.
    /// Counting in the walk names every lambda in one pass, where ranking
    /// each one among the file's lambdas walked the whole file again.
    pub(crate) fn naming_lambdas(mut self, kind: &'s str) -> Self {
        self.lambda_kind = Some(kind);
        self
    }

    /// The qualified name of the function `node` opened, when it opened one:
    /// the name a lambda's entity takes, the one its calls carry.
    pub(crate) fn opened_here(&self, node: tree_sitter::Node) -> Option<&str> {
        self.stack
            .last()
            .filter(|top| top.node_id == node.id())
            .and_then(|top| top.function_qualified.as_deref())
    }

    /// Open the next lambda at `node`: a function of the scope chain around
    /// it, which it does not extend — a lambda written in a lambda is ranked
    /// in the file, not named under the other.
    fn open_a_lambda(&mut self, node: tree_sitter::Node) {
        self.lambdas_seen += 1;
        let scope = (!self.prefix.is_empty()).then_some(self.prefix.as_str());
        let name = format!("<lambda{}>", self.lambdas_seen);
        let function_qualified = Some(qualified_name(self.file_path, scope, &name));
        // `lambda o=Other(): o.get()`: Python builds `Other()` once, where the
        // lambda is written, and that call is the enclosing function's.
        let owns_from = node
            .child_by_field_name("body")
            .map_or(node.start_byte(), |body| body.start_byte());
        self.stack.push(TrackedScope {
            node_id: node.id(),
            end_byte: node.end_byte(),
            prefix_len_before: self.prefix.len(),
            function_qualified,
            owns_from,
            closure: false,
        });
    }

    /// Advance the tracker to `node` (pre-order): close every entry that ended
    /// before it, then open an entry if `node` itself is a tracked kind.
    fn enter(&mut self, node: tree_sitter::Node) {
        self.close_scopes_ending_before(node.start_byte());
        if self.opened_an_anonymous_function(node) {
            return;
        }
        let kind = node.kind();
        let is_function = self.function_kinds.contains(&kind);
        let in_scope_chain = self.scope_kinds.contains(&kind);
        if !is_function && !in_scope_chain {
            return;
        }
        // THE SHARED RULE, not a third spelling of it. This tracker names the
        // caller of every call in five languages, and the entity extractors
        // name the same functions through `find_enclosing_scope`; when the two
        // disagreed, every edge inside a Go method named a caller that was not
        // an entity.
        let name: Option<Cow<'_, str>> = scope_contribution(node, self.source, self.name_field);
        let function_qualified = if is_function {
            self.name_of_the_function(node, name.as_deref())
        } else {
            None
        };
        let prefix_len_before = self.prefix.len();
        if in_scope_chain {
            if let Some(n) = &name {
                self.append_to_prefix(n);
            }
        }
        self.stack.push(TrackedScope {
            node_id: node.id(),
            end_byte: node.end_byte(),
            prefix_len_before,
            function_qualified,
            owns_from: node.start_byte(),
            closure: false,
        });
    }

    /// Pop every open entry that ended at or before byte `start`, restoring the
    /// prefix each one extended.
    fn close_scopes_ending_before(&mut self, start: usize) {
        while let Some(top) = self.stack.last() {
            if top.end_byte <= start {
                let len = top.prefix_len_before;
                self.prefix.truncate(len);
                self.stack.pop();
            } else {
                break;
            }
        }
    }

    /// The qualified name of the function entered at `node`, named `name`
    /// by the shared rule: the language's own namer's where it has one.
    fn name_of_the_function(&self, node: tree_sitter::Node, name: Option<&str>) -> Option<String> {
        match self.function_namer {
            Some(namer) => namer(node, self.source, self.file_path),
            None => name.map(|n| self.function_qualified_name(node, n)),
        }
    }

    /// The qualified name of a named function entered at `node`: the current
    /// prefix, then the Go receiver type when there is one, then `name`.
    fn function_qualified_name(&self, node: tree_sitter::Node, name: &str) -> String {
        // A receiver is where Go declares what a method belongs to.
        let receiver = receiver_scope_name(node, self.source);
        let scope = match (self.prefix.is_empty(), receiver) {
            (true, None) => None,
            (true, Some(r)) => Some(r.to_string()),
            (false, None) => Some(self.prefix.clone()),
            (false, Some(r)) => Some(format!("{}::{r}", self.prefix)),
        };
        qualified_name(self.file_path, scope.as_deref(), name)
    }

    /// Extend the enclosing-scope chain with one more `::`-joined name.
    fn append_to_prefix(&mut self, name: &str) {
        if !self.prefix.is_empty() {
            self.prefix.push_str("::");
        }
        self.prefix.push_str(name);
    }

    /// Qualified name of the nearest enclosing NAMED function of `node`
    /// (excluding `node` itself) — drop-in for
    /// [`find_enclosing_function_qualified`] at O(open entries), not O(depth
    /// × chain rebuild).
    pub(crate) fn enclosing_function_qualified(&self, node: tree_sitter::Node) -> Option<String> {
        let id = node.id();
        self.stack
            .iter()
            .rev()
            .filter(|e| e.node_id != id && node.start_byte() >= e.owns_from)
            .find_map(|e| e.function_qualified.clone())
    }

    /// `::`-joined enclosing scope chain of `node` (excluding `node` itself) —
    /// drop-in for [`find_enclosing_scope`], O(1) + one allocation.
    pub(crate) fn enclosing_scope(&self, node: tree_sitter::Node) -> Option<String> {
        let effective = match self.stack.last() {
            Some(top) if top.node_id == node.id() => &self.prefix[..top.prefix_len_before],
            _ => self.prefix.as_str(),
        };
        if effective.is_empty() {
            None
        } else {
            Some(effective.to_string())
        }
    }
}

/// The name of the Kotlin `companion object` a node is written in, nearest
/// type first: `Companion` where it names none. A companion's `init {}` runs
/// once for the class, not with each instance, and is ranked under it —
/// `C::Companion::<init#1>` — apart from the instance's `C::<init#1>`.
fn companion_around(node: tree_sitter::Node, source: &str) -> Option<String> {
    const TYPES: &[&str] = &[
        "class_declaration",
        "object_declaration",
        "object_literal",
        "companion_object",
    ];
    let around =
        std::iter::successors(node.up(), |n| n.up()).find(|n| TYPES.contains(&n.kind()))?;
    if around.kind() != "companion_object" {
        return None;
    }
    let mut cursor = around.walk();
    let named = around
        .named_children(&mut cursor)
        .find(|c| {
            matches!(
                c.kind(),
                "identifier" | "simple_identifier" | "type_identifier"
            )
        })
        .map(|c| node_text(c, source).to_string());
    Some(named.unwrap_or_else(|| "Companion".to_string()))
}

/// The entity of the closure a [`ScopeTracker::naming_closures`] tracker
/// opened at `node`, if it opened one: anonymous, a method where it is
/// written inside one of `type_kinds`, as Python's lambda and Java's anonymous `run`
/// are — a function otherwise, with the `parameters` it declares. Its calls are its own, and its body is
/// its definer's in the body features, as it always was.
pub(crate) fn closure_entity(
    node: tree_sitter::Node,
    (source, file_path): (&str, &str),
    scopes: &ScopeTracker<'_>,
    type_kinds: &[&str],
    parameters: impl FnOnce() -> Vec<String>,
) -> Option<Entity> {
    let qualified = scopes.closure_opened_here(node)?;
    Some(anonymous_entity(
        node,
        (source, file_path),
        qualified,
        type_kinds,
        parameters(),
    ))
}

/// The entity of the closure written at `node`, named `qualified`: see
/// [`closure_entity`], which JavaScript's closures share without a tracker
/// (`javascript::anonymous_callables`).
pub(crate) fn anonymous_entity(
    node: tree_sitter::Node,
    (source, file_path): (&str, &str),
    qualified: &str,
    type_kinds: &[&str],
    parameters: Vec<String>,
) -> Entity {
    let in_a_type =
        std::iter::successors(node.up(), |n| n.up()).any(|n| type_kinds.contains(&n.kind()));
    Entity {
        qualified_name: qualified.to_string(),
        name: qualified
            .rsplit("::")
            .next()
            .unwrap_or(qualified)
            .to_string(),
        entity_type: if in_a_type {
            crate::models::EntityKind::Method
        } else {
            crate::models::EntityKind::Function
        },
        file_path: file_path.to_string(),
        line_number: node.start_position().row as u32 + 1,
        end_line: Some(node_end_line(node)),
        source_snippet: node_snippet(node, source),
        content_digest: node_digest(node, source),
        visibility: crate::models::Visibility::Private,
        documented: None,
        non_production: None,
        metadata: Default::default(),
        body_features: None,
        entry_point: None,
        parameters,
        returns_args: Vec::new(),
    }
}

/// [`walk_tree`] with a [`ScopeTracker`] advanced at every node — same
/// pre-order visit order, same cancellation polling; the visitor receives the
/// tracker positioned AT the visited node.
pub(crate) fn walk_tree_scoped(
    node: tree_sitter::Node,
    tracker: &mut ScopeTracker<'_>,
    visitor: &mut dyn FnMut(tree_sitter::Node, &ScopeTracker<'_>),
) {
    let root_id = node.id();
    let mut cursor = node.walk();
    let mut ticks: u32 = 0;
    loop {
        if walk_cancelled(&mut ticks) {
            return;
        }
        let n = cursor.node();
        tracker.enter(n);
        visitor(n, tracker);
        if cursor.goto_first_child() {
            continue;
        }
        if !advance_to_next_sibling(&mut cursor, root_id) {
            return;
        }
    }
}

/// Like [`walk_tree`], but does NOT descend into any subtree for which
/// `should_prune` returns true (the pruned node is neither visited nor
/// descended). The ROOT is always processed, never pruned.
///
/// Used by body-feature / returns-arg extraction to walk a function body WITHOUT
/// re-entering nested NAMED callables (nested `def`/`fn`/method/class): their
/// loops, calls, recursion, use-def chains and swallowed exceptions belong to
/// those callables, not the enclosing one. Skipping them also removes the
/// quadratic re-scan (each nested body was walked once per ancestor). Anonymous
/// callables (lambdas / closures) are intentionally NOT pruned where the contract
/// attributes them to the parent.
pub(crate) fn walk_tree_pruned(
    node: tree_sitter::Node,
    should_prune: &dyn Fn(tree_sitter::Node) -> bool,
    visitor: &mut dyn FnMut(tree_sitter::Node),
) {
    let root_id = node.id();
    let mut cursor = node.walk();
    // Poll cancellation every 1024 nodes — see `walk_tree` for the rationale.
    let mut ticks: u32 = 0;
    loop {
        if walk_cancelled(&mut ticks) {
            return;
        }
        let cur = cursor.node();
        // Never prune the root; otherwise skip a pruned subtree entirely.
        if cur.id() == root_id || !should_prune(cur) {
            visitor(cur);
            if cursor.goto_first_child() {
                continue;
            }
        }
        if !advance_to_next_sibling(&mut cursor, root_id) {
            return;
        }
    }
}

/// Count one visited node and, every 1024 nodes, report whether the current
/// thread's request was cancelled. The poll every walker shares: a
/// thread-local read plus one atomic load, amortised across the stride.
#[inline]
fn walk_cancelled(ticks: &mut u32) -> bool {
    *ticks = ticks.wrapping_add(1);
    *ticks & 1023 == 0 && crate::cancel::current_is_cancelled()
}

/// From a node whose subtree is done, climb to the next sibling without leaving
/// the root's subtree. `false` when the walk is over (back at the root).
#[inline]
fn advance_to_next_sibling(cursor: &mut tree_sitter::TreeCursor<'_>, root_id: usize) -> bool {
    loop {
        if cursor.node().id() == root_id {
            return false;
        }
        if cursor.goto_next_sibling() {
            return true;
        }
        if !cursor.goto_parent() {
            return false;
        }
    }
}

/// [`advance_to_next_sibling`] for a walker that keeps a parent stack: every
/// level climbed pops one parent, so `parents.last()` stays the parent of the
/// cursor's node.
#[inline]
fn advance_to_next_sibling_with_parents<'t>(
    cursor: &mut tree_sitter::TreeCursor<'t>,
    root_id: usize,
    parents: &mut Vec<tree_sitter::Node<'t>>,
) -> bool {
    loop {
        if cursor.node().id() == root_id {
            return false;
        }
        if cursor.goto_next_sibling() {
            return true; // sibling shares the same parent
        }
        if !cursor.goto_parent() {
            return false;
        }
        parents.pop(); // ascended one level
    }
}

/// [`walk_tree_pruned`] + [`walk_tree_with_parent`] combined: skips pruned
/// subtrees AND hands the visitor each node's parent in O(1). Needed by walks
/// that both must not re-enter nested callables AND look at a node's parent per
/// node (calling `Node::parent()` there would be O(N²)).
pub(crate) fn walk_tree_pruned_with_parent(
    node: tree_sitter::Node,
    should_prune: &dyn Fn(tree_sitter::Node) -> bool,
    visitor: &mut dyn FnMut(tree_sitter::Node, Option<tree_sitter::Node>),
) {
    let root_id = node.id();
    let mut cursor = node.walk();
    let mut parents: Vec<tree_sitter::Node> = Vec::new();
    // Poll cancellation every 1024 nodes — see `walk_tree` for the rationale.
    let mut ticks: u32 = 0;
    loop {
        if walk_cancelled(&mut ticks) {
            return;
        }
        let cur = cursor.node();
        if cur.id() == root_id || !should_prune(cur) {
            visitor(cur, parents.last().copied());
            if cursor.goto_first_child() {
                parents.push(cur);
                continue;
            }
        }
        if !advance_to_next_sibling_with_parents(&mut cursor, root_id, &mut parents) {
            return;
        }
    }
}

/// Like [`walk_tree`], but the visitor also receives each node's PARENT (`None`
/// for the root), tracked in O(1) via a reused parent stack.
///
/// This exists because tree-sitter's `Node::parent()` is **O(depth)** — it
/// re-walks from the tree root to locate the parent — so calling it once per node
/// inside a full-tree walk is O(N²) and blows up on deeply-nested (but
/// size-compliant) source. A handler that needs the parent takes it from here
/// instead of calling `node.up()`.
pub(crate) fn walk_tree_with_parent(
    node: tree_sitter::Node,
    visitor: &mut dyn FnMut(tree_sitter::Node, Option<tree_sitter::Node>),
) {
    let root_id = node.id();
    let mut cursor = node.walk();
    // `parents.last()` is always the parent of the cursor's current node.
    let mut parents: Vec<tree_sitter::Node> = Vec::new();
    // Poll cancellation every 1024 nodes — see `walk_tree` for the rationale.
    let mut ticks: u32 = 0;
    loop {
        if walk_cancelled(&mut ticks) {
            return;
        }
        let cur = cursor.node();
        visitor(cur, parents.last().copied());
        if cursor.goto_first_child() {
            parents.push(cur); // `cur` is the parent of the child we descended to
            continue;
        }
        if !advance_to_next_sibling_with_parents(&mut cursor, root_id, &mut parents) {
            return;
        }
    }
}

/// Helper: extract text from a node.
///
/// Safety note on unicode: tree-sitter operates on byte offsets, and its grammar
/// definitions guarantee that node byte boundaries always align with UTF-8
/// character boundaries (tree-sitter rejects non-UTF-8 input). Therefore slicing
/// `source` at `node.byte_range()` will never split a multi-byte character.
pub(crate) fn node_text<'a>(node: tree_sitter::Node, source: &'a str) -> &'a str {
    &source[node.byte_range()]
}

/// Start-line (1-indexed) of a tree-sitter node's source range.
pub(crate) fn node_start_line(node: tree_sitter::Node) -> u32 {
    node.start_position().row as u32 + 1
}

/// End-line (1-indexed) of a tree-sitter node's source range.
pub(crate) fn node_end_line(node: tree_sitter::Node) -> u32 {
    node.end_position().row as u32 + 1
}

/// BLAKE3 of a node's exact source bytes, in hex.
///
/// WHY A DIGEST AND NOT THE TEXT. [`node_snippet`] stops at 500 characters, so
/// past that a declaration's body leaves no trace in the report: measured on
/// three external repositories, an edit deep inside a long function was
/// reported as "the file changed" and no declaration at all — 42 % of
/// muundo's own `core/` declarations are long enough for that. The whole text
/// would be the report twice over; its digest is 64 bytes and answers the one
/// question a change report has to answer.
///
/// It digests the SAME byte range the snippet slices, so it covers exactly the
/// declaration and nothing around it. Identical bytes give an identical
/// digest, so a declaration that only moved keeps it — which is what lets a
/// move stay a move.
pub(crate) fn node_digest(node: tree_sitter::Node, source: &str) -> Option<String> {
    let range = node.byte_range();
    if range.is_empty() || range.end > source.len() {
        return None;
    }
    digest_of(&source[range])
}

/// BLAKE3 of a declaration's text, in hex — see [`node_digest`]; `None` for
/// no text.
pub(crate) fn digest_of(slice: &str) -> Option<String> {
    (!slice.is_empty()).then(|| blake3::hash(slice.as_bytes()).to_hex().to_string())
}

/// Byte-range source snippet for a node, capped at 500 chars with `...` suffix
/// when truncated. Returns `None` if the range is empty or out of bounds.
pub(crate) fn node_snippet(node: tree_sitter::Node, source: &str) -> Option<String> {
    let range = node.byte_range();
    if range.is_empty() || range.end > source.len() {
        return None;
    }
    snippet_of(&source[range])
}

/// A declaration's text as a snippet — see [`node_snippet`]; `None` for no
/// text.
pub(crate) fn snippet_of(slice: &str) -> Option<String> {
    if slice.is_empty() {
        return None;
    }
    if slice.len() <= 500 {
        Some(slice.to_string())
    } else {
        // Truncate on a char boundary.
        let mut end = 497;
        // `end > 0` and `end >= 0` behave identically here: `end` is a usize
        // and byte 0 is always a char boundary, so the loop exits on the second
        // condition either way. cargo-mutants reports that swap as a permanent
        // survivor; it is equivalent, not a gap.
        while end > 0 && !slice.is_char_boundary(end) {
            end -= 1;
        }
        let mut out = String::with_capacity(end + 3);
        out.push_str(&slice[..end]);
        out.push_str("...");
        Some(out)
    }
}

/// Truncate `s` to at most `max_bytes`, breaking on a UTF-8 char boundary and
/// appending an ellipsis when truncated. Never panics on multibyte input —
/// unlike a bare `&s[..max_bytes]`, which panics when `max_bytes` splits a
/// multibyte character. Shared by the per-language extractors' snippet/arg
/// caps (`cap200`, argument truncation) so a single char-safe implementation
/// backs every display-side truncation.
pub(crate) fn truncate_chars(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end + '…'.len_utf8());
    out.push_str(&s[..end]);
    out.push('…');
    out
}

/// Build a fully-qualified identifier: `file_path::scope::name`.
///
/// `scope` is the enclosing class/impl name (if any), otherwise empty.
pub(crate) fn qualified_name(file_path: &str, scope: Option<&str>, name: &str) -> String {
    let qname = match scope {
        Some(s) if !s.is_empty() => format!("{}::{}::{}", file_path, s, name),
        _ => format!("{}::{}", file_path, name),
    };
    if qname.len() <= 500 {
        return qname;
    }
    // A pathologically long identifier/path. `String::truncate(500)` would panic
    // when byte 500 falls inside a multibyte char, and a plain cut would collide
    // two distinct names sharing their first 500 bytes (fusing them into one
    // graph node). Truncate on a char boundary and append a stable digest of the
    // full name so the key stays panic-free AND unique.
    let digest = blake3::hash(qname.as_bytes()).to_hex();
    let suffix = format!("…{}", &digest.as_str()[..12]);
    let mut end = 500 - suffix.len();
    // Same equivalence as in `node_snippet`: `end > 0` versus `end >= 0` cannot
    // differ for a usize whose byte 0 is always a boundary.
    while end > 0 && !qname.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end + suffix.len());
    out.push_str(&qname[..end]);
    out.push_str(&suffix);
    out
}

/// Which element of `array` `child` is, counting only real elements.
///
/// A named child, so a comma or a bracket is not an element and a hole
/// (`[a, , b]`) does not shift what follows it.
fn array_element_index(array: tree_sitter::Node, child: tree_sitter::Node) -> Option<usize> {
    let mut cursor = array.walk();
    let index = array
        .named_children(&mut cursor)
        .position(|n| n.id() == child.id());
    index
}

/// A property key without the quotes a string key carries.
fn property_key_text<'a>(key: tree_sitter::Node, source: &'a str) -> &'a str {
    let text = node_text(key, source);
    text.strip_prefix(['"', '\''])
        .map_or(text, |t| t.strip_suffix(['"', '\'']).unwrap_or(t))
}

/// Derive a name for an arrow / function expression from its binding context —
/// `const f = () => {}` (variable_declarator), `x.f = () => {}` (assignment),
/// `{ f: () => {} }` (object property), `class { f = () => {} }` (field). Returns
/// `None` for a bare inline callback (`arr.map(x => …)`) that has no binding
/// name. JS/TS binding shapes only; a no-op for other languages' parent kinds,
/// so the shared enclosing-resolver keeps walking to the nearest *named* function.
pub(crate) fn expression_callable_name<'a>(
    fn_node: tree_sitter::Node,
    source: &'a str,
) -> Option<Cow<'a, str>> {
    let parent = fn_node.up()?;
    match parent.kind() {
        "variable_declarator" => {
            let n = parent.child_by_field_name("name")?;
            (n.kind() == "identifier").then(|| Cow::Borrowed(node_text(n, source)))
        }
        "assignment_expression" => assignment_target_name(parent, source),
        // THE WHOLE PROPERTY PATH, not the last key. An API client is written
        // as one nested object — `{ tenants: { list: … }, workspaces: { list:
        // … } }` — and the last key alone made every `list` in it the same
        // name. In one real console 20 names covered two or three different
        // functions each, so `metrics_by_entity`, which is keyed by name, kept
        // one row for all of them.
        //
        // Carried in the NAME rather than added to the scope chain, so the
        // entity and the caller of its calls are built from one value and
        // cannot drift.
        "pair" => object_property_path(parent, source),
        // TypeScript's `public_field_definition` exposes the name under
        // `name`; JavaScript's `field_definition` exposes it under `property`.
        // Looking only at `name` left every JS class-field arrow anonymous —
        // `class C { onClick = () => {} }` is the ordinary shape in React and
        // in any class-based JS — so it could be no entity, carry no metric and
        // be the caller of nothing.
        "public_field_definition" | "field_definition" => parent
            .child_by_field_name("name")
            .or_else(|| parent.child_by_field_name("property"))
            .map(|n| Cow::Borrowed(node_text(n, source))),
        // A CLASS FIELD WRAPPING ITS FUNCTION: `public updateScene =
        // withBatchedUpdates((data) => { … })`. The arrow is what the field
        // runs, and a call through the field reaches it.
        "arguments" => a_field_wrapping(fn_node).and_then(|field| {
            field
                .child_by_field_name("name")
                .or_else(|| field.child_by_field_name("property"))
                .map(|n| Cow::Borrowed(node_text(n, source)))
        }),
        _ => None,
    }
}

/// The class field whose value is a call taking `fn_node` as its first
/// argument, where it is one.
pub(crate) fn a_field_wrapping(fn_node: tree_sitter::Node) -> Option<tree_sitter::Node> {
    let arguments = fn_node.up().filter(|p| p.kind() == "arguments")?;
    if arguments.named_child(0).map(|first| first.id()) != Some(fn_node.id()) {
        return None;
    }
    let call = arguments.up().filter(|c| c.kind() == "call_expression")?;
    call.up()
        .filter(|f| matches!(f.kind(), "public_field_definition" | "field_definition"))
}

/// The name an assignment gives its right-hand side: `f = …` → `f`,
/// `Module.abort = …` → `Module::abort`.
fn assignment_target_name<'a>(
    assignment: tree_sitter::Node,
    source: &'a str,
) -> Option<Cow<'a, str>> {
    let left = assignment.child_by_field_name("left")?;
    match left.kind() {
        "identifier" => Some(Cow::Borrowed(node_text(left, source))),
        "member_expression" => member_path(left, source),
        _ => None,
    }
}

/// The `::`-joined path a member expression writes, with `this` dropped.
///
/// The same decision as an object literal's keys: the entity is called what the
/// call writes. `Module.abort = function () {}` sits in a file that also declares
/// `function abort(what)`, and both were called `abort` — one qualified name over
/// two declarations, so a bare `abort(…)` could choose neither. 99 calls in
/// excalidraw's bundled woff2 decoder.
///
/// `this.updater = …` keeps only `updater`: the class it is written in already
/// scopes it. Anything else on the left — a call's result, an index — gives no
/// name, so the property stands alone as before.
fn member_path<'a>(node: tree_sitter::Node, source: &'a str) -> Option<Cow<'a, str>> {
    let property = node_text(node.child_by_field_name("property")?, source);
    let object = node.child_by_field_name("object")?;
    match object.kind() {
        "identifier" => Some(Cow::Owned(format!(
            "{}::{property}",
            node_text(object, source)
        ))),
        "member_expression" => {
            member_path(object, source).map(|head| Cow::Owned(format!("{head}::{property}")))
        }
        _ => Some(Cow::Borrowed(property)),
    }
}

/// The key of an object `pair`, unquoted, when it is a name or a string.
fn pair_key_text<'a>(pair: tree_sitter::Node, source: &'a str) -> Option<&'a str> {
    let key = pair.child_by_field_name("key")?;
    if !matches!(key.kind(), "property_identifier" | "identifier" | "string") {
        return None;
    }
    Some(property_key_text(key, source))
}

/// The plain name a `variable_declarator` binds, and nothing else.
///
/// A destructuring pattern binds several names and none of them is the object;
/// only `const X = …` gives the value one name.
fn declarator_name<'a>(node: tree_sitter::Node, source: &'a str) -> Option<&'a str> {
    if node.kind() != "variable_declarator" {
        return None;
    }
    let n = node.child_by_field_name("name")?;
    (n.kind() == "identifier").then(|| node_text(n, source))
}

/// The `::`-joined path from the name the object is bound to, through every
/// enclosing key and array position, down to `pair`.
fn object_property_path<'a>(pair: tree_sitter::Node, source: &'a str) -> Option<Cow<'a, str>> {
    let mut path: Vec<Cow<'a, str>> = vec![Cow::Borrowed(pair_key_text(pair, source)?)];
    let mut child = pair;
    while let Some(node) = child.up() {
        match node.kind() {
            "pair" => {
                let Some(k) = pair_key_text(node, source) else {
                    break;
                };
                path.push(Cow::Borrowed(k));
            }
            "object" => {}
            // AN ARRAY ELEMENT IS IDENTIFIED BY ITS POSITION, and a
            // list of handlers is the ordinary way to write one:
            // `[{ title: …, action: () => … }, { title: …, action: () =>
            // … }]`. Without the index every `action` in the list was
            // one name — ten functions sharing one row of
            // `metrics_by_entity` in one real file.
            "array" => match array_element_index(node, child) {
                Some(index) => path.push(Cow::Owned(index.to_string())),
                None => break,
            },
            _ => break,
        }
        child = node;
    }
    // AND THE NAME THE WHOLE OBJECT IS BOUND TO. `const Regex = { build: … }`
    // is called as `Regex.build(…)`; stopping at the outermost object left the
    // entity called `build`, which the receiver `Regex` scopes nothing of. 66
    // calls in one excalidraw file, and it is how a module of helpers is
    // written when it is not a class.
    if let Some(name) = child.up().and_then(|p| declarator_name(p, source)) {
        path.push(Cow::Borrowed(name));
    }
    path.reverse();
    if path.len() == 1 {
        Some(path.pop().expect("one segment"))
    } else {
        Some(Cow::Owned(
            path.iter()
                .map(|s| s.as_ref())
                .collect::<Vec<_>>()
                .join("::"),
        ))
    }
}

/// Helper: find the enclosing function's fully-qualified name for a given node.
pub(crate) fn find_enclosing_function_qualified(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    function_node_kinds: &[&str],
    name_field: &str,
    scope_node_kinds: &[&str],
) -> Option<String> {
    find_enclosing_function_qualified_through(
        node,
        (source, file_path),
        (function_node_kinds, name_field, scope_node_kinds),
        &std::collections::HashMap::new(),
    )
}

/// [`find_enclosing_function_qualified`], where an ancestor whose byte range
/// `anonymous` names is the function: a JavaScript closure or inline route
/// callback, named by `javascript::anonymous_callables`.
///
/// A STATE FLOW IN A CLOSURE IS THE CLOSURE'S, as its calls are: koa's
/// `__tests__/context/state.test.js` reads `ctx.state` in the callbacks of
/// `describe('ctx.state', () => { it(…, () => { … }) })`, which are its
/// function, not the module.
pub(crate) fn find_enclosing_function_qualified_through(
    node: tree_sitter::Node,
    (source, file_path): (&str, &str),
    (function_node_kinds, name_field, scope_node_kinds): (&[&str], &str, &[&str]),
    anonymous: &std::collections::HashMap<(usize, usize), String>,
) -> Option<String> {
    let mut current = node.up();
    // The FURTHEST anonymous function the walk passed through. The fallback below
    // asks what holds THAT, not what holds the call: a call inside
    // `const x = f(this.y())` written inside a wrapped arrow belongs to the arrow's
    // binding, not to the local `x` the line happens to fill.
    let mut outermost_anonymous = None;
    while let Some(parent) = current {
        if let Some(q) = anonymous.get(&(parent.start_byte(), parent.end_byte())) {
            return Some(q.clone());
        }
        if function_node_kinds.contains(&parent.kind()) {
            outermost_anonymous = Some(parent);
            // Prefer the declared name field...
            if let Some(name_node) = parent.child_by_field_name(name_field) {
                let func_name = node_text(name_node, source);
                let scope = scope_with_receiver(parent, source, scope_node_kinds);
                return Some(qualified_name(file_path, scope.as_deref(), func_name));
            }
            // ...else derive a name from the binding context (an arrow/function
            // expression assigned to a const / property / field). Only returns
            // for JS/TS binding shapes; a truly anonymous inline callback falls
            // through and we keep walking to the nearest named enclosing function.
            if let Some(func_name) = expression_callable_name(parent, source) {
                let scope = find_enclosing_scope(parent, source, scope_node_kinds);
                return Some(qualified_name(file_path, scope.as_deref(), &func_name));
            }
        }
        current = parent.up();
    }
    the_binding_that_holds_it(
        outermost_anonymous.unwrap_or(node),
        source,
        file_path,
        scope_node_kinds,
    )
}

/// The BINDING a call sits inside, when no named function encloses it.
///
/// `private beforeUnload = withBatchedUpdates((event) => { this.load(); });` — the
/// arrow is an ARGUMENT of a call, and the call is the field's value, so nothing
/// above the arrow is a function and the walk above ran out. Every call in there
/// came back owned by `<module>`: `this.load()` could not find the class, and
/// fan-out and the hotspot scores counted the work against the file instead of
/// against `beforeUnload`.
///
/// It is the wrapper idiom — `throttle`, `debounce`, `withBatchedUpdates` — and
/// React-style classes are built out of it. The binding is the honest owner: the
/// call runs when the binding runs.
///
/// An arrow is still given NO NAME of its own (`expression_callable_name` refuses
/// an inline callback on purpose, so the walk can reach a real function first).
/// This only answers once that walk has found nothing at all AND it actually
/// crossed an anonymous function: `const skip = new Set([…])` crosses none, and
/// naming `skip` would file the construction under a local that is no entity.
fn the_binding_that_holds_it(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    scope_node_kinds: &[&str],
) -> Option<String> {
    // A CLASS FIELD AND NOTHING ELSE. The entity extractor records one whatever
    // its value is, so naming it keeps every edge's caller a declaration the
    // report carries — which `the_call_graph_of_this_tree_joins_to_its_own_entities`
    // requires and which a local `const` does not satisfy: `const owned = new
    // Set(files.map((f) => resolve(f)))` holds a Set, and filing `resolve` under
    // `owned` put a caller in the graph that names nothing.
    const HOLDS_A_CALLABLE: &[&str] = &["public_field_definition", "field_definition"];
    let mut current = node.up();
    while let Some(parent) = current {
        if HOLDS_A_CALLABLE.contains(&parent.kind()) {
            let named = parent
                .child_by_field_name("name")
                .or_else(|| parent.child_by_field_name("property"))?;
            let scope = find_enclosing_scope(parent, source, scope_node_kinds);
            return Some(qualified_name(
                file_path,
                scope.as_deref(),
                node_text(named, source),
            ));
        }
        current = parent.up();
    }
    None
}

/// [`find_enclosing_function_qualified`] with INLINE ROUTE CALLBACK
/// awareness: walking outward from `node`, the first of (a) a NAMED function
/// ancestor or (b) an ancestor whose byte range is registered in
/// `inline_routes` wins. Without (b), calls inside an anonymous route
/// callback fell through every unnamed arrow up to `<module>`, while the
/// callback itself was extracted as a `<route_handler#N>` ENTITY — so the
/// route's internal calls were attached to a different node than the entry
/// point and reachability from the route never included them.
pub(crate) fn find_enclosing_function_or_route_qualified(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    function_node_kinds: &[&str],
    name_field: &str,
    scope_node_kinds: &[&str],
    inline_routes: &std::collections::HashMap<(usize, usize), String>,
) -> Option<String> {
    let mut current = node.up();
    // See the note in [`find_enclosing_function_qualified`].
    let mut outermost_anonymous = None;
    while let Some(parent) = current {
        if let Some(q) = inline_routes.get(&(parent.start_byte(), parent.end_byte())) {
            return Some(q.clone());
        }
        if function_node_kinds.contains(&parent.kind()) {
            outermost_anonymous = Some(parent);
            // A FUNCTION EXPRESSION IS NAMED BY WHAT HOLDS IT, as its entity
            // is: `app.set = function set(…) {…}` is `app::set`, and its own
            // `set` is a name only its body can call it by. Read first, the
            // own name gave a caller no entity carries.
            let own_name = if matches!(parent.kind(), "function_expression" | "function") {
                None
            } else {
                parent.child_by_field_name(name_field)
            };
            if let Some(name_node) = own_name {
                let func_name = node_text(name_node, source);
                let scope = find_enclosing_scope(parent, source, scope_node_kinds);
                return Some(qualified_name(file_path, scope.as_deref(), func_name));
            }
            if let Some(func_name) = expression_callable_name(parent, source) {
                let scope = find_enclosing_scope(parent, source, scope_node_kinds);
                return Some(qualified_name(file_path, scope.as_deref(), &func_name));
            }
        }
        current = parent.up();
    }
    // The same fallback as the plain walk: see [`the_binding_that_holds_it`].
    the_binding_that_holds_it(
        outermost_anonymous.unwrap_or(node),
        source,
        file_path,
        scope_node_kinds,
    )
}

/// Does a function enclosing `node` bind `name` itself?
///
/// Shared by every language's `extract_module_chains`. A module-level binding
/// is READ only where no enclosing function declares the same name; counting a
/// shadowed use claims a coupling between two parts of a file that never
/// touch, and the reader acts on that.
///
/// `fn_kinds` are the language's function nodes. `binder_kinds` are the nodes
/// that BIND a name inside one — parameters and local declarations alike. A
/// binder is read through its `name`, `left` or `declarator` field, falling
/// back to its direct identifier children, so the VALUE side of `let x = LIMIT`
/// is never mistaken for a binding.
pub(crate) fn name_is_shadowed_by_enclosing_fn(
    node: tree_sitter::Node,
    name: &str,
    source: &str,
    fn_kinds: &[&str],
    binder_kinds: &[&str],
) -> bool {
    let mut cur = node.up();
    while let Some(p) = cur {
        if fn_kinds.contains(&p.kind()) && fn_binds_name(p, name, source, fn_kinds, binder_kinds) {
            return true;
        }
        cur = p.up();
    }
    false
}

/// Whether `scope` itself binds `name`. Nested functions are pruned: what they
/// bind is their own.
fn fn_binds_name(
    scope: tree_sitter::Node,
    name: &str,
    source: &str,
    fn_kinds: &[&str],
    binder_kinds: &[&str],
) -> bool {
    let mut hit = false;
    walk_tree_pruned(
        scope,
        &|n| n.id() != scope.id() && fn_kinds.contains(&n.kind()),
        &mut |n| {
            if hit || !binder_kinds.contains(&n.kind()) {
                return;
            }
            if binder_names_match(n, name, source) {
                hit = true;
            }
        },
    );
    hit
}

/// Does this binder node bind `name`?
fn binder_names_match(binder: tree_sitter::Node, name: &str, source: &str) -> bool {
    for field in ["name", "left", "declarator", "pattern"] {
        if let Some(target) = binder.child_by_field_name(field) {
            if identifier_subtree_has(target, name, source) {
                return true;
            }
        }
    }
    // No naming field: the binder's own direct identifier children are the
    // names (`var x, y int`, `int a, b;`, a bare parameter).
    let mut c = binder.walk();
    for child in binder.children(&mut c) {
        if matches!(
            child.kind(),
            "identifier" | "field_identifier" | "simple_identifier"
        ) && node_text(child, source) == name
        {
            return true;
        }
    }
    false
}

/// Is `name` an identifier anywhere in this (small) naming subtree?
fn identifier_subtree_has(node: tree_sitter::Node, name: &str, source: &str) -> bool {
    if matches!(
        node.kind(),
        "identifier" | "field_identifier" | "simple_identifier"
    ) {
        return node_text(node, source) == name;
    }
    let mut hit = false;
    walk_tree(node, &mut |n| {
        if matches!(
            n.kind(),
            "identifier" | "field_identifier" | "simple_identifier"
        ) && node_text(n, source) == name
        {
            hit = true;
        }
    });
    hit
}

/// Stitch FFI bridge edges: match Python imports against discovered BridgeNodes.
///
/// For each Python file that imports from a known `#[pymodule]` module,
/// create `DependencyType::Ffi` edges from the Python file to the Rust source.
///
/// State-flow resolution is handled separately by `resolve_state_flow`, which
/// the analyzer pipeline runs before `stitch_bridges`.
pub fn stitch_bridges(
    parsed_files: &[ParsedFile],
    extra_dependencies: &mut Vec<crate::models::Dependency>,
) {
    let bridges_by_module = bridges_by_python_module(parsed_files);

    // For each Python file, check if any imports match a known bridge module.
    // Deduplicate: one FFI edge per (python_file, rust_file) pair.
    if bridges_by_module.is_empty() {
        return;
    }
    let mut seen_ffi: std::collections::HashSet<(String, String)> =
        std::collections::HashSet::new();
    for pf in parsed_files {
        if pf.language != Language::Python {
            continue;
        }
        for dep in &pf.dependencies {
            if dep.dep_type != crate::models::DependencyType::Imports {
                continue;
            }
            for rust_file in bridge_files_for_import(&bridges_by_module, &dep.target) {
                let key = (pf.file_path.clone(), rust_file.to_string());
                if seen_ffi.insert(key) {
                    extra_dependencies.push(crate::models::Dependency::declared(
                        pf.file_path.clone(),
                        rust_file.to_string(),
                        crate::models::DependencyType::Ffi,
                        crate::models::DependencyStrength::Strong,
                    ));
                }
            }
        }
    }
}

/// Every bridge node across the Rust files, indexed by the Python module it
/// exposes. Nodes without a module name are left out.
fn bridges_by_python_module(
    parsed_files: &[ParsedFile],
) -> std::collections::HashMap<String, Vec<&BridgeNode>> {
    // Collect all bridge nodes across Rust files, indexed by python_module
    let mut bridges_by_module: std::collections::HashMap<String, Vec<&BridgeNode>> =
        std::collections::HashMap::new();
    for pf in parsed_files {
        for bn in &pf.bridge_nodes {
            if !bn.python_module.is_empty() {
                bridges_by_module
                    .entry(bn.python_module.clone())
                    .or_default()
                    .push(bn);
            }
        }
    }
    bridges_by_module
}

/// The Rust files whose bridges an import of `target` reaches: the module named
/// exactly, then the root module of a dotted import.
fn bridge_files_for_import<'m>(
    bridges_by_module: &'m std::collections::HashMap<String, Vec<&BridgeNode>>,
    target: &str,
) -> Vec<&'m str> {
    // Collect matching Rust file paths (exact match + dot-prefix match)
    let mut matched_files: Vec<&str> = Vec::new();
    if let Some(bridges) = bridges_by_module.get(target) {
        for bn in bridges {
            matched_files.push(&bn.file_path);
        }
    }
    if let Some(dot_idx) = target.find('.') {
        let root_module = &target[..dot_idx];
        if let Some(bridges) = bridges_by_module.get(root_module) {
            for bn in bridges {
                matched_files.push(&bn.file_path);
            }
        }
    }
    matched_files
}

/// Outcome of the state-flow resolver: dep edges destined for the main graph,
/// plus advisory points that should NOT flow into the main graph (Inversion
/// strategy and low-confidence Evidence matches).
#[derive(Debug, Default)]
pub struct StateFlowResolution {
    /// Dependency edges (StateInject + HeaderRead) destined for the main graph.
    pub main_dependencies: Vec<Dependency>,
    /// Points that resolved to advisory-only status (Inversion strategy, or
    /// Evidence tier-3). Returned as owned clones of the original points so
    /// downstream consumers (CodeReview, CLI JSON, server) can rank findings
    /// without mutating the main graph.
    pub advisory_points: Vec<StateFlowPoint>,
    /// Stages a configured limit truncated (state-flow pair cap). Surfaced in the
    /// report so a truncated result is never mistaken for a complete one.
    pub partial_notes: Vec<crate::models::PartialAnalysisNote>,
    /// Diagnostic: total inject×extract group combinations the capped walk
    /// EXAMINED across all keys. Because the walk iterates only the concrete
    /// evidence/inversion bucket combinations and stops globally at the per-key
    /// cap, this stays bounded by the cap — it does NOT grow with the full
    /// Cartesian product. Used by tests to pin that boundedness; not serialized.
    pub pairs_examined: usize,
    /// Diagnostic: total point-tier writes during the post-pairing fan-out. Each
    /// evaluated group's points are written ONCE, so this scales with the number
    /// of points (O(total points)), NOT with pairs × points. Used by tests to pin
    /// that the per-point work is decoupled from the pair count; not serialized.
    pub point_tier_updates: usize,
}

/// Resolver stage: match inject↔extract state-flow points with a 3-tier confidence
/// scheme driven by the resolved call graph.
///
/// Pipeline order: per-file extraction → resolve_call_edges → resolve_state_flow
/// → stitch_bridges (FFI) → dep graph build.
///
/// Tier logic (applied per matched (inject, extract) pair sharing a key/type):
/// - **High**: there is a path in the call graph from the injector's enclosing
///   function to the extractor's enclosing function.
/// - **Medium**: no call-graph path, but inject and extract are in the same file
///   or same immediate parent directory (module-proximate).
/// - **Low**: neither reachable nor proximate — only matching keys. Advisory only.
///
/// Edges flowing into the main graph:
/// - Evidence + (High | Medium): `StateInject` edge.
/// - HeaderRead: always emitted (self-referencing marker).
///
/// Advisory-only (never main graph):
/// - Any Inversion-strategy point that has an inject/extract match (regardless of tier).
/// - Evidence tier-Low matches.
///
/// Both inject and extract sides of any match (High | Medium | Low) get
/// `matched_to_counterpart = true` and their `match_tier` filled.
pub fn resolve_state_flow(
    parsed_files: &mut [ParsedFile],
    resolved_call_edges: &[CallEdge],
    extra_dependencies: &mut Vec<Dependency>,
    containment_root: &Path,
) -> StateFlowResolution {
    resolve_state_flow_with_deps(
        parsed_files,
        resolved_call_edges,
        &[],
        extra_dependencies,
        containment_root,
        // This convenience entry has no analysis root of its own, so the
        // containment root is the anchor. A caller here holds ABSOLUTE file
        // paths, and joining an absolute path onto anything returns it
        // unchanged — so the arithmetic is exactly what it was.
        containment_root,
        &import_resolver::ResolutionContext::default(),
    )
}

/// Default ceiling on inject×extract pairs evaluated per state key before the
/// product is truncated. Override with `MUUNDO_MAX_STATE_FLOW_PAIRS_PER_KEY`.
/// 50k keeps the worst-case per-key cost bounded while comfortably covering any
/// realistic key (each pair is an O(1) memoised-reachability lookup).
pub const DEFAULT_MAX_STATE_FLOW_PAIRS_PER_KEY: usize = 50_000;

/// Default ceiling on the reachability memo, expressed as a MULTIPLE of the
/// graph's node count. The per-source cache would otherwise grow to
/// O(sources × V) ≈ O(V²) retained on a graph where most nodes are injector
/// sources with large reachable sets. Capping the total cached nodes at
/// `factor × node_count` keeps retained memory O(V) (linear). Override with
/// `MUUNDO_MAX_REACH_CACHE_FACTOR`. Beyond the budget, queries fall back to a
/// bounded on-demand traversal (early-exit BFS, nothing retained), so
/// classification stays COMPLETE — the bound never truncates, it only degrades
/// caching, hence it never warrants a partial-analysis note.
pub const DEFAULT_MAX_REACH_CACHE_FACTOR: usize = 16;

/// Total-cached-nodes budget for a reachability memo over a graph of
/// `node_count` nodes. At least `node_count` so any single source's full set can
/// always be cached when there is room.
fn reach_cache_budget(node_count: usize) -> usize {
    let factor = std::env::var("MUUNDO_MAX_REACH_CACHE_FACTOR")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(DEFAULT_MAX_REACH_CACHE_FACTOR);
    factor.saturating_mul(node_count).max(node_count).max(1)
}

/// Same as `resolve_state_flow` but also takes the full set of known
/// `Imports`-kind dependencies so tier classification can use transitive
/// import reachability (same-module heuristic, step 1).
pub fn resolve_state_flow_with_deps(
    parsed_files: &mut [ParsedFile],
    resolved_call_edges: &[CallEdge],
    all_dependencies: &[Dependency],
    extra_dependencies: &mut Vec<Dependency>,
    containment_root: &Path,
    // What `pf.file_path` values are relative to; see `ImportResolver::anchor`.
    anchor: &Path,
    ctx: &import_resolver::ResolutionContext,
) -> StateFlowResolution {
    // Resolve the per-key pair cap once (env override, else the default) and
    // delegate. Split out so the truncation path is unit-testable with an
    // explicit cap instead of a process-global env var.
    let max_pairs_per_key: usize = std::env::var("MUUNDO_MAX_STATE_FLOW_PAIRS_PER_KEY")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(DEFAULT_MAX_STATE_FLOW_PAIRS_PER_KEY);
    resolve_state_flow_with_deps_capped(
        parsed_files,
        resolved_call_edges,
        all_dependencies,
        extra_dependencies,
        max_pairs_per_key,
        containment_root,
        anchor,
        ctx,
    )
}

/// Build the DEDUPLICATED function-level call graph used for state-flow
/// reachability queries. Repeated calls between the same (caller, callee) pair
/// collapse to ONE edge: reachability is a boolean relation, so parallel edges
/// only multiply DFS work and retained memory without changing any answer.
/// Mirrors the dedup rule of `graph::call::build_call_graph_from_edges`, which
/// the analyzer applies when it later builds the metrics call graph — the two
/// views now agree on cardinality.
pub(crate) fn build_reachability_call_graph(
    resolved_call_edges: &[CallEdge],
) -> (
    petgraph::graph::DiGraph<String, ()>,
    std::collections::HashMap<String, petgraph::graph::NodeIndex>,
) {
    let mut call_idx: std::collections::HashMap<String, petgraph::graph::NodeIndex> =
        std::collections::HashMap::new();
    let mut call_graph: petgraph::graph::DiGraph<String, ()> = petgraph::graph::DiGraph::new();
    let mut seen_pairs: std::collections::HashSet<(
        petgraph::graph::NodeIndex,
        petgraph::graph::NodeIndex,
    )> = std::collections::HashSet::new();
    for e in resolved_call_edges {
        let caller_idx = *call_idx
            .entry(e.caller.clone())
            .or_insert_with(|| call_graph.add_node(e.caller.clone()));
        let callee_idx = *call_idx
            .entry(e.callee.clone())
            .or_insert_with(|| call_graph.add_node(e.callee.clone()));
        if seen_pairs.insert((caller_idx, callee_idx)) {
            call_graph.add_edge(caller_idx, callee_idx, ());
        }
    }
    (call_graph, call_idx)
}

#[allow(
    clippy::too_many_arguments,
    reason = "The anchor joins the list because identities are relative and the \
              filesystem is not. Bundling these into a struct would hide which \
              of them is a report identity and which is a real path, which is \
              the distinction this signature exists to keep visible."
)]
/// [`resolve_state_flow_with_deps`] with the per-key pair cap passed in, so the
/// truncation path can be tested without a process-global environment variable.
fn resolve_state_flow_with_deps_capped(
    parsed_files: &mut [ParsedFile],
    resolved_call_edges: &[CallEdge],
    all_dependencies: &[Dependency],
    extra_dependencies: &mut Vec<Dependency>,
    max_pairs_per_key: usize,
    containment_root: &Path,
    // What `pf.file_path` values are relative to; see `ImportResolver::anchor`.
    anchor: &Path,
    ctx: &import_resolver::ResolutionContext,
) -> StateFlowResolution {
    let mut resolution = StateFlowResolution::default();

    // Dedup guard: same (source, target, dep_type) edge must be emitted only
    // once. Repeated inject/extract points for the same function pair — or
    // multiple HeaderRead sites for the same header in the same function —
    // would otherwise inflate graph density and skew downstream metrics.
    let mut edges = StateFlowEdges {
        seen: std::collections::HashSet::new(),
        extra: extra_dependencies,
    };

    // ---- Build a reachability view over resolved call edges --------------
    // Map function-qualified-name -> node index, petgraph DiGraph for path queries.
    let call_reach = CallReachability::new(resolved_call_edges);
    let reachable = |from: &str, to: &str| call_reach.reachable(from, to);

    // ---- Build a file-level transitive import reachability view ----------
    // Each language parser emits `Dependency { source: file_path, target:
    // import-spec, dep_type: Imports }`. The import-spec is a raw module
    // string (e.g. "./middleware/auth"). We resolve it best-effort to a
    // parsed-file path by suffix-matching on path-stem, then build a DAG
    // and memoize reachability.
    let file_paths: Vec<String> = parsed_files.iter().map(|pf| pf.file_path.clone()).collect();
    let import_reaches = build_import_reachability(
        parsed_files,
        &file_paths,
        all_dependencies,
        containment_root,
        anchor,
        ctx,
    );

    let (inject_by_key, extract_by_key) = index_state_flow_points_by_key(parsed_files);

    // ---- Tier + edge emission -------------------------------------------
    // Track the best tier per matched position so we don't downgrade a High
    // match to Medium because of a later pair.
    let mut best_tier: std::collections::HashMap<(usize, usize), MatchTier> =
        std::collections::HashMap::new();

    // Bound the UNIQUE function-pair product per key as a backstop. Post-dedup a
    // key would need hundreds of distinct functions on each side to reach this,
    // so it is a guard, not a routine path. On truncation we (a) order pairs by
    // evidence strength — evidence-backed groups first — so the weakest
    // (Inversion-only) pairs are dropped first, never insertion order, and (b)
    // record a structured PartialAnalysisNote so the result is never mistaken for
    // complete. `max_pairs_per_key` is resolved by the public wrapper.

    for (key, injects) in &inject_by_key {
        let Some(extracts) = extract_by_key.get(key) else {
            continue;
        };
        let inject_groups = sorted_fn_groups(parsed_files, injects);
        let extract_groups = sorted_fn_groups(parsed_files, extracts);
        let total_unique = inject_groups.len().saturating_mul(extract_groups.len());

        let tiers = TierContext {
            reachable: &reachable,
            import_reaches: &import_reaches,
        };
        pair_groups_by_evidence_rank(
            &inject_groups,
            &extract_groups,
            max_pairs_per_key,
            &tiers,
            &mut edges,
            &mut resolution,
        );
        fan_out_group_tiers(
            &inject_groups,
            &extract_groups,
            &mut best_tier,
            &mut resolution,
        );

        if total_unique > max_pairs_per_key {
            note_truncated_key(key, total_unique, max_pairs_per_key, &mut resolution);
        }
    }

    emit_header_read_edges(parsed_files, &mut edges, &mut resolution);
    apply_tiers_and_collect_advisories(parsed_files, &best_tier, &mut resolution);

    resolution
}

/// The main-graph edges state-flow resolution emits, deduplicated by
/// `(source, target, dep_type)` and written to both the resolution and the
/// caller's extra dependencies.
struct StateFlowEdges<'e> {
    seen: std::collections::HashSet<(String, String, crate::models::DependencyType)>,
    extra: &'e mut Vec<Dependency>,
}

impl StateFlowEdges<'_> {
    /// Emit one strong declared edge unless the same edge was emitted before.
    fn emit(
        &mut self,
        source: String,
        target: String,
        dep_type: crate::models::DependencyType,
        resolution: &mut StateFlowResolution,
    ) {
        let key = (source.clone(), target.clone(), dep_type.clone());
        if self.seen.insert(key) {
            let edge = Dependency::declared(
                source,
                target,
                dep_type,
                crate::models::DependencyStrength::Strong,
            );
            resolution.main_dependencies.push(edge.clone());
            self.extra.push(edge);
        }
    }
}

/// Memoised reachability over the deduplicated call graph.
///
/// The old closure ran a fresh `has_path_connecting` (a full graph traversal)
/// for EVERY (from, to) pair, and the classifier queries it for every
/// inject×extract pair sharing a key — quadratic. This caches the full set
/// reachable from each `from` node (one DFS per distinct source), so repeated
/// queries are O(1) hash lookups. Same results by construction.
struct CallReachability {
    graph: petgraph::graph::DiGraph<String, ()>,
    index: std::collections::HashMap<String, petgraph::graph::NodeIndex>,
    /// Memoised reachable sets. RefCell keeps `reachable` a `&self` query, as
    /// the classifier's `Fn` callback expects.
    cache: std::cell::RefCell<
        std::collections::HashMap<
            petgraph::graph::NodeIndex,
            std::collections::HashSet<petgraph::graph::NodeIndex>,
        >,
    >,
    /// Running total of cached nodes. The counter enforces an EXPLICIT memory
    /// ceiling: once cached nodes reach `budget` (a multiple of the graph node
    /// count), further sources are NOT cached — their queries use a bounded
    /// early-exit BFS that retains nothing. Retained memory is therefore
    /// O(node_count), never O(node_count²).
    cached_nodes: std::cell::Cell<usize>,
    budget: usize,
}

impl CallReachability {
    /// Build the call graph from resolved edges, with an empty memo.
    fn new(resolved_call_edges: &[CallEdge]) -> Self {
        let (graph, index) = build_reachability_call_graph(resolved_call_edges);
        let budget = reach_cache_budget(graph.node_count());
        Self {
            graph,
            index,
            cache: std::cell::RefCell::new(std::collections::HashMap::new()),
            cached_nodes: std::cell::Cell::new(0),
            budget,
        }
    }

    /// Whether function `from` reaches function `to` through calls. A function
    /// reaches itself; an unknown function reaches nothing.
    fn reachable(&self, from: &str, to: &str) -> bool {
        if from == to {
            return true;
        }
        let (Some(&a), Some(&b)) = (self.index.get(from), self.index.get(to)) else {
            return false;
        };
        let mut cache = self.cache.borrow_mut();
        if let Some(set) = cache.get(&a) {
            return set.contains(&b);
        }
        if self.cached_nodes.get() < self.budget {
            let set = self.full_reach(a);
            self.cached_nodes.set(self.cached_nodes.get() + set.len());
            let contains = set.contains(&b);
            cache.insert(a, set);
            contains
        } else {
            // Over the memory budget: bounded on-demand query, nothing retained.
            self.reaches_once(a, b)
        }
    }

    /// Full forward-reachable set from `a` (via ≥1 edge; `a` excluded).
    fn full_reach(
        &self,
        a: petgraph::graph::NodeIndex,
    ) -> std::collections::HashSet<petgraph::graph::NodeIndex> {
        let mut visited: std::collections::HashSet<petgraph::graph::NodeIndex> =
            std::collections::HashSet::new();
        let mut stack: Vec<petgraph::graph::NodeIndex> = self.graph.neighbors(a).collect();
        while let Some(n) = stack.pop() {
            if visited.insert(n) {
                for nb in self.graph.neighbors(n) {
                    if !visited.contains(&nb) {
                        stack.push(nb);
                    }
                }
            }
        }
        visited
    }

    /// Bounded on-demand reachability: early-exit BFS, retains nothing (the
    /// `visited` set is transient and freed at return). Used once the cache
    /// budget is spent, keeping classification complete without growing memory.
    fn reaches_once(&self, a: petgraph::graph::NodeIndex, b: petgraph::graph::NodeIndex) -> bool {
        let mut visited: std::collections::HashSet<petgraph::graph::NodeIndex> =
            std::collections::HashSet::new();
        let mut stack: Vec<petgraph::graph::NodeIndex> = self.graph.neighbors(a).collect();
        while let Some(n) = stack.pop() {
            if n == b {
                return true;
            }
            if visited.insert(n) {
                for nb in self.graph.neighbors(n) {
                    if !visited.contains(&nb) {
                        stack.push(nb);
                    }
                }
            }
        }
        false
    }
}

/// Inject and extract points, each indexed by state key as `(file, point)`
/// positions.
type PointsByKey = std::collections::BTreeMap<String, Vec<(usize, usize)>>;

/// Index every inject and extract point by its state key. Header reads are not
/// matched, so they are left out.
fn index_state_flow_points_by_key(parsed_files: &[ParsedFile]) -> (PointsByKey, PointsByKey) {
    use crate::models::StateFlowType;
    // ---- Index inject/extract points by key ------------------------------
    // SORTED maps. Edges and truncation notes are emitted while walking
    // `inject_by_key`, and a hash map walks in an order Rust randomises per
    // process: the same tree produced the same dependencies in a different
    // order on every run, and its reports could not be diffed or sealed.
    let mut inject_by_key: PointsByKey = std::collections::BTreeMap::new();
    let mut extract_by_key: PointsByKey = std::collections::BTreeMap::new();
    for (fi, pf) in parsed_files.iter().enumerate() {
        for (pi, sfp) in pf.state_flow_points.iter().enumerate() {
            match sfp.flow_type {
                StateFlowType::Inject => {
                    inject_by_key
                        .entry(sfp.type_name.clone())
                        .or_default()
                        .push((fi, pi));
                }
                StateFlowType::Extract => {
                    extract_by_key
                        .entry(sfp.type_name.clone())
                        .or_default()
                        .push((fi, pi));
                }
                StateFlowType::HeaderRead => {}
            }
        }
    }
    (inject_by_key, extract_by_key)
}

/// The strength order of match tiers, weakest first.
fn tier_rank(t: MatchTier) -> u8 {
    match t {
        MatchTier::None => 0,
        MatchTier::Low => 1,
        MatchTier::Medium => 2,
        MatchTier::High => 3,
    }
}

/// The stronger of two tiers; `cur` when they are equal.
fn stronger_tier(cur: MatchTier, new: MatchTier) -> MatchTier {
    if tier_rank(new) > tier_rank(cur) {
        new
    } else {
        cur
    }
}

/// The state-flow points of one side of a key that share an enclosing
/// function and file.
///
/// classify_tier depends ONLY on each side's (enclosing_function, file_path),
/// so points are grouped by that tuple and UNIQUE FUNCTION pairs are
/// classified instead of raw point pairs: the product collapses from
/// O(points²) to O(functions²). A generic key ("user", "session") with
/// thousands of points but a handful of functions now costs almost nothing,
/// and truncation becomes vanishingly rare.
struct FnGroup {
    func: String,
    file: String,
    points: Vec<(usize, usize)>,
    /// The group has ≥1 non-Inversion point; the main-graph edge rule needs it
    /// on both sides, and it orders truncation by evidence.
    has_evidence: bool,
    /// Best tier this group achieved across the pairs it was evaluated in.
    /// Updated PER GROUP during pairing (O(1) per pair), then fanned out to
    /// each of its points ONCE after pairing — so a large repeated-point group
    /// costs O(points) total, not O(points × pairs). `None` = never evaluated.
    best: std::cell::Cell<Option<MatchTier>>,
}

/// Group `points` by (enclosing function, file), sorted by function then file.
fn sorted_fn_groups(parsed_files: &[ParsedFile], points: &[(usize, usize)]) -> Vec<FnGroup> {
    use crate::models::StateFlowStrategy;
    let mut idx: HashMap<(String, String), usize> = HashMap::new();
    let mut groups: Vec<FnGroup> = Vec::new();
    for &(fi, pi) in points {
        let sfp = &parsed_files[fi].state_flow_points[pi];
        let k = (sfp.enclosing_function.clone(), sfp.file_path.clone());
        let g = *idx.entry(k).or_insert_with(|| {
            groups.push(FnGroup {
                func: sfp.enclosing_function.clone(),
                file: sfp.file_path.clone(),
                points: Vec::new(),
                has_evidence: false,
                best: std::cell::Cell::new(None),
            });
            groups.len() - 1
        });
        groups[g].points.push((fi, pi));
        if sfp.signals.strategy != StateFlowStrategy::Inversion {
            groups[g].has_evidence = true;
        }
    }
    // Deterministic within-rank order (func then file). The rank buckets
    // below — NOT this sort — enforce evidence-before-weaker.
    groups.sort_by(|a, b| a.func.cmp(&b.func).then_with(|| a.file.cmp(&b.file)));
    groups
}

/// What classifying a function pair needs: call-graph and import reachability.
struct TierContext<'r, F> {
    reachable: &'r F,
    import_reaches: &'r ImportReachability,
}

/// Evaluate inject×extract group pairs strongest evidence first, stopping at
/// `max_pairs_per_key`.
fn pair_groups_by_evidence_rank<F: Fn(&str, &str) -> bool>(
    inject_groups: &[FnGroup],
    extract_groups: &[FnGroup],
    max_pairs_per_key: usize,
    tiers: &TierContext<'_, F>,
    edges: &mut StateFlowEdges<'_>,
    resolution: &mut StateFlowResolution,
) {
    // Partition each side ONCE into evidence-backed and inversion-only
    // buckets, then iterate only the CONCRETE bucket combinations in rank
    // order — never the full inject×extract product filtered by a per-pair
    // rank test (the old code re-scanned the whole product for each of the 3
    // ranks, so an inversion-only key paid 2 full no-op passes before the
    // capped third). Rank order (strongest first): 0 = evidence×evidence,
    // 1 = evidence×inversion and inversion×evidence, 2 = inversion×inversion.
    // A single global `evaluated` counter stops evaluation the instant the cap
    // is hit, so a large inversion-only key visits at most `max_pairs_per_key`
    // pairs. Buckets preserve the deterministic group sort within each rank.
    let (inj_ev, inj_inv): (Vec<&FnGroup>, Vec<&FnGroup>) =
        inject_groups.iter().partition(|g| g.has_evidence);
    let (ext_ev, ext_inv): (Vec<&FnGroup>, Vec<&FnGroup>) =
        extract_groups.iter().partition(|g| g.has_evidence);

    let combos: [(&[&FnGroup], &[&FnGroup]); 4] = [
        (&inj_ev, &ext_ev),   // rank 0: evidence / evidence
        (&inj_ev, &ext_inv),  // rank 1: evidence / inversion
        (&inj_inv, &ext_ev),  // rank 1: inversion / evidence
        (&inj_inv, &ext_inv), // rank 2: inversion / inversion
    ];

    let mut evaluated = 0usize;
    'combos: for (injs, exts) in combos {
        for ig in injs {
            for eg in exts {
                // Cap check FIRST — the break iteration must NOT count, so
                // `pairs_examined` equals `evaluated` and is bounded by the cap
                // EXACTLY. A regression to the old full-product-per-rank scan
                // would blow `pairs_examined` up to ~3×N×M.
                if evaluated >= max_pairs_per_key {
                    break 'combos;
                }
                evaluated += 1;
                resolution.pairs_examined += 1;
                evaluate_group_pair(ig, eg, tiers, edges, resolution);
            }
        }
    }
}

/// Classify one inject/extract group pair, emit its main-graph edge when it
/// qualifies, and raise both groups' best tier.
fn evaluate_group_pair<F: Fn(&str, &str) -> bool>(
    ig: &FnGroup,
    eg: &FnGroup,
    tiers: &TierContext<'_, F>,
    edges: &mut StateFlowEdges<'_>,
    resolution: &mut StateFlowResolution,
) {
    let tier = classify_tier(
        &ig.func,
        &eg.func,
        &ig.file,
        &eg.file,
        tiers.reachable,
        tiers.import_reaches,
    );

    // Main graph receives Evidence + (High | Medium) only: emit
    // the fn→fn edge iff the tier qualifies AND both sides have a
    // non-Inversion point (rank 0). Equivalent to the old
    // per-point-pair `!is_inversion` existence check. (Only the
    // rank-0 combo has evidence on both sides, so this fires there.)
    if matches!(tier, MatchTier::High | MatchTier::Medium) && ig.has_evidence && eg.has_evidence {
        edges.emit(
            ig.func.clone(),
            eg.func.clone(),
            crate::models::DependencyType::StateInject,
            resolution,
        );
    }

    // Update the best tier of each GROUP (O(1) per pair), NOT of
    // every point of both groups (which was O(points) per pair —
    // unbounded when a group has many repeated points). The tier is
    // fanned out to points ONCE, after pairing.
    raise_group_best(&ig.best, tier);
    raise_group_best(&eg.best, tier);
}

/// Record `tier` as a group's best unless it already achieved a stronger one.
fn raise_group_best(cell: &std::cell::Cell<Option<MatchTier>>, tier: MatchTier) {
    cell.set(Some(match cell.get() {
        Some(cur) => stronger_tier(cur, tier),
        None => tier,
    }));
}

/// Copy each evaluated group's best tier to every point in it, keeping a
/// stronger tier a point already has from another key.
fn fan_out_group_tiers(
    inject_groups: &[FnGroup],
    extract_groups: &[FnGroup],
    best_tier: &mut std::collections::HashMap<(usize, usize), MatchTier>,
    resolution: &mut StateFlowResolution,
) {
    // Fan the per-group best tier out to each group's points ONCE. Total work
    // here is O(total points across evaluated groups), independent of how many
    // pairs each group appeared in. Only groups that were evaluated (best is
    // Some) contribute; the rest never matched a counterpart.
    for g in inject_groups.iter().chain(extract_groups.iter()) {
        if let Some(tier) = g.best.get() {
            for &(fi, pi) in &g.points {
                let prev = best_tier.get(&(fi, pi)).copied().unwrap_or(MatchTier::None);
                best_tier.insert((fi, pi), stronger_tier(prev, tier));
                resolution.point_tier_updates += 1;
            }
        }
    }
}

/// Warn and record a partial-analysis note for a key whose unique function
/// pairs exceeded the cap.
fn note_truncated_key(
    key: &str,
    total_unique: usize,
    max_pairs_per_key: usize,
    resolution: &mut StateFlowResolution,
) {
    tracing::warn!(
        "state-flow key {:?}: {} unique function pairs exceeds cap {}; truncating \
         (raise MUUNDO_MAX_STATE_FLOW_PAIRS_PER_KEY)",
        key,
        total_unique,
        max_pairs_per_key,
    );
    resolution
        .partial_notes
        .push(crate::models::PartialAnalysisNote {
            stage: "state_flow_pairs".to_string(),
            detail: format!(
                "state key {:?}: {} unique inject×extract function pairs exceeded the cap of \
             {}. Retained by evidence priority: ALL evidence/evidence pairs first, then \
             mixed, then inversion/inversion — the weakest ranks are dropped first. \
             State-flow for this key is INCOMPLETE (raise \
             MUUNDO_MAX_STATE_FLOW_PAIRS_PER_KEY).",
                key, total_unique, max_pairs_per_key,
            ),
            file: None,
        });
}

/// Emit one `HeaderRead` edge per (function, header) to the main graph.
fn emit_header_read_edges(
    parsed_files: &[ParsedFile],
    edges: &mut StateFlowEdges<'_>,
    resolution: &mut StateFlowResolution,
) {
    use crate::models::{DependencyType, StateFlowType};
    // ---- HeaderRead: always emitted to main graph -----------------------
    for pf in parsed_files.iter() {
        for sfp in &pf.state_flow_points {
            if sfp.flow_type == StateFlowType::HeaderRead {
                let source = sfp.enclosing_function.clone();
                let target = format!("header::{}", sfp.type_name);
                edges.emit(source, target, DependencyType::HeaderRead, resolution);
            }
        }
    }
}

/// Write each matched point's tier into its signals, and collect the points
/// that are advisory findings.
fn apply_tiers_and_collect_advisories(
    parsed_files: &mut [ParsedFile],
    best_tier: &std::collections::HashMap<(usize, usize), MatchTier>,
    resolution: &mut StateFlowResolution,
) {
    // ---- Mutate signals + collect advisory points -----------------------
    for (fi, pf) in parsed_files.iter_mut().enumerate() {
        for (pi, sfp) in pf.state_flow_points.iter_mut().enumerate() {
            match best_tier.get(&(fi, pi)) {
                Some(&tier) => apply_match_tier(sfp, tier, &mut resolution.advisory_points),
                None => keep_unmatched_inversion(sfp, &mut resolution.advisory_points),
            }
        }
    }
}

/// Mark a matched point with its tier; keep it as advisory when it is an
/// Inversion point or a Low-tier Evidence match.
fn apply_match_tier(sfp: &mut StateFlowPoint, tier: MatchTier, advisory: &mut Vec<StateFlowPoint>) {
    use crate::models::StateFlowStrategy;
    sfp.signals.matched_to_counterpart = tier != MatchTier::None;
    sfp.signals.match_tier = tier;

    // Advisory collection rules:
    // - Inversion-strategy points with any match
    // - Evidence-strategy points with Low tier
    let is_inversion = sfp.signals.strategy == StateFlowStrategy::Inversion;
    let is_low_evidence =
        sfp.signals.strategy == StateFlowStrategy::Evidence && tier == MatchTier::Low;
    if is_inversion || is_low_evidence {
        advisory.push(sfp.clone());
    }
}

/// Keep an unmatched Inversion point (never a header read) as advisory.
fn keep_unmatched_inversion(sfp: &StateFlowPoint, advisory: &mut Vec<StateFlowPoint>) {
    use crate::models::{StateFlowStrategy, StateFlowType};
    if sfp.signals.strategy == StateFlowStrategy::Inversion
        && sfp.flow_type != StateFlowType::HeaderRead
    {
        // Unmatched Inversion points are still advisory findings.
        advisory.push(sfp.clone());
    }
}

/// Classify an (inject, extract) pair into a match tier.
fn classify_tier<F: Fn(&str, &str) -> bool>(
    inject_fn: &str,
    extract_fn: &str,
    inject_file: &str,
    extract_file: &str,
    reachable: &F,
    import_reaches: &ImportReachability,
) -> MatchTier {
    if reachable(inject_fn, extract_fn) {
        return MatchTier::High;
    }
    if inject_file == extract_file || are_same_module(inject_file, extract_file, import_reaches) {
        return MatchTier::Medium;
    }
    MatchTier::Low
}

/// Two files are "in the same module" when either:
///   (step 1) the extract file transitively imports the inject file, or
///   (step 2) they share a common ancestor directory within <=2 levels
///            above each file.
///
/// The previous heuristic (sole criterion: same immediate parent directory)
/// was too strict for real projects where sibling dirs like
/// `src/middleware/` and `src/routes/` hold collaborating code.
fn are_same_module(
    inject_file: &str,
    extract_file: &str,
    import_reaches: &ImportReachability,
) -> bool {
    // Step 1: import reachability (extract file imports the inject file,
    // transitively). This matches real code: a login handler that imports
    // an auth middleware is unambiguously in the same logical unit.
    if import_reaches.reaches(extract_file, inject_file)
        || import_reaches.reaches(inject_file, extract_file)
    {
        return true;
    }
    // Step 2: common ancestor within <=2 levels above either file.
    common_ancestor_within(inject_file, extract_file, 2)
}

/// True if `a` and `b` share a common ancestor directory such that each file
/// lives no more than `max_depth` levels below that ancestor. A non-empty
/// shared prefix is required (two files at different roots return false).
fn common_ancestor_within(a: &str, b: &str, max_depth: usize) -> bool {
    let norm = |s: &str| -> Vec<String> {
        std::path::Path::new(s)
            .components()
            .filter_map(|c| match c {
                std::path::Component::Normal(os) => Some(os.to_string_lossy().to_string()),
                _ => None,
            })
            .collect()
    };
    let pa = norm(a);
    let pb = norm(b);
    if pa.is_empty() || pb.is_empty() {
        return false;
    }
    // Deepest shared prefix length.
    let mut shared = 0usize;
    while shared < pa.len() && shared < pb.len() && pa[shared] == pb[shared] {
        shared += 1;
    }
    if shared == 0 {
        return false;
    }
    // Each file has (len - 1) directory levels above it within its full path;
    // the file itself is the last component. Depth of the file below the
    // shared-prefix ancestor = (len - shared) where `len - shared` counts
    // directory hops + the filename. We want directory hops only: (len - shared - 1).
    let depth_a = pa.len().saturating_sub(shared).saturating_sub(1);
    let depth_b = pb.len().saturating_sub(shared).saturating_sub(1);
    depth_a <= max_depth && depth_b <= max_depth
}

/// Transitive import reachability between files.
///
/// Built from `Dependency { dep_type: Imports }` edges, where `source` is a
/// file path and `target` is a raw import spec (e.g. "./middleware/auth").
/// We resolve each target best-effort to a known file path by matching the
/// target's tail against file stems, then run a simple DFS reachability.
struct ImportReachability {
    /// Adjacency: file index -> indices of files it imports (directly).
    adj: Vec<Vec<usize>>,
    /// file_path -> index (stable ordering from `file_paths`).
    index: std::collections::HashMap<String, usize>,
    /// Memoised reachable-node set per SOURCE index: one BFS per distinct source
    /// file, then O(1) membership — instead of a fresh BFS + whole-graph `seen`
    /// buffer per (inject, extract) pair.
    reach_cache:
        std::cell::RefCell<std::collections::HashMap<usize, std::collections::HashSet<usize>>>,
    /// Running total of nodes retained across all cached sets, and the explicit
    /// ceiling on it (a multiple of the file count). Once `cached_nodes` reaches
    /// `budget`, further sources are NOT cached — their queries use a bounded
    /// early-exit BFS that retains nothing. Retained memory is thus O(files),
    /// never O(files²).
    cached_nodes: std::cell::Cell<usize>,
    budget: usize,
}

impl ImportReachability {
    /// Bounded early-exit reachability query — retains nothing.
    fn reaches_once(&self, a: usize, b: usize) -> bool {
        let mut seen: std::collections::HashSet<usize> = std::collections::HashSet::new();
        let mut stack: Vec<usize> = self.adj[a].clone();
        while let Some(n) = stack.pop() {
            if n == b {
                return true;
            }
            if seen.insert(n) {
                for &m in &self.adj[n] {
                    if !seen.contains(&m) {
                        stack.push(m);
                    }
                }
            }
        }
        false
    }

    /// Full forward-reachable set from `a` (`a` excluded).
    fn full_reach(&self, a: usize) -> std::collections::HashSet<usize> {
        let mut seen: std::collections::HashSet<usize> = std::collections::HashSet::new();
        let mut stack: Vec<usize> = self.adj[a].clone();
        while let Some(n) = stack.pop() {
            if seen.insert(n) {
                for &m in &self.adj[n] {
                    if !seen.contains(&m) {
                        stack.push(m);
                    }
                }
            }
        }
        seen
    }

    /// Whether file `from` imports file `to`, directly or transitively. Unknown
    /// files reach nothing; a file reaches itself.
    fn reaches(&self, from: &str, to: &str) -> bool {
        let (Some(&a), Some(&b)) = (self.index.get(from), self.index.get(to)) else {
            return false;
        };
        if a == b {
            return true;
        }
        {
            let cache = self.reach_cache.borrow();
            if let Some(set) = cache.get(&a) {
                return set.contains(&b);
            }
        }
        if self.cached_nodes.get() < self.budget {
            let set = self.full_reach(a);
            self.cached_nodes.set(self.cached_nodes.get() + set.len());
            let contains = set.contains(&b);
            self.reach_cache.borrow_mut().insert(a, set);
            contains
        } else {
            // Over the memory budget: bounded on-demand query, nothing retained.
            self.reaches_once(a, b)
        }
    }
}

/// Resolve every `Imports` dependency to a parsed file and build the
/// file-to-file reachability view over the edges that resolved.
fn build_import_reachability(
    parsed_files: &[ParsedFile],
    file_paths: &[String],
    deps: &[Dependency],
    containment_root: &Path,
    // What `file_paths` are relative to; see `ImportResolver::anchor`.
    anchor: &Path,
    ctx: &import_resolver::ResolutionContext,
) -> ImportReachability {
    let mut index: std::collections::HashMap<String, usize> =
        std::collections::HashMap::with_capacity(file_paths.len());
    for (i, fp) in file_paths.iter().enumerate() {
        index.insert(fp.clone(), i);
    }
    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); file_paths.len()];

    let resolver = import_resolver_over(parsed_files, file_paths, containment_root, anchor, ctx);

    for dep in deps {
        if dep.dep_type != crate::models::DependencyType::Imports {
            continue;
        }
        let Some(&src_idx) = index.get(&dep.source) else {
            continue;
        };
        if let Some(tgt_idx) = resolver.resolve(&dep.target, &dep.source) {
            if tgt_idx != src_idx {
                adj[src_idx].push(tgt_idx);
            }
        }
    }
    let budget = reach_cache_budget(file_paths.len());
    ImportReachability {
        adj,
        index,
        reach_cache: std::cell::RefCell::new(std::collections::HashMap::new()),
        cached_nodes: std::cell::Cell::new(0),
        budget,
    }
}

/// Materialize only explicit qualified type exports of this file, under a
/// verified module symbol and tied to an actual, unique type declaration.
/// Different declarations offered under one qualified symbol are ambiguous.
fn verified_qualified_type_exports(
    entities: &[crate::models::Entity],
    links: &language_module::ModuleLinks,
    modules: &[String],
    file: &str,
    case: language_module::ModuleNameCase,
) -> Vec<String> {
    use crate::models::EntityKind;
    use language_module::{module_name_matches, qualified_type_key, qualified_type_parts};
    let mut actual = HashMap::<&str, Option<&crate::models::Entity>>::new();
    for entity in entities.iter().filter(|entity| {
        entity.file_path == file
            && matches!(
                entity.entity_type,
                EntityKind::Class | EntityKind::Struct | EntityKind::Interface
            )
    }) {
        actual
            .entry(&entity.qualified_name)
            .and_modify(|held| *held = None)
            .or_insert(Some(entity));
    }
    let mut offered = std::collections::BTreeMap::<String, Option<&str>>::new();
    for export in &links.exports {
        let Some((module, name)) = qualified_type_parts(&export.symbol) else {
            continue;
        };
        if !modules
            .iter()
            .any(|known| module_name_matches(known, module, case))
        {
            continue;
        }
        let Some(Some(entity)) = actual.get(export.entity.as_str()) else {
            continue;
        };
        if !module_name_matches(&entity.name, name, case) {
            continue;
        }
        let key = qualified_type_key(&export.symbol, case).expect("qualified symbol just checked");
        offered
            .entry(key)
            .and_modify(|held| {
                if *held != Some(export.entity.as_str()) {
                    *held = None;
                }
            })
            .or_insert(Some(export.entity.as_str()));
    }
    offered
        .into_iter()
        .filter_map(|(key, unique)| unique.map(|_| key))
        .collect()
}

/// The same resolution, said in the REPORT's terms: what the source wrote, the
/// file it names when this analysis found one, and which of the three things
/// that failure means when it did not.
///
/// `resolve_dependency_targets` answers for the metric graph, which needs the
/// target REPLACED by a file path to join on. A report needs both halves — the
/// specifier as written and what became of it — and used to publish only the
/// first: `express`, `@app/db` and `./near` came back as the same shape, and a
/// reader could not tell a package this analysis declines to follow from an
/// alias nothing answered to from an edge the engine had already resolved and
/// discarded.
pub fn classify_dependency_targets(
    parsed_files: &[ParsedFile],
    file_paths: &[String],
    deps: &[crate::models::Dependency],
    containment_root: &Path,
    anchor: &Path,
    ctx: &import_resolver::ResolutionContext,
) -> Vec<crate::models::Dependency> {
    use crate::models::DependencyType;

    let resolver = import_resolver_over(parsed_files, file_paths, containment_root, anchor, ctx);
    // Index only actual authored Imports of languages that request bare-type
    // lookup. Most analyses pay no per-dependency allocation for this table.
    let mut imports_by_source = HashMap::<&str, Vec<&str>>::new();
    if parsed_files.iter().any(|file| matches!(file.language, Language::External(module) if module.module().imported_type_references())) {
        for dep in deps.iter().filter(|dep| dep.dep_type == DependencyType::Imports) {
            if matches!(resolver.file_language.get(dep.source.as_str()), Some(Language::External(module)) if module.module().imported_type_references()) {
                imports_by_source.entry(&dep.source).or_default().push(&dep.target);
            }
        }
    }

    deps.iter()
        .map(|dep| {
            let mut out = dep.clone();
            // Opted-in external qualified inheritance references use the
            // same declared-module index, but remain report-only hierarchy
            // edges. Never overwrite an adapter's existing classification.
            if dep.dep_type == DependencyType::Extends && dep.resolution.is_none() {
                let imports = dep
                    .source
                    .split_once("::")
                    .and_then(|(file, _)| imports_by_source.get(file))
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                if let Some((index, resolution)) = resolver.classify_type_reference(
                    &dep.target,
                    &dep.source,
                    parsed_files,
                    imports,
                ) {
                    out.resolved_target = index.map(|idx| file_paths[idx].clone());
                    out.resolution = Some(resolution);
                }
                return out;
            }
            // Other non-import edges retain their authored target and status.
            if dep.dep_type != DependencyType::Imports {
                return out;
            }
            let (index, resolution) = resolver.classify(&dep.target, &dep.source);
            out.resolved_target = index.map(|idx| file_paths[idx].clone());
            out.resolution = Some(resolution);
            out
        })
        .collect()
}

/// Resolve first-party `Imports` dependency targets to canonical file paths so
/// the dependency graph joins on real files — mutual imports form SCC cycles and
/// fan counts reflect real coupling, instead of splitting each file from the raw
/// specifier it imports (which never matched the imported file's node).
/// Unresolved (third-party) imports keep their raw specifier: external leaf
/// nodes that create no false internal cycle. Non-import deps pass through
/// unchanged. Used ONLY for the metric/cycle graph; the report keeps the
/// original specifiers for provenance.
pub fn resolve_dependency_targets(
    parsed_files: &[ParsedFile],
    file_paths: &[String],
    deps: &[crate::models::Dependency],
    containment_root: &Path,
    // What `file_paths` are relative to; see `ImportResolver::anchor`.
    anchor: &Path,
    ctx: &import_resolver::ResolutionContext,
) -> Vec<crate::models::Dependency> {
    let resolver = import_resolver_over(parsed_files, file_paths, containment_root, anchor, ctx);

    // A CONFIGURATION DECISION FOR EVERY DIRECTORY THAT HAS ONE TO MAKE, not
    // only for the ones an import happened to ask about.
    //
    // The report's evidence has to be checkable without trusting it: a verifier
    // derives which directories must carry a decision from the source files the
    // report says it read, and refuses a report that is missing one. That only
    // works if the engine records one for every such directory — the file with
    // no imports at all never asks, and its directory is exactly where a new
    // `tsconfig.json` would land unnoticed. One memoized walk per directory:
    // two `stat`s the first time, nothing after.
    //
    // This runs in BOTH query plans, because a fragility report is verified the
    // same way a full one is.
    for pf in parsed_files {
        if import_resolver::is_config_governed(pf.language) {
            resolver.ensure_selection(&pf.file_path);
        }
        // And a `go.mod` decision for every directory of Go source, for the
        // same reason: a `go.mod` dropped into one re-points every import
        // under it.
        if pf.language == Language::Go {
            resolver.ensure_module_selection(&pf.file_path);
        }
        // And a `composer.json` one for every directory of PHP source: one
        // dropped into it re-points every class name its files write.
        if pf.language == Language::Php {
            resolver.ensure_composer_selection(&pf.file_path);
        }
    }

    deps.iter()
        .map(|dep| {
            if dep.dep_type != crate::models::DependencyType::Imports {
                return dep.clone();
            }
            match resolver.resolve(&dep.target, &dep.source) {
                Some(idx) => crate::models::Dependency {
                    target: file_paths[idx].clone(),
                    ..dep.clone()
                },
                None => dep.clone(),
            }
        })
        .collect()
}

/// Whether a C parse tree contains a MEMBER FUNCTION — a function declaration
/// directly inside a struct/union body. That construct is valid C++ and invalid
/// C, so its presence settles an ambiguous `.h` even when no C++ keyword
/// appears (`union U { void store(); };`).
///
/// Distinguished from a C **function pointer** member, which is legitimate C
/// and must NOT trigger a re-parse. The grammar separates them cleanly:
///
/// ```text
/// void store();      field_declaration > function_declarator > field_identifier
/// void (*cb)(int);   field_declaration > function_declarator > parenthesized_declarator
/// ```
///
/// So the signal is a `function_declarator` whose own declarator is a BARE
/// `field_identifier`.
fn c_tree_has_member_function(root: tree_sitter::Node) -> bool {
    let mut found = false;
    walk_tree(root, &mut |n| {
        if found || n.kind() != "field_declaration" {
            return;
        }
        let Some(decl) = n.child_by_field_name("declarator") else {
            return;
        };
        if decl.kind() != "function_declarator" {
            return;
        }
        if decl
            .child_by_field_name("declarator")
            .is_some_and(|d| d.kind() == "field_identifier")
        {
            found = true;
        }
    });
    found
}

/// Re-parse an ambiguous `.h` with the C++ grammar. Returns `None` when the
/// parse is aborted (cancellation) or the grammar cannot be set — the caller
/// then keeps the C tree.
fn reparse_as_cpp(
    source_bytes: &[u8],
    cancel: Option<&crate::cancel::CancellationToken>,
) -> Option<tree_sitter::Tree> {
    let mut parser = tree_sitter::Parser::new();
    parser.set_language(Language::Cpp.grammar()).ok()?;
    parse_cancellable(&mut parser, source_bytes, cancel)
}

/// Whether a `.h` header is C++ rather than C, decided from its CONTENT.
///
/// Looks for constructs that are **not valid C**, so a genuine C header is
/// never misrouted: `class`/`namespace`/`template`/`public:` style declarations
/// and the `::` scope operator. Each keyword is matched on word boundaries and
/// must be followed by what the construct actually requires (`class Foo`, not
/// the word "class" inside a comment or an identifier like `class_id`).
///
/// Deliberately conservative: an ambiguous header stays C. Getting this wrong
/// in the C→C++ direction would run C code through the C++ extractors; in the
/// C++→C direction it produces the broken entities this check exists to avoid.
fn looks_like_cpp_header(source_bytes: &[u8]) -> bool {
    let Ok(src) = std::str::from_utf8(source_bytes) else {
        return false;
    };
    // `::` is C++-only (C has no scope operator) and appears in any header that
    // references a qualified name.
    if src.contains("::") {
        return true;
    }
    // Keyword followed by an identifier start / the construct's own punctuation.
    for (kw, next_ok) in CPP_HEADER_KEYWORDS {
        if cpp_construct_follows_keyword(src, kw, *next_ok) {
            return true;
        }
    }
    false
}

/// What must follow a C++ keyword for it to be that construct rather than a
/// coincidental identifier prefix.
type FollowedBy = fn(char) -> bool;

/// The C++-only keywords [`looks_like_cpp_header`] looks for, each with what
/// has to follow it.
const CPP_HEADER_KEYWORDS: &[(&str, FollowedBy)] = &[
    ("class", starts_identifier),
    ("namespace", starts_identifier),
    ("template", opens_template_parameters),
    ("public", is_access_colon),
    ("private", is_access_colon),
    ("protected", is_access_colon),
    ("virtual", starts_identifier),
    ("operator", is_not_identifier_char),
];

/// A letter or `_`: the start of the name after `class`, `namespace`, `virtual`.
fn starts_identifier(c: char) -> bool {
    c.is_alphabetic() || c == '_'
}

/// The `<` after `template`.
fn opens_template_parameters(c: char) -> bool {
    c == '<'
}

/// The `:` after an access specifier.
fn is_access_colon(c: char) -> bool {
    c == ':'
}

/// A letter, digit or `_`: a character that continues an identifier.
fn is_identifier_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Anything that does not continue an identifier: the operator symbol after
/// `operator`.
fn is_not_identifier_char(c: char) -> bool {
    !c.is_alphanumeric() && c != '_'
}

/// Whether `kw` occurs in `src` as a whole word followed by what `next_ok`
/// accepts.
fn cpp_construct_follows_keyword(src: &str, kw: &str, next_ok: FollowedBy) -> bool {
    let mut from = 0usize;
    while let Some(rel) = src[from..].find(kw) {
        let at = from + rel;
        let rest = &src[at + kw.len()..];
        // The keyword must stand alone: an identifier that merely STARTS
        // with it (`class_id`, `template_index`, `publicity`) is not a
        // keyword, so both edges must be word boundaries.
        let before_ok = at == 0
            || !src[..at]
                .chars()
                .next_back()
                .is_some_and(is_identifier_char);
        let boundary_ok = !rest.chars().next().is_some_and(is_identifier_char);
        // Past the boundary, the construct's own punctuation/identifier.
        let after = rest.chars().find(|c| !c.is_whitespace());
        if before_ok && boundary_ok && after.is_some_and(next_ok) {
            return true;
        }
        from = at + kw.len();
    }
    false
}

/// Post-parse C++ ownership resolution, across the WHOLE workspace.
///
/// A qualified out-of-line definition — `void Foo::bar() {}` — is a METHOD when
/// `Foo` is a class/struct/union and a FREE FUNCTION when `Foo` is a namespace.
/// tree-sitter cannot tell them apart (it labels both qualifiers
/// `namespace_identifier`), and the declaration that settles it almost always
/// lives in a HEADER — a different file. A single-file heuristic therefore gets
/// one of the two mirrored cases wrong whichever default it picks:
/// `void Widget::render(){}` (class in `widget.h`) and
/// `void utils::helper(){}` (namespace in `utils.h`) are indistinguishable
/// within the .cpp.
///
/// So resolve it where the information actually is. muundo parses the headers
/// too: this pass builds a workspace-wide table of fully-qualified scope
/// declarations (`a::b::C` → Type, `a::b` → Namespace) from every parsed C++
/// file, then re-examines each qualified definition and UPGRADES it to `Method`
/// only when the qualifier provably names a type.
///
/// Conservative by construction: extraction leaves qualified definitions as
/// `Function`, and an unresolved qualifier (declaration outside the analyzed
/// tree, e.g. a third-party header) STAYS `Function` rather than asserting an
/// ownership relation nothing in the workspace supports. Identity is unaffected
/// either way — `qualified_name` keeps the qualifier in both cases.
pub fn resolve_cpp_method_ownership(parsed_files: &mut [ParsedFile]) {
    // 1. Workspace scope table. A name declared BOTH as a type and a namespace
    //    somewhere is ambiguous; `Type` wins because only a type can own the
    //    member we are classifying (a namespace qualifier would leave the
    //    definition a free function, which is already the default).
    let has_cpp = parsed_files.iter().any(|pf| pf.language == Language::Cpp);
    if !has_cpp {
        return;
    }
    let table = cpp_workspace_scope_table(parsed_files);
    // NOTE: `.h` headers need no special handling here. `parse_file_contained`
    // routes a C++ `.h` to the C++ grammar from its CONTENT (see
    // `looks_like_cpp_header`), so its declarations arrive through the loop
    // above like any other C++ file.
    if table.is_empty() {
        return;
    }

    // 2. Re-examine each C++ file's qualified definitions and upgrade the ones
    //    whose qualifier resolves to a type.
    for pf in parsed_files.iter_mut() {
        if pf.language != Language::Cpp {
            continue;
        }
        let owned = cpp_type_owned_definitions(pf, &table);
        if owned.is_empty() {
            continue;
        }
        upgrade_owned_functions_to_methods(&mut pf.entities, &owned);
    }
}

/// Every C++ scope declared anywhere in the workspace, by fully-qualified name.
/// A name declared both as a type and as a namespace is recorded as a type.
fn cpp_workspace_scope_table(parsed_files: &[ParsedFile]) -> HashMap<String, cpp::CppScopeKind> {
    let mut table: HashMap<String, cpp::CppScopeKind> = HashMap::new();
    // Scope declarations were pre-materialized per file in the parse worker
    // (`facts.cpp_scope_declarations`) so this pass no longer walks the tree.
    for pf in parsed_files.iter() {
        if pf.language == Language::Cpp {
            for (fq, kind) in &pf.facts.cpp_scope_declarations {
                table
                    .entry(fq.clone())
                    .and_modify(|k| {
                        if *kind == cpp::CppScopeKind::Type {
                            *k = cpp::CppScopeKind::Type;
                        }
                    })
                    .or_insert(*kind);
            }
        }
    }
    table
}

/// Qualified name of every definition in `pf` whose qualifier resolves to a
/// type in the workspace scope table.
fn cpp_type_owned_definitions(
    pf: &ParsedFile,
    table: &HashMap<String, cpp::CppScopeKind>,
) -> std::collections::HashSet<String> {
    // Qualified name of every definition proven to be type-owned. Sites were
    // pre-materialized per file in the parse worker.
    let mut owned: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (qualified_name, lexical_scope, qualifier) in &pf.facts.cpp_qualified_sites {
        if cpp::resolve_cpp_qualifier(lexical_scope.as_deref(), qualifier, table)
            == Some(cpp::CppScopeKind::Type)
        {
            owned.insert(qualified_name.clone());
        }
    }
    owned
}

/// Re-label as `Method` each `Function` entity whose name is in `owned`.
fn upgrade_owned_functions_to_methods(
    entities: &mut [Entity],
    owned: &std::collections::HashSet<String>,
) {
    use crate::models::EntityKind;
    for e in entities.iter_mut() {
        // A LAMBDA IS A METHOD WHERE ITS DEFINER IS ONE: in an out-of-line
        // `void Foo::bar() { auto f = [this] { … }; }` the lambda is
        // `Foo::bar::<closure#1>`, and its `this` is the `Foo` `bar` was
        // called on.
        let definer = if crate::synthetic::is_anonymous_name(&e.name) {
            crate::synthetic::named_definer(&e.qualified_name)
        } else {
            &e.qualified_name
        };
        if e.entity_type == EntityKind::Function && owned.contains(definer) {
            e.entity_type = EntityKind::Method;
        }
    }
}

/// Per-file set of request-shaped TypeScript interface names that reach a file
/// ONLY through its imports (resolved via `ImportResolver`) — i.e. the names
/// the initial per-file extraction could NOT have known. A file's own
/// declarations are deliberately excluded: `extract_state_flow_evidence`
/// already discovers those (`local_shaped`), so listing them here would force
/// a redundant state-flow rerun for files whose imports add nothing new.
/// Replaces a workspace-global name set, which let an unrelated
/// `interface Request` in one package contaminate a handler in another package
/// that merely shares the name. Only files whose imports contribute genuinely
/// new names appear in the map — everyone else skips the rerun.
pub fn scoped_request_shaped_interfaces(
    parsed_files: &[ParsedFile],
    containment_root: &Path,
    // What `pf.file_path` values are relative to; see `ImportResolver::anchor`.
    anchor: &Path,
    ctx: &import_resolver::ResolutionContext,
) -> std::collections::HashMap<String, std::collections::HashSet<String>> {
    use std::collections::{HashMap, HashSet};
    // Request-shaped names DECLARED per file.
    let own = request_shaped_interfaces_per_file(parsed_files);
    if own.is_empty() {
        return HashMap::new();
    }

    let file_paths: Vec<String> = parsed_files.iter().map(|pf| pf.file_path.clone()).collect();
    let resolver = import_resolver_over(parsed_files, &file_paths, containment_root, anchor, ctx);

    // Per-file imported symbols (keyed by module specifier) + per-file default
    // export name — so promotion fires only for the SPECIFIC symbol a file
    // imports, under the LOCAL name it annotates with.
    let (imported, default_export) = ts_imports_and_default_exports(parsed_files);
    let exports = RequestShapedExports {
        own: &own,
        default_export: &default_export,
    };

    let mut scoped: HashMap<String, HashSet<String>> = HashMap::new();
    for pf in parsed_files {
        if !pf.language.is_typescript_family() {
            continue;
        }
        // Collect only names IMPORTED from other files. A file's OWN
        // declarations are already covered by the initial extraction's
        // `local_shaped` fallback, so including them here would (a) be
        // redundant in the classifier's OR and (b) force a state-flow RERUN
        // for every file that merely declares a request-shaped interface —
        // even when the scoped imports add nothing new.
        let mut set = imported_request_shaped_names(
            pf,
            &resolver,
            &file_paths,
            imported.get(&pf.file_path),
            &exports,
        );
        // Drop names the file ALSO declares locally (an imported alias that
        // collides with an own declaration adds nothing beyond `local_shaped`).
        if let Some(own_set) = own.get(&pf.file_path) {
            set.retain(|n| !own_set.contains(n));
        }
        // Only files whose imports contribute genuinely NEW request-shaped
        // names get an entry — everyone else skips the state-flow rerun.
        if !set.is_empty() {
            scoped.insert(pf.file_path.clone(), set);
        }
    }
    scoped
}

/// An import resolver over the parsed files: each file's language, and the
/// source of the Rust files, the only language whose resolver reads source.
fn import_resolver_over<'a>(
    parsed_files: &'a [ParsedFile],
    file_paths: &'a [String],
    containment_root: &Path,
    anchor: &Path,
    ctx: &'a import_resolver::ResolutionContext,
) -> import_resolver::ImportResolver<'a> {
    let mut file_language: HashMap<&str, Language> = HashMap::with_capacity(parsed_files.len());
    let mut file_source: HashMap<&str, &str> = HashMap::with_capacity(parsed_files.len());
    for pf in parsed_files {
        file_language.insert(pf.file_path.as_str(), pf.language);
        // Only the Rust resolver reads source; gate the allocation.
        if matches!(pf.language, Language::Rust) {
            file_source.insert(pf.file_path.as_str(), pf.source_text.as_str());
        }
    }
    import_resolver::ImportResolver::new(
        file_paths,
        file_language,
        file_source,
        containment_root.to_path_buf(),
        anchor.to_path_buf(),
        ctx,
    )
    .with_packages(&declared_packages(parsed_files))
    .with_top_level(&kotlin_top_level(parsed_files))
    .with_declared_modules(parsed_files)
}

/// The package or namespace each Java, Kotlin and C# file declares.
///
/// Every resolver built over the tree is given it. The call resolver once
/// was not: a Kotlin import its rule could not follow was `unresolved` in the
/// dependency report and `outside` on the call it placed — the one claim
/// muundo makes only on evidence, made here on none.
pub fn declared_packages(parsed_files: &[ParsedFile]) -> HashMap<&str, &str> {
    parsed_files
        .iter()
        .filter(|pf| {
            matches!(
                pf.language,
                Language::Java | Language::Kotlin | Language::CSharp | Language::Php
            )
        })
        .filter_map(|pf| Some((pf.file_path.as_str(), pf.facts.file_package.as_deref()?)))
        .collect()
}

/// What each Kotlin file declares at its top level, as `package.Name` — the
/// spelling an import of it writes.
pub fn kotlin_top_level(parsed_files: &[ParsedFile]) -> HashMap<&str, Vec<String>> {
    parsed_files
        .iter()
        .filter(|pf| !pf.facts.top_level.is_empty())
        .map(|pf| {
            let package = pf.facts.file_package.as_deref().unwrap_or_default();
            let names = pf
                .facts
                .top_level
                .iter()
                .map(|name| {
                    if package.is_empty() {
                        name.clone()
                    } else {
                        format!("{package}.{name}")
                    }
                })
                .collect();
            (pf.file_path.as_str(), names)
        })
        .collect()
}

/// Request-shaped interface names each TypeScript file declares, for the
/// files that declare any.
fn request_shaped_interfaces_per_file(
    parsed_files: &[ParsedFile],
) -> HashMap<String, std::collections::HashSet<String>> {
    let mut own: HashMap<String, std::collections::HashSet<String>> = HashMap::new();
    for pf in parsed_files {
        if pf.language.is_typescript_family() {
            let shaped = typescript::collect_request_shaped_interfaces(&pf.tree, &pf.source_text);
            if !shaped.is_empty() {
                own.insert(pf.file_path.clone(), shaped);
            }
        }
    }
    own
}

/// Per TypeScript file: its imported symbols keyed by module specifier.
type ImportsByFile = HashMap<String, HashMap<String, typescript::ModuleImports>>;

/// Every TypeScript file's imported symbols and default-export name.
fn ts_imports_and_default_exports(
    parsed_files: &[ParsedFile],
) -> (ImportsByFile, HashMap<String, String>) {
    let mut imported: ImportsByFile = HashMap::new();
    let mut default_export: HashMap<String, String> = HashMap::new();
    for pf in parsed_files {
        if pf.language.is_typescript_family() {
            let syms = typescript::collect_imported_symbols(&pf.tree, &pf.source_text);
            if !syms.is_empty() {
                imported.insert(pf.file_path.clone(), syms);
            }
            if let Some(d) = typescript::default_export_name(&pf.tree, &pf.source_text) {
                default_export.insert(pf.file_path.clone(), d);
            }
        }
    }
    (imported, default_export)
}

/// What each file exports that an importer may promote: its request-shaped
/// declarations and its default-export name.
struct RequestShapedExports<'x> {
    own: &'x HashMap<String, std::collections::HashSet<String>>,
    default_export: &'x HashMap<String, String>,
}

/// The request-shaped names `pf` receives through its imports, under the local
/// names it uses for them.
fn imported_request_shaped_names(
    pf: &ParsedFile,
    resolver: &import_resolver::ImportResolver<'_>,
    file_paths: &[String],
    file_imports: Option<&HashMap<String, typescript::ModuleImports>>,
    exports: &RequestShapedExports<'_>,
) -> std::collections::HashSet<String> {
    let mut set: std::collections::HashSet<String> = std::collections::HashSet::new();
    for dep in &pf.dependencies {
        if dep.dep_type != crate::models::DependencyType::Imports {
            continue;
        }
        let Some(idx) = resolver.resolve(&dep.target, &pf.file_path) else {
            continue;
        };
        let target_path = &file_paths[idx];
        let Some(exported) = exports.own.get(target_path) else {
            continue;
        };
        let Some(mi) = file_imports.and_then(|fi| fi.get(&dep.target)) else {
            continue;
        };
        promote_imported_names(
            mi,
            exported,
            exports.default_export.get(target_path),
            &mut set,
        );
    }
    set
}

/// Add to `set` the local names under which one import brings in the target's
/// request-shaped `exported` names.
fn promote_imported_names(
    mi: &typescript::ModuleImports,
    exported: &std::collections::HashSet<String>,
    target_default_export: Option<&String>,
    set: &mut std::collections::HashSet<String>,
) {
    // Namespace (`import * as ns`): annotations are `ns.<Exported>` and
    // the matcher strips `ns.`, so the EXPORTED names match — add them all.
    if mi.namespace {
        set.extend(exported.iter().cloned());
    }
    // Named: promote under the LOCAL binding (the name this file annotates
    // with) when its EXPORTED counterpart is request-shaped in the target.
    for (exp, local) in &mi.named {
        if exported.contains(exp) {
            set.insert(local.clone());
        }
    }
    // Default: when the target default-exports a request-shaped interface,
    // promote it under this file's default-import binding.
    if let Some(local) = &mi.default_local {
        if target_default_export.is_some_and(|d| exported.contains(d)) {
            set.insert(local.clone());
        }
    }
}

// The raw-suffix `resolve_import_target` was replaced by
// `parser::import_resolver::ImportResolver`. See that module for the
// per-language strategy (TS path aliases, index.ts fallback, Python
// packages incl. PEP 420, Rust `pub use` chaining, and ambiguity handling).

/// The type a method is declared ON, for a language that spells it as a
/// receiver parameter rather than as an enclosing block — which is Go.
///
/// `func (s *Service) Do()` belongs to `Service`, and `func (s *Stack[T]) Push()`
/// to `Stack`. ONE implementation, because the entity extractor and the
/// call-edge caller both need it and had only one between them: entities were
/// `file.go::Service::Do` while the calls inside them were attributed to
/// `file.go::Do`, so 108 edges in one real file named a caller that was not an
/// entity. Fan-out, the reachable set and every hotspot score are computed over
/// that join.
pub(crate) fn receiver_scope_name<'a>(node: tree_sitter::Node, source: &'a str) -> Option<&'a str> {
    let receiver = node.child_by_field_name("receiver")?;
    let mut cursor = receiver.walk();
    for child in receiver.children(&mut cursor) {
        if child.kind() != "parameter_declaration" {
            continue;
        }
        let Some(ty) = child.child_by_field_name("type") else {
            continue;
        };
        let text = node_text(ty, source).trim_start_matches('*');
        // A generic receiver names its type, not the instantiation.
        let text = text.split('[').next().unwrap_or(text).trim();
        if !text.is_empty() {
            return Some(text);
        }
    }
    None
}

/// Is this a C++ `inline namespace v12 { … }`?
///
/// Its members are members of the namespace around it: `fmt::format` is the
/// `format` fmt declares in `namespace fmt { inline namespace v12 {`. Named
/// in the scope, every call written `fmt::…` reached nothing.
pub(crate) fn an_inline_namespace(node: tree_sitter::Node) -> bool {
    node.kind() == "namespace_definition" && node.child(0).is_some_and(|c| c.kind() == "inline")
}

/// The name a node contributes to a scope chain, whatever the language spells
/// it as.
///
/// THE ONE RULE, because three copies of it disagreed: `find_enclosing_scope`
/// walking parents, `find_enclosing_function_qualified` naming a caller, and
/// `ScopeTracker` doing the same in one pass for five languages. A shape added
/// to one was missing from the others, and the symptom is a call edge whose
/// caller is not an entity — the join that fan counts, hotspot scores and the
/// reachable set are all computed over.
fn scope_contribution<'a>(
    node: tree_sitter::Node,
    source: &'a str,
    name_field: &str,
) -> Option<Cow<'a, str>> {
    if an_inline_namespace(node) {
        return None;
    }
    if let Some(name_node) = node.child_by_field_name(name_field) {
        return Some(Cow::Borrowed(node_text(name_node, source)));
    }
    // A RUST `impl` BLOCK HAS NO `name` FIELD — its subject is under `type`.
    // Matched by kind rather than by trying `type` on anything unnamed: a C or
    // C++ `function_definition` is also a scope kind, and its `type` field is
    // the RETURN type, which would make `int` a scope.
    if node.kind() == "impl_item" {
        let implemented = node.child_by_field_name("type")?;
        let named = impl_scope_name(node_text(implemented, source))?;
        // AN `impl` FOR `&T` IS NOT AN `impl` FOR `T`. `impl Default for
        // &'_ StyledStr` was filed under `StyledStr`, which also derives
        // `Default`: `StyledStr::default()` then found that method and not the
        // derive. The scope is the type implemented, `&StyledStr`, which no
        // call on a `StyledStr` reaches.
        return Some(match implemented.kind() {
            "reference_type" => Cow::Owned(format!("&{named}")),
            _ => Cow::Borrowed(named),
        });
    }
    // A KOTLIN CONSTRUCTOR HAS NO NAME EITHER — it is the class's. Java and C#
    // write the name out and get one for free; Kotlin writes `constructor(…)`,
    // so without this the delegation call inside it was attributed to the file
    // and could not be resolved to anything.
    if node.kind() == "secondary_constructor" {
        return enclosing_named(node, &["class_declaration", "object_declaration"])
            .and_then(|class| class.child_by_field_name("name"))
            .map(|name| Cow::Borrowed(node_text(name, source)));
    }
    // A named arrow/function expression (`const f = () => …`) — the same
    // binding-context name call-edge attribution uses, so the chain stays
    // consistent with the caller and entity keys.
    expression_callable_name(node, source)
}

/// `InstanceType<typeof App>` → `App`, and nothing else.
///
/// The check is on the utility type's own name: every other `generic_type` is a
/// container whose first argument is what it holds, which the wrapper walk
/// already answers correctly.
fn the_instance_a_class_yields(node: tree_sitter::Node, source: &str) -> Option<String> {
    let name = node.child_by_field_name("name")?;
    if node_text(name, source).trim() != "InstanceType" {
        return None;
    }
    let query = first_of_kind(node.child_by_field_name("type_arguments")?, &["type_query"])?;
    let mut walk = query.walk();
    let named = node_text(query.named_children(&mut walk).next()?, source).trim();
    (!named.is_empty()).then(|| named.to_string())
}

/// What Python's `Optional[X]` and `Union[…]` hold: `Some(X's name)` for
/// `Optional[X]` and for a union of one type and `None`, `Some(None)` for a
/// union of several real types — no single type, and no answer read off one
/// — and `None` when the generic is neither. Read as its outer name, a
/// receiver written `Optional[Dict[str, Any]]` was an `Optional`, which the
/// tree declares nothing of, and every call on a tree type wrapped in one left.
fn what_an_optional_holds(node: tree_sitter::Node, source: &str) -> Option<Option<String>> {
    let mut walk = node.walk();
    let children: Vec<tree_sitter::Node> = node.named_children(&mut walk).collect();
    let name = node_text(*children.first()?, source).trim();
    let name = name.rsplit('.').next().unwrap_or(name);
    if !matches!(name, "Optional" | "Union") {
        return None;
    }
    let parameters = children.iter().find(|c| c.kind() == "type_parameter")?;
    let mut cursor = parameters.walk();
    let members: Vec<tree_sitter::Node> = parameters.named_children(&mut cursor).collect();
    Some(the_one_type_of_a_python_union(&members, source))
}

/// The members of `A | B | None`, flattened.
fn union_members<'t>(node: tree_sitter::Node<'t>) -> Vec<tree_sitter::Node<'t>> {
    let mut out = Vec::new();
    let mut pending = vec![node];
    while let Some(current) = pending.pop() {
        let operator = current.child_by_field_name("operator");
        if current.kind() == "binary_operator" && operator.is_some() {
            pending.extend(current.child_by_field_name("right"));
            pending.extend(current.child_by_field_name("left"));
        } else {
            out.push(current);
        }
    }
    out
}

/// The one type among union members that are not `None`; nothing when there
/// are several.
fn the_one_type_of_a_python_union(members: &[tree_sitter::Node], source: &str) -> Option<String> {
    let real: Vec<tree_sitter::Node> = members
        .iter()
        .copied()
        .filter(|m| !matches!(node_text(*m, source).trim(), "None" | "type(None)"))
        .collect();
    // `key: Key | str | None`: a method called on it is `Key`'s, the one
    // member a built-in scalar is not.
    let classes: Vec<tree_sitter::Node> = real
        .iter()
        .copied()
        .filter(|m| {
            !matches!(
                node_text(*m, source).trim(),
                "str" | "int" | "float" | "bool" | "bytes"
            )
        })
        .collect();
    match (real.as_slice(), classes.as_slice()) {
        ([only], _) | (_, [only]) => bare_type_name(*only, source),
        _ => None,
    }
}

/// The one type a union names, when every other member is `null` or `undefined`.
fn the_only_type_in_a_union(node: tree_sitter::Node, source: &str) -> Option<String> {
    let mut walk = node.walk();
    let mut real = node
        .named_children(&mut walk)
        .filter(|c| !matches!(node_text(*c, source).trim(), "null" | "undefined"));
    let only = real.next()?;
    if real.next().is_some() {
        return None;
    }
    bare_type_name(only, source)
}

/// The bare type name, keeping an ARRAY's brackets: `byte[] data` holds a
/// `byte[]`, which `WriteValue(byte value)` does not take and
/// `WriteValue(byte[] value)` does. Every rule that reads a receiver's type
/// strips the brackets again; only the overload pass sees them.
pub(crate) fn written_type_name(node: tree_sitter::Node, source: &str) -> Option<String> {
    let named = bare_type_name(node, source)?;
    let nullable = node.kind() == "nullable_type";
    let array = matches!(node.kind(), "array_type")
        || (nullable
            && node
                .named_child(0)
                .is_some_and(|inner| inner.kind() == "array_type"));
    // `decimal? value` HOLDS A NULLABLE, which `WriteValue(decimal)` does
    // not take; the mark stays for the overload pass, and the rules that
    // read a receiver's type strip it.
    Some(format!(
        "{named}{}{}",
        if array { "[]" } else { "" },
        if nullable { "?" } else { "" }
    ))
}

/// The name a type expression calls its own, whatever the language wraps it in.
///
/// `: Writer` (an annotation), `&mut Bar` (a reference), `Vec<Baz>` (a
/// generic, which keeps its OUTER name because the methods are `Vec`'s),
/// `std::path::PathBuf` and `System.Text.Builder` (a path, which keeps its
/// last segment). `None` where no type is written at all, which is the answer
/// that keeps `var x = f()` honest.
pub(crate) fn bare_type_name(node: tree_sitter::Node, source: &str) -> Option<String> {
    const WRAPPERS: &[&str] = &[
        // Python's annotation node is called exactly `type`, and holds the
        // name: `ctx: Context` is `(type (identifier))`.
        "type",
        "type_annotation",
        "reference_type",
        "generic_type",
        "nullable_type",
        "user_type",
        "scoped_type_identifier",
        "qualified_type",
        // C++'s `internal::WorkingMemory` in a parameter or a local: the
        // grammar's other spelling of a qualified type.
        "qualified_identifier",
        "type_arguments",
        "constrained_type",
        "pointer_type",
        // C++'s `buffer<char_type>`. Every other language's generic wrapper was
        // here and this one was not, so a field or a parameter written with a
        // template type had no recorded type at all — and in C++ that is most of
        // them. 531 of fmt's misses are a call on such a receiver.
        "template_type",
        // Go's `[]*Command`, `[3]T`, `chan T` and `...T`: a collection names
        // its element, which is what a call on one of its elements reaches.
        "slice_type",
        "array_type",
        "channel_type",
        "variadic_type",
        // C#'s `Func<object>` and `List<Foo>`: `generic_name` is that
        // grammar's generic, and a field written with one had no type.
        "generic_name",
        // C#'s `Helpers.OrderedDictionary<K, V>`: a path, whose type is its
        // last segment.
        "qualified_name",
    ];
    const NAMES: &[&str] = &[
        "type_identifier",
        "identifier",
        "simple_identifier",
        "primitive_type",
        "predefined_type",
    ];
    let kind = node.kind();
    if NAMES.contains(&kind) {
        let text = node_text(node, source).trim();
        return text
            .rsplit(['.', ':'])
            .next()
            .filter(|t| !t.is_empty())
            .map(str::to_string);
    }
    if let Some(answer) = a_type_form_of_its_own(node, source) {
        return answer;
    }
    if !WRAPPERS.contains(&kind) {
        return None;
    }
    let mut cursor = node.walk();
    let children: Vec<tree_sitter::Node> = node.named_children(&mut cursor).collect();
    // `CodeBlock.Builder` IS A `Builder`: Kotlin's `user_type` and Java's
    // `scoped_type_identifier` write the path as a row of names, and the
    // type is the last of them, not the first.
    if kind == "qualified_name" {
        return children
            .last()
            .and_then(|last| bare_type_name(*last, source));
    }
    if matches!(kind, "user_type" | "scoped_type_identifier") {
        if let Some(last) = children.iter().rev().find(|c| NAMES.contains(&c.kind())) {
            return bare_type_name(*last, source);
        }
    }
    children.iter().find_map(|c| bare_type_name(*c, source))
}

/// The Python annotation forms whose class is not their outer node's: a
/// path through a module, `nodes.Expr`; `t.Optional["BaseLoader"]`; a
/// forward reference in quotes, `"Environment"`. Only directly under a
/// Python `type` node.
fn a_python_type_form(node: tree_sitter::Node, source: &str) -> Option<Option<String>> {
    if !node.up().is_some_and(|p| p.kind() == "type") {
        return None;
    }
    match node.kind() {
        // `node: nodes.Expr` NAMES A CLASS THROUGH ITS MODULE: the class is
        // the last name of the path.
        "attribute" => Some(
            node.child_by_field_name("attribute")
                .map(|leaf| node_text(leaf, source).to_string()),
        ),
        // `t.Optional["BaseLoader"]` IS A `BaseLoader` OR NOTHING.
        "subscript" => {
            let optional = node
                .child_by_field_name("value")
                .is_some_and(|v| node_text(v, source).rsplit('.').next() == Some("Optional"));
            Some(
                node.child_by_field_name("subscript")
                    .filter(|_| optional)
                    .and_then(|inner| python_class_written(inner, source)),
            )
        }
        // `environment: "Environment"`, the import sitting under
        // `if t.TYPE_CHECKING:`.
        "string" => Some(python_class_written(node, source)),
        _ => None,
    }
}

/// The class one Python type expression names: `BaseLoader`, `"BaseLoader"`
/// or `loaders.BaseLoader`; `None` for anything else.
fn python_class_written(node: tree_sitter::Node, source: &str) -> Option<String> {
    let text = node_text(node, source)
        .trim()
        .trim_matches(['"', '\''])
        .trim();
    let a_name = !text.is_empty()
        && text
            .split('.')
            .all(|part| !part.is_empty() && part.chars().all(|c| c.is_alphanumeric() || c == '_'));
    a_name.then(|| text.rsplit('.').next().unwrap_or(text).to_string())
}

/// The type forms whose name is not their outer node's: a union, an
/// `InstanceType<…>`, an `Optional[…]`, a Python `X | None`, a map. `Some`
/// with the answer for one of them, `None` for any other node.
fn a_type_form_of_its_own(node: tree_sitter::Node, source: &str) -> Option<Option<String>> {
    let kind = node.kind();
    // A PYTHON FORWARD REFERENCE writes the class in quotes:
    // `environment: "Environment"`, where the import sits under
    // `if t.TYPE_CHECKING:`. The class is the string's content, where that is
    // a plain or dotted name.
    if let Some(python) = a_python_type_form(node, source) {
        return Some(python);
    }
    // A NULLABLE UNION IS STILL THE TYPE. `pwaEvent: BeforeInstallPromptEvent |
    // null` writes it as plainly as the bare form does, and reading the union as
    // "no type at all" lost every call on such a name — 596 annotations in
    // excalidraw are one. Two REAL members name two possible declarations, and
    // that is refused rather than guessed.
    if kind == "union_type" {
        return Some(the_only_type_in_a_union(node, source));
    }
    // `InstanceType<typeof App>` IS `App`. TypeScript names the instance of a
    // class through the class VALUE, and the generic wrapper below answers
    // `InstanceType` — a name nothing declares. excalidraw's tests reach their
    // editor through exactly that type.
    if kind == "generic_type" {
        if let Some(named) = the_instance_a_class_yields(node, source) {
            return Some(Some(named));
        }
        if let Some(inner) = what_an_optional_holds(node, source) {
            return Some(inner);
        }
    }
    // `config: Settings | None` is a `Settings`, as `Optional[Settings]` is.
    if kind == "binary_operator"
        && node
            .child_by_field_name("operator")
            .is_some_and(|o| node_text(o, source) == "|")
    {
        return Some(the_one_type_of_a_python_union(&union_members(node), source));
    }
    // `map[string]*Command` holds Commands; the key is not what a call on an
    // element reaches.
    if kind == "map_type" {
        return Some(
            node.child_by_field_name("value")
                .and_then(|v| bare_type_name(v, source)),
        );
    }
    None
}

/// The first child of one of these kinds, by kind rather than by field.
pub(crate) fn first_of_kind<'t>(
    node: tree_sitter::Node<'t>,
    kinds: &[&str],
) -> Option<tree_sitter::Node<'t>> {
    let mut cursor = node.walk();
    let children: Vec<tree_sitter::Node> = node.named_children(&mut cursor).collect();
    children.into_iter().find(|c| kinds.contains(&c.kind()))
}

/// The nearest ancestor of one of these kinds — the REGION a declaration holds
/// in, for [`bare_type_name`]'s callers.
pub(crate) fn enclosing_region<'t>(
    node: tree_sitter::Node<'t>,
    kinds: &[&str],
) -> Option<(u32, u32)> {
    let mut at = node.up();
    while let Some(current) = at {
        if kinds.contains(&current.kind()) {
            return Some((
                current.start_position().row as u32 + 1,
                current.end_position().row as u32 + 1,
            ));
        }
        at = current.up();
    }
    None
}

/// The nearest ancestor of one of these kinds.
fn enclosing_named<'t>(
    node: tree_sitter::Node<'t>,
    kinds: &[&str],
) -> Option<tree_sitter::Node<'t>> {
    let mut at = node.up();
    while let Some(current) = at {
        if kinds.contains(&current.kind()) {
            return Some(current);
        }
        at = current.up();
    }
    None
}

/// The lexical scope chain of `function_node`, with the type it is a method OF
/// appended when the language declares that as a receiver.
fn scope_with_receiver(
    function_node: tree_sitter::Node,
    source: &str,
    scope_node_kinds: &[&str],
) -> Option<String> {
    let lexical = find_enclosing_scope(function_node, source, scope_node_kinds);
    match (lexical, receiver_scope_name(function_node, source)) {
        (Some(outer), Some(recv)) => Some(format!("{outer}::{recv}")),
        (Some(outer), None) => Some(outer),
        (None, Some(recv)) => Some(recv.to_string()),
        (None, None) => None,
    }
}

/// The name an `impl` block contributes to a scope chain: its subject type,
/// stripped of everything that is not the type's own name.
///
/// `Foo<T>` is `Foo`, `std::io::Error` is `Error`, `&'a mut Foo` is `Foo`,
/// `dyn Trait + Send` is `Trait`. Taking the LAST identifier of the head is
/// what handles all four: a lifetime, a reference, a qualifier and a module
/// path all sit before the name, never after it.
///
/// Two impls of DIFFERENT traits for the same type, each defining a method of
/// the same name, still collide. That is the documented overload limit — it
/// needs the trait as well, and the trait is where a name can be a path, a
/// generic instantiation or an inherent block with no trait at all.
fn impl_scope_name(text: &str) -> Option<&str> {
    let head = text.split(['<', '+']).next().unwrap_or(text);
    let mut last = None;
    let bytes = head.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let c = bytes[i];
        if c.is_ascii_alphabetic() || c == b'_' {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            last = Some(&head[start..i]);
        } else {
            i += 1;
        }
    }
    last
}

/// Helper: find the enclosing scope (class/impl) name for a node.
/// Build the enclosing scope as the FULL lexical chain of qualifying ancestors
/// (classes/impls AND enclosing functions when `scope_node_kinds` includes the
/// language's function kinds), outermost-first, joined by `::`. Returns `None`
/// at top level.
///
/// This is what keeps distinct entities distinct: two `helper` functions nested
/// in different parents become `a::helper` vs `b::helper` instead of colliding
/// on a single `file::helper` key. The same helper drives both entity
/// `qualified_name`s and call-edge `caller`s (via
/// `find_enclosing_function_qualified`), so both stay consistent.
pub(crate) fn find_enclosing_scope(
    node: tree_sitter::Node,
    source: &str,
    scope_node_kinds: &[&str],
) -> Option<String> {
    let mut names: Vec<Cow<'_, str>> = Vec::new();
    let mut current = node.up();
    while let Some(parent) = current {
        if scope_node_kinds.contains(&parent.kind()) {
            if let Some(n) = scope_contribution(parent, source, "name") {
                names.push(n);
            }
        }
        current = parent.up();
    }
    if names.is_empty() {
        return None;
    }
    names.reverse(); // innermost-first (walk order) → outermost-first (scope path)
    Some(names.join("::"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::*;

    /// `-> X | None` and `-> Optional[X]` return an `X`; `-> A | B` names no
    /// one type, and `-> None` none at all.
    #[test]
    fn a_python_return_annotation_names_the_type_beside_none() {
        assert_eq!(
            python_returned_type(" TaskConfig | None"),
            Some("TaskConfig".into())
        );
        assert_eq!(
            python_returned_type("None | TaskConfig"),
            Some("TaskConfig".into())
        );
        assert_eq!(
            python_returned_type("Optional[TaskConfig]"),
            Some("TaskConfig".into())
        );
        assert_eq!(
            python_returned_type("typing.Optional[pkg.Cfg]"),
            Some("Cfg".into())
        );
        assert_eq!(
            python_returned_type("dict[str, int | None]"),
            Some("dict".into())
        );
        assert_eq!(python_returned_type("A | B"), None);
        assert_eq!(python_returned_type("None"), None);
        assert_eq!(python_returned_type("Any"), None);
        assert_eq!(python_returned_type("typing.Any | None"), None);
        assert_eq!(python_returned_type("Stats"), Some("Stats".into()));
        assert_eq!(python_returned_type("list[Step]"), Some("list".into()));
        assert_eq!(
            python_returned_type("Optional[list[Step]]"),
            Some("list".into())
        );
    }

    /// A tree with well over the 1024-node cancellation stride, so a walk that
    /// gives up at the first poll is visibly short.
    fn big_tree() -> (tree_sitter::Tree, String) {
        let mut src = String::new();
        for i in 0..900 {
            src.push_str(&format!("let v{i} = {i} + 1;\n"));
        }
        let mut parser = tree_sitter::Parser::new();
        let lang: tree_sitter::Language = tree_sitter_rust::LANGUAGE.into();
        parser.set_language(&lang).unwrap();
        let tree = parser.parse(&src, None).unwrap();
        (tree, src)
    }

    /// Count every node of `root`, without using the walkers under test.
    fn count_nodes(root: tree_sitter::Node) -> usize {
        let mut n = 0usize;
        let mut stack = vec![root];
        while let Some(node) = stack.pop() {
            n += 1;
            let mut c = node.walk();
            for child in node.children(&mut c) {
                stack.push(child);
            }
        }
        n
    }

    /// The public entry takes a PATH and nothing else, and validates what it
    /// derives from it.
    ///
    /// This is an API test: it exists to fail to COMPILE if the parameter list
    /// grows an identity again. It briefly took `Option<&str>`, which let any
    /// caller name a file whatever it liked — including a name carrying `::`,
    /// the separator every reader splits qualified names on. A validated
    /// identity is now a type, and only the checked conversions can build one.
    #[test]
    fn the_public_parse_entries_take_a_path_and_derive_the_name_themselves() {
        use std::fs;
        let dir =
            std::env::temp_dir().join(format!("muundo-api-{}-{}", std::process::id(), line!()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("api.py");
        fs::write(&file, "def f():\n    return 1\n").unwrap();

        // Called exactly as they were before. Written as plain calls rather
        // than coerced into `fn` pointers: the compile-time assertion is that
        // THESE argument lists still typecheck, and a function-pointer
        // annotation spelling out six parameters is a second copy of the
        // signature to keep in step.
        let by_path = parse_file(&file).unwrap().file_path;
        let with_options = parse_file_with_options(&file, ParseOptions::default())
            .unwrap()
            .file_path;
        let contained =
            parse_file_contained(&file, ParseOptions::default(), None, None, None, None)
                .unwrap()
                .file_path;

        // The three agree, and the name is the file's. NOT compared against
        // `file.to_string_lossy()`: an identity is spelled with `/` on every
        // platform, so on Windows that assertion compared
        // `C:/Users/…/api.py` with `C:\Users\…\api.py` and failed — the same
        // platform assumption this module spent the day removing, made once
        // more in a test of it.
        assert_eq!(by_path, with_options);
        assert_eq!(by_path, contained);
        assert!(by_path.ends_with("api.py"), "{by_path}");
        assert!(!by_path.contains('\\'), "an identity spells `/`: {by_path}");

        let _ = fs::remove_dir_all(&dir);
    }

    /// An identity carrying `::` cannot be introduced through the parser.
    ///
    /// Not by a caller — the public entries take no identity, and the internal
    /// one takes a type only the validating conversions construct — and not by
    /// a file on disk either, which is refused with a reason.
    #[cfg(unix)]
    #[test]
    fn a_name_carrying_the_separator_cannot_enter_through_the_parser() {
        use std::fs;
        let dir = std::env::temp_dir().join(format!(
            "muundo-noinject-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let bad = dir.join("a::b.py");
        if fs::write(&bad, "def f():\n    return 1\n").is_err() {
            let _ = fs::remove_dir_all(&dir);
            return;
        }

        let err = match parse_file(&bad) {
            Err(e) => e,
            Ok(_) => panic!("a name with `::` must be refused"),
        };
        assert!(
            err.to_string().contains("'::'"),
            "the refusal must say why: {err}",
        );

        // And the only way to obtain the type the internal entry accepts is the
        // validating conversion, which refuses the same name.
        assert!(crate::source_path::to_report_path(&bad).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    // `is_same_file` is a Unix concept here — it compares (device, inode) — and
    // both it and its import are `cfg(unix)`. Inserting a test above this one
    // separated this attribute from it, and the reference stopped compiling on
    // Windows; the guard belongs to THIS test.
    #[cfg(unix)]
    #[test]
    fn a_file_swapped_under_the_open_handle_is_not_the_same_file() {
        // Between opening a file and reading it, the path can be pointed at
        // something else. The open handle still names the ORIGINAL inode, so
        // comparing the two is what catches the swap.
        //
        // The realistic swap happens on ONE device — a symlink or rename
        // inside the same tree — so only the inode changes. A rule that
        // refused only when BOTH the device and the inode differed would wave
        // through the only swap an attacker can actually stage.
        assert!(
            is_same_file((66, 1234), (66, 1234)),
            "same device, same inode"
        );
        assert!(
            !is_same_file((66, 1234), (66, 9999)),
            "same device, different inode — the swap that matters",
        );
        assert!(
            !is_same_file((66, 1234), (77, 1234)),
            "different device, same inode — two filesystems reuse inode numbers",
        );
        assert!(!is_same_file((66, 1234), (77, 9999)), "nothing in common");
    }

    #[test]
    fn a_walk_visits_every_node_and_the_cancellation_poll_does_not_end_it() {
        // Every extractor is built on these six walkers, so a walk that stops
        // early makes every language quietly under-report: entities, calls and
        // chains past the cut simply are not there, and nothing fails. The
        // cancellation poll fires every 1024 nodes; if its two conditions were
        // ever read as "or", the poll ITSELF would end the walk at node 1024,
        // with no cancellation anywhere.
        let (tree, src) = big_tree();
        let root = tree.root_node();
        let total = count_nodes(root);
        assert!(
            total > 3000,
            "the fixture must outrun the 1024-node stride: {total}"
        );

        let mut seen = 0usize;
        walk_tree(root, &mut |_| seen += 1);
        assert_eq!(seen, total, "walk_tree stopped short");

        let mut seen = 0usize;
        walk_tree_collect(root, &mut |_: tree_sitter::Node| seen += 1);
        assert_eq!(seen, total, "walk_tree_collect stopped short");

        let mut seen = 0usize;
        walk_tree_with_parent(root, &mut |_, _| seen += 1);
        assert_eq!(seen, total, "walk_tree_with_parent stopped short");

        // Pruned walkers with a predicate that prunes nothing visit the same set.
        let mut seen = 0usize;
        walk_tree_pruned(root, &|_| false, &mut |_| seen += 1);
        assert_eq!(seen, total, "walk_tree_pruned stopped short");

        let mut seen = 0usize;
        walk_tree_pruned_with_parent(root, &|_| false, &mut |_, _| seen += 1);
        assert_eq!(seen, total, "walk_tree_pruned_with_parent stopped short");

        let mut tracker =
            ScopeTracker::new(&src, "a.rs", &["function_item"], "name", &["impl_item"]);
        let mut seen = 0usize;
        walk_tree_scoped(root, &mut tracker, &mut |_, _| seen += 1);
        assert_eq!(seen, total, "walk_tree_scoped stopped short");
    }

    #[test]
    fn a_walk_stops_soon_after_cancellation_arrives_mid_way() {
        // Cancellation is how a pathological file stops instead of running to
        // completion on a detached worker. It is polled every 1024 nodes —
        // amortised on purpose, so a poll that can only ever fire ONCE, or
        // never, leaves the walk running to the end of a tree that may be
        // enormous.
        let (tree, _src) = big_tree();
        let root = tree.root_node();
        let total = count_nodes(root);

        let token = crate::cancel::CancellationToken::new();
        let _scope = crate::cancel::CancelScope::install(Some(&token));

        // Cancel from inside the walk, PAST the first stride: a poll that only
        // ever fires at one fixed tick has already gone by.
        let mut seen = 0usize;
        walk_tree(root, &mut |_| {
            seen += 1;
            if seen == 1500 {
                token.cancel();
            }
        });
        assert!(
            seen < total,
            "the walk ran to the end despite cancellation: {seen}/{total}"
        );
        assert!(
            seen >= 1500,
            "it stopped before the cancellation was even asked for: {seen}"
        );

        // And the poll is amortised, not per-node: a walk that starts already
        // cancelled still gets through its first stride rather than stopping at
        // the first node.
        let token2 = crate::cancel::CancellationToken::new();
        token2.cancel();
        let _scope2 = crate::cancel::CancelScope::install(Some(&token2));
        let mut seen2 = 0usize;
        walk_tree(root, &mut |_| seen2 += 1);
        assert!(
            seen2 > 0,
            "the poll costs a node every time, not one in 1024"
        );
        assert!(
            seen2 < total,
            "an already-cancelled walk ran to the end: {seen2}/{total}"
        );
    }

    #[test]
    fn every_walker_answers_cancellation_the_same_way() {
        // Six walkers, one rule. A file is read through whichever one its
        // language extractor happens to use, so a walker that ignores the
        // token leaves that language running on a pathological file while the
        // others stop.
        let (tree, src) = big_tree();
        let root = tree.root_node();
        let total = count_nodes(root);

        // Each entry: cancel from inside at node 1500, and start already
        // cancelled. The first proves the poll fires more than once; the
        // second proves it is amortised rather than charged per node.
        macro_rules! check {
            ($name:literal, $run:expr) => {{
                let token = crate::cancel::CancellationToken::new();
                let scope = crate::cancel::CancelScope::install(Some(&token));
                let mut seen = 0usize;
                #[allow(clippy::redundant_closure_call)]
                $run(&mut || {
                    seen += 1;
                    if seen == 1500 {
                        token.cancel();
                    }
                });
                drop(scope);
                assert!(
                    seen < total,
                    "{} ran to the end despite cancellation: {seen}/{total}",
                    $name
                );
                assert!(
                    seen >= 1500,
                    "{} stopped before it was asked to: {seen}",
                    $name
                );

                let token = crate::cancel::CancellationToken::new();
                token.cancel();
                let scope = crate::cancel::CancelScope::install(Some(&token));
                let mut seen = 0usize;
                #[allow(clippy::redundant_closure_call)]
                $run(&mut || seen += 1);
                drop(scope);
                assert!(
                    seen > 0,
                    "{} polls every node instead of one in 1024",
                    $name
                );
                assert!(seen < total, "{} ignored a token cancelled up front", $name);
            }};
        }

        check!("walk_tree_collect", |tick: &mut dyn FnMut()| {
            walk_tree_collect(root, &mut |_: tree_sitter::Node| tick())
        });
        check!("walk_tree_with_parent", |tick: &mut dyn FnMut()| {
            walk_tree_with_parent(root, &mut |_, _| tick())
        });
        check!("walk_tree_pruned", |tick: &mut dyn FnMut()| {
            walk_tree_pruned(root, &|_| false, &mut |_| tick())
        });
        check!(
            "walk_tree_pruned_with_parent",
            |tick: &mut dyn FnMut()| {
                walk_tree_pruned_with_parent(root, &|_| false, &mut |_, _| tick())
            }
        );
        check!("walk_tree_scoped", |tick: &mut dyn FnMut()| {
            let mut tracker =
                ScopeTracker::new(&src, "a.rs", &["function_item"], "name", &["impl_item"]);
            walk_tree_scoped(root, &mut tracker, &mut |_, _| tick())
        });
    }

    #[test]
    fn a_reader_that_binds_other_names_still_reads_the_module_binding() {
        // The guard has to answer "does this function bind THIS name", not
        // "does it bind anything". A function with parameters and locals of
        // its own reads the module binding like any other — say otherwise and
        // the chain empties out for every non-trivial function in the file,
        // which is most of them.
        //
        // And a NESTED function's parameter belongs to the nested function.
        // Stop pruning at the nesting boundary and an inner `LIMIT` silences
        // the outer function's genuine read.
        let src = "const LIMIT: usize = 3;\n\
                   \n\
                   fn reads(other: usize) -> usize {\n\
                   \x20   fn inner(LIMIT: usize) -> usize {\n\
                   \x20       LIMIT\n\
                   \x20   }\n\
                   \x20   let local = other;\n\
                   \x20   let (first, second) = (1usize, 2usize);\n\
                   \x20   LIMIT + local + first + second + inner(1)\n\
                   }\n";
        let tree = parse_for(src, Language::Rust);
        let mut chains = Vec::new();
        rust_lang::extract_module_chains(&tree, src, &mut chains);
        let chain = chains
            .iter()
            .find(|c| c.variable == "LIMIT")
            .unwrap_or_else(|| panic!("no chain: {chains:?}"));
        assert_eq!(chain.def_line, 1);
        assert_eq!(
            chain.use_lines,
            vec![9],
            "line 9 reads the module constant. The parameter, the plain local, \
             the DESTRUCTURED locals and the nested function's own LIMIT are \
             none of its business — a binder binds the names it names, not any \
             name at all: {chains:?}",
        );
    }

    #[test]
    fn a_binder_that_hides_its_name_under_a_field_still_shadows() {
        // The simple cases — `fn f(limit: usize)` — put the bound name where a
        // direct child lookup finds it. These do not: a destructured `let`, a
        // pointer declarator and a plain assignment all keep the name one or
        // more levels down, under a `pattern`, `declarator` or `left` field.
        //
        // Read only the direct children and every one of these stops
        // shadowing, so the module binding is reported as READ on lines where
        // a local of the same name is being written — the exact wrong answer
        // the guard exists to prevent.
        let cases: &[(Language, &str, &str, u32, Vec<u32>)] = &[
            (
                // Rust: the name sits inside a tuple pattern.
                Language::Rust,
                "const LIMIT: usize = 3;\n\
                 \n\
                 fn destructures() -> usize {\n\
                 \x20   let (LIMIT, other) = (1usize, 2usize);\n\
                 \x20   LIMIT + other\n\
                 }\n\
                 \n\
                 fn reads() -> usize {\n\
                 \x20   LIMIT\n\
                 }\n",
                "LIMIT",
                1,
                vec![9],
            ),
            (
                // C: the name sits under a pointer declarator.
                Language::C,
                "static int limit = 3;\n\
                 \n\
                 int shadows(void) {\n\
                 \x20   int *limit = 0;\n\
                 \x20   return *limit;\n\
                 }\n\
                 \n\
                 int reads(void) {\n\
                 \x20   return limit;\n\
                 }\n",
                "limit",
                1,
                vec![9],
            ),
            (
                // Python: the name is the `left` of an assignment.
                Language::Python,
                "LIMIT = 3\n\
                 \n\
                 def shadows():\n\
                 \x20   LIMIT = 9\n\
                 \x20   return LIMIT\n\
                 \n\
                 def reads():\n\
                 \x20   return LIMIT\n",
                "LIMIT",
                1,
                vec![8],
            ),
        ];

        for (lang, src, name, def_line, reads) in cases {
            let tree = parse_for(src, *lang);
            let mut chains = Vec::new();
            match lang {
                Language::Rust => rust_lang::extract_module_chains(&tree, src, &mut chains),
                Language::C => c_lang::extract_module_chains(&tree, src, &mut chains),
                Language::Python => python::extract_module_chains(&tree, src, &mut chains),
                _ => unreachable!(),
            }
            let chain = chains
                .iter()
                .find(|c| c.variable == *name)
                .unwrap_or_else(|| panic!("{lang:?}: no chain for {name}: {chains:?}"));
            assert_eq!(chain.def_line, *def_line, "{lang:?}");
            assert_eq!(
                chain.use_lines, *reads,
                "{lang:?}: only the function that binds nothing reads it",
            );
        }
    }

    #[test]
    fn a_module_binding_is_not_read_by_a_function_that_shadows_its_name() {
        // Every language has module-level state and every language lets a
        // function bind the same name. The chain must answer for the MODULE's
        // binding, so a function whose parameter happens to share the name
        // reads its own variable, not this one — twice over: the parameter's
        // declaration is not a read, and neither is its use inside the body.
        //
        // Counting them claims a coupling between two parts of a file that
        // never touch, which is what a reader of the chain then acts on. The
        // defect was found in Java, C# and JavaScript first; this pins the
        // answer for the rest, because a defect in one reader belongs in the
        // list of things to check in all of them.
        let cases: &[(Language, &str, &str, u32, u32)] = &[
            (
                Language::Go,
                "package main\nvar limit = 3\n\nfunc shadows(limit int) int {\n\treturn limit\n}\n\nfunc reads() int {\n\treturn limit\n}\n",
                "limit",
                2,
                9,
            ),
            (
                Language::Python,
                "LIMIT = 3\n\ndef shadows(LIMIT):\n    return LIMIT\n\ndef reads():\n    return LIMIT\n",
                "LIMIT",
                1,
                7,
            ),
            (
                Language::Rust,
                "const LIMIT: usize = 3;\n\nfn shadows(LIMIT: usize) -> usize {\n    LIMIT\n}\n\nfn reads() -> usize {\n    LIMIT\n}\n",
                "LIMIT",
                1,
                8,
            ),
            (
                Language::Kotlin,
                "val limit = 3\n\nfun shadows(limit: Int): Int {\n    return limit\n}\n\nfun reads(): Int {\n    return limit\n}\n",
                "limit",
                1,
                8,
            ),
            (
                Language::C,
                "static int limit = 3;\n\nint shadows(int limit) {\n    return limit;\n}\n\nint reads(void) {\n    return limit;\n}\n",
                "limit",
                1,
                8,
            ),
        ];

        for (lang, src, name, def_line, read_line) in cases {
            let tree = parse_for(src, *lang);
            let mut chains = Vec::new();
            match lang {
                Language::Go => go::extract_module_chains(&tree, src, &mut chains),
                Language::Python => python::extract_module_chains(&tree, src, &mut chains),
                Language::Rust => rust_lang::extract_module_chains(&tree, src, &mut chains),
                Language::Kotlin => kotlin::extract_module_chains(&tree, src, &mut chains),
                Language::C => c_lang::extract_module_chains(&tree, src, &mut chains),
                _ => unreachable!(),
            }
            let chain = chains
                .iter()
                .find(|c| c.variable == *name)
                .unwrap_or_else(|| panic!("{lang:?}: no chain for {name}: {chains:?}"));
            assert_eq!(chain.def_line, *def_line, "{lang:?}");
            assert_eq!(
                chain.use_lines,
                vec![*read_line],
                "{lang:?}: only the function that binds nothing reads it",
            );
        }
    }

    /// Parse `src` with the grammar for `lang` — test-only, so the five
    /// languages this file compares directly can share one fixture shape.
    fn parse_for(src: &str, lang: Language) -> tree_sitter::Tree {
        let ts: tree_sitter::Language = match lang {
            Language::Go => tree_sitter_go::LANGUAGE.into(),
            Language::Python => tree_sitter_python::LANGUAGE.into(),
            Language::Rust => tree_sitter_rust::LANGUAGE.into(),
            Language::Kotlin => tree_sitter_kotlin_ng::LANGUAGE.into(),
            Language::C => tree_sitter_c::LANGUAGE.into(),
            _ => unreachable!("only the five compared here"),
        };
        let mut p = tree_sitter::Parser::new();
        p.set_language(&ts).unwrap();
        p.parse(src, None).unwrap()
    }

    #[test]
    fn a_recovered_parse_says_what_it_could_not_read() {
        // tree-sitter does not fail on broken syntax: it inserts ERROR nodes
        // and carries on, so a file with a missing brace still yields a tree
        // and still yields entities. What it does NOT yield is whatever sat
        // under the error — and that omission is invisible unless the parse
        // says so. Evidence that quietly leaves code out is worse than
        // evidence that refuses.
        let broken = "public class A {\n\
                      \x20   void ok() {}\n\
                      \x20   void broken( {\n\
                      \x20       int x = ;\n\
                      \x20   }\n\
                      }\n";
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_java::LANGUAGE.into())
            .unwrap();
        let tree = parser.parse(broken, None).unwrap();

        let rec = parse_recovery_of(&tree).expect("this source does not parse clean");
        // Each counter is checked ON ITS OWN. Summing them lets one silently
        // stay at zero while the other carries the total, and the note then
        // tells a reader there were no errors — or no missing tokens — in a
        // file that has both.
        assert!(rec.error_nodes > 0, "the parser hit real errors: {rec:?}");
        assert!(
            rec.missing_nodes > 0,
            "and invented tokens to keep going: {rec:?}"
        );
        assert!(
            rec.first_line >= 3,
            "the first bad line, not the file start: {rec:?}"
        );

        // A file that parses clean says nothing — the note must not appear on
        // every report.
        let clean = "public class A {\n    void ok() {}\n}\n";
        let tree = parser.parse(clean, None).unwrap();
        assert_eq!(
            parse_recovery_of(&tree),
            None,
            "a clean parse reports nothing"
        );
    }

    #[test]
    fn a_hidden_missing_token_is_still_counted() {
        // A token whose symbol is hidden — Go's statement terminator here —
        // is invented as a MISSING node no child list shows. The walk used
        // to find nothing under a root flagged `has_error`, and the report
        // then said the parser "recovered from 0 syntax error(s) and 0
        // missing token(s)": incomplete, with nothing to look at.
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_go::LANGUAGE.into())
            .unwrap();
        let tree = parser
            .parse("package p\nvar a = 1 var b = 2\n", None)
            .unwrap();
        let rec = parse_recovery_of(&tree).expect("the terminator is missing");
        assert_eq!(
            (rec.error_nodes, rec.missing_nodes),
            (0, 1),
            "a recovered parse counts what it recovered from: {rec:?}"
        );
        // The hidden token sits somewhere among the shown children of the
        // node that carries the flag; that node is where a reader starts.
        assert_eq!(rec.first_line, 1, "{rec:?}");

        // And the Kotlin shape that showed it: a class body closed on its
        // member's own line now parses clean, so it reports nothing.
        parser
            .set_language(&tree_sitter_kotlin_ng::LANGUAGE.into())
            .unwrap();
        for one_line in [
            "class A { companion object { const val X = 1 } }\n",
            "object X { val a = 1 }\n",
            "class C { init { f() } }\n",
            "enum class E { A, B; fun f() = 1 }\n",
            "interface I { fun f() }\n",
        ] {
            let tree = parser.parse(one_line, None).unwrap();
            assert_eq!(parse_recovery_of(&tree), None, "{one_line}");
        }
    }

    #[test]
    fn every_extension_maps_to_its_language_and_back() {
        // An extension the parser stops recognising does not fail — the file
        // is simply never read, and the analysis comes back smaller with
        // nothing said. `.tsx` and `.yaml` were both free to fall out of the
        // table with no test noticing.
        //
        // `extensions()` is the inverse and is what the `--languages` filter
        // is derived from, so the two must agree in both directions: an
        // extension listed for a language must map back to that language.
        let expected: &[(&str, Language, &str)] = &[
            ("py", Language::Python, "python"),
            ("js", Language::JavaScript, "javascript"),
            ("jsx", Language::JavaScript, "javascript"),
            ("mjs", Language::JavaScript, "javascript"),
            ("ts", Language::TypeScript, "typescript"),
            ("tsx", Language::Tsx, "tsx"),
            ("rs", Language::Rust, "rust"),
            ("go", Language::Go, "go"),
            ("java", Language::Java, "java"),
            ("cs", Language::CSharp, "csharp"),
            ("c", Language::C, "c"),
            ("h", Language::C, "c"),
            ("cpp", Language::Cpp, "cpp"),
            ("cc", Language::Cpp, "cpp"),
            ("cxx", Language::Cpp, "cpp"),
            ("hpp", Language::Cpp, "cpp"),
            ("hxx", Language::Cpp, "cpp"),
            ("adb", Language::Ada, "ada"),
            ("ads", Language::Ada, "ada"),
            ("kt", Language::Kotlin, "kotlin"),
            ("kts", Language::Kotlin, "kotlin"),
            ("yml", Language::Yaml, "yaml"),
            ("yaml", Language::Yaml, "yaml"),
        ];
        for (ext, language, name) in expected {
            assert_eq!(
                Language::from_extension(ext),
                Some(*language),
                "`.{ext}` is no longer read at all",
            );
            assert!(is_supported_extension(ext), "`.{ext}`");
            assert_eq!(language.name(), *name);
            assert!(
                language.extensions().contains(ext),
                "{name} does not list `.{ext}` back",
            );
        }

        // Nothing else is claimed. A stray extension mapping to a language
        // sends a file to a grammar that cannot read it.
        for ext in ["txt", "md", "json", "", "rs2", "PY"] {
            assert_eq!(
                Language::from_extension(ext),
                None,
                "`.{ext}` is not source"
            );
            assert!(!is_supported_extension(ext));
        }

        // The public capability list is what `info` reports: every language,
        // once, under the name used everywhere else.
        let names = Language::supported_names();
        assert_eq!(names.len(), Language::ALL.len());
        for (_, language, name) in expected {
            assert!(
                names.contains(name),
                "{name} is missing from the reported list"
            );
            assert!(Language::ALL.contains(language));
        }
        let unique: std::collections::BTreeSet<&str> = names.iter().copied().collect();
        assert_eq!(
            unique.len(),
            names.len(),
            "a name is listed twice: {names:?}"
        );
    }

    /// A patch bump has to be visible in the evidence.
    ///
    /// `grammar_versions()` used to report the PINNED constants, which are
    /// major.minor because that is the compatibility rule the build enforces.
    /// So 0.25.10 and 0.25.11 both said `0.25`, and two analyses of the same
    /// tree that disagreed — a grammar patch changes what the parser sees —
    /// carried byte-identical provenance. That is the one thing provenance
    /// exists to prevent.
    #[test]
    fn provenance_carries_the_resolved_version_not_the_major_minor_pin() {
        let versions = grammar_versions();

        // The resolved versions come from Cargo.lock via build.rs, so read the
        // lock here rather than hard-coding a number that goes stale on the
        // next `cargo update`.
        let lock = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .expect("core/ has a parent")
                .join("Cargo.lock"),
        )
        .expect("the workspace lock is readable from the test");
        let resolved = |crate_name: &str| -> String {
            for block in lock.split("[[package]]") {
                if block.contains(&format!("name = \"{crate_name}\"")) {
                    for line in block.lines() {
                        if let Some(rest) = line.trim().strip_prefix("version = \"") {
                            return rest[..rest.find('"').expect("version closes")].to_string();
                        }
                    }
                }
            }
            panic!("{crate_name} is not in Cargo.lock");
        };

        for (language, crate_name) in [
            ("python", "tree-sitter-python"),
            ("typescript", "muundo-tree-sitter-typescript"),
            ("kotlin", "muundo-tree-sitter-kotlin-ng"),
        ] {
            let exact = resolved(crate_name);
            assert_eq!(
                versions.get(language).map(String::as_str),
                Some(exact.as_str()),
                "{language} must report the version Cargo.lock resolved, not a pin",
            );
            // And it really is more than major.minor, or this proves nothing.
            // A vendored grammar adds `-muundo.N` after the patch level.
            let release = exact.split(['-', '+']).next().unwrap_or(&exact);
            assert_eq!(
                release.split('.').count(),
                3,
                "the lock resolves a full semver for {crate_name}: {exact}",
            );
            assert_ne!(
                versions.get(language).map(String::as_str),
                Some(major_minor(&exact).as_str()),
                "{language} still reports only major.minor",
            );
        }

        // The runtime too.
        assert_eq!(
            tree_sitter_runtime_version(),
            resolved("tree-sitter"),
            "the runtime version in provenance must be the resolved one",
        );

        // The compatibility rule is UNCHANGED: the pins stay major.minor and
        // still gate start-up.
        assert_eq!(major_minor(&resolved("tree-sitter")), TREE_SITTER_VERSION);
        verify_versions().expect("the pinned/locked check still passes");
    }

    #[test]
    fn every_language_reads_its_own_row_and_its_own_grammar() {
        // `record()` and `grammar()` index two tables by the position in `ALL`.
        // A row out of place gives a language another language's name,
        // extensions or grammar, and nothing fails to compile.
        assert_eq!(LANGUAGE_RECORDS.len(), Language::ALL.len());
        assert_eq!(GRAMMARS.len(), Language::ALL.len());
        for &language in Language::ALL {
            let record = language.record().expect("a built-in language has a row");
            assert_eq!(record.language, language, "row of {language:?}");
            let expected: tree_sitter::Language = match language {
                Language::Python => tree_sitter_python::LANGUAGE.into(),
                Language::JavaScript => tree_sitter_javascript::LANGUAGE.into(),
                Language::TypeScript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
                Language::Tsx => tree_sitter_typescript::LANGUAGE_TSX.into(),
                Language::Rust => tree_sitter_rust::LANGUAGE.into(),
                Language::Go => tree_sitter_go::LANGUAGE.into(),
                Language::Java => tree_sitter_java::LANGUAGE.into(),
                Language::CSharp => tree_sitter_c_sharp::LANGUAGE.into(),
                Language::C => tree_sitter_c::LANGUAGE.into(),
                Language::Cpp => tree_sitter_cpp::LANGUAGE.into(),
                Language::Ada => tree_sitter_ada::LANGUAGE.into(),
                Language::ArkTs => tree_sitter_arkts::LANGUAGE.into(),
                Language::Kotlin => tree_sitter_kotlin_ng::LANGUAGE.into(),
                Language::Yaml => tree_sitter_yaml::LANGUAGE.into(),
                Language::Php => tree_sitter_php::LANGUAGE_PHP.into(),
                Language::External(_) => unreachable!("Language::ALL is the built-in languages"),
            };
            let actual = language.grammar();
            assert_eq!(
                (actual.node_kind_count(), actual.field_count()),
                (expected.node_kind_count(), expected.field_count()),
                "grammar of {language:?}",
            );
        }
    }

    #[test]
    fn every_language_the_parser_reads_has_a_pinned_and_checked_grammar() {
        // Two lists have to stay in step with the languages the parser
        // actually reads: the versions reported as provenance, and the
        // versions checked against Cargo.lock at start-up. A language missing
        // from the first is analysed with a grammar the report cannot name; a
        // language missing from the second drifts with nothing watching, and
        // every answer it gives comes from a version nobody pinned.
        let versions = grammar_versions();
        let checked: Vec<&str> = version_pairs().iter().map(|(name, _, _)| *name).collect();

        // Every extension the parser accepts maps to a language, and every
        // language is named in both lists. `tsx` shares the TypeScript
        // grammar, and both spellings are reported.
        let expected = [
            ("python", "tree-sitter-python"),
            ("javascript", "tree-sitter-javascript"),
            ("typescript", "tree-sitter-typescript"),
            ("tsx", "tree-sitter-typescript"),
            ("rust", "tree-sitter-rust"),
            ("go", "tree-sitter-go"),
            ("java", "tree-sitter-java"),
            ("csharp", "tree-sitter-c-sharp"),
            ("c", "tree-sitter-c"),
            ("cpp", "tree-sitter-cpp"),
            ("ada", "tree-sitter-ada"),
            ("kotlin", "tree-sitter-kotlin-ng"),
            ("arkts", "tree-sitter-arkts"),
            ("yaml", "tree-sitter-yaml"),
            ("php", "tree-sitter-php"),
        ];
        for (language, krate) in expected {
            let pinned = versions
                .get(language)
                .unwrap_or_else(|| panic!("{language} has no reported grammar version"));
            assert!(
                pinned.split('.').count() >= 2
                    && pinned.chars().next().is_some_and(|c| c.is_ascii_digit()),
                "{language}: {pinned:?} is not a version",
            );
            assert!(
                checked.contains(&krate),
                "{krate} is never checked against Cargo.lock"
            );
        }
        assert_eq!(
            versions.len(),
            expected.len(),
            "a language was added or dropped: {versions:?}"
        );
        // The runtime itself is checked too, on top of the grammars.
        assert!(checked.contains(&"tree-sitter"));
        let crates: std::collections::BTreeSet<&str> = expected.iter().map(|(_, k)| *k).collect();
        assert_eq!(
            checked.len(),
            crates.len() + 1,
            "one entry per grammar CRATE — tsx shares TypeScript's — plus the runtime",
        );

        // And every triple carries a version resolved from the lock: an empty
        // one means build.rs could not read Cargo.lock, which check_version_pairs
        // reports as a mismatch rather than passing quietly.
        for (name, pinned, locked) in version_pairs() {
            assert!(
                !locked.is_empty(),
                "{name}: nothing resolved from Cargo.lock"
            );
            assert_eq!(major_minor(locked), *pinned, "{name} drifted");
        }
        assert!(verify_versions().is_ok());
    }

    #[test]
    fn major_minor_strips_patch() {
        assert_eq!(major_minor("0.25.10"), "0.25");
        assert_eq!(major_minor("1.2.3"), "1.2");
        assert_eq!(major_minor("0.1"), "0.1");
    }

    #[test]
    fn truncate_chars_passthrough_when_short() {
        assert_eq!(truncate_chars("short", 200), "short");
    }

    /// A reader that answers in fixed-size pieces, optionally raising
    /// `Interrupted` or a hard error at a chosen point. Real files behave this
    /// way — a signal arrives, a short read happens — and none of it was
    /// exercised, so the retry loops and the short-read paths went unmeasured.
    struct ChoppyReader {
        data: Vec<u8>,
        pos: usize,
        piece: usize,
        interrupt_at: Option<usize>,
        fail_at: Option<usize>,
    }

    impl ChoppyReader {
        fn new(data: Vec<u8>, piece: usize) -> Self {
            Self {
                data,
                pos: 0,
                piece,
                interrupt_at: None,
                fail_at: None,
            }
        }
        fn interrupting_at(mut self, at: usize) -> Self {
            self.interrupt_at = Some(at);
            self
        }
        fn failing_at(mut self, at: usize) -> Self {
            self.fail_at = Some(at);
            self
        }
    }

    impl std::io::Read for ChoppyReader {
        fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
            // `>=` rather than `==`: the caller reads in whatever sizes it
            // chooses, so an exact position may never be observed.
            if self.interrupt_at.is_some_and(|at| self.pos >= at) {
                self.interrupt_at = None;
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "signal",
                ));
            }
            if self.fail_at.is_some_and(|at| self.pos >= at) {
                return Err(std::io::Error::other("disk went away"));
            }
            let left = self.data.len() - self.pos;
            let n = left.min(self.piece).min(out.len());
            out[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }

    #[test]
    fn an_interrupted_read_is_retried_rather_than_failed() {
        // A signal during a read is normal on Linux and means "try again". Any
        // parse that gave up here would fail on a busy machine and succeed on a
        // quiet one — the least diagnosable failure there is.
        let data = vec![b'a'; 2000];
        let r = ChoppyReader::new(data.clone(), 256).interrupting_at(512);
        let got = read_capped(r, Some(10_000), None, &mut BudgetReservation::new(None))
            .expect("an interrupted read must be retried");
        assert_eq!(got, data);

        // And on the declared-length path, which has its own retry loop.
        let r = ChoppyReader::new(data.clone(), 256).interrupting_at(256);
        let got = read_capped(
            r,
            Some(10_000),
            Some(2000),
            &mut BudgetReservation::new(None),
        )
        .expect("an interrupted read must be retried on the declared path too");
        assert_eq!(got, data);
    }

    #[test]
    fn a_file_shorter_than_it_declared_returns_what_arrived() {
        // The declared length comes from the directory entry and is only a
        // claim: a file truncated between discovery and read delivers less.
        // Treating the shortfall as an error would fail the analysis over a
        // file that was simply edited.
        let data = vec![b'b'; 300];
        let got = read_capped(
            ChoppyReader::new(data.clone(), 64),
            Some(10_000),
            Some(5000), // declares far more than it has
            &mut BudgetReservation::new(None),
        )
        .expect("a short file is not an error");
        assert_eq!(got, data);
    }

    #[test]
    fn a_file_longer_than_it_declared_is_read_to_the_end() {
        // The other direction: a file that GREW past its declared length. The
        // growth loop past the declared range is what picks up the rest; without
        // it the parse silently sees a prefix of the file.
        let data = vec![b'c'; 5000];
        let got = read_capped(
            ChoppyReader::new(data.clone(), 512),
            Some(10_000),
            Some(100), // declares far less than it has
            &mut BudgetReservation::new(None),
        )
        .expect("a grown file is read to the end");
        assert_eq!(got.len(), 5000);
    }

    #[test]
    fn a_file_that_grew_past_the_cap_is_refused_at_the_boundary() {
        // Exactly at the cap is fine; one byte over is a breach. This is the
        // "grew after discovery" bypass the cap exists to close, and the
        // boundary is where an off-by-one hides.
        let at_cap = vec![b'd'; 1000];
        assert_eq!(
            read_capped(
                at_cap.as_slice(),
                Some(1000),
                None,
                &mut BudgetReservation::new(None)
            )
            .expect("a file exactly at the cap is allowed")
            .len(),
            1000
        );
        let over = vec![b'd'; 1001];
        assert!(
            read_capped(
                over.as_slice(),
                Some(1000),
                None,
                &mut BudgetReservation::new(None)
            )
            .is_err(),
            "one byte past the cap must be refused"
        );
    }

    /// A reader that counts how many times it was asked for bytes.
    struct CountingReader {
        data: Vec<u8>,
        pos: usize,
        piece: usize,
        calls: std::rc::Rc<std::cell::Cell<usize>>,
    }

    impl std::io::Read for CountingReader {
        fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
            self.calls.set(self.calls.get() + 1);
            let left = self.data.len() - self.pos;
            let n = left.min(self.piece).min(out.len());
            out[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }

    #[test]
    fn a_declared_length_is_read_in_windows_not_one_byte_at_a_time() {
        // The declared length is claimed up front and read in windows. Every
        // step of that loop is arithmetic — how much is left, how much
        // arrived, whether the file ended early — and arithmetic that is off
        // returns a file that is short, doubled, or read one syscall per byte
        // on every source file in the repository.
        let data: Vec<u8> = (0..=255u8).cycle().take(50_000).collect();
        let calls = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let reader = CountingReader {
            data: data.clone(),
            pos: 0,
            piece: 8192,
            calls: calls.clone(),
        };
        let got = read_capped(
            reader,
            Some(1_000_000),
            Some(data.len() as u64),
            &mut BudgetReservation::new(None),
        )
        .expect("a file well within the cap");
        assert_eq!(got, data, "every byte, once, in order");
        assert!(
            calls.get() <= 8,
            "50 000 bytes in 8 KiB pieces took {} reads — the window loop is not advancing",
            calls.get(),
        );

        // With NO declared length the probe loop does the work: one byte on
        // the stack to prove the file continues, then a bulk window. Shrink
        // that window and the same file costs a syscall every few bytes —
        // which is not an error, just every source file in the repository read
        // the slowest way there is.
        let calls = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let reader = CountingReader {
            data: data.clone(),
            pos: 0,
            piece: 65_536,
            calls: calls.clone(),
        };
        let got = read_capped(
            reader,
            Some(1_000_000),
            None,
            &mut BudgetReservation::new(None),
        )
        .expect("an undeclared file is read to its end");
        assert_eq!(got, data);
        assert!(
            calls.get() <= 12,
            "50 000 undeclared bytes took {} reads — the bulk window is not being used",
            calls.get(),
        );

        // An interrupt on the ONE-BYTE PROBE — the read that asks whether the
        // file continues past what it declared — has its own retry, separate
        // from the window loop's. A signal is not an error: treating it as one
        // fails the file outright, and a signal can arrive at any moment.
        let long: Vec<u8> = vec![b'i'; 4_000];
        let got = read_capped(
            ChoppyReader::new(long.clone(), 512).interrupting_at(1_000),
            Some(10_000),
            Some(1_000),
            &mut BudgetReservation::new(None),
        )
        .expect("a signal on the probe is retried, not reported");
        assert_eq!(got, long, "the file is read whole across the signal");

        // And the bytes end up accounted for exactly: the windows claim
        // capacity speculatively and hand back whatever did not arrive, so a
        // finished read holds the bytes it kept and not one more.
        let budget = ByteBudget::new(200_000);
        let mut res = BudgetReservation::new(Some(&budget));
        let got = read_capped(
            ChoppyReader::new(data.clone(), 4096),
            Some(1_000_000),
            Some(data.len() as u64),
            &mut res,
        )
        .expect("well within both caps");
        assert_eq!(got.len(), data.len());
        assert_eq!(
            budget.in_flight(),
            data.len() as u64,
            "the reservation holds exactly what was read",
        );

        // Declared LONGER than the file really is: the read ends at EOF and
        // returns what arrived, without waiting for bytes that do not exist.
        let short: Vec<u8> = vec![b'x'; 300];
        let got = read_capped(
            ChoppyReader::new(short.clone(), 128),
            Some(10_000),
            Some(9_000),
            &mut BudgetReservation::new(None),
        )
        .expect("an over-declared file is not an error");
        assert_eq!(got, short);

        // Declared SHORTER than the file: the probe loop past the declared
        // length must pick up the rest, up to the cap.
        let long: Vec<u8> = vec![b'y'; 5_000];
        let got = read_capped(
            ChoppyReader::new(long.clone(), 512),
            Some(10_000),
            Some(1_000),
            &mut BudgetReservation::new(None),
        )
        .expect("an under-declared file is read to its end");
        assert_eq!(got, long);

        // Declared as zero — an empty file, or a handle that cannot say. The
        // speculative claim is skipped and the probe loop does the work.
        let some: Vec<u8> = vec![b'z'; 700];
        let got = read_capped(
            ChoppyReader::new(some.clone(), 256),
            Some(10_000),
            Some(0),
            &mut BudgetReservation::new(None),
        )
        .expect("a zero declaration is not a refusal");
        assert_eq!(got, some);
    }

    #[test]
    fn a_read_that_fails_mid_stream_reports_the_error() {
        // A genuine IO error is not a short read. Swallowing it hands the
        // parser a truncated file and calls the result an analysis.
        let data = vec![b'e'; 4000];
        let err = read_capped(
            ChoppyReader::new(data, 256).failing_at(1024),
            Some(10_000),
            None,
            &mut BudgetReservation::new(None),
        )
        .unwrap_err();
        assert!(matches!(err, Error::IoError(_)), "{err:?}");
    }

    #[test]
    fn a_reader_delivering_one_byte_at_a_time_still_reads_everything() {
        // The slowest possible stream: every `read` returns a single byte. It
        // exercises the fill loop's inner accumulation, where a miscounted
        // offset drops or duplicates bytes without ever erroring.
        let data: Vec<u8> = (0..=255u8).cycle().take(1500).collect();
        let got = read_capped(
            ChoppyReader::new(data.clone(), 1),
            Some(10_000),
            Some(1500),
            &mut BudgetReservation::new(None),
        )
        .expect("a byte-at-a-time stream reads fully");
        assert_eq!(got, data, "the bytes came back reordered or short");
    }

    #[test]
    fn read_capped_bounds_the_actual_read() {
        // A stream larger than the cap is rejected from the ACTUAL bytes — this
        // is what closes the "file grew after discovery" size-budget bypass; the
        // discovery-time metadata() size is never consulted here.
        let data = vec![b'x'; 5000];
        assert!(matches!(
            read_capped(
                data.as_slice(),
                Some(1000),
                None,
                &mut BudgetReservation::new(None)
            )
            .unwrap_err(),
            Error::ParseError { .. }
        ));
        // At/under cap and no-cap both read fully.
        assert_eq!(
            read_capped(
                data.as_slice(),
                Some(5000),
                None,
                &mut BudgetReservation::new(None)
            )
            .unwrap()
            .len(),
            5000
        );
        assert_eq!(
            read_capped(
                &b"hi"[..],
                Some(1000),
                None,
                &mut BudgetReservation::new(None)
            )
            .unwrap(),
            b"hi"
        );
        assert_eq!(
            read_capped(
                data.as_slice(),
                None,
                None,
                &mut BudgetReservation::new(None)
            )
            .unwrap()
            .len(),
            5000
        );
    }

    #[test]
    fn request_shaped_interfaces_scoped_by_imports_not_global() {
        // `b` defines a request-shaped interface; `a` imports it; `c` neither
        // defines nor imports it. `a`'s scoped set includes the name; `c` must
        // not appear — no workspace-global contamination across packages.
        let b = make_parsed_file(
            Language::TypeScript,
            "pkg/b.ts",
            "export interface AuthedReq { user: string; headers: Record<string,string>; }\n",
        );
        let mut a = make_parsed_file(
            Language::TypeScript,
            "pkg/a.ts",
            "import { AuthedReq } from './b';\nexport function h(r: AuthedReq) { return r.user; }\n",
        );
        // make_parsed_file doesn't run the TS import extractor; set the edge the
        // real pipeline would produce so the resolver joins a → b.
        a.dependencies = vec![Dependency::declared(
            "pkg/a.ts".to_string(),
            "./b".to_string(),
            DependencyType::Imports,
            DependencyStrength::Strong,
        )];
        let c = make_parsed_file(
            Language::TypeScript,
            "other/c.ts",
            "export function g(x: string) { return x; }\n",
        );
        let scoped = scoped_request_shaped_interfaces(
            &[a, b, c],
            std::path::Path::new("/"),
            std::path::Path::new("/"),
            &Default::default(),
        );
        assert!(
            scoped
                .get("pkg/a.ts")
                .is_some_and(|s| s.contains("AuthedReq")),
            "a imports the shaped interface → in scope: {scoped:?}",
        );
        assert!(
            !scoped.contains_key("other/c.ts"),
            "c neither defines nor imports it → not promoted: {scoped:?}",
        );
    }

    // A module exports BOTH a request-shaped interface AND an unrelated symbol;
    // the consumer imports ONLY the unrelated symbol → the request interface must
    // NOT be promoted (per-symbol scoping, not per-module).
    #[test]
    fn request_shape_promoted_only_for_the_imported_symbol() {
        let b = make_parsed_file(
            Language::TypeScript,
            "pkg/b.ts",
            "export interface AuthedReq { user: string; headers: Record<string,string>; }\n\
             export function helper(x: string) { return x; }\n",
        );
        let mut a = make_parsed_file(
            Language::TypeScript,
            "pkg/a.ts",
            // imports the UNRELATED symbol only — not AuthedReq.
            "import { helper } from './b';\nexport function h(x: string) { return helper(x); }\n",
        );
        a.dependencies = vec![Dependency::declared(
            "pkg/a.ts".to_string(),
            "./b".to_string(),
            DependencyType::Imports,
            DependencyStrength::Strong,
        )];
        let scoped = scoped_request_shaped_interfaces(
            &[a, b],
            std::path::Path::new("/"),
            std::path::Path::new("/"),
            &Default::default(),
        );
        assert!(
            scoped
                .get("pkg/a.ts")
                .is_none_or(|s| !s.contains("AuthedReq")),
            "a imports only `helper` → AuthedReq must NOT be promoted: {scoped:?}",
        );
    }

    // A file whose only request-shaped names are its OWN declarations must NOT
    // appear in the scoped map: the initial per-file extraction already knows
    // them (`local_shaped`), so an entry would only force a redundant
    // state-flow RERUN that produces identical output.
    #[test]
    fn own_declarations_alone_do_not_trigger_a_stateflow_rerun() {
        let a = make_parsed_file(
            Language::TypeScript,
            "pkg/a.ts",
            "interface OwnReq { user: string; headers: Record<string,string>; }\n\
             export function h(r: OwnReq) { return r.user; }\n",
        );
        let scoped = scoped_request_shaped_interfaces(
            &[a],
            std::path::Path::new("/"),
            std::path::Path::new("/"),
            &Default::default(),
        );
        assert!(
            !scoped.contains_key("pkg/a.ts"),
            "own declarations add nothing beyond local_shaped → no rerun entry: {scoped:?}",
        );
    }

    // And when a file BOTH declares and imports, the scoped entry carries only
    // the genuinely-new imported names (the own name is redundant).
    #[test]
    fn scoped_entry_carries_only_imported_names() {
        let b = make_parsed_file(
            Language::TypeScript,
            "pkg/b.ts",
            "export interface AuthedReq { user: string; headers: Record<string,string>; }\n",
        );
        let mut a = make_parsed_file(
            Language::TypeScript,
            "pkg/a.ts",
            "import { AuthedReq } from './b';\n\
             interface OwnReq { user: string; headers: Record<string,string>; }\n\
             export function h(r: AuthedReq, o: OwnReq) { return r.user; }\n",
        );
        a.dependencies = vec![Dependency::declared(
            "pkg/a.ts".to_string(),
            "./b".to_string(),
            DependencyType::Imports,
            DependencyStrength::Strong,
        )];
        let scoped = scoped_request_shaped_interfaces(
            &[a, b],
            std::path::Path::new("/"),
            std::path::Path::new("/"),
            &Default::default(),
        );
        let set = scoped
            .get("pkg/a.ts")
            .expect("imported name creates an entry");
        assert!(set.contains("AuthedReq"), "imported name present: {set:?}");
        assert!(
            !set.contains("OwnReq"),
            "own declaration excluded (covered by local_shaped): {set:?}",
        );
    }

    // A namespace import (`import * as ns`) reaches every export, so the module's
    // request-shaped interface IS in scope.
    #[test]
    fn request_shape_promoted_via_namespace_import() {
        let b = make_parsed_file(
            Language::TypeScript,
            "pkg/b.ts",
            "export interface AuthedReq { user: string; headers: Record<string,string>; }\n",
        );
        let mut a = make_parsed_file(
            Language::TypeScript,
            "pkg/a.ts",
            "import * as mid from './b';\nexport function h(r: mid.AuthedReq) { return r.user; }\n",
        );
        a.dependencies = vec![Dependency::declared(
            "pkg/a.ts".to_string(),
            "./b".to_string(),
            DependencyType::Imports,
            DependencyStrength::Strong,
        )];
        let scoped = scoped_request_shaped_interfaces(
            &[a, b],
            std::path::Path::new("/"),
            std::path::Path::new("/"),
            &Default::default(),
        );
        assert!(
            scoped
                .get("pkg/a.ts")
                .is_some_and(|s| s.contains("AuthedReq")),
            "a does a namespace import → AuthedReq in scope: {scoped:?}",
        );
    }

    // Helper: build a TS consumer that imports from "./b" with the given source,
    // wiring the Imports edge make_parsed_file doesn't extract.
    #[cfg(test)]
    fn ts_consumer(src: &str) -> ParsedFile {
        let mut a = make_parsed_file(Language::TypeScript, "pkg/a.ts", src);
        a.dependencies = vec![Dependency::declared(
            "pkg/a.ts".to_string(),
            "./b".to_string(),
            DependencyType::Imports,
            DependencyStrength::Strong,
        )];
        a
    }

    // A named import with a LOCAL ALIAS annotates with the alias — the promoted
    // name must be the local binding, not the exported name.
    #[test]
    fn request_shape_promoted_under_local_alias() {
        let b = make_parsed_file(
            Language::TypeScript,
            "pkg/b.ts",
            "export interface AuthedReq { user: string; headers: Record<string,string>; }\n",
        );
        let a = ts_consumer(
            "import { AuthedReq as Req } from './b';\nexport function h(r: Req) { return r.user; }\n",
        );
        let scoped = scoped_request_shaped_interfaces(
            &[a, b],
            std::path::Path::new("/"),
            std::path::Path::new("/"),
            &Default::default(),
        );
        let set = scoped.get("pkg/a.ts").cloned().unwrap_or_default();
        assert!(
            set.contains("Req"),
            "alias `Req` (the annotated name) must be in scope: {set:?}"
        );
    }

    // `import type { X as Y }` has the same AST as a value import → alias promoted.
    #[test]
    fn request_shape_promoted_under_import_type_alias() {
        let b = make_parsed_file(
            Language::TypeScript,
            "pkg/b.ts",
            "export interface AuthedReq { user: string; headers: Record<string,string>; }\n",
        );
        let a = ts_consumer(
            "import type { AuthedReq as Req } from './b';\nexport function h(r: Req) { return r.user; }\n",
        );
        let scoped = scoped_request_shaped_interfaces(
            &[a, b],
            std::path::Path::new("/"),
            std::path::Path::new("/"),
            &Default::default(),
        );
        assert!(
            scoped.get("pkg/a.ts").is_some_and(|s| s.contains("Req")),
            "import-type alias `Req` must be in scope: {scoped:?}",
        );
    }

    // A default-EXPORTED request-shaped interface promotes under the consumer's
    // default-import binding.
    #[test]
    fn request_shape_promoted_for_default_export() {
        let b = make_parsed_file(
            Language::TypeScript,
            "pkg/b.ts",
            "export default interface AuthedReq { user: string; headers: Record<string,string>; }\n",
        );
        let a =
            ts_consumer("import Req from './b';\nexport function h(r: Req) { return r.user; }\n");
        let scoped = scoped_request_shaped_interfaces(
            &[a, b],
            std::path::Path::new("/"),
            std::path::Path::new("/"),
            &Default::default(),
        );
        assert!(
            scoped.get("pkg/a.ts").is_some_and(|s| s.contains("Req")),
            "default-exported shaped interface promotes under binding `Req`: {scoped:?}",
        );
    }

    #[test]
    fn import_reachability_memoises_per_source_bounded_memory() {
        use std::cell::RefCell;
        use std::collections::{HashMap, HashSet};
        // Import chain f0 → f1 → f2 → f3.
        let adj = vec![vec![1], vec![2], vec![3], vec![]];
        let mut index: HashMap<String, usize> = HashMap::new();
        for i in 0..4 {
            index.insert(format!("f{i}"), i);
        }
        let ir = ImportReachability {
            adj,
            index,
            reach_cache: RefCell::new(HashMap::<usize, HashSet<usize>>::new()),
            cached_nodes: std::cell::Cell::new(0),
            budget: 1_000, // generous: all sources fit
        };
        // Hammer many pair queries from only THREE distinct sources (f0, f1, f3).
        for _ in 0..50 {
            assert!(ir.reaches("f0", "f3"));
            assert!(ir.reaches("f0", "f2"));
            assert!(ir.reaches("f1", "f3"));
            assert!(!ir.reaches("f3", "f0")); // f3 has no outgoing edges
        }
        // Auxiliary memory is bounded by DISTINCT SOURCES queried, never by the
        // number of pair queries — one memoised reachable set per source.
        assert_eq!(
            ir.reach_cache.borrow().len(),
            3,
            "exactly one memoised set per distinct source (f0, f1, f3)",
        );
    }

    #[test]
    fn import_reachability_caps_memory_and_stays_correct_over_budget() {
        use std::cell::{Cell, RefCell};
        use std::collections::{HashMap, HashSet};
        // Dense-ish graph: a long chain of N nodes (each i → i+1). Every node is a
        // distinct reachable source with a large reachable set — the pathological
        // O(V²) case for a per-source cache.
        const N: usize = 300;
        let adj: Vec<Vec<usize>> = (0..N)
            .map(|i| if i + 1 < N { vec![i + 1] } else { vec![] })
            .collect();
        let mut index: HashMap<String, usize> = HashMap::new();
        for i in 0..N {
            index.insert(format!("f{i}"), i);
        }
        // A TIGHT budget: far below the O(V²) a full per-source cache would use.
        let budget = 500usize;
        let ir = ImportReachability {
            adj,
            index,
            reach_cache: RefCell::new(HashMap::<usize, HashSet<usize>>::new()),
            cached_nodes: Cell::new(0),
            budget,
        };
        // Query reachability from EVERY source to a MIDDLE node — most sources
        // fall past the budget onto the on-demand path, and the target yields
        // both true (i ≤ mid: chain-reachable, or the node itself) and false
        // (i > mid: the chain only goes forward).
        let mid = N / 2;
        for i in 0..N {
            let expected = i <= mid;
            assert_eq!(
                ir.reaches(&format!("f{i}"), &format!("f{mid}")),
                expected,
                "reachability must stay correct past the cache budget (source f{i})",
            );
        }
        // Retained memory is explicitly bounded: total cached nodes never exceeds
        // the budget by more than one source's set (the set that tipped it over).
        let retained: usize = ir.reach_cache.borrow().values().map(|s| s.len()).sum();
        assert!(
            retained <= budget + N,
            "retained cache nodes ({retained}) must stay bounded by the budget ({budget}), not O(V²)",
        );
        assert_eq!(
            ir.cached_nodes.get(),
            retained,
            "counter must track retained nodes"
        );
    }

    #[test]
    fn state_flow_resolution_scales_with_many_injectors() {
        use crate::models::{StateFlowPoint, StateFlowType};
        // Many distinct injector functions + a large import chain: exercises the
        // memoised reachability at scale. With the per-pair BFS this was
        // O(pairs·(V+E)); memoised it is O(distinct_sources·(V+E)). Correctness is
        // the observable; the bounded-memory invariant is pinned by the test above.
        const N: usize = 300;
        let mut files: Vec<ParsedFile> = Vec::with_capacity(N);
        let mut import_deps: Vec<Dependency> = Vec::new();
        for i in 0..N {
            let path = format!("f{i}.py");
            let mut pf = make_parsed_file(Language::Python, &path, "x = 1\n");
            // Each file: one inject + one extract, all sharing key "user".
            pf.state_flow_points = vec![
                StateFlowPoint {
                    flow_type: StateFlowType::Inject,
                    type_name: "user".to_string(),
                    file_path: path.clone(),
                    line_number: 1,
                    enclosing_function: format!("{path}::inj{i}"),
                    signals: Default::default(),
                },
                StateFlowPoint {
                    flow_type: StateFlowType::Extract,
                    type_name: "user".to_string(),
                    file_path: path.clone(),
                    line_number: 2,
                    enclosing_function: format!("{path}::ext{i}"),
                    signals: Default::default(),
                },
            ];
            files.push(pf);
            if i + 1 < N {
                import_deps.push(Dependency::declared(
                    path,
                    format!("f{}.py", i + 1),
                    DependencyType::Imports,
                    DependencyStrength::Strong,
                ));
            }
        }
        let mut deps = Vec::new();
        // Generous cap so nothing truncates: proves the whole product resolves.
        let res = resolve_state_flow_with_deps_capped(
            &mut files,
            &[],
            &import_deps,
            &mut deps,
            usize::MAX,
            std::path::Path::new("/"),
            std::path::Path::new("/"),
            &Default::default(),
        );
        // Same-file inject↔extract are Medium (same file) → main-graph edges, one
        // per file. Cross-file pairs add more; assert we got a sane, non-trivial
        // result and the run completed.
        assert!(
            res.main_dependencies.len() >= N,
            "expected ≥{N} state-inject edges (≥ one per file), got {}",
            res.main_dependencies.len(),
        );
        assert!(
            res.partial_notes.is_empty(),
            "generous cap must not truncate"
        );
    }

    #[test]
    fn state_flow_point_work_scales_with_points_not_pairs_times_points() {
        use crate::models::{StateFlowPoint, StateFlowType};
        // ONE inject group with MANY repeated points, and MANY counterpart extract
        // groups. The cap bounds the PAIRS evaluated, and the per-point tier is
        // fanned out ONCE per point after pairing — so point work is O(points),
        // not O(pairs × points). The old code updated every point of both groups
        // on every pair → CAP × INJ_POINTS writes.
        const INJ_POINTS: usize = 1000;
        const EXTRACTS: usize = 50;
        const CAP: usize = 10;
        let mk = |flow, func: String| StateFlowPoint {
            flow_type: flow,
            type_name: "user".to_string(),
            file_path: "app.py".to_string(),
            line_number: 1,
            enclosing_function: func,
            signals: Default::default(),
        };
        let mut points = Vec::new();
        // One inject function with INJ_POINTS points → a single group of that size.
        for _ in 0..INJ_POINTS {
            points.push(mk(StateFlowType::Inject, "app.py::inj".to_string()));
        }
        // Many distinct extract functions → many single-point groups.
        for i in 0..EXTRACTS {
            points.push(mk(StateFlowType::Extract, format!("app.py::ext_{i}")));
        }
        let mut f = make_parsed_file(Language::Python, "app.py", "x = 1\n");
        f.state_flow_points = points;

        let mut deps = Vec::new();
        let res = resolve_state_flow_with_deps_capped(
            &mut [f],
            &[],
            &[],
            &mut deps,
            CAP,
            std::path::Path::new("/"),
            std::path::Path::new("/"),
            &Default::default(),
        );

        // Pairs are bounded by the cap EXACTLY (the break iteration is not counted).
        assert_eq!(
            res.pairs_examined, CAP,
            "pairs_examined must equal the cap exactly"
        );

        // The inject group's points are written ONCE (INJ_POINTS), plus one write
        // for each of the CAP evaluated extract groups. Crucially this is FAR less
        // than the old CAP × INJ_POINTS, so per-point work is decoupled from pairs.
        assert_eq!(
            res.point_tier_updates,
            INJ_POINTS + CAP,
            "each point written once → O(points), not O(pairs × points)",
        );
        assert!(
            res.point_tier_updates < CAP * INJ_POINTS,
            "point work must not scale with pairs × points ({} vs old ~{})",
            res.point_tier_updates,
            CAP * INJ_POINTS,
        );
    }

    #[test]
    fn state_flow_capped_walk_is_bounded_by_cap_not_the_full_product() {
        use crate::models::{StateFlowPoint, StateFlowType};
        // Large INVERSION-ONLY sets: 50 distinct inject functions × 50 distinct
        // extract functions on one key = 2500 unique pairs, all rank-2
        // (inversion/inversion). Default signals → Inversion strategy → no
        // evidence, so every pair lands in the LAST combo. The old code re-scanned
        // the full product for ranks 0 and 1 (all no-ops) before the capped rank-2
        // pass; the bucketed walk visits only the concrete inversion×inversion
        // combo and stops at the cap.
        const N: usize = 50;
        let mk = |flow, func: String| StateFlowPoint {
            flow_type: flow,
            type_name: "user".to_string(),
            file_path: "app.py".to_string(),
            line_number: 1,
            enclosing_function: func,
            signals: Default::default(),
        };
        let mut points = Vec::new();
        for i in 0..N {
            points.push(mk(StateFlowType::Inject, format!("app.py::inj_{i}")));
            points.push(mk(StateFlowType::Extract, format!("app.py::ext_{i}")));
        }
        let mut f = make_parsed_file(Language::Python, "app.py", "x = 1\n");
        f.state_flow_points = points;

        const CAP: usize = 10;
        let mut deps = Vec::new();
        let res = resolve_state_flow_with_deps_capped(
            &mut [f],
            &[],
            &[],
            &mut deps,
            CAP,
            std::path::Path::new("/"),
            std::path::Path::new("/"),
            &Default::default(),
        );

        let full_product = N * N; // 2500
        assert!(
            res.pairs_examined <= CAP + 1,
            "capped walk must examine ≤cap combinations ({}), not the full {} product; examined {}",
            CAP,
            full_product,
            res.pairs_examined,
        );
        assert!(
            res.partial_notes
                .iter()
                .any(|n| n.stage == "state_flow_pairs"),
            "exceeding the cap must surface a truncation note",
        );
    }

    #[test]
    fn state_flow_truncation_emits_structured_partial_note() {
        use crate::models::{StateFlowPoint, StateFlowType};
        let mk = |flow, func: &str| StateFlowPoint {
            flow_type: flow,
            type_name: "user".to_string(),
            file_path: "app.py".to_string(),
            line_number: 1,
            enclosing_function: format!("app.py::{func}"),
            signals: Default::default(),
        };
        // One key "user", two DISTINCT inject functions + one extract function =
        // 2 unique function pairs. A cap of 1 truncates; a generous cap does not.
        let points = vec![
            mk(StateFlowType::Inject, "inj_a"),
            mk(StateFlowType::Inject, "inj_b"),
            mk(StateFlowType::Extract, "ext_a"),
        ];

        let mut f1 = make_parsed_file(Language::Python, "app.py", "x = 1\n");
        f1.state_flow_points = points.clone();
        let mut deps1 = Vec::new();
        let truncated = resolve_state_flow_with_deps_capped(
            &mut [f1],
            &[],
            &[],
            &mut deps1,
            1,
            std::path::Path::new("/"),
            std::path::Path::new("/"),
            &Default::default(),
        );
        assert!(
            truncated
                .partial_notes
                .iter()
                .any(|n| n.stage == "state_flow_pairs"),
            "truncation must surface a structured partial note, not just a log: {:?}",
            truncated.partial_notes,
        );

        let mut f2 = make_parsed_file(Language::Python, "app.py", "x = 1\n");
        f2.state_flow_points = points;
        let mut deps2 = Vec::new();
        let complete = resolve_state_flow_with_deps_capped(
            &mut [f2],
            &[],
            &[],
            &mut deps2,
            100,
            std::path::Path::new("/"),
            std::path::Path::new("/"),
            &Default::default(),
        );
        assert!(
            complete.partial_notes.is_empty(),
            "a cap that isn't reached must leave the result marked complete: {:?}",
            complete.partial_notes,
        );
    }

    #[test]
    fn deeply_nested_source_does_not_overflow_the_stack() {
        use std::fs;
        // Each snippet drives an AST helper (pattern descent / declarator
        // unwrap / dotted-path) past the depth where a recursive implementation
        // would overflow the blocking-worker stack, while staying FAR below
        // DEFAULT_MAX_FILE_SIZE. The test COMPLETING is the proof: a recursive
        // implementation would abort the whole process (SIGSEGV), not just fail
        // — so these helpers must stay iterative.
        //
        // HIGH-depth cases (pattern / declarator): parsing + extraction stays
        // LINEAR, so we push them to a depth that overflows recursion outright.
        const DEEP: usize = 18_000;
        // MODERATE-depth cases (dotted chains): these exercise the *_dotted_path
        // conversions, but a full parse of a deep member chain is bottlenecked by
        // tree-sitter's O(depth) `Node::parent()` used pervasively in extraction
        // (a separate quadratic, not this recursion fix), so they run at a depth
        // that proves the iterative helper without paying O(N²).
        const CHAIN: usize = 6_000;
        let dot = ".b".repeat(CHAIN);
        let cases: Vec<(&str, String)> = vec![
            // --- LINEAR, DEEP: explicit-stack pattern / declarator conversions ---
            // Nested destructuring patterns (collect_*_assignment_targets).
            (
                "py",
                format!("{}x{} = t\n", "(".repeat(DEEP), ")".repeat(DEEP)),
            ),
            (
                "rs",
                format!(
                    "fn f() {{ let {}x{} = t; }}\n",
                    "(".repeat(DEEP),
                    ")".repeat(DEEP)
                ),
            ),
            // Deeply-nested C/C++ declarator (extract_declarator_name unwrap).
            ("c", format!("int {}x;\n", "*".repeat(DEEP))),
            ("cpp", format!("int {}x;\n", "*".repeat(DEEP))),
            // --- MODERATE, dotted chains: *_dotted_path iterative descent ---
            ("py", format!("a{dot} = 1\n")),
            ("js", format!("a{dot} = 1;\n")),
            ("ts", format!("a{dot} = 1;\n")),
            ("go", format!("package m\nfunc f() {{ a{dot} = 1 }}\n")),
            (
                "java",
                format!("class C {{ void f() {{ a{dot} = 1; }} }}\n"),
            ),
            ("cs", format!("class C {{ void F() {{ a{dot} = 1; }} }}\n")),
            (
                "adb",
                format!(
                    "procedure F is begin A{} := 1; end F;\n",
                    ".B".repeat(CHAIN)
                ),
            ),
        ];
        let dir =
            std::env::temp_dir().join(format!("muundo-deep-{}-{}", std::process::id(), line!()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        for (i, (ext, src)) in cases.iter().enumerate() {
            let f = dir.join(format!("f{i}.{ext}"));
            fs::write(&f, src).unwrap();
            // Must return (Ok or a clean parse skip) — never abort the process.
            let _ = parse_file(&f);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn state_flow_truncation_prioritises_evidence_pairs() {
        use crate::models::{StateFlowPoint, StateFlowSignals, StateFlowStrategy, StateFlowType};
        let mk = |flow, func: &str, strat: StateFlowStrategy| StateFlowPoint {
            flow_type: flow,
            type_name: "user".to_string(),
            file_path: "app.py".to_string(),
            line_number: 1,
            enclosing_function: format!("app.py::{func}"),
            signals: StateFlowSignals {
                strategy: strat,
                ..Default::default()
            },
        };
        use StateFlowStrategy::{Evidence, Inversion};
        use StateFlowType::{Extract, Inject};
        // 2 evidence + 1 inversion injectors × 2 evidence + 1 inversion extractors.
        // Ranks: evidence/evidence = 2×2 = 4, mixed = 4, inversion/inversion = 1.
        let points = vec![
            mk(Inject, "einj1", Evidence),
            mk(Inject, "einj2", Evidence),
            mk(Inject, "iinj", Inversion),
            mk(Extract, "eext1", Evidence),
            mk(Extract, "eext2", Evidence),
            mk(Extract, "iext", Inversion),
        ];
        let mut f = make_parsed_file(Language::Python, "app.py", "x = 1\n");
        f.state_flow_points = points;
        let mut files = [f];
        let mut deps = Vec::new();
        // Cap = exactly the 4 evidence/evidence pairs: nothing weaker may run.
        let res = resolve_state_flow_with_deps_capped(
            &mut files,
            &[],
            &[],
            &mut deps,
            4,
            std::path::Path::new("/"),
            std::path::Path::new("/"),
            &Default::default(),
        );
        assert!(
            !res.partial_notes.is_empty(),
            "9 pairs > cap 4 must truncate"
        );
        let pts = &files[0].state_flow_points;
        let matched = |func: &str| {
            pts.iter()
                .find(|p| p.enclosing_function == format!("app.py::{func}"))
                .map(|p| p.signals.matched_to_counterpart)
                .unwrap()
        };
        // Every evidence/evidence pair ran → all four evidence points matched.
        assert!(
            matched("einj1") && matched("einj2") && matched("eext1") && matched("eext2"),
            "all evidence points must be matched (their EE pairs were prioritised)",
        );
        // Inversion points appear ONLY in mixed/inversion pairs — dropped by the
        // cap. If any weaker pair had preempted an EE pair they'd be matched.
        assert!(
            !matched("iinj") && !matched("iext"),
            "inversion points must be skipped — every EE pair ran before any weaker pair",
        );
    }

    #[test]
    fn ts_strategy_parse_opt_rejects_unknown() {
        use TsStateflowStrategy::*;
        assert_eq!(TsStateflowStrategy::parse_opt(None).unwrap(), Evidence);
        assert_eq!(TsStateflowStrategy::parse_opt(Some("")).unwrap(), Evidence);
        assert_eq!(
            TsStateflowStrategy::parse_opt(Some("  ")).unwrap(),
            Evidence
        );
        assert_eq!(
            TsStateflowStrategy::parse_opt(Some("Evidence")).unwrap(),
            Evidence
        );
        assert_eq!(
            TsStateflowStrategy::parse_opt(Some("INVERSION")).unwrap(),
            Inversion
        );
        // Unknown → error naming the value, never a silent default.
        assert!(TsStateflowStrategy::parse_opt(Some("inverison")).is_err());
    }

    #[test]
    fn truncate_chars_never_panics_on_multibyte_boundary() {
        // '€' is 3 bytes at indices 199,200,201 — a bare `&s[..200]` would panic
        // here because 200 is not a char boundary.
        let s = format!("{}€tail", "a".repeat(199));
        let out = truncate_chars(&s, 200);
        assert!(out.ends_with('…'));
        // Cut happened *before* the split multibyte char, not through it.
        assert!(out.starts_with(&"a".repeat(199)));
        assert!(!out.contains('€'));
    }

    #[test]
    fn a_snippet_is_the_source_the_node_actually_covers() {
        // The snippet is what the entry-point classifier searches for
        // `@app.route` and friends, so a snippet cut short or offset decides
        // which functions count as attacker-facing.
        let src = "def f():\n    return 1\n";
        let mut p = tree_sitter::Parser::new();
        p.set_language(&tree_sitter_python::LANGUAGE.into())
            .unwrap();
        let tree = p.parse(src, None).unwrap();
        let func = tree.root_node().child(0).expect("a function node");
        assert_eq!(node_snippet(func, src).as_deref(), Some(src.trim_end()));
    }

    #[test]
    fn a_long_snippet_is_capped_on_a_character_boundary() {
        // The cut lands at byte 497. A multibyte character straddling it makes
        // a plain slice panic, and walking the wrong way overshoots the cap —
        // both of which look like a crash or a silently wrong snippet rather
        // than a truncation.
        let mut p = tree_sitter::Parser::new();
        p.set_language(&tree_sitter_python::LANGUAGE.into())
            .unwrap();

        // `def f():\n    x = "…"` — pad so a `€` straddles byte 497.
        let head = "def f():\n    x = \"";
        let pad = 497 - head.len() - 2; // leave `€` across the cut
        let src = format!("{head}{}€{}\"\n", "a".repeat(pad), "b".repeat(400));
        let tree = p.parse(&src, None).unwrap();
        let func = tree.root_node().child(0).expect("a function node");
        let snippet = node_snippet(func, &src).expect("a snippet");

        assert!(
            snippet.len() <= 500,
            "the cap was overshot: {} bytes",
            snippet.len()
        );
        assert!(
            snippet.ends_with("..."),
            "a truncated snippet says so: {:?}",
            &snippet[snippet.len().saturating_sub(8)..]
        );
        let kept = &snippet[..snippet.len() - 3];
        assert!(
            src.starts_with(kept),
            "the kept part is not a prefix of the source"
        );
        assert!(
            !kept.ends_with('€'),
            "the cut kept a character it should have dropped"
        );
        // And it must keep the room it has. Backing off one character is the
        // point; backing off to nothing produces a snippet the classifier can
        // search forever without finding the decorator that is right there.
        assert!(
            kept.len() >= 497 - 4,
            "the cut kept only {} of the 497 available bytes",
            kept.len()
        );
    }

    #[test]
    fn a_snippet_of_nothing_is_no_snippet() {
        // An empty or out-of-range node range must yield `None` rather than an
        // empty string: the classifier treats a present-but-empty snippet as
        // evidence it searched, and finds nothing in it forever.
        let src = "def f():\n    pass\n";
        let mut p = tree_sitter::Parser::new();
        p.set_language(&tree_sitter_python::LANGUAGE.into())
            .unwrap();
        let tree = p.parse(src, None).unwrap();
        // The root of an EMPTY parse has an empty range.
        let empty_tree = p.parse("", None).unwrap();
        assert_eq!(node_snippet(empty_tree.root_node(), ""), None);
        // A node measured against a shorter source is out of range.
        let func = tree.root_node().child(0).expect("a function node");
        assert_eq!(
            node_snippet(func, "x"),
            None,
            "a range past the source must not be sliced"
        );
    }

    #[test]
    fn a_node_reaching_the_last_byte_of_the_source_is_still_a_snippet() {
        // The range check refuses a range that ends PAST the source. A node
        // ending exactly at the final byte is in range — and it is the ordinary
        // case for the last item in a file with no trailing newline. Refusing
        // it drops that entity's snippet, and with it any route decorator on it.
        let src = "def f():\n    return 1";
        let mut p = tree_sitter::Parser::new();
        p.set_language(&tree_sitter_python::LANGUAGE.into())
            .unwrap();
        let tree = p.parse(src, None).unwrap();
        let func = tree.root_node().child(0).expect("a function node");
        assert_eq!(
            func.byte_range().end,
            src.len(),
            "the fixture must reach the last byte"
        );
        assert_eq!(node_snippet(func, src).as_deref(), Some(src));
    }

    #[test]
    fn a_cpp_header_is_told_apart_from_a_c_one() {
        // A `.h` carries no language in its name, so this heuristic picks the
        // grammar. Guess C for a C++ header and every class in it disappears
        // from the report; guess C++ for a C header and the parse is wrong the
        // other way. Eleven mutations of it went unnoticed.
        for cpp in [
            "int f(); // uses Ns::Thing\n",
            "class Widget { };\n",
            "namespace ns { }\n",
            "template <typename T> struct S {};\n",
            "class A { public: int x; };\n",
            "class A { private: int x; };\n",
            "class A { protected: int x; };\n",
            "struct A { virtual void f(); };\n",
            "struct A { bool operator==(const A&) const; };\n",
        ] {
            assert!(
                looks_like_cpp_header(cpp.as_bytes()),
                "not recognised as C++: {cpp:?}"
            );
        }

        for c in [
            "int add(int a, int b);\n",
            "struct point { int x; int y; };\n",
            "#define MAX 10\nvoid f(void);\n",
            "typedef unsigned long size_type;\n",
        ] {
            assert!(
                !looks_like_cpp_header(c.as_bytes()),
                "wrongly read as C++: {c:?}"
            );
        }
    }

    #[test]
    fn an_identifier_that_merely_starts_with_a_keyword_is_not_one() {
        // `class_id`, `templates`, `publicity` are ordinary C identifiers. The
        // heuristic checks BOTH word edges; dropping either turns a large
        // fraction of plain C headers into C++ ones.
        for c in [
            "int class_id;\n",
            "int myclass;\n",
            "int template_index;\n",
            "int publicity;\n",
            "int reprivate;\n",
            "void operator_helper(void);\n",
        ] {
            assert!(
                !looks_like_cpp_header(c.as_bytes()),
                "wrongly read as C++: {c:?}"
            );
        }
    }

    /// The name `expression_callable_name` derives for the FIRST arrow function
    /// in a JS snippet, or `None` when it has no binding to take a name from.
    fn arrow_name(src: &'static str) -> Option<String> {
        let mut p = tree_sitter::Parser::new();
        p.set_language(&tree_sitter_javascript::LANGUAGE.into())
            .unwrap();
        let tree = p.parse(src, None).unwrap();
        let mut found = None;
        walk_tree(tree.root_node(), &mut |n| {
            if found.is_none()
                && (n.kind() == "arrow_function" || n.kind() == "function_expression")
            {
                found = expression_callable_name(n, src).map(|c| c.into_owned());
            }
        });
        found
    }

    #[test]
    fn an_arrow_function_takes_the_name_it_is_bound_to() {
        // An arrow has no name of its own, so it borrows one from where it is
        // bound. Without that, every `const handler = () => {}` is an anonymous
        // node: it cannot be an entity, cannot carry a metric, and cannot be the
        // caller of anything — which is most of a modern JS or TS codebase.
        assert_eq!(
            arrow_name("const handler = () => {};").as_deref(),
            Some("handler")
        );
        assert_eq!(arrow_name("let f;\nf = () => {};").as_deref(), Some("f"));
        assert_eq!(
            arrow_name("obj.onClick = () => {};").as_deref(),
            Some("obj::onClick"),
            "a member assignment names the arrow after the property, UNDER the \
             object it is assigned to: it is called `obj.onClick(…)`, and a file \
             may well declare a plain `onClick` beside it",
        );
        assert_eq!(
            arrow_name("this.onClick = () => {};").as_deref(),
            Some("onClick"),
            "`this` adds nothing: the class the assignment is written in scopes it",
        );
        assert_eq!(
            arrow_name("const o = { render: () => {} };").as_deref(),
            Some("o::render"),
            "an object property names the arrow after its key, UNDER the name \
             the object is bound to: it is called `o.render(…)`, and `render` \
             alone is a name the receiver `o` scopes nothing of",
        );
        assert_eq!(
            arrow_name("class C { onTick = () => {}; }").as_deref(),
            Some("onTick"),
            "a class field names the arrow after the field"
        );
    }

    #[test]
    fn an_arrow_with_no_binding_borrows_no_name() {
        // A bare inline callback belongs to its enclosing named function.
        // Inventing a name for it would file a call under an entity nobody
        // wrote, and the shared resolver would stop walking out to the real one.
        assert_eq!(arrow_name("arr.map(x => x + 1);"), None);
        assert_eq!(arrow_name("run(() => {});"), None);
        // A destructuring binding names no single callable either.
        assert_eq!(
            arrow_name("const [a] = [() => {}];"),
            None,
            "a destructured binding is not a name for the arrow"
        );
    }

    // ── The memory budget ───────────────────────────────────────────────────
    //
    // This is what decides whether a large tree is analysed or refused. Too
    // strict and a workload that fits is turned away; too loose and the process
    // is killed by the OS mid-analysis, which is the same as no analysis but
    // slower and harder to explain.

    #[test]
    fn a_fresh_budget_has_all_of_its_capacity_and_nothing_accounted_for() {
        let b = ByteBudget::new(1_000);
        assert_eq!(b.available(), 1_000);
        assert_eq!(b.in_flight(), 0);
        assert_eq!(b.observed(), 0);
        assert_eq!(b.committed(), 0);
    }

    #[test]
    fn a_speculative_claim_takes_capacity_and_giving_it_back_restores_it() {
        // A claim that did not reduce `available` would let every reader claim
        // the whole budget at once; a release that did not restore it would
        // starve the readers that come after.
        let b = ByteBudget::new(1_000);
        assert_eq!(b.reserve_speculative(400), 400);
        assert_eq!(b.available(), 600);
        assert_eq!(b.in_flight(), 400);
        b.release(400);
        assert_eq!(b.available(), 1_000, "released capacity was not returned");
        assert_eq!(b.in_flight(), 0);
    }

    #[test]
    fn a_speculative_claim_is_granted_only_up_to_what_is_left() {
        // Speculation is a request, not a demand: asking for more than exists
        // returns what exists. Granting the full ask would put the budget over
        // its own ceiling before a byte had been read.
        let b = ByteBudget::new(1_000);
        assert_eq!(b.reserve_speculative(800), 800);
        let second = b.reserve_speculative(500);
        assert!(second <= 200, "granted {second} with only 200 left");
        assert!(b.available() <= 1_000 && b.in_flight() <= 1_000);
        assert_eq!(b.reserve_speculative(0), 0, "a zero request claims nothing");
    }

    #[test]
    fn observed_bytes_are_counted_and_uncounted_symmetrically() {
        // `observed` is what PROVES a breach — bytes seen on the wire. A reader
        // that hands them back after a failed read must un-record them, or the
        // workload is condemned for bytes that no longer exist.
        let b = ByteBudget::new(1_000);
        b.add_observed(300);
        assert_eq!(b.observed(), 300);
        b.add_observed(0);
        assert_eq!(b.observed(), 300, "a zero add must not disturb the count");
        b.drop_observed(300);
        assert_eq!(b.observed(), 0, "returned bytes were not un-recorded");
    }

    /// Two concurrent reads through the real read path, against a budget with
    /// barely enough room, are not refused.
    ///
    /// `read_capped` is what every analysed file goes through: it claims the
    /// declared length speculatively, reads, and promotes what arrived to
    /// observed. This runs two of them at once with a transition held open in
    /// the middle, and requires both to be answered without the budget latching.
    ///
    /// **It does not reproduce the holder/observed interleaving**, and was
    /// checked against the code before the fix, where it also passes: the
    /// declared-length path claims SPECULATIVELY, which never parks, so the two
    /// readers do not reach the state the race needs. Staging that through
    /// `read_capped` means driving it into the probe loop with capacity
    /// exhausted at a precise moment; the race itself is pinned by
    /// `a_reader_mid_transition_does_not_condemn_a_waiting_holder`, which drives
    /// the reservation directly and fails on the unfixed order with
    /// `aggregate source bytes 115 exceed max_total_bytes 100`.
    #[test]
    fn two_concurrent_reads_against_a_tight_budget_are_not_refused() {
        use std::sync::mpsc;
        use std::sync::{Arc, Barrier};

        let budget = Arc::new(ByteBudget::new(100));
        assert_eq!(budget.reserve_speculative(30), 30, "the tightening claim");
        let ready = Arc::new(Barrier::new(2));
        let (paused_tx, paused_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let (waited_tx, waited_rx) = mpsc::channel::<Result<Vec<u8>>>();

        let waiter = {
            let budget = Arc::clone(&budget);
            let ready = Arc::clone(&ready);
            std::thread::spawn(move || {
                let mut reservation = BudgetReservation::new(Some(&budget));
                // Its own 30 bytes first, then a read that needs 45 more.
                reservation.grow_observed(30).expect("its own share fits");
                ready.wait();
                let out = read_capped(
                    std::io::Cursor::new(vec![b'x'; 45]),
                    Some(1000),
                    Some(45),
                    &mut reservation,
                );
                let _ = waited_tx.send(out);
                drop(reservation);
            })
        };

        let active = {
            let budget = Arc::clone(&budget);
            let ready = Arc::clone(&ready);
            std::thread::spawn(move || {
                ready.wait();
                std::thread::sleep(std::time::Duration::from_millis(50));
                test_hooks::set_observe_pause(Box::new(move || {
                    let _ = paused_tx.send(());
                    let _ = release_rx.recv_timeout(std::time::Duration::from_secs(10));
                }));
                let mut reservation = BudgetReservation::new(Some(&budget));
                let out = read_capped(
                    std::io::Cursor::new(vec![b'y'; 40]),
                    Some(1000),
                    Some(40),
                    &mut reservation,
                );
                test_hooks::clear_observe_pause();
                drop(reservation);
                out
            })
        };

        paused_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the active read must reach its transition");
        std::thread::sleep(std::time::Duration::from_millis(100));
        let _ = release_tx.send(());
        let _ = active.join().unwrap();
        budget.release(30);

        let waited = waited_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the waiting read must be answered once capacity exists");
        waiter.join().unwrap();

        assert!(
            waited.is_ok(),
            "a read must not be refused for an interleaving with a reader that \
             was still alive: {waited:?}",
        );
        assert!(
            !budget.blown.load(std::sync::atomic::Ordering::Acquire),
            "and the budget must not be latched by one",
        );
    }

    /// A reader mid-transition must not make a waiter condemn the workload.
    ///
    /// The all-holders-parked proof reads two counters: how many reservations
    /// hold observed bytes, and how many of those are parked. Updating the
    /// bytes and the holder separately left a window where a live reader's
    /// bytes were counted globally while the reader itself was not — so a
    /// parked waiter saw every REGISTERED holder parked, added bytes belonging
    /// to a reader that was about to register, and latched a breach that had
    /// not happened. The workload was refused for an interleaving.
    ///
    /// Staged, not raced: the pause runs INSIDE the transition, so the window
    /// is as wide as the test wants. The waiter must be waiting on capacity,
    /// not deciding on a half-applied state — and once the active reader gives
    /// its bytes back, the waiter must go through with no sticky failure.
    #[test]
    fn a_reader_mid_transition_does_not_condemn_a_waiting_holder() {
        use std::sync::mpsc;
        use std::sync::{Arc, Barrier};

        // Sized so the waiter actually WAITS and cannot prove anything alone:
        //   a third party parks 30 of capacity, so the budget is tight;
        //   B observes 30, then asks for 45 — 105 > 100, so it waits, while
        //   its own 30+45 = 75 proves nothing;
        //   A then observes 40, which fits (60+40 = 100) and is A's FIRST
        //   observed transition — the one this test holds open.
        // An earlier version had the waiter succeed outright: nothing else held
        // capacity, so it never reached the decision under test.
        let budget = Arc::new(ByteBudget::new(100));
        assert_eq!(budget.reserve_speculative(30), 30, "the tightening claim");
        let ready = Arc::new(Barrier::new(2));
        let (paused_tx, paused_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();

        // The waiter answers through a channel, so a regression shows up as a
        // deadline rather than as a suite that never finishes.
        let (waited_tx, waited_rx) = mpsc::channel::<Result<()>>();
        let waiter = {
            let budget = Arc::clone(&budget);
            let ready = Arc::clone(&ready);
            std::thread::spawn(move || {
                let mut reservation = BudgetReservation::new(Some(&budget));
                reservation.grow_observed(30).expect("its own share fits");
                ready.wait();
                let grown = reservation.grow_observed(45);
                let _ = waited_tx.send(grown);
                drop(reservation);
            })
        };

        let active = {
            let budget = Arc::clone(&budget);
            let ready = Arc::clone(&ready);
            std::thread::spawn(move || {
                ready.wait();
                // Let the waiter reach its wait before the transition opens.
                std::thread::sleep(std::time::Duration::from_millis(50));
                test_hooks::set_observe_pause(Box::new(move || {
                    let _ = paused_tx.send(());
                    let _ = release_rx.recv_timeout(std::time::Duration::from_secs(10));
                }));
                let mut reservation = BudgetReservation::new(Some(&budget));
                let taken = reservation.grow_observed(40);
                test_hooks::clear_observe_pause();
                drop(reservation);
                taken
            })
        };

        // A is mid-transition. Give the waiter every chance to decide wrongly.
        paused_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the active reader must reach its transition");
        std::thread::sleep(std::time::Duration::from_millis(100));
        let _ = release_tx.send(());
        let _ = active.join().unwrap();
        // The tightening claim goes back, so the waiter has capacity to take
        // and its answer is about the DECISION, not about a budget the test
        // never freed.
        budget.release(30);

        let waited = waited_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the waiter must be answered once capacity exists");
        waiter.join().unwrap();

        assert!(
            waited.is_ok(),
            "the waiter must go through once capacity exists, not carry a \
             failure latched while another reader was still alive: {waited:?}",
        );
        assert!(
            !budget.blown.load(std::sync::atomic::Ordering::Acquire),
            "and the budget must not be latched by an interleaving",
        );
    }

    /// An upward `shrink_to` records nothing, and leaves every counter as it
    /// found them.
    ///
    /// Given an `actual` above what it holds, it used to fall through to the
    /// promotion and record observed bytes nobody had capacity for — `observed`
    /// above `held`. `commit` then carried that into the budget's totals for
    /// the rest of the analysis, where nothing could tell it from a real
    /// workload.
    ///
    /// Started from an EMPTY reservation, which is the shape where the error is
    /// largest: nothing is held, so every byte recorded is one too many.
    #[test]
    fn an_upward_shrink_records_nothing_and_leaves_the_counters_alone() {
        use std::sync::atomic::Ordering;

        let budget = ByteBudget::new(1_000);
        {
            let mut reservation = BudgetReservation::new(Some(&budget));
            // Nothing claimed, and then a claim of 500 bytes made sideways.
            reservation.shrink_to(500);

            assert_eq!(
                budget.observed(),
                0,
                "bytes were recorded that no capacity was taken for",
            );
            assert_eq!(budget.in_flight(), 0, "capacity appeared from nowhere");
            assert_eq!(
                budget.holders.load(Ordering::Acquire),
                0,
                "a holder was registered for bytes that do not exist",
            );

            // Committing it must not carry anything either.
            reservation.commit();
        }

        assert_eq!(budget.observed(), 0, "observed");
        assert_eq!(budget.committed(), 0, "committed");
        assert_eq!(budget.in_flight(), 0, "in flight");
        assert_eq!(budget.holders.load(Ordering::Acquire), 0, "holders");
        assert_eq!(
            budget.parked_holders.load(Ordering::Acquire),
            0,
            "parked holders",
        );

        // And the budget still refuses a genuine overrun afterwards.
        let mut reservation = BudgetReservation::new(Some(&budget));
        reservation
            .grow_observed(600)
            .expect("600 fits inside 1000");
        assert!(
            reservation.grow_observed(600).is_err(),
            "1200 against a 1000-byte cap must be refused",
        );
    }

    /// A zero-byte observed claim must leave nothing behind.
    ///
    /// `grow_observed(0)` registered a HOLDER — its first observed claim, by
    /// the count — while adding no bytes. Drop then looked at the
    /// reservation's own `observed`, saw zero, and did not deregister it. The
    /// count was permanently one too high, so `parked_holders >= holders` could
    /// never hold again and the all-holders-parked proof stopped firing for the
    /// rest of the process: the deadlock it exists to break came back, silently,
    /// after any reader had claimed nothing.
    ///
    /// So the zero claim is the setup, and the assertion is that the NEXT
    /// workload still fails promptly instead of hanging.
    #[test]
    fn a_zero_byte_claim_leaves_no_phantom_holder() {
        use std::sync::mpsc;
        use std::sync::{Arc, Barrier};

        let budget = Arc::new(ByteBudget::new(100));

        // The setup: claim nothing, then go away.
        {
            let mut nothing = BudgetReservation::new(Some(&budget));
            nothing.grow_observed(0).expect("claiming nothing succeeds");
        }
        assert_eq!(
            budget.holders.load(std::sync::atomic::Ordering::Acquire),
            0,
            "claiming nothing must register no holder",
        );

        // The assertion: the deadlock proof still works afterwards. Same shape
        // as `two_grown_readers_do_not_wait_for_each_other_forever`.
        let barrier = Arc::new(Barrier::new(2));
        let (tx, rx) = mpsc::channel::<Result<()>>();
        let mut handles = Vec::new();
        for _ in 0..2 {
            let budget = Arc::clone(&budget);
            let barrier = Arc::clone(&barrier);
            let tx = tx.clone();
            handles.push(std::thread::spawn(move || {
                let mut reservation = BudgetReservation::new(Some(&budget));
                let first = reservation.grow_observed(40);
                barrier.wait();
                let grown = first.and_then(|()| reservation.grow_observed(30));
                let _ = tx.send(grown);
                drop(reservation);
            }));
        }
        drop(tx);

        let deadline = std::time::Duration::from_secs(10);
        let first = rx
            .recv_timeout(deadline)
            .expect("a reader must be answered, not parked forever");
        let second = rx.recv_timeout(deadline).expect("and so must the other");
        for h in handles {
            h.join().unwrap();
        }
        assert!(
            [&first, &second]
                .iter()
                .any(|r| matches!(r, Err(Error::LimitExceeded { .. }))),
            "the overrun must still be provable after a zero-byte claim: \
             {first:?} {second:?}",
        );

        // Everything back to zero.
        use std::sync::atomic::Ordering;
        assert_eq!(budget.in_flight(), 0, "capacity");
        assert_eq!(budget.observed(), 0, "observed bytes");
        assert_eq!(budget.holders.load(Ordering::Acquire), 0, "holders");
        assert_eq!(
            budget.parked_holders.load(Ordering::Acquire),
            0,
            "parked holders",
        );
    }

    /// Two readers whose files grow past the cap must not wait for each other
    /// forever.
    ///
    /// A reader proves a breach from bytes that CANNOT go away: what is
    /// committed, plus what it holds itself. Bytes held by ANOTHER live
    /// reservation were excluded, because that reservation might still fail and
    /// hand them back. True — unless every holder is parked waiting, which is
    /// exactly the state two grown files produce: each holds a share that fits
    /// on its own, neither can prove anything, and both wait for capacity only
    /// the other could release. Nothing is cancelled, so nothing ever wakes.
    ///
    /// Staged with a barrier rather than by timing: both threads take their
    /// first share, meet, and only then ask for the growth. The deadline is the
    /// assertion — a wait that outlives it IS the defect.
    #[test]
    fn two_grown_readers_do_not_wait_for_each_other_forever() {
        use std::sync::mpsc;
        use std::sync::{Arc, Barrier};

        // 40 + 40 fits; either growth of 30 does not.
        let budget = Arc::new(ByteBudget::new(100));
        let barrier = Arc::new(Barrier::new(2));
        let (tx, rx) = mpsc::channel::<Result<()>>();

        let mut handles = Vec::new();
        for _ in 0..2 {
            let budget = Arc::clone(&budget);
            let barrier = Arc::clone(&barrier);
            let tx = tx.clone();
            handles.push(std::thread::spawn(move || {
                let mut reservation = BudgetReservation::new(Some(&budget));
                // The declared length, which fits.
                let first = reservation.grow_observed(40);
                barrier.wait();
                // The file grew after it was measured. No cancellation token:
                // the budget must resolve this on its own.
                let grown = first.and_then(|()| reservation.grow_observed(30));
                let _ = tx.send(grown);
                // Abandon, so the counters are checked after the failure.
                drop(reservation);
            }));
        }
        drop(tx);

        // Both answers, promptly. A deadlock shows up as a timeout here.
        let deadline = std::time::Duration::from_secs(10);
        let first = rx
            .recv_timeout(deadline)
            .expect("a reader must be answered, not parked forever");
        let second = rx
            .recv_timeout(deadline)
            .expect("and so must the other one");
        for h in handles {
            h.join().unwrap();
        }

        // At least one is told the workload is over budget; the failure is
        // sticky, so in practice both are.
        let outcomes = [&first, &second];
        assert!(
            outcomes
                .iter()
                .any(|r| matches!(r, Err(Error::LimitExceeded { .. }))),
            "the overrun must be reported as a limit, not as contention: {first:?} {second:?}",
        );
        assert!(
            !outcomes.iter().any(|r| matches!(r, Err(Error::Cancelled))),
            "nothing was cancelled; a cancellation here would be the budget \
             escaping through the wrong door: {first:?} {second:?}",
        );

        // Every abandoned reservation gave back what it held.
        assert_eq!(budget.in_flight(), 0, "capacity was not returned");
        assert_eq!(budget.observed(), 0, "observed bytes were not returned",);
    }

    #[test]
    fn committing_records_the_bytes_the_caller_keeps() {
        // Committed bytes are the half of a breach that cannot be given back.
        let b = ByteBudget::new(1_000);
        b.commit(250);
        assert_eq!(b.committed(), 250);
        b.commit(0);
        assert_eq!(b.committed(), 250);
    }

    #[test]
    fn an_unlimited_budget_never_runs_out() {
        // `u64::MAX` is how "no cap" is expressed. Arithmetic that wrapped here
        // would turn the no-limit case into the strictest one.
        let b = ByteBudget::new(u64::MAX);
        assert_eq!(b.reserve_speculative(1 << 40), 1 << 40);
        assert!(
            b.available() > 0,
            "an unlimited budget reported itself full"
        );
    }

    #[test]
    fn the_reachability_cache_budget_scales_with_the_graph_and_is_never_zero() {
        // The cache holds one reachable-set per source node; the budget is what
        // keeps retained memory O(nodes) instead of O(nodes²). A budget of zero
        // would disable the cache entirely and make the classifier quadratic
        // again — the exact regression it was written to close.
        assert_eq!(
            reach_cache_budget(100),
            DEFAULT_MAX_REACH_CACHE_FACTOR * 100
        );
        assert!(reach_cache_budget(1) >= 1);
        assert!(
            reach_cache_budget(0) >= 1,
            "an empty graph still gets a budget"
        );
        // And it saturates rather than wrapping: a huge graph must not come
        // back with a tiny budget.
        assert!(
            reach_cache_budget(usize::MAX) >= usize::MAX / 2,
            "the multiply wrapped instead of saturating"
        );
    }

    /// A small Python tree with real nesting, for the walkers below.
    fn walk_fixture() -> (tree_sitter::Tree, &'static str) {
        let src =
            "class C:\n    def a(self):\n        return 1\n    def b(self):\n        return 2\n";
        let mut p = tree_sitter::Parser::new();
        p.set_language(&tree_sitter_python::LANGUAGE.into())
            .unwrap();
        (p.parse(src, None).unwrap(), src)
    }

    #[test]
    fn the_walk_visits_every_node_once_in_pre_order() {
        // Every extractor is built on this order: a node is seen before its
        // children, and each subtree is finished before the next sibling
        // starts. A walker that revisits or skips changes what every language
        // extractor finds, in a way that looks like a grammar problem.
        let (tree, _) = walk_fixture();
        let mut seen: Vec<usize> = Vec::new();
        walk_tree(tree.root_node(), &mut |n| seen.push(n.id()));

        // A recursive reference walk — obviously right, and independent.
        fn reference(n: tree_sitter::Node, out: &mut Vec<usize>) {
            out.push(n.id());
            let mut c = n.walk();
            for child in n.children(&mut c) {
                reference(child, out);
            }
        }
        let mut expected = Vec::new();
        reference(tree.root_node(), &mut expected);

        assert_eq!(
            seen, expected,
            "the walk order diverged from a pre-order DFS"
        );
        let unique: std::collections::HashSet<usize> = seen.iter().copied().collect();
        assert_eq!(
            unique.len(),
            seen.len(),
            "a node was visited more than once"
        );
    }

    #[test]
    fn a_walk_started_inside_the_tree_stays_in_its_own_subtree() {
        // The walkers take any node, not just a root. Without the identity
        // guard the cursor climbs out at the end of the subtree and carries on
        // through the siblings — so an extractor asked about one function
        // silently reports on the whole file.
        let (tree, _) = walk_fixture();
        let class_node = tree.root_node().child(0).expect("the class");
        let body = class_node
            .child_by_field_name("body")
            .expect("the class body");
        let first_method = body.child(0).expect("the first method");

        let mut seen = Vec::new();
        walk_tree(first_method, &mut |n| seen.push(n.id()));
        assert!(!seen.is_empty());

        let mut inside = Vec::new();
        fn collect(n: tree_sitter::Node, out: &mut Vec<usize>) {
            out.push(n.id());
            let mut c = n.walk();
            for ch in n.children(&mut c) {
                collect(ch, out);
            }
        }
        collect(first_method, &mut inside);
        assert_eq!(seen, inside, "the walk left the subtree it was given");
    }

    #[test]
    fn a_pruned_subtree_is_skipped_whole() {
        // "Never prune the root; otherwise skip a pruned subtree entirely" —
        // the pruned node itself is not visited either. That is what keeps a
        // walk from re-entering a nested callable that is measured on its own.
        let (tree, _) = walk_fixture();
        let mut seen = Vec::new();
        walk_tree_pruned(
            tree.root_node(),
            &|n| n.kind() == "function_definition",
            &mut |n| seen.push(n.kind().to_string()),
        );
        assert!(
            !seen.iter().any(|k| k == "function_definition"),
            "a pruned node was visited: {seen:?}"
        );
        assert!(
            !seen.iter().any(|k| k == "return_statement"),
            "the walk descended into a pruned subtree: {seen:?}"
        );
        // Everything outside the pruned subtrees is still reported — a prune
        // that swallowed the rest of the walk would pass both checks above.
        assert!(seen.iter().any(|k| k == "class_definition"), "{seen:?}");
        assert!(seen.iter().any(|k| k == "block"), "{seen:?}");
    }

    #[test]
    fn the_starting_node_is_never_pruned_away() {
        // A predicate that matches the root would otherwise return nothing at
        // all, and a caller asking about one function would get silence rather
        // than an answer.
        let (tree, _) = walk_fixture();
        let class_node = tree.root_node().child(0).expect("the class");
        let mut seen = Vec::new();
        walk_tree_pruned(class_node, &|_| true, &mut |n| {
            seen.push(n.kind().to_string())
        });
        assert_eq!(
            seen,
            ["class_definition"],
            "the starting node must be visited even when the predicate matches it"
        );
    }

    #[test]
    fn every_node_is_reported_with_its_real_parent() {
        // The parent-tracking walk maintains a stack alongside the cursor. A
        // mismatched push or pop reports a node under the wrong parent, which
        // is exactly how a call gets attributed to the wrong function.
        let (tree, _) = walk_fixture();
        let mut mismatches = Vec::new();
        let mut root_parents = 0usize;
        walk_tree_with_parent(tree.root_node(), &mut |n, parent| match parent {
            None => root_parents += 1,
            Some(p) => {
                if n.up().map(|real| real.id()) != Some(p.id()) {
                    mismatches.push(n.kind().to_string());
                }
            }
        });
        assert!(
            mismatches.is_empty(),
            "reported under the wrong parent: {mismatches:?}"
        );
        assert_eq!(root_parents, 1, "exactly the starting node has no parent");
    }

    #[test]
    fn the_collecting_walk_sees_the_same_nodes_as_the_plain_one() {
        // Two walkers over one tree must agree. They are separate loops with
        // separate cursors, so a fix applied to one and not the other shows up
        // as a language extractor disagreeing with a metric.
        let (tree, _) = walk_fixture();
        let mut plain = Vec::new();
        walk_tree(tree.root_node(), &mut |n| plain.push(n.id()));
        let mut collected = Vec::new();
        walk_tree_collect(tree.root_node(), &mut |n| collected.push(n.id()));
        assert_eq!(plain, collected);
    }

    #[test]
    fn a_plain_c_header_is_parsed_with_the_c_grammar() {
        // Everything else here tests the HEURISTIC; this tests that the parser
        // obeys it. Forcing every `.h` through the C++ grammar passes each of
        // those tests and still parses plain C wrongly — and the C grammar is
        // what most of the regulated corpus needs.
        let dir = std::env::temp_dir().join(format!("muundo-cheader-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("plain.h");
        std::fs::write(
            &path,
            "struct point { int x; int y; };\nint add(int a, int b);\n",
        )
        .unwrap();
        let parsed = parse_file(&path).expect("the header parses");
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            parsed.language,
            Language::C,
            "a header with no C++ construct must keep the C grammar"
        );
    }

    #[test]
    fn a_cpp_header_is_reparsed_with_the_cpp_grammar() {
        // The other side of the same decision: a `.h` carrying a class must be
        // switched, or the class surfaces as a function and every method
        // declared in it is silently dropped.
        let dir = std::env::temp_dir().join(format!("muundo-cppheader-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("widget.h");
        std::fs::write(&path, "class Widget {\npublic:\n  void render();\n};\n").unwrap();
        let parsed = parse_file(&path).expect("the header parses");
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(parsed.language, Language::Cpp);
    }

    #[test]
    fn each_keyword_is_judged_by_its_own_follower_rule() {
        // Eight keywords, eight different rules about what may follow. The
        // earlier test let `class` answer for most of them — it is checked
        // first and returns immediately — so six of the rules were never
        // reached. These headers contain no `class` and no `::`, leaving each
        // rule as the only thing that can decide.
        for (label, src) in [
            (
                "namespace with a leading underscore",
                "namespace _detail { }\n",
            ),
            ("private label", "struct A { private: int x; };\n"),
            ("protected label", "struct A { protected: int x; };\n"),
            (
                "virtual before an underscore type",
                "struct A { virtual _Ty f(); };\n",
            ),
            (
                "template angle bracket",
                "template <typename T> void f(T);\n",
            ),
        ] {
            assert!(looks_like_cpp_header(src.as_bytes()), "{label}: {src:?}");
        }
    }

    #[test]
    fn an_identifier_ending_in_a_keyword_is_not_one_either() {
        // Both word edges are checked, and each edge has its own rule. A name
        // that ENDS with the keyword (`_class`, `my_namespace`) is as ordinary
        // as one that starts with it.
        for src in [
            "int _class Widget;\n",
            "int my_namespace Thing;\n",
            "int x_virtual y;\n",
        ] {
            assert!(
                !looks_like_cpp_header(src.as_bytes()),
                "wrongly read as C++: {src:?}"
            );
        }
    }

    #[test]
    fn operator_needs_punctuation_and_not_an_underscore() {
        // `operator==` and `operator[]` are C++; `operator _x` is not — the
        // rule accepts punctuation while explicitly refusing the one character
        // that makes it part of an identifier.
        assert!(looks_like_cpp_header(
            b"struct A { bool operator==(const A&) const; };\n"
        ));
        assert!(looks_like_cpp_header(
            b"struct A { int operator[](int i); };\n"
        ));
        assert!(
            !looks_like_cpp_header(b"int operator _x;\n"),
            "an underscore after `operator` is an identifier, not an overload"
        );
    }

    #[test]
    fn a_keyword_needs_the_punctuation_that_belongs_to_its_construct() {
        // `class` must be followed by a name, `template` by `<`, `public` by
        // `:`. Accepting anything after the keyword lets a comment or a string
        // mentioning the word decide the grammar for the whole file.
        assert!(
            !looks_like_cpp_header(b"int x; /* class */\n"),
            "a bare `class` decided the grammar"
        );
        assert!(!looks_like_cpp_header(b"int template;\n"));
        assert!(!looks_like_cpp_header(b"int public;\n"));
        // And the positive control for each of those three.
        assert!(looks_like_cpp_header(b"class Widget;\n"));
        assert!(looks_like_cpp_header(b"template <class T> void f(T);\n"));
    }

    #[test]
    fn a_header_that_is_not_utf8_is_not_guessed_at() {
        // Fail closed: an unreadable byte sequence gives no evidence either
        // way, and claiming C++ on no evidence picks the wrong grammar.
        assert!(!looks_like_cpp_header(&[0xff, 0xfe, 0x00, 0x01]));
        assert!(!looks_like_cpp_header(b""));
    }

    #[test]
    fn a_qualified_name_joins_the_file_the_scope_and_the_name() {
        // This string is the JOIN KEY. Metrics, hotspots and reachability all
        // attach to an entity by it, so a stray or missing separator makes the
        // metric attach to nothing and the entity report a default forever —
        // with no test failing and nothing logged.
        assert_eq!(
            qualified_name("f.py", Some("Class"), "method"),
            "f.py::Class::method"
        );
        assert_eq!(qualified_name("f.py", None, "free"), "f.py::free");
        assert_eq!(
            qualified_name("f.py", Some(""), "free"),
            "f.py::free",
            "an empty scope must not leave an empty segment behind"
        );
        assert_eq!(
            qualified_name("a/b/f.py", Some("A::B"), "m"),
            "a/b/f.py::A::B::m",
            "a nested scope keeps its own separators"
        );
    }

    #[test]
    fn a_truncated_name_is_cut_on_a_character_boundary() {
        // The cut lands at byte 485 (500 minus the 15-byte digest suffix). The
        // two tests below this one put plain ASCII there, so the boundary loop
        // never runs in either — which is why every mutation of it survived.
        //
        // Here a 3-byte `€` straddles byte 485 on purpose. Slicing mid-character
        // panics; walking the wrong way overshoots the 500-byte bound.
        let prefix_len = 500 - "…".len() - 12; // 485
        let filler = prefix_len - "f.py::".len() - 2; // leave `€` across the cut
        let name = format!("{}€{}", "x".repeat(filler), "y".repeat(200));
        let q = qualified_name("f.py", None, &name);

        assert!(
            q.len() <= 500,
            "truncation overshot the bound: {} bytes",
            q.len()
        );
        let (head, tail) = q
            .split_once('…')
            .expect("a truncated name carries the digest marker");
        assert_eq!(
            tail.len(),
            12,
            "the digest suffix is 12 hex chars: {tail:?}"
        );
        assert!(tail.chars().all(|c| c.is_ascii_hexdigit()), "{tail:?}");

        // The kept part must be a genuine prefix of the full name, cut BEFORE
        // the multibyte character rather than through it or past it.
        let full = format!("f.py::{name}");
        assert!(
            full.starts_with(head),
            "the kept prefix is not a prefix of the name"
        );
        assert!(
            !head.ends_with('€'),
            "the cut kept a character it should have dropped"
        );
        assert!(head.len() <= prefix_len, "the cut went past the target");
        // And it must use the room it has: backing off a whole character is
        // right, backing off to a fraction of the budget throws away most of
        // the name and makes two long keys far more likely to look alike.
        assert!(
            head.len() >= prefix_len - 4,
            "the cut kept only {} of {prefix_len} available bytes",
            head.len()
        );
    }

    #[test]
    fn a_name_that_fits_is_returned_untouched() {
        // The control: only a pathological name is rewritten. Truncating early
        // would put a digest marker into ordinary keys and break every join.
        let q = qualified_name("f.py", Some("Class"), &"n".repeat(400));
        assert!(!q.contains('…'), "a name within the bound was rewritten");
        assert_eq!(q.len(), "f.py::Class::".len() + 400);
    }

    #[test]
    fn the_same_long_name_always_truncates_to_the_same_key() {
        // The digest makes the key unique; it must also make it STABLE, or the
        // same entity gets a different node on every run and nothing joins.
        let name = "z".repeat(700);
        assert_eq!(
            qualified_name("f.py", None, &name),
            qualified_name("f.py", None, &name)
        );
    }

    #[test]
    fn qualified_name_never_panics_on_long_multibyte() {
        // A multibyte char crossing byte 500 must not panic (regression for the
        // old `qname.truncate(500)`), and the result stays within the 500 bound.
        let name = format!("{}€", "x".repeat(600));
        let q = qualified_name("f.py", None, &name);
        assert!(q.len() <= 500, "qualified_name must stay within 500 bytes");
    }

    #[test]
    fn qualified_name_long_names_sharing_prefix_stay_distinct() {
        // Two names identical across their first 500+ bytes must not collide
        // after truncation — the digest suffix preserves node identity.
        let base = "y".repeat(600);
        let a = qualified_name("f.py", None, &format!("{base}_alpha"));
        let b = qualified_name("f.py", None, &format!("{base}_beta"));
        assert_ne!(
            a, b,
            "long names sharing a 500-byte prefix must stay distinct"
        );
    }

    #[test]
    fn verify_versions_passes_when_lock_matches_constants() {
        // Baseline: if Cargo.lock and pinned constants agree, startup succeeds.
        verify_versions().expect("lock should match pinned constants");
    }

    #[test]
    fn check_version_pairs_detects_mismatch() {
        // Drives the real aggregation against a deliberately wrong locked
        // version. Reverting the `major_minor(locked) != pinned` branch turns
        // this red — unlike the old test, which asserted an inline expression.
        let pairs = &[("tree-sitter", "0.25", "9.9.9")];
        let err = check_version_pairs(pairs).unwrap_err();
        if let Error::VersionMismatch(m) = &err {
            assert!(m.contains("tree-sitter") && m.contains("9.9.9"), "msg: {m}");
        } else {
            panic!("expected VersionMismatch, got {err:?}");
        }
    }

    #[test]
    fn check_version_pairs_detects_empty_locked() {
        // Empty locked value (build.rs could not read Cargo.lock) must be a
        // mismatch, not silently accepted. Removing the empty-check turns this red.
        let pairs = &[("tree-sitter-python", "0.25", "")];
        assert!(matches!(
            check_version_pairs(pairs).unwrap_err(),
            Error::VersionMismatch(_)
        ));
    }

    /// What lets a crates.io build skip the check: no requirement of a
    /// tree-sitter crate lets Cargo move its major.minor. A `0.x` caret stays
    /// in `0.x`; anything else must be an exact `=` pin.
    #[test]
    fn every_grammar_requirement_holds_its_major_minor() {
        let manifest = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../Cargo.toml"),
        )
        .expect("the workspace manifest");
        let mut seen = 0;
        for line in manifest.lines().filter(|l| l.starts_with("tree-sitter")) {
            let version = line
                .split("version = \"")
                .nth(1)
                .or_else(|| line.split("= \"").nth(1))
                .and_then(|rest| rest.split('"').next())
                .unwrap_or_else(|| panic!("no version in {line}"));
            assert!(
                version.starts_with("0.") || version.starts_with('='),
                "{line}: Cargo could resolve another major.minor"
            );
            seen += 1;
        }
        assert!(seen >= 14, "only {seen} tree-sitter requirements read");
    }

    #[test]
    fn check_version_pairs_passes_when_all_match() {
        let pairs = &[("tree-sitter", "0.25", "0.25.10"), ("g", "1.2", "1.2.0")];
        assert!(check_version_pairs(pairs).is_ok());
    }

    #[test]
    fn walk_tree_bails_out_when_current_scope_is_cancelled() {
        // A tree with far more than the 1024-node poll stride.
        let mut src = String::new();
        for i in 0..600 {
            src.push_str(&format!("def f_{i}(a, b):\n    return a + b + {i}\n\n"));
        }
        let pf = make_parsed_file(Language::Python, "big.py", &src);
        let total = {
            let mut n = 0usize;
            walk_tree(pf.tree.root_node(), &mut |_| n += 1);
            n
        };
        assert!(
            total > 4096,
            "need a tree well past the poll stride, got {total}"
        );

        // With an already-cancelled token installed on this thread, the walk polls
        // it at the first stride boundary and returns early — visiting only ~one
        // stride of nodes, not the whole tree. Reverting the poll makes `visited`
        // equal `total` and fails this.
        let token = crate::cancel::CancellationToken::new();
        token.cancel();
        let _scope = crate::cancel::CancelScope::install(Some(&token));
        let mut visited = 0usize;
        walk_tree(pf.tree.root_node(), &mut |_| visited += 1);
        assert!(
            visited < total && visited <= 1100,
            "cancelled walk must bail within ~one poll stride: visited {visited} of {total}",
        );
    }

    #[test]
    fn all_walkers_bail_out_under_a_cancelled_scope() {
        // Every walker variant must honour cancellation — post-parse passes use
        // each of them (e.g. TS Request-shape promotion walks via
        // `walk_tree_with_parent`, body-feature extraction via the pruned
        // variants). Prove all four bail well before covering the whole tree.
        let mut src = String::new();
        for i in 0..600 {
            src.push_str(&format!("def f_{i}(a, b):\n    return a + b + {i}\n\n"));
        }
        let pf = make_parsed_file(Language::Python, "big.py", &src);
        let root = pf.tree.root_node();

        let total = {
            let mut n = 0usize;
            walk_tree(root, &mut |_| n += 1);
            n
        };
        assert!(
            total > 4096,
            "need a tree well past the poll stride, got {total}"
        );

        let token = crate::cancel::CancellationToken::new();
        token.cancel();
        let _scope = crate::cancel::CancelScope::install(Some(&token));
        let never_prune = |_: tree_sitter::Node| false;

        let mut a = 0usize;
        walk_tree(root, &mut |_| a += 1);
        let mut b = 0usize;
        walk_tree_with_parent(root, &mut |_, _| b += 1);
        let mut c = 0usize;
        walk_tree_pruned(root, &never_prune, &mut |_| c += 1);
        let mut d = 0usize;
        walk_tree_pruned_with_parent(root, &never_prune, &mut |_, _| d += 1);

        for (name, n) in [
            ("walk_tree", a),
            ("walk_tree_with_parent", b),
            ("walk_tree_pruned", c),
            ("walk_tree_pruned_with_parent", d),
        ] {
            assert!(
                n < total && n <= 1100,
                "{name} must bail within ~one poll stride: visited {n} of {total}",
            );
        }
    }

    #[test]
    fn cancel_scope_restores_previous_token_on_drop() {
        assert!(
            !crate::cancel::current_is_cancelled(),
            "no scope → not cancelled"
        );
        {
            let cancelled = crate::cancel::CancellationToken::new();
            cancelled.cancel();
            let _outer = crate::cancel::CancelScope::install(Some(&cancelled));
            assert!(
                crate::cancel::current_is_cancelled(),
                "outer scope is cancelled"
            );
            {
                let fresh = crate::cancel::CancellationToken::new();
                let _inner = crate::cancel::CancelScope::install(Some(&fresh));
                assert!(
                    !crate::cancel::current_is_cancelled(),
                    "inner masks the outer"
                );
            }
            // Inner dropped → outer (cancelled) token is restored.
            assert!(
                crate::cancel::current_is_cancelled(),
                "outer restored after inner drop"
            );
        }
        assert!(
            !crate::cancel::current_is_cancelled(),
            "all scopes dropped → cleared"
        );
    }

    /// Helper: build a ParsedFile from inline source for a given language.
    fn make_parsed_file(language: Language, file_path: &str, source: &str) -> ParsedFile {
        let source_bytes = source.as_bytes().to_vec();
        let source_str = String::from_utf8_lossy(&source_bytes).into_owned();

        let mut parser = tree_sitter::Parser::new();
        let ts_language: tree_sitter::Language = match language {
            Language::Python => tree_sitter_python::LANGUAGE.into(),
            Language::Rust => tree_sitter_rust::LANGUAGE.into(),
            Language::JavaScript => tree_sitter_javascript::LANGUAGE.into(),
            Language::TypeScript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            Language::Tsx => tree_sitter_typescript::LANGUAGE_TSX.into(),
            Language::Go => tree_sitter_go::LANGUAGE.into(),
            Language::Java => tree_sitter_java::LANGUAGE.into(),
            Language::CSharp => tree_sitter_c_sharp::LANGUAGE.into(),
            Language::C => tree_sitter_c::LANGUAGE.into(),
            Language::Cpp => tree_sitter_cpp::LANGUAGE.into(),
            Language::Ada => tree_sitter_ada::LANGUAGE.into(),
            Language::ArkTs => tree_sitter_arkts::LANGUAGE.into(),
            Language::Kotlin => tree_sitter_kotlin_ng::LANGUAGE.into(),
            Language::Yaml => tree_sitter_yaml::LANGUAGE.into(),
            Language::Php => tree_sitter_php::LANGUAGE_PHP.into(),
            Language::External(language) => language.grammar().clone(),
        };
        parser.set_language(&ts_language).unwrap();
        let tree = parser.parse(&source_bytes, None).unwrap();

        let mut entities = Vec::new();
        let mut dependencies = Vec::new();
        let mut call_edges = Vec::new();
        let mut bridge_nodes = Vec::new();
        let mut state_flow_points = Vec::new();

        match language {
            Language::Python => {
                python::extract_entities(&tree, &source_str, file_path, &mut entities);
                python::extract_imports(&tree, &source_str, file_path, &mut dependencies);
                python::extract_calls(&tree, &source_str, file_path, &mut call_edges);
            }
            Language::Rust => {
                rust_lang::extract_entities(&tree, &source_str, file_path, &mut entities);
                rust_lang::extract_imports(&tree, &source_str, file_path, &mut dependencies);
                rust_lang::extract_calls(&tree, &source_str, file_path, &mut call_edges);
                rust_lang::extract_ffi_bridges(&tree, &source_str, file_path, &mut bridge_nodes);
                rust_lang::extract_state_flow(
                    &tree,
                    &source_str,
                    file_path,
                    &mut state_flow_points,
                );
            }
            _ => {}
        }

        let source_hash = blake3::hash(&source_bytes).to_hex().to_string();
        let facts = prematerialize_facts(&tree, &source_str, file_path, language);
        ParsedFile {
            language,
            file_path: file_path.to_string(),
            source_hash,
            source_text: source_str,
            tree,
            entities,
            dependencies,
            call_edges,
            bridge_nodes,
            state_flow_points,
            module_chains: Vec::new(),
            boundary_contracts: Vec::new(),
            declared_constants: Default::default(),
            cyclomatic: HashMap::new(),
            facts,
            parse_recovery: None,
            calls_cut: 0,
        }
    }

    // -----------------------------------------------------------------------
    // stitch_bridges: FFI cross-language edge creation
    // -----------------------------------------------------------------------

    #[test]
    fn test_stitch_bridges_creates_ffi_edge() {
        let rust_source = r#"
#[pymodule]
fn acme_rag(_py: Python, _m: &PyModule) -> PyResult<()> { Ok(()) }

#[pyclass(name = "Chunk")]
pub struct PyChunk { pub text: String }
"#;
        let python_source = r#"
from acme_rag import Chunk
class DocumentProcessor:
    def process(self):
        c = Chunk("hello")
"#;
        let rust_pf = make_parsed_file(Language::Rust, "rust/python/src/lib.rs", rust_source);
        let python_pf =
            make_parsed_file(Language::Python, "python/src/processor.py", python_source);

        let files = vec![rust_pf, python_pf];
        let mut extra_deps = Vec::new();
        stitch_bridges(&files, &mut extra_deps);

        // Should have at least one FFI dependency edge
        let ffi_edges: Vec<_> = extra_deps
            .iter()
            .filter(|d| d.dep_type == DependencyType::Ffi)
            .collect();
        assert!(
            !ffi_edges.is_empty(),
            "stitch_bridges should create FFI edges when Python imports a pymodule"
        );
        // Source should be the Python file, target the Rust file
        assert_eq!(ffi_edges[0].source, "python/src/processor.py");
        assert_eq!(ffi_edges[0].target, "rust/python/src/lib.rs");
    }

    #[test]
    fn test_stitch_bridges_no_ffi_for_unrelated_import() {
        let rust_source = r#"
#[pymodule]
fn acme_rag(_py: Python, _m: &PyModule) -> PyResult<()> { Ok(()) }
"#;
        let python_source = r#"
import json
import os
"#;
        let rust_pf = make_parsed_file(Language::Rust, "lib.rs", rust_source);
        let python_pf = make_parsed_file(Language::Python, "app.py", python_source);

        let files = vec![rust_pf, python_pf];
        let mut extra_deps = Vec::new();
        stitch_bridges(&files, &mut extra_deps);

        let ffi_edges: Vec<_> = extra_deps
            .iter()
            .filter(|d| d.dep_type == DependencyType::Ffi)
            .collect();
        assert!(
            ffi_edges.is_empty(),
            "Should not create FFI edges for unrelated Python imports"
        );
    }

    #[test]
    fn test_stitch_bridges_dot_prefix_import() {
        let rust_source = r#"
#[pymodule]
fn acme_rag(_py: Python, _m: &PyModule) -> PyResult<()> { Ok(()) }
"#;
        let python_source = r#"
from acme_rag.core import something
"#;
        let rust_pf = make_parsed_file(Language::Rust, "lib.rs", rust_source);
        let python_pf = make_parsed_file(Language::Python, "app.py", python_source);

        let files = vec![rust_pf, python_pf];
        let mut extra_deps = Vec::new();
        stitch_bridges(&files, &mut extra_deps);

        let ffi_edges: Vec<_> = extra_deps
            .iter()
            .filter(|d| d.dep_type == DependencyType::Ffi)
            .collect();
        assert!(
            !ffi_edges.is_empty(),
            "stitch_bridges should match dot-prefixed imports (acme_rag.core)"
        );
    }

    // -----------------------------------------------------------------------
    // stitch_bridges: state-flow inject→extract edge creation
    // -----------------------------------------------------------------------

    #[test]
    fn test_resolve_state_flow_creates_state_inject_edge() {
        let source = r#"
async fn auth_middleware(mut req: Request) -> Result<Request> {
    let ctx = TenantContext { id: "t1".to_string() };
    req.extensions_mut().insert(ctx);
    Ok(req)
}

async fn handler(req: Request) -> Response {
    let tenant = req.extensions().get::<TenantContext>().unwrap();
    Response::ok()
}
"#;
        let pf = make_parsed_file(Language::Rust, "main.rs", source);
        let mut files = vec![pf];
        let mut extra_deps = Vec::new();
        resolve_state_flow(&mut files, &[], &mut extra_deps, std::path::Path::new("/"));

        let inject_edges: Vec<_> = extra_deps
            .iter()
            .filter(|d| d.dep_type == DependencyType::StateInject)
            .collect();
        assert!(
            !inject_edges.is_empty(),
            "stitch_bridges should create StateInject edges when inject and extract share a type"
        );
        // Edge should go from the middleware (injector) to the handler (extractor)
        assert!(
            inject_edges[0].source.contains("auth_middleware"),
            "Source should be the injecting function, got: {}",
            inject_edges[0].source
        );
        assert!(
            inject_edges[0].target.contains("handler"),
            "Target should be the extracting function, got: {}",
            inject_edges[0].target
        );
    }

    #[test]
    fn state_flow_edges_come_out_in_the_same_order_on_every_run() {
        // The inject and extract points were indexed in hash maps and the edges
        // emitted while walking one, in an order Rust randomises per process.
        // Seven analyses of one Rust service wrote the same dependencies in
        // seven different orders, so two reports of an unchanged tree could not
        // be diffed or sealed. The keys are walked sorted now, which puts the
        // edges in the alphabetical order of the state types they carry.
        let names = [
            "Alpha", "Bravo", "Charlie", "Delta", "Echo", "Foxtrot", "Golf", "Hotel",
        ];
        let mut source = String::new();
        for name in names.iter().rev() {
            let lower = name.to_ascii_lowercase();
            source.push_str(&format!(
                "async fn inject_{lower}(mut req: Request) -> Result<Request> {{\n    \
                 req.extensions_mut().insert({name} {{ id: 1 }});\n    Ok(req)\n}}\n\n\
                 async fn extract_{lower}(req: Request) -> Response {{\n    \
                 let v = req.extensions().get::<{name}>().unwrap();\n    Response::ok()\n}}\n\n"
            ));
        }
        let pf = make_parsed_file(Language::Rust, "main.rs", &source);
        let mut files = vec![pf];
        let mut extra_deps = Vec::new();
        resolve_state_flow(&mut files, &[], &mut extra_deps, std::path::Path::new("/"));

        let sources: Vec<&str> = extra_deps
            .iter()
            .filter(|d| d.dep_type == DependencyType::StateInject)
            .map(|d| d.source.as_str())
            .collect();
        assert_eq!(
            sources.len(),
            names.len(),
            "one edge per state type: {sources:?}"
        );
        for (source, name) in sources.iter().zip(names) {
            assert!(
                source.ends_with(&format!("inject_{}", name.to_ascii_lowercase())),
                "edges must follow the sorted type names, got {sources:?}"
            );
        }
    }

    #[test]
    fn test_resolve_state_flow_no_state_edge_for_mismatched_types() {
        let source = r#"
async fn middleware(mut req: Request) -> Result<Request> {
    req.extensions_mut().insert(AuthContext { user: "admin".to_string() });
    Ok(req)
}

async fn handler(req: Request) -> Response {
    let tenant = req.extensions().get::<TenantContext>().unwrap();
    Response::ok()
}
"#;
        let pf = make_parsed_file(Language::Rust, "main.rs", source);
        let mut files = vec![pf];
        let mut extra_deps = Vec::new();
        resolve_state_flow(&mut files, &[], &mut extra_deps, std::path::Path::new("/"));

        let inject_edges: Vec<_> = extra_deps
            .iter()
            .filter(|d| d.dep_type == DependencyType::StateInject)
            .collect();
        assert!(
            inject_edges.is_empty(),
            "No StateInject edge when inject(AuthContext) vs extract(TenantContext)"
        );
    }

    #[test]
    fn test_resolve_state_flow_fills_matched_signal() {
        let source = r#"
async fn auth_middleware(mut req: Request) -> Result<Request> {
    let ctx = TenantContext { id: "t1".to_string() };
    req.extensions_mut().insert(ctx);
    Ok(req)
}

async fn handler(req: Request) -> Response {
    let tenant = req.extensions().get::<TenantContext>().unwrap();
    Response::ok()
}
"#;
        let pf = make_parsed_file(Language::Rust, "main.rs", source);
        let mut files = vec![pf];
        let mut deps = Vec::new();
        resolve_state_flow(&mut files, &[], &mut deps, std::path::Path::new("/"));

        // At least one StateInject edge emitted.
        assert!(deps
            .iter()
            .any(|d| d.dep_type == DependencyType::StateInject));

        // Both inject and extract sides flagged as matched.
        let inject_matched = files[0]
            .state_flow_points
            .iter()
            .any(|p| p.flow_type == StateFlowType::Inject && p.signals.matched_to_counterpart);
        let extract_matched = files[0]
            .state_flow_points
            .iter()
            .any(|p| p.flow_type == StateFlowType::Extract && p.signals.matched_to_counterpart);
        assert!(inject_matched, "inject side should be flagged matched");
        assert!(extract_matched, "extract side should be flagged matched");
    }

    #[test]
    fn test_resolve_state_flow_header_read_edge() {
        let source = r#"
async fn auth_middleware(req: Request) -> Result<Request> {
    let tid = req.headers().get("X-Tenant-ID").unwrap();
    Ok(req)
}
"#;
        let pf = make_parsed_file(Language::Rust, "main.rs", source);
        let mut files = vec![pf];
        let mut extra_deps = Vec::new();
        resolve_state_flow(&mut files, &[], &mut extra_deps, std::path::Path::new("/"));

        let header_edges: Vec<_> = extra_deps
            .iter()
            .filter(|d| d.dep_type == DependencyType::HeaderRead)
            .collect();
        assert!(
            !header_edges.is_empty(),
            "stitch_bridges should create HeaderRead edges"
        );
        assert_eq!(header_edges[0].target, "header::X-Tenant-ID");
    }

    // -----------------------------------------------------------------------
    // resolve_state_flow: 3-tier match classification
    // -----------------------------------------------------------------------

    /// Synthesise a `ParsedFile` carrying a list of state-flow points with no
    /// tree-sitter parse. Used to drive tier classification logic without
    /// relying on language extractor details.
    fn synth_parsed_file(file_path: &str, points: Vec<StateFlowPoint>) -> ParsedFile {
        // Reuse an empty Rust parse so the tree/source fields are valid.
        let empty = "";
        let mut parser = tree_sitter::Parser::new();
        let lang: tree_sitter::Language = tree_sitter_rust::LANGUAGE.into();
        parser.set_language(&lang).unwrap();
        let tree = parser.parse(empty, None).unwrap();
        ParsedFile {
            dependencies: Vec::new(),
            language: Language::Rust,
            file_path: file_path.to_string(),
            source_hash: blake3::hash(empty.as_bytes()).to_hex().to_string(),
            source_text: empty.to_string(),
            tree,
            entities: Vec::new(),
            call_edges: Vec::new(),
            bridge_nodes: Vec::new(),
            state_flow_points: points,
            module_chains: Vec::new(),
            boundary_contracts: Vec::new(),
            declared_constants: Default::default(),
            cyclomatic: HashMap::new(),
            facts: PrematFacts::default(),
            parse_recovery: None,
            calls_cut: 0,
        }
    }

    #[test]
    fn cyclomatic_is_carried_at_parse_time_and_matches_a_rewalk() {
        // A function with real branching so cyclomatic > 1.
        let dir = std::env::temp_dir().join(format!(
            "muundo-cc-carry-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("m.py");
        std::fs::write(
            &path,
            "def f(x):\n    if x > 0:\n        return 1\n    for i in range(x):\n        if i:\n            return i\n    return 0\n",
        )
        .unwrap();

        let pf = parse_file_with_options(&path, ParseOptions::default()).expect("parse succeeds");
        // Carried at parse time (default ParseOptions computes it).
        assert!(
            !pf.cyclomatic.is_empty(),
            "cyclomatic must be carried in ParsedFile for a branchy function",
        );
        // Byte-for-byte identical to an on-demand re-walk of the same tree — the
        // fold moved WHERE the metric is computed, not WHAT it computes.
        let rewalk = crate::metrics::cyclomatic::compute_all_cyclomatic(
            &pf.tree,
            &pf.source_text,
            &pf.file_path,
            pf.language,
        );
        assert_eq!(
            pf.cyclomatic, rewalk,
            "parse-time cyclomatic must equal an analysis-time re-walk",
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A NAME CUT AT A CHARACTER OF SEVERAL BYTES IS CUT AFTER IT.
    ///
    /// The type before a declaration's name was read up to the last character
    /// that is not part of a name, sliced through its FIRST byte: `void a\u{5cb}b()`
    /// ends that part at a two-byte character, and the slice fell inside it.
    /// The fuzzer found it, and C, C++, Java and C# files all panicked there.
    #[test]
    fn a_declaration_name_after_a_multibyte_character_does_not_panic() {
        let dir = std::env::temp_dir().join(format!(
            "muundo-multibyte-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for (file, source) in [
            ("m.c", "void a\u{5cb}b(){}\n"),
            ("m.cpp", "int f\u{5cb}g(){return 0;}\n"),
            ("M.java", "class M { void a\u{5cb}b(){} }\n"),
            ("M.cs", "class M { void a\u{5cb}b(){} }\n"),
        ] {
            let path = dir.join(file);
            std::fs::write(&path, source).unwrap();
            parse_file(&path).unwrap_or_else(|e| panic!("{file} is read, not refused: {e}"));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_can_skip_cyclomatic_for_the_fast_plan() {
        // With compute_cyclomatic=false the metric map is empty, but the rest of
        // the parse (entities, etc.) still happens — the fragility fast plan path.
        let dir =
            std::env::temp_dir().join(format!("muundo-cc-skip-{}-{}", std::process::id(), line!()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("m.py");
        std::fs::write(
            &path,
            "def f(x):\n    if x:\n        return 1\n    return 0\n",
        )
        .unwrap();

        let opts = ParseOptions {
            compute_cyclomatic: false,
            ..ParseOptions::default()
        };
        let pf = parse_file_with_options(&path, opts).expect("parse succeeds");
        assert!(
            pf.cyclomatic.is_empty(),
            "cyclomatic must be skipped when compute_cyclomatic is false",
        );
        assert!(
            !pf.entities.is_empty(),
            "skipping cyclomatic must not skip entity extraction",
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cpp_headers_are_detected_from_content_not_extension() {
        // C++-only constructs → C++.
        for src in [
            "namespace ui { void f(); }\n",
            "class Widget { public: void render(); };\n",
            "template <typename T> struct Box { T v; };\n",
            "struct S { public: int x; };\n",
            "int n = ns::value;\n",
            "struct S { virtual void f(); };\n",
        ] {
            assert!(
                looks_like_cpp_header(src.as_bytes()),
                "must be detected as C++: {src:?}",
            );
        }
        // Genuine C headers → stay C. In particular a keyword-looking
        // IDENTIFIER (`class_id`, `template_t`) must not trip the check.
        for src in [
            "#ifndef H\n#define H\nstruct point { int x; };\nint add(int, int);\n#endif\n",
            "typedef struct { int class_id; } record_t;\n",
            "void configure(int template_index);\n",
            "int publicity;\nint privateer;\n",
        ] {
            assert!(
                !looks_like_cpp_header(src.as_bytes()),
                "must stay C: {src:?}",
            );
        }
    }

    #[test]
    fn a_member_function_marks_a_header_cpp_but_a_function_pointer_does_not() {
        // The structural fallback for `.h` files with no C++ keyword. A member
        // function is C++-only; a function POINTER member is ordinary C and
        // must not reroute the file (that would be the mirror mistake).
        let c_tree = |src: &str| {
            let mut p = tree_sitter::Parser::new();
            p.set_language(&tree_sitter_c::LANGUAGE.into()).unwrap();
            p.parse(src, None).unwrap()
        };

        for src in [
            "union U { int a; void store(); };\n",
            "struct P { int x; void translate(int, int); };\n",
        ] {
            assert!(
                !looks_like_cpp_header(src.as_bytes()),
                "no C++ keyword here — the structural check is what must fire: {src:?}",
            );
            assert!(
                c_tree_has_member_function(c_tree(src).root_node()),
                "a member function is C++-only: {src:?}",
            );
        }

        for src in [
            "struct S { void (*cb)(int); };\n",
            "struct Q { int (*f)(void); int x; };\n",
            "struct R { int x; int y; };\n",
            "int add(int a, int b);\n",
        ] {
            assert!(
                !c_tree_has_member_function(c_tree(src).root_node()),
                "legitimate C must not be rerouted: {src:?}",
            );
        }
    }

    #[test]
    fn a_cpp_header_yields_real_class_and_method_entities() {
        // The whole point of the content check: parsed as C, this header
        // produced a bogus `function ui`, a bogus `function Widget`, and LOST
        // the inline method entirely.
        let src = "\
namespace ui {\n\
class Widget {\n\
public:\n\
    void render();\n\
    int width() const { return w_; }\n\
private:\n\
    int w_;\n\
};\n\
}\n";
        assert!(looks_like_cpp_header(src.as_bytes()));
        let pf = make_parsed_file(Language::Cpp, "widget.h", src);
        let mut entities = Vec::new();
        cpp::extract_entities(&pf.tree, src, "widget.h", &mut entities);

        let widget = entities
            .iter()
            .find(|e| e.name == "Widget")
            .expect("the class must be extracted");
        assert_eq!(widget.entity_type, EntityKind::Class, "class, not function");
        assert_eq!(widget.qualified_name, "widget.h::ui::Widget");

        let width = entities
            .iter()
            .find(|e| e.name == "width")
            .expect("the inline method must be extracted");
        assert_eq!(width.entity_type, EntityKind::Method);
        assert_eq!(width.qualified_name, "widget.h::ui::Widget::width");

        // The namespace is a SCOPE, never an entity of its own.
        assert!(
            !entities.iter().any(|e| e.name == "ui"),
            "a namespace must not surface as an entity: {:?}",
            entities.iter().map(|e| &e.name).collect::<Vec<_>>(),
        );
    }

    #[test]
    fn a_false_positive_cpp_detection_is_harmless_for_c_code() {
        // `::` inside a COMMENT is enough to route a C header to the C++
        // grammar. That is accepted rather than papered over: tree-sitter-cpp
        // is a superset of C, so the C declarations still extract identically.
        // This test pins that the failure mode is benign, not silent damage.
        let c_src =
            "/* see docs Foo::bar */\nstruct point { int x; int y; };\nint add(int a, int b);\n";
        assert!(
            looks_like_cpp_header(c_src.as_bytes()),
            "the comment trips the check — that is the case under test",
        );
        let pf = make_parsed_file(Language::Cpp, "p.h", c_src);
        let mut entities = Vec::new();
        cpp::extract_entities(&pf.tree, c_src, "p.h", &mut entities);
        let point = entities
            .iter()
            .find(|e| e.name == "point")
            .expect("the C struct is still extracted under the C++ grammar");
        assert_eq!(point.entity_type, EntityKind::Struct);
    }

    #[test]
    fn cpp_ownership_pass_upgrades_only_type_qualified_definitions() {
        // Both shapes in ONE file: the class-qualified definition is upgraded to
        // Method, the namespace-qualified one is left a Function, and a
        // qualifier declared nowhere stays a Function (conservative).
        let src = "\
namespace ns { void nsfn(); }\n\
class Foo { void bar(); };\n\
void Foo::bar() {}\n\
void ns::nsfn() {}\n\
void Unknown::gone() {}\n";
        let mut pf = make_parsed_file(Language::Cpp, "m.cpp", src);
        // `make_parsed_file` only wires entity extraction for Python/Rust; do it
        // here so the pass has something to reclassify.
        cpp::extract_entities(&pf.tree, &pf.source_text, &pf.file_path, &mut pf.entities);
        // Extraction asserts no ownership for qualified definitions.
        for name in ["bar", "nsfn", "gone"] {
            let e = pf.entities.iter().find(|e| e.name == name).unwrap();
            assert_eq!(
                e.entity_type,
                EntityKind::Function,
                "`{name}` must be unowned before the pass",
            );
        }

        let mut files = vec![pf];
        resolve_cpp_method_ownership(&mut files);
        pf = files.pop().unwrap();

        let kind = |n: &str| {
            pf.entities
                .iter()
                .find(|e| e.name == n)
                .map(|e| e.entity_type.clone())
        };
        assert_eq!(
            kind("bar"),
            Some(EntityKind::Method),
            "a class qualifier proves ownership",
        );
        assert_eq!(
            kind("nsfn"),
            Some(EntityKind::Function),
            "a namespace qualifier does NOT make a method",
        );
        assert_eq!(
            kind("gone"),
            Some(EntityKind::Function),
            "an unresolved qualifier stays conservative",
        );
    }

    #[test]
    fn composite_extraction_is_equivalent_to_the_focused_walks() {
        // For every composite-enabled language: ONE `extract_core_facts`
        // traversal must produce exactly what the separate focused walks
        // produce — same entities (same order: same DFS), same call edges,
        // same dependency SET (imports/inheritance interleave per node in the
        // composite, so dependencies compare order-insensitively).
        let cases: [(Language, &str, &str); 11] = [
            (
                Language::Python,
                "m.py",
                "import os\n\nclass Base:\n    pass\n\nclass C(Base):\n    def m(self):\n        return os.getcwd()\n\ndef f():\n    return C().m()\n",
            ),
            (
                Language::JavaScript,
                "m.js",
                "import { x } from './dep';\nfunction handler(req, res) { helper(x); }\nfunction helper(v) { return v; }\nconst app = express();\napp.get('/', handler);\n",
            ),
            (
                Language::TypeScript,
                "m.ts",
                "import { y } from './dep';\nclass Base {}\nclass Sub extends Base { m(): number { return helper(y); } }\nfunction helper(v: number): number { return v; }\n",
            ),
            (
                Language::Rust,
                "m.rs",
                "use std::fmt;\n\npub struct S;\n\nimpl S {\n    pub fn m(&self) -> u32 { helper() }\n}\n\nfn helper() -> u32 { 1 }\n",
            ),
            (
                Language::Go,
                "m.go",
                "package m\n\nimport \"fmt\"\n\ntype Mode int\n\nconst (\n\tOn Mode = iota\n\tOff\n)\n\ntype S struct{ v int }\n\nfunc (s *S) M(x int) int { return helper(x) }\n\nfunc helper(x int) int {\n\tfmt.Println(x)\n\treturn x\n}\n",
            ),
            (
                Language::Java,
                "M.java",
                "import java.util.List;\nclass Base {}\nclass Sub extends Base {\n  int m(int x) { return helper(x); }\n  int helper(int x) { this.m(0); return x; }\n}\n",
            ),
            (
                Language::CSharp,
                "M.cs",
                "using System;\nclass Base {}\nclass Sub : Base {\n  int M(int x) { return Helper(x); }\n  int Helper(int x) { Console.WriteLine(x); return x; }\n}\n",
            ),
            (
                Language::C,
                "m.c",
                "#include <stdio.h>\nint helper(int x) { return x; }\nint m(int x) { printf(\"%d\", x); return helper(x); }\n",
            ),
            (
                Language::Cpp,
                "m.cpp",
                "#include <vector>\nnamespace ns {\nclass S {\npublic:\n  int m(int x) { return helper(x); }\n  int helper(int x) { return x; }\n};\n}\nint free_fn(int x) { return x + 1; }\n",
            ),
            (
                Language::Ada,
                "m.adb",
                "with Ada.Text_IO;\npackage body Pkg is\n   procedure Helper is\n   begin\n      null;\n   end Helper;\n   procedure Run is\n   begin\n      Helper;\n   end Run;\nend Pkg;\n",
            ),
            (
                Language::Kotlin,
                "M.kt",
                "import kotlin.math.abs\nopen class Base\nclass Sub : Base() {\n  fun m(x: Int): Int = helper(x)\n  fun helper(x: Int): Int { return abs(x) }\n}\n",
            ),
        ];

        for (language, path, src) in cases {
            let pf = make_parsed_file(language, path, src);
            // Focused walks.
            let (mut fe, mut fd, mut fc) = (Vec::new(), Vec::new(), Vec::new());
            match language {
                Language::Python => {
                    python::extract_entities(&pf.tree, src, path, &mut fe);
                    python::extract_imports(&pf.tree, src, path, &mut fd);
                    python::extract_inheritance(&pf.tree, src, path, &mut fd);
                    python::extract_calls(&pf.tree, src, path, &mut fc);
                }
                Language::JavaScript => {
                    javascript::extract_entities(&pf.tree, src, path, &mut fe);
                    javascript::extract_imports(&pf.tree, src, path, &mut fd);
                    javascript::extract_inheritance(&pf.tree, src, path, &mut fd);
                    javascript::extract_calls(&pf.tree, src, path, &mut fc);
                }
                Language::TypeScript => {
                    typescript::extract_entities(&pf.tree, src, path, &mut fe);
                    typescript::extract_imports(&pf.tree, src, path, &mut fd);
                    typescript::extract_inheritance(&pf.tree, src, path, &mut fd);
                    typescript::extract_calls(&pf.tree, src, path, &mut fc);
                }
                Language::Rust => {
                    rust_lang::extract_entities(&pf.tree, src, path, &mut fe);
                    rust_lang::extract_imports(&pf.tree, src, path, &mut fd);
                    rust_lang::extract_inheritance(&pf.tree, src, path, &mut fd);
                    rust_lang::extract_calls(&pf.tree, src, path, &mut fc);
                }
                Language::Go => {
                    go::extract_entities(&pf.tree, src, path, &mut fe);
                    go::extract_imports(&pf.tree, src, path, &mut fd);
                    go::extract_inheritance(&pf.tree, src, path, &mut fd);
                    go::extract_calls(&pf.tree, src, path, &mut fc);
                }
                Language::Java => {
                    java::extract_entities(&pf.tree, src, path, &mut fe);
                    java::extract_imports(&pf.tree, src, path, &mut fd);
                    java::extract_inheritance(&pf.tree, src, path, &mut fd);
                    java::extract_calls(&pf.tree, src, path, &mut fc);
                }
                Language::CSharp => {
                    csharp::extract_entities(&pf.tree, src, path, &mut fe);
                    csharp::extract_imports(&pf.tree, src, path, &mut fd);
                    csharp::extract_inheritance(&pf.tree, src, path, &mut fd);
                    csharp::extract_calls(&pf.tree, src, path, &mut fc);
                }
                Language::C => {
                    c_lang::extract_entities(&pf.tree, src, path, &mut fe);
                    c_lang::extract_imports(&pf.tree, src, path, &mut fd);
                    c_lang::extract_calls(&pf.tree, src, path, &mut fc);
                }
                Language::Cpp => {
                    cpp::extract_entities(&pf.tree, src, path, &mut fe);
                    cpp::extract_imports(&pf.tree, src, path, &mut fd);
                    cpp::extract_calls(&pf.tree, src, path, &mut fc);
                }
                Language::Ada => {
                    ada::extract_entities(&pf.tree, src, path, &mut fe);
                    ada::extract_imports(&pf.tree, src, path, &mut fd);
                    ada::extract_inheritance(&pf.tree, src, path, &mut fd);
                    ada::extract_calls(&pf.tree, src, path, &mut fc);
                }
                Language::Kotlin => {
                    kotlin::extract_entities(&pf.tree, src, path, &mut fe);
                    kotlin::extract_imports(&pf.tree, src, path, &mut fd);
                    kotlin::extract_inheritance(&pf.tree, src, path, &mut fd);
                    kotlin::extract_calls(&pf.tree, src, path, &mut fc);
                }
                _ => unreachable!(),
            }
            // Composite single walk.
            let (mut ce, mut cd, mut cc) = (Vec::new(), Vec::new(), Vec::new());
            match language {
                Language::Python => {
                    python::extract_core_facts(&pf.tree, src, path, &mut ce, &mut cd, Some(&mut cc))
                }
                Language::JavaScript => javascript::extract_core_facts(
                    &pf.tree,
                    src,
                    path,
                    &mut ce,
                    &mut cd,
                    Some(&mut cc),
                ),
                Language::TypeScript => typescript::extract_core_facts(
                    &pf.tree,
                    src,
                    path,
                    &mut ce,
                    &mut cd,
                    Some(&mut cc),
                ),
                Language::Rust => rust_lang::extract_core_facts(
                    &pf.tree,
                    src,
                    path,
                    &mut ce,
                    &mut cd,
                    Some(&mut cc),
                ),
                Language::Go => {
                    go::extract_core_facts(&pf.tree, src, path, &mut ce, &mut cd, Some(&mut cc))
                }
                Language::Java => {
                    java::extract_core_facts(&pf.tree, src, path, &mut ce, &mut cd, Some(&mut cc))
                }
                Language::CSharp => {
                    csharp::extract_core_facts(&pf.tree, src, path, &mut ce, &mut cd, Some(&mut cc))
                }
                Language::C => {
                    c_lang::extract_core_facts(&pf.tree, src, path, &mut ce, &mut cd, Some(&mut cc))
                }
                Language::Cpp => {
                    cpp::extract_core_facts(&pf.tree, src, path, &mut ce, &mut cd, Some(&mut cc))
                }
                Language::Ada => {
                    ada::extract_core_facts(&pf.tree, src, path, &mut ce, &mut cd, Some(&mut cc))
                }
                Language::Kotlin => {
                    kotlin::extract_core_facts(&pf.tree, src, path, &mut ce, &mut cd, Some(&mut cc))
                }
                _ => unreachable!(),
            }

            // Compare via serde_json values (no PartialEq needed on the models).
            struct Cmp;
            impl Cmp {
                fn vals<T: serde::Serialize>(v: &[T]) -> Vec<serde_json::Value> {
                    v.iter().map(|e| serde_json::to_value(e).unwrap()).collect()
                }
            }
            // Non-vacuity: a fixture producing NOTHING would make every
            // equality below pass while proving nothing about the language.
            assert!(
                !fe.is_empty() && !fd.is_empty() && !fc.is_empty(),
                "{language:?}: fixture must yield entities/deps/calls \
                 (got {}/{}/{}) — otherwise this parity check is vacuous",
                fe.len(),
                fd.len(),
                fc.len(),
            );
            assert_eq!(
                Cmp::vals(&fe),
                Cmp::vals(&ce),
                "{language:?}: composite entities must equal focused entities",
            );
            assert_eq!(
                Cmp::vals(&fc),
                Cmp::vals(&cc),
                "{language:?}: composite call edges must equal focused call edges",
            );
            let mut sd = Cmp::vals(&fd);
            let mut scd = Cmp::vals(&cd);
            sd.sort_by_key(|v| v.to_string());
            scd.sort_by_key(|v| v.to_string());
            assert_eq!(
                sd, scd,
                "{language:?}: composite dependency SET must equal focused set",
            );
        }
    }

    #[test]
    fn reachability_call_graph_edge_cardinality_is_constant_under_repeated_calls() {
        // MANY repeated calls between the same pair — a hot helper invoked from
        // one caller thousands of times — must produce exactly ONE graph edge,
        // matching the analyzer's own deduplicated call-graph build. Scale case
        // doubles as the perf guard: 100k parallel edges would previously bloat
        // the DFS working set for every reachability query.
        let mk = |caller: &str, callee: &str| CallEdge {
            caller: caller.to_string(),
            callee: callee.to_string(),
            file_path: "m.py".to_string(),
            line_number: 1,
            resolution: None,
            resolved_by: None,
            placed_by: None,
            wrote: None,
            column: None,
            declaration_line: None,
            open_reason: None,
        };
        let mut edges: Vec<CallEdge> = Vec::with_capacity(100_001);
        for _ in 0..100_000 {
            edges.push(mk("a.py::f", "a.py::g"));
        }
        edges.push(mk("a.py::g", "a.py::h"));

        let (graph, idx) = build_reachability_call_graph(&edges);
        assert_eq!(idx.len(), 3, "three distinct functions");
        assert_eq!(graph.node_count(), 3);
        assert_eq!(
            graph.edge_count(),
            2,
            "repeated (caller, callee) pairs must collapse to one edge each",
        );
    }

    fn mk_point(flow: StateFlowType, key: &str, file: &str, func: &str) -> StateFlowPoint {
        StateFlowPoint {
            flow_type: flow,
            type_name: key.to_string(),
            file_path: file.to_string(),
            line_number: 1,
            enclosing_function: func.to_string(),
            signals: StateFlowSignals::default(),
        }
    }

    #[test]
    fn test_resolve_state_flow_tier1_callpath() {
        // Inject in fn A, extract in fn B, A calls B → tier High.
        let inj = mk_point(StateFlowType::Inject, "TenantCtx", "src/a.rs", "fn_a");
        let ext = mk_point(
            StateFlowType::Extract,
            "TenantCtx",
            "src/other/b.rs",
            "fn_b",
        );
        let mut files = vec![
            synth_parsed_file("src/a.rs", vec![inj]),
            synth_parsed_file("src/other/b.rs", vec![ext]),
        ];
        let call_edges = vec![CallEdge {
            caller: "fn_a".to_string(),
            callee: "fn_b".to_string(),
            file_path: "src/a.rs".to_string(),
            line_number: 1,
            resolution: None,
            resolved_by: None,
            placed_by: None,
            wrote: None,
            column: None,
            declaration_line: None,
            open_reason: None,
        }];
        let mut deps = Vec::new();
        let res = resolve_state_flow(
            &mut files,
            &call_edges,
            &mut deps,
            std::path::Path::new("/"),
        );

        // Inject edge lands in main graph.
        assert!(deps
            .iter()
            .any(|d| d.dep_type == DependencyType::StateInject));
        assert_eq!(res.main_dependencies.len(), 1);

        // Both sides tagged High.
        assert_eq!(
            files[0].state_flow_points[0].signals.match_tier,
            MatchTier::High
        );
        assert_eq!(
            files[1].state_flow_points[0].signals.match_tier,
            MatchTier::High
        );
        // No advisory (Evidence + High → main graph).
        assert!(res.advisory_points.is_empty());
    }

    #[test]
    fn test_resolve_state_flow_tier2_samefile_no_callpath() {
        // Inject + extract in same file, no call edges → tier Medium.
        let inj = mk_point(StateFlowType::Inject, "K", "src/m.rs", "fn_inj");
        let ext = mk_point(StateFlowType::Extract, "K", "src/m.rs", "fn_ext");
        let mut files = vec![synth_parsed_file("src/m.rs", vec![inj, ext])];
        let mut deps = Vec::new();
        let res = resolve_state_flow(&mut files, &[], &mut deps, std::path::Path::new("/"));

        assert!(deps
            .iter()
            .any(|d| d.dep_type == DependencyType::StateInject));
        assert_eq!(res.main_dependencies.len(), 1);
        assert_eq!(
            files[0].state_flow_points[0].signals.match_tier,
            MatchTier::Medium
        );
        assert_eq!(
            files[0].state_flow_points[1].signals.match_tier,
            MatchTier::Medium
        );
        assert!(res.advisory_points.is_empty());
    }

    #[test]
    fn test_resolve_state_flow_tier3_distant() {
        // Inject in one module, extract in a GENUINELY distant module with
        // neither an import link nor a near common ancestor → tier Low.
        // (`proj1/...` and `proj2/...` have no shared non-empty prefix.)
        let inj = mk_point(
            StateFlowType::Inject,
            "K",
            "proj1/middleware/auth.rs",
            "inj",
        );
        let ext = mk_point(StateFlowType::Extract, "K", "proj2/handlers/api.rs", "ext");
        let mut files = vec![
            synth_parsed_file("proj1/middleware/auth.rs", vec![inj]),
            synth_parsed_file("proj2/handlers/api.rs", vec![ext]),
        ];
        let mut deps = Vec::new();
        let res = resolve_state_flow(&mut files, &[], &mut deps, std::path::Path::new("/"));

        assert!(
            !deps
                .iter()
                .any(|d| d.dep_type == DependencyType::StateInject),
            "tier Low should not emit main-graph StateInject edges"
        );
        assert!(res.main_dependencies.is_empty());
        assert_eq!(
            files[0].state_flow_points[0].signals.match_tier,
            MatchTier::Low
        );
        assert_eq!(
            files[1].state_flow_points[0].signals.match_tier,
            MatchTier::Low
        );
        // Both Evidence-low points land in advisory.
        assert_eq!(res.advisory_points.len(), 2);
    }

    #[test]
    fn test_inversion_points_go_to_advisory() {
        // Same-file inject+extract with Inversion strategy → main graph clean, advisory has them.
        let mut inj = mk_point(StateFlowType::Inject, "K", "src/m.rs", "a");
        inj.signals.strategy = StateFlowStrategy::Inversion;
        let mut ext = mk_point(StateFlowType::Extract, "K", "src/m.rs", "b");
        ext.signals.strategy = StateFlowStrategy::Inversion;
        let mut files = vec![synth_parsed_file("src/m.rs", vec![inj, ext])];
        let mut deps = Vec::new();
        let res = resolve_state_flow(&mut files, &[], &mut deps, std::path::Path::new("/"));

        assert!(
            !deps
                .iter()
                .any(|d| d.dep_type == DependencyType::StateInject),
            "Inversion points must not emit main-graph StateInject edges"
        );
        assert!(res.main_dependencies.is_empty());
        // Still ranked Medium (same file), just routed to advisory.
        assert_eq!(
            files[0].state_flow_points[0].signals.match_tier,
            MatchTier::Medium
        );
        assert_eq!(res.advisory_points.len(), 2);
    }

    #[test]
    fn test_evidence_tier3_goes_to_advisory() {
        // Distant modules, Evidence strategy, tier Low → advisory only.
        // Use disjoint top-level roots so there's no shared ancestor.
        let inj = mk_point(StateFlowType::Inject, "K", "alpha/mw/a.rs", "inj");
        let ext = mk_point(StateFlowType::Extract, "K", "beta/hl/b.rs", "ext");
        let mut files = vec![
            synth_parsed_file("alpha/mw/a.rs", vec![inj]),
            synth_parsed_file("beta/hl/b.rs", vec![ext]),
        ];
        let mut deps = Vec::new();
        let res = resolve_state_flow(&mut files, &[], &mut deps, std::path::Path::new("/"));

        assert!(res.main_dependencies.is_empty());
        assert_eq!(res.advisory_points.len(), 2);
        for pt in &res.advisory_points {
            assert_eq!(pt.signals.match_tier, MatchTier::Low);
            assert_eq!(pt.signals.strategy, StateFlowStrategy::Evidence);
        }
    }

    // -----------------------------------------------------------------------
    // are_same_module / common_ancestor_within: new same-module heuristic
    // -----------------------------------------------------------------------

    #[test]
    fn an_unmatched_point_is_advisory_only_when_inversion_found_it() {
        // A point with no counterpart is not an edge — nothing was shown to
        // flow anywhere. Two rules decide whether it is still worth SAYING:
        //
        //  - found by INVERSION (a shape that looks like request state, with
        //    no evidence of a write): worth reporting as advisory, because the
        //    reader may know something the analysis cannot see;
        //  - found by EVIDENCE (a real write or read of a named key) with no
        //    counterpart: silence. Reporting it would turn every ordinary
        //    setter in the codebase into a finding.
        //
        // A HeaderRead is its own marker and never advisory: it is emitted as
        // an edge in its own right.
        let mut evidence = mk_point(StateFlowType::Inject, "K1", "src/a.rs", "fn_a");
        let mut evidence_header = mk_point(StateFlowType::HeaderRead, "K2", "src/a.rs", "fn_a");
        let mut inversion = mk_point(StateFlowType::Inject, "K3", "src/a.rs", "fn_a");
        inversion.signals.strategy = StateFlowStrategy::Inversion;
        let mut inversion_header = mk_point(StateFlowType::HeaderRead, "K4", "src/a.rs", "fn_a");
        inversion_header.signals.strategy = StateFlowStrategy::Inversion;
        evidence.signals.strategy = StateFlowStrategy::Evidence;
        evidence_header.signals.strategy = StateFlowStrategy::Evidence;

        // Each key appears once, so nothing can pair with anything.
        let mut files = vec![synth_parsed_file(
            "src/a.rs",
            vec![evidence, evidence_header, inversion, inversion_header],
        )];
        let mut deps = Vec::new();
        let res = resolve_state_flow(&mut files, &[], &mut deps, std::path::Path::new("/"));

        let advisory: Vec<&str> = res
            .advisory_points
            .iter()
            .map(|p| p.type_name.as_str())
            .collect();
        assert_eq!(
            advisory,
            vec!["K3"],
            "only the unmatched inversion point is advisory: {:?}",
            res.advisory_points,
        );

        // And none of them was matched to anything.
        for p in &files[0].state_flow_points {
            assert!(!p.signals.matched_to_counterpart, "{}", p.type_name);
            assert_eq!(p.signals.match_tier, MatchTier::None, "{}", p.type_name);
        }
    }

    #[test]
    fn test_same_module_via_import_chain() {
        // The extract file imports the inject file → same-module (Medium).
        let inj = mk_point(StateFlowType::Inject, "K", "src/middleware/auth.ts", "inj");
        let ext = mk_point(StateFlowType::Extract, "K", "src/routes/login.ts", "ext");
        let mut files = vec![
            synth_parsed_file("src/middleware/auth.ts", vec![inj]),
            synth_parsed_file("src/routes/login.ts", vec![ext]),
        ];
        // login.ts imports ../middleware/auth — classic realistic layout.
        let import_deps = vec![Dependency::declared(
            "src/routes/login.ts".to_string(),
            "../middleware/auth".to_string(),
            DependencyType::Imports,
            DependencyStrength::Strong,
        )];
        let mut deps = Vec::new();
        let res = resolve_state_flow_with_deps(
            &mut files,
            &[],
            &import_deps,
            &mut deps,
            std::path::Path::new("/"),
            std::path::Path::new("/"),
            &Default::default(),
        );

        assert_eq!(
            files[0].state_flow_points[0].signals.match_tier,
            MatchTier::Medium
        );
        assert_eq!(
            files[1].state_flow_points[0].signals.match_tier,
            MatchTier::Medium
        );
        assert!(deps
            .iter()
            .any(|d| d.dep_type == DependencyType::StateInject));
        assert_eq!(res.main_dependencies.len(), 1);
    }

    #[test]
    fn an_import_in_one_direction_alone_makes_two_files_one_module() {
        // The import rule has to carry the pair BY ITSELF. The existing
        // import-chain test uses two files under `src/`, which the shared-
        // ancestor rule already rescues — so it would pass even if the import
        // link counted for nothing. These two share no directory at all, and
        // only the login file imports the middleware: one direction, which is
        // how real code is written. Demanding both directions makes the rule
        // fire only on a circular import, which good code does not have.
        let inj = mk_point(StateFlowType::Inject, "K", "src/mw/auth.ts", "inj");
        let ext = mk_point(StateFlowType::Extract, "K", "lib/routes/login.ts", "ext");
        let mut files = vec![
            synth_parsed_file("src/mw/auth.ts", vec![inj]),
            synth_parsed_file("lib/routes/login.ts", vec![ext]),
        ];
        // Nothing shared: without the import, this pair is Low.
        let mut bare_files = vec![
            synth_parsed_file(
                "src/mw/auth.ts",
                vec![mk_point(
                    StateFlowType::Inject,
                    "K",
                    "src/mw/auth.ts",
                    "inj",
                )],
            ),
            synth_parsed_file(
                "lib/routes/login.ts",
                vec![mk_point(
                    StateFlowType::Extract,
                    "K",
                    "lib/routes/login.ts",
                    "ext",
                )],
            ),
        ];
        let mut bare = Vec::new();
        resolve_state_flow(&mut bare_files, &[], &mut bare, std::path::Path::new("/"));
        assert_eq!(
            bare_files[0].state_flow_points[0].signals.match_tier,
            MatchTier::Low,
            "no import, no shared ancestor",
        );

        let import_deps = vec![Dependency::declared(
            "lib/routes/login.ts".to_string(),
            "../../src/mw/auth".to_string(),
            DependencyType::Imports,
            DependencyStrength::Strong,
        )];
        let mut deps = Vec::new();
        resolve_state_flow_with_deps(
            &mut files,
            &[],
            &import_deps,
            &mut deps,
            std::path::Path::new("/"),
            std::path::Path::new("/"),
            &Default::default(),
        );
        assert_eq!(
            files[0].state_flow_points[0].signals.match_tier,
            MatchTier::Medium,
            "the one-way import is the whole reason",
        );
        assert_eq!(
            files[1].state_flow_points[0].signals.match_tier,
            MatchTier::Medium
        );
    }

    #[test]
    fn two_levels_below_a_shared_directory_is_still_one_module() {
        // The shared-ancestor rule allows TWO levels, not one. `src/a/b/x.ts`
        // sits two directories below `src/`; a rule that allows only one
        // demotes every project that nests a folder — which is most of them —
        // to advisory-only, and the edge never reaches the graph.
        let inj = mk_point(StateFlowType::Inject, "K", "src/a/b/x.ts", "inj");
        let ext = mk_point(StateFlowType::Extract, "K", "src/c/y.ts", "ext");
        let mut files = vec![
            synth_parsed_file("src/a/b/x.ts", vec![inj]),
            synth_parsed_file("src/c/y.ts", vec![ext]),
        ];
        let mut deps = Vec::new();
        let res = resolve_state_flow(&mut files, &[], &mut deps, std::path::Path::new("/"));

        assert_eq!(
            files[0].state_flow_points[0].signals.match_tier,
            MatchTier::Medium
        );
        assert_eq!(
            files[1].state_flow_points[0].signals.match_tier,
            MatchTier::Medium
        );
        assert_eq!(
            res.main_dependencies.len(),
            1,
            "Medium reaches the main graph"
        );
    }

    /// Integration: TS path-alias import must resolve so that inject/extract
    /// across aliased files reach tier High via the import-chain same-module
    /// fallback (transitive import reachability). The old stem-suffix resolver
    /// could NOT resolve `@app/middleware/auth` → `src/middleware/auth.ts`.
    #[test]
    fn test_ts_path_alias_enables_tier_high_state_flow() {
        use std::fs;
        // Create a temp project root with tsconfig.json + two TS files on disk.
        let ts_root =
            std::env::temp_dir().join(format!("muundo-int-{}-{}", std::process::id(), line!()));
        let _ = fs::remove_dir_all(&ts_root);
        fs::create_dir_all(ts_root.join("src/middleware")).unwrap();
        fs::create_dir_all(ts_root.join("src/routes")).unwrap();
        fs::write(
            ts_root.join("tsconfig.json"),
            r#"{ "compilerOptions": { "baseUrl": ".", "paths": { "@app/*": ["src/*"] } } }"#,
        )
        .unwrap();
        let auth = ts_root.join("src/middleware/auth.ts");
        let login = ts_root.join("src/routes/login.ts");
        fs::write(&auth, "").unwrap();
        fs::write(&login, "").unwrap();
        let auth_s = auth.to_string_lossy().to_string();
        let login_s = login.to_string_lossy().to_string();

        // Inject in auth, extract in login, call edge auth->login => tier High
        // BUT only if the alias import is resolved so the reachability graph
        // connects them.
        let inj = mk_point(StateFlowType::Inject, "K", &auth_s, "fn_a");
        let ext = mk_point(StateFlowType::Extract, "K", &login_s, "fn_b");
        let mut files = vec![
            synth_parsed_file(&auth_s, vec![inj]),
            synth_parsed_file(&login_s, vec![ext]),
        ];
        // Force TS language on these synth files so the resolver picks the
        // TS path-alias branch.
        files[0].language = Language::TypeScript;
        files[1].language = Language::TypeScript;
        let call_edges = vec![CallEdge {
            caller: "fn_a".to_string(),
            callee: "fn_b".to_string(),
            file_path: auth_s.clone(),
            line_number: 1,
            resolution: None,
            resolved_by: None,
            placed_by: None,
            wrote: None,
            column: None,
            declaration_line: None,
            open_reason: None,
        }];
        let import_deps = vec![Dependency::declared(
            login_s.clone(),
            "@app/middleware/auth".to_string(),
            DependencyType::Imports,
            DependencyStrength::Strong,
        )];
        let mut deps = Vec::new();
        let _ = resolve_state_flow_with_deps(
            &mut files,
            &call_edges,
            &import_deps,
            &mut deps,
            std::path::Path::new("/"),
            std::path::Path::new("/"),
            &Default::default(),
        );

        // Tier High demands the call-path, which we have — but the assertion
        // that actually exercises the resolver is that a StateInject edge
        // lands in the main graph (requires tier >= Medium, which requires
        // the two files be considered "same module" — which in turn requires
        // the alias import to resolve).
        assert_eq!(
            files[0].state_flow_points[0].signals.match_tier,
            MatchTier::High
        );
        assert_eq!(
            files[1].state_flow_points[0].signals.match_tier,
            MatchTier::High
        );
        let _ = fs::remove_dir_all(&ts_root);
    }

    #[test]
    fn test_same_module_via_common_ancestor() {
        // No import link, but shared ancestor `src/` at depth 1 below each →
        // same-module under step-2 fallback.
        let inj = mk_point(StateFlowType::Inject, "K", "src/middleware/auth.ts", "inj");
        let ext = mk_point(StateFlowType::Extract, "K", "src/routes/login.ts", "ext");
        let mut files = vec![
            synth_parsed_file("src/middleware/auth.ts", vec![inj]),
            synth_parsed_file("src/routes/login.ts", vec![ext]),
        ];
        let mut deps = Vec::new();
        let res = resolve_state_flow(&mut files, &[], &mut deps, std::path::Path::new("/"));

        assert_eq!(
            files[0].state_flow_points[0].signals.match_tier,
            MatchTier::Medium
        );
        assert_eq!(
            files[1].state_flow_points[0].signals.match_tier,
            MatchTier::Medium
        );
        assert_eq!(res.main_dependencies.len(), 1);
    }

    #[test]
    fn test_not_same_module_deeply_separated() {
        // `foo/a/b/c/x.ts` (file at depth 4 below `foo/`) + `foo/bar/y.ts`
        // (depth 2 below `foo/`). Depth of `foo/a/b/c/x.ts` below the shared
        // ancestor `foo/` is 3 > 2, so NOT same-module.
        let inj = mk_point(StateFlowType::Inject, "K", "foo/a/b/c/x.ts", "inj");
        let ext = mk_point(StateFlowType::Extract, "K", "foo/bar/y.ts", "ext");
        let mut files = vec![
            synth_parsed_file("foo/a/b/c/x.ts", vec![inj]),
            synth_parsed_file("foo/bar/y.ts", vec![ext]),
        ];
        let mut deps = Vec::new();
        resolve_state_flow(&mut files, &[], &mut deps, std::path::Path::new("/"));

        assert_eq!(
            files[0].state_flow_points[0].signals.match_tier,
            MatchTier::Low
        );
        assert_eq!(
            files[1].state_flow_points[0].signals.match_tier,
            MatchTier::Low
        );
    }

    // -----------------------------------------------------------------------
    // resolve_state_flow: dependency-edge deduplication
    // -----------------------------------------------------------------------

    #[test]
    fn test_resolve_state_flow_dedupes_repeated_inject_extract_pairs() {
        // Two inject points + two extract points in the same (injector, extractor)
        // function pair, all sharing the same key. Without dedup this emits four
        // StateInject edges; with dedup it must emit exactly one.
        let inj1 = mk_point(StateFlowType::Inject, "K", "src/m.rs", "fn_inj");
        let inj2 = mk_point(StateFlowType::Inject, "K", "src/m.rs", "fn_inj");
        let ext1 = mk_point(StateFlowType::Extract, "K", "src/m.rs", "fn_ext");
        let ext2 = mk_point(StateFlowType::Extract, "K", "src/m.rs", "fn_ext");
        let mut files = vec![synth_parsed_file("src/m.rs", vec![inj1, inj2, ext1, ext2])];
        let mut deps = Vec::new();
        let res = resolve_state_flow(&mut files, &[], &mut deps, std::path::Path::new("/"));

        let inject_edges: Vec<_> = deps
            .iter()
            .filter(|d| d.dep_type == DependencyType::StateInject)
            .collect();
        assert_eq!(
            inject_edges.len(),
            1,
            "repeated inject/extract points for the same function pair must produce only one edge"
        );
        assert_eq!(res.main_dependencies.len(), 1);
    }

    #[test]
    fn test_resolve_state_flow_dedupes_repeated_header_reads() {
        // Same function reading the same header multiple times must emit one edge.
        let mut p1 = mk_point(StateFlowType::HeaderRead, "X-Tenant-ID", "src/m.rs", "fn_h");
        p1.line_number = 10;
        let mut p2 = mk_point(StateFlowType::HeaderRead, "X-Tenant-ID", "src/m.rs", "fn_h");
        p2.line_number = 20;
        let mut files = vec![synth_parsed_file("src/m.rs", vec![p1, p2])];
        let mut deps = Vec::new();
        let res = resolve_state_flow(&mut files, &[], &mut deps, std::path::Path::new("/"));

        let header_edges: Vec<_> = deps
            .iter()
            .filter(|d| d.dep_type == DependencyType::HeaderRead)
            .collect();
        assert_eq!(
            header_edges.len(),
            1,
            "repeated HeaderRead points in the same function for the same header must dedupe"
        );
        assert_eq!(res.main_dependencies.len(), 1);
    }

    #[test]
    fn test_not_same_module_different_roots() {
        // No shared prefix at all → NOT same-module.
        let inj = mk_point(StateFlowType::Inject, "K", "proj1/x.ts", "inj");
        let ext = mk_point(StateFlowType::Extract, "K", "proj2/y.ts", "ext");
        let mut files = vec![
            synth_parsed_file("proj1/x.ts", vec![inj]),
            synth_parsed_file("proj2/y.ts", vec![ext]),
        ];
        let mut deps = Vec::new();
        resolve_state_flow(&mut files, &[], &mut deps, std::path::Path::new("/"));

        assert_eq!(
            files[0].state_flow_points[0].signals.match_tier,
            MatchTier::Low
        );
        assert_eq!(
            files[1].state_flow_points[0].signals.match_tier,
            MatchTier::Low
        );
    }

    // ── Deeply nested input must not overflow the stack ──
    #[test]
    fn deeply_nested_source_walks_without_stack_overflow() {
        // Rust test threads get a ~2 MiB stack, so a *recursive* walk_tree would
        // overflow (SIGABRT) on this input; the iterative traversal completes.
        // (Traversal correctness is covered by the whole extractor suite, which
        // relies on walk_tree.) Just within MAX_NESTING, which leaves a deeper
        // file out before any walk.
        use std::fs;
        let dir =
            std::env::temp_dir().join(format!("muundo-deep-{}-{}", std::process::id(), line!()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let depth = MAX_NESTING - 10;
        let src = format!("x = {}1{}\n", "(".repeat(depth), ")".repeat(depth));
        let f = dir.join("deep.py");
        fs::write(&f, src).unwrap();
        let res = parse_file_with_options(&f, ParseOptions::default());
        assert!(
            res.is_ok(),
            "deep nesting must parse without crashing: {:?}",
            res.err()
        );
        let _ = fs::remove_dir_all(&dir);
    }

    // ── Read-time containment rejects a symlink swapped in after admission ──
    #[cfg(unix)]
    #[test]
    fn parse_file_contained_rejects_read_time_symlink_swap() {
        use std::fs;
        use std::os::unix::fs::symlink;
        let base =
            std::env::temp_dir().join(format!("muundo-c1-{}-{}", std::process::id(), line!()));
        let outside =
            std::env::temp_dir().join(format!("muundo-c1out-{}-{}", std::process::id(), line!()));
        let _ = fs::remove_dir_all(&base);
        let _ = fs::remove_dir_all(&outside);
        fs::create_dir_all(&base).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let secret = outside.join("secret.py");
        fs::write(&secret, "SECRET = 1\n").unwrap();
        let canon_base = base.canonicalize().unwrap();

        // A legitimate in-tree real file still parses under containment.
        let good = base.join("ok.py");
        fs::write(&good, "y = 2\n").unwrap();
        let good_canon = good.canonicalize().unwrap();
        assert!(
            parse_file_contained(
                &good_canon,
                ParseOptions::default(),
                Some(&canon_base),
                None,
                None,
                None
            )
            .is_ok(),
            "a real in-tree file must parse under containment",
        );

        // A path admitted inside the tree, then swapped to a symlink escaping it,
        // must be refused at read time.
        let inside = base.join("mod.py");
        fs::write(&inside, "x = 1\n").unwrap();
        fs::remove_file(&inside).unwrap();
        symlink(&secret, &inside).unwrap();
        assert!(
            parse_file_contained(
                &inside,
                ParseOptions::default(),
                Some(&canon_base),
                None,
                None,
                None
            )
            .is_err(),
            "a path that became an escaping symlink at read time must be rejected",
        );

        let _ = fs::remove_dir_all(&base);
        let _ = fs::remove_dir_all(&outside);
    }

    // ── A PARENT-directory symlink escaping the root must be
    //    rejected too — O_NOFOLLOW guards only the final component, so the
    //    opened-handle inode is validated against the in-tree canonical file. ──
    #[cfg(unix)]
    #[test]
    fn parse_file_contained_rejects_parent_dir_symlink_escape() {
        use std::fs;
        use std::os::unix::fs::symlink;
        let base =
            std::env::temp_dir().join(format!("muundo-c1p-{}-{}", std::process::id(), line!()));
        let outside =
            std::env::temp_dir().join(format!("muundo-c1pout-{}-{}", std::process::id(), line!()));
        let _ = fs::remove_dir_all(&base);
        let _ = fs::remove_dir_all(&outside);
        fs::create_dir_all(&base).unwrap();
        fs::create_dir_all(outside.join("real")).unwrap();
        // A secret outside the tree, reached through a symlinked PARENT dir.
        fs::write(outside.join("real").join("secret.py"), "SECRET = 1\n").unwrap();
        // base/sub -> outside/real  (a symlinked directory component)
        symlink(outside.join("real"), base.join("sub")).unwrap();
        let canon_base = base.canonicalize().unwrap();

        // The final component (secret.py) is a real file, so O_NOFOLLOW opens it
        // via the symlinked parent — but containment binds to the resolved path
        // AND the opened inode, so the escape is refused.
        let target = base.join("sub").join("secret.py");
        assert!(
            parse_file_contained(
                &target,
                ParseOptions::default(),
                Some(&canon_base),
                None,
                None,
                None
            )
            .is_err(),
            "a parent-directory symlink escaping the containment root must be rejected",
        );

        let _ = fs::remove_dir_all(&base);
        let _ = fs::remove_dir_all(&outside);
    }

    #[test]
    fn byte_budget_reserve_fails_when_crossing_cap() {
        let b = ByteBudget::new(100);
        // COMMITTED bytes are what proves a breach: they are retained for the
        // rest of the analysis and cannot be handed back. Bytes merely observed
        // by a live reservation can still be abandoned, so a caller blocked on
        // those waits instead of condemning the workload.
        assert!(
            b.reserve_observed(60, 0, None).is_ok(),
            "first reservation under cap"
        );
        b.commit(60);
        assert!(
            b.reserve_observed(40, 0, None).is_ok(),
            "reservation reaching exactly the cap is allowed",
        );
        b.commit(40);
        // Any further reservation crosses the cap and fails — and stays failed.
        assert!(matches!(
            b.reserve_observed(1, 0, None),
            Err(Error::LimitExceeded { .. })
        ));
        assert!(
            matches!(
                b.reserve_observed(1, 0, None),
                Err(Error::LimitExceeded { .. })
            ),
            "failure is sticky",
        );
    }

    #[test]
    fn only_committed_bytes_prove_a_breach_observed_ones_are_waited_on() {
        // A caller's OWN observed bytes count too — it cannot abandon its own
        // claim while waiting on it, so a file that outgrows the cap by itself
        // must fail rather than park forever.
        let b = ByteBudget::new(10);
        assert!(b.reserve_observed(10, 0, None).is_ok());
        assert!(
            matches!(
                b.reserve_observed(1, 10, None),
                Err(Error::LimitExceeded { .. })
            ),
            "a reader that already holds the whole cap cannot wait for itself",
        );
    }

    /// A file that grew by ONE byte must not fail against a budget that has room
    /// for exactly that byte.
    ///
    /// The growth path used to ask for a fixed 64 KiB window and treat the
    /// refusal as PROOF the workload was over budget. Declared 5, actual 6, cap
    /// 6: the sixth byte fits perfectly, yet the speculative 64 KiB claim
    /// latched a breach and failed the analysis.
    #[test]
    fn slight_growth_past_the_declared_length_is_not_a_breach() {
        let budget = ByteBudget::new(6);
        let data = b"abcdef"; // six real bytes…
        let mut reservation = BudgetReservation::new(Some(&budget));
        let read = read_capped(
            &data[..],
            None,
            Some(5), // …declared as five.
            &mut reservation,
        )
        .expect("a one-byte growth that fits the budget must not fail");
        assert_eq!(read.len(), 6, "all six bytes are delivered");
        reservation.commit();
        assert_eq!(budget.in_flight(), 6, "exactly the budget is accounted for");
        assert_eq!(budget.observed(), 6);

        // …and one byte MORE genuinely does not fit: that IS a breach.
        let over = ByteBudget::new(6);
        let mut res2 = BudgetReservation::new(Some(&over));
        let err = read_capped(&b"abcdefg"[..], None, Some(5), &mut res2).unwrap_err();
        assert!(
            matches!(err, Error::LimitExceeded { .. }),
            "seven bytes against a six-byte cap is a real breach: {err:?}",
        );
    }

    /// EOF immediately after the probe: the look-ahead must cost no budget, so a
    /// file that ends exactly at the cap is not refused for want of a byte to
    /// peek with.
    #[test]
    fn eof_right_after_the_probe_costs_no_budget() {
        let budget = ByteBudget::new(4);
        let mut reservation = BudgetReservation::new(Some(&budget));
        // Declared 4, actual 4: the declared window is filled exactly, so the
        // reader must probe for more — and find EOF.
        let read = read_capped(&b"abcd"[..], None, Some(4), &mut reservation)
            .expect("a file ending exactly at the cap must read");
        assert_eq!(read.len(), 4);
        reservation.commit();
        assert_eq!(
            budget.in_flight(),
            4,
            "the EOF probe must not consume budget it never used",
        );
    }

    /// Two readers that DECLARE far more than they deliver, released at the same
    /// instant so their speculative claims collide head-on.
    ///
    /// A declared length is a guess. Claiming it up front is right — bytes must
    /// be accounted before they are allocated — but a claim that merely
    /// CONFLICTS with another speculative claim proves nothing about the
    /// workload. Latching the sticky breach flag on that conflict failed a
    /// perfectly valid analysis permanently: here each reader over-declares by
    /// 24x, so the two together fit the budget several times over once the
    /// surplus is returned.
    #[test]
    fn over_declared_concurrent_readers_do_not_latch_a_false_breach() {
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::sync::{Arc, Barrier};

        const DECLARED: u64 = 192 * 1024; // what each reader claims…
        const ACTUAL: usize = 8 * 1024; //   …and what it actually delivers.

        /// Samples the aggregate from INSIDE the read, while this reader's claim
        /// is demonstrably outstanding. Sampling from a separate thread raced
        /// the read itself — an 8 KiB read can finish before the sampler is ever
        /// scheduled, leaving the observation window empty.
        struct SamplingReader<'a> {
            left: usize,
            budget: &'a ByteBudget,
            peak: &'a AtomicU64,
        }
        impl std::io::Read for SamplingReader<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                self.peak
                    .fetch_max(self.budget.in_flight(), Ordering::Relaxed);
                if self.left == 0 {
                    return Ok(0);
                }
                let n = buf.len().min(self.left);
                buf[..n].fill(b'x');
                self.left -= n;
                Ok(n)
            }
        }

        let budget = Arc::new(ByteBudget::new(320 * 1024));
        let peak = Arc::new(AtomicU64::new(0));
        let gate = Arc::new(Barrier::new(2));
        let ok = Arc::new(AtomicU64::new(0));

        std::thread::scope(|scope| {
            for _ in 0..2 {
                let budget = budget.clone();
                let peak = peak.clone();
                let gate = gate.clone();
                let ok = ok.clone();
                scope.spawn(move || {
                    let mut reservation = BudgetReservation::new(Some(&budget));
                    let reader = SamplingReader {
                        left: ACTUAL,
                        budget: &budget,
                        peak: &peak,
                    };
                    gate.wait(); // collide
                    let read = read_capped(
                        reader,
                        None,
                        Some(DECLARED), // over-declared on purpose
                        &mut reservation,
                    );
                    if let Ok(bytes) = read {
                        assert_eq!(bytes.len(), ACTUAL, "the reader delivers a short read");
                        // Retain them, as a real parse would.
                        reservation.commit();
                        ok.fetch_add(1, Ordering::Relaxed);
                    }
                });
            }
        });

        assert_eq!(
            ok.load(Ordering::Relaxed),
            2,
            "both readers deliver 8 KiB against a 320 KiB budget; a conflict between \
             their speculative 192 KiB claims must not fail either",
        );
        let observed = peak.load(Ordering::Relaxed);
        assert!(
            observed > 0,
            "each read samples the aggregate, so the window cannot be empty",
        );
        assert!(
            observed <= 320 * 1024,
            "in-flight reservation peaked at {observed} bytes, above the 320 KiB budget",
        );
        // Only the bytes actually delivered are charged for good…
        assert_eq!(
            budget.observed(),
            2 * ACTUAL as u64,
            "only the delivered bytes stay accounted; the over-declared surplus is returned",
        );
        // …and nothing was latched, so a further read still succeeds.
        let mut later = BudgetReservation::new(Some(&budget));
        assert!(
            read_capped(&b"z = 3\n"[..], None, Some(6), &mut later).is_ok(),
            "no breach occurred, so the budget must not be latched",
        );
    }

    /// Cleaning up an ABANDONED reservation must never let a concurrent reader
    /// see a half-applied state and condemn the workload.
    ///
    /// The cleanup has two halves: stop counting the reservation's OBSERVED
    /// bytes, and give its capacity back. Doing capacity first — and waking the
    /// waiters at that moment — meant a woken reader saw free capacity while the
    /// dead reservation's bytes were still counted as observed. Its own byte then
    /// looked like a PROVEN breach and latched the budget permanently, for bytes
    /// that no longer existed.
    ///
    /// The pause hook holds the cleanup half-done for 60 ms, so the race is
    /// exercised deterministically rather than hoped for.
    #[test]
    fn abandoned_cleanup_is_never_observed_half_applied() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Barrier};

        /// Delivers some bytes, then fails — so the reservation is abandoned
        /// with a non-zero OBSERVED share, which is what makes the ordering
        /// matter.
        struct FailingReader {
            delivered: bool,
        }
        impl std::io::Read for FailingReader {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if !self.delivered {
                    self.delivered = true;
                    let n = buf.len().min(1024);
                    buf[..n].fill(b'x');
                    return Ok(n);
                }
                Err(std::io::Error::other("reader failed mid-read"))
            }
        }

        for cancelled_path in [false, true] {
            let budget = Arc::new(ByteBudget::new(1024));
            let gate = Arc::new(Barrier::new(2));
            let waiter_ok = Arc::new(AtomicBool::new(false));
            test_hooks::set_abandon_pause_ms(60);

            std::thread::scope(|scope| {
                // (A) Reads 1024 observed bytes, then fails (or is cancelled) —
                //     abandoning a reservation that holds the whole budget.
                {
                    let budget = budget.clone();
                    let gate = gate.clone();
                    scope.spawn(move || {
                        let token = crate::cancel::CancellationToken::new();
                        let mut res = BudgetReservation::with_cancel(
                            Some(&budget),
                            cancelled_path.then_some(&token),
                        );
                        // Take the whole budget as OBSERVED bytes.
                        res.grow_observed(1024).expect("holder takes the budget");
                        if cancelled_path {
                            // Model the cancellation cleanup path: the token
                            // trips and the reservation is dropped unused.
                            token.cancel();
                        }
                        gate.wait(); // the waiter may now start contending
                        std::thread::sleep(std::time::Duration::from_millis(20));
                        drop(res); // cleanup: observed share, pause, capacity
                    });
                }
                // (B) Wants bytes that fit perfectly ONCE the cleanup completes.
                {
                    let budget = budget.clone();
                    let gate = gate.clone();
                    let waiter_ok = waiter_ok.clone();
                    scope.spawn(move || {
                        gate.wait();
                        let mut res = BudgetReservation::new(Some(&budget));
                        // 512 bytes fit comfortably in a 1024-byte budget once
                        // the abandoned reservation is gone.
                        if res.grow_observed(512).is_ok() {
                            waiter_ok.store(true, Ordering::Relaxed);
                        }
                        res.commit();
                    });
                }
            });
            test_hooks::set_abandon_pause_ms(0);

            assert!(
                waiter_ok.load(Ordering::Relaxed),
                "cancelled_path={cancelled_path}: the waiter's 512 bytes fit once the \
                 abandoned reservation is cleaned up — it must not fail",
            );
            // The decisive assertion: no false breach was latched.
            let mut probe = BudgetReservation::new(Some(&budget));
            assert!(
                probe.grow_observed(1).is_ok(),
                "cancelled_path={cancelled_path}: the budget must not be latched by a \
                 half-applied cleanup",
            );
            drop(probe);
        }

        // …and the realistic path: a reader that fails mid-read abandons its
        // reservation the same way, through read_capped.
        let budget = ByteBudget::new(1024);
        {
            let mut res = BudgetReservation::new(Some(&budget));
            let err = read_capped(
                FailingReader { delivered: false },
                None,
                Some(1024),
                &mut res,
            )
            .expect_err("the reader fails mid-read");
            assert!(
                matches!(err, Error::IoError(_)),
                "an IO failure, not a budget one: {err:?}"
            );
        }
        assert_eq!(
            budget.in_flight(),
            0,
            "the abandoned reservation gives everything back"
        );
        assert_eq!(budget.observed(), 0, "including its observed share");
        let mut after = BudgetReservation::new(Some(&budget));
        assert!(
            after.grow_observed(1024).is_ok(),
            "the whole budget is available again after a failed read",
        );
    }

    /// A reader parked waiting for capacity must give up the moment the request
    /// is cancelled — not when the capacity finally frees.
    ///
    /// The wait consulted only the thread-local cancellation scope, which is
    /// installed for the EXTRACTION phase. During the read — the one place a
    /// wait can be long — there was no token in scope at all, so a cancelled
    /// request kept a worker (and its concurrency permit) parked on memory it
    /// would never use.
    #[test]
    fn a_reader_waiting_for_capacity_observes_cancellation_promptly() {
        use std::sync::{Arc, Barrier};
        use std::time::{Duration, Instant};

        // The whole budget is taken by a holder that never gives it back for the
        // duration of the test, so the waiter can only be released by
        // cancellation.
        let budget = Arc::new(ByteBudget::new(1024));
        let mut holder = BudgetReservation::with_cancel(Some(&budget), None);
        // SPECULATIVE, deliberately: an OBSERVED hold would make the waiter's
        // own byte a proven breach, which fails immediately and never reaches
        // the wait this test is about. A speculative hold is exactly the
        // capacity contention a waiter is supposed to sit through.
        assert_eq!(
            holder.grow_speculative(1024),
            1024,
            "the holder takes the whole budget",
        );
        assert_eq!(budget.in_flight(), 1024);

        let token = crate::cancel::CancellationToken::new();
        let ready = Arc::new(Barrier::new(2));

        std::thread::scope(|scope| {
            let waiter = {
                let budget = budget.clone();
                let token = token.clone();
                let ready = ready.clone();
                scope.spawn(move || {
                    let mut res = BudgetReservation::with_cancel(Some(&budget), Some(&token));
                    ready.wait(); // the parent may now cancel
                    let started = Instant::now();
                    let outcome = res.grow_observed(1);
                    (outcome, started.elapsed())
                })
            };

            ready.wait();
            // Give the waiter a moment to actually park on the condvar, so the
            // test exercises the WAIT rather than a pre-cancelled fast path.
            std::thread::sleep(Duration::from_millis(20));
            token.cancel();

            let (outcome, waited) = waiter.join().expect("waiter thread");
            assert!(
                matches!(outcome, Err(Error::Cancelled)),
                "a cancelled request must abandon the capacity wait: {outcome:?}",
            );
            assert!(
                waited < Duration::from_secs(2),
                "cancellation must be observed promptly, waited {waited:?}",
            );
        });

        // The holder still owns the budget: nothing was released to unblock the
        // waiter — cancellation alone did it.
        assert_eq!(budget.in_flight(), 1024);
        drop(holder);
    }

    /// SLOW over-declared readers: each declares far more than it delivers and
    /// dawdles mid-read, so their speculative claims overlap for a long time.
    /// Their RETAINED sum fits the cap comfortably, so every one of them must
    /// succeed — capacity contention is not a breach, however long it lasts.
    #[test]
    fn slow_over_declared_readers_all_succeed_when_the_retained_sum_fits() {
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::sync::{Arc, Barrier};

        /// A reader that hands over `chunk` bytes at a time with a pause
        /// between, so its claim stays outstanding while peers contend.
        struct SlowReader {
            left: usize,
            chunk: usize,
        }
        impl std::io::Read for SlowReader {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if self.left == 0 {
                    return Ok(0);
                }
                std::thread::sleep(std::time::Duration::from_millis(2));
                let n = self.chunk.min(buf.len()).min(self.left);
                buf[..n].fill(b'x');
                self.left -= n;
                Ok(n)
            }
        }

        const READERS: usize = 6;
        const DECLARED: u64 = 64 * 1024; // each claims 64 KiB…
        const ACTUAL: usize = 4 * 1024; //  …and delivers 4 KiB.
                                        // Retained total is 24 KiB; the cap is 96 KiB — comfortably enough — but
                                        // six simultaneous 64 KiB claims are 384 KiB, so they MUST contend.
        let budget = Arc::new(ByteBudget::new(96 * 1024));
        let peak = Arc::new(AtomicU64::new(0));
        // The sampler waits with the readers: started late, it saw nothing.
        let gate = Arc::new(Barrier::new(READERS + 1));
        let ok = Arc::new(AtomicU64::new(0));
        let sampling = Arc::new(std::sync::atomic::AtomicBool::new(true));

        let sampler = {
            let budget = budget.clone();
            let peak = peak.clone();
            let sampling = sampling.clone();
            let gate = gate.clone();
            std::thread::spawn(move || {
                gate.wait();
                while sampling.load(Ordering::Relaxed) {
                    peak.fetch_max(budget.in_flight(), Ordering::Relaxed);
                    std::thread::yield_now();
                }
            })
        };

        std::thread::scope(|scope| {
            for _ in 0..READERS {
                let budget = budget.clone();
                let gate = gate.clone();
                let ok = ok.clone();
                scope.spawn(move || {
                    let mut reservation = BudgetReservation::new(Some(&budget));
                    let reader = SlowReader {
                        left: ACTUAL,
                        chunk: 512,
                    };
                    gate.wait();
                    if let Ok(bytes) = read_capped(reader, None, Some(DECLARED), &mut reservation) {
                        assert_eq!(bytes.len(), ACTUAL);
                        reservation.commit();
                        ok.fetch_add(1, Ordering::Relaxed);
                    }
                });
            }
        });
        sampling.store(false, Ordering::Relaxed);
        let _ = sampler.join();

        assert_eq!(
            ok.load(Ordering::Relaxed),
            READERS as u64,
            "every reader's retained bytes fit the cap; prolonged contention over \
             speculative claims must not fail any of them",
        );
        assert_eq!(
            budget.observed(),
            (READERS * ACTUAL) as u64,
            "only the delivered bytes stay accounted",
        );
        let observed = peak.load(Ordering::Relaxed);
        assert!(observed > 0, "the sampler must have observed the reads");
        assert!(
            observed <= 96 * 1024,
            "in-flight reservation peaked at {observed} bytes, above the 96 KiB cap",
        );
    }

    /// Aggregate IN-FLIGHT read allocation must never exceed the configured
    /// budget, even with many workers reading concurrently and files that GREW
    /// after discovery.
    ///
    /// The read used to slurp the whole file and charge the budget afterwards,
    /// so N workers each held a full file before any of them accounted for it —
    /// the aggregate overshot by roughly `workers x file size`, invisible to a
    /// check that only looked at the final total.
    #[test]
    fn concurrent_reads_never_exceed_the_aggregate_budget_in_flight() {
        use std::fs;
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::sync::Arc;

        let dir = std::env::temp_dir().join(format!(
            "muundo-budget-conc-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // 8 files of ~256 KiB each (2 MiB total) against a 512 KiB budget: only
        // a couple can be in flight at once, and the rest must fail.
        let file_bytes = 256 * 1024usize;
        let n_files = 8usize;
        let mut paths = Vec::new();
        for i in 0..n_files {
            let p = dir.join(format!("m{i}.py"));
            fs::write(&p, "x = 1\n".repeat(file_bytes / 6)).unwrap();
            paths.push(p.canonicalize().unwrap());
        }

        let budget = Arc::new(ByteBudget::new(512 * 1024));
        // Highest aggregate in-flight reservation observed by any worker.
        let peak = Arc::new(AtomicU64::new(0));

        std::thread::scope(|scope| {
            for p in &paths {
                let budget = budget.clone();
                let peak = peak.clone();
                scope.spawn(move || {
                    // Sample the aggregate for as long as this worker reads,
                    // so the observation window really covers the read.
                    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
                    let sampler = {
                        let budget = budget.clone();
                        let peak = peak.clone();
                        let done = done.clone();
                        std::thread::spawn(move || {
                            while !done.load(Ordering::Relaxed) {
                                peak.fetch_max(budget.in_flight(), Ordering::Relaxed);
                                std::hint::spin_loop();
                            }
                        })
                    };
                    let _ = parse_file_contained(
                        p,
                        ParseOptions::default(),
                        None,
                        None,
                        Some(&budget),
                        None,
                    );
                    done.store(true, Ordering::Relaxed);
                    let _ = sampler.join();
                });
            }
        });

        let observed = peak.load(Ordering::Relaxed);
        // The budget must be charged DURING the read, not after it: a peak of
        // zero means every worker had already finished reading (and allocating)
        // before anything was accounted for — exactly the overshoot this guards.
        assert!(
            observed > 0,
            "no in-flight reservation was ever observed — bytes are being charged \
             after the read instead of before",
        );
        assert!(
            observed <= 512 * 1024,
            "aggregate in-flight reservation peaked at {observed} bytes, above the 512 KiB budget",
        );
        // A TRUE breach is sticky: once the cap was crossed the whole workload
        // fails, even for a file that would now fit.
        let small = dir.join("tiny.py");
        fs::write(&small, "y = 2\n").unwrap();
        let res = parse_file_contained(
            &small.canonicalize().unwrap(),
            ParseOptions::default(),
            None,
            None,
            Some(&budget),
            None,
        )
        .map(|_| ());
        assert!(
            matches!(res, Err(Error::LimitExceeded { .. })),
            "a breached budget stays blown for the whole workload: {res:?}",
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_file_contained_bails_before_parsing_when_budget_exhausted() {
        use std::fs;
        let dir =
            std::env::temp_dir().join(format!("muundo-budget-{}-{}", std::process::id(), line!()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let f = dir.join("m.py");
        // Valid Python that WOULD parse fine — proves the bail is the budget, not
        // a parse error.
        fs::write(&f, "def handler(x):\n    return x + 1\n").unwrap();
        let f_canon = f.canonicalize().unwrap();

        // A budget with room parses normally (control).
        let ok_budget = ByteBudget::new(10_000);
        assert!(
            parse_file_contained(
                &f_canon,
                ParseOptions::default(),
                None,
                None,
                Some(&ok_budget),
                None
            )
            .is_ok(),
            "a file within budget must parse",
        );

        // An already-exhausted budget: the read reserves the file's bytes, the
        // reservation crosses the (tiny) cap, and parse_file_contained returns
        // LimitExceeded WITHOUT producing a ParsedFile — i.e. the source string,
        // tree and entities are never built/retained for this file.
        let tight = ByteBudget::new(4);
        let res = parse_file_contained(
            &f_canon,
            ParseOptions::default(),
            None,
            None,
            Some(&tight),
            None,
        )
        .map(|_| ());
        assert!(
            matches!(res, Err(Error::LimitExceeded { .. })),
            "an exhausted budget must reject the file before parsing: {res:?}",
        );

        let _ = fs::remove_dir_all(&dir);
    }
    /// A parsed file's path — the identifier every entity and every per-file
    /// map is keyed on — must use POSIX separators whatever the platform.
    ///
    /// On Windows it used to carry `\`, so `<file>::<name>` identifiers came
    /// out as `gc\lib.go::Helper` and no consumer matching `gc/lib.go::Helper`
    /// found them. The subdirectory is what makes this test meaningful: a file
    /// directly under the root has no separator to get wrong.
    #[test]
    fn a_parsed_file_path_uses_posix_separators() {
        let dir =
            std::env::temp_dir().join(format!("muundo-sep-{}-{}", std::process::id(), line!()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("gc")).unwrap();
        let file = dir.join("gc").join("lib.go");
        std::fs::write(&file, "package gc\nfunc Helper() {}\n").unwrap();

        let pf = parse_file_contained(&file, ParseOptions::default(), Some(&dir), None, None, None)
            .unwrap();

        assert!(
            !pf.file_path.contains('\\'),
            "file_path kept a backslash: {}",
            pf.file_path
        );
        assert!(pf.file_path.ends_with("gc/lib.go"), "{}", pf.file_path);
        for e in &pf.entities {
            assert!(
                !e.qualified_name.contains('\\'),
                "qualified name kept a backslash: {}",
                e.qualified_name
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
