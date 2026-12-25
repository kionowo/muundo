//! What each file parsed into, kept between analyses so the next one reads
//! only the files that changed.
//!
//! An analysis spends most of its time in the parse workers: on a 317-file
//! tree, 3.6 s of 4.7 s. Everything a worker produces is a function of four
//! things — the file's bytes, the name the file goes by in the report, the
//! parse options, and the engine that ran — so a file whose four inputs are
//! unchanged parses into exactly what it parsed into last time. This module
//! keeps that result under a key made of those four inputs and hands it back
//! instead of parsing again.
//!
//! # What is cached, and what is not
//!
//! Cached: the per-file facts a worker extracts — entities, dependencies,
//! call edges, bridges, state-flow points, chains, contracts, constants,
//! cyclomatic complexity, the pre-materialised resolution facts and the
//! parse-recovery note. Not cached: the syntax tree, which has no serialised
//! form. The few languages whose tree a later pass still reads (the TypeScript
//! family) are re-parsed on a hit — the grammar only, none of the extractors.
//!
//! An entry is written in a compact binary form of what JSON would hold
//! (`pack`): every value reads back through the same `Deserialize`, and
//! several times faster, because a string is written once and nothing is
//! unescaped.
//!
//! Everything AFTER the parse workers — cross-file resolution, the graph,
//! metrics, reachability — runs on every analysis. A file's answers depend
//! on the other files, so this module does not keep them. The one exception
//! lives beside it, in the same directory: the answers of call resolution,
//! each kept with everything it read, so it is reused only where every read
//! answers the same (`call_store`). A hit therefore changes how long
//! an analysis takes and nothing it reports.
//!
//! # Why a hit cannot be stale
//!
//! The key holds the BLAKE3 digest of the file's bytes, its report name and
//! every parse option that changes what is extracted. The directory holds the
//! engine: `MUUNDO_SOURCE_FINGERPRINT`, a digest of this crate's source and
//! manifest, the vendored grammars and `Cargo.lock` where they are beside it,
//! and the exact version of every grammar, computed when the engine is built.
//! The package version cannot stand in for it — it stays the same across every
//! commit. An engine built from other source, or against another grammar,
//! reads another directory.
//!
//! An entry that cannot be read back — damaged, truncated, from a format this
//! build does not know — is a miss: the file is parsed and the entry
//! rewritten. Nothing about a cache entry can fail an analysis.
//!
//! `verify` never uses the cache. Its replay is a clean parse, so a report
//! made with the cache is checked against one made without it.
//!
//! # Where it lives, and how it stays bounded
//!
//! `MUUNDO_PARSE_CACHE_DIR`, else `$XDG_CACHE_HOME/muundo/parse`, else
//! `~/.cache/muundo/parse`. Never the temp directory: on a shared machine
//! another user could write the entries this one reads. The directory is
//! created readable by its owner only.
//!
//! An entry is touched when it is reused. Once a day, opening the cache
//! removes entries nobody reused for `UNUSED_ENTRY_DAYS` days and the
//! directories of other engine builds untouched for `UNUSED_BUILD_DAYS`.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

use crate::cpp_macro_syntax::SyntaxMacros;
use crate::models::{
    BoundaryContract, BridgeNode, CallEdge, Dependency, Entity, StateFlowPoint, UseDefChain,
};
use crate::parser::{Language, ParseOptions, ParseRecovery, ParsedFile, PrematFacts};

/// The version of the entry layout. A new one reads another directory, so an
/// entry written by an older layout is never even opened.
const FORMAT: &str = "v23";

/// The engine that parsed, as `build.rs` digested it.
const ENGINE: &str = env!("MUUNDO_SOURCE_FINGERPRINT");

/// An entry nobody reused for this long is removed.
pub const UNUSED_ENTRY_DAYS: u64 = 30;

/// The directory of another engine build, untouched for this long, is removed.
pub const UNUSED_BUILD_DAYS: u64 = 7;

/// The file whose age says when the cache was last swept.
const SWEPT_MARK: &str = ".swept";

/// The file, inside a build's directory, whose age says when that build last
/// opened it. The directory's own time does not: it moves only when a new
/// shard is made, so a build in daily use would look abandoned.
const USED_MARK: &str = ".used";

