//! Per-language import resolution.
//!
//! The core entry point is `resolve`, which takes a raw import spec (as
//! emitted by each language's `extract_imports`), the source file that issued
//! the import, and a map of all known parsed files. It returns the index of
//! the target file in `file_paths`, or `None` if resolution failed.
//!
//! Resolution is strictly static — no Python/TS compiler execution. When a
//! static trace can't complete (e.g. dynamic re-exports, runtime `__all__`
//! computation), we return `None` rather than fabricate a match.
//!
//! See the project root `FUTURE_OPTIMIZATIONS.md` for the list of static-only
//! limitations we consciously accept.
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub use super::is_config_governed;
use super::language_module::{ExternalLanguage, ModuleNameCase};
use super::{Language, ParsedFile};
use crate::models::ConfigInputKind;

mod composer;

/// Bounds on configuration-file reads (`tsconfig.json` / `jsconfig.json` and
/// their `extends` targets). Source files are admitted through the analyzer's
/// size gates (`max_file_size` / `max_total_bytes`), and configs must obey the
/// same policy: read with a bare `read_to_string`, a multi-GiB tsconfig (or an
/// `extends` chain of large configs) would bypass every memory cap the analysis
/// enforces. The analyzer passes its own limits down so configs stay bounded.
#[derive(Clone)]
pub struct ConfigReadLimits {
    /// Per-config byte cap. A config larger than this is rejected BEFORE being
    /// read into memory (metadata check) — mirrors `AnalyzeOptions::max_file_size`.
    pub max_config_bytes: u64,
    /// The analysis's OWN aggregate byte budget, shared with source reads.
    ///
    /// It used to be a second budget of the same size
    /// (`max_total_config_bytes`, mirroring `max_total_bytes`), so a request
    /// could reach twice the aggregate the server admitted it for: the memory
    /// semaphore weighs `max_total_bytes`, and configs spent that much again
    /// beside it. `extends` chains make that reachable — each link is a
    /// separate file, and each was charged to the budget nobody was watching.
    ///
    /// One budget now. A config is admitted through the same counter as a
    /// source file, so `source + config ≤ max_total_bytes` holds by
    /// construction and the weight the server computes covers both.
    ///
    /// `None` only where there is no analysis behind the read — a resolver
    /// built directly by a test — and then the per-config cap is the only
    /// bound, which is what it was before any of this existed.
    pub aggregate_budget: Option<std::sync::Arc<crate::parser::ByteBudget>>,
    /// Cooperative cancellation: checked before each config read so a
    /// cancelled analysis stops probing/reading configs immediately.
    pub cancel: crate::cancel::CancellationToken,
}

impl Default for ConfigReadLimits {
    /// The per-file size default, no shared budget, and a live token.
    fn default() -> Self {
        Self {
            max_config_bytes: crate::analyzer::DEFAULT_MAX_FILE_SIZE,
            aggregate_budget: None,
            cancel: crate::cancel::CancellationToken::new(),
        }
    }
}

/// Process-wide count of configs refused for want of SHARED byte budget.
///
/// A deterministic signal for `core/benches/peak_rss.rs`, which cannot read a
/// resolver's private counters: it runs a whole analysis and needs one number
/// that says whether the shared allowance actually bit. Accumulates, so a
/// benchmark reads it before and after and takes the difference.
pub(crate) static CONFIGS_REFUSED_FOR_BUDGET: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Read the process-wide refusal count (see `CONFIGS_REFUSED_FOR_BUDGET`).
pub fn configs_refused_for_budget() -> u64 {
    CONFIGS_REFUSED_FOR_BUDGET.load(std::sync::atomic::Ordering::Relaxed)
}

/// Default cap on the shared `(source_file, target)` resolution memo (entries).
/// At ~a couple hundred bytes per entry this bounds the memo to tens of MiB on
/// the most import-dense workspaces. Override via `MUUNDO_RESOLVE_MEMO_CAP`
/// or [`ResolutionContext::with_memo_cap`].
pub const DEFAULT_RESOLVE_MEMO_CAP: usize = 262_144;

/// The immutable per-file lookup indexes every resolver pass needs. Built
/// ONCE per analysis (all passes share the same file list, enforced by the
/// context guard) and shared by `Arc` — each `ImportResolver::new` used to
/// rebuild all of them (stem normalization + two bucket maps over every
/// file), four times per analysis.
pub struct FileIndexes {
    /// Per-file path stem (extension stripped, '/'-normalized).
    stems: Vec<String>,
    /// Last path segment (basename) → original file indices, in order.
    by_basename: HashMap<String, Vec<usize>>,
    /// Last STEM segment → indices, in order.
    generic_by_last_seg: HashMap<String, Vec<usize>>,
    /// The same terminal buckets folded in ASCII case, allocated lazily only
    /// if an external language opts into case-insensitive file-stem imports.
    generic_by_folded_last_seg: std::sync::OnceLock<HashMap<String, Vec<usize>>>,
    /// file_path → its index (also the INTERNED file id for memo keys).
    file_id: HashMap<String, u32>,
    /// Canonicalised path per file, when the file exists. Needed because
    /// tsconfig discovery canonicalises what it finds, and on Windows the
    /// canonical form is verbatim and expands 8.3 short names — so a candidate
    /// derived from it (`\\?\C:\Users\runneradmin\...`) never string-matches
    /// the file list (`C:\Users\RUNNER~1\...`) however identical the two are.
    /// One stat per file at build time, against a lookup that otherwise fails.
    canonical: Vec<Option<PathBuf>>,
}

impl FileIndexes {
    /// `anchor` is what the identities in `file_paths` are relative to. It is
    /// needed for `canonical` alone, and it is not optional: `canonicalize` on a
    /// relative path resolves against the PROCESS's working directory, which for
    /// `muundo-server` is never the analysis root.
    fn build(file_paths: &[String], anchor: &Path) -> Self {
        let stems: Vec<String> = file_paths
            .iter()
            .map(|fp| {
                Path::new(fp)
                    .with_extension("")
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect();
        let mut by_basename: HashMap<String, Vec<usize>> = HashMap::new();
        for (i, fp) in file_paths.iter().enumerate() {
            by_basename
                .entry(path_basename(fp).to_string())
                .or_default()
                .push(i);
        }
        let mut generic_by_last_seg: HashMap<String, Vec<usize>> = HashMap::new();
        for (i, stem) in stems.iter().enumerate() {
            let last = stem.rsplit('/').next().unwrap_or(stem.as_str());
            if last.is_empty() {
                continue;
            }
            generic_by_last_seg
                .entry(last.to_string())
                .or_default()
                .push(i);
        }
        let canonical: Vec<Option<PathBuf>> = file_paths
            .iter()
            .map(|fp| crate::witness::canonicalize(&anchor.join(fp)).ok())
            .collect();
        let file_id: HashMap<String, u32> = file_paths
            .iter()
            .enumerate()
            .map(|(i, fp)| (fp.clone(), i as u32))
            .collect();
        Self {
            stems,
            by_basename,
            generic_by_last_seg,
            generic_by_folded_last_seg: std::sync::OnceLock::new(),
            file_id,
            canonical,
        }
    }

    /// Retrieve the candidate file indices for a final path segment. Build the
    /// ASCII-folded buckets only on the first opted-in lookup, retaining all
    /// candidates (including names that differ only by case).
    fn generic_candidates(&self, last: &str, folded: bool) -> Option<&[usize]> {
        if !folded {
            return self.generic_by_last_seg.get(last).map(Vec::as_slice);
        }
        let buckets = self.generic_by_folded_last_seg.get_or_init(|| {
            let mut buckets: HashMap<String, Vec<usize>> = HashMap::new();
            for (last, indices) in &self.generic_by_last_seg {
                buckets
                    .entry(last.to_ascii_lowercase())
                    .or_default()
                    .extend_from_slice(indices);
            }
            buckets
        });
        buckets.get(&last.to_ascii_lowercase()).map(Vec::as_slice)
    }
}

/// State shared by every [`ImportResolver`] of ONE analysis.
///
/// The analysis pipeline resolves imports in FOUR passes (call-edge
/// resolution, dependency-target resolution, TS request-shape promotion,
/// state-flow import reachability), and within a pass it used to resolve the
/// SAME `(source_file, target)` once per call edge. Each resolution can touch
/// the filesystem (Python project-root marker probes, tsconfig discovery and
/// `extends` reads, Rust crate-root probes) — so probe count scaled with
/// call-edge count instead of with the number of DISTINCT imports, and each
/// pass re-parsed every tsconfig the previous pass had already parsed.
///
/// The context owns all cross-call caches (bounded resolution memo, Python
/// roots per source directory, parsed/nearest tsconfig, Rust crate roots) plus
/// the config-read accounting, and is borrowed by each pass's resolver. The
/// resolvers themselves stay cheap borrow-views (per-pass basename/stem
/// indexes over the same file list).
///
/// Single-threaded by design (`RefCell`/`Cell`): resolution passes run on the
/// analyzer thread.
pub struct ResolutionContext {
    /// Bounds on config-file reads (see [`ConfigReadLimits`]).
    pub limits: ConfigReadLimits,
    /// Max entries in `resolve_memo`; once full, new results are simply not
    /// memoized (lookups keep hitting for the entries already present).
    memo_cap: usize,
    /// `(interned file id, interned target id)` → resolved `file_paths`
    /// index. Numeric keys: a memo HIT allocates NOTHING (the old owned
    /// `(String, String)` key was built before every lookup). Valid across
    /// passes because every pass builds its file list in the same
    /// `parsed_files` order — guarded below.
    resolve_memo: std::cell::RefCell<HashMap<(u32, u32), Option<usize>>>,
    /// Normalized target string → interned id (one allocation per DISTINCT
    /// target, at first insertion only).
    target_ids: std::cell::RefCell<HashMap<String, u32>>,
    /// The shared per-file indexes (see [`FileIndexes`]), built on first
    /// resolver construction.
    indexes: std::cell::RefCell<Option<Arc<FileIndexes>>>,
    /// How many times the indexes were BUILT — observable so the bench can
    /// assert construction is once-per-analysis, not once-per-pass.
    index_builds: std::cell::Cell<u32>,
    /// Python project-root discovery per SOURCE DIRECTORY (each walk stats
    /// `pyproject.toml`/`setup.py` up the tree).
    python_roots: std::cell::RefCell<HashMap<PathBuf, Arc<Vec<PathBuf>>>>,
    /// Rust crate-root discovery per source directory (stats `lib.rs`/`main.rs`
    /// up the tree).
    crate_roots: std::cell::RefCell<HashMap<PathBuf, Option<PathBuf>>>,
    /// The library crates of the analysed tree, by the name Rust source
    /// writes for each; `None` for a name two of them carry. Read once.
    tree_crates: std::cell::RefCell<Option<TreeCrates>>,
    /// The manifest of the package each source directory belongs to, with
    /// its text.
    manifests: std::cell::RefCell<HashMap<PathBuf, Option<Manifest>>>,
    /// Nearest resolved tsconfig for every visited directory (memoized upward
    /// walk).
    nearest_config: std::cell::RefCell<HashMap<PathBuf, Option<Arc<TsConfig>>>>,
    /// Nearest `go.mod` for every visited directory, the same walk for Go.
    go_modules: std::cell::RefCell<HashMap<PathBuf, Option<Arc<GoModule>>>>,
    /// How the nearest `go.mod` was decided, per directory.
    module_selections: std::cell::RefCell<HashMap<PathBuf, Selection>>,
    /// Nearest `composer.json` for every visited directory, the same walk
    /// for PHP.
    composers: std::cell::RefCell<HashMap<PathBuf, Option<Arc<composer::Composer>>>>,
    /// How the nearest `composer.json` was decided, per directory.
    composer_selections: std::cell::RefCell<HashMap<PathBuf, Selection>>,
    /// Parsed configs keyed by CANONICAL config path (each config + `extends`
    /// target read and parsed once per ANALYSIS, not once per pass).
    /// Bounded READ + JSON5 parse of a config, cached by canonical path alone.
    /// Depth-independent, so every depth variant of a shared config reuses ONE
    /// read — re-reading would re-charge the cumulative config-byte budget.
    /// `None` = opened but unusable (already recorded as a config failure).
    parsed_json: std::cell::RefCell<HashMap<PathBuf, Option<Arc<serde_json::Value>>>>,
    /// MERGED config (own settings + resolved `extends` chain), keyed by
    /// `(canonical path, remaining extends hops)`. The merge DEPENDS on the
    /// remaining depth — at 0 the chain is truncated — so keying it by path
    /// alone made a shared config's inheritance depend on which consumer
    /// resolved it FIRST (a nearest config sees the full chain, the same file
    /// reached as a deep ancestor sees it truncated), making both the resulting
    /// aliases and the partial-analysis notes order-dependent.
    // clippy::type_complexity says to name this. The KEY is the thing worth
    // seeing — `(path, depth)` is what the comment above spends three lines
    // explaining — and an alias would hide exactly that.
    #[allow(clippy::type_complexity)]
    merged_config: std::cell::RefCell<HashMap<(PathBuf, u32), Option<Arc<TsConfig>>>>,
    /// Paths whose merge is CURRENTLY being resolved — circular `extends`
    /// detection. Deliberately separate from the parse cache: a `None`
    /// placeholder there would be indistinguishable from "this config is
    /// unusable" and would poison the reusable parse for every later consumer.
    /// The ACTIVE resolution stack, innermost last — an ordered stack rather
    /// than a membership set so a detected cycle can name the participants
    /// (`a → b → a`) in its partial-analysis note instead of just being broken
    /// silently.
    resolving: std::cell::RefCell<Vec<PathBuf>>,
    /// Config bytes actually read, charged against the cumulative limit.
    config_bytes_spent: std::cell::Cell<u64>,
    /// Configs refused because the SHARED byte budget had nothing left — see
    /// `note_config_refused_for_budget`.
    configs_refused_for_budget: std::cell::Cell<u32>,
    /// Configs rejected by the limits (oversized / over budget / cancelled).
    skipped_configs: std::cell::Cell<u32>,
    /// Configs that were OPENED but could not be USED — invalid UTF-8
    /// (decode failure) or malformed JSON5 (parse failure). `(path, reason)`
    /// so the analyzer can name each one in `partial_analysis` rather than a
    /// bare count. Distinct from a MISSING config (a config that does not
    /// exist is not a degradation — it simply is not there).
    config_failures: std::cell::RefCell<Vec<(String, String)>>,
    /// Every config that was READ, PARSED and USED, keyed by canonical path:
    /// the BLAKE3 digest of the bytes consumed, and what the file is. This is
    /// the analysis's second manifest — the first, `file_hashes`, covers source
    /// — and it exists so `verify` can re-read the files that decided how
    /// imports resolved. Recorded once per file, at the one place a config's
    /// bytes are turned into a value: a config read twice is read once here.
    config_inputs:
        std::cell::RefCell<std::collections::BTreeMap<PathBuf, (String, ConfigInputKind)>>,
    /// How the nearest configuration was decided, per directory. The other
    /// half of the resolution evidence: the configs that were read say what
    /// the aliases meant, and these say why THOSE were the nearest ones.
    selections: std::cell::RefCell<std::collections::BTreeMap<PathBuf, Selection>>,
    /// Membership index over `config_failures`, so deduplication is O(1) per
    /// insert instead of a linear scan of the growing vector. With many invalid
    /// configs (or the same one re-hit across passes) the scan was quadratic.
    /// The vector is kept for stable report ORDER; the set only answers "seen?".
    config_failure_seen: std::cell::RefCell<HashSet<(String, String)>>,
    /// Filesystem metadata/read touches performed by resolution (marker-file
    /// stats, config opens, crate-root probes, containment canonicalizations).
    /// The scaling benchmark asserts this grows with DISTINCT imports, not
    /// with call-edge count.
    fs_probes: std::cell::Cell<u64>,
    /// Python (root × candidate) traversals performed by
    /// `resolve_python_in_roots` — one per root per resolve after collapsing
    /// the redundant `prefer_init` double pass. The bench asserts an
    /// UNRESOLVED import costs exactly one traversal per root, not two.
    python_root_traversals: std::cell::Cell<u64>,
    /// Guard for memo validity: every resolver sharing this context must be
    /// built over the SAME file list (len + endpoints checked always, full
    /// equality in debug builds).
    file_list_guard: std::cell::RefCell<Option<(usize, String, String)>>,
    /// Test-only: invoked between the config metadata check and the read, so
    /// a test can deterministically mutate the file in that window (models
    /// growth between stat and read).
    #[cfg(test)]
    pub(crate) test_after_stat: std::cell::RefCell<Option<Box<dyn FnMut()>>>,
}

impl ResolutionContext {
    /// A context for one analysis, with the memo cap read from
    /// `MUUNDO_RESOLVE_MEMO_CAP` when it is set and parses.
    pub fn new(limits: ConfigReadLimits) -> Self {
        let memo_cap = std::env::var("MUUNDO_RESOLVE_MEMO_CAP")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(DEFAULT_RESOLVE_MEMO_CAP);
        Self::with_memo_cap(limits, memo_cap)
    }

    /// Explicit memo-entry cap (tests / callers that must not read env vars).
    pub fn with_memo_cap(limits: ConfigReadLimits, memo_cap: usize) -> Self {
        Self {
            limits,
            memo_cap,
            resolve_memo: std::cell::RefCell::new(HashMap::new()),
            target_ids: std::cell::RefCell::new(HashMap::new()),
            indexes: std::cell::RefCell::new(None),
            index_builds: std::cell::Cell::new(0),
            python_roots: std::cell::RefCell::new(HashMap::new()),
            crate_roots: std::cell::RefCell::new(HashMap::new()),
            tree_crates: std::cell::RefCell::new(None),
            manifests: std::cell::RefCell::new(HashMap::new()),
            nearest_config: std::cell::RefCell::new(HashMap::new()),
            go_modules: std::cell::RefCell::new(HashMap::new()),
            module_selections: std::cell::RefCell::new(HashMap::new()),
            composers: std::cell::RefCell::new(HashMap::new()),
            composer_selections: std::cell::RefCell::new(HashMap::new()),
            parsed_json: std::cell::RefCell::new(HashMap::new()),
            merged_config: std::cell::RefCell::new(HashMap::new()),
            resolving: std::cell::RefCell::new(Vec::new()),
            config_bytes_spent: std::cell::Cell::new(0),
            configs_refused_for_budget: std::cell::Cell::new(0),
            skipped_configs: std::cell::Cell::new(0),
            config_failures: std::cell::RefCell::new(Vec::new()),
            config_inputs: std::cell::RefCell::new(std::collections::BTreeMap::new()),
            selections: std::cell::RefCell::new(std::collections::BTreeMap::new()),
            config_failure_seen: std::cell::RefCell::new(HashSet::new()),
            fs_probes: std::cell::Cell::new(0),
            python_root_traversals: std::cell::Cell::new(0),
            file_list_guard: std::cell::RefCell::new(None),
            #[cfg(test)]
            test_after_stat: std::cell::RefCell::new(None),
        }
    }

    /// How many configs were REJECTED by [`ConfigReadLimits`] across every
    /// pass of this analysis. Non-zero means resolution ran without configs
    /// it would otherwise have used — the analyzer surfaces this as an
    /// in-band partial-analysis note instead of degrading silently.
    pub fn skipped_config_count(&self) -> u32 {
        self.skipped_configs.get()
    }

    /// Filesystem touches performed by resolution so far (see field doc).
    pub fn fs_probe_count(&self) -> u64 {
        self.fs_probes.get()
    }

    /// How many times the shared file indexes were BUILT (must stay 1 no
    /// matter how many resolver passes run).
    pub fn index_build_count(&self) -> u32 {
        self.index_builds.get()
    }

    /// Distinct normalized targets interned so far — a stable count across
    /// repeated resolves proves memo hits allocate no keys.
    pub fn interned_target_count(&self) -> usize {
        self.target_ids.borrow().len()
    }

    /// `(path, reason)` for every config OPENED but unusable (decode / parse
    /// failure). The analyzer surfaces these in `partial_analysis`.
    pub fn config_failures(&self) -> Vec<(String, String)> {
        self.config_failures.borrow().clone()
    }

    /// Every configuration this analysis consumed, canonical path first, with
    /// the digest of the bytes it used. The analyzer turns each into a
    /// [`ConfigInput`](crate::models::ConfigInput) named relative to the
    /// analysis anchor.
    pub fn config_inputs(&self) -> Vec<(PathBuf, String, ConfigInputKind)> {
        self.config_inputs
            .borrow()
            .iter()
            .map(|(p, (hash, kind))| (p.clone(), hash.clone(), *kind))
            .collect()
    }

    /// The `go.mod` decision recorded for `dir`, if the walk has made one.
    pub fn module_selection_for(&self, dir: &Path) -> Option<Selection> {
        self.module_selections.borrow().get(dir).cloned()
    }

    /// Record how the nearest `go.mod` was decided for one directory.
    fn record_module_selection(&self, dir: &Path, selection: Selection) {
        self.module_selections
            .borrow_mut()
            .entry(dir.to_path_buf())
            .or_insert(selection);
    }

    /// The decision recorded for `dir`, if the walk has made one.
    pub fn selection_for(&self, dir: &Path) -> Option<Selection> {
        self.selections.borrow().get(dir).cloned()
    }

    /// Record how the nearest configuration was decided for one directory.
    /// Written once per directory: the walk is memoized, so a second visit
    /// returns the same answer without probing again.
    fn record_selection(&self, dir: &Path, selection: Selection) {
        self.selections
            .borrow_mut()
            .entry(dir.to_path_buf())
            .or_insert(selection);
    }

    /// Record a config whose bytes were read, parsed and kept.
    fn note_config_input(&self, path: &Path, text: &str) {
        let kind = match path.file_name().and_then(|n| n.to_str()) {
            Some("tsconfig.json") => ConfigInputKind::TsConfig,
            Some("jsconfig.json") => ConfigInputKind::JsConfig,
            Some("go.mod") => ConfigInputKind::GoMod,
            Some("package.json") => ConfigInputKind::PackageJson,
            Some("composer.json") => ConfigInputKind::ComposerJson,
            // Any other name is a file an `extends` chain reached.
            _ => ConfigInputKind::Extended,
        };
        self.config_inputs.borrow_mut().insert(
            path.to_path_buf(),
            (blake3::hash(text.as_bytes()).to_hex().to_string(), kind),
        );
    }

    /// Python (root × candidate) traversals performed so far (see field doc).
    pub fn python_root_traversal_count(&self) -> u64 {
        self.python_root_traversals.get()
    }

    /// Count one filesystem probe (see `fs_probe_count`).
    fn count_probe(&self) {
        self.fs_probes.set(self.fs_probes.get() + 1);
    }

    /// Count a config that was not used, for any reason.
    fn note_skipped_config(&self) {
        self.skipped_configs.set(self.skipped_configs.get() + 1);
    }

    /// A config the SHARED byte budget refused, counted separately.
    ///
    /// `skipped_configs` mixes every reason a config was not used — oversized,
    /// cancelled, unparseable — so a benchmark reading it cannot tell the
    /// budget from anything else. This counts one thing, which is what makes it
    /// usable as a signal: a run where it is non-zero is a run where source and
    /// configuration genuinely shared one allowance and the allowance ran out.
    fn note_config_refused_for_budget(&self) {
        self.configs_refused_for_budget
            .set(self.configs_refused_for_budget.get() + 1);
        CONFIGS_REFUSED_FOR_BUDGET.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.note_skipped_config();
    }

    /// Configs this analysis refused for want of shared budget.
    pub fn configs_refused_for_budget(&self) -> u32 {
        self.configs_refused_for_budget.get()
    }

    /// Record a config that was opened but could not be used (decode / parse
    /// failure, or an `extends` parent that could not be applied). Also counts
    /// toward the skip total (resolution ran without it).
    ///
    /// DEDUPLICATED by `(path, reason)`: the same config is merged once per
    /// distinct remaining-depth, so an unapplied `extends` would otherwise be
    /// reported — and counted — once per depth variant, making the note list
    /// depend on how many chains happened to reach that file.
    fn note_config_failure(&self, path: &Path, reason: String) {
        let entry = (path.display().to_string(), reason);
        // O(1) membership check via the set; `insert` returns false for a
        // duplicate, so a repeated failure is dropped without touching the
        // vector or the warn log.
        if !self.config_failure_seen.borrow_mut().insert(entry.clone()) {
            return;
        }
        tracing::warn!("unusable config {}: {}", entry.0, entry.1);
        self.config_failures.borrow_mut().push(entry);
        self.skipped_configs.set(self.skipped_configs.get() + 1);
    }
}

/// A library crate of the analysed tree.
#[derive(Clone, Debug)]
struct TreeCrate {
    /// The package's name, as a manifest depending on it writes it.
    package: String,
    /// Its `Cargo.toml`.
    manifest: PathBuf,
    /// The directory of its library root, where its module paths start.
    root: PathBuf,
}

impl Default for ResolutionContext {
    /// A context with the default read limits.
    fn default() -> Self {
        Self::new(ConfigReadLimits::default())
    }
}

/// Maximum length of an `extends` inheritance chain that is followed. Beyond
/// this, `parse_config` records a truncation note (so the report is marked
/// partial) instead of silently dropping the remaining ancestors.
const MAX_EXTENDS_DEPTH: u32 = 8;

/// How the nearest configuration was decided for ONE directory.
///
/// `candidates` are the paths that were examined and held NO directory entry,
/// in the order they were examined, from the directory itself upwards.
/// `selected` is the config that won. Together they are the decision, and a
/// verifier can re-check both halves: the empty places are still empty, and the
/// chosen file still hashes to what the report says.
/// Paths are NATIVE and absolute: naming them for a report — and deciding what
/// to do with one that falls outside the analysed root — is the analyzer's job,
/// where that rule already lives.
#[derive(Debug, Clone, Default)]
pub struct Selection {
    pub candidates: Vec<PathBuf>,
    pub selected: Option<PathBuf>,
}

/// A Go module: the path its `go.mod` names, and the directory it sits in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoModule {
    /// `example.com/depot`, from `module example.com/depot`.
    pub path: String,
    /// The directory holding the `go.mod`, natively.
    pub dir: PathBuf,
}

/// The module path a `go.mod` declares: its `module` directive, quoted or
/// not, without a trailing comment.
fn module_directive(text: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let line = line.split("//").next().unwrap_or(line).trim();
        let rest = line.strip_prefix("module")?;
        if !rest.starts_with(char::is_whitespace) {
            return None;
        }
        let path = rest.trim().trim_matches('"').trim_matches('`');
        (!path.is_empty()).then(|| path.to_string())
    })
}

/// What a probe for a configuration file found.
///
/// `Absent` is the one that travels into the report: the analysis LOOKED there
/// and there was nothing, and if that stops being true the nearest config for
/// that directory is a different file.
#[derive(Debug)]
enum ConfigProbe {
    /// A usable config, canonicalised, inside the boundary.
    Found(PathBuf),
    /// NO DIRECTORY ENTRY. The only outcome that becomes evidence: it is the
    /// one a verifier can re-check, and the one whose changing changes which
    /// config is nearest.
    Absent,
    /// An entry is there and resolves outside the containment boundary.
    Outside,
    /// An entry is there and could not be resolved — a link with no target, an
    /// unreadable component, storage. Carries the cause for the note.
    Unusable(String),
}

/// How a tsconfig `extends` value is classified. Platform-aware AND
/// cross-platform: a Windows-authored path (drive letter, UNC, backslashes) is
/// recognized as a PATH even when muundo runs on Linux, so it is surfaced as an
/// unresolved-parent note rather than silently swallowed as "a bare package,
/// out of scope".
#[derive(Debug, PartialEq, Eq)]
enum ExtendsKind {
    /// A relative path — `./`, `../`, or their backslash forms.
    Relative,
    /// An absolute path — POSIX `/root`, a Windows drive (`C:\`, `C:/`), or a
    /// UNC (`\\server\share`) root.
    Absolute,
    /// A bare package specifier (`@tsconfig/node18/tsconfig.json`, `pkg/...`).
    /// Deliberately out of scope: this resolver does not walk `node_modules`.
    BarePackage,
}

/// Classify an `extends` string without touching the filesystem. Replaces the
/// old `starts_with("./" | "../" | "/")` prefix test — which mistook every
/// Windows path (drive-qualified, UNC, backslash-relative) for a bare package
/// and dropped it — with explicit separator / drive / UNC recognition.
fn classify_extends(ext: &str) -> ExtendsKind {
    if is_absolute_extends(ext) {
        return ExtendsKind::Absolute;
    }
    if is_relative_extends(ext) {
        return ExtendsKind::Relative;
    }
    ExtendsKind::BarePackage
}

/// An absolute `extends`: POSIX `/root`, a Windows UNC root, or a
/// drive-qualified Windows path.
fn is_absolute_extends(ext: &str) -> bool {
    let bytes = ext.as_bytes();
    // Windows UNC (`\\server\share`) or POSIX absolute (`/root`).
    ext.starts_with("\\\\")
        || ext.starts_with('/')
        // Windows drive-qualified: `C:` optionally followed by a separator.
        || (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
}

/// The prefixes of a relative path, in both separator styles.
const RELATIVE_EXTENDS_PREFIXES: &[&str] = &["./", "../", ".\\", "..\\"];

/// A relative `extends`, asked only once the value is known not to be
/// absolute.
fn is_relative_extends(ext: &str) -> bool {
    // Relative — both separator styles.
    RELATIVE_EXTENDS_PREFIXES
        .iter()
        .any(|prefix| ext.starts_with(prefix))
        // A backslash anywhere marks a Windows path (npm specifiers use `/`), so a
        // non-absolute one is a relative path, not a package.
        || ext.contains('\\')
}

/// The tree's library crates by the name Rust source writes for each; `None`
/// for a name two of them carry.
type TreeCrates = Arc<HashMap<String, Option<TreeCrate>>>;

/// A package manifest's path and its text.
type Manifest = (PathBuf, Arc<str>);

/// A resolver shared by a single `build_import_reachability` call. Holds
/// caches for parsed tsconfig files and file-path lookups.
pub struct ImportResolver<'a> {
    pub file_paths: &'a [String],
    /// file_path -> language, for language-aware resolution.
    pub file_language: HashMap<&'a str, Language>,
    /// file_path -> raw source. Used to follow re-export chains. Borrowed from
    /// the caller's `ParsedFile`s (which outlive the resolver) rather than owned:
    /// the resolver reads the source, it never needs to retain a private copy, so
    /// a `&str` avoids duplicating every Rust file's whole source text.
    ///
    /// The three tables a file's own text fills — this one, `packages` and
    /// `top_level` — note every lookup, as the call resolver's tables do
    /// (see [`crate::reads`]): what an import resolves to depends on them.
    file_source: crate::reads::Recorded<HashMap<&'a str, &'a str>>,
    /// The package or namespace each Java, Kotlin and C# file declares, by
    /// name: the files of `com.lib.store`. Set by [`Self::with_packages`].
    packages: crate::reads::Recorded<HashMap<String, Vec<usize>>>,
    /// The top-level declarations of each Kotlin file, by `package.Name`:
    /// a Kotlin file may declare any number of classes and functions under
    /// any file name, so `import lib.helper` names a file only through what
    /// the files of `lib` declare. Set by [`Self::with_top_level`].
    top_level: crate::reads::Recorded<HashMap<String, Vec<usize>>>,
    /// Verified same-file module exports, scoped to one registered language.
    /// Empty for languages that do not opt in. Lookups are recorded like the
    /// other declared-name tables for call-resolution cache witnesses.
    declared_modules: crate::reads::Recorded<HashMap<String, Vec<usize>>>,
    /// Shared immutable per-file indexes (stems, basename buckets, terminal-
    /// segment buckets, file ids) — built ONCE per analysis via the context
    /// (see [`FileIndexes`]) and reused by every pass's resolver, not rebuilt
    /// per pass.
    indexes: Arc<FileIndexes>,
    /// All cross-call caches + config accounting, SHARED across the analysis
    /// passes (see [`ResolutionContext`]).
    ctx: &'a ResolutionContext,
    /// Canonical containment root. tsconfig discovery (the upward walk and every
    /// `extends` hop) must never open or use a config that resolves outside this
    /// boundary — otherwise a crafted `extends: "../../etc/..."` (or an absolute
    /// path, or a parent config) escapes the analysis sandbox.
    containment_root: PathBuf,
    /// What `file_paths` are RELATIVE TO — the analysis anchor.
    ///
    /// `file_paths` are report identities, not filesystem locations: they name a
    /// file the way the report does, and every one of them is relative. Import
    /// resolution, though, walks real directories — it stats `tsconfig.json` in
    /// each ancestor, looks for `lib.rs`, and checks each hop against the
    /// containment root. All of that needs a NATIVE path, which is this joined
    /// with an identity; see [`ImportResolver::native`].
    ///
    /// The two were the same string until the identities became relative, and
    /// the arithmetic silently started resolving against the process's working
    /// directory instead of the project.
    anchor: PathBuf,
    /// What [`Self::lookup_abs`] answered for each native path it was asked.
    ///
    /// Its answer depends on the path, the file list and the anchor, and the
    /// last two do not change for the life of a resolver. A Python import
    /// that names no analysed file is tried under every package root, and a
    /// miss on `<root>/<name>/__init__.py` compared the path with every
    /// `__init__.py` in the tree: on a large Python application, three quarters of the time spent
    /// resolving each call once. The same candidates come back for every
    /// file under the same roots. Bounded like the resolution memo.
    lookups: std::cell::RefCell<HashMap<PathBuf, Option<usize>>>,
    /// Each identity's native form as a string, built on the first lookup
    /// that misses: the suffix rule compared against it once per candidate,
    /// and joined and converted it every time.
    native_strings: std::cell::OnceCell<Vec<String>>,
    /// Package names declared by the root workspace; `None` means ambiguous.
    workspace_packages: std::cell::OnceCell<HashMap<String, Option<PathBuf>>>,
    /// The Go files of each package directory, tests left out, in path order:
    /// built once, on the first Go import asked about.
    go_packages: std::cell::OnceCell<HashMap<PathBuf, Vec<usize>>>,
}