/// A parse cache, open on one directory for one engine build.
///
/// Shared by every parse worker of an analysis; the counters say what it did.
#[derive(Debug)]
pub struct ParseCache {
    /// `<root>/<FORMAT>-<ENGINE>`: this build's entries.
    dir: PathBuf,
    /// Files whose facts were read back instead of parsed.
    reused: AtomicUsize,
    /// Files that had to be parsed: no entry, or one that could not be read.
    parsed: AtomicUsize,
    /// Nanoseconds spent reading entries back, summed over every worker.
    reading: AtomicU64,
}

impl ParseCache {
    /// Open the cache under `root`, creating it when absent.
    ///
    /// Sweeps old entries at most once a day; a sweep that fails is ignored,
    /// because a cache that is too large is not a reason to stop an analysis.
    pub fn open(root: impl AsRef<Path>) -> std::io::Result<Self> {
        let root = root.as_ref();
        create_private_dir(root)?;
        let dir = root.join(format!("{FORMAT}-{ENGINE}"));
        create_private_dir(&dir)?;
        let _ = std::fs::write(dir.join(USED_MARK), b"");
        sweep_when_due(root, &dir);
        Ok(ParseCache {
            dir,
            reused: AtomicUsize::new(0),
            parsed: AtomicUsize::new(0),
            reading: AtomicU64::new(0),
        })
    }

    /// The cache this machine uses unless told otherwise, or `None` when there
    /// is no private place to put it.
    ///
    /// `MUUNDO_PARSE_CACHE_DIR`, else `$XDG_CACHE_HOME/muundo/parse`, else
    /// `~/.cache/muundo/parse`.
    pub fn default_root() -> Option<PathBuf> {
        if let Some(explicit) = std::env::var_os("MUUNDO_PARSE_CACHE_DIR") {
            return Some(PathBuf::from(explicit));
        }
        std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
            .map(|cache| cache.join("muundo").join("parse"))
    }

    /// The cache a long-lived process — a server, a library — analyses
    /// through, opened at its first call and shared by every analysis after
    /// it. `None` when `MUUNDO_PARSE_CACHE` is `off`, when there is no private
    /// place for it, or when it cannot be opened: the analyses then read
    /// every file.
    pub fn shared() -> Option<&'static ParseCache> {
        static SHARED: std::sync::OnceLock<Option<ParseCache>> = std::sync::OnceLock::new();
        SHARED
            .get_or_init(|| {
                if std::env::var_os("MUUNDO_PARSE_CACHE").is_some_and(|v| v == "off") {
                    return None;
                }
                let root = Self::default_root()?;
                Self::open(&root)
                    .inspect_err(|e| {
                        tracing::warn!(
                            "parse cache unavailable at {}: {e}; parsing every file",
                            root.display()
                        )
                    })
                    .ok()
            })
            .as_ref()
    }

    /// Where this build's entries live.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// How many files were read back instead of parsed.
    pub fn reused(&self) -> usize {
        self.reused.load(Ordering::Relaxed)
    }

    /// How many files had to be parsed.
    pub fn parsed(&self) -> usize {
        self.parsed.load(Ordering::Relaxed)
    }

    /// Time spent reading entries back, summed over the workers that read
    /// them — more than the wall clock when they ran at once.
    pub fn reading(&self) -> Duration {
        Duration::from_nanos(self.reading.load(Ordering::Relaxed))
    }

    /// The facts stored under `key`, or `None` — counted as a parse — when
    /// there are none this build can read.
    pub(crate) fn load(&self, key: &str) -> Option<Entry> {
        let started = std::time::Instant::now();
        let entry = self.read_entry(key);
        let spent = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
        self.reading.fetch_add(spent, Ordering::Relaxed);
        entry
    }

    /// [`Self::load`] without the clock.
    fn read_entry(&self, key: &str) -> Option<Entry> {
        let path = self.entry_path(key);
        let entry = std::fs::read(&path)
            .ok()
            .and_then(|bytes| crate::pack::from_slice::<Entry>(&bytes).ok())
            // An entry filed under another key is not this file's.
            .filter(|entry| entry.key == key);
        match entry {
            Some(mut entry) => {
                self.reused.fetch_add(1, Ordering::Relaxed);
                touch(&path);
                // The symbol table's lookup indexes are not stored; they are
                // derived from what is, by the same call the builder makes.
                entry.facts.symbols.index();
                Some(entry)
            }
            None => {
                self.parsed.fetch_add(1, Ordering::Relaxed);
                None
            }
        }
    }

    /// Keep what `parsed` holds under `key`.
    ///
    /// Written to a private temporary name and renamed into place, so a reader
    /// sees the whole entry or none of it. A failure is logged and dropped: the
    /// analysis has its answer either way.
    pub(crate) fn store(&self, key: &str, parsed: &ParsedFile) {
        let path = self.entry_path(key);
        if let Err(e) = write_entry(&path, &EntryRef::of(key, parsed)) {
            tracing::debug!("parse cache: could not keep {}: {e}", parsed.file_path);
        }
    }

    /// `<dir>/<first two hex digits>/<key>.json`, so no one directory holds
    /// every entry.
    fn entry_path(&self, key: &str) -> PathBuf {
        self.dir
            .join(key.get(..2).unwrap_or("00"))
            .join(format!("{key}.json"))
    }
}

/// The key of one file's parse: its bytes, its name, and every option that
/// changes what is extracted from it.
///
/// The options are taken apart field by field, so a new option that is not
/// placed here — in the key, or deliberately out of it — does not compile.
///
/// A file a module reads is also keyed by the module's identity: the engine's
/// fingerprint, which names this directory, does not cover a module's code.
/// A built-in file's key is unchanged by it.
///
/// A C++ file read with the tree's syntax macros is also keyed by them:
/// the same bytes read without them parse into other declarations.
///
/// `rewritten` is the digest of the text a language module rewrote the file
/// to before its grammar read it (`LanguageModule::prepare`), when it did: the
/// same bytes rewritten two ways — under two define sets — are two parses. A
/// rewrite made with a position map (`LanguageModule::prepare_mapped`) is
/// digested with its map, so one text mapped two ways is two parses too; a
/// rewrite in place has the digest of its text alone, as before maps.
pub(crate) fn key(
    source_hash: &str,
    file_path: &str,
    options: ParseOptions,
    syntax_macros: Option<&SyntaxMacros>,
    rewritten: Option<&str>,
) -> String {
    let ParseOptions {
        ts_stateflow_strategy,
        compute_cyclomatic,
        extract_calls,
        extract_state_flow,
        extract_module_chains,
        extract_boundary_contracts,
        // Whether the tree is dropped in the worker changes what is RETAINED,
        // never what is extracted; a hit rebuilds the tree when it is wanted.
        drop_tree_after_facts: _,
        max_call_text_bytes,
    } = options;
    let mut hasher = blake3::Hasher::new();
    let flags = format!(
        "{ts_stateflow_strategy:?} {compute_cyclomatic} {extract_calls} {extract_state_flow} \
         {extract_module_chains} {extract_boundary_contracts} {max_call_text_bytes}"
    );
    let module = module_identity(file_path);
    let macros = syntax_macros.map(SyntaxMacros::digest);
    for part in [source_hash, file_path, &flags]
        .into_iter()
        .chain(module.as_deref())
        .chain(macros.as_deref())
        .chain(rewritten)
    {
        // Length-prefixed, so no file name can spell the next field.
        hasher.update(&(part.len() as u64).to_le_bytes());
        hasher.update(part.as_bytes());
    }
    hasher.finalize().to_hex().to_string()
}

/// The identity of the module that reads `file_path`, or `None` for a file a
/// built-in language reads.
fn module_identity(file_path: &str) -> Option<String> {
    let (_, extension) = file_path.rsplit_once('.')?;
    match Language::from_extension(extension)? {
        Language::External(language) => Some(language.identity()),
        _ => None,
    }
}

/// One file's facts, as read back.
#[derive(Deserialize)]
pub(crate) struct Entry {
    /// The key it was stored under.
    key: String,
    /// The language the file was read as — after a `.h` was told apart.
    pub(crate) language: Language,
    entities: Vec<Entity>,
    dependencies: Vec<Dependency>,
    call_edges: Vec<CallEdge>,
    bridge_nodes: Vec<BridgeNode>,
    state_flow_points: Vec<StateFlowPoint>,
    module_chains: Vec<UseDefChain>,
    boundary_contracts: Vec<BoundaryContract>,
    declared_constants: BTreeMap<String, String>,
    cyclomatic: HashMap<String, u32>,
    facts: PrematFacts,
    parse_recovery: Option<ParseRecovery>,
    #[serde(default)]
    calls_cut: usize,
    /// The digest of `facts.symbols`, worked out when the file was parsed.
    #[serde(default)]
    symbols_digest: Option<u64>,
}