/// A registration name is ASCII and cannot contain NUL, so the separator
/// keeps the language and its authored module name unambiguous.
fn declared_module_key(language: &str, name: &str, case: ModuleNameCase) -> String {
    match case {
        ModuleNameCase::Exact => format!("{language}\0{name}"),
        ModuleNameCase::AsciiInsensitive => format!("{language}\0{}", name.to_ascii_lowercase()),
    }
}

/// Last path segment of `p` (after the final `/` or `\`). Case-sensitive, to
/// exactly mirror the byte comparison `lookup_abs` used.
fn path_basename(p: &str) -> &str {
    p.rsplit(['/', '\\']).next().unwrap_or(p)
}

/// Minimal subset of `tsconfig.json` / `jsconfig.json` compiler options we use.
#[derive(Debug, Clone)]
pub struct TsConfig {
    /// Directory that contains the tsconfig.
    pub config_dir: PathBuf,
    /// `compilerOptions.baseUrl`, resolved against `config_dir`. If unset,
    /// defaults per TS spec: implicit baseUrl = config_dir when `paths` is set.
    pub base_url: PathBuf,
    /// Whether `baseUrl` was EXPLICITLY configured (here or inherited through
    /// `extends`). TypeScript resolves a non-relative specifier against
    /// `baseUrl` only when it is explicit; otherwise such a specifier is a
    /// node_modules package. The implicit `config_dir` default above exists
    /// solely to anchor `paths` entries, so it must NOT enable that lookup.
    pub base_url_explicit: bool,
    /// `compilerOptions.paths`. Each entry is `(alias key, candidate list,
    /// ANCHOR directory)`: the anchor is the `baseUrl` effective in the
    /// config that DECLARED the mapping. Inherited mappings keep the parent's
    /// anchor even when the child overrides `baseUrl` — the old single
    /// mutable `base_url` re-anchored inherited `paths` on the child's
    /// baseUrl, producing wrong resolutions. Each alias key may contain a
    /// trailing `*`; each candidate may contain a matching `*` placeholder.
    pub paths: Vec<(String, Vec<String>, PathBuf)>,
}

impl TsConfig {
    /// Canonicalize `candidate` and return it ONLY if it exists and resolves
    /// (through any symlinks) to a path inside `root`. This is the single gate for
    /// tsconfig discovery: it is applied to every upward-walk candidate AND every
    /// `extends` hop (relative, parent `../`, or absolute), so a config outside the
    /// analysis sandbox is never opened or used. Returns `None` (skip) otherwise.
    fn contained_config(candidate: &Path, root: &Path, ctx: &ResolutionContext) -> Option<PathBuf> {
        match Self::probe_config(candidate, root, ctx) {
            ConfigProbe::Found(canon) => Some(canon),
            _ => None,
        }
    }

    /// The same gate, saying WHICH answer it gave.
    ///
    /// "There is no config here" and "there is one and it is out of bounds" are
    /// different facts, and only the first is a fact a later verification can
    /// re-check: a file that was ABSENT and is now present changes which config
    /// is nearest, and so changes what every alias in that directory resolves
    /// to — with every source byte unchanged.
    ///
    /// THE ENTRY IS LOOKED AT BEFORE IT IS RESOLVED. `canonicalize` answers
    /// `NotFound` for two different worlds: nothing is there, and a symlink is
    /// there pointing at nothing. Reading the second as an absence records
    /// "this path was empty" about a path that holds a file — so a tree nobody
    /// touched fails verification the moment the link's target appears, and a
    /// dangling `tsconfig.json` link is filed as evidence instead of as the
    /// unresolved candidate it is. `symlink_metadata` describes the entry
    /// itself, which is the question being asked.
    fn probe_config(candidate: &Path, root: &Path, ctx: &ResolutionContext) -> ConfigProbe {
        ctx.count_probe();
        match crate::witness::symlink_metadata(candidate) {
            // No directory entry at all. The ONE answer that becomes evidence.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return ConfigProbe::Absent,
            // The entry cannot even be looked at (an unreadable directory, a
            // storage failure). Something may be there.
            Err(e) => return ConfigProbe::Unusable(e.to_string()),
            Ok(_) => {}
        }
        ctx.count_probe();
        let canon = match crate::witness::canonicalize(candidate) {
            Ok(canon) => canon,
            // An entry EXISTS and does not resolve: a link with no target, or a
            // component that cannot be read. Not an absence — asserting later
            // that it is still missing would be asserting something that was
            // never true.
            Err(e) => return ConfigProbe::Unusable(e.to_string()),
        };
        // The ROOT has to be canonicalised too, or the two sides are not
        // comparable. On Windows canonicalize() returns a VERBATIM path
        // (`\\?\C:\...`) and expands 8.3 short names, so
        // `\\?\C:\Users\runneradmin\...`.starts_with(`C:\Users\RUNNER~1\...`)
        // is false however identical the two locations are — tsconfig discovery
        // then found nothing at all, and every alias import went unresolved.
        let canon_root = crate::witness::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        if canon.starts_with(&canon_root) {
            ConfigProbe::Found(canon)
        } else {
            ConfigProbe::Outside
        }
    }

    /// Parse a single tsconfig `value` with an already-resolved `parent` (from
    /// `extends`) into merged options. `config_dir` is the config's directory.
    /// TS spec: `compilerOptions` merge shallow; a child's `paths` fully
    /// overrides the parent's when set. `json5` tolerates comments/trailing commas.
    fn from_value(
        value: &serde_json::Value,
        config_dir: PathBuf,
        parent: Option<&TsConfig>,
    ) -> Self {
        let compiler_opts = value.get("compilerOptions");

        let own_base_url = compiler_opts
            .and_then(|co| co.get("baseUrl"))
            .and_then(|v| v.as_str())
            .map(|s| config_dir.join(s));
        let base_url_explicit =
            own_base_url.is_some() || parent.is_some_and(|p| p.base_url_explicit);
        let base_url = own_base_url
            .or_else(|| parent.map(|p| p.base_url.clone()))
            .unwrap_or_else(|| config_dir.clone());

        // TS spec: a child's `paths` fully OVERRIDES the parent's when set.
        // When the child declares its OWN paths, they anchor on the child's
        // effective baseUrl (`base_url` above). When the child omits paths,
        // the inherited mappings keep the PARENT's per-mapping anchors —
        // never re-anchored on the child's baseUrl.
        let paths = if let Some(map) = compiler_opts
            .and_then(|co| co.get("paths"))
            .and_then(|v| v.as_object())
        {
            let mut out = Vec::new();
            for (key, val) in map {
                if let Some(arr) = val.as_array() {
                    let candidates: Vec<String> = arr
                        .iter()
                        .filter_map(|c| c.as_str().map(|s| s.to_string()))
                        .collect();
                    if !candidates.is_empty() {
                        out.push((key.clone(), candidates, base_url.clone()));
                    }
                }
            }
            out
        } else {
            parent.map(|p| p.paths.clone()).unwrap_or_default()
        };

        TsConfig {
            config_dir,
            base_url,
            base_url_explicit,
            paths,
        }
    }

    /// Expand a path alias `target` using this config's `paths`. Returns a
    /// list of absolute candidate paths (without extensions) to try.
    pub fn expand_alias(&self, target: &str) -> Vec<PathBuf> {
        // TypeScript resolves `paths` by SPECIFICITY, not declaration/sort
        // order: an EXACT pattern wins over a wildcard, and among wildcards the
        // one with the LONGEST literal prefix before `*` wins.
        //
        // Crucially, tsc then tries ONLY the winning pattern's substitutions. If
        // none of them exist, resolution fails — it does NOT fall back to a
        // less-specific pattern. Emitting every matching pattern's candidates
        // (ranked, but all present) meant the caller, which returns the first
        // path that EXISTS, silently reached a lower-ranked pattern's target
        // whenever the winner's file was absent — fabricating a dependency tsc
        // would never produce.
        // clippy::type_complexity says to name this. A name would not help:
        // it is the `bool` and the `usize` that are opaque, and an alias
        // called `RankedAlias` says no more about them than the tuple does.
        // What WOULD help is a struct with named fields; that is a change to
        // the ranking code, not to its type signature.
        #[allow(clippy::type_complexity)]
        let mut best: Option<(bool, usize, &(String, Vec<String>, PathBuf))> = None;
        for entry in &self.paths {
            if match_alias(&entry.0, target).is_none() {
                continue;
            }
            let is_exact = !entry.0.contains('*');
            let prefix_len = entry.0.split('*').next().map_or(0, |p| p.len());
            let better = match best {
                // Exact beats wildcard; among equals, the longer literal prefix
                // wins. A tie keeps the FIRST seen, so the result is stable.
                Some((best_exact, best_len, _)) => (is_exact, prefix_len) > (best_exact, best_len),
                None => true,
            };
            if better {
                best = Some((is_exact, prefix_len, entry));
            }
        }

        let Some((_, _, (pattern, candidates, anchor))) = best else {
            return Vec::new();
        };
        // Only the WINNER's substitutions, in declaration order.
        let Some(placeholder) = match_alias(pattern, target) else {
            return Vec::new();
        };
        candidates
            .iter()
            .map(|cand| {
                let resolved = cand.replacen('*', &placeholder, 1);
                // Resolve against THIS mapping's own anchor, not the config's
                // (possibly child-overridden) baseUrl.
                anchor.join(resolved)
            })
            .collect()
    }
}

/// If `pattern` matches `target`, return the substring that filled the `*`
/// placeholder. Pattern is either an exact literal or a string with exactly
/// one trailing `*` wildcard (TS spec).
fn match_alias(pattern: &str, target: &str) -> Option<String> {
    // TypeScript allows exactly ONE `*`, ANYWHERE in the key — not only a
    // trailing one (`"lib/*/internal"`, `"prefix*suffix"` are valid). Split on
    // the single `*` into (prefix, suffix): the target must start with the
    // prefix and end with the suffix, and the substring between them fills the
    // placeholder. A key without `*` is an exact literal.
    if let Some(star) = pattern.find('*') {
        // Only the first `*` is significant (TS forbids a second); treat any
        // later `*` as literal by slicing at `star`.
        let prefix = &pattern[..star];
        let suffix = &pattern[star + 1..];
        if target.len() >= prefix.len() + suffix.len()
            && target.starts_with(prefix)
            && target.ends_with(suffix)
        {
            let mid = &target[prefix.len()..target.len() - suffix.len()];
            Some(mid.to_string())
        } else {
            None
        }
    } else if pattern == target {
        Some(String::new())
    } else {
        None
    }
}

/// A config's raw text, holding the budget its bytes were admitted against.
///
/// The reservation travels with the text so the two cannot be separated: the
/// bytes are charged for exactly as long as something intends to keep them, and
/// dropping this without committing returns every one of them.
struct RawConfig<'a> {
    text: String,
    reservation: crate::parser::BudgetReservation<'a>,
}

impl<'a> ImportResolver<'a> {
    /// A resolver over `file_paths`, sharing `ctx` with every other pass of the
    /// same analysis. Panics when `ctx` was already used with a different file
    /// list, because the shared memo stores indexes into it.
    pub fn new(
        file_paths: &'a [String],
        file_language: HashMap<&'a str, Language>,
        file_source: HashMap<&'a str, &'a str>,
        containment_root: PathBuf,
        anchor: PathBuf,
        ctx: &'a ResolutionContext,
    ) -> Self {
        // The shared memo stores INDEXES into `file_paths` — every resolver
        // sharing one context must be built over the same list, in the same
        // order. Cheap always-on guard (len + endpoints); full equality is a
        // debug-build assertion at the call sites that build the list.
        {
            let mut guard = ctx.file_list_guard.borrow_mut();
            let sig = (
                file_paths.len(),
                file_paths.first().cloned().unwrap_or_default(),
                file_paths.last().cloned().unwrap_or_default(),
            );
            match guard.as_ref() {
                None => *guard = Some(sig),
                Some(prev) => assert_eq!(
                    prev, &sig,
                    "one ResolutionContext must not be shared across different file lists",
                ),
            }
        }
        // Shared indexes: built on the FIRST resolver construction of this
        // analysis, reused (Arc clone) by every later pass — the guard above
        // proves all passes see the same file list, so the indexes stay valid.
        let indexes = {
            let mut slot = ctx.indexes.borrow_mut();
            match slot.as_ref() {
                Some(idx) => idx.clone(),
                None => {
                    let built = Arc::new(FileIndexes::build(file_paths, &anchor));
                    ctx.index_builds.set(ctx.index_builds.get() + 1);
                    *slot = Some(built.clone());
                    built
                }
            }
        };
        Self {
            file_paths,
            file_language,
            file_source: crate::reads::Recorded::new(310, file_source),
            packages: crate::reads::Recorded::new(311, HashMap::new()),
            top_level: crate::reads::Recorded::new(312, HashMap::new()),
            declared_modules: crate::reads::Recorded::new(313, HashMap::new()),
            indexes,
            ctx,
            containment_root,
            anchor,
            lookups: std::cell::RefCell::new(HashMap::new()),
            native_strings: std::cell::OnceCell::new(),
            workspace_packages: std::cell::OnceCell::new(),
            go_packages: std::cell::OnceCell::new(),
        }
    }

    /// The package or namespace each file declares (`file path -> name`), so
    /// an import of a whole package — `import com.lib.store.*`, C#'s
    /// `using Shop.Store;` — can be told from one that leaves the tree.
    pub fn with_packages(mut self, declared: &HashMap<&str, &str>) -> Self {
        for (i, path) in self.file_paths.iter().enumerate() {
            if let Some(package) = declared.get(path.as_str()) {
                self.packages
                    .building()
                    .entry(package.to_string())
                    .or_default()
                    .push(i);
            }
        }
        self
    }

    /// What each Kotlin file declares at its top level, as `package.Name`
    /// (`file path -> names`), so an import of a declaration whose file is
    /// named after something else still finds it.
    pub fn with_top_level(mut self, declared: &HashMap<&str, Vec<String>>) -> Self {
        for (i, path) in self.file_paths.iter().enumerate() {
            for name in declared.get(path.as_str()).into_iter().flatten() {
                self.top_level
                    .building()
                    .entry(name.clone())
                    .or_default()
                    .push(i);
            }
        }
        self
    }

    /// Index only genuine module declarations exported by opted-in languages.
    /// The engine derives the file index itself: a plugin cannot name an
    /// arbitrary path, nor can a dangling export create a resolution.
    pub(crate) fn with_declared_modules(mut self, files: &[ParsedFile]) -> Self {
        for file in files {
            let Language::External(module) = file.language else {
                continue;
            };
            let Some(case) = module.module().declared_module_imports() else {
                continue;
            };
            let Some(index) = self.indexes.file_id.get(file.file_path.as_str()).copied() else {
                continue;
            };
            for symbol in &file.facts.declared_import_modules {
                let key = declared_module_key(module.name(), symbol, case);
                let candidates = self.declared_modules.building().entry(key).or_default();
                // Repeated offers of the same symbol by one file are one
                // dependency target. Distinct files remain ambiguous.
                let index = index as usize;
                if candidates.last() != Some(&index) {
                    candidates.push(index);
                }
            }
        }
        self
    }

    /// See [`ResolutionContext::skipped_config_count`].
    pub fn skipped_config_count(&self) -> u32 {
        self.ctx.skipped_config_count()
    }