/// One file's facts, as written: borrowed from the parse, so storing copies
/// nothing.
#[derive(Serialize)]
struct EntryRef<'a> {
    key: &'a str,
    language: Language,
    entities: &'a [Entity],
    dependencies: &'a [Dependency],
    call_edges: &'a [CallEdge],
    bridge_nodes: &'a [BridgeNode],
    state_flow_points: &'a [StateFlowPoint],
    module_chains: &'a [UseDefChain],
    boundary_contracts: &'a [BoundaryContract],
    declared_constants: &'a BTreeMap<String, String>,
    cyclomatic: &'a HashMap<String, u32>,
    facts: &'a PrematFacts,
    parse_recovery: &'a Option<ParseRecovery>,
    calls_cut: usize,
    symbols_digest: Option<u64>,
}

impl<'a> EntryRef<'a> {
    /// Everything a parse produced except what is re-derived on a hit.
    ///
    /// Taken apart without `..`: a field added to `ParsedFile` does not compile
    /// until it is either stored here or named below as re-derived.
    fn of(key: &'a str, parsed: &'a ParsedFile) -> Self {
        let ParsedFile {
            language,
            // Re-derived on a hit: the identity, the bytes' digest and the
            // text come from the file just read, the tree from the grammar.
            file_path: _,
            source_hash: _,
            source_text: _,
            tree: _,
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
        } = parsed;
        EntryRef {
            key,
            language: *language,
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
            calls_cut: *calls_cut,
            symbols_digest: Some(
                facts
                    .symbols
                    .digest_or(|| crate::reads::symbols_digest(&facts.symbols)),
            ),
        }
    }
}

impl Entry {
    /// The parsed file this entry stands for, completed with what the file
    /// just read supplies.
    pub(crate) fn into_parsed(
        self,
        file_path: String,
        source_hash: String,
        source_text: String,
        tree: tree_sitter::Tree,
    ) -> ParsedFile {
        let Entry {
            key: _,
            language,
            mut entities,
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
            symbols_digest,
        } = self;
        if let Some(digest) = symbols_digest {
            debug_assert_eq!(
                digest,
                crate::reads::symbols_digest(&facts.symbols),
                "a symbol table read back that is not the one its digest was taken of"
            );
            facts.symbols.set_digest(digest);
        }
        // Read back, a list grows the way it was pushed; see
        // `Entity::shrink_to_fit`.
        for entity in &mut entities {
            entity.shrink_to_fit();
        }
        ParsedFile {
            language,
            file_path,
            source_hash,
            source_text,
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
        }
    }
}

/// Write one entry beside its final name, then rename it into place.
fn write_entry(path: &Path, entry: &EntryRef<'_>) -> std::io::Result<()> {
    let parent = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent)?;
    let bytes = crate::pack::to_vec(entry).map_err(std::io::Error::other)?;
    // Unique per process and thread: two workers storing the same key never
    // write into one temporary file.
    let temporary = parent.join(format!(
        ".{}.{}.{:?}.tmp",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("entry"),
        std::process::id(),
        std::thread::current().id(),
    ));
    std::fs::write(&temporary, bytes)?;
    std::fs::rename(&temporary, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&temporary);
    })
}

/// Create `dir` and its parents; on Unix, `dir` itself readable by its owner
/// only.
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)
}

/// Mark an entry as reused now. Best effort: an entry whose time cannot be
/// set is only swept earlier than it should be.
fn touch(path: &Path) {
    if let Ok(file) = std::fs::File::options().write(true).open(path) {
        let _ = file.set_modified(SystemTime::now());
    }
}

/// How long ago a path was last modified, or `None` when it cannot be told.
fn age(path: &Path) -> Option<Duration> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    SystemTime::now().duration_since(modified).ok()
}

/// One day, in the unit `age` answers in.
const DAY: Duration = Duration::from_secs(24 * 60 * 60);