    /// Bounded, cancellation-aware config read. Rejects (returns `None` and
    /// counts the skip) BEFORE reading into memory when the file exceeds
    /// `max_config_bytes`, when reading it would cross
    /// `max_total_config_bytes`, or when the analysis has been cancelled.
    /// Actual bytes read are charged against the cumulative budget.
    fn read_config_bounded(&self, path: &Path) -> Option<RawConfig<'a>> {
        // What the path holds is written down whatever this read makes of
        // it: a report served again must have read the same bytes.
        crate::witness::read_by_another_door(path, None);
        let (file, cap) = self.open_admitted_config(path)?;
        let (buf, reservation) = self.read_config_reserved(path, file, cap)?;
        self.finish_config_read(path, buf, cap, reservation)
    }

    /// Open a config beneath the containment root and admit its size, BEFORE a
    /// byte of it is read. Returns the handle and the per-config cap; `None`
    /// when the config is skipped, with the skip already counted.
    fn open_admitted_config(&self, path: &Path) -> Option<(std::fs::File, u64)> {
        if self.ctx.limits.cancel.is_cancelled() || crate::cancel::current_is_cancelled() {
            self.ctx.note_skipped_config();
            return None;
        }
        self.ctx.count_probe();
        // Containment-safe, NON-BLOCKING open: every component resolved
        // beneath the containment root with symlinks refused and the handle
        // fstat-proven regular (openat2 RESOLVE_BENEATH|RESOLVE_NO_SYMLINKS,
        // or the identity-bound fallback — see `verify_path::open_beneath`).
        // The plain `File::open` this replaces hung forever on a FIFO
        // tsconfig and could be raced past the pre-open canonicalization by
        // a final- or parent-component symlink swap.
        let file = match crate::verify_path::open_beneath(&self.containment_root, path) {
            Ok(f) => f,
            Err(e) => {
                tracing::warn!("refusing config {}: {e}", path.display());
                self.ctx.note_skipped_config();
                return None;
            }
        };
        let meta = match file.metadata() {
            Ok(m) => m,
            Err(_) => {
                self.ctx.note_skipped_config();
                return None;
            }
        };
        if !self.config_size_admitted(path, meta.len()) {
            return None;
        }
        #[cfg(test)]
        if let Some(hook) = self.ctx.test_after_stat.borrow_mut().as_mut() {
            hook(); // test-only: mutate the file between metadata and read
        }
        Some((file, self.ctx.limits.max_config_bytes))
    }

    /// Whether a config of `len` bytes fits under the per-config cap and inside
    /// what is left of the analysis budget. A refusal is logged and counted here.
    fn config_size_admitted(&self, path: &Path, len: u64) -> bool {
        let cap = self.ctx.limits.max_config_bytes;
        if len > cap {
            tracing::warn!(
                "skipping oversized config {} ({} bytes > max {})",
                path.display(),
                len,
                cap,
            );
            self.ctx.note_skipped_config();
            return false;
        }
        // Admitted against the analysis's OWN budget, the one source files
        // spend from. A config that does not fit is skipped, exactly as an
        // oversized one is — the analysis continues with less resolution
        // rather than failing, which is what the caller sees either way.
        if let Some(budget) = &self.ctx.limits.aggregate_budget {
            if budget.available() < len {
                tracing::warn!(
                    "skipping config {}: the analysis has {} bytes of budget left, and this \
                     config needs {}",
                    path.display(),
                    budget.available(),
                    len,
                );
                self.ctx.note_config_refused_for_budget();
                return false;
            }
        }
        true
    }

    /// Read an admitted config, reserving every chunk against the shared
    /// budget before it is allocated. Returns the bytes and the reservation
    /// holding them; `None` when the config is skipped, and then the
    /// reservation drops and every byte it claimed is returned.
    fn read_config_reserved(
        &self,
        path: &Path,
        file: std::fs::File,
        cap: u64,
    ) -> Option<(Vec<u8>, crate::parser::BudgetReservation<'a>)> {
        use std::io::Read;
        // RESERVED BEFORE ALLOCATED, chunk by chunk.
        //
        // `read_to_end` then charging afterwards is the shape this replaces:
        // the whole file was in memory before the budget heard about it, so
        // several workers could each hold a config and only then discover that
        // together they were over. The window is small and the consequence is
        // the ceiling the server admitted the request against.
        //
        // Every claim here is SPECULATIVE. A speculative refusal proves nothing
        // about the workload, so a config that cannot be admitted is skipped —
        // the analysis continues with weaker resolution — and never latches the
        // budget's breach flag against the source reads.
        let mut buf: Vec<u8> = Vec::new();
        let mut reservation = crate::parser::BudgetReservation::with_cancel(
            self.ctx.limits.aggregate_budget.as_deref(),
            Some(&self.ctx.limits.cancel),
        );
        // One past the per-config cap: reading that byte is what proves the
        // file grew past it, exactly as the source reader does.
        let hard_cap = cap.saturating_add(1);
        let mut reader = file.take(hard_cap);
        loop {
            let room = hard_cap.saturating_sub(buf.len() as u64);
            if room == 0 {
                break;
            }
            if !self.read_config_window(path, &mut reader, &mut buf, &mut reservation, room)? {
                break; // EOF inside the window we claimed
            }
            if !self.read_past_full_window(path, &mut reader, &mut buf, &mut reservation)? {
                break; // EOF, exactly at the end of the window
            }
        }
        Some((buf, reservation))
    }

    /// Reserve and read one window of at most `CONFIG_READ_CHUNK` bytes.
    ///
    /// `Some(true)` when the window filled exactly, `Some(false)` when the file
    /// ended inside it, `None` when the config is skipped (already counted).
    fn read_config_window<R: std::io::Read>(
        &self,
        path: &Path,
        reader: &mut R,
        buf: &mut Vec<u8>,
        reservation: &mut crate::parser::BudgetReservation<'a>,
        room: u64,
    ) -> Option<bool> {
        const CONFIG_READ_CHUNK: u64 = 64 * 1024;
        let granted = reservation.grow_speculative(room.min(CONFIG_READ_CHUNK));
        if granted == 0 {
            tracing::warn!(
                "skipping config {}: no aggregate budget left for the next {} bytes",
                path.display(),
                room.min(CONFIG_READ_CHUNK),
            );
            self.ctx.note_config_refused_for_budget();
            return None; // the caller's `reservation` drops → everything claimed is returned
        }
        let before = buf.len();
        buf.resize(before + granted as usize, 0);
        let (filled, outcome) = fill_config_window(reader, &mut buf[before..]);
        buf.truncate(before + filled);
        // Return the surplus of a short read at once, and promote what is
        // held from speculation to observed — those bytes are real now.
        reservation.shrink_to(buf.len() as u64);
        if outcome.is_err() {
            self.ctx.note_skipped_config();
            return None;
        }
        Some(filled as u64 == granted)
    }

    /// After a window filled exactly, find out whether the file has more.
    ///
    /// `Some(true)` when one more byte was read and charged, so reading goes
    /// on; `Some(false)` when the file ended exactly there; `None` when the
    /// config is skipped (already counted).
    fn read_past_full_window<R: std::io::Read>(
        &self,
        path: &Path,
        reader: &mut R,
        buf: &mut Vec<u8>,
        reservation: &mut crate::parser::BudgetReservation<'a>,
    ) -> Option<bool> {
        // The window filled exactly. That means EITHER the file has more,
        // OR it ended precisely here — and the two must not be confused: a
        // config whose size lands exactly ON the budget filled its last
        // window and was then skipped for want of a byte to look ahead
        // with.
        //
        // The probe reads onto the STACK, so finding out costs no budget.
        // Only a byte that actually exists is charged, and only then does
        // the loop go round again.
        let mut probe = [0u8; 1];
        match read_retrying_interrupts(reader, &mut probe) {
            Ok(0) => Some(false), // EOF, exactly at the end of the window
            Ok(_) => self.keep_probed_byte(path, probe[0], buf, reservation),
            Err(_) => {
                self.ctx.note_skipped_config();
                None
            }
        }
    }

    /// Charge and keep the byte a probe found past a full window. `None` when
    /// the budget has no room for it, which skips the config.
    fn keep_probed_byte(
        &self,
        path: &Path,
        byte: u8,
        buf: &mut Vec<u8>,
        reservation: &mut crate::parser::BudgetReservation<'a>,
    ) -> Option<bool> {
        if reservation.grow_speculative(1) == 0 {
            tracing::warn!(
                "skipping config {}: no aggregate budget left to continue reading",
                path.display(),
            );
            self.ctx.note_config_refused_for_budget();
            return None;
        }
        buf.push(byte);
        reservation.shrink_to(buf.len() as u64);
        Some(true)
    }

    /// The bytes read, as the config's text, travelling with the reservation
    /// that admitted them. `None` when they grew past the cap or are not UTF-8.
    fn finish_config_read(
        &self,
        path: &Path,
        buf: Vec<u8>,
        cap: u64,
        reservation: crate::parser::BudgetReservation<'a>,
    ) -> Option<RawConfig<'a>> {
        if buf.len() as u64 > cap {
            // It grew past the per-config cap between the stat and the read.
            self.ctx.note_skipped_config();
            return None;
        }
        // NOT committed here. The bytes only start counting for the rest of
        // the analysis once something RETAINS them, and that is one step
        // further on: `config_json` parses the text, and a malformed JSON5
        // config is discarded exactly as an undecodable one is. Committing at
        // this point charged the analysis for every unparseable config for as
        // long as it ran, and the next config was refused for capacity that
        // nothing was holding.
        //
        // So the reservation travels OUT with the text, and the caller commits
        // it when a parsed value is ready to enter the cache.
        let text = match String::from_utf8(buf) {
            Ok(text) => text,
            Err(e) => {
                // Opened and read, but the bytes are not valid UTF-8 — a
                // VISIBLE degradation, not a missing config. `reservation`
                // drops here, returning every byte it held.
                self.ctx
                    .note_config_failure(path, format!("invalid UTF-8: {e}"));
                return None;
            }
        };
        self.ctx.config_bytes_spent.set(
            self.ctx
                .config_bytes_spent
                .get()
                .saturating_add(text.len() as u64),
        );
        Some(RawConfig { text, reservation })
    }

    /// Does this specifier NAME the analysed tree?
    ///
    /// Asked only when resolution failed, to say which of two things that
    /// means: a gap in this report, or a package this analysis was never going
    /// to follow. Both used to look like the same raw string, so an import
    /// nobody could resolve was indistinguishable from one nobody intended to.
    ///
    /// Conservative on purpose. A form that unambiguously points inside the
    /// project answers yes: a relative path, a Rust `crate::`/`self::`/`super::`
    /// route, a Python explicit-relative import, and a TypeScript specifier the
    /// project's OWN `tsconfig.json` claims with a `paths` alias — the config
    /// says that name belongs to this tree, so failing to find it is a gap and
    /// not a package. An external language that opts into case-insensitive
    /// file-stem imports also declares its targets to be of this tree.
    /// Everything else answers no: `express` with no config that
    /// mentions it is a package as far as anything here can tell, and saying
    /// more would be inventing.
    pub fn targets_this_tree(&self, target: &str, source_file: &str) -> bool {
        let target = target.trim().trim_matches('"').trim_matches('\'');
        if target.is_empty() {
            return false;
        }
        let language = self.file_language.get(source_file).copied();
        if let Some(Language::External(module)) = language {
            if let Some(claimed) = self.external_tree_claim(module, target) {
                return claimed;
            }
        }
        // A relative path, in every language that writes one this way.
        if target.starts_with("./") || target.starts_with("../") {
            return true;
        }
        self.language_tree_claim(language, target, source_file)
    }

    /// A declared local module (including an ambiguous one) takes precedence
    /// over a registered language's known-external policy. No answer leaves
    /// relative paths and the ordinary language rules to classify the import.
    fn external_tree_claim(&self, module: ExternalLanguage, target: &str) -> Option<bool> {
        let implementation = module.module();
        if let Some(case) = implementation.declared_module_imports() {
            let key = declared_module_key(module.name(), target, case);
            return Some(
                self.declared_modules.contains_key(&key)
                    || !implementation.is_known_external_import(target),
            );
        }
        implementation
            .is_known_external_import(target)
            .then_some(false)
    }

    /// Apply the remaining language-specific evidence for unresolved imports.
    fn language_tree_claim(
        &self,
        language: Option<Language>,
        target: &str,
        source_file: &str,
    ) -> bool {
        match language {
            Some(Language::Rust) => is_rust_crate_route(target),
            // Python writes an explicit relative import as a leading dot.
            Some(Language::Python) => target.starts_with('.'),
            Some(Language::TypeScript | Language::Tsx | Language::JavaScript) => {
                self.claimed_by_ts_source(target, source_file)
            }
            Some(
                language @ (Language::Java | Language::Kotlin | Language::CSharp | Language::Php),
            ) => self.a_package_or_a_claimed_class(language, target, source_file),
            Some(Language::Go) => self.go_package_dir(target, source_file).is_some(),
            Some(Language::External(module)) => {
                module.module().case_insensitive_file_stem_imports()
            }
            _ => false,
        }
    }

    /// Whether a TS import is claimed by an alias or a named workspace package.
    fn claimed_by_ts_source(&self, target: &str, source_file: &str) -> bool {
        self.claimed_by_ts_config(target, source_file) || self.workspace_package(target).is_some()
    }

    /// A package of this tree, or for PHP a class a prefix of the governing
    /// `composer.json` claims.
    fn a_package_or_a_claimed_class(
        &self,
        language: Language,
        target: &str,
        source_file: &str,
    ) -> bool {
        self.a_package_of_this_tree(target)
            || (language == Language::Php && self.composer_claims(target, source_file))
    }

    /// Whether `target` is a package or namespace a file of the tree declares,
    /// or one around such a package: `Shop` and `Shop.Service` around
    /// `Shop.Service.Store`.
    fn a_package_of_this_tree(&self, target: &str) -> bool {
        let inside = |outer: &str, inner: &str| {
            inner
                .strip_prefix(outer)
                .is_some_and(|rest| rest.starts_with('.'))
        };
        self.packages.keys().any(|declared| {
            declared == target || inside(target, declared) || inside(declared, target)
        })
    }

    /// `using static Shop.Service.Store.OrderStore;` names a TYPE of a
    /// namespace the tree declares: the one file of that namespace named
    /// after it. Published `outside` before, for a type of this very tree.
    fn a_type_of_a_package(&self, target: &str) -> Option<usize> {
        let (package, ty) = target.rsplit_once('.')?;
        let named: Vec<usize> = self
            .packages
            .get(package)?
            .iter()
            .copied()
            .filter(|&i| self.indexes.stems[i].rsplit('/').next() == Some(ty))
            .collect();
        (named.len() == 1).then(|| named[0])
    }

    /// Whether the configuration governing `source_file` claims `target` with
    /// a `paths` alias.
    fn claimed_by_ts_config(&self, target: &str, source_file: &str) -> bool {
        // The project's own configuration claims this name.
        if let Some(dir) = self.native(source_file).parent() {
            if let Some(config) = self.ts_config_for(dir) {
                return !config.expand_alias(target).is_empty();
            }
        }
        false
    }

    /// What becomes of `target` imported from `source_file`: the file it names,
    /// and which of the three answers that is.
    ///
    /// ONE RULE, TWO READERS. The dependency report and call-edge resolution
    /// both have to tell a package from a gap, and a second copy of
    /// "resolve, else ask whether it claims this tree" would be a second
    /// chance to answer differently about the same import.
    pub fn classify(
        &self,
        target: &str,
        source_file: &str,
    ) -> (Option<usize>, crate::models::DependencyResolution) {
        use crate::models::DependencyResolution;
        match self.resolve(target, source_file) {
            Some(idx) => (Some(idx), DependencyResolution::InTree),
            None if self.targets_this_tree(target, source_file) => {
                (None, DependencyResolution::Unresolved)
            }
            None => (None, DependencyResolution::Outside),
        }
    }

    /// Report-only inheritance evidence for registered languages. Qualified
    /// references use a unique declared module and exact type export. Bare
    /// references additionally need the explicit imported-type opt-in and a
    /// proven unique candidate among actual imports of the source file.
    pub(crate) fn classify_type_reference(
        &self,
        target: &str,
        source: &str,
        parsed_files: &[ParsedFile],
        imports: &[&str],
    ) -> Option<(Option<usize>, crate::models::DependencyResolution)> {
        use super::language_module::{qualified_type_key, qualified_type_parts};
        use crate::models::DependencyResolution;
        let (source_file, _) = source.split_once("::")?;
        let Language::External(module) = self.file_language.get(source_file).copied()? else {
            return None;
        };
        let implementation = module.module();
        if !implementation.qualified_type_references() {
            return None;
        }
        let case = implementation.declared_module_imports()?;
        let found = if let Some((qualifier, _)) = qualified_type_parts(target) {
            let type_key = qualified_type_key(target, case)?;
            let module_key = declared_module_key(module.name(), qualifier, case);
            match self.declared_modules.get(&module_key).map(Vec::as_slice) {
                Some([index])
                    if parsed_files.get(*index).is_some_and(|file| {
                        file.file_path == self.file_paths[*index]
                            && file
                                .facts
                                .qualified_import_types
                                .binary_search(&type_key)
                                .is_ok()
                    }) =>
                {
                    Some(*index)
                }
                _ => None,
            }
        } else if implementation.imported_type_references()
            && !target.is_empty()
            && target
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-'))
        {
            self.imported_type_reference(
                source_file,
                target,
                module.name(),
                case,
                parsed_files,
                imports,
            )
        } else {
            return None;
        };
        Some((
            found,
            if found.is_some() {
                DependencyResolution::InTree
            } else {
                DependencyResolution::Unresolved
            },
        ))
    }

    /// A bare type can only be placed if every actual import names a unique
    /// local declared module and exactly one of those modules exports the
    /// full qualified type. A local type may shadow it; an imported module
    /// holding that type name without proof may make it ambiguous. Neither
    /// gap can be repaired from global type names or standard library guesses.
    fn imported_type_reference(
        &self,
        source: &str,
        target: &str,
        language: &str,
        case: ModuleNameCase,
        parsed_files: &[ParsedFile],
        imports: &[&str],
    ) -> Option<usize> {
        use super::language_module::{module_name_matches, qualified_type_key};
        let local = |file: &ParsedFile| {
            file.facts
                .local_type_names
                .iter()
                .any(|name| module_name_matches(name, target, case))
        };
        let source_index = self.indexes.file_id.get(source).copied()? as usize;
        let source_file = parsed_files.get(source_index)?;
        if source_file.file_path != source || local(source_file) || imports.is_empty() {
            return None;
        }
        let mut found: Option<(usize, String)> = None;
        for authored in imports {
            let qualifier = authored.trim().trim_matches('"').trim_matches('\'');
            let (index, file) =
                self.unique_imported_module(language, qualifier, case, parsed_files)?;
            let type_key = qualified_type_key(&format!("{qualifier}.{target}"), case)?;
            if file
                .facts
                .qualified_import_types
                .binary_search(&type_key)
                .is_ok()
            {
                if let Some((prior, key)) = found.as_ref() {
                    if prior != index || key != &type_key {
                        return None;
                    }
                } else {
                    found = Some((*index, type_key));
                }
            } else if local(file) {
                // A real type name held by this imported file but not
                // uniquely exported is not evidence that it is absent.
                return None;
            }
        }
        found.map(|(index, _)| index)
    }

    /// Identify a uniquely declared imported module and verify its record
    /// against the indexed file path before using its type evidence.
    fn unique_imported_module<'p>(
        &self,
        language: &str,
        qualifier: &str,
        case: ModuleNameCase,
        parsed_files: &'p [ParsedFile],
    ) -> Option<(&usize, &'p ParsedFile)> {
        let module_key = declared_module_key(language, qualifier, case);
        let [index] = self.declared_modules.get(&module_key)?.as_slice() else {
            return None;
        };
        let file = parsed_files.get(*index)?;
        (file.file_path == self.file_paths[*index]).then_some((index, file))
    }

    /// Main entry point. Returns index into `file_paths`.
    ///
    /// Memoized on the NORMALIZED `(source_file, target)` pair in the shared
    /// [`ResolutionContext`]: a workspace where one imported symbol is called
    /// from thousands of edges resolves it ONCE (per analysis, across all
    /// passes) instead of re-walking marker files / configs per edge. The memo
    /// is bounded (`memo_cap`); once full, results are computed but no longer
    /// stored.
    ///
    /// While a call's reads are noted (`reads`), the memo is not
    /// read: a hit would answer without the reads the answer rests on.
    pub fn resolve(&self, target: &str, source_file: &str) -> Option<usize> {
        let target = target.trim().trim_matches('"').trim_matches('\'');
        if target.is_empty() {
            return None;
        }
        // INTERNED memo key — a hit allocates nothing: the source file id
        // comes from the shared index, the target id from the interner (one
        // String allocation per DISTINCT target, at first insertion only).
        let src_id = self.indexes.file_id.get(source_file).copied();
        if let (Some(sid), Some(tid), false) = (
            src_id,
            self.ctx.target_ids.borrow().get(target).copied(),
            crate::reads::tracing(),
        ) {
            if let Some(hit) = self.ctx.resolve_memo.borrow().get(&(sid, tid)) {
                return *hit;
            }
        }
        let result = self.resolve_uncached(target, source_file);
        if let Some(sid) = src_id {
            let mut memo = self.ctx.resolve_memo.borrow_mut();
            if memo.len() < self.ctx.memo_cap {
                let mut ids = self.ctx.target_ids.borrow_mut();
                let next = ids.len() as u32;
                let tid = *ids.entry(target.to_string()).or_insert(next);
                memo.insert((sid, tid), result);
            }
        }
        result
    }

    /// Resolve with the rules of the source file's language, bypassing the memo.
    fn resolve_uncached(&self, target: &str, source_file: &str) -> Option<usize> {
        let lang = self.file_language.get(source_file).copied();
        match lang {
            // `is_typescript_family` rather than three variants by hand: ArkTS
            // was missed here and only here, so an `.ets` file parsed, yielded
            // entities, and then resolved `./sibling` through the generic
            // basename path instead of TypeScript's own rules.
            Some(l) if l.is_typescript_family() || l == Language::JavaScript => {
                self.resolve_ts(target, source_file)
            }
            Some(Language::Python) => self.resolve_python(target, source_file),
            Some(Language::Rust) => self.resolve_rust(target, source_file),
            Some(Language::Ada) => self.resolve_ada(target),
            other => self.resolve_by_package_or_path(other, target, source_file),
        }
    }

    /// The languages whose imports name a package (Java, Kotlin, Go, C#) or a
    /// path (C, C++), and the generic rule for every other.
    fn resolve_by_package_or_path(
        &self,
        language: Option<Language>,
        target: &str,
        source_file: &str,
    ) -> Option<usize> {
        match language {
            Some(Language::Java | Language::Kotlin) => self.resolve_jvm(target),
            Some(Language::Go) => self
                .resolve_go(target, source_file)
                .or_else(|| self.resolve_generic(target)),
            Some(Language::CSharp) => self
                .resolve_generic(target)
                .or_else(|| self.a_package_stand_in(target))
                .or_else(|| self.a_type_of_a_package(target)),
            Some(Language::C | Language::Cpp) => self.resolve_include(target, source_file),
            Some(Language::Php) => self.resolve_php_class(target, source_file),
            Some(Language::External(module)) => {
                self.resolve_external_import(module, target, source_file)
            }
            _ => self.resolve_generic(target),
        }
    }

    /// Registered languages choose between explicit module declarations and
    /// their generic file-name policy. A locally ambiguous declaration is not
    /// eligible for a file-name fallback.
    fn resolve_external_import(
        &self,
        module: ExternalLanguage,
        target: &str,
        source_file: &str,
    ) -> Option<usize> {
        let implementation = module.module();
        if let Some(case) = implementation.declared_module_imports() {
            let key = declared_module_key(module.name(), target, case);
            match self.declared_modules.get(&key).map(Vec::as_slice) {
                Some([file]) => Some(*file),
                Some(_) => None, // local ambiguity is never an external name
                None => self.resolve_declared_explicit_file(
                    target,
                    source_file,
                    Language::External(module),
                ),
            }
        } else if implementation.is_known_external_import(target) {
            None
        } else if implementation.case_insensitive_file_stem_imports() {
            self.resolve_generic_with_policy(target, Some(Language::External(module)))
        } else {
            self.resolve_generic(target)
        }
    }

    /// A declared-module language can also write an explicit file operand.
    /// A path separator or extension is necessary; a bare module stem is
    /// never a filename guess. Reuse the include lookup, but accept only an
    /// exact native path in the same registered language (not a suffix or
    /// unrelated basename). The written path is relative to the source file,
    /// or absolute where the source explicitly used an absolute path.
    fn resolve_declared_explicit_file(
        &self,
        target: &str,
        source_file: &str,
        language: Language,
    ) -> Option<usize> {
        if !target.contains(['/', '\\'])
            && !Path::new(target)
                .extension()
                .is_some_and(|extension| !extension.is_empty())
        {
            return None;
        }
        let written = target.replace('\\', "/");
        let index = self.resolve_include(&written, source_file)?;
        let file = self.file_paths.get(index)?;
        let expected = normalize(&self.native(source_file).parent()?.join(&written));
        (self.file_language.get(file.as_str()) == Some(&language)
            && normalize(&self.native(file)) == expected)
            .then_some(index)
    }

    // ---------- C / C++ ----------

    /// The file an `#include` names, read where the preprocessor reads a
    /// quoted include FIRST: beside the file that includes it.
    ///
    /// `#include "lib.h"` from `src/main.c` is `src/lib.h` when that file is
    /// in the tree, and every compiler agrees. The generic rule read the dot
    /// as a path separator and looked for `lib/h`, so every include of every
    /// C and C++ tree was published `outside`, the tree's own headers
    /// included.
    ///
    /// Nothing else is tried. A header found on an include path (`-I`)
    /// depends on a build this analysis does not read, and a file elsewhere
    /// in the tree with the same name is a coincidence, not evidence — such
    /// an include stays `outside`, as before.
    fn resolve_include(&self, target: &str, source_file: &str) -> Option<usize> {
        let dir = self.native(source_file).parent()?.to_path_buf();
        self.lookup_abs(&normalize(&dir.join(target)))
    }

    // ---------- TypeScript / JavaScript ----------

    /// Resolve a TypeScript / JavaScript specifier: a relative path, a `paths`
    /// alias of the governing config, or a `baseUrl`-relative path.
    fn resolve_ts(&self, target: &str, source_file: &str) -> Option<usize> {
        let src_path = self.native(source_file);
        let src_dir = src_path.parent()?;

        // 1. Relative imports ("./x", "../x") — resolve against source dir.
        if target.starts_with("./") || target.starts_with("../") || target == "." || target == ".."
        {
            let joined = normalize(&src_dir.join(target));
            return self.resolve_ts_fs_candidate(&joined);
        }

        self.resolve_ts_non_relative(target, src_dir)
    }

    /// A non-relative TypeScript specifier: a `paths` alias, `baseUrl`, or the
    /// package naming itself.
    fn resolve_ts_non_relative(&self, target: &str, src_dir: &Path) -> Option<usize> {
        // A NON-RELATIVE specifier. TypeScript resolves these by exactly two
        // static mechanisms — anything else is a node_modules package.
        if let Some(cfg) = self.ts_config_for(src_dir) {
            // 2. `compilerOptions.paths` alias.
            for candidate in cfg.expand_alias(target) {
                if let Some(idx) = self.resolve_ts_fs_candidate(&normalize(&candidate)) {
                    return Some(idx);
                }
            }
            // 3. `compilerOptions.baseUrl` — but ONLY when explicitly set. TS
            // resolves a non-relative specifier against baseUrl only then; the
            // implicit `config_dir` default merely anchors `paths`.
            if cfg.base_url_explicit {
                if let Some(idx) =
                    self.resolve_ts_fs_candidate(&normalize(&cfg.base_url.join(target)))
                {
                    return Some(idx);
                }
            }
        }

        // A PACKAGE NAMING ITSELF. commander.js's examples import `Command`
        // from `'commander'`, the name the tree's own `package.json` gives it,
        // and the checker reads that through the package's `types`.
        if let Some(idx) = self.the_package_itself(src_dir, target) {
            return Some(idx);
        }

        // A root workspace explicitly names its packages and their exports.
        // This is distinct from a coincidence of file basenames in the tree.
        if let Some(idx) = self.resolve_workspace_package(target) {
            return Some(idx);
        }

        // 4. Otherwise it is an EXTERNAL package (`react`, `react/jsx-runtime`,
        // `lodash/fp`, `@scope/pkg/sub`, …), which cannot be resolved
        // statically — muundo does not read node_modules.
        //
        // No suffix-matching fallback here, deliberately. A trailing path
        // segment proves nothing about locality: `react/jsx-runtime` would
        // bind to any unrelated local `jsx-runtime.ts`, and `lodash` to a local
        // `lodash.ts`, fabricating a dependency edge to a file the import never
        // referenced. A missing edge is incomplete; a fabricated one is WRONG,
        // and this graph feeds downstream reachability and impact analysis.
        // Workspace-local non-relative imports are supported through the
        // mechanisms TypeScript itself uses (`paths` / explicit `baseUrl`)
        // above — matching what `tsc` resolves, not a coincidence of basenames.
        None
    }

    /// The package named by a bare import, including a scoped package name.
    fn workspace_package(&self, target: &str) -> Option<(PathBuf, String)> {
        let package = if target.starts_with('@') {
            let mut parts = target.split('/');
            format!("{}/{}", parts.next()?, parts.next()?)
        } else {
            target.split('/').next()?.to_string()
        };
        let subpath = target.strip_prefix(&package)?;
        if !subpath.is_empty() && !subpath.starts_with('/') {
            return None;
        }
        let dirs = self
            .workspace_packages
            .get_or_init(|| self.read_workspace_packages());
        dirs.get(&package)?
            .as_ref()
            .map(|dir| (dir.clone(), subpath.to_string()))
    }

    /// Read only packages covered by the root manifest's `workspaces` globs.
    /// Candidate directories come from analysed files, not from node_modules.
    fn read_workspace_packages(&self) -> HashMap<String, Option<PathBuf>> {
        let mut packages = HashMap::new();
        let root_manifest = self.anchor.join("package.json");
        let ConfigProbe::Found(root_manifest) =
            TsConfig::probe_config(&root_manifest, &self.containment_root, self.ctx)
        else {
            return packages;
        };
        let Some(root) = self.config_json(&root_manifest) else {
            return packages;
        };
        let Some(globs) = Self::workspace_globs(&root) else {
            return packages;
        };
        for dir in self.workspace_directories(&globs) {
            let manifest_path = dir.join("package.json");
            let ConfigProbe::Found(manifest_path) =
                TsConfig::probe_config(&manifest_path, &self.containment_root, self.ctx)
            else {
                continue;
            };
            let Some(manifest) = self.config_json(&manifest_path) else {
                continue;
            };
            let Some(name) = manifest.get("name").and_then(|v| v.as_str()) else {
                continue;
            };
            match packages.entry(name.to_string()) {
                std::collections::hash_map::Entry::Vacant(slot) => {
                    slot.insert(Some(dir));
                }
                std::collections::hash_map::Entry::Occupied(mut slot) => {
                    slot.insert(None);
                }
            }
        }
        packages
    }

    /// Compile the workspace patterns declared by a root package manifest.
    fn workspace_globs(root: &serde_json::Value) -> Option<globset::GlobSet> {
        let workspaces = root.get("workspaces").and_then(|w| {
            w.as_array()
                .or_else(|| w.get("packages").and_then(|p| p.as_array()))
        });
        let workspaces = workspaces?;
        let mut globs = globset::GlobSetBuilder::new();
        for pattern in workspaces.iter().filter_map(|v| v.as_str()) {
            if pattern.starts_with('!')
                || Path::new(pattern).is_absolute()
                || pattern.contains("..")
            {
                continue;
            }
            if let Ok(glob) = globset::GlobBuilder::new(pattern.trim_end_matches('/'))
                .literal_separator(true)
                .build()
            {
                globs.add(glob);
            }
        }
        globs.build().ok()
    }

    /// Locate workspace directories using the analysed file list as the bound.
    fn workspace_directories(&self, globs: &globset::GlobSet) -> HashSet<PathBuf> {
        let mut dirs = HashSet::new();
        for file in self.file_paths {
            let native = self.native(file);
            for dir in native.ancestors().skip(1) {
                let Ok(relative) = dir.strip_prefix(&self.anchor) else {
                    break;
                };
                if relative.as_os_str().is_empty() {
                    break;
                }
                if globs.is_match(relative.to_string_lossy().replace('\\', "/")) {
                    dirs.insert(dir.to_path_buf());
                }
            }
        }
        dirs
    }

    /// Resolve a named workspace package through its own export map.
    fn resolve_workspace_package(&self, target: &str) -> Option<usize> {
        let (dir, subpath) = self.workspace_package(target)?;
        let manifest_path = dir.join("package.json");
        let ConfigProbe::Found(manifest_path) =
            TsConfig::probe_config(&manifest_path, &self.containment_root, self.ctx)
        else {
            return None;
        };
        let manifest = self.config_json(&manifest_path)?;
        let key = if subpath.is_empty() {
            ".".to_string()
        } else {
            format!(".{subpath}")
        };
        let Some(exports) = manifest.get("exports") else {
            return (key == ".").then(|| self.the_package_main(&dir)).flatten();
        };
        let path = Self::workspace_export_path(exports, &key)?;
        let candidate = normalize(&dir.join(path));
        if !candidate.starts_with(&dir) {
            return None;
        }
        self.resolve_ts_fs_candidate(&candidate)
    }

    /// Select a declared package export, including a single captured `*`.
    fn workspace_export_path(exports: &serde_json::Value, key: &str) -> Option<String> {
        let direct = if key == "." {
            exports.get(".").or(Some(exports))
        } else {
            exports.get(key)
        };
        let (export, wildcard) = match direct {
            Some(export) => (export, None),
            None => {
                let (_, export, wildcard) = exports
                    .as_object()?
                    .iter()
                    .filter_map(|(pattern, value)| {
                        let captured = match_alias(pattern, key)?;
                        pattern.contains('*').then_some((pattern, value, captured))
                    })
                    .max_by_key(|(pattern, _, _)| pattern.len())?;
                (export, Some(wildcard))
            }
        };
        let mut value = export;
        for _ in 0..8 {
            if value.is_string() {
                break;
            }
            value = value
                .get("import")
                .or_else(|| value.get("default"))
                .or_else(|| value.get("require"))
                .or_else(|| value.get("types"))?;
        }
        let path = value.as_str()?;
        if !path.starts_with("./") {
            return None;
        }
        let path = match wildcard {
            Some(captured) => path.replace('*', &captured),
            None => path.to_string(),
        };
        Some(path)
    }

    /// The same path with `.<ext>` added, for each extension in turn, until
    /// one names a file this tree holds.
    ///
    /// Adding, not replacing: a module specifier is free to contain a dot.
    /// `import { AppCursor } from "./App.cursor"` reaches `App.cursor.ts`, and
    /// `Path::with_extension` would take `.cursor` for the extension and go
    /// looking for `App.ts` — a real, different file two lines away in
    /// excalidraw, so the wrong answer arrives silently.
    fn resolve_ts_suffixed(&self, abs: &Path, exts: &[&str]) -> Option<usize> {
        for ext in exts {
            let mut candidate = abs.as_os_str().to_os_string();
            candidate.push(".");
            candidate.push(ext);
            if let Some(idx) = self.lookup_abs(Path::new(&candidate)) {
                return Some(idx);
            }
        }
        None
    }

    /// Given an absolute path *without* extension or `index`, try all
    /// TS/JS file extensions and index files.
    fn resolve_ts_fs_candidate(&self, abs: &Path) -> Option<usize> {
        // `ets` last: it is ArkTS, and a HarmonyOS tree imports `./view` from
        // an `.ets` file the same way a web tree imports it from a `.ts` one.
        // Trying it after every web extension keeps a mixed tree resolving the
        // way `tsc` would, and only then falls through to the ArkTS file.
        const EXTS: &[&str] = &["ts", "tsx", "js", "jsx", "mjs", "cjs", "ets"];

        // If abs already ends with extension that matches our set, try direct.
        if let Some(ext) = abs.extension().and_then(|e| e.to_str()) {
            if EXTS.contains(&ext) {
                if let Some(idx) = self.lookup_abs(abs) {
                    return Some(idx);
                }
            }
        }

        // APPEND first. `./App.cursor` names a file called `App.cursor.ts`,
        // and excalidraw holds `App.tsx` in the same folder — which is what
        // the replacing step below reaches if it is asked first.
        if let Some(idx) = self.resolve_ts_suffixed(abs, EXTS) {
            return Some(idx);
        }

        // Then REPLACE, for the ESM spelling: TypeScript asks for `./foo.js`
        // when the file on disk is `foo.ts`.
        for ext in EXTS {
            let candidate = abs.with_extension(ext);
            if let Some(idx) = self.lookup_abs(&candidate) {
                return Some(idx);
            }
        }

        self.the_declaration_file(abs)
            .or_else(|| self.the_directory_module(abs, EXTS))
    }

    /// The declaration file, last: `import * as commander from './index.js'`
    /// beside `index.d.ts` and no `index.js` is the types, which is what the
    /// checker reads.
    fn the_declaration_file(&self, abs: &Path) -> Option<usize> {
        ["d.ts", "d.mts", "d.cts"]
            .iter()
            .find_map(|ext| self.lookup_abs(&abs.with_extension(ext)))
    }

    /// A directory: its `index.{ts,tsx,js,…}`, else its package's `main`.
    fn the_directory_module(&self, abs: &Path, exts: &[&str]) -> Option<usize> {
        exts.iter()
            .find_map(|ext| self.lookup_abs(&abs.join(format!("index.{}", ext))))
            .or_else(|| self.the_package_main(abs))
    }

    /// `'commander'` imported inside the package named `commander`: the file
    /// its nearest `package.json` declares for types, else its `main`; and
    /// `'commander/lib/x'` a file under it. Searched upward, inside the
    /// analysed tree only.
    fn the_package_itself(&self, from: &Path, target: &str) -> Option<usize> {
        let mut dir = Some(from);
        while let Some(at) = dir {
            if !at.starts_with(&self.containment_root) {
                return None;
            }
            let candidate = at.join("package.json");
            if let ConfigProbe::Found(canon) =
                TsConfig::probe_config(&candidate, &self.containment_root, self.ctx)
            {
                let manifest = self.config_json(&canon)?;
                let name = manifest.get("name")?.as_str()?;
                if target == name {
                    return self.the_types_the_package_declares(at, &manifest);
                }
                let rest = target.strip_prefix(name)?.strip_prefix('/')?;
                return self.resolve_ts_fs_candidate(&normalize(&at.join(rest)));
            }
            dir = at.parent();
        }
        None
    }

    /// The declaration file a package names for its types — `exports["."]
    /// .types`, `types`, `typings` — else its `main`.
    fn the_types_the_package_declares(
        &self,
        dir: &Path,
        manifest: &serde_json::Value,
    ) -> Option<usize> {
        let dot = manifest.get("exports").and_then(|e| e.get(".").or(Some(e)));
        let named = dot
            .and_then(|d| d.get("types"))
            .and_then(|t| t.as_str())
            .or_else(|| manifest.get("types").and_then(|t| t.as_str()))
            .or_else(|| manifest.get("typings").and_then(|t| t.as_str()));
        match named {
            Some(named) => self.lookup_abs(&normalize(&dir.join(named.trim_start_matches("./")))),
            None => self.the_package_main(dir),
        }
    }

    /// A directory that is a package: the file its `package.json` names.
    ///
    /// `require('../..')` in koa's tests reaches the package root, which holds
    /// no `index.js`: `"main": "lib/application.js"` is what Node loads, and
    /// every `new Koa()` of the suite was a call to nothing. `main` first, then
    /// the `require` (or plain) target `exports` gives `"."`. The file is read
    /// as a configuration: bounded, and recorded among the report's inputs, so
    /// changing it invalidates a verification.
    fn the_package_main(&self, dir: &Path) -> Option<usize> {
        let candidate = dir.join("package.json");
        let ConfigProbe::Found(canon) =
            TsConfig::probe_config(&candidate, &self.containment_root, self.ctx)
        else {
            return None;
        };
        let manifest = self.config_json(&canon)?;
        let dot = manifest.get("exports").and_then(|e| e.get(".").or(Some(e)));
        let named = manifest
            .get("main")
            .and_then(|m| m.as_str())
            .or_else(|| {
                dot.and_then(|d| d.get("require").or(d.get("default")))
                    .and_then(|t| t.as_str())
            })
            .or_else(|| dot.and_then(|d| d.as_str()))?;
        let target = dir.join(named.trim_start_matches("./"));
        self.lookup_abs(&target)
            .or_else(|| self.resolve_ts_suffixed(&target, &["js", "cjs", "mjs", "ts"]))
            .or_else(|| {
                ["index.js", "index.ts"]
                    .iter()
                    .find_map(|index| self.lookup_abs(&target.join(index)))
            })
    }

    /// Nearest contained tsconfig for `src_dir`, memoized PER DIRECTORY. Expressed
    /// as memoized recursion up the tree (bounded by the containment root), so
    /// many sibling/nested source dirs sharing an ancestor config resolve it once.
    fn ts_config_for(&self, src_dir: &Path) -> Option<Arc<TsConfig>> {
        let config = self.ts_config_unnoted(src_dir);
        crate::reads::asked(
            || crate::reads::Question::of_path(crate::reads::Question::TsConfig, src_dir),
            || crate::reads::digest_of_debug(&config),
        );
        config
    }

    /// [`Self::ts_config_for`], without noting the lookup.
    fn ts_config_unnoted(&self, src_dir: &Path) -> Option<Arc<TsConfig>> {
        let key = src_dir.to_path_buf();
        if let Some(v) = self.ctx.nearest_config.borrow().get(&key) {
            return v.clone();
        }
        let result = self.nearest_config_for(src_dir);
        self.ctx
            .nearest_config
            .borrow_mut()
            .insert(key, result.clone());
        result
    }

    /// Uncached body of [`ts_config_for`]: a contained config directly in `dir`,
    /// else the parent's nearest — never crossing the containment root.
    fn nearest_config_for(&self, dir: &Path) -> Option<Arc<TsConfig>> {
        // The chain THIS directory examined, in order. It is the other half of
        // the evidence: the config that was read says what the aliases meant,
        // and this says why that one was the nearest. Without it, dropping a
        // `tsconfig.json` into a source directory re-points every alias under
        // it and a verification of the old report still passes, because
        // everything the report listed is untouched.
        let mut examined: Vec<PathBuf> = Vec::new();
        for name in ["tsconfig.json", "jsconfig.json"] {
            let candidate = dir.join(name);
            match TsConfig::probe_config(&candidate, &self.containment_root, self.ctx) {
                ConfigProbe::Found(canon) => {
                    // Entry point: the full extends budget is available here.
                    if let Some(cfg) = self.load_config(&canon, MAX_EXTENDS_DEPTH) {
                        self.ctx.record_selection(
                            dir,
                            Selection {
                                candidates: examined,
                                selected: Some(canon),
                            },
                        );
                        return Some(cfg);
                    }
                    // It parsed as nothing usable. `load_config` has already
                    // said so; it is not an absence, and the walk goes on.
                }
                // NOT THERE. The one outcome that becomes evidence.
                ConfigProbe::Absent => examined.push(candidate),
                // An entry IS there and this analysis could not use it. Saying
                // nothing would leave a report that looks like it examined an
                // empty place; saying "absent" would be false. It is a
                // degradation, so it is reported as one and the report stops
                // calling itself complete.
                ConfigProbe::Outside => self.ctx.note_config_failure(
                    &candidate,
                    "resolves outside the containment boundary, so it was not used — the \
                     nearest configuration for this directory may not be the one recorded"
                        .to_string(),
                ),
                ConfigProbe::Unusable(cause) => self.ctx.note_config_failure(
                    &candidate,
                    format!(
                        "could not be resolved ({cause}), so it was not used — the nearest \
                         configuration for this directory may not be the one recorded"
                    ),
                ),
            }
        }
        // Stop before leaving the containment root — a parent-of-root config must
        // not be reached even for a metadata probe.
        let parent = dir
            .parent()
            .filter(|p| crate::verify_path::is_beneath(&self.containment_root, p));
        match parent {
            Some(parent) => {
                let found = self.ts_config_for(parent);
                // The parent's chain continues this one: a directory's decision
                // is everything examined from itself upwards.
                let inherited = self.ctx.selection_for(parent).unwrap_or_default();
                examined.extend(inherited.candidates);
                self.ctx.record_selection(
                    dir,
                    Selection {
                        candidates: examined,
                        selected: inherited.selected,
                    },
                );
                found
            }
            None => {
                // The walk stopped at the containment boundary: nothing governs
                // this directory, as far as this analysis was allowed to look.
                self.ctx.record_selection(
                    dir,
                    Selection {
                        candidates: examined,
                        selected: None,
                    },
                );
                None
            }
        }
    }

    /// The `go.mod` governing a directory: the nearest one above it, never
    /// crossing the containment root. Memoized per directory.
    fn go_module_for(&self, dir: &Path) -> Option<Arc<GoModule>> {
        let module = self.go_module_unnoted(dir);
        crate::reads::asked(
            || crate::reads::Question::of_path(crate::reads::Question::GoModule, dir),
            || crate::reads::digest_of_debug(&module),
        );
        module
    }

    /// [`Self::go_module_for`], without noting the lookup.
    fn go_module_unnoted(&self, dir: &Path) -> Option<Arc<GoModule>> {
        if let Some(found) = self.ctx.go_modules.borrow().get(dir) {
            return found.clone();
        }
        let found = self.nearest_go_module(dir);
        self.ctx
            .go_modules
            .borrow_mut()
            .insert(dir.to_path_buf(), found.clone());
        found
    }

    /// Uncached body of [`Self::go_module_for`], recording the walk as the
    /// TypeScript one is recorded: the places examined and found empty, and
    /// the file that decided.
    fn nearest_go_module(&self, dir: &Path) -> Option<Arc<GoModule>> {
        let candidate = dir.join("go.mod");
        let mut examined: Vec<PathBuf> = Vec::new();
        match TsConfig::probe_config(&candidate, &self.containment_root, self.ctx) {
            ConfigProbe::Found(canon) => {
                if let Some(module) = self.load_go_mod(&canon) {
                    self.ctx.record_module_selection(
                        dir,
                        Selection {
                            candidates: examined,
                            selected: Some(canon),
                        },
                    );
                    return Some(module);
                }
            }
            ConfigProbe::Absent => examined.push(candidate),
            ConfigProbe::Outside => self.ctx.note_config_failure(
                &candidate,
                "resolves outside the containment boundary, so it was not used — the \
                 module this directory belongs to may not be the one recorded"
                    .to_string(),
            ),
            ConfigProbe::Unusable(cause) => self.ctx.note_config_failure(
                &candidate,
                format!(
                    "could not be resolved ({cause}), so it was not used — the module this \
                     directory belongs to may not be the one recorded"
                ),
            ),
        }
        let parent = dir
            .parent()
            .filter(|p| crate::verify_path::is_beneath(&self.containment_root, p));
        let (found, inherited) = match parent {
            Some(parent) => (
                self.go_module_for(parent),
                self.ctx.module_selection_for(parent).unwrap_or_default(),
            ),
            None => (None, Selection::default()),
        };
        examined.extend(inherited.candidates);
        self.ctx.record_module_selection(
            dir,
            Selection {
                candidates: examined,
                selected: inherited.selected,
            },
        );
        found
    }

    /// Read a `go.mod` under the same guard and budget as any configuration,
    /// and keep its module path. One that names no module decided nothing,
    /// and is reported as a failure.
    fn load_go_mod(&self, path: &Path) -> Option<Arc<GoModule>> {
        let raw = self.read_config_bounded(path)?;
        let Some(module) = module_directive(&raw.text) else {
            self.ctx
                .note_config_failure(path, "names no module".to_string());
            return None;
        };
        raw.reservation.commit();
        self.ctx.note_config_input(path, &raw.text);
        Some(Arc::new(GoModule {
            path: module,
            dir: path.parent()?.to_path_buf(),
        }))
    }

    /// Make sure a `go.mod` decision is on record for the directory holding
    /// `source_file`, as [`Self::ensure_selection`] does for a `tsconfig.json`.
    pub fn ensure_module_selection(&self, source_file: &str) {
        if let Some(dir) = self.native(source_file).parent() {
            let _ = self.go_module_for(dir);
        }
    }

    /// `example.com/depot/service/store` from a file under the module
    /// `example.com/depot`: the first Go file, in path order, of the
    /// directory `service/store` of that module — the package's stand-in.
    /// Nothing for a path outside the module.
    fn resolve_go(&self, target: &str, source_file: &str) -> Option<usize> {
        let dir = self.go_package_dir(target, source_file)?;
        self.go_files_in(&dir).into_iter().next()
    }

    /// The directory an import path names inside the module governing
    /// `source_file`, when it names one.
    fn go_package_dir(&self, target: &str, source_file: &str) -> Option<PathBuf> {
        let module = self.go_module_for(self.native(source_file).parent()?)?;
        let rest = match target.strip_prefix(module.path.as_str())? {
            "" => "",
            rest => rest.strip_prefix('/')?,
        };
        Some(normalize(&module.dir.join(rest)))
    }

    /// The digest of the file list as the disk resolves it: each file's
    /// canonical path, which a symbolic link changes without changing the
    /// list.
    pub(crate) fn files_digest(&self) -> u64 {
        crate::reads::digest_of(self.indexes.canonical.as_slice())
    }

    /// The tables this resolver notes the lookups of; see [`crate::reads`].
    pub(crate) fn tables(&self) -> [&dyn crate::reads::Table; 4] {
        [
            &self.file_source,
            &self.packages,
            &self.top_level,
            &self.declared_modules,
        ]
    }

    /// What `question` answers now, as [`crate::reads`] digests it; `None`
    /// for a question this resolver is not the one to answer.
    pub(crate) fn answer(&self, question: &crate::reads::Question) -> Option<u64> {
        use crate::reads::{digest_of, digest_of_debug, Question};
        Some(match question {
            Question::PythonRoots(dir) => {
                digest_of(self.python_roots_unnoted(Path::new(dir)).as_slice())
            }
            Question::CrateRoot(file) => digest_of(&self.rust_crate_root_unnoted(file)),
            Question::CrateNamed(asked) => {
                let (file, name) = asked.split_once('\t')?;
                digest_of(&self.rust_crate_named_unnoted(name, file))
            }
            Question::TsConfig(dir) => digest_of_debug(&self.ts_config_unnoted(Path::new(dir))),
            Question::GoModule(dir) => digest_of_debug(&self.go_module_unnoted(Path::new(dir))),
            Question::Composer(dir) => digest_of_debug(&self.composer_unnoted(Path::new(dir))),
            Question::Reaches(..) => return None,
        })
    }

    /// The Go files of the package `file_paths[idx]` belongs to.
    pub fn go_package_of(&self, idx: usize) -> Vec<usize> {
        match self.native(&self.file_paths[idx]).parent() {
            Some(dir) => self.go_files_in(dir),
            None => Vec::new(),
        }
    }

    /// The Go files of one package directory, tests left out, in path order.
    pub fn go_files_in(&self, dir: &Path) -> Vec<usize> {
        let packages = self.go_packages.get_or_init(|| {
            let mut by_dir: HashMap<PathBuf, Vec<usize>> = HashMap::new();
            for (i, path) in self.file_paths.iter().enumerate() {
                if !path.ends_with(".go") || path.ends_with("_test.go") {
                    continue;
                }
                if let Some(parent) = self.native(path).parent() {
                    by_dir.entry(normalize(parent)).or_default().push(i);
                }
            }
            for files in by_dir.values_mut() {
                files.sort_by(|a, b| self.file_paths[*a].cmp(&self.file_paths[*b]));
            }
            by_dir
        });
        packages.get(&normalize(dir)).cloned().unwrap_or_default()
    }

    /// Make sure a decision is on record for the directory holding
    /// `source_file`, whether or not any import in it needed one.
    ///
    /// A report has to be checkable without trusting the list it carries: a
    /// verifier derives WHICH directories must have a decision from the source
    /// files the report says it read, and refuses one that is missing. That
    /// only works if the engine records one for every such directory —
    /// including the file with no imports at all, which never asked.
    pub fn ensure_selection(&self, source_file: &str) {
        if let Some(dir) = self.native(source_file).parent() {
            let _ = self.ts_config_for(dir);
        }
    }

    /// Bounded read + JSON5 parse of a config, cached by canonical path.
    /// Depth-INDEPENDENT: every depth variant of a shared config reuses this one
    /// read, so the cumulative config-byte budget is charged exactly once per
    /// file no matter how many chains reach it.
    fn config_json(&self, path: &Path) -> Option<Arc<serde_json::Value>> {
        if let Some(v) = self.ctx.parsed_json.borrow().get(path) {
            return v.clone();
        }
        let parsed = match self.read_config_bounded(path) {
            None => None,
            // json5 0.4 (pest-based) recurses per nesting level with no depth
            // limit, so a config of `[[[[…]]]]` overflows the stack and aborts
            // the process before the byte cap ever matters. A `tsconfig.json`
            // is the most innocuous-looking file in a JS/TS repo. Refuse an
            // over-nested one as malformed — a note, not a crash — before json5
            // sees it. See `super::MAX_NESTING_DEPTH`.
            Some(raw) if json_nesting_depth(&raw.text) > super::MAX_NESTING_DEPTH => {
                self.ctx.note_config_failure(
                    path,
                    format!(
                        "JSON nesting deeper than the {} limit",
                        super::MAX_NESTING_DEPTH
                    ),
                );
                None
            }
            Some(raw) => match json5::from_str::<serde_json::Value>(&raw.text) {
                Ok(v) => {
                    // RETAINED, so now it counts. `commit` promotes the claim
                    // from in-flight to charged for the rest of the analysis,
                    // which is exactly as long as `parsed_json` holds it.
                    raw.reservation.commit();
                    // And it is an INPUT to the analysis, so the report says
                    // which bytes it was. Recorded HERE, where a config becomes
                    // a value used for resolution, and nowhere else: a file
                    // that was opened and refused, or opened and unparseable,
                    // decided nothing and is reported as a failure instead.
                    self.ctx.note_config_input(path, &raw.text);
                    Some(Arc::new(v))
                }
                Err(e) => {
                    // Discarded. The reservation drops with `raw` and every
                    // byte goes back — a config that never became a config
                    // must not hold budget the next one needs.
                    self.ctx
                        .note_config_failure(path, format!("malformed JSON5: {e}"));
                    None
                }
            },
        };
        self.ctx
            .parsed_json
            .borrow_mut()
            .insert(path.to_path_buf(), parsed.clone());
        parsed
    }

    /// Resolve a CANONICAL config path to its MERGED config (own settings plus
    /// the `extends` chain), following at most `remaining` further `extends`
    /// hops.
    ///
    /// The merged value is cached by `(path, remaining)` — NOT by path alone —
    /// because truncating the chain at the depth cap changes the result. With a
    /// path-only key, whichever consumer resolved a shared config FIRST decided
    /// what every later consumer saw: reached as a nearest config it carries its
    /// full ancestry, reached as a deep ancestor it is truncated, and the cache
    /// froze whichever happened first. That made both the resulting `paths`
    /// aliases and the partial-analysis notes depend on resolution ORDER.
    ///
    /// Cycle detection uses the separate `resolving` STACK rather than a `None`
    /// placeholder in a parse cache, so breaking a circular `extends` can never
    /// be mistaken for "this config is unusable" — and, because the stack is
    /// ordered, the cycle is REPORTED (naming its participants) instead of being
    /// silently broken behind an apparently complete report.
    fn load_config(&self, canonical: &Path, remaining: u32) -> Option<Arc<TsConfig>> {
        let key = (canonical.to_path_buf(), remaining);
        if let Some(v) = self.ctx.merged_config.borrow().get(&key) {
            return v.clone();
        }
        // Re-entrant resolve of a path already on the stack = circular `extends`.
        // Breaking it is correct, but doing so SILENTLY produced a report that
        // looked complete while the whole inheritance chain had been dropped.
        {
            let stack = self.ctx.resolving.borrow();
            if let Some(at) = stack.iter().position(|p| p == canonical) {
                // The participants, in cycle order. ROTATED to start at the
                // lexicographically smallest one so the same cycle yields the
                // same note whichever consumer entered it first — the note text
                // is the dedup key, and an entry-point-dependent text would make
                // `partial_analysis` depend on resolution order again.
                let mut members: Vec<String> = stack[at..]
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect();
                drop(stack);
                if let Some(start) = members
                    .iter()
                    .enumerate()
                    .min_by(|(_, a), (_, b)| a.cmp(b))
                    .map(|(i, _)| i)
                {
                    members.rotate_left(start);
                }
                let mut cycle = members.clone();
                // Close the loop so the note reads `a -> b -> a`.
                if let Some(first) = members.first() {
                    cycle.push(first.clone());
                }
                // Report against the rotated FIRST member, not `canonical`:
                // the dedup key is `(path, reason)`, so keying it on the entry
                // point would file the same cycle once per consumer.
                let anchor = members
                    .first()
                    .map(PathBuf::from)
                    .unwrap_or_else(|| canonical.to_path_buf());
                self.ctx.note_config_failure(
                    &anchor,
                    format!(
                        "circular `extends` detected; the inheritance chain was not applied: {}",
                        cycle.join(" -> "),
                    ),
                );
                return None;
            }
        }
        self.ctx
            .resolving
            .borrow_mut()
            .push(canonical.to_path_buf());
        let cfg = self.parse_config(canonical, remaining).map(Arc::new);
        self.ctx.resolving.borrow_mut().pop();
        self.ctx.merged_config.borrow_mut().insert(key, cfg.clone());
        cfg
    }

    /// Merge a config with its `extends` chain, following at most `remaining`
    /// further hops. The read + JSON parse comes from the depth-independent
    /// [`config_json`](Self::config_json) cache; only the MERGE is depth-aware.
    fn parse_config(&self, path: &Path, remaining: u32) -> Option<TsConfig> {
        let value = self.config_json(path)?;
        let config_dir = path.parent()?.to_path_buf();

        // Resolve the `extends` parent first (bounded chain; each hop is
        // canonicalized + containment-checked + cached by canonical path).
        // Classification is platform-aware (drive / UNC / backslash recognized
        // cross-platform). A PATH-like parent that cannot be applied — because
        // the chain is too deep, it escapes the root, it is missing, or it is a
        // foreign-platform absolute path — is recorded as a partial-analysis
        // note instead of being silently dropped. Bare package specifiers stay
        // deliberately out of scope with no note (see FUTURE_OPTIMIZATIONS.md).
        let parent: Option<Arc<TsConfig>> = match value.get("extends").and_then(|v| v.as_str()) {
            None => None,
            // CLASSIFY FIRST, then decide — and always record the loss. Ordering
            // the depth check ahead of classification meant a PACKAGE parent
            // reached exactly at the limit fell into the depth arm, which
            // deliberately skips packages, and was dropped in total silence: the
            // report looked complete while the whole chain had been abandoned.
            Some(ext) if remaining == 0 => {
                self.note_extends_at_depth_limit(path, ext);
                None
            }
            Some(ext) => self.load_extends_parent(path, &config_dir, ext, remaining),
        };

        Some(TsConfig::from_value(&value, config_dir, parent.as_deref()))
    }

    /// Record why an `extends` parent reached at the depth limit was not
    /// applied: a package is out of scope, a path is past the limit.
    fn note_extends_at_depth_limit(&self, path: &Path, ext: &str) {
        let reason = match classify_extends(ext) {
            ExtendsKind::BarePackage => format!(
                "`extends` target \"{ext}\" is a package specifier; node_modules \
                 resolution is out of scope, so the inherited settings were not applied"
            ),
            ExtendsKind::Relative | ExtendsKind::Absolute => format!(
                "`extends` chain exceeds the depth limit of {MAX_EXTENDS_DEPTH}; \
                 parent \"{ext}\" and its ancestors were not applied"
            ),
        };
        self.ctx.note_config_failure(path, reason);
    }

    /// The `extends` parent of a config still inside the depth limit, or
    /// `None` with a note saying why it was not applied.
    fn load_extends_parent(
        &self,
        path: &Path,
        config_dir: &Path,
        ext: &str,
        remaining: u32,
    ) -> Option<Arc<TsConfig>> {
        match classify_extends(ext) {
            // A package-based `extends` (`@tsconfig/node18/tsconfig.json`,
            // `some-pkg/base.json`) is out of scope: resolving it means
            // walking `node_modules`, which this resolver deliberately does
            // not do. But SKIPPING it silently is a degradation the report
            // never showed — the child config was merged without its
            // parent's `paths`/`baseUrl`, so aliases simply did not resolve
            // and nothing said why. Record it, deduplicated, so it surfaces
            // in `partial_analysis`.
            ExtendsKind::BarePackage => {
                self.ctx.note_config_failure(
                    path,
                    format!(
                        "`extends` target \"{ext}\" is a package specifier; \
                         node_modules resolution is out of scope, so the inherited \
                         settings were not applied"
                    ),
                );
                None
            }
            ExtendsKind::Relative | ExtendsKind::Absolute => {
                self.load_path_extends(path, config_dir, ext, remaining)
            }
        }
    }

    /// A PATH-like `extends` parent, refused BEFORE it is opened when it does
    /// not resolve to a file inside the containment root.
    fn load_path_extends(
        &self,
        path: &Path,
        config_dir: &Path,
        ext: &str,
        remaining: u32,
    ) -> Option<Arc<TsConfig>> {
        let mut target = config_dir.join(ext);
        if target.extension().is_none() {
            target.set_extension("json");
        }
        // Reject out-of-root / unresolvable BEFORE opening.
        match TsConfig::contained_config(&target, &self.containment_root, self.ctx) {
            Some(canon) => self.load_config(&canon, remaining - 1),
            None => {
                self.ctx.note_config_failure(
                    path,
                    format!(
                        "`extends` target \"{ext}\" was not applied: it does not resolve \
                         to a file within the project root (out-of-root escape, missing \
                         file, or a foreign-platform absolute path)"
                    ),
                );
                None
            }
        }
    }

    // ---------- Python ----------

    /// Resolve a Python import: relative to the source's package when it starts
    /// with dots, against the project's package roots otherwise.
    fn resolve_python(&self, target: &str, source_file: &str) -> Option<usize> {
        // Leading dots encode the relative-import LEVEL: `from . import x` /
        // `from .mod import x` (level 1, current package), `from ..pkg import x`
        // (level 2, parent package), etc. They MUST anchor resolution at the
        // source file's package (walked up `level - 1` parents), NOT at a
        // project root — dropping them (the old `filter(!is_empty)`) resolved
        // `.foo` and `..foo` to the same wrong module.
        let level = target.chars().take_while(|&c| c == '.').count();
        let segs: Vec<&str> = target.split('.').filter(|s| !s.is_empty()).collect();

        if level > 0 {
            return self.resolve_python_relative(level, &segs, source_file);
        }

        if segs.is_empty() {
            return None;
        }

        // Absolute import. Walk project roots: directories above source_file up
        // to any that contain a pyproject.toml / setup.py (project root). Try
        // both __init__.py package resolution and namespace (PEP 420) resolution.
        let src_path = self.native(source_file);
        let src_dir = src_path.parent()?;

        // Candidate roots: every ancestor of source_file up to (and
        // including) the dir containing pyproject.toml or setup.py. Fall
        // back to all ancestors if neither is found.
        let roots = self.python_roots_cached(src_dir);
        self.resolve_python_in_roots(&segs, &roots)
    }

    /// Resolve a relative import against the source file's package directory.
    /// `level` = number of leading dots: level 1 anchors at the current package
    /// (the source file's directory), each extra dot walks one parent package
    /// up. `segs` are the module segments after the dots (empty for
    /// `from . import x`, where the edge target is the package itself).
    fn resolve_python_relative(
        &self,
        level: usize,
        segs: &[&str],
        source_file: &str,
    ) -> Option<usize> {
        let mut anchor = self.native(source_file).parent()?.to_path_buf();
        // level 1 = current package (no walk); each extra dot = one parent up.
        for _ in 1..level {
            anchor = anchor.parent()?.to_path_buf();
        }
        // A relative level deep enough to climb OUT of the containment root
        // cannot name an analyzed module — refuse instead of anchoring outside
        // the sandbox (same boundary `python_roots` enforces for absolute
        // imports).
        if !crate::verify_path::is_beneath(&self.containment_root, &anchor) {
            return None;
        }
        let roots = [anchor];
        self.resolve_python_in_roots(segs, &roots)
    }

    /// Project-root discovery for `src_dir`, cached in the shared context —
    /// the uncached walk stats `pyproject.toml`/`setup.py` in every ancestor,
    /// and used to run once per RESOLVE CALL (i.e. per call edge).
    fn python_roots_cached(&self, src_dir: &Path) -> Arc<Vec<PathBuf>> {
        let roots = self.python_roots_unnoted(src_dir);
        crate::reads::asked(
            || crate::reads::Question::of_path(crate::reads::Question::PythonRoots, src_dir),
            || crate::reads::digest_of(roots.as_slice()),
        );
        roots
    }

    /// [`Self::python_roots_cached`], without noting the lookup.
    fn python_roots_unnoted(&self, src_dir: &Path) -> Arc<Vec<PathBuf>> {
        let key = src_dir.to_path_buf();
        if let Some(hit) = self.ctx.python_roots.borrow().get(&key) {
            return hit.clone();
        }
        let roots = Arc::new(python_roots(src_dir, &self.containment_root, self.ctx));
        self.ctx
            .python_roots
            .borrow_mut()
            .insert(key, roots.clone());
        roots
    }

    /// ONE candidate traversal per root: the direct `<segs>.py` module, then
    /// the package `<segs>/__init__.py`. The former `prefer_init` parameter
    /// drove TWO identical passes — its `!prefer_init` branch was an empty
    /// no-op comment (PEP 420 namespace packages cannot resolve to a single
    /// file, so there was nothing distinct to do), doubling the filesystem
    /// probes of every UNRESOLVED import for no effect. Collapsed to one pass;
    /// genuine namespace-package support, if ever added, needs a distinct
    /// lookup, not a repeated one.
    fn resolve_python_in_roots(&self, segs: &[&str], roots: &[PathBuf]) -> Option<usize> {
        for root in roots {
            self.ctx
                .python_root_traversals
                .set(self.ctx.python_root_traversals.get() + 1);
            let mut candidate = root.clone();
            for s in segs {
                candidate.push(s);
            }
            let py_file = candidate.with_extension("py");
            if let Some(idx) = self.lookup_abs(&py_file) {
                return Some(idx);
            }
            let init_file = candidate.join("__init__.py");
            if let Some(idx) = self.lookup_abs(&init_file) {
                return Some(idx);
            }
        }
        None
    }

    // ---------- Rust ----------

    /// Resolve `segs` as a module path under `dir`, trying the LONGEST prefix
    /// first: `use super::util::helper` names the ITEM `helper` in the module
    /// `util`, so `util/helper.rs` is tried, then `util.rs` / `util/mod.rs`.
    /// Returns the file backing the deepest module that actually exists.
    fn resolve_rust_under(&self, dir: &Path, segs: &[&str]) -> Option<usize> {
        for take in (1..=segs.len()).rev() {
            let mut candidate = dir.to_path_buf();
            for s in &segs[..take] {
                candidate.push(s);
            }
            if let Some(idx) = self.lookup_abs(&candidate.with_extension("rs")) {
                return Some(idx);
            }
            if let Some(idx) = self.lookup_abs(&candidate.join("mod.rs")) {
                return Some(idx);
            }
        }
        // `use super::Item` — the item lives in the module's OWN backing file,
        // not in a child module. Tried AFTER the child candidates above so a
        // real submodule always wins.
        for candidate in rust_module_backing_files(dir) {
            if let Some(idx) = self.lookup_abs(&candidate) {
                return Some(idx);
            }
        }
        None
    }

    /// Crate-root discovery for the caller's directory, cached in the shared
    /// context (the walk stats `lib.rs`/`main.rs` in every ancestor).
    fn rust_crate_root_cached(&self, source_file: &str) -> Option<PathBuf> {
        let root = self.rust_crate_root_unnoted(source_file);
        crate::reads::asked(
            || Some(crate::reads::Question::CrateRoot(source_file.to_string())),
            || crate::reads::digest_of(&root),
        );
        root
    }

    /// [`Self::rust_crate_root_cached`], without noting the lookup.
    fn rust_crate_root_unnoted(&self, source_file: &str) -> Option<PathBuf> {
        let dir = self.native(source_file).parent()?.to_path_buf();
        if let Some(hit) = self.ctx.crate_roots.borrow().get(&dir) {
            return hit.clone();
        }
        let root = rust_crate_root(&self.native(source_file), &self.containment_root, self.ctx);
        self.ctx.crate_roots.borrow_mut().insert(dir, root.clone());
        root
    }

    /// Resolve a Rust `use` path: anchored at the caller's module when it
    /// starts with `self`, `super` or `crate`, by segment suffix otherwise.
    fn resolve_rust(&self, target: &str, source_file: &str) -> Option<usize> {
        // `self` / `super` / `crate` are relative to the CALLER's module, so
        // they must be anchored on `source_file`. Stripping them (the old
        // behaviour) made `super::util`, `self::util` and `crate::a::util` all
        // normalize to `util` — ambiguous the moment two branches of the tree
        // define a module of the same name, which is exactly when the prefix
        // was carrying the information.
        let segs: Vec<&str> = target
            .split("::")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        if let Some(first) = segs.first() {
            if let Some((anchor, skip)) = self.rust_anchor(first, &segs, source_file) {
                return self.resolve_rust_anchored(&anchor, &segs, skip);
            }
            // `use inner::Inner;` where the file itself writes `mod inner {
            // … }`: the module is the file's own, whatever else is called
            // `inner` — clap's `builder/str.rs` declares two, one per feature.
            if self.declares_inline_module(source_file, first) {
                return self.file_paths.iter().position(|p| p == source_file);
            }
            // `pub use command::Command;` in `builder/mod.rs`, which declares
            // `mod command;`: the path starts at the caller's own module,
            // whatever else in the tree is called `command.rs`.
            if let Some(own) = self.a_child_module_dir(first, source_file) {
                return self.resolve_rust_anchored(&own, &segs, 0);
            }
            // `use clap::Command;` in clap's own tests, or in a crate of the
            // workspace that depends on clap: the path starts at that crate's
            // root.
            if let Some(root) = self.rust_crate_named_cached(first, source_file) {
                return self.resolve_rust_anchored(&root, &segs, 1);
            }
        }
        self.resolve_rust_unanchored(&segs)
    }

    /// The caller's own module directory, when it holds a child module
    /// `name` among the analysed files.
    fn a_child_module_dir(&self, name: &str, source_file: &str) -> Option<PathBuf> {
        let (own, _) = rust_module_dirs(&self.native(source_file))?;
        self.lookup_module_file(&own, name)?;
        Some(own)
    }

    /// The root directory of the tree's crate that `source_file` names
    /// `name`: the crate's own tests, examples and benches name it, and so
    /// does a package whose manifest depends on it.
    fn rust_crate_named_cached(&self, name: &str, source_file: &str) -> Option<PathBuf> {
        let root = self.rust_crate_named_unnoted(name, source_file);
        crate::reads::asked(
            || {
                Some(crate::reads::Question::CrateNamed(format!(
                    "{source_file}\t{name}"
                )))
            },
            || crate::reads::digest_of(&root),
        );
        root
    }

    /// [`Self::rust_crate_named_cached`], without noting the lookup.
    fn rust_crate_named_unnoted(&self, name: &str, source_file: &str) -> Option<PathBuf> {
        let crates = self.tree_crates();
        let named = crates.get(name)?.as_ref()?;
        let (mine, text) = self.manifest_of(&self.native(source_file))?;
        let reachable =
            mine == named.manifest || crate::cargo_features::depends_on(&text, &named.package);
        reachable.then(|| named.root.clone())
    }

    /// The tree's library crates, read from the manifest above each `lib.rs`
    /// once per analysis.
    fn tree_crates(&self) -> Arc<HashMap<String, Option<TreeCrate>>> {
        if let Some(found) = self.ctx.tree_crates.borrow().as_ref() {
            return Arc::clone(found);
        }
        let mut found: HashMap<String, Option<TreeCrate>> = HashMap::new();
        for file in self
            .file_paths
            .iter()
            .filter(|p| path_basename(p) == "lib.rs")
        {
            let native = self.native(file);
            let Some((manifest, text)) = self.manifest_of(&native) else {
                continue;
            };
            let library = manifest
                .parent()
                .map(|dir| dir.join(crate::cargo_features::library_root(&text)));
            let package = crate::cargo_features::package_name(&text);
            let name = crate::cargo_features::crate_name(&text);
            let (Some(package), Some(name), Some(root)) = (package, name, native.parent()) else {
                continue;
            };
            if library.as_deref() != Some(native.as_path()) {
                continue;
            }
            let this = TreeCrate {
                package,
                manifest,
                root: root.to_path_buf(),
            };
            found
                .entry(name)
                .and_modify(|seen| *seen = None)
                .or_insert(Some(this));
        }
        let found = Arc::new(found);
        *self.ctx.tree_crates.borrow_mut() = Some(Arc::clone(&found));
        found
    }

    /// The manifest of the package `native` belongs to, with its text.
    fn manifest_of(&self, native: &Path) -> Option<(PathBuf, Arc<str>)> {
        let dir = native.parent()?.to_path_buf();
        if let Some(hit) = self.ctx.manifests.borrow().get(&dir) {
            return hit.clone();
        }
        self.ctx.count_probe();
        let found =
            crate::cargo_features::the_manifest_above(&self.anchor, native).and_then(|manifest| {
                let text = crate::witness::read_to_string(&manifest).ok()?;
                Some((manifest, Arc::from(text)))
            });
        self.ctx.manifests.borrow_mut().insert(dir, found.clone());
        found
    }

    /// Whether a Rust file writes `mod <name> { … }` itself.
    fn declares_inline_module(&self, source_file: &str, name: &str) -> bool {
        let Some(source) = self.file_source.get(source_file) else {
            return false;
        };
        source.lines().any(|line| {
            let mut rest = line.trim_start();
            if let Some(after) = rest.strip_prefix("pub") {
                rest = match after.trim_start().strip_prefix('(') {
                    Some(inside) => inside.split_once(')').map_or("", |(_, r)| r),
                    None => after,
                }
                .trim_start();
            }
            rest.strip_prefix("mod ")
                .and_then(|r| r.trim_start().strip_prefix(name))
                .is_some_and(|r| r.trim_start().starts_with('{'))
        })
    }

    /// The directory a `self` / `super` / `crate` path starts from, and how
    /// many leading segments name it. `None` for a path with no such anchor.
    fn rust_anchor(
        &self,
        first: &str,
        segs: &[&str],
        source_file: &str,
    ) -> Option<(PathBuf, usize)> {
        match first {
            "self" => rust_module_dirs(&self.native(source_file)).map(|(own, _)| (own, 1usize)),
            "super" => {
                let depth = segs.iter().take_while(|s| **s == "super").count();
                rust_module_dirs(&self.native(source_file)).and_then(|(_, parent)| {
                    let mut dir = parent;
                    // The first `super` is the parent module dir itself;
                    // each additional one walks a further level up.
                    for _ in 1..depth {
                        dir = dir.parent()?.to_path_buf();
                    }
                    Some((dir, depth))
                })
            }
            "crate" => self
                .rust_crate_root_cached(source_file)
                .map(|r| (r, 1usize)),
            _ => None,
        }
    }

    /// Resolve the segments after the anchor, under it.
    fn resolve_rust_anchored(&self, anchor: &Path, segs: &[&str], skip: usize) -> Option<usize> {
        // An anchored path that does not resolve is NOT a candidate for
        // the unanchored fallback: `super::util` must never silently
        // become some other `util` elsewhere in the tree.
        let idx = self.resolve_rust_under(anchor, &segs[skip..])?;
        // `use crate::Thing;` where the crate root carries
        // `pub use inner::Thing;` lands HERE, on lib.rs — the
        // module's own backing file — because no `Thing.rs`
        // exists. The edge then names the hub, and the file that
        // actually defines `Thing` never receives it.
        //
        // rust-analyzer, indexing this exact shape, emits ONE
        // symbol — `inner/Thing#` — for the definition and for
        // every use of it. The defining module is the answer, so
        // follow the re-export to it.
        //
        // Only a re-export that NAMES the item counts. The
        // pass-through form (`pub use models::*;`) matches any
        // name, and the imports that reach here through it are
        // MODULE imports — `use crate::graph;` is already sitting
        // on `graph/mod.rs`, which is the right file. Following
        // those would move correct edges onto whichever module the
        // hub happens to re-export first.
        if let Some(last) = segs.last() {
            if let Some(src) = self.re_export_hub_source(idx) {
                if let Some(chained) = self.follow_rust_pub_use_named(src, last, idx) {
                    return Some(chained);
                }
                if let Some(chained) = self.through_a_crate_it_re_exports(src, idx, &segs[skip..]) {
                    return Some(chained);
                }
            }
        }
        Some(idx)
    }

    /// `pub use clap_builder::*;` in clap's `lib.rs`: what clap's path names,
    /// another crate of the tree declares. The path is read again from that
    /// crate's root.
    fn through_a_crate_it_re_exports(
        &self,
        hub_source: &str,
        hub_idx: usize,
        path: &[&str],
    ) -> Option<usize> {
        let hub = self.file_paths[hub_idx].as_str();
        let own = self.native(hub).parent().map(Path::to_path_buf);
        pub_use_statements(hub_source).into_iter().find_map(|stmt| {
            let name = stmt.strip_suffix("::*")?.trim();
            let root = self.rust_crate_named_cached(name, hub)?;
            if Some(&root) == own.as_ref() || path.is_empty() {
                return None;
            }
            let mut segs = vec![name];
            segs.extend_from_slice(path);
            self.resolve_rust_anchored(&root, &segs, 1)
        })
    }

    /// Resolve an unanchored path by its segments, then follow a re-export
    /// hub it lands on.
    fn resolve_rust_unanchored(&self, segs: &[&str]) -> Option<usize> {
        let normalized = segs.join("/");
        let base_idx = self.resolve_generic(&normalized)?;

        // Follow `pub use X::Y` re-exports emitted from lib.rs / mod.rs.
        // Only chain when the resolved file is clearly a hub file — this
        // prevents re-export chasing from obscuring genuine imports.
        if let Some(src) = self.re_export_hub_source(base_idx) {
            let last_seg = normalized.rsplit('/').next().unwrap_or("");
            if !last_seg.is_empty() {
                if let Some(chained) = self.follow_rust_pub_use(src, last_seg, base_idx) {
                    return Some(chained);
                }
            }
        }
        Some(base_idx)
    }

    /// The source of the file at `idx` when that file is a re-export hub and
    /// its source was read; `None` otherwise.
    fn re_export_hub_source(&self, idx: usize) -> Option<&'a str> {
        let path = &self.file_paths[idx];
        // A re-export hub is a file whose BASENAME is exactly `lib.rs` or
        // `mod.rs`. The bare `ends_with("mod.rs")` / `ends_with("lib.rs")`
        // arms also matched ordinary modules (`mymod.rs`, `stdlib.rs`),
        // pushing them through `follow_rust_pub_use` where the first
        // `pub use foo;` hijacked the edge to the wrong file. Match on the
        // path-segment basename instead.
        let basename = path_basename(path);
        if basename != "lib.rs" && basename != "mod.rs" {
            return None;
        }
        self.file_source.get(path.as_str()).copied()
    }

    /// Follow a re-export in a hub, the pass-through form included.
    fn follow_rust_pub_use(
        &self,
        hub_source: &str,
        last_seg: &str,
        hub_idx: usize,
    ) -> Option<usize> {
        self.follow_rust_pub_use_inner(hub_source, last_seg, hub_idx, true)
    }

    /// Follow only a re-export that names the imported item — `pub use
    /// bar::Thing;` for an import ending in `Thing`. The pass-through form
    /// (`pub use bar;`) carries ANY name, so it is not evidence about THIS
    /// import and is refused here.
    fn follow_rust_pub_use_named(
        &self,
        hub_source: &str,
        last_seg: &str,
        hub_idx: usize,
    ) -> Option<usize> {
        self.follow_rust_pub_use_inner(hub_source, last_seg, hub_idx, false)
    }

    /// Scan a hub's `pub use` statements for the one that re-exports
    /// `last_seg`, and return the file of the module it re-exports from.
    fn follow_rust_pub_use_inner(
        &self,
        hub_source: &str,
        last_seg: &str,
        hub_idx: usize,
        allow_pass_through: bool,
    ) -> Option<usize> {
        // Scan `pub use <path>;` statements, extract (first_seg, last_ident).
        // Chain only when the last identifier matches the import's target
        // terminal segment (or, where the caller allows it, when the re-export
        // is pass-through and exports the module itself).
        let hub_path = self.native(&self.file_paths[hub_idx]);
        let hub_dir = hub_path.parent()?;
        for stmt in pub_use_statements(hub_source) {
            let Some((first, tail)) = re_export_parts(stmt) else {
                continue;
            };
            if tail == last_seg || (allow_pass_through && tail.is_empty()) {
                if let Some(idx) = self.lookup_module_file(hub_dir, first) {
                    return Some(idx);
                }
            }
        }
        None
    }

    /// The analysed file backing module `name` inside `dir`: `name.rs`, then
    /// `name/mod.rs`.
    fn lookup_module_file(&self, dir: &Path, name: &str) -> Option<usize> {
        let candidate = dir.join(format!("{}.rs", name));
        if let Some(idx) = self.lookup_abs(&candidate) {
            return Some(idx);
        }
        let mod_candidate = dir.join(name).join("mod.rs");
        self.lookup_abs(&mod_candidate)
    }

    // ---------- Generic suffix / qualified-segment match ----------

    /// Resolve by segment suffix: the one analysed file whose stem ends with the
    /// target's segments. `None` when none does, or more than one does.
    /// Resolve an Ada `with` clause to the file GNAT's naming puts it in.
    ///
    /// `with Util.Log.Loggers;` is `util-log-loggers.ads`, and its body
    /// `util-log-loggers.adb`: the unit name lowercased, with each dot a
    /// hyphen. Nothing else in this resolver knows that — the generic path
    /// turns dots into slashes and looks for a segment called `Loggers` — so
    /// every `with` in a real Ada tree came back `outside`. Measured against
    /// GNAT's own cross-references on ada-util, 150 of 1 975 calls were a
    /// fully qualified call into a package the tree holds.
    ///
    /// The BODY is preferred over the spec because that is where the
    /// subprograms a call reaches are declared.
    fn resolve_ada(&self, target: &str) -> Option<usize> {
        let stem = target.trim().to_ascii_lowercase().replace('.', "-");
        for extension in [".adb", ".ads"] {
            let found = self.indexes.by_basename.get(&format!("{stem}{extension}"));
            if let Some([only]) = found.map(Vec::as_slice) {
                return Some(*only);
            }
        }
        None
    }

    /// A Java or Kotlin import names a TYPE, and a type may be NESTED — the
    /// file is named after the outermost one.
    ///
    /// `import p.Outer.Inner;` has to find `p/Outer.java`, and asking for
    /// `p/Outer/Inner` finds nothing: the call then arrives `outside` through
    /// an import that points squarely at this tree. 123 of gson's calls came
    /// back that way from one import line, and a static-member import —
    /// `import static p.Outer.plain;` — has exactly the same shape.
    ///
    /// Segments are dropped from the RIGHT, longest prefix first, so a
    /// top-level type still wins over a nested one of the same name. Nothing
    /// is ever tried as a bare last segment, because these are PREFIXES: an
    /// import naming a type this tree does not have stays unresolved rather
    /// than binding to any same-named file.
    ///
    /// A PACKAGE is the last resort: `import com.lib.store.*` names the
    /// directory `com/lib/store`, no file, and was published `outside` for a
    /// package of this very tree. When nothing else answers and exactly one
    /// directory of the tree is that package, the edge points at its first
    /// file, in path order — the package's stand-in, as one file has to be.
    fn resolve_jvm(&self, target: &str) -> Option<usize> {
        let segments: Vec<&str> = target.split('.').filter(|s| !s.is_empty()).collect();
        (1..=segments.len())
            .rev()
            .find_map(|end| self.resolve_generic(&segments[..end].join(".")))
            .or_else(|| self.a_top_level_declaration(target))
            .or_else(|| self.a_package_stand_in(target))
            .or_else(|| {
                // A tree read without its declarations — no package is known
                // — falls back on the directory the package would be.
                self.packages
                    .is_empty()
                    .then(|| self.the_first_file_of_a_package(&segments.join("/")))
                    .flatten()
            })
    }

    /// The one Kotlin file whose package declares `target`'s last segment at
    /// its top level: `lib.helper` is `fun helper` in whichever file of
    /// package `lib` wrote it. Two files declaring the name answer nothing.
    fn a_top_level_declaration(&self, target: &str) -> Option<usize> {
        match self.top_level.get(target)?.as_slice() {
            [one] => Some(*one),
            _ => None,
        }
    }

    /// The first file, in path order, of a package or namespace the tree
    /// declares — when every file declaring it sits in one directory. A
    /// namespace spread over several directories has no one stand-in; it
    /// stays `unresolved`, which [`Self::targets_this_tree`] says it is.
    fn a_package_stand_in(&self, target: &str) -> Option<usize> {
        let files = self.packages.get(target)?;
        let dir = |i: usize| self.indexes.stems[i].rsplit_once('/').map(|(d, _)| d);
        let first = *files.iter().min_by_key(|&&i| &self.indexes.stems[i])?;
        files.iter().all(|&i| dir(i) == dir(first)).then_some(first)
    }

    /// The first file, in path order, of the one directory whose path ends
    /// with `package` (`com/lib/store`); none when no directory or two do.
    fn the_first_file_of_a_package(&self, package: &str) -> Option<usize> {
        if package.is_empty() {
            return None;
        }
        let mut found: Option<(&str, usize)> = None;
        for (i, stem) in self.indexes.stems.iter().enumerate() {
            let Some((dir, _)) = stem.rsplit_once('/') else {
                continue;
            };
            if !is_segment_suffix(dir, package) {
                continue;
            }
            match found {
                Some((seen, _)) if seen != dir => return None,
                Some((_, first)) if self.indexes.stems[first] <= *stem => {}
                _ => found = Some((dir, i)),
            }
        }
        found.map(|(_, i)| i)
    }

    /// Resolve by the LAST SEGMENT, for every language with no rule of its own:
    /// exactly one file whose path stem ends with the target's segments.
    fn resolve_generic(&self, target: &str) -> Option<usize> {
        self.resolve_generic_with_policy(target, None)
    }

    /// The same segment-suffix algorithm, with the case-insensitive rule
    /// restricted to files of the registered language that opts into it.
    fn resolve_generic_with_policy(
        &self,
        target: &str,
        opted_in: Option<Language>,
    ) -> Option<usize> {
        let normalized = if opted_in.is_some() {
            // File-stem imports name files, not a dot-separated module
            // hierarchy: a literal dot in a stem is not a directory.
            target.replace('\\', "/")
        } else {
            target.replace("::", "/").replace('.', "/")
        };
        let mut t = normalized.as_str();
        if opted_in.is_some() {
            // A stem suffix is relative and consists of actual path segments.
            // Do not turn a rooted/traversing path into a guess at a stem.
            if t.split('/')
                .any(|segment| matches!(segment, "" | "." | ".."))
            {
                return None;
            }
        } else {
            while let Some(rest) = t.strip_prefix("./").or_else(|| t.strip_prefix("../")) {
                t = rest;
            }
            // Trim separators on both ends so the terminal segment is exact.
            t = t.trim_start_matches('/').trim_end_matches('/');
        }
        if t.is_empty() {
            return None;
        }

        // trailing_match(stem, target) is either 0 or exactly target's segment
        // count: a hit requires target to be a FULL segment-suffix of the stem,
        // which forces the terminal segments to be equal — and every hit scores
        // identically, so two or more hits are always ambiguous. That reduces to:
        // among stems whose last segment equals target's last segment, exactly
        // one must have target as a segment-suffix. Look up only that bucket and
        // test the suffix on the raw strings (no per-stem Vec split allocation).
        let last_seg = t.rsplit('/').next().unwrap_or(t);
        let candidates = self
            .indexes
            .generic_candidates(last_seg, opted_in.is_some())?;
        let mut found: Option<usize> = None;
        for &i in candidates {
            // A COPY book cannot be resolved to a similarly named Python
            // module (or another registered language's file).
            if opted_in.is_some_and(|lang| {
                self.file_language.get(self.file_paths[i].as_str()) != Some(&lang)
            }) {
                continue;
            }
            if is_segment_suffix_with_case(&self.indexes.stems[i], t, opted_in.is_some()) {
                if found.is_some() {
                    // A second full-suffix match → ambiguous, as before.
                    return None;
                }
                found = Some(i);
            }
        }
        found
    }

    /// The file of a PHP class, as Composer's autoloader finds it: under the
    /// directory the governing `composer.json` maps the longest prefix of
    /// its name to. A class a prefix claims and no file holds where it says
    /// is not looked for anywhere else.
    ///
    /// A class no prefix claims, or a tree with no `composer.json`, is
    /// matched by its trailing segments, as PSR-4 lays a namespace out:
    /// `App\Models\User` in `app/Models/User.php`, the longest tail of the
    /// name that ends one file's path, and only one. A tail that two files
    /// end is ambiguous, and so is every shorter one: no answer.
    fn resolve_php_class(&self, target: &str, source_file: &str) -> Option<usize> {
        match self.a_class_composer_places(target, source_file) {
            Some(placed) => placed,
            None => self.a_php_class_by_its_tail(target),
        }
    }

    /// [`Self::resolve_php_class`] by trailing segments alone.
    fn a_php_class_by_its_tail(&self, target: &str) -> Option<usize> {
        let segments: Vec<&str> = target.split('.').filter(|s| !s.is_empty()).collect();
        let last = *segments.last()?;
        let candidates = self.indexes.generic_by_last_seg.get(last)?;
        for start in 0..segments.len() {
            let tail = segments[start..].join("/");
            let mut ending = candidates
                .iter()
                .copied()
                .filter(|&i| is_segment_suffix(&self.indexes.stems[i], &tail));
            match (ending.next(), ending.next()) {
                (Some(i), None) => return Some(i),
                (Some(_), Some(_)) => return None,
                _ => {}
            }
        }
        None
    }

    /// Where an identity actually lives on disk.
    ///
    /// `join` on an already-absolute path returns it unchanged, so a caller that
    /// still holds a native path (or a test built on absolute inputs) is
    /// unaffected.
    fn native(&self, identity: &str) -> PathBuf {
        self.anchor.join(identity)
    }

    /// The index of the analysed file at a NATIVE path, or `None` when that path
    /// is not one of the files this analysis read.
    fn lookup_abs(&self, abs: &Path) -> Option<usize> {
        if let Some(hit) = self.lookups.borrow().get(abs) {
            return *hit;
        }
        let found = self.lookup_abs_uncached(abs);
        let mut lookups = self.lookups.borrow_mut();
        if lookups.len() < self.ctx.memo_cap {
            lookups.insert(abs.to_path_buf(), found);
        }
        found
    }

    /// [`Self::lookup_abs`] without the memo.
    fn lookup_abs_uncached(&self, abs: &Path) -> Option<usize> {
        let normalized = normalize(abs);
        // The bridge from a NATIVE path back to an identity.
        //
        // Everything above resolves against real directories, so a candidate
        // arrives here as a filesystem location; `file_paths` are identities,
        // relative to the anchor. The anchor-relative form of the candidate is
        // therefore what an identity can be compared WITH — by equality, below.
        //
        // Deliberately NOT used to shorten `norm_str`: the suffix rules further
        // down match a needle against the END of a path, so a shortened needle
        // matches far more. Shortening `/.../proj/x.py` to `x.py` made it match
        // every file ending in `x.py`, which silently undid a bounded walk's
        // refusal to anchor outside the containment root — a sandbox boundary,
        // not a nicety.
        let relative = normalized.strip_prefix(&self.anchor).ok();
        let norm_str = normalized.to_string_lossy();
        // Every match condition below implies `basename(fp) == basename(target)`
        // (exact equality, or a segment-boundary suffix in either direction), so
        // the same-basename bucket contains exactly the files the old full scan
        // could match — visited in the same (original) order for an identical
        // first match, without the O(files) per-import cost.
        let candidates = {
            let v = self.indexes.by_basename.get(path_basename(&norm_str))?;
            v.as_slice()
        };
        for &i in candidates {
            let fp = &self.file_paths[i];
            if Path::new(fp) == normalized.as_path() {
                return Some(i);
            }
            // A native candidate against a relative identity. EQUALITY, so it
            // adds no reach: `Path` comparison treats `/` and `\` alike, which
            // the string rules below cannot — `normalize` rebuilds with the
            // platform separator while an identity always spells `/`, so on
            // Windows the two never matched as strings. On Unix the spellings
            // coincide, which is why only Windows noticed.
            if let Some(rel) = relative {
                if Path::new(fp) == rel {
                    return Some(i);
                }
            }
            // Allow match ignoring leading ./ or when fp is relative to cwd.
            if fp == &*norm_str {
                return Some(i);
            }
            // Match by suffix on a PATH-SEGMENT boundary (handles workspace-
            // relative vs absolute inputs). A bare `str::ends_with` would link
            // `import auth` to `.../oauth.rs`, injecting a phantom edge into the
            // dependency / state-flow graph.
            //
            // Against the identity's NATIVE form, never the identity itself.
            // The rule matches a needle against the END of a path, and it was
            // safe only because both sides used to be absolute: an absolute
            // needle cannot be a proper tail of another absolute path. Once
            // identities became relative, EVERY identity was a tail — `x.ts`
            // matched `/root/zsub/x.ts` — so a shallower file of the same
            // basename won on file-list order alone, and which file an import
            // resolved to depended on the order the directory walk happened to
            // yield. Joining the anchor back on restores the property the rule
            // rests on.
            let native_str = &self.native_strings.get_or_init(|| {
                self.file_paths
                    .iter()
                    .map(|fp| self.native(fp).to_string_lossy().into_owned())
                    .collect()
            })[i];
            if ends_with_on_segment_boundary(native_str, &norm_str)
                || ends_with_on_segment_boundary(&norm_str, native_str)
            {
                return Some(i);
            }
            // Last resort: compare CANONICAL forms. tsconfig discovery
            // canonicalises what it finds, so every candidate derived from a
            // config is canonical while the file list is not. On Unix the two
            // usually coincide; on Windows the canonical form is verbatim and
            // expands 8.3 short names, so `\\?\C:\Users\runneradmin\...`
            // and `C:\Users\RUNNER~1\...` name one file and share no suffix.
            if let Some(Some(canon_fp)) = self.indexes.canonical.get(i) {
                if canon_fp == normalized.as_path() {
                    return Some(i);
                }
            }
        }
        None
    }
}