/// Sweep the cache when the last sweep was more than a day ago.
fn sweep_when_due(root: &Path, dir: &Path) {
    let mark = root.join(SWEPT_MARK);
    if age(&mark).is_some_and(|since| since < DAY) {
        return;
    }
    let _ = std::fs::write(&mark, b"");
    remove_stale_builds(root, dir);
    remove_unused_entries(dir);
}

/// Remove the directories of other engine builds nobody used for a week.
fn remove_stale_builds(root: &Path, current: &Path) {
    let Ok(builds) = std::fs::read_dir(root) else {
        return;
    };
    for build in builds.flatten() {
        let path = build.path();
        let is_build = build.file_type().is_ok_and(|kind| kind.is_dir());
        if is_build
            && path != current
            && age(&path.join(USED_MARK))
                .or_else(|| age(&path))
                .is_some_and(|since| since > DAY * UNUSED_BUILD_DAYS as u32)
        {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}

/// Remove the entries of this build nobody reused for a month.
fn remove_unused_entries(dir: &Path) {
    let Ok(shards) = std::fs::read_dir(dir) else {
        return;
    };
    for shard in shards.flatten() {
        let Ok(entries) = std::fs::read_dir(shard.path()) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if age(&path).is_some_and(|since| since > DAY * UNUSED_ENTRY_DAYS as u32) {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options() -> ParseOptions {
        ParseOptions::default()
    }

    /// Every input of a parse moves the key; nothing else does.
    #[test]
    fn the_key_moves_with_each_input_of_the_parse() {
        let base = key("h1", "src/a.rs", options(), None, None);
        assert_eq!(
            base,
            key("h1", "src/a.rs", options(), None, None),
            "deterministic"
        );
        assert_ne!(
            base,
            key("h2", "src/a.rs", options(), None, None),
            "the bytes"
        );
        assert_ne!(
            base,
            key("h1", "src/b.rs", options(), None, None),
            "the name"
        );
        let fewer = ParseOptions {
            extract_calls: !options().extract_calls,
            ..options()
        };
        assert_ne!(
            base,
            key("h1", "src/a.rs", fewer, None, None),
            "an extraction option"
        );
        let budget = ParseOptions {
            max_call_text_bytes: options().max_call_text_bytes + 1,
            ..options()
        };
        assert_ne!(
            base,
            key("h1", "src/a.rs", budget, None, None),
            "the call-text budget"
        );
        let kept_tree = ParseOptions {
            drop_tree_after_facts: !options().drop_tree_after_facts,
            ..options()
        };
        assert_eq!(
            base,
            key("h1", "src/a.rs", kept_tree, None, None),
            "retention only"
        );
        let macros = SyntaxMacros::of(&[("NS_BEGIN", "namespace a {"), ("NS_END", "}")], &[]);
        assert_ne!(
            base,
            key("h1", "src/a.rs", options(), Some(&macros), None),
            "the syntax macros"
        );
        assert_ne!(
            base,
            key("h1", "src/a.rs", options(), None, Some("r1")),
            "a language module's rewrite"
        );
        assert_ne!(
            key("h1", "src/a.rs", options(), None, Some("r1")),
            key("h1", "src/a.rs", options(), None, Some("r2")),
            "two rewrites of the same bytes"
        );
    }

    /// A name and a hash cannot be split differently to forge another key.
    #[test]
    fn the_fields_of_a_key_cannot_run_into_each_other() {
        assert_ne!(
            key("ab", "c", options(), None, None),
            key("a", "bc", options(), None, None)
        );
    }

    /// An entry that does not parse, or was filed under another key, is a
    /// miss — and a miss is counted.
    #[test]
    fn an_entry_that_cannot_be_read_is_a_miss() {
        let root = std::env::temp_dir().join(format!("muundo-parse-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let cache = ParseCache::open(&root).expect("open");
        let wanted = key("h", "a.py", options(), None, None);
        let path = cache.entry_path(&wanted);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();

        std::fs::write(&path, b"{ not json").unwrap();
        assert!(cache.load(&wanted).is_none(), "damaged");

        std::fs::write(&path, br#"{"key":"another"}"#).unwrap();
        assert!(cache.load(&wanted).is_none(), "incomplete");

        assert_eq!(cache.parsed(), 2);
        assert_eq!(cache.reused(), 0);
        let _ = std::fs::remove_dir_all(&root);
    }
}