/// True when `needle` is a suffix of `haystack` AND the match starts at a path
/// separator boundary (or at position 0). So `"/a/oauth.rs"` does NOT match
/// `"auth.rs"`, while `"/a/auth.rs"` and `"auth.rs"` do. Plain `str::ends_with`
/// would wrongly resolve an import to an unrelated file whose name merely shares
/// a trailing substring, corrupting the graph with a spurious edge.
fn ends_with_on_segment_boundary(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() || !haystack.ends_with(needle) {
        return false;
    }
    let prefix_len = haystack.len() - needle.len();
    prefix_len == 0 || matches!(haystack.as_bytes()[prefix_len - 1], b'/' | b'\\')
}

/// True when `target` is a full path-segment suffix of `stem` (segments split on
/// a path separator). Allocation-free equivalent of `trailing_match(stem_segs,
/// target_segs) > 0`: `stem` must end with `target`, and the byte before the
/// match must be a separator (or the match must start at 0, i.e. `stem ==
/// target`). So `"a/b/auth"` matches `"auth"` and `"b/auth"`, but `"a/oauth"`
/// does NOT match `"auth"`. Both `/` and `\` count as boundaries so a Windows
/// path with unconverted separators still segments correctly.
fn is_segment_suffix(stem: &str, target: &str) -> bool {
    is_segment_suffix_with_case(stem, target, false)
}

/// Match a nonempty whole-segment suffix with the selected case policy.
/// ASCII folding changes comparison only; the separator boundary and byte
/// length must still match exactly.
fn is_segment_suffix_with_case(stem: &str, target: &str, ignore_ascii_case: bool) -> bool {
    if target.is_empty() {
        return false;
    }
    let Some(prefix_len) = stem.len().checked_sub(target.len()) else {
        return false;
    };
    if prefix_len != 0 && !matches!(stem.as_bytes()[prefix_len - 1], b'/' | b'\\') {
        return false;
    }
    let suffix = &stem.as_bytes()[prefix_len..];
    if ignore_ascii_case {
        suffix.eq_ignore_ascii_case(target.as_bytes())
    } else {
        suffix == target.as_bytes()
    }
}

/// The deepest `{`/`[` nesting in `text`, ignoring brackets inside strings.
///
/// A linear scan that stops as soon as the depth crosses
/// [`super::MAX_NESTING_DEPTH`], so a hostile config is bounded work, not a
/// full parse. It tracks single- and double-quoted strings and backslash
/// escapes; anything inside a string or a comment is not counted, which is the
/// safe direction (a comment full of brackets is not a nesting the parser will
/// recurse on). This exists only to keep `json5`'s unbounded recursion off the
/// stack — it is not a JSON validator.
pub(crate) fn json_nesting_depth(text: &str) -> usize {
    let cap = super::MAX_NESTING_DEPTH;
    let mut depth: usize = 0;
    let mut max: usize = 0;
    let mut string = StringScan::default();
    for &b in text.as_bytes() {
        // A byte inside a string literal is consumed by the string scanner and
        // counts toward no nesting.
        if string.consume(b) {
            continue;
        }
        match b {
            b'"' | b'\'' => string.open(b),
            b'{' | b'[' => {
                depth += 1;
                max = max.max(depth);
                // No config we accept nests this deep; stop early so a
                // pathological input cannot make even this scan expensive.
                if max > cap {
                    return max;
                }
            }
            b'}' | b']' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    max
}

/// The minimal string-literal state [`json_nesting_depth`] needs: which quote
/// opened the current string, and whether the last byte was a backslash. Split
/// out so the depth scan stays a flat loop.
#[derive(Default)]
struct StringScan {
    quote: Option<u8>,
    escaped: bool,
}

impl StringScan {
    /// Feed one byte. Returns `true` when it was consumed as part of a string
    /// (so the caller counts no bracket for it); `false` when outside a string.
    fn consume(&mut self, b: u8) -> bool {
        let Some(quote) = self.quote else {
            return false;
        };
        if self.escaped {
            self.escaped = false;
        } else if b == b'\\' {
            self.escaped = true;
        } else if b == quote {
            self.quote = None;
        }
        true
    }

    /// Enter a string opened by quote byte `b`.
    fn open(&mut self, b: u8) {
        self.quote = Some(b);
    }
}

/// How many trailing segments of `path_segs` equal `target_segs`?
/// Test-only oracle: production `resolve_generic` uses the allocation-free
/// [`is_segment_suffix`] instead; the equivalence test below pins them together.
#[cfg(test)]
fn trailing_match(path_segs: &[&str], target_segs: &[&str]) -> usize {
    if target_segs.is_empty() || path_segs.len() < target_segs.len() {
        // Still allow match when target longer than path — try the reverse.
        if path_segs.is_empty() {
            return 0;
        }
    }
    let n = target_segs.len().min(path_segs.len());
    let path_tail = &path_segs[path_segs.len() - n..];
    if path_tail == target_segs {
        n
    } else {
        0
    }
}

/// Walk up from `src_dir` collecting candidate project roots. If we hit a
/// pyproject.toml or setup.py, that dir and its `src/` child (if present)
/// become roots and we stop ascending — and, when the marker sits INSIDE a
/// package, the directory above that package's topmost `__init__.py` too.
///
/// A marker inside a package does not make the package stop being one:
/// acme ships each feature with its own `pyproject.toml` at
/// `acme/features/lead_capture/`, and `lead_capture/api.py` is still
/// `acme.features.lead_capture.api` to Python, under `src/`. Stopping at
/// the marker alone, `from acme.saas.rate_limiting import …` there was
/// looked for under `lead_capture/` only, found nowhere, and answered
/// `outside` — for a file of the analysed tree.
///
/// The walk never leaves `containment_root`: a marker file ABOVE the analysis
/// root must be neither probed (filesystem access outside the sandbox) nor
/// allowed to add out-of-root anchor directories — an outside anchor lets an
/// absolute import that names the root directory itself (`proj.x`) resolve,
/// which the sandbox promises cannot happen. The old unbounded walk ascended
/// to `/`, probing `pyproject.toml`/`setup.py` in every parent of the
/// workspace.
fn python_roots(src_dir: &Path, containment_root: &Path, ctx: &ResolutionContext) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let mut cur = Some(src_dir);
    while let Some(dir) = cur {
        if !crate::verify_path::is_beneath(containment_root, dir) {
            break;
        }
        roots.push(dir.to_path_buf());
        ctx.count_probe();
        let has_pyproject = crate::witness::is_file(&dir.join("pyproject.toml"));
        ctx.count_probe();
        let has_setup = crate::witness::is_file(&dir.join("setup.py"));
        if has_pyproject || has_setup {
            ctx.count_probe();
            let src_dir_child = dir.join("src");
            if crate::witness::is_dir(&src_dir_child) {
                roots.push(src_dir_child);
            }
            if let Some(above) = above_the_package(dir, containment_root, ctx) {
                if !roots.contains(&above) {
                    roots.push(above);
                }
            }
            break;
        }
        cur = dir.parent();
    }
    roots
}

/// The directory above the topmost regular package `dir` is part of —
/// `src/` for `src/acme/features/lead_capture/` — when `dir` is in one,
/// without leaving `containment_root`.
fn above_the_package(
    dir: &Path,
    containment_root: &Path,
    ctx: &ResolutionContext,
) -> Option<PathBuf> {
    let mut top = None;
    let mut cur = Some(dir);
    while let Some(d) = cur {
        if !crate::verify_path::is_beneath(containment_root, d) {
            break;
        }
        ctx.count_probe();
        if !crate::witness::is_file(&d.join("__init__.py")) {
            break;
        }
        top = Some(d);
        cur = d.parent();
    }
    let above = top?.parent()?;
    crate::verify_path::is_beneath(containment_root, above).then(|| above.to_path_buf())
}

/// Remove `.` and fold `..` lexically, without touching the filesystem.
fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in p.components() {
        use std::path::Component;
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c.as_os_str()),
        }
    }
    out
}

// ---------- Very small `pub use` statement extractor ----------

/// Extract the payload of each `pub use <payload>;` statement in `src`.
/// Strictly string-scanning — we trip on strings/comments very rarely in
/// lib.rs / mod.rs, and false positives only lead to a failed `lookup_abs`.
fn pub_use_statements(src: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = src;
    while let Some(idx) = rest.find("pub use ") {
        let after = &rest[idx + "pub use ".len()..];
        let end = after.find(';').unwrap_or(after.len());
        out.push(after[..end].trim());
        rest = &after[end..];
    }
    out
}

/// The single name a `pub use` tail exports: its last `::` segment when that
/// is a plain identifier, empty for a group, a glob or anything else.
fn last_ident(s: &str) -> &str {
    let s = s.trim();
    if s.starts_with('{') || s.is_empty() {
        return "";
    }
    match s.rsplit("::").next() {
        Some(tail) => {
            let tail = tail.trim();
            if tail.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                tail
            } else {
                ""
            }
        }
        None => "",
    }
}

/// A `pub use` payload's first segment and the single name it exports (empty
/// for a pass-through, a group or a glob). `None` when the first segment is
/// not a plain identifier.
fn re_export_parts(stmt: &str) -> Option<(&str, &str)> {
    let first_seg_end = stmt.find("::").unwrap_or(stmt.len());
    let first = stmt[..first_seg_end].trim();
    if first.is_empty() || !first.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return None;
    }
    let tail = if first_seg_end < stmt.len() {
        last_ident(&stmt[first_seg_end + 2..])
    } else {
        ""
    };
    Some((first, tail))
}

/// Read into `window` until it is full, the input ends, or a read fails,
/// retrying an interrupted read. Returns how many bytes landed, and the error
/// that stopped it early if one did.
fn fill_config_window<R: std::io::Read>(
    reader: &mut R,
    window: &mut [u8],
) -> (usize, std::io::Result<()>) {
    let mut filled = 0usize;
    let outcome = loop {
        match reader.read(&mut window[filled..]) {
            Ok(0) => break Ok(()),
            Ok(n) => {
                filled += n;
                if filled == window.len() {
                    break Ok(());
                }
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => break Err(e),
        }
    };
    (filled, outcome)
}

/// One `read`, retried for as long as it is interrupted.
fn read_retrying_interrupts<R: std::io::Read>(
    reader: &mut R,
    buf: &mut [u8],
) -> std::io::Result<usize> {
    loop {
        match reader.read(buf) {
            Ok(n) => return Ok(n),
            Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

/// The prefixes of a Rust path that starts inside the current crate.
const RUST_CRATE_ROUTE_PREFIXES: &[&str] = &["crate::", "self::", "super::"];

/// Whether a Rust path is a crate-local route: `crate::`, `self::` or `super::`.
fn is_rust_crate_route(target: &str) -> bool {
    RUST_CRATE_ROUTE_PREFIXES
        .iter()
        .any(|prefix| target.starts_with(prefix))
}

#[cfg(test)]
mod pub_use_tests {
    use super::{last_ident, pub_use_statements};

    // `pub mod inner; pub use inner::Thing;` is the ordinary Rust hub. An
    // import of `crate::Thing` lands on the hub, and these two helpers are what
    // carry it the rest of the way to `inner.rs`. Between them they held 10
    // surviving mutants: a wrong answer here loses the dependency edge, and
    // with it the caller's fan-out and everything downstream of it.

    #[test]
    fn every_pub_use_in_a_file_is_found_and_stops_at_its_semicolon() {
        let src = "\
pub mod inner;
pub use inner::Thing;
use std::fmt;
pub use other::Widget;
";
        assert_eq!(pub_use_statements(src), ["inner::Thing", "other::Widget"]);
    }

    #[test]
    fn a_plain_use_is_not_a_re_export() {
        // `use` brings a name in; `pub use` sends it back out. Only the second
        // makes the hub a route to the definition.
        assert!(pub_use_statements("use inner::Thing;\n").is_empty());
    }

    #[test]
    fn a_statement_with_no_semicolon_is_taken_to_the_end_of_the_file() {
        // Truncated or malformed source must not lose the scan or loop.
        assert_eq!(pub_use_statements("pub use inner::Thing"), ["inner::Thing"]);
        assert!(pub_use_statements("").is_empty());
        assert!(pub_use_statements("fn f() {}").is_empty());
    }

    #[test]
    fn the_last_identifier_is_the_name_a_re_export_actually_exports() {
        assert_eq!(last_ident("inner::Thing"), "Thing");
        assert_eq!(last_ident("a::b::c::Deep"), "Deep");
        assert_eq!(last_ident("  Thing  "), "Thing");
        assert_eq!(last_ident("with_underscores9"), "with_underscores9");
    }

    #[test]
    fn a_group_or_a_glob_exports_no_single_name() {
        // `pub use inner::{A, B};` and `pub use inner::*;` re-export several
        // names at once. Returning `{A, B}` or `*` as if it were one identifier
        // would match an import of neither, or of anything.
        assert_eq!(last_ident("{A, B}"), "");
        assert_eq!(last_ident("inner::*"), "");
        assert_eq!(last_ident("inner::{A, B}"), "");
        assert_eq!(last_ident(""), "");
        assert_eq!(last_ident("   "), "");
        assert_eq!(
            last_ident("Thing as Other"),
            "",
            "a rename is not a bare identifier"
        );
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn note_config_failure_dedup_is_linear_and_emits_one_per_unique_pair() {
        use std::path::Path;
        let ctx = ResolutionContext::default();

        // Many DISTINCT invalid configs, each recorded once…
        let n = 5_000;
        for i in 0..n {
            ctx.note_config_failure(Path::new(&format!("/proj/c{i}.json")), "malformed".into());
        }
        // …and each one re-hit many times (the quadratic trigger under a
        // linear-scan dedup): repeated duplicates must be O(1) drops.
        for _ in 0..50 {
            for i in 0..n {
                ctx.note_config_failure(Path::new(&format!("/proj/c{i}.json")), "malformed".into());
            }
        }

        let failures = ctx.config_failures();
        assert_eq!(
            failures.len(),
            n,
            "one note per unique (path, reason), no matter how often it recurs",
        );
        assert_eq!(
            ctx.skipped_config_count(),
            n as u32,
            "the skip count also reflects UNIQUE failures only",
        );
        // A different REASON for the same path is a distinct failure.
        ctx.note_config_failure(Path::new("/proj/c0.json"), "different reason".into());
        assert_eq!(ctx.config_failures().len(), n + 1);
    }

    use super::*;

    /// `json_nesting_depth` counts bracket nesting, ignores brackets inside
    /// strings, and stops once it is past the cap — so a `tsconfig.json` of
    /// `[[[…]]]` is refused before json5's unbounded recursion sees it.
    #[test]
    fn json_nesting_depth_counts_brackets_and_ignores_strings() {
        assert_eq!(json_nesting_depth("{}"), 1);
        assert_eq!(json_nesting_depth(r#"{"a":[1,2]}"#), 2);
        // Brackets inside a string do not count.
        assert_eq!(json_nesting_depth(r#"{"a":"[[[[["}"#), 1);
        // An escaped quote does not end the string early.
        assert_eq!(json_nesting_depth(r#"{"a":"\"[[["}"#), 1);
        // Deeply nested input reports over the cap (early-out).
        let deep = format!(
            "{}1{}",
            "[".repeat(super::super::MAX_NESTING_DEPTH * 4),
            "]".repeat(super::super::MAX_NESTING_DEPTH * 4)
        );
        assert!(json_nesting_depth(&deep) > super::super::MAX_NESTING_DEPTH);
    }

    /// The canonical index must name the FILE, not a path relative to wherever
    /// the process happens to be running.
    ///
    /// `file_paths` are identities relative to the analysis anchor, and
    /// `canonicalize` on a relative path resolves against the process's working
    /// directory. For `muundo-server` that is never the analysis root, so the
    /// fallback added for Windows verbatim and 8.3 short names silently yielded
    /// `None` for every file — a dead branch plus one failing `stat` each.
    ///
    /// No `set_current_dir` here: it is process-wide, and this binary runs its
    /// tests in parallel threads. The fixture lives under the temp directory
    /// while the test process runs in the crate, so the two spellings already
    /// differ.
    #[test]
    fn the_canonical_index_resolves_identities_against_the_anchor() {
        let root = std::env::temp_dir().join(format!(
            "muundo-canonidx-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("sub/x.ts"), "export const a = 1;\n").unwrap();
        let anchor = root.canonicalize().unwrap();

        let files = vec!["sub/x.ts".to_string()];
        let idx = FileIndexes::build(&files, &anchor);
        assert_eq!(
            idx.canonical[0].as_deref(),
            Some(anchor.join("sub/x.ts").as_path()),
            "the identity is canonicalised as the anchor joined with it",
        );

        // And the working directory is NOT the anchor, so the old spelling
        // could not have found the file — which is what made the branch dead
        // rather than merely redundant.
        assert!(
            Path::new("sub/x.ts").canonicalize().is_err(),
            "the fixture only proves anything while the identity does not \
             resolve from the working directory",
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A fresh leaked context with explicit config limits — tests need a
    /// `&'static` borrow to hand to several resolvers.
    ///
    /// `max_total` is the AGGREGATE budget, the one source reads spend from
    /// too: configs no longer have a second budget of their own.
    fn limits_with(max_config: u64, max_total: u64) -> &'static ResolutionContext {
        Box::leak(Box::new(ResolutionContext::new(ConfigReadLimits {
            max_config_bytes: max_config,
            aggregate_budget: Some(std::sync::Arc::new(crate::parser::ByteBudget::new(
                max_total,
            ))),
            cancel: crate::cancel::CancellationToken::new(),
        })))
    }

    /// A skip and a BUDGET skip are different facts, and only one of them says
    /// the shared allowance bit.
    ///
    /// `skipped_config_count` counts every reason a config was not used —
    /// oversized, cancelled, unreadable, unparseable — so a benchmark reading it
    /// cannot tell a budget refusal from a typo in a fixture. That is what the
    /// separate counter is for, and this asserts it counts one thing:
    ///
    ///   * a refusal for want of shared budget moves BOTH the per-analysis
    ///     counter and the process-wide one, exactly once;
    ///   * an oversized config, a cancelled analysis and an unreadable path
    ///     move the generic skip count and NEITHER budget counter.
    ///
    /// The process-wide differential is read here too, but only as `>= 1`: this
    /// binary runs its tests in parallel threads and another one may refuse a
    /// config at the same moment. The EXACT differential is asserted in
    /// `core/tests/config_budget_counter.rs`, which cargo gives a process of its
    /// own — there is no other way to make "exactly once" exact.
    #[test]
    fn a_budget_refusal_is_counted_apart_from_every_other_skip() {
        use std::fs;
        let base = std::env::temp_dir().join(format!(
            "muundo-cfgrefuse-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let body = r#"{"compilerOptions":{"paths":{"@app/*":["src/*"]}}}"#;
        let cfg_path = base.join("tsconfig.json");
        fs::write(&cfg_path, body).unwrap();
        let root = base.canonicalize().unwrap();
        let canonical_cfg = cfg_path.canonicalize().unwrap();
        let size = fs::metadata(&canonical_cfg).unwrap().len();

        let global = || CONFIGS_REFUSED_FOR_BUDGET.load(std::sync::atomic::Ordering::Relaxed);

        // THE BUDGET REFUSAL: one byte short of the config's own size, so the
        // metadata precheck is what turns it away.
        let before = global();
        let ctx = limits_with(u64::MAX, size - 1);
        let r = ImportResolver::new(
            &[],
            HashMap::new(),
            HashMap::new(),
            root.clone(),
            root.clone(),
            ctx,
        );
        assert!(
            r.read_config_bounded(&canonical_cfg).is_none(),
            "a config that does not fit the shared budget is refused",
        );
        assert_eq!(
            ctx.configs_refused_for_budget(),
            1,
            "and the refusal is counted as a BUDGET refusal, once",
        );
        assert_eq!(
            ctx.skipped_config_count(),
            1,
            "a budget refusal is also a skip — the generic count still moves",
        );
        assert!(
            global() > before,
            "and the process-wide counter moved with it",
        );

        // AN OVERSIZED CONFIG. The budget is unlimited; only the per-config cap
        // turns it away.
        let ctx = limits_with(size - 1, u64::MAX);
        let r = ImportResolver::new(
            &[],
            HashMap::new(),
            HashMap::new(),
            root.clone(),
            root.clone(),
            ctx,
        );
        assert!(r.read_config_bounded(&canonical_cfg).is_none());
        assert_eq!(ctx.skipped_config_count(), 1, "counted as a skip");
        assert_eq!(
            ctx.configs_refused_for_budget(),
            0,
            "but NOT as a budget refusal: the budget was never the reason",
        );

        // A CANCELLED ANALYSIS. Nothing is even opened.
        let cancel = crate::cancel::CancellationToken::new();
        cancel.cancel();
        let ctx: &'static ResolutionContext =
            Box::leak(Box::new(ResolutionContext::new(ConfigReadLimits {
                max_config_bytes: u64::MAX,
                aggregate_budget: Some(std::sync::Arc::new(crate::parser::ByteBudget::new(
                    u64::MAX,
                ))),
                cancel,
            })));
        let r = ImportResolver::new(
            &[],
            HashMap::new(),
            HashMap::new(),
            root.clone(),
            root.clone(),
            ctx,
        );
        assert!(r.read_config_bounded(&canonical_cfg).is_none());
        assert_eq!(ctx.skipped_config_count(), 1, "counted as a skip");
        assert_eq!(
            ctx.configs_refused_for_budget(),
            0,
            "cancellation is not a budget refusal",
        );

        // A PATH THAT CANNOT BE OPENED. An I/O failure is not a budget refusal
        // either, however much it looks like one from the skip count.
        let ctx = limits_with(u64::MAX, u64::MAX);
        let r = ImportResolver::new(
            &[],
            HashMap::new(),
            HashMap::new(),
            root.clone(),
            root.clone(),
            ctx,
        );
        assert!(r
            .read_config_bounded(&root.join("does-not-exist.json"))
            .is_none());
        assert_eq!(ctx.skipped_config_count(), 1, "counted as a skip");
        assert_eq!(
            ctx.configs_refused_for_budget(),
            0,
            "an absent file is not a budget refusal",
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn a_config_exactly_at_the_cap_loads_and_one_byte_more_does_not() {
        use std::fs;
        // The cap says how big a config may be, and "exactly the cap" is
        // allowed — that is what a cap means. Off by one in the strict
        // direction and a project sitting on the limit loses its aliases with
        // only a warning to show for it; off by one the other way and the
        // bound it exists to enforce is not enforced.
        let base = std::env::temp_dir().join(format!(
            "muundo-cfgbound-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        let body = format!(
            "{}\n// {}",
            r#"{"compilerOptions":{"paths":{"@app/*":["src/*"]}}}"#,
            "x".repeat(200),
        );
        fs::write(base.join("tsconfig.json"), &body).unwrap();
        let root = base.canonicalize().unwrap();
        let size = fs::metadata(base.join("tsconfig.json")).unwrap().len();

        let at_the_cap = ImportResolver::new(
            &[],
            HashMap::new(),
            HashMap::new(),
            root.clone(),
            root.clone(),
            limits_with(size, u64::MAX),
        );
        let cfg = at_the_cap
            .ts_config_for(&root)
            .expect("a config exactly at the cap is within it");
        assert!(cfg.paths.iter().any(|(k, _, _)| k == "@app/*"));
        assert_eq!(at_the_cap.skipped_config_count(), 0);

        let one_byte_short = ImportResolver::new(
            &[],
            HashMap::new(),
            HashMap::new(),
            root.clone(),
            root.clone(),
            limits_with(size - 1, u64::MAX),
        );
        assert!(
            one_byte_short.ts_config_for(&root).is_none(),
            "one byte over the cap is over the cap",
        );
        assert_eq!(
            one_byte_short.skipped_config_count(),
            1,
            "and the skip is counted"
        );

        // The cumulative budget has the same boundary: a total that lands
        // exactly on it is admitted.
        let exact_total = ImportResolver::new(
            &[],
            HashMap::new(),
            HashMap::new(),
            root.clone(),
            root.clone(),
            limits_with(u64::MAX, size),
        );
        assert!(
            exact_total.ts_config_for(&root).is_some(),
            "a total landing exactly on the budget is within it",
        );

        let short_total = ImportResolver::new(
            &[],
            HashMap::new(),
            HashMap::new(),
            root.clone(),
            root.clone(),
            limits_with(u64::MAX, size - 1),
        );
        assert!(
            short_total.ts_config_for(&root).is_none(),
            "one byte past the cumulative budget is past it",
        );
        assert_eq!(short_total.skipped_config_count(), 1);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn oversized_tsconfig_is_rejected_before_parsing() {
        use std::fs;
        let base =
            std::env::temp_dir().join(format!("muundo-cfgsize-{}-{}", std::process::id(), line!()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        // A syntactically VALID config, padded past the cap with a comment
        // (json5 tolerates comments) — so only the size gate can reject it.
        let body = format!(
            "{}\n// {}",
            r#"{"compilerOptions":{"paths":{"@app/*":["src/*"]}}}"#,
            "x".repeat(4096),
        );
        fs::write(base.join("tsconfig.json"), &body).unwrap();
        let root = base.canonicalize().unwrap();

        // Cap BELOW the config size → rejected before parsing, skip counted.
        let r = ImportResolver::new(
            &[],
            HashMap::new(),
            HashMap::new(),
            root.clone(),
            root.clone(),
            limits_with(1024, u64::MAX),
        );
        assert!(
            r.ts_config_for(&root).is_none(),
            "oversized config must not load"
        );
        assert_eq!(
            r.skipped_config_count(),
            1,
            "the skip must be counted, not silent"
        );

        // Non-vacuity: the SAME config under an adequate cap loads and parses.
        let r2 = ImportResolver::new(
            &[],
            HashMap::new(),
            HashMap::new(),
            root.clone(),
            root.clone(),
            limits_with(1024 * 1024, u64::MAX),
        );
        let cfg = r2
            .ts_config_for(&root)
            .expect("same config loads under an adequate cap");
        assert!(cfg.paths.iter().any(|(k, _, _)| k == "@app/*"));
        assert_eq!(r2.skipped_config_count(), 0);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn extends_chain_stops_when_the_cumulative_config_budget_is_exhausted() {
        use std::fs;
        let base = std::env::temp_dir().join(format!(
            "muundo-cfgbudget-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        // Parent declares the paths; child extends it. Both are under the
        // per-config cap, but the pair crosses the CUMULATIVE budget, so the
        // `extends` hop must be refused (child parses, parent doesn't merge).
        let parent_body = format!(
            "{}\n// {}",
            r#"{"compilerOptions":{"paths":{"@app/*":["src/*"]}}}"#,
            "p".repeat(600),
        );
        fs::write(base.join("base.json"), &parent_body).unwrap();
        fs::write(base.join("tsconfig.json"), r#"{"extends":"./base.json"}"#).unwrap();
        let root = base.canonicalize().unwrap();

        let child_len = fs::metadata(base.join("tsconfig.json")).unwrap().len();
        // Budget admits the child but not child + parent.
        let r = ImportResolver::new(
            &[],
            HashMap::new(),
            HashMap::new(),
            root.clone(),
            root.clone(),
            limits_with(1 << 20, child_len + 100),
        );
        let cfg = r
            .ts_config_for(&root)
            .expect("the child config itself still parses");
        assert!(
            cfg.paths.is_empty(),
            "over-budget extends target must not be read/merged: {:?}",
            cfg.paths,
        );
        assert_eq!(r.skipped_config_count(), 1);

        // Non-vacuity: with budget for both, the chain merges the paths.
        let r2 = ImportResolver::new(
            &[],
            HashMap::new(),
            HashMap::new(),
            root.clone(),
            root.clone(),
            limits_with(1 << 20, u64::MAX),
        );
        let cfg2 = r2.ts_config_for(&root).expect("config loads");
        assert!(cfg2.paths.iter().any(|(k, _, _)| k == "@app/*"));
        let _ = fs::remove_dir_all(&base);
    }

    #[allow(
        unsafe_code,
        reason = "mkfifo(3) has no safe wrapper and is the only way to create the node this test refuses. The path is a `CString` that outlives the call, and the return code is checked."
    )]
    // Unix only, and it must be gated at COMPILE time, not just skipped: the
    // test declares `extern "C" { mkfifo }`, and a declaration alone makes the
    // Windows linker fail the whole test binary with
    // "unresolved external symbol mkfifo" — a named pipe on Windows is a
    // different API entirely.
    #[cfg(unix)]
    #[test]
    fn fifo_config_is_refused_without_hanging() {
        use std::fs;
        let base =
            std::env::temp_dir().join(format!("muundo-cfgfifo-{}-{}", std::process::id(), line!()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let fifo = base.join("tsconfig.json");
        let c_fifo = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        extern "C" {
            #[link_name = "mkfifo"]
            fn libc_mkfifo(path: *const std::ffi::c_char, mode: u32) -> i32;
        }
        assert_eq!(unsafe { libc_mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
        let root = base.canonicalize().unwrap();

        // A writer-less FIFO blocks a plain open(2) forever — run the load in
        // a thread with a deadline so a regression FAILS instead of hanging
        // the suite.
        let (tx, rx) = std::sync::mpsc::channel();
        let root2 = root.clone();
        std::thread::spawn(move || {
            let ctx = ResolutionContext::default();
            let r = ImportResolver::new(
                &[],
                HashMap::new(),
                HashMap::new(),
                root2.clone(),
                root2.clone(),
                &ctx,
            );
            let cfg = r.ts_config_for(&root2);
            let _ = tx.send((cfg.is_none(), ctx.skipped_config_count()));
        });
        match rx.recv_timeout(std::time::Duration::from_secs(10)) {
            Ok((refused, skipped)) => {
                assert!(refused, "a FIFO config must be refused, not loaded");
                assert!(skipped >= 1, "the refusal must be counted as a skip");
            }
            Err(_) => panic!("config loading HUNG on a FIFO — blocking-open regression"),
        }
        let _ = fs::remove_dir_all(&base);
    }

    /// Models the post-validation swap states directly: by the time
    /// `read_config_bounded` runs, discovery's canonicalization is stale — the
    /// path it was handed now has a symlink as its final or a parent
    /// component. The containment-safe open must refuse both.
    // Unix only: it builds the attack out of symlinks via std::os::unix::fs.
    // Windows has symlinks too, but creating one needs a privilege the runner
    // does not grant by default — and the property under test (a containment
    // check that survives a post-validation swap) is not weaker there, it is
    // simply not reachable this way. Without the gate the file did not COMPILE
    // on Windows, so the whole crate's tests were skipped there.
    #[cfg(unix)]
    #[test]
    fn config_read_refuses_final_and_parent_symlink_swaps() {
        use std::fs;
        let base =
            std::env::temp_dir().join(format!("muundo-cfgswap-{}-{}", std::process::id(), line!()));
        let _ = fs::remove_dir_all(&base);
        let root_dir = base.join("root");
        fs::create_dir_all(root_dir.join("sub")).unwrap();
        // Out-of-root config whose `paths` must never be readable through a swap.
        fs::write(
            base.join("evil.json"),
            r#"{"compilerOptions":{"paths":{"@evil/*":["e/*"]}}}"#,
        )
        .unwrap();
        let root = root_dir.canonicalize().unwrap();
        let ctx = ResolutionContext::default();
        let r = ImportResolver::new(
            &[],
            HashMap::new(),
            HashMap::new(),
            root.clone(),
            root.clone(),
            &ctx,
        );

        // FINAL-component swap: tsconfig.json is now a symlink to the outside file.
        std::os::unix::fs::symlink(base.join("evil.json"), root.join("tsconfig.json")).unwrap();
        assert!(
            r.read_config_bounded(&root.join("tsconfig.json")).is_none(),
            "a final-component symlink must be refused at open time",
        );
        // PARENT-component swap: sub/ replaced by a symlink escaping the root.
        fs::remove_dir_all(root.join("sub")).unwrap();
        std::os::unix::fs::symlink(&base, root.join("sub")).unwrap();
        assert!(
            r.read_config_bounded(&root.join("sub").join("evil.json"))
                .is_none(),
            "a parent-component symlink escape must be refused at open time",
        );
        assert!(ctx.skipped_config_count() >= 2, "both refusals are counted");

        // Non-vacuity: a genuine in-root config still reads through the same path.
        fs::write(root.join("ok.json"), r#"{"compilerOptions":{}}"#).unwrap();
        assert!(r.read_config_bounded(&root.join("ok.json")).is_some());
        let _ = fs::remove_dir_all(&base);
    }

    /// A config that GROWS between the metadata check and the read must not
    /// push the CUMULATIVE budget past its limit at charge time — the actual
    /// bytes read are re-checked before charging or parsing. Deterministic via
    /// the test-only between-stat-and-read hook.
    #[test]
    fn config_growth_between_stat_and_read_cannot_overrun_the_total_budget() {
        use std::fs;
        let base =
            std::env::temp_dir().join(format!("muundo-cfggrow-{}-{}", std::process::id(), line!()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let cfg_path = base.join("tsconfig.json");
        let small = r#"{"compilerOptions":{}}"#;
        fs::write(&cfg_path, small).unwrap();
        let root = base.canonicalize().unwrap();
        let canonical_cfg = cfg_path.canonicalize().unwrap();

        // Total budget admits the STAT-TIME size but not the grown size; the
        // per-config cap stays generous so only the cumulative re-check can
        // catch the growth.
        let ctx = limits_with(1 << 20, small.len() as u64 + 64);
        let budget = ctx
            .limits
            .aggregate_budget
            .clone()
            .expect("the fixture supplies a budget");
        let grow_target = canonical_cfg.clone();
        *ctx.test_after_stat.borrow_mut() = Some(Box::new(move || {
            use std::io::Write;
            let mut f = fs::OpenOptions::new()
                .append(true)
                .open(&grow_target)
                .unwrap();
            // json5 comment padding: the file stays syntactically valid.
            write!(f, "\n// {}", "g".repeat(4096)).unwrap();
        }));
        let r = ImportResolver::new(
            &[],
            HashMap::new(),
            HashMap::new(),
            root.clone(),
            root.clone(),
            ctx,
        );
        assert!(
            r.read_config_bounded(&canonical_cfg).is_none(),
            "growth past the cumulative budget must reject the config",
        );
        assert_eq!(ctx.skipped_config_count(), 1, "the rejection is counted");
        assert_eq!(
            ctx.configs_refused_for_budget(),
            1,
            "and counted as a BUDGET refusal: this is the incremental path, \
             where the grant comes back zero mid-read rather than at the stat",
        );
        assert_eq!(
            ctx.config_bytes_spent.get(),
            0,
            "nothing may be charged for a rejected config",
        );

        // EVERY BYTE WAS ACCOUNTED FOR WHILE IT WAS HELD, and every one was
        // returned. This is the part the old shape could not offer: it read the
        // whole grown file with `read_to_end` and only then asked the budget,
        // so between the two there were bytes in memory that the accounting
        // knew nothing about — and the ceiling the server admitted the request
        // against was the thing at stake.
        assert_eq!(
            budget.in_flight(),
            0,
            "a rejected config must leave nothing claimed",
        );
        assert_eq!(budget.committed(), 0, "and nothing committed",);

        // And the refusal must be SOFT: a config that does not fit degrades
        // resolution, it does not fail the source workload. Proven by the
        // budget still admitting a claim afterwards — a latched breach would
        // grant nothing.
        assert!(
            budget.available() > 0,
            "the budget must still be usable after a skipped config",
        );
        let mut after = crate::parser::BudgetReservation::new(Some(budget.as_ref()));
        assert!(
            after.grow_speculative(1) == 1,
            "a skipped config must not latch the budget against the source reads",
        );

        let _ = fs::remove_dir_all(&base);
    }

    /// A config that never became a config must not hold budget the next one
    /// needs.
    ///
    /// The bytes used to be committed the moment they decoded as UTF-8 — before
    /// anything parsed them — so a malformed JSON5 config was charged to the
    /// analysis for as long as it ran while `parsed_json` held nothing. The
    /// next config was then refused for capacity nobody was using.
    #[test]
    fn a_malformed_config_returns_its_bytes_to_the_next_one() {
        use std::fs;
        let base = std::env::temp_dir().join(format!(
            "muundo-cfgmalformed-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        // Two configs whose RAW sizes together exceed the budget, and either of
        // which fits alone. The first is not JSON5 at all.
        let padding = " ".repeat(600);
        let broken = format!("{{ this is not json5 at all {padding}");
        let good = format!(
            r#"{{"compilerOptions":{{"paths":{{"@app/*":["src/*"]}}}}}}{}"#,
            format_args!("\n// {padding}")
        );
        fs::write(base.join("broken.json"), &broken).unwrap();
        fs::write(base.join("tsconfig.json"), &good).unwrap();
        let root = base.canonicalize().unwrap();

        // Room for ONE of them, not both.
        let budget = (broken.len().max(good.len()) as u64) + 64;
        assert!(
            (broken.len() + good.len()) as u64 > budget,
            "the fixture must not fit both configs at once",
        );
        let ctx = limits_with(1 << 20, budget);
        let r = ImportResolver::new(
            &[],
            HashMap::new(),
            HashMap::new(),
            root.clone(),
            root.clone(),
            ctx,
        );

        // The malformed one first, so its bytes are the ones that must come
        // back before the valid one is read.
        assert!(
            r.config_json(&root.join("broken.json")).is_none(),
            "a malformed config yields nothing",
        );
        assert!(
            r.config_json(&root.join("tsconfig.json")).is_some(),
            "and the VALID config must still load — the malformed one held its \
             bytes for the rest of the analysis before, and this is what that cost",
        );

        // Exactly one failure is reported, and it names the malformed file.
        let failures = ctx.config_failures();
        assert_eq!(
            failures.len(),
            1,
            "only the malformed config failed: {failures:?}"
        );
        assert!(
            failures
                .iter()
                .any(|(path, reason)| path.ends_with("broken.json")
                    && reason.contains("malformed JSON5")),
            "the failure must name the malformed config and why: {failures:?}",
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn cancellation_stops_config_loading() {
        use std::fs;
        let base = std::env::temp_dir().join(format!(
            "muundo-cfgcancel-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        fs::write(
            base.join("tsconfig.json"),
            r#"{"compilerOptions":{"paths":{"@app/*":["src/*"]}}}"#,
        )
        .unwrap();
        let root = base.canonicalize().unwrap();

        let ctx = limits_with(1 << 20, u64::MAX);
        ctx.limits.cancel.cancel(); // cancelled BEFORE any read
        let r = ImportResolver::new(
            &[],
            HashMap::new(),
            HashMap::new(),
            root.clone(),
            root.clone(),
            ctx,
        );
        assert!(
            r.ts_config_for(&root).is_none(),
            "a cancelled analysis must not read configs",
        );
        assert_eq!(r.skipped_config_count(), 1);

        // Non-vacuity: an untripped token loads the very same config.
        let r2 = ImportResolver::new(
            &[],
            HashMap::new(),
            HashMap::new(),
            root.clone(),
            root.clone(),
            limits_with(1 << 20, u64::MAX),
        );
        assert!(r2.ts_config_for(&root).is_some());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn python_root_walk_stops_at_the_containment_boundary() {
        use std::fs;
        let base = std::env::temp_dir().join(format!(
            "muundo-pycontain-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = fs::remove_dir_all(&base);
        let proj = base.join("proj");
        fs::create_dir_all(proj.join("pkg")).unwrap();
        // Marker file ABOVE the containment boundary: the old unbounded walk
        // found it, adding `base` (outside the sandbox) as an anchor root.
        fs::write(base.join("pyproject.toml"), "[project]\nname='evil'\n").unwrap();
        let util = proj.join("pkg").join("util.py");
        let x = proj.join("x.py");
        let main = proj.join("main.py");
        fs::write(&util, "u = 1\n").unwrap();
        fs::write(&x, "x = 1\n").unwrap();
        fs::write(&main, "import pkg.util\nimport proj.x\n").unwrap();

        let file_paths = vec![
            util.to_string_lossy().to_string(),
            x.to_string_lossy().to_string(),
            main.to_string_lossy().to_string(),
        ];
        let mut lang = HashMap::new();
        for p in &file_paths {
            lang.insert(p.as_str(), Language::Python);
        }
        let root = proj.canonicalize().unwrap();
        let r = ImportResolver::new(
            &file_paths,
            lang,
            HashMap::new(),
            root.clone(),
            root,
            Box::leak(Box::new(ResolutionContext::default())),
        );

        // In-root resolution keeps working (non-vacuity).
        assert_eq!(
            r.resolve("pkg.util", &file_paths[2]),
            Some(0),
            "an in-root absolute import must still resolve",
        );
        // `proj.x` only resolves when `base` (OUTSIDE the boundary) is used as
        // an anchor — exactly what the marker-above-root walk produced. With
        // the bounded walk it must fail.
        assert_eq!(
            r.resolve("proj.x", &file_paths[2]),
            None,
            "an import anchored outside the containment root must not resolve",
        );
        // Same boundary for RELATIVE imports: enough dots to climb out of the
        // root must refuse, not anchor outside the sandbox.
        assert_eq!(
            r.resolve("..proj.x", &file_paths[2]),
            None,
            "a relative import climbing out of the root must not resolve",
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn tsconfig_discovery_stops_at_the_containment_root() {
        use std::fs;
        let base = std::env::temp_dir().join(format!(
            "muundo-tscontain-a-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = fs::remove_dir_all(&base);
        let src = base.join("proj").join("src");
        fs::create_dir_all(&src).unwrap();
        // A tsconfig OUTSIDE the containment root (which will be `proj`).
        fs::write(
            base.join("tsconfig.json"),
            r#"{"compilerOptions":{"paths":{"@evil/*":["evil/*"]}}}"#,
        )
        .unwrap();
        // No tsconfig inside `proj`.
        let root = base.join("proj").canonicalize().unwrap();
        let r = ImportResolver::new(
            &[],
            HashMap::new(),
            HashMap::new(),
            root.clone(),
            root.clone(),
            Box::leak(Box::new(ResolutionContext::default())),
        );
        let cfg = r.ts_config_for(&src.canonicalize().unwrap());
        assert!(
            cfg.is_none(),
            "a config in the PARENT of the containment root must never be reached/loaded",
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn tsconfig_extends_escaping_the_root_is_rejected() {
        use std::fs;
        let base = std::env::temp_dir().join(format!(
            "muundo-tscontain-b-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = fs::remove_dir_all(&base);
        let proj = base.join("proj");
        fs::create_dir_all(&proj).unwrap();
        // An out-of-root config whose `paths` MUST NOT be merged.
        fs::write(
            base.join("outside.json"),
            r#"{"compilerOptions":{"paths":{"@evil/*":["evil/*"]}}}"#,
        )
        .unwrap();
        // In-root config that tries to `extends` the out-of-root one via `../`.
        fs::write(
            proj.join("tsconfig.json"),
            r#"{"extends":"../outside.json"}"#,
        )
        .unwrap();
        let root = proj.canonicalize().unwrap();
        let r = ImportResolver::new(
            &[],
            HashMap::new(),
            HashMap::new(),
            root.clone(),
            root.clone(),
            Box::leak(Box::new(ResolutionContext::default())),
        );
        let cfg = r
            .ts_config_for(&root)
            .expect("the in-root config itself loads");
        assert!(
            cfg.paths.is_empty(),
            "an `extends` resolving outside the root must be rejected — its paths must not merge: {:?}",
            cfg.paths,
        );
        // The rejected out-of-root parent is now SURFACED, not silently dropped.
        assert!(
            r.ctx
                .config_failures()
                .iter()
                .any(|(_, reason)| reason.contains("out-of-root")),
            "an out-of-root `extends` must be recorded as a config failure: {:?}",
            r.ctx.config_failures(),
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn classify_extends_recognizes_windows_and_posix_paths() {
        use ExtendsKind::*;
        // Relative — POSIX and Windows separator styles.
        assert_eq!(classify_extends("./base.json"), Relative);
        assert_eq!(classify_extends("../base.json"), Relative);
        assert_eq!(classify_extends(".\\base.json"), Relative);
        assert_eq!(classify_extends("..\\base.json"), Relative);
        assert_eq!(classify_extends("sub\\base.json"), Relative); // backslash anywhere
                                                                  // Absolute — POSIX, Windows drive (both slash styles), UNC.
        assert_eq!(classify_extends("/etc/tsconfig.json"), Absolute);
        assert_eq!(classify_extends("C:\\proj\\base.json"), Absolute);
        assert_eq!(classify_extends("C:/proj/base.json"), Absolute);
        assert_eq!(classify_extends("d:base.json"), Absolute); // drive-relative
        assert_eq!(classify_extends("\\\\server\\share\\base.json"), Absolute); // UNC
                                                                                // Bare package specifiers — deliberately out of scope.
        assert_eq!(
            classify_extends("@tsconfig/node18/tsconfig.json"),
            BarePackage
        );
        assert_eq!(classify_extends("some-pkg/tsconfig.json"), BarePackage);
        assert_eq!(classify_extends("base.json"), BarePackage); // no `./` → TS treats as package
    }

    #[test]
    fn tsconfig_extends_windows_absolute_path_is_noted_not_silently_dropped() {
        use std::fs;
        let base =
            std::env::temp_dir().join(format!("muundo-tswin-{}-{}", std::process::id(), line!()));
        let _ = fs::remove_dir_all(&base);
        let proj = base.join("proj");
        fs::create_dir_all(&proj).unwrap();
        // Extends a Windows drive-qualified absolute path: unresolvable on the
        // analysis host, but it must be SURFACED — previously it was mistaken
        // for a bare package and dropped without a trace.
        fs::write(
            proj.join("tsconfig.json"),
            r#"{"extends":"C:\\proj\\base.json"}"#,
        )
        .unwrap();
        let root = proj.canonicalize().unwrap();
        let ctx = Box::leak(Box::new(ResolutionContext::default()));
        let r = ImportResolver::new(
            &[],
            HashMap::new(),
            HashMap::new(),
            root.clone(),
            root.clone(),
            ctx,
        );
        let cfg = r.ts_config_for(&root).expect("the config itself loads");
        assert!(
            cfg.paths.is_empty(),
            "the unresolvable parent contributes nothing"
        );
        assert!(
            r.ctx
                .config_failures()
                .iter()
                .any(|(_, reason)| reason.contains("extends")),
            "a path-like `extends` that cannot be applied must be recorded: {:?}",
            r.ctx.config_failures(),
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn tsconfig_extends_chain_beyond_depth_limit_is_noted() {
        use std::fs;
        let base =
            std::env::temp_dir().join(format!("muundo-tsdepth-{}-{}", std::process::id(), line!()));
        let _ = fs::remove_dir_all(&base);
        let proj = base.join("proj");
        fs::create_dir_all(&proj).unwrap();
        // A chain c0 → c1 → … longer than MAX_EXTENDS_DEPTH. The config reached
        // at the depth cap still has a (relative, valid) `extends`, so the cap
        // truncates a real chain — which must be noted, not silently dropped.
        let n = MAX_EXTENDS_DEPTH + 2;
        for i in 0..n {
            let body = if i + 1 < n {
                format!(r#"{{"extends":"./c{}.json"}}"#, i + 1)
            } else {
                "{}".to_string()
            };
            fs::write(proj.join(format!("c{i}.json")), body).unwrap();
        }
        fs::write(proj.join("tsconfig.json"), r#"{"extends":"./c0.json"}"#).unwrap();
        let root = proj.canonicalize().unwrap();
        let ctx = Box::leak(Box::new(ResolutionContext::default()));
        let r = ImportResolver::new(
            &[],
            HashMap::new(),
            HashMap::new(),
            root.clone(),
            root.clone(),
            ctx,
        );
        let _ = r.ts_config_for(&root).expect("the head config loads");
        assert!(
            r.ctx
                .config_failures()
                .iter()
                .any(|(_, reason)| reason.contains("depth limit")),
            "a chain exceeding the depth limit must record a truncation note: {:?}",
            r.ctx.config_failures(),
        );
        let _ = fs::remove_dir_all(&base);
    }

    /// A circular `extends` is broken internally — necessary — but breaking it
    /// SILENTLY produced an apparently complete report whose whole inheritance
    /// chain had been dropped. Every cycle shape must raise ONE note naming the
    /// participants, deduplicated across repeated consumers and depth variants.
    #[test]
    fn circular_extends_raises_one_note_naming_the_participants() {
        use std::fs;
        let base =
            std::env::temp_dir().join(format!("muundo-tscycle-{}-{}", std::process::id(), line!()));
        let _ = fs::remove_dir_all(&base);
        let proj = base.join("proj");
        fs::create_dir_all(proj.join("selfc")).unwrap();
        fs::create_dir_all(proj.join("multi")).unwrap();
        fs::create_dir_all(proj.join("multi").join("sub")).unwrap();

        // (a) SELF cycle: a config extending itself.
        fs::write(
            proj.join("selfc").join("tsconfig.json"),
            r#"{"extends":"./tsconfig.json"}"#,
        )
        .unwrap();
        // (b) MULTI-file cycle a → b → a, with two directories consuming it so
        //     the same cycle is hit from repeated consumers.
        fs::write(
            proj.join("multi").join("tsconfig.json"),
            r#"{"extends":"./b.json"}"#,
        )
        .unwrap();
        fs::write(
            proj.join("multi").join("b.json"),
            r#"{"extends":"./tsconfig.json"}"#,
        )
        .unwrap();

        let root = proj.canonicalize().unwrap();
        let ctx = Box::leak(Box::new(ResolutionContext::default()));
        let r = ImportResolver::new(
            &[],
            HashMap::new(),
            HashMap::new(),
            root.clone(),
            root.clone(),
            ctx,
        );

        // Self cycle.
        let _ = r.ts_config_for(&root.join("selfc"));
        let self_notes: Vec<_> = r
            .ctx
            .config_failures()
            .into_iter()
            .filter(|(_, reason)| reason.contains("circular"))
            .collect();
        assert_eq!(
            self_notes.len(),
            1,
            "a self-cycle raises exactly one note: {self_notes:?}"
        );
        assert!(
            self_notes[0].1.contains("tsconfig.json -> "),
            "the note must name the participants: {}",
            self_notes[0].1,
        );

        // Multi-file cycle, hit from REPEATED consumers (the same dir twice, and
        // a nested dir that resolves to the same nearest config).
        let _ = r.ts_config_for(&root.join("multi"));
        let _ = r.ts_config_for(&root.join("multi"));
        let _ = r.ts_config_for(&root.join("multi").join("sub"));
        let circular: Vec<_> = r
            .ctx
            .config_failures()
            .into_iter()
            .filter(|(_, reason)| reason.contains("circular"))
            .collect();
        assert_eq!(
            circular.len(),
            2,
            "one note per distinct cycle, deduplicated across consumers: {circular:?}",
        );
        let multi = circular
            .iter()
            .find(|(_, reason)| reason.contains("b.json"))
            .expect("the multi-file cycle must be reported");
        assert!(
            multi.1.contains("b.json") && multi.1.contains("tsconfig.json"),
            "both participants must be named: {}",
            multi.1,
        );
        let _ = fs::remove_dir_all(&base);
    }

    /// The cycle note must be identical whichever consumer enters the cycle
    /// first, and stable across depth variants — the note text is the dedup key.
    #[test]
    fn circular_extends_note_is_stable_across_entry_points_and_depths() {
        use std::fs;
        let base = std::env::temp_dir().join(format!(
            "muundo-tscycstab-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = fs::remove_dir_all(&base);
        let proj = base.join("proj");
        fs::create_dir_all(proj.join("a")).unwrap();
        fs::create_dir_all(proj.join("b")).unwrap();
        // a/tsconfig.json ↔ b/tsconfig.json
        fs::write(
            proj.join("a").join("tsconfig.json"),
            r#"{"extends":"../b/tsconfig.json"}"#,
        )
        .unwrap();
        fs::write(
            proj.join("b").join("tsconfig.json"),
            r#"{"extends":"../a/tsconfig.json"}"#,
        )
        .unwrap();
        let root = proj.canonicalize().unwrap();

        let run = |a_first: bool| -> Vec<(String, String)> {
            let ctx = Box::leak(Box::new(ResolutionContext::default()));
            let r = ImportResolver::new(
                &[],
                HashMap::new(),
                HashMap::new(),
                root.clone(),
                root.clone(),
                ctx,
            );
            if a_first {
                let _ = r.ts_config_for(&root.join("a"));
                let _ = r.ts_config_for(&root.join("b"));
            } else {
                let _ = r.ts_config_for(&root.join("b"));
                let _ = r.ts_config_for(&root.join("a"));
            }
            let mut notes: Vec<_> = r
                .ctx
                .config_failures()
                .into_iter()
                .filter(|(_, reason)| reason.contains("circular"))
                .collect();
            notes.sort();
            notes
        };

        let from_a = run(true);
        let from_b = run(false);
        assert!(!from_a.is_empty(), "the cycle must be reported");
        assert_eq!(
            from_a, from_b,
            "the cycle note must not depend on which consumer entered it first",
        );
    }

    /// A chain that exhausts the depth budget and whose LAST allowed config
    /// extends a PACKAGE. The depth arm used to skip packages deliberately, so
    /// this combination produced no note at all — an apparently complete report
    /// whose whole inheritance chain had been dropped.
    #[test]
    fn package_extends_reached_at_the_depth_limit_is_still_reported() {
        use std::fs;
        let base = std::env::temp_dir().join(format!(
            "muundo-tspkgdepth-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = fs::remove_dir_all(&base);
        let proj = base.join("proj");
        fs::create_dir_all(&proj).unwrap();

        // tsconfig -> c1 -> … -> c(MAX-1), and that last ALLOWED config extends
        // a package, so the package is what the depth arm sees.
        fs::write(proj.join("tsconfig.json"), r#"{"extends":"./c1.json"}"#).unwrap();
        for i in 1..MAX_EXTENDS_DEPTH {
            fs::write(
                proj.join(format!("c{i}.json")),
                format!(r#"{{"extends":"./c{}.json"}}"#, i + 1),
            )
            .unwrap();
        }
        fs::write(
            proj.join(format!("c{MAX_EXTENDS_DEPTH}.json")),
            r#"{"extends":"@tsconfig/node18/tsconfig.json"}"#,
        )
        .unwrap();

        let root = proj.canonicalize().unwrap();
        let ctx = Box::leak(Box::new(ResolutionContext::default()));
        let r = ImportResolver::new(
            &[],
            HashMap::new(),
            HashMap::new(),
            root.clone(),
            root.clone(),
            ctx,
        );
        let _ = r.ts_config_for(&root).expect("the head config loads");

        let failures = r.ctx.config_failures();
        assert!(
            !failures.is_empty(),
            "an unapplied `extends` at the depth limit must be recorded",
        );
        assert!(
            failures
                .iter()
                .any(|(_, reason)| reason.contains("package specifier")),
            "the PACKAGE-specific message must be used for a package parent: {failures:?}",
        );
        let _ = fs::remove_dir_all(&base);
    }

    /// A config reachable BOTH as a nearest config (full extends budget) and as
    /// the last hop of a chain that exhausts the depth cap (truncated) must
    /// resolve identically no matter which consumer got there first. Caching the
    /// MERGED result by path alone froze whichever ran first, so the aliases and
    /// the partial-analysis notes depended on resolution ORDER.
    #[test]
    fn shared_config_resolves_identically_whichever_consumer_reaches_it_first() {
        use std::fs;
        let base =
            std::env::temp_dir().join(format!("muundo-tsorder-{}-{}", std::process::id(), line!()));
        let _ = fs::remove_dir_all(&base);
        let proj = base.join("proj");
        fs::create_dir_all(proj.join("shared")).unwrap();
        fs::create_dir_all(proj.join("deep")).unwrap();

        // The shared config carries NO `paths` of its own and inherits them from
        // its `extends` parent — TypeScript's `paths` is replace-not-merge, so
        // inheriting is the only way the parent's aliases are observable. If its
        // chain is truncated, the alias simply disappears.
        fs::write(
            proj.join("shared").join("base.json"),
            r#"{"compilerOptions":{"paths":{"@base/*":["base/*"]}}}"#,
        )
        .unwrap();
        fs::write(
            proj.join("shared").join("tsconfig.json"),
            r#"{"extends":"./base.json"}"#,
        )
        .unwrap();
        // …and it is ALSO the last hop of a chain long enough to land it exactly
        // at the depth cap: deep/tsconfig is hop 0, d1..d7 are hops 1..7, and the
        // shared config is hop 8 — where its own `extends` must be truncated.
        fs::write(
            proj.join("deep").join("tsconfig.json"),
            r#"{"extends":"./d1.json"}"#,
        )
        .unwrap();
        for i in 1..MAX_EXTENDS_DEPTH - 1 {
            fs::write(
                proj.join("deep").join(format!("d{i}.json")),
                format!(r#"{{"extends":"./d{}.json"}}"#, i + 1),
            )
            .unwrap();
        }
        fs::write(
            proj.join("deep")
                .join(format!("d{}.json", MAX_EXTENDS_DEPTH - 1)),
            r#"{"extends":"../shared/tsconfig.json"}"#,
        )
        .unwrap();

        let root = proj.canonicalize().unwrap();
        // Resolve in both orders against FRESH contexts, then compare what the
        // SHARED config yields as a nearest config, and the notes raised.
        let run = |shared_first: bool| -> (Vec<String>, Vec<(String, String)>) {
            let ctx = Box::leak(Box::new(ResolutionContext::default()));
            let r = ImportResolver::new(
                &[],
                HashMap::new(),
                HashMap::new(),
                root.clone(),
                root.clone(),
                ctx,
            );
            let shared_dir = root.join("shared");
            let deep_dir = root.join("deep");
            if shared_first {
                let _ = r.ts_config_for(&shared_dir);
                let _ = r.ts_config_for(&deep_dir);
            } else {
                let _ = r.ts_config_for(&deep_dir);
                let _ = r.ts_config_for(&shared_dir);
            }
            let cfg = r.ts_config_for(&shared_dir).expect("shared config loads");
            let mut aliases: Vec<String> = cfg.paths.iter().map(|(k, _, _)| k.clone()).collect();
            aliases.sort();
            let mut notes = r.ctx.config_failures();
            notes.sort();
            (aliases, notes)
        };

        let (aliases_shared_first, notes_shared_first) = run(true);
        let (aliases_deep_first, notes_deep_first) = run(false);

        assert!(
            aliases_shared_first.iter().any(|a| a.starts_with("@base")),
            "as a NEAREST config the shared config keeps its own `extends` parent: {aliases_shared_first:?}",
        );
        assert_eq!(
            aliases_shared_first, aliases_deep_first,
            "a shared config's aliases must not depend on which consumer resolved it first",
        );
        assert_eq!(
            notes_shared_first, notes_deep_first,
            "partial-analysis notes must not depend on resolution order",
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn tsconfig_shared_by_many_dirs_is_parsed_once() {
        use std::fs;
        let base =
            std::env::temp_dir().join(format!("muundo-tscache-{}-{}", std::process::id(), line!()));
        let _ = fs::remove_dir_all(&base);
        let proj = base.join("proj");
        // One shared root config + several sibling/nested source directories.
        fs::create_dir_all(proj.join("a").join("x")).unwrap();
        fs::create_dir_all(proj.join("b").join("y")).unwrap();
        fs::create_dir_all(proj.join("c")).unwrap();
        fs::write(
            proj.join("tsconfig.json"),
            r#"{"compilerOptions":{"paths":{"@app/*":["src/*"]}}}"#,
        )
        .unwrap();
        let root = proj.canonicalize().unwrap();
        let r = ImportResolver::new(
            &[],
            HashMap::new(),
            HashMap::new(),
            root.clone(),
            root.clone(),
            Box::leak(Box::new(ResolutionContext::default())),
        );

        let dirs = [
            proj.join("a"),
            proj.join("b"),
            proj.join("a").join("x"),
            proj.join("b").join("y"),
            proj.join("c"),
        ];
        for d in &dirs {
            let cfg = r.ts_config_for(&d.canonicalize().unwrap());
            assert!(
                cfg.is_some(),
                "every dir resolves to the shared root config"
            );
        }

        // The shared config was READ + PARSED exactly once (the JSON cache is
        // keyed by canonical path, independent of extends depth), not re-parsed
        // per source directory — so the config-byte budget is charged once.
        assert_eq!(
            r.ctx.parsed_json.borrow().len(),
            1,
            "the shared config must be read+parsed once across all directories",
        );
        // Every visited directory memoized its nearest-config result.
        assert!(
            r.ctx.nearest_config.borrow().len() >= dirs.len(),
            "each visited directory must be memoized",
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn tsconfig_extends_inside_the_root_still_works() {
        use std::fs;
        let base = std::env::temp_dir().join(format!(
            "muundo-tscontain-c-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = fs::remove_dir_all(&base);
        let proj = base.join("proj");
        fs::create_dir_all(&proj).unwrap();
        // A legitimate in-root base config + a child extending it.
        fs::write(
            proj.join("base.json"),
            r#"{"compilerOptions":{"paths":{"@app/*":["src/*"]}}}"#,
        )
        .unwrap();
        fs::write(proj.join("tsconfig.json"), r#"{"extends":"./base.json"}"#).unwrap();
        let root = proj.canonicalize().unwrap();
        let r = ImportResolver::new(
            &[],
            HashMap::new(),
            HashMap::new(),
            root.clone(),
            root.clone(),
            Box::leak(Box::new(ResolutionContext::default())),
        );
        let cfg = r.ts_config_for(&root).expect("config loads");
        assert!(
            cfg.paths.iter().any(|(k, _, _)| k == "@app/*"),
            "an in-root `extends` must still be followed and its paths merged: {:?}",
            cfg.paths,
        );
        let _ = fs::remove_dir_all(&base);
    }
    use std::fs;
    use std::io::Write;

    fn make_resolver<'a>(
        file_paths: &'a [String],
        sources: &'a [(String, String, Language)],
    ) -> ImportResolver<'a> {
        let mut lang = HashMap::new();
        let mut src = HashMap::new();
        for (path, body, l) in sources {
            lang.insert(path.as_str(), *l);
            src.insert(path.as_str(), body.as_str());
        }
        // Permissive root for resolver unit tests that don't exercise tsconfig
        // containment (the dedicated containment tests pass a real root).
        //
        // It must be the FILESYSTEM ROOT OF THE PATHS UNDER TEST, not the
        // literal "/". python_roots() stops the moment a directory does not
        // start_with the containment root, and on Windows `C:\Users\...` does
        // not start with `/` — the components differ. So the root list came back
        // EMPTY and every Python/TypeScript resolution returned None: thirteen
        // tests, one Unix-only assumption in a helper.
        let permissive_root = file_paths
            .first()
            .map(Path::new)
            .and_then(|p| p.ancestors().last())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("/"));
        ImportResolver::new(
            file_paths,
            lang,
            src,
            permissive_root.clone(),
            permissive_root,
            Box::leak(Box::new(ResolutionContext::default())),
        )
    }

    #[test]
    fn ends_with_on_segment_boundary_rejects_mid_segment() {
        // The bug: `.../oauth.rs` must NOT be matched by needle `auth.rs`.
        assert!(!ends_with_on_segment_boundary(
            "/repo/src/oauth.rs",
            "auth.rs"
        ));
        // Real segment boundaries still match, both directions + bare name.
        assert!(ends_with_on_segment_boundary(
            "/repo/src/auth.rs",
            "auth.rs"
        ));
        assert!(ends_with_on_segment_boundary("src/auth.rs", "src/auth.rs"));
        assert!(ends_with_on_segment_boundary("auth.rs", "auth.rs"));
        assert!(ends_with_on_segment_boundary("a\\b\\auth.rs", "auth.rs"));
        // Empty needle never matches.
        assert!(!ends_with_on_segment_boundary("/x/auth.rs", ""));
    }

    #[test]
    fn case_folded_stem_index_is_built_only_when_requested() {
        let files = vec!["a/Auth.cpy".to_string(), "b/auth.cpy".to_string()];
        let indexes = FileIndexes::build(&files, Path::new("."));
        assert_eq!(indexes.generic_candidates("Auth", false), Some(&[0][..]));
        assert!(indexes.generic_by_folded_last_seg.get().is_none());

        let mut folded = indexes.generic_candidates("AUTH", true).unwrap().to_vec();
        folded.sort_unstable();
        assert_eq!(folded, [0, 1]);
        assert!(indexes.generic_by_folded_last_seg.get().is_some());
        assert_eq!(indexes.generic_candidates("Auth", false), Some(&[0][..]));
    }

    #[test]
    fn is_segment_suffix_recognizes_backslash_boundaries() {
        // A stem carrying unconverted Windows separators still segments correctly.
        assert!(is_segment_suffix("a\\b\\auth", "auth"));
        assert!(is_segment_suffix("a\\b\\auth", "auth")); // bare terminal segment
                                                          // Mid-segment must still be rejected (oauth ≠ auth).
        assert!(!is_segment_suffix("a\\oauth", "auth"));
        assert!(is_segment_suffix("auth", "auth")); // whole-stem match
    }

    #[test]
    fn generic_resolution_handles_windows_backslash_paths() {
        // File paths arrive with Windows separators. Stems are normalized to '/'
        // internally, so generic resolution (last-segment bucket + suffix match)
        // must work identically to forward-slash inputs — on ANY host OS.
        let file_paths = vec![
            "src\\middleware\\auth.ts".to_string(),
            "src\\routes\\admin.ts".to_string(),
            "src\\middleware\\oauth.ts".to_string(), // decoy: must NOT match "auth"
        ];
        let sources: Vec<(String, String, Language)> = Vec::new();
        let r = make_resolver(&file_paths, &sources);
        // A multi-segment import resolves to the right Windows-pathed file.
        assert_eq!(r.resolve_generic("middleware/auth"), Some(0));
        // A bare terminal segment resolves (unique) and does NOT hit `oauth`.
        assert_eq!(r.resolve_generic("auth"), Some(0));
        // `oauth` resolves to its own file, proving no mid-segment cross-match.
        assert_eq!(r.resolve_generic("oauth"), Some(2));
        // A non-existent segment resolves to nothing.
        assert_eq!(r.resolve_generic("nonexistent"), None);
    }

    #[test]
    fn trailing_match_scores() {
        let a = vec!["src", "auth", "mod"];
        let b = vec!["auth", "mod"];
        assert_eq!(trailing_match(&a, &b), 2);
        let c = vec!["mod"];
        assert_eq!(trailing_match(&a, &c), 1);
        let d = vec!["other"];
        assert_eq!(trailing_match(&a, &d), 0);
    }

    #[test]
    fn is_segment_suffix_matches_trailing_match_oracle() {
        // Pin the allocation-free suffix test against the segment-based oracle:
        // for every (stem, target), is_segment_suffix ⇔ trailing_match > 0.
        let stems = ["src/auth/mod", "a/oauth", "auth", "x/y/auth/mod", "pkg/req"];
        let targets = [
            "auth",
            "auth/mod",
            "mod",
            "oauth",
            "req",
            "x/y/auth/mod",
            "",
        ];
        for stem in stems {
            for target in targets {
                let stem_segs: Vec<&str> = stem.split('/').filter(|s| !s.is_empty()).collect();
                let t_segs: Vec<&str> = target.split('/').filter(|s| !s.is_empty()).collect();
                let oracle = !t_segs.is_empty() && trailing_match(&stem_segs, &t_segs) > 0;
                assert_eq!(
                    is_segment_suffix(stem, target),
                    oracle,
                    "stem={stem:?} target={target:?}",
                );
            }
        }
    }

    #[test]
    fn alias_match_mid_star() {
        // `*` anywhere in the key: prefix + suffix around the placeholder.
        assert_eq!(
            match_alias("lib/*/internal", "lib/auth/internal"),
            Some("auth".to_string())
        );
        assert_eq!(match_alias("pre*suf", "preXYZsuf"), Some("XYZ".to_string()));
        // Must match both ends.
        assert_eq!(match_alias("lib/*/internal", "lib/auth/public"), None);
        assert_eq!(match_alias("pre*suf", "preXYZ"), None);
        // Trailing `*` and exact literal still behave.
        assert_eq!(match_alias("@app/*", "@app/auth"), Some("auth".to_string()));
        assert_eq!(match_alias("@app/auth", "@app/auth"), Some(String::new()));
    }

    #[test]
    fn tsconfig_mid_star_paths_key_resolves() {
        // A `paths` key with an interior `*` must resolve like tsc.
        let tmp = tempdir();
        let root = tmp.path();
        fs::create_dir_all(root.join("packages/auth/src")).unwrap();
        fs::write(
            root.join("tsconfig.json"),
            r#"{"compilerOptions":{"baseUrl":".","paths":{"@pkg/*/src":["packages/*/src"]}}}"#,
        )
        .unwrap();
        let target = root.join("packages/auth/src.ts");
        fs::write(&target, "").unwrap();
        let caller = root.join("app.ts");
        fs::write(&caller, "").unwrap();
        let file_paths = vec![
            target.to_string_lossy().to_string(),
            caller.to_string_lossy().to_string(),
        ];
        let sources: Vec<(String, String, Language)> = file_paths
            .iter()
            .map(|p| (p.clone(), String::new(), Language::TypeScript))
            .collect();
        let r = make_resolver(&file_paths, &sources);
        assert_eq!(
            r.resolve("@pkg/auth/src", &file_paths[1]),
            Some(0),
            "an interior-`*` paths key must resolve",
        );
    }

    #[test]
    fn alias_match_star() {
        assert_eq!(match_alias("@app/*", "@app/auth"), Some("auth".to_string()));
        assert_eq!(
            match_alias("@app/*", "@app/foo/bar"),
            Some("foo/bar".to_string())
        );
        assert_eq!(match_alias("@app/auth", "@app/auth"), Some("".to_string()));
        assert_eq!(match_alias("@app/*", "other"), None);
    }

    #[test]
    fn ts_alias_resolution_e2e() {
        let tmp = tempdir();
        let root = tmp.path();
        fs::create_dir_all(root.join("src")).unwrap();
        // Write tsconfig.json with comments + trailing comma (json5 territory).
        let tsconfig = r#"{
            // compiler options
            "compilerOptions": {
                "baseUrl": ".",
                "paths": {
                    "@app/*": ["src/*"],
                },
            },
        }"#;
        fs::write(root.join("tsconfig.json"), tsconfig).unwrap();
        let auth_path = root.join("src/auth.ts");
        fs::write(&auth_path, "export const x = 1;").unwrap();
        let caller_path = root.join("src/caller.ts");
        fs::write(&caller_path, "import { x } from '@app/auth';").unwrap();

        let file_paths = vec![
            auth_path.to_string_lossy().to_string(),
            caller_path.to_string_lossy().to_string(),
        ];
        let sources: Vec<(String, String, Language)> = vec![
            (file_paths[0].clone(), String::new(), Language::TypeScript),
            (file_paths[1].clone(), String::new(), Language::TypeScript),
        ];
        let r = make_resolver(&file_paths, &sources);
        let idx = r
            .resolve("@app/auth", &file_paths[1])
            .expect("alias resolves");
        assert_eq!(idx, 0);
    }

    #[test]
    fn inherited_paths_keep_the_parent_anchor_when_child_overrides_base_url() {
        // Parent declares `paths` anchored at ITS baseUrl (base/pkgs). Child
        // overrides ONLY baseUrl (to its own src). The inherited alias must
        // still resolve under the PARENT anchor — re-anchoring on the child's
        // baseUrl was the bug.
        let tmp = tempdir();
        let root = tmp.path();
        fs::create_dir_all(root.join("base/pkgs/auth")).unwrap();
        fs::create_dir_all(root.join("app/src")).unwrap();
        // Parent: baseUrl=./pkgs, paths @lib/* -> [*].
        fs::write(
            root.join("base/tsconfig.base.json"),
            r#"{"compilerOptions":{"baseUrl":"./pkgs","paths":{"@lib/*":["*"]}}}"#,
        )
        .unwrap();
        // Child: extends parent, overrides baseUrl ONLY (no own paths).
        fs::write(
            root.join("app/tsconfig.json"),
            r#"{"extends":"../base/tsconfig.base.json","compilerOptions":{"baseUrl":"./src"}}"#,
        )
        .unwrap();
        // The real target lives under the PARENT anchor.
        let auth = root.join("base/pkgs/auth/index.ts");
        fs::write(&auth, "").unwrap();
        // A decoy at the CHILD anchor: if resolution wrongly re-anchored on
        // the child baseUrl, it would bind here instead.
        fs::create_dir_all(root.join("app/src/auth")).unwrap();
        let decoy = root.join("app/src/auth/index.ts");
        fs::write(&decoy, "").unwrap();
        let caller = root.join("app/src/caller.ts");
        fs::write(&caller, "").unwrap();

        let file_paths = vec![
            auth.to_string_lossy().to_string(),
            decoy.to_string_lossy().to_string(),
            caller.to_string_lossy().to_string(),
        ];
        let sources: Vec<(String, String, Language)> = file_paths
            .iter()
            .map(|p| (p.clone(), String::new(), Language::TypeScript))
            .collect();
        let r = make_resolver(&file_paths, &sources);
        let idx = r
            .resolve("@lib/auth", &file_paths[2])
            .expect("inherited alias resolves");
        assert_eq!(
            idx, 0,
            "inherited @lib/* must resolve under the PARENT anchor (base/pkgs), not the child baseUrl",
        );
    }

    #[test]
    fn nested_extends_each_paths_mapping_keeps_its_own_anchor() {
        // grandparent (paths @g/* anchored at gp/glib) <- parent (paths
        // @p/* anchored at p/plib, own baseUrl) <- child (only overrides
        // baseUrl). A parent's OWN paths override the grandparent's, so only
        // @p/* survives — and it must anchor at the PARENT's baseUrl, never
        // the child's.
        let tmp = tempdir();
        let root = tmp.path();
        fs::create_dir_all(root.join("gp/glib")).unwrap();
        fs::create_dir_all(root.join("p/plib/mod")).unwrap();
        fs::create_dir_all(root.join("c/src/mod")).unwrap();
        fs::write(
            root.join("gp/tsconfig.gp.json"),
            r#"{"compilerOptions":{"baseUrl":"./glib","paths":{"@g/*":["*"]}}}"#,
        )
        .unwrap();
        fs::write(
            root.join("p/tsconfig.p.json"),
            r#"{"extends":"../gp/tsconfig.gp.json","compilerOptions":{"baseUrl":"./plib","paths":{"@p/*":["*"]}}}"#,
        )
        .unwrap();
        fs::write(
            root.join("c/tsconfig.json"),
            r#"{"extends":"../p/tsconfig.p.json","compilerOptions":{"baseUrl":"./src"}}"#,
        )
        .unwrap();
        let target = root.join("p/plib/mod/index.ts");
        fs::write(&target, "").unwrap();
        // decoy under the child baseUrl
        let decoy = root.join("c/src/mod/index.ts");
        fs::write(&decoy, "").unwrap();
        let caller = root.join("c/src/caller.ts");
        fs::write(&caller, "").unwrap();

        let file_paths = vec![
            target.to_string_lossy().to_string(),
            decoy.to_string_lossy().to_string(),
            caller.to_string_lossy().to_string(),
        ];
        let sources: Vec<(String, String, Language)> = file_paths
            .iter()
            .map(|p| (p.clone(), String::new(), Language::TypeScript))
            .collect();
        let r = make_resolver(&file_paths, &sources);
        assert_eq!(
            r.resolve("@p/mod", &file_paths[2]),
            Some(0),
            "@p/mod must anchor at the parent baseUrl (p/plib), not the child (c/src)",
        );
        // The grandparent alias was fully overridden by the parent's paths.
        assert!(
            r.resolve("@g/mod", &file_paths[2]).is_none(),
            "@g/* was overridden by the parent's own paths and must not resolve",
        );
    }

    #[test]
    fn ts_extends_inherits_paths_from_base() {
        // Child tsconfig extends a base that declares `paths`. Child omits
        // paths → should inherit parent's aliases.
        let tmp = tempdir();
        let root = tmp.path();
        fs::create_dir_all(root.join("base")).unwrap();
        fs::create_dir_all(root.join("app/src")).unwrap();
        fs::write(
            root.join("base/tsconfig.base.json"),
            r#"{"compilerOptions":{"baseUrl":"../app","paths":{"@app/*":["src/*"]}}}"#,
        )
        .unwrap();
        fs::write(
            root.join("app/tsconfig.json"),
            r#"{"extends":"../base/tsconfig.base.json","compilerOptions":{"strict":true}}"#,
        )
        .unwrap();
        let auth_path = root.join("app/src/auth.ts");
        fs::write(&auth_path, "").unwrap();
        let caller_path = root.join("app/src/caller.ts");
        fs::write(&caller_path, "").unwrap();

        let file_paths = vec![
            auth_path.to_string_lossy().to_string(),
            caller_path.to_string_lossy().to_string(),
        ];
        let sources: Vec<(String, String, Language)> = vec![
            (file_paths[0].clone(), String::new(), Language::TypeScript),
            (file_paths[1].clone(), String::new(), Language::TypeScript),
        ];
        let r = make_resolver(&file_paths, &sources);
        let idx = r
            .resolve("@app/auth", &file_paths[1])
            .expect("alias inherited from extended base should resolve");
        assert_eq!(idx, 0);
    }

    /// The WINNING pattern's target does not exist, a LESS specific pattern's
    /// does. tsc tries only the winner's substitutions and then gives up — it
    /// never falls back to another `paths` entry. Emitting every matching
    /// pattern's candidates made the resolver pick the less-specific file,
    /// fabricating a dependency edge the compiler would not produce.
    #[test]
    fn tsconfig_paths_never_fall_back_to_a_less_specific_pattern() {
        let tmp = tempdir();
        let root = tmp.path();
        fs::create_dir_all(root.join("generic")).unwrap();
        fs::create_dir_all(root.join("special")).unwrap();
        fs::write(
            root.join("tsconfig.json"),
            r#"{"compilerOptions":{"baseUrl":".","paths":{"@app/*":["generic/*"],"@app/auth":["special/auth"]}}}"#,
        )
        .unwrap();
        // The EXACT winner `@app/auth` -> special/auth.ts is MISSING…
        let generic = root.join("generic/auth.ts");
        fs::write(&generic, "").unwrap(); // …but the wildcard's target exists.
        let caller = root.join("app.ts");
        fs::write(&caller, "").unwrap();
        let file_paths = vec![
            generic.to_string_lossy().to_string(),
            caller.to_string_lossy().to_string(),
        ];
        let sources: Vec<(String, String, Language)> = file_paths
            .iter()
            .map(|p| (p.clone(), String::new(), Language::TypeScript))
            .collect();
        let r = make_resolver(&file_paths, &sources);
        assert_eq!(
            r.resolve("@app/auth", &file_paths[1]),
            None,
            "the exact pattern wins and its target is absent, so resolution must \
             FAIL — never fall through to the wildcard's generic/auth.ts",
        );

        // Same for the longest-prefix rule among wildcards.
        let tmp2 = tempdir();
        let root2 = tmp2.path();
        fs::create_dir_all(root2.join("wide")).unwrap();
        fs::write(
            root2.join("tsconfig.json"),
            r#"{"compilerOptions":{"baseUrl":".","paths":{"@app/*":["wide/*"],"@app/sub/*":["narrow/*"]}}}"#,
        )
        .unwrap();
        // `@app/sub/*` wins for `@app/sub/x`; narrow/x.ts is MISSING.
        let wide = root2.join("wide/sub/x.ts");
        fs::create_dir_all(wide.parent().unwrap()).unwrap();
        fs::write(&wide, "").unwrap();
        let caller2 = root2.join("app.ts");
        fs::write(&caller2, "").unwrap();
        let fp2 = vec![
            wide.to_string_lossy().to_string(),
            caller2.to_string_lossy().to_string(),
        ];
        let src2: Vec<(String, String, Language)> = fp2
            .iter()
            .map(|p| (p.clone(), String::new(), Language::TypeScript))
            .collect();
        let r2 = make_resolver(&fp2, &src2);
        assert_eq!(
            r2.resolve("@app/sub/x", &fp2[1]),
            None,
            "the longer-prefix pattern wins and its target is absent, so \
             resolution must FAIL — never fall through to @app/*",
        );
    }

    #[test]
    fn tsconfig_paths_pick_the_most_specific_pattern_not_alphabetical() {
        // Two matching patterns for `@app/auth`: the wildcard `@app/*` and the
        // exact `@app/auth`. TypeScript picks the EXACT one; the old code
        // tried them in BTreeMap (alphabetical) order — `@app/*` (`*`=0x2A)
        // sorts before `@app/auth` — so the LESS specific won.
        let tmp = tempdir();
        let root = tmp.path();
        fs::create_dir_all(root.join("generic")).unwrap();
        fs::create_dir_all(root.join("special")).unwrap();
        fs::write(
            root.join("tsconfig.json"),
            r#"{"compilerOptions":{"baseUrl":".","paths":{"@app/*":["generic/*"],"@app/auth":["special/auth"]}}}"#,
        )
        .unwrap();
        let generic = root.join("generic/auth.ts");
        let special = root.join("special/auth.ts");
        fs::write(&generic, "").unwrap();
        fs::write(&special, "").unwrap();
        let caller = root.join("app.ts");
        fs::write(&caller, "").unwrap();
        let file_paths = vec![
            generic.to_string_lossy().to_string(),
            special.to_string_lossy().to_string(),
            caller.to_string_lossy().to_string(),
        ];
        let sources: Vec<(String, String, Language)> = file_paths
            .iter()
            .map(|p| (p.clone(), String::new(), Language::TypeScript))
            .collect();
        let r = make_resolver(&file_paths, &sources);
        assert_eq!(
            r.resolve("@app/auth", &file_paths[2]),
            Some(1),
            "the EXACT pattern @app/auth must win over the wildcard @app/*",
        );

        // Longest-prefix variant: `@app/sub/*` beats `@app/*` for `@app/sub/x`.
        fs::create_dir_all(root.join("a/sub")).unwrap();
        fs::create_dir_all(root.join("b")).unwrap();
        fs::write(
            root.join("tsconfig.json"),
            r#"{"compilerOptions":{"baseUrl":".","paths":{"@app/*":["a/*"],"@app/sub/*":["b/*"]}}}"#,
        )
        .unwrap();
        let a_sub_x = root.join("a/sub/x.ts");
        let b_x = root.join("b/x.ts");
        fs::write(&a_sub_x, "").unwrap();
        fs::write(&b_x, "").unwrap();
        let file_paths2 = vec![
            a_sub_x.to_string_lossy().to_string(),
            b_x.to_string_lossy().to_string(),
            caller.to_string_lossy().to_string(),
        ];
        let sources2: Vec<(String, String, Language)> = file_paths2
            .iter()
            .map(|p| (p.clone(), String::new(), Language::TypeScript))
            .collect();
        let r2 = make_resolver(&file_paths2, &sources2);
        assert_eq!(
            r2.resolve("@app/sub/x", &file_paths2[2]),
            Some(1),
            "the longer prefix @app/sub/* must win over @app/*",
        );
    }

    #[test]
    fn ts_extends_child_overrides_paths() {
        // Child extends base but declares its OWN paths → child wins (TS spec).
        let tmp = tempdir();
        let root = tmp.path();
        fs::create_dir_all(root.join("base")).unwrap();
        fs::create_dir_all(root.join("app/src")).unwrap();
        fs::write(
            root.join("base/tsconfig.base.json"),
            r#"{"compilerOptions":{"baseUrl":"../app","paths":{"@old/*":["old/*"]}}}"#,
        )
        .unwrap();
        fs::write(
            root.join("app/tsconfig.json"),
            r#"{"extends":"../base/tsconfig.base.json","compilerOptions":{"baseUrl":".","paths":{"@app/*":["src/*"]}}}"#,
        )
        .unwrap();
        let auth_path = root.join("app/src/auth.ts");
        fs::write(&auth_path, "").unwrap();
        let caller_path = root.join("app/src/caller.ts");
        fs::write(&caller_path, "").unwrap();

        let file_paths = vec![
            auth_path.to_string_lossy().to_string(),
            caller_path.to_string_lossy().to_string(),
        ];
        let sources: Vec<(String, String, Language)> = vec![
            (file_paths[0].clone(), String::new(), Language::TypeScript),
            (file_paths[1].clone(), String::new(), Language::TypeScript),
        ];
        let r = make_resolver(&file_paths, &sources);
        // Child's alias works.
        assert!(r.resolve("@app/auth", &file_paths[1]).is_some());
        // Parent's alias no longer works (overridden).
        assert!(r.resolve("@old/auth", &file_paths[1]).is_none());
    }

    #[test]
    fn ts_directory_index_fallback() {
        let tmp = tempdir();
        let root = tmp.path();
        fs::create_dir_all(root.join("src/authmod")).unwrap();
        fs::write(root.join("tsconfig.json"), r#"{"compilerOptions":{}}"#).unwrap();
        let idx_path = root.join("src/authmod/index.ts");
        fs::write(&idx_path, "").unwrap();
        let caller_path = root.join("src/caller.ts");
        fs::write(&caller_path, "").unwrap();

        let file_paths = vec![
            idx_path.to_string_lossy().to_string(),
            caller_path.to_string_lossy().to_string(),
        ];
        let sources: Vec<(String, String, Language)> = vec![
            (file_paths[0].clone(), String::new(), Language::TypeScript),
            (file_paths[1].clone(), String::new(), Language::TypeScript),
        ];
        let r = make_resolver(&file_paths, &sources);
        let idx = r
            .resolve("./authmod", &file_paths[1])
            .expect("directory resolves to index.ts");
        assert_eq!(idx, 0);
    }

    #[test]
    fn python_regular_package_resolution() {
        let tmp = tempdir();
        let root = tmp.path();
        fs::create_dir_all(root.join("pkg")).unwrap();
        fs::write(root.join("pyproject.toml"), "[project]\nname = 'x'\n").unwrap();
        let init_path = root.join("pkg/__init__.py");
        fs::write(&init_path, "from .submod import bar\n").unwrap();
        let sub_path = root.join("pkg/submod.py");
        fs::write(&sub_path, "bar = 1\n").unwrap();
        let caller = root.join("caller.py");
        fs::write(&caller, "from pkg.submod import bar\n").unwrap();

        let file_paths = vec![
            init_path.to_string_lossy().to_string(),
            sub_path.to_string_lossy().to_string(),
            caller.to_string_lossy().to_string(),
        ];
        let sources: Vec<(String, String, Language)> = file_paths
            .iter()
            .map(|p| (p.clone(), String::new(), Language::Python))
            .collect();
        let r = make_resolver(&file_paths, &sources);
        // Direct dotted resolution
        let idx = r
            .resolve("pkg.submod", &file_paths[2])
            .expect("resolves submod");
        assert_eq!(idx, 1);
        // `pkg` alone resolves to __init__.py
        let idx2 = r
            .resolve("pkg", &file_paths[2])
            .expect("resolves package to __init__");
        assert_eq!(idx2, 0);
    }

    #[test]
    fn a_java_wildcard_import_names_its_package() {
        let tmp = tempdir();
        let pkg = tmp.path().join("src/com/lib/store");
        fs::create_dir_all(&pkg).unwrap();
        let book = pkg.join("BookStore.java");
        let audit = pkg.join("Audit.java");
        fs::write(&book, "package com.lib.store; public class BookStore {}\n").unwrap();
        fs::write(&audit, "package com.lib.store; public class Audit {}\n").unwrap();
        let caller = tmp.path().join("src/com/lib/web/Page.java");
        fs::create_dir_all(caller.parent().unwrap()).unwrap();
        fs::write(&caller, "package com.lib.web; import com.lib.store.*;\n").unwrap();
        let file_paths = vec![
            book.to_string_lossy().to_string(),
            audit.to_string_lossy().to_string(),
            caller.to_string_lossy().to_string(),
        ];
        let sources: Vec<(String, String, Language)> = file_paths
            .iter()
            .map(|p| (p.clone(), String::new(), Language::Java))
            .collect();
        let r = make_resolver(&file_paths, &sources);
        // `Audit` sorts before `BookStore`: the package's first file.
        assert_eq!(r.resolve("com.lib.store", &file_paths[2]), Some(1));
        assert_eq!(r.resolve("org.junit", &file_paths[2]), None);
    }

    #[test]
    fn a_project_marker_inside_a_package_keeps_the_package_root() {
        // acme's shape: `src/acme/features/lead_capture/pyproject.toml`,
        // and in it `from acme.saas.rate_limiting import …`.
        let tmp = tempdir();
        let src = tmp.path().join("src");
        let feature = src.join("acme/features/lead_capture");
        fs::create_dir_all(&feature).unwrap();
        fs::create_dir_all(src.join("acme/saas")).unwrap();
        for dir in [
            "acme",
            "acme/features",
            "acme/features/lead_capture",
            "acme/saas",
        ] {
            fs::write(src.join(dir).join("__init__.py"), "").unwrap();
        }
        fs::write(feature.join("pyproject.toml"), "[project]\nname = 'f'\n").unwrap();
        let limiter = src.join("acme/saas/rate_limiting.py");
        fs::write(&limiter, "def limit(): pass\n").unwrap();
        let caller = feature.join("api.py");
        fs::write(&caller, "from acme.saas.rate_limiting import limit\n").unwrap();

        let file_paths = vec![
            limiter.to_string_lossy().to_string(),
            caller.to_string_lossy().to_string(),
        ];
        let sources: Vec<(String, String, Language)> = file_paths
            .iter()
            .map(|p| (p.clone(), String::new(), Language::Python))
            .collect();
        let r = make_resolver(&file_paths, &sources);
        assert_eq!(
            r.resolve("acme.saas.rate_limiting", &file_paths[1]),
            Some(0)
        );
    }

    #[test]
    fn python_relative_import_levels_anchor_at_the_right_package() {
        // `foo.py` exists in BOTH the current package (pkg/sub) and the parent
        // (pkg). `.foo` must resolve to the current one, `..foo` to the parent
        // one. The old code dropped the leading dots, so both resolved to the
        // same (wrong) module.
        let tmp = tempdir();
        let root = tmp.path();
        fs::create_dir_all(root.join("pkg/sub")).unwrap();
        fs::write(root.join("pyproject.toml"), "[project]\nname = 'x'\n").unwrap();
        let sub_foo = root.join("pkg/sub/foo.py");
        let pkg_foo = root.join("pkg/foo.py");
        let mod_py = root.join("pkg/sub/mod.py");
        fs::write(&sub_foo, "x = 1\n").unwrap();
        fs::write(&pkg_foo, "x = 1\n").unwrap();
        fs::write(&mod_py, "x = 1\n").unwrap();
        fs::write(root.join("pkg/__init__.py"), "").unwrap();
        fs::write(root.join("pkg/sub/__init__.py"), "").unwrap();

        let file_paths = vec![
            sub_foo.to_string_lossy().to_string(), // 0 — current-package foo
            pkg_foo.to_string_lossy().to_string(), // 1 — parent-package foo
            mod_py.to_string_lossy().to_string(),  // 2 — the importing module
        ];
        let sources: Vec<(String, String, Language)> = file_paths
            .iter()
            .map(|p| (p.clone(), String::new(), Language::Python))
            .collect();
        let r = make_resolver(&file_paths, &sources);

        // `.foo` (level 1) → current package's foo (pkg/sub/foo.py).
        assert_eq!(
            r.resolve(".foo", &file_paths[2]),
            Some(0),
            ".foo must be current-package"
        );
        // `..foo` (level 2) → parent package's foo (pkg/foo.py). Fails under the
        // old dot-dropping code (which returned the current-package foo).
        assert_eq!(
            r.resolve("..foo", &file_paths[2]),
            Some(1),
            "..foo must be parent-package"
        );
    }

    #[test]
    fn python_namespace_package_pep420() {
        let tmp = tempdir();
        let root = tmp.path();
        fs::create_dir_all(root.join("ns/sub")).unwrap();
        // NO __init__.py — namespace package.
        let leaf = root.join("ns/sub/leaf.py");
        fs::write(&leaf, "").unwrap();
        let caller = root.join("caller.py");
        fs::write(&caller, "").unwrap();

        let file_paths = vec![
            leaf.to_string_lossy().to_string(),
            caller.to_string_lossy().to_string(),
        ];
        let sources: Vec<(String, String, Language)> = file_paths
            .iter()
            .map(|p| (p.clone(), String::new(), Language::Python))
            .collect();
        let r = make_resolver(&file_paths, &sources);
        let idx = r
            .resolve("ns.sub.leaf", &file_paths[1])
            .expect("namespace pkg resolves");
        assert_eq!(idx, 0);
    }

    /// A crate on disk whose `src/foo/mod.rs` re-exports from `src/foo/bar.rs`.
    /// Laid out for real because the follower probes the filesystem.
    fn reexport_module(
        root: &Path,
        mod_body: &str,
    ) -> (Vec<String>, Vec<(String, String, Language)>) {
        fs::create_dir_all(root.join("src/foo")).unwrap();
        let lib = root.join("src/lib.rs");
        let foo_mod = root.join("src/foo/mod.rs");
        let bar = root.join("src/foo/bar.rs");
        fs::write(&lib, "pub mod foo;\n").unwrap();
        fs::write(&foo_mod, mod_body).unwrap();
        fs::write(&bar, "pub struct Thing;\n").unwrap();
        let paths: Vec<String> = [&lib, &foo_mod, &bar]
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect();
        let sources = vec![
            (
                paths[0].clone(),
                "pub mod foo;\n".to_string(),
                Language::Rust,
            ),
            (paths[1].clone(), mod_body.to_string(), Language::Rust),
            (
                paths[2].clone(),
                "pub struct Thing;\n".to_string(),
                Language::Rust,
            ),
        ];
        (paths, sources)
    }

    // `follow_rust_pub_use` is exercised HERE at its own level, and end to end
    // through `resolve` by
    // `an_item_re_exported_by_the_crate_root_resolves_to_the_file_defining_it`.
    // Both matter: the unit tests pin the follower's own rules, and the
    // end-to-end one pins that `resolve` actually reaches it — for a long time
    // it did not, and every `use crate::Thing;` stopped at the hub, leaving the
    // file that defines `Thing` without the edge.

    #[test]
    fn the_follower_reaches_the_file_that_defines_the_re_exported_name() {
        // `pub use bar::foo;` in a hub means an import ending in `foo` belongs
        // to `bar.rs`. Getting this wrong loses the edge to the defining file,
        // and with it that file's fan-in.
        let tmp = tempdir();
        let (paths, sources) = reexport_module(tmp.path(), "pub mod bar;\npub use bar::foo;\n");
        let r = make_resolver(&paths, &sources);
        assert_eq!(r.follow_rust_pub_use(&sources[1].1, "foo", 1), Some(2));
    }

    #[test]
    fn the_follower_ignores_a_re_export_of_a_different_name() {
        // Following any `pub use` would point every import at whatever module
        // the hub happens to re-export from first.
        let tmp = tempdir();
        let (paths, sources) = reexport_module(tmp.path(), "pub mod bar;\npub use bar::Widget;\n");
        let r = make_resolver(&paths, &sources);
        assert_eq!(r.follow_rust_pub_use(&sources[1].1, "foo", 1), None);
    }

    #[test]
    fn a_pass_through_re_export_carries_any_name() {
        // `pub use bar;` re-exports the module itself, naming nothing in
        // particular, so it may carry any import. That is the `tail.is_empty()`
        // branch — what makes plain module re-exports work at all.
        let tmp = tempdir();
        let (paths, sources) = reexport_module(tmp.path(), "pub mod bar;\npub use bar;\n");
        let r = make_resolver(&paths, &sources);
        assert_eq!(r.follow_rust_pub_use(&sources[1].1, "anything", 1), Some(2));
    }

    #[test]
    fn a_re_export_with_no_plain_leading_identifier_is_skipped() {
        // `pub use {bar::foo};` and `pub use ::bar::foo;` name no local module.
        // Treating the leading `{` or the empty segment as a file name looks
        // for a file that cannot exist — or, worse, for one that can.
        for body in [
            "pub mod bar;\npub use {bar::foo};\n",
            "pub mod bar;\npub use ::bar::foo;\n",
        ] {
            let tmp = tempdir();
            let (paths, sources) = reexport_module(tmp.path(), body);
            let r = make_resolver(&paths, &sources);
            assert_eq!(
                r.follow_rust_pub_use(&sources[1].1, "foo", 1),
                None,
                "a re-export with no plain leading identifier was followed: {body:?}"
            );
        }
    }

    #[test]
    fn the_follower_resolves_a_directory_module_as_well_as_a_file() {
        // `pub use bar::foo;` may name `bar.rs` OR `bar/mod.rs`. Handling only
        // the first silently drops every crate written the older way.
        let tmp = tempdir();
        let root = tmp.path();
        fs::create_dir_all(root.join("src/foo/bar")).unwrap();
        let foo_mod = root.join("src/foo/mod.rs");
        let bar_mod = root.join("src/foo/bar/mod.rs");
        fs::write(&foo_mod, "pub mod bar;\npub use bar::foo;\n").unwrap();
        fs::write(&bar_mod, "pub struct Thing;\n").unwrap();
        let paths = vec![
            foo_mod.to_string_lossy().to_string(),
            bar_mod.to_string_lossy().to_string(),
        ];
        let sources = vec![
            (
                paths[0].clone(),
                "pub mod bar;\npub use bar::foo;\n".to_string(),
                Language::Rust,
            ),
            (
                paths[1].clone(),
                "pub struct Thing;\n".to_string(),
                Language::Rust,
            ),
        ];
        let r = make_resolver(&paths, &sources);
        assert_eq!(r.follow_rust_pub_use(&sources[0].1, "foo", 0), Some(1));
    }

    #[test]
    fn an_item_re_exported_by_the_crate_root_resolves_to_the_file_defining_it() {
        // `use crate::Thing;` where `src/lib.rs` carries `pub use inner::Thing;`.
        // No `Thing.rs` exists, so the anchored lookup falls to the module's own
        // backing file and the edge used to name lib.rs — leaving inner.rs,
        // which actually defines Thing, without it.
        //
        // rust-analyzer indexing this exact shape emits ONE symbol,
        // `inner/Thing#`, for the definition and for every use. The defining
        // module is the answer.
        let tmp = tempdir();
        let root = tmp.path();
        fs::create_dir_all(root.join("src")).unwrap();
        let lib = root.join("src/lib.rs");
        let inner = root.join("src/inner.rs");
        let user = root.join("src/user.rs");
        fs::write(&lib, "pub mod inner;\npub use inner::Thing;\n").unwrap();
        fs::write(&inner, "pub struct Thing;\n").unwrap();
        fs::write(&user, "use crate::Thing;\n").unwrap();
        let paths: Vec<String> = [&lib, &inner, &user]
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect();
        let sources = vec![
            (
                paths[0].clone(),
                "pub mod inner;\npub use inner::Thing;\n".to_string(),
                Language::Rust,
            ),
            (
                paths[1].clone(),
                "pub struct Thing;\n".to_string(),
                Language::Rust,
            ),
            (
                paths[2].clone(),
                "use crate::Thing;\n".to_string(),
                Language::Rust,
            ),
        ];
        let r = make_resolver(&paths, &sources);
        assert_eq!(
            r.resolve_generic("Thing"),
            None,
            "a re-exported item is not a file"
        );
        assert_eq!(
            r.resolve("crate::Thing", &paths[2]),
            Some(1),
            "the edge must name inner.rs, the file that defines Thing — not the hub"
        );
    }

    #[test]
    fn a_module_import_stays_on_the_module_and_is_not_dragged_by_a_re_export() {
        // The other half of the rule above, and the half that would do damage.
        //
        // `use crate::graph;` names a MODULE, and it already resolves to that
        // module's own file. A crate root almost always carries a pass-through
        // re-export somewhere (`pub use models::*;`), which names nothing in
        // particular and therefore matches any import. Consulting it here would
        // take a correct edge off `graph/mod.rs` and drop it on whichever
        // module the hub happened to re-export first.
        //
        // Measured on five real crates: 293 of the 343 anchored imports that
        // land on a hub are module imports of exactly this shape. Following
        // them is not a fix, it is 293 fabricated edges.
        let tmp = tempdir();
        let root = tmp.path();
        fs::create_dir_all(root.join("src/graph")).unwrap();
        let lib = root.join("src/lib.rs");
        let models = root.join("src/models.rs");
        let graph_mod = root.join("src/graph/mod.rs");
        let user = root.join("src/user.rs");
        let lib_src = "pub mod graph;\npub mod models;\npub use models::*;\n";
        fs::write(&lib, lib_src).unwrap();
        fs::write(&models, "pub struct M;\n").unwrap();
        fs::write(&graph_mod, "pub fn build() {}\n").unwrap();
        fs::write(&user, "use crate::graph;\n").unwrap();
        let paths: Vec<String> = [&lib, &models, &graph_mod, &user]
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect();
        let sources = vec![
            (paths[0].clone(), lib_src.to_string(), Language::Rust),
            (
                paths[1].clone(),
                "pub struct M;\n".to_string(),
                Language::Rust,
            ),
            (
                paths[2].clone(),
                "pub fn build() {}\n".to_string(),
                Language::Rust,
            ),
            (
                paths[3].clone(),
                "use crate::graph;\n".to_string(),
                Language::Rust,
            ),
        ];
        let r = make_resolver(&paths, &sources);
        assert_eq!(
            r.resolve("crate::graph", &paths[3]),
            Some(2),
            "a module import must stay on the module's own file"
        );
        // And the crate root itself is the crate root, not whatever it
        // re-exports.
        assert_eq!(
            r.resolve("crate", &paths[3]),
            Some(0),
            "`crate` names the crate root"
        );
    }

    #[test]
    fn rust_module_named_like_mod_or_lib_is_not_a_reexport_hub() {
        // `resolve_rust`'s hub check used a BARE `ends_with("mod.rs")` /
        // `ends_with("lib.rs")`, which also matches ordinary modules like
        // `mymod.rs` / `stdlib.rs` — pushing them through `follow_rust_pub_use`
        // where the first `pub use foo;` (tail empty) hijacks the edge to the
        // wrong file.
        let a = "src/mymod.rs".to_string();
        let b = "src/helpers.rs".to_string();
        let caller = "src/caller.rs".to_string();
        let file_paths = vec![a.clone(), b.clone(), caller.clone()];
        let sources: Vec<(String, String, Language)> = vec![
            (a.clone(), "pub use helpers;\n".to_string(), Language::Rust),
            (b.clone(), "pub fn h() {}\n".to_string(), Language::Rust),
            (caller.clone(), "use mymod;\n".to_string(), Language::Rust),
        ];
        let r = make_resolver(&file_paths, &sources);
        // `use mymod;` must resolve to src/mymod.rs (index 0), NOT be treated
        // as a re-export hub and hijacked to src/helpers.rs (index 1).
        assert_eq!(
            r.resolve("mymod", &caller),
            Some(0),
            "an ordinary module named `mymod.rs` must not be treated as a re-export hub",
        );
    }

    #[test]
    fn rust_pub_use_reexport_chain() {
        let tmp = tempdir();
        let root = tmp.path();
        fs::create_dir_all(root.join("src/foo")).unwrap();
        let lib = root.join("src/lib.rs");
        fs::write(&lib, "pub mod foo;\n").unwrap();
        let foo_mod = root.join("src/foo/mod.rs");
        fs::write(&foo_mod, "pub mod bar;\npub use bar::Thing;\n").unwrap();
        let bar = root.join("src/foo/bar.rs");
        fs::write(&bar, "pub struct Thing;\n").unwrap();

        let file_paths = vec![
            lib.to_string_lossy().to_string(),
            foo_mod.to_string_lossy().to_string(),
            bar.to_string_lossy().to_string(),
        ];
        let mod_src = fs::read_to_string(&foo_mod).unwrap();
        let lib_src = fs::read_to_string(&lib).unwrap();
        let bar_src = fs::read_to_string(&bar).unwrap();
        let sources: Vec<(String, String, Language)> = vec![
            (file_paths[0].clone(), lib_src, Language::Rust),
            (file_paths[1].clone(), mod_src, Language::Rust),
            (file_paths[2].clone(), bar_src, Language::Rust),
        ];
        let r = make_resolver(&file_paths, &sources);
        // `crate::foo::bar` resolves directly to bar.rs (generic suffix).
        let idx = r
            .resolve("crate::foo::bar", &file_paths[0])
            .expect("resolves");
        assert_eq!(idx, 2);
        // `crate::foo` lands on foo/mod.rs. The second assertion here used to
        // re-resolve `crate::foo::bar` — the same string as the first — so the
        // chain it claimed to cover was never exercised. What `crate::foo`
        // actually does is pinned by
        // `a_flat_hub_re_export_is_not_followed_by_resolve` and the follower's
        // own tests; recorded here so the duplicate is not re-introduced.
        assert_eq!(r.resolve("crate::foo", &file_paths[0]), Some(1));
    }

    #[test]
    fn ambiguity_returns_none() {
        let a = "proj/a/auth.ts".to_string();
        let b = "proj/b/auth.ts".to_string();
        let caller = "proj/caller.ts".to_string();
        let file_paths = vec![a.clone(), b.clone(), caller.clone()];
        let sources: Vec<(String, String, Language)> = file_paths
            .iter()
            .map(|p| (p.clone(), String::new(), Language::TypeScript))
            .collect();
        let r = make_resolver(&file_paths, &sources);
        // NON-RELATIVE specifiers from a TS file are external packages unless a
        // tsconfig `paths`/`baseUrl` says otherwise — neither the ambiguous
        // bare `auth` nor the qualified `a/auth` may bind by basename luck.
        assert!(r.resolve("auth", &caller).is_none());
        assert!(
            r.resolve("a/auth", &caller).is_none(),
            "a path-like specifier is still an external package without tsconfig",
        );
        // The generic suffix matcher itself (used by Rust/Python/…) is
        // unchanged: it still reports ambiguity for the duplicated basename and
        // resolves the qualified form.
        assert!(
            r.resolve_generic("auth").is_none(),
            "two candidates → ambiguous"
        );
        assert_eq!(
            r.resolve_generic("a/auth"),
            Some(0),
            "qualified disambiguates"
        );
    }

    #[test]
    fn external_packages_never_bind_to_same_named_local_files() {
        // Local files whose basenames collide with real npm packages and with a
        // package SUBPATH. None may bind: a trailing path segment proves
        // nothing about locality, so `react/jsx-runtime` must not capture a
        // local `jsx-runtime.ts`, nor `lodash/fp` a local `fp.ts`.
        let files = vec![
            "proj/util/lodash.ts".to_string(),
            "proj/vendor/jsx-runtime.ts".to_string(),
            "proj/helpers/fp.ts".to_string(),
            "proj/app.ts".to_string(),
        ];
        let caller = files[3].clone();
        let sources: Vec<(String, String, Language)> = files
            .iter()
            .map(|p| (p.clone(), String::new(), Language::TypeScript))
            .collect();
        let r = make_resolver(&files, &sources);

        for spec in [
            "lodash",
            "react",
            "react/jsx-runtime",
            "lodash/fp",
            "@scope/pkg/sub",
        ] {
            assert!(
                r.resolve(spec, &caller).is_none(),
                "external package `{spec}` must never resolve to a local file",
            );
        }
        // The local files stay reachable the honest way — relative imports.
        assert_eq!(r.resolve("./util/lodash", &caller), Some(0));
        assert_eq!(r.resolve("./vendor/jsx-runtime", &caller), Some(1));
    }

    #[test]
    fn explicit_base_url_resolves_workspace_local_non_relative_imports() {
        // The supported mechanism for non-relative workspace-local imports is
        // the one TypeScript itself uses. With an EXPLICIT `baseUrl`,
        // `util/helper` resolves; the same specifier is external without it.
        let dir = tempdir();
        let root = dir.path();
        fs::create_dir_all(root.join("src/util")).unwrap();
        fs::write(root.join("src/util/helper.ts"), "export const h = 1;\n").unwrap();
        fs::write(
            root.join("src/app.ts"),
            "import { h } from 'util/helper';\n",
        )
        .unwrap();

        let helper = root.join("src/util/helper.ts").display().to_string();
        let app = root.join("src/app.ts").display().to_string();
        let files = vec![helper.clone(), app.clone()];
        macro_rules! resolver {
            () => {{
                let mut lang = HashMap::new();
                let mut src = HashMap::new();
                for p in &files {
                    lang.insert(p.as_str(), Language::TypeScript);
                    src.insert(p.as_str(), "");
                }
                ImportResolver::new(
                    &files,
                    lang,
                    src,
                    root.to_path_buf(),
                    root.to_path_buf(),
                    Box::leak(Box::new(ResolutionContext::default())),
                )
            }};
        }

        // No tsconfig at all → external.
        assert!(
            resolver!().resolve("util/helper", &app).is_none(),
            "without tsconfig, a non-relative specifier is an external package",
        );

        // tsconfig WITHOUT baseUrl → still external (the implicit config_dir
        // default only anchors `paths`; it must not enable this lookup).
        fs::write(root.join("tsconfig.json"), r#"{"compilerOptions":{}}"#).unwrap();
        assert!(
            resolver!().resolve("util/helper", &app).is_none(),
            "an implicit baseUrl must not resolve non-relative specifiers",
        );

        // tsconfig WITH explicit baseUrl → resolves, exactly like tsc.
        fs::write(
            root.join("tsconfig.json"),
            r#"{"compilerOptions":{"baseUrl":"./src"}}"#,
        )
        .unwrap();
        assert_eq!(
            resolver!().resolve("util/helper", &app),
            Some(0),
            "explicit baseUrl resolves the workspace-local import",
        );
    }

    #[test]
    fn every_spelling_of_a_relative_typescript_import_resolves_against_the_source_dir() {
        // A relative import is the most common edge there is, and TypeScript
        // spells it four ways. Each is a separate branch of the same test, and
        // a spelling that stops resolving does not error: the edge is simply
        // absent, and the graph shows two files that never met.
        let dir = tempdir();
        let root = dir.path();
        fs::create_dir_all(root.join("src/sub")).unwrap();
        fs::write(root.join("src/util.ts"), "export const u = 1;\n").unwrap();
        fs::write(root.join("src/index.ts"), "export const i = 1;\n").unwrap();
        fs::write(root.join("src/sub/index.ts"), "export const s = 1;\n").unwrap();
        fs::write(root.join("src/sub/deep.ts"), "import '../util';\n").unwrap();

        let util = root.join("src/util.ts").display().to_string();
        let index = root.join("src/index.ts").display().to_string();
        let sub_index = root.join("src/sub/index.ts").display().to_string();
        let deep = root.join("src/sub/deep.ts").display().to_string();
        let file_paths = vec![util.clone(), index.clone(), sub_index.clone(), deep.clone()];
        let mut lang = HashMap::new();
        let mut src = HashMap::new();
        for p in &file_paths {
            lang.insert(p.as_str(), Language::TypeScript);
            src.insert(p.as_str(), "");
        }
        let r = ImportResolver::new(
            &file_paths,
            lang,
            src,
            root.to_path_buf(),
            root.to_path_buf(),
            Box::leak(Box::new(ResolutionContext::default())),
        );

        assert_eq!(r.resolve("./util", &index), Some(0), "`./x` — the sibling");
        assert_eq!(
            r.resolve("../util", &deep),
            Some(0),
            "`../x` — one level up"
        );
        assert_eq!(
            r.resolve(".", &sub_index),
            Some(2),
            "`.` — this directory's own index",
        );
        assert_eq!(
            r.resolve("..", &deep),
            Some(1),
            "`..` — the parent directory's index",
        );

        // A bare name is NOT relative: it is a package, and guessing a local
        // file for it invents an edge that does not exist.
        assert_eq!(r.resolve("util", &index), None, "a bare name is a package");
    }

    #[test]
    fn a_python_relative_import_counts_its_dots() {
        // `.mod`, `..mod` and `...mod` climb a different number of packages
        // each. Miscount and the import resolves to a real file — the WRONG
        // one — which is worse than not resolving: the graph then shows an
        // edge that is confidently incorrect.
        let dir = tempdir();
        let root = dir.path();
        fs::create_dir_all(root.join("pkg/sub/deep")).unwrap();
        for p in ["pkg", "pkg/sub", "pkg/sub/deep"] {
            fs::write(root.join(p).join("__init__.py"), "").unwrap();
        }
        fs::write(root.join("pkg/top.py"), "TOP = 1\n").unwrap();
        fs::write(root.join("pkg/sub/mid.py"), "MID = 1\n").unwrap();
        fs::write(root.join("pkg/sub/deep/leaf.py"), "from ..mid import MID\n").unwrap();

        let top = root.join("pkg/top.py").display().to_string();
        let mid = root.join("pkg/sub/mid.py").display().to_string();
        let leaf = root.join("pkg/sub/deep/leaf.py").display().to_string();
        let file_paths = vec![top.clone(), mid.clone(), leaf.clone()];
        let mut lang = HashMap::new();
        let mut src = HashMap::new();
        for p in &file_paths {
            lang.insert(p.as_str(), Language::Python);
            src.insert(p.as_str(), "");
        }
        let r = ImportResolver::new(
            &file_paths,
            lang,
            src,
            root.to_path_buf(),
            root.to_path_buf(),
            Box::leak(Box::new(ResolutionContext::default())),
        );

        assert_eq!(
            r.resolve("..mid", &leaf),
            Some(1),
            "two dots climb to the parent package",
        );
        assert_eq!(
            r.resolve("...top", &leaf),
            Some(0),
            "three dots climb one further",
        );
        assert_eq!(
            r.resolve(".mid", &leaf),
            None,
            "one dot stays in this package, where there is no `mid`",
        );
    }

    #[test]
    fn a_rust_self_import_stays_in_its_own_module() {
        // `use self::x` and `use super::x` are how a Rust file names its
        // siblings and its parent. Lose either anchor and the import falls
        // through to a whole-workspace guess, which lands on a same-named
        // module somewhere else entirely.
        let dir = tempdir();
        let root = dir.path();
        fs::create_dir_all(root.join("src/thing")).unwrap();
        fs::write(root.join("src/lib.rs"), "pub mod thing;\n").unwrap();
        fs::write(root.join("src/helper.rs"), "pub fn h() {}\n").unwrap();
        fs::write(root.join("src/thing/mod.rs"), "pub mod inner;\n").unwrap();
        fs::write(root.join("src/thing/inner.rs"), "pub fn i() {}\n").unwrap();

        let lib = root.join("src/lib.rs").display().to_string();
        let helper = root.join("src/helper.rs").display().to_string();
        let thing = root.join("src/thing/mod.rs").display().to_string();
        let inner = root.join("src/thing/inner.rs").display().to_string();
        let file_paths = vec![lib.clone(), helper.clone(), thing.clone(), inner.clone()];
        let mut lang = HashMap::new();
        let mut src = HashMap::new();
        for p in &file_paths {
            lang.insert(p.as_str(), Language::Rust);
            src.insert(p.as_str(), "");
        }
        let r = ImportResolver::new(
            &file_paths,
            lang,
            src,
            root.to_path_buf(),
            root.to_path_buf(),
            Box::leak(Box::new(ResolutionContext::default())),
        );

        assert_eq!(
            r.resolve("self::inner", &thing),
            Some(3),
            "`self::` names this module's own child",
        );
        assert_eq!(
            r.resolve("super::helper", &thing),
            Some(1),
            "`super::` names the parent module's sibling",
        );
    }

    #[test]
    fn tsconfig_alias_to_a_single_segment_target_still_resolves() {
        // Rejecting bare single-segment names must not touch the tsconfig-paths
        // lane: an alias is explicit configuration, not a suffix guess.
        let dir = tempdir();
        let root = dir.path();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/auth.ts"), "export const a = 1;\n").unwrap();
        fs::write(root.join("app.ts"), "import { a } from '@app/auth';\n").unwrap();
        fs::write(
            root.join("tsconfig.json"),
            r#"{"compilerOptions":{"paths":{"@app/*":["src/*"]}}}"#,
        )
        .unwrap();
        let auth = root.join("src/auth.ts").display().to_string();
        let app = root.join("app.ts").display().to_string();
        let file_paths = vec![auth.clone(), app.clone()];
        let sources: Vec<(String, String, Language)> = file_paths
            .iter()
            .map(|p| (p.clone(), String::new(), Language::TypeScript))
            .collect();
        let mut lang = HashMap::new();
        let mut src = HashMap::new();
        for (path, body, l) in &sources {
            lang.insert(path.as_str(), *l);
            src.insert(path.as_str(), body.as_str());
        }
        let r = ImportResolver::new(
            &file_paths,
            lang,
            src,
            root.to_path_buf(),
            root.to_path_buf(),
            Box::leak(Box::new(ResolutionContext::default())),
        );
        assert_eq!(
            r.resolve("@app/auth", &app),
            Some(0),
            "explicit tsconfig alias resolution is unaffected",
        );
    }

    // -- Minimal tempdir implementation so we don't pull `tempfile` as a dep --
    struct TmpDir(PathBuf);
    impl TmpDir {
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TmpDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn tempdir() -> TmpDir {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static CTR: AtomicUsize = AtomicUsize::new(0);
        let n = CTR.fetch_add(1, Ordering::SeqCst);
        let p = std::env::temp_dir().join(format!("muundo-resolver-{}-{}", std::process::id(), n));
        fs::create_dir_all(&p).unwrap();
        // Silence unused-import warning for Write.
        let mut _nul: Vec<u8> = Vec::new();
        let _ = _nul.write_all(b"");
        TmpDir(p)
    }
}

/// Files that can BACK the module whose child modules live in `dir`.
///
/// Two layouts coexist: `dir/mod.rs` (and `lib.rs`/`main.rs` at a crate root),
/// and — since the 2018 edition, now the common one — `<parent>/<dir name>.rs`,
/// i.e. module `a` lives in `src/a.rs` while its children live in `src/a/`.
/// Considering only `mod.rs` made every item declared in a `foo.rs` module
/// unreachable from its own children: `use super::helper;` from
/// `src/a/caller.rs` could not find `helper` in `src/a.rs`.
fn rust_module_backing_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = vec![dir.join("mod.rs"), dir.join("lib.rs"), dir.join("main.rs")];
    if let (Some(parent), Some(name)) = (dir.parent(), dir.file_name().and_then(|n| n.to_str())) {
        out.push(parent.join(format!("{name}.rs")));
    }
    out
}

/// The two directories a Rust file's module path is anchored on:
/// `(own module dir, parent module dir)`.
///
/// For `src/a/mod.rs` (or `lib.rs`/`main.rs`) the module IS the directory, so
/// its own dir is `src/a` and its parent is `src`. For `src/a/caller.rs` the
/// module is `caller`, whose submodules live in `src/a/caller/`, and whose
/// parent module is `a` at `src/a`.
/// `source_native` is a real filesystem path, not a report identity — the same
/// rule as [`rust_crate_root`] below, and for the same reason. The directories
/// returned here are handed to `resolve_rust_under`, which JOINS module segments
/// onto them and looks the result up as a location. An identity with one
/// directory component or none collapses the parent to `""`, so `super::helper`
/// became the bare candidate `helper.rs` and matched a `helper.rs` anywhere in
/// the tree.
fn rust_module_dirs(source_native: &Path) -> Option<(PathBuf, PathBuf)> {
    let path = source_native;
    let dir = path.parent()?.to_path_buf();
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    if matches!(stem, "mod" | "lib" | "main") {
        let parent = dir
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| dir.clone());
        Some((dir, parent))
    } else {
        Some((dir.join(stem), dir))
    }
}

/// Directory of the crate root (the one holding `lib.rs` or `main.rs`), walked
/// up from the source file. Falls back to the file's own directory. The walk
/// stops at `containment_root` — same sandbox boundary as `python_roots`: no
/// filesystem probe (`lib.rs`/`main.rs` existence checks) ever leaves the
/// analysis root.
/// `source_native` is a real filesystem path, not a report identity: this walks
/// ancestors looking for `lib.rs`/`main.rs` and checks each one against the
/// containment root, and a relative identity would be resolved against the
/// process's working directory instead of the project.
fn rust_crate_root(
    source_native: &Path,
    containment_root: &Path,
    ctx: &ResolutionContext,
) -> Option<PathBuf> {
    let mut dir = source_native.parent()?;
    loop {
        if !crate::verify_path::is_beneath(containment_root, dir) {
            return source_native.parent().map(Path::to_path_buf);
        }
        ctx.count_probe();
        ctx.count_probe();
        if crate::witness::exists(&dir.join("lib.rs"))
            || crate::witness::exists(&dir.join("main.rs"))
        {
            return Some(dir.to_path_buf());
        }
        match dir.parent() {
            Some(p) => dir = p,
            None => return source_native.parent().map(Path::to_path_buf),
        }
    }
}
