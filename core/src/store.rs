//! Where a snapshot lives between two questions.
//!
//! # Why this exists
//!
//! Measured on 2026-09-20: a bounded view of a 259 000-line tree is 1 600×
//! smaller than the full report and costs the same 3.9 seconds, because the
//! analysis is the cost and every question re-runs it. Asking twice costs
//! twice. Reading a report back costs 0.14 s for 11 MB.
//!
//! So the lever is not a smaller answer, it is **an analysis that survives**.
//! This is the smallest thing that does: a directory of reports, addressed by
//! the id of what they were computed from.
//!
//! # What it answers, and what it deliberately does not
//!
//! * **Where a report is kept** — outside the analysed tree, always. A store
//!   under the root would be walked by the next analysis and change the very
//!   snapshot it holds. Default `$XDG_CACHE_HOME/muundo/snapshots`, overridden
//!   by `MUUNDO_SNAPSHOT_DIR`.
//! * **How it is found again** — by [`crate::snapshot::snapshot_id`], by an
//!   unambiguous prefix of it, or by a name a person chose (a *ref*).
//! * **Which snapshot is the base** — whichever one a ref points at. That is
//!   the whole answer: a base is a decision, not something a tool can infer
//!   from a commit graph it cannot see.
//! * **How long it is kept** — [`Store::prune`] keeps the newest per tree and
//!   anything a ref pins. A pinned base is never collected.
//! * **What happens when the engine or the options differ** — nothing, here:
//!   the id covers both, so two such analyses are simply different snapshots
//!   and can never be mistaken for one another. Saying so at comparison time
//!   is the diff's job, and it does.
//!
//! What this is NOT: a server, an index, a database. One directory, one file
//! per snapshot, no lock. Two processes writing the same snapshot write the
//! same bytes, each through a temporary file of its own.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::models::AnalysisReport;

/// How a store operation failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreError {
    kind: StoreErrorKind,
    message: String,
}

/// Which failure it is. A caller branches on this, not on the sentence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreErrorKind {
    /// No snapshot answers to that id, prefix or name.
    NotFound,
    /// The reference names more than one snapshot.
    Ambiguous,
    /// A name that cannot be a file name, or an id that is not one.
    InvalidName,
    /// The store could not be read or written.
    Unavailable,
    /// The stored document is not a report this build can read.
    InvalidReport,
    /// The snapshot's index, or the work of rebuilding it, is more than the
    /// caller's memory ceiling allows.
    TooLarge,
}

/// The snapshot [`Store::current`] answered with.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Current {
    /// Its id.
    pub id: String,
    /// Whether the tree had moved and was analysed again for this answer.
    pub refreshed: bool,
    /// Whether that analysis read everything it was given.
    pub complete: bool,
}

/// Why [`Store::current`] could not answer: the store, the tree, or the
/// analysis — each with its own published codes.
#[derive(Debug)]
pub enum CurrentError {
    /// The store refused.
    Store(StoreError),
    /// The tree could not be checked.
    Verify(crate::verify::VerifyRefusal),
    /// The analysis failed.
    Analysis(crate::Error),
}

impl From<StoreError> for CurrentError {
    /// A store failure, as itself.
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

/// What `save` found at an id that is already taken.
///
/// Three answers, not two. The third was folded into the first, so a store entry
/// nobody could open was reported as a successful reuse and stayed broken.
enum Existing {
    /// The same analysis, byte for byte in everything source-derived.
    Matches,
    /// There is a file and it is not a readable report.
    Unreadable,
}

/// What the index file beside a snapshot turned out to be.
///
/// Three answers, because two of them call for different actions: a missing or
/// broken file is rebuilt from the report, while one bigger than the caller may
/// hold is refused — rebuilding it would produce the same size again, and
/// rebuilding was how a small ceiling turned into the report's whole cost.
enum OnDisk {
    /// A file this build can trust, for the snapshot asked for. Boxed: the
    /// index is large and the other two answers are a word.
    Usable(Box<crate::index::SnapshotIndex>),
    /// No file, or one that is truncated, stale, or names another snapshot.
    Rebuild,
    /// A file larger than the ceiling, by its own length.
    Oversized(u64),
}

/// The largest index file [`Store::load_index`] reads when no caller says.
///
/// An index is a projection of a report, so it is bounded by what a report may
/// be; this is the report ceiling, which makes an index bigger than its own
/// source impossible to load rather than merely unlikely. A server passes its own
/// number instead — see [`Store::load_index_within`].
const MAX_INDEX_BYTES: u64 = crate::DEFAULT_MAX_TOTAL_BYTES;

/// What one parsed index costs in resident memory, as a multiple of its file.
///
/// **Measured, not assumed.** An index of muundo's own `core/src` is 6 607 098
/// bytes of JSON and 6 269 440 bytes resident once parsed — 0.95x, because the
/// shape is mostly strings and a string costs what its bytes cost. The reader
/// streams, so the text is never held beside the structure.
///
/// A surface reserves TWICE this: one copy for the parsed index, one for the
/// answer built and encoded from it. Published here because the number belongs
/// with the thing it measures, and both surfaces read it.
pub const INDEX_RESIDENT_RATIO: u64 = 2;

/// What rebuilding an index costs in resident memory, as a multiple of the
/// REPORT file it is rebuilt from.
///
/// **Measured, not assumed.** On 2026-10-03, rebuilding the index of a
/// 14 886 187-byte report peaked 44 MB above the process baseline, and of a
/// 23 769 495-byte report 75 MB above it: 3.0x and 3.1x. That covers the parsed
/// report, the index built from it, and the index encoded to be written back.
/// Rounded up to 4 for headroom.
///
/// A rebuild runs inside the reservation the caller already holds for the
/// index — [`INDEX_RESIDENT_RATIO`] times its ceiling — and is refused when it
/// does not fit. It used to read the report under the engine's own ceiling,
/// whatever the caller had reserved.
pub const INDEX_REBUILD_RATIO: u64 = 4;

impl StoreErrorKind {
    /// The wire spelling, for a script that branches on it.
    pub const fn code(self) -> &'static str {
        match self {
            Self::NotFound => "snapshot_not_found",
            Self::Ambiguous => "snapshot_ambiguous",
            Self::InvalidName => "invalid_snapshot_name",
            Self::Unavailable => "store_unavailable",
            Self::InvalidReport => "invalid_report",
            Self::TooLarge => "snapshot_too_large",
        }
    }

    /// Every kind, for the test that holds the published list to the code.
    pub const ALL: [StoreErrorKind; 6] = [
        Self::NotFound,
        Self::Ambiguous,
        Self::InvalidName,
        Self::Unavailable,
        Self::InvalidReport,
        Self::TooLarge,
    ];

    /// A sentence a REMOTE caller may read: fixed per kind, and never a path.
    ///
    /// The detailed message names the store's directory and the files in it,
    /// which is this host's layout — fine on a person's own command line, not
    /// in an HTTP or MCP answer. A server logs the detail and answers this.
    pub const fn public_message(self) -> &'static str {
        match self {
            Self::NotFound => "no snapshot answers to that reference",
            Self::Ambiguous => {
                "that reference names more than one snapshot; use more characters, or the id"
            }
            Self::InvalidName => "that is not a snapshot name or id",
            Self::Unavailable => "the snapshot store could not be read or written",
            Self::InvalidReport => {
                "the snapshot is not a consistent report this server can read or keep"
            }
            Self::TooLarge => {
                "this snapshot's index is larger than one question may hold on this server"
            }
        }
    }
}

impl StoreError {
    /// One failure: a code to branch on and a sentence to read.
    fn new(kind: StoreErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    /// Which failure it is.
    pub fn kind(&self) -> StoreErrorKind {
        self.kind
    }

    /// Its stable code.
    pub fn code(&self) -> &'static str {
        self.kind.code()
    }

    /// Its sentence. It may name paths in the store: for a local reader only —
    /// a remote answer uses [`StoreErrorKind::public_message`].
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl std::fmt::Display for StoreError {
    /// The sentence, so a failure prints as what it says.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

type Result<T> = std::result::Result<T, StoreError>;

/// What a stored snapshot is, beside the report itself.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StoredMeta {
    /// The snapshot id — the digest of everything that decided the report.
    pub id: String,
    /// The tree that was analysed, as an absolute path on the machine that
    /// analysed it. Context for a reader; nothing resolves it.
    pub root: String,
    /// When the analysis ran, from the report itself.
    pub created_at: String,
    /// The engine build that produced it.
    pub engine: String,
    /// A name a person gave this snapshot, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// A source revision the caller supplied — a commit, a tag, a build number.
    ///
    /// CONTEXT, NEVER IDENTITY. An uncommitted tree has no revision, and one
    /// revision analysed with two option sets is two snapshots. Nothing here
    /// checks it; it is recorded because a person reading a list needs it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    /// How many bytes the stored report occupies.
    pub bytes: u64,
    /// When THIS RECORD was written, in nanoseconds since the epoch.
    ///
    /// `created_at` is the analysis time and it counts whole seconds, so four
    /// analyses of a small tree share it and "newest first" had nothing left to
    /// order by — it fell to the id, which is a hash. `prune --keep 1` could
    /// then keep the oldest. Two clocks were tried first and neither is enough:
    /// the analysis clock is too coarse, and the file's own write time ties
    /// under load. The store writes its order down instead.
    ///
    /// `0` on a record written before this field existed, which sorts it last
    /// within its second — the behaviour it already had.
    #[serde(default)]
    pub stored_at: u128,
}

/// What a save did.
#[derive(Debug, Clone)]
pub struct Saved {
    /// The snapshot's id.
    pub id: String,
    /// Where the report was written.
    pub path: PathBuf,
    /// True when the store already held this exact snapshot. The same inputs
    /// and the same engine give the same id and the same report, so nothing
    /// was rewritten.
    pub reused: bool,
}

/// What a prune removed.
#[derive(Debug, Clone, Default)]
pub struct Pruned {
    /// The snapshots deleted, by id.
    pub removed: Vec<String>,
    /// How many bytes that freed.
    pub freed_bytes: u64,
    /// Snapshots a ref pinned, which were kept whatever the policy said.
    pub kept_pinned: Vec<String>,
}

/// A directory of snapshots.
#[derive(Debug, Clone)]
pub struct Store {
    dir: PathBuf,
}

impl Store {
    /// Open (and create) a store at `dir`.
    pub fn open(dir: impl Into<PathBuf>) -> Result<Store> {
        let dir = dir.into();
        for sub in ["objects", "refs"] {
            fs::create_dir_all(dir.join(sub)).map_err(|e| {
                StoreError::new(
                    StoreErrorKind::Unavailable,
                    format!("cannot use the snapshot store at {}: {e}", dir.display()),
                )
            })?;
        }
        Ok(Store { dir })
    }

    /// The store this machine uses unless told otherwise.
    ///
    /// `MUUNDO_SNAPSHOT_DIR`, else `$XDG_CACHE_HOME/muundo/snapshots`, else
    /// `~/.cache/muundo/snapshots`, else a directory beside the temp files —
    /// never inside the tree being analysed.
    pub fn default_dir() -> PathBuf {
        if let Some(explicit) = std::env::var_os("MUUNDO_SNAPSHOT_DIR") {
            return PathBuf::from(explicit);
        }
        let cache = std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
            .unwrap_or_else(std::env::temp_dir);
        cache.join("muundo").join("snapshots")
    }

    /// Where this store lives.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Store a report, and say whether it was already there.
    pub fn save(
        &self,
        report: &AnalysisReport,
        root: &Path,
        label: Option<String>,
        revision: Option<String>,
    ) -> Result<Saved> {
        // THE ID IS COMPUTED, NEVER READ OFF THE DOCUMENT. It is the digest of
        // the inputs the analysis had, so it is an address the content derives;
        // taking the caller's word for it let a report be filed under any
        // address, including one already taken. `muundo snapshot save --report`
        // accepts a document from anywhere.
        let id = crate::snapshot::snapshot_id(report);
        check_id(&id)?;
        if let Some(claimed) = &report.snapshot_id {
            if claimed != &id {
                return Err(StoreError::new(
                    StoreErrorKind::InvalidReport,
                    format!(
                        "the report claims snapshot id {claimed}, but its own inputs                          digest to {id}; it is not the report it says it is"
                    ),
                ));
            }
        }
        let path = self.object(&id);
        if path.is_file() {
            match self.what_is_already_there(&id, report)? {
                // The same analysis, already kept. Its report needs nothing —
                // but A SAVE THAT WAS INTERRUPTED AFTER THE REPORT left no record
                // and no index, so the snapshot was invisible to `list`, to a
                // prefix and to `prune`. Those are put back before the answer
                // says the snapshot is kept.
                Existing::Matches => {
                    self.repair(&id, report, root, label, revision)?;
                    return Ok(Saved {
                        id,
                        path,
                        reused: true,
                    });
                }
                // A FILE WE CANNOT READ IS NOT A SNAPSHOT. An interrupted save
                // leaves one, and answering `reused: true` told the caller their
                // report was kept while the store held something unopenable —
                // which every later question would fail on. It is written over,
                // and the answer says it was written and not reused.
                Existing::Unreadable => {}
            }
        }

        let body = serde_json::to_vec(report).map_err(|e| {
            StoreError::new(
                StoreErrorKind::InvalidReport,
                format!("the report cannot be serialized: {e}"),
            )
        })?;
        let meta = record(&id, report, root, body.len() as u64, label, revision);
        // The report first: a meta file without its report is a listing entry
        // that cannot be opened, and the other order is only a snapshot nobody
        // has indexed yet.
        write_atomic(&path, &body)?;
        // The index is built here, from the report the caller already holds —
        // one pass, no second read. A question then costs the index rather
        // than the document.
        let index = crate::index::SnapshotIndex::build(report);
        write_atomic(
            &self.index_path(&id),
            &serde_json::to_vec(&index).unwrap_or_default(),
        )?;
        write_atomic(
            &self.meta_path(&id),
            &serde_json::to_vec_pretty(&meta).unwrap_or_default(),
        )?;
        Ok(Saved {
            id,
            path,
            reused: false,
        })
    }

    /// Put back the record and the index of a snapshot whose report is kept.
    ///
    /// A record that parses and names this snapshot is KEPT — its label, its
    /// revision and its place in the order are what a person already relies on.
    /// Only a missing or unreadable one is written, from the report and the
    /// arguments of this save. The index is rebuilt from the report the caller
    /// holds, which costs nothing a fresh save would not have.
    fn repair(
        &self,
        id: &str,
        report: &AnalysisReport,
        root: &Path,
        label: Option<String>,
        revision: Option<String>,
    ) -> Result<()> {
        if !matches!(self.index_on_disk(id, MAX_INDEX_BYTES), OnDisk::Usable(_)) {
            let index = crate::index::SnapshotIndex::build(report);
            write_atomic(
                &self.index_path(id),
                &serde_json::to_vec(&index).unwrap_or_default(),
            )?;
        }
        if self.meta_of(id).is_err() {
            let bytes = fs::metadata(self.object(id)).map_or(0, |m| m.len());
            let meta = record(id, report, root, bytes, label, revision);
            write_atomic(
                &self.meta_path(id),
                &serde_json::to_vec_pretty(&meta).unwrap_or_default(),
            )?;
        }
        Ok(())
    }

    /// Read back the report a reference names.
    pub fn load(&self, reference: &str) -> Result<AnalysisReport> {
        let id = self.resolve(reference)?;
        self.load_within(&id, crate::DEFAULT_MAX_TOTAL_BYTES)
    }

    /// Read back the report a reference names, refused before a byte is read
    /// when it is longer than `max_bytes` — the door a server opens, which
    /// reserved memory for a report of that size and no larger.
    pub fn load_bounded(&self, reference: &str, max_bytes: u64) -> Result<AnalysisReport> {
        let id = self.resolve(reference)?;
        let size = fs::metadata(self.object(&id)).map_or(0, |m| m.len());
        if size > max_bytes {
            return Err(StoreError::new(
                StoreErrorKind::TooLarge,
                format!("snapshot {id} is {size} bytes, over the {max_bytes}-byte ceiling of this question"),
            ));
        }
        self.load_within(&id, max_bytes)
    }

    /// The report filed under `id`, read under a byte ceiling.
    fn load_within(&self, id: &str, max_bytes: u64) -> Result<AnalysisReport> {
        let file = fs::File::open(self.object(id)).map_err(|e| {
            StoreError::new(
                StoreErrorKind::NotFound,
                format!("snapshot {id} cannot be opened: {e}"),
            )
        })?;
        // Read it through the engine's own ceilings. The store is ours, but a
        // file on disk is still a document, and one place that parses reports
        // loosely is one place too many.
        AnalysisReport::from_any_reader_with_limits(
            file,
            max_bytes.min(crate::DEFAULT_MAX_TOTAL_BYTES),
            crate::MAX_REPORT_NODE_BUDGET,
        )
        .map_err(|e| {
            StoreError::new(
                StoreErrorKind::InvalidReport,
                format!("snapshot {id} is not a readable report: {e}"),
            )
        })
    }

    /// The index of a snapshot: what a question reads instead of the report.
    ///
    /// Built on demand when it is missing or was written by an older recipe —
    /// a snapshot stored before indexes existed still answers, it just pays
    /// once. A stale index is rebuilt rather than read: a field that moved is
    /// a wrong answer, not a missing one.
    ///
    /// This is the LOCAL door: a rebuild may cost what reading any report costs.
    pub fn load_index(&self, reference: &str) -> Result<crate::index::SnapshotIndex> {
        self.load_index_bounded(
            reference,
            MAX_INDEX_BYTES,
            crate::DEFAULT_MAX_TOTAL_BYTES.saturating_mul(INDEX_REBUILD_RATIO),
        )
    }

    /// The same, under a byte ceiling the caller chose.
    ///
    /// A SERVER'S CEILING IS NOT A CONSTANT. `load_index` reads up to the report
    /// ceiling, which on a host given a small memory budget is more than one
    /// question may hold — and several questions answered at once each held their
    /// own copy. A surface passes the number its admission reserved.
    ///
    /// **The caller holds `max_bytes` times [`INDEX_RESIDENT_RATIO`], and nothing
    /// here spends more.** An index file over `max_bytes` is refused as
    /// [`StoreErrorKind::TooLarge`]. A missing or broken one is rebuilt only when
    /// the report times [`INDEX_REBUILD_RATIO`] fits that same reservation, and
    /// refused the same way when it does not. A rebuild used to read the report
    /// under the engine's own ceiling, so a zero or small limit bought the whole
    /// report's cost the moment the index file was absent.
    pub fn load_index_within(
        &self,
        reference: &str,
        max_bytes: u64,
    ) -> Result<crate::index::SnapshotIndex> {
        self.load_index_bounded(
            reference,
            max_bytes,
            max_bytes.saturating_mul(INDEX_RESIDENT_RATIO),
        )
    }

    /// One index under two ceilings: the file's size, and what a rebuild may
    /// hold in memory.
    fn load_index_bounded(
        &self,
        reference: &str,
        max_index_bytes: u64,
        rebuild_bytes: u64,
    ) -> Result<crate::index::SnapshotIndex> {
        let id = self.resolve(reference)?;
        match self.index_on_disk(&id, max_index_bytes) {
            OnDisk::Usable(index) => return Ok(*index),
            OnDisk::Oversized(size) => {
                return Err(StoreError::new(
                    StoreErrorKind::TooLarge,
                    format!(
                        "the index of snapshot {id} is {size} bytes, over the \
                         {max_index_bytes}-byte ceiling of this question"
                    ),
                ))
            }
            OnDisk::Rebuild => {}
        }
        // CHECKED BEFORE A BYTE IS READ, from the report's own length. The read
        // below is capped as well, so a report that grows in between fails as
        // unreadable rather than costing more than this said.
        let report_bytes = fs::metadata(self.object(&id)).map_or(0, |m| m.len());
        let needed = report_bytes.saturating_mul(INDEX_REBUILD_RATIO);
        if needed > rebuild_bytes {
            return Err(StoreError::new(
                StoreErrorKind::TooLarge,
                format!(
                    "the index of snapshot {id} must be rebuilt, which needs about \
                     {needed} bytes, and this question may hold {rebuild_bytes}; \
                     save the snapshot again to rebuild it"
                ),
            ));
        }
        let report = self.load_within(&id, rebuild_bytes / INDEX_REBUILD_RATIO)?;
        let index = crate::index::SnapshotIndex::build(&report);
        drop(report);
        // Best effort: an index that cannot be written is a slower question,
        // not a failed one.
        let _ = write_atomic(
            &self.index_path(&id),
            &serde_json::to_vec(&index).unwrap_or_default(),
        );
        Ok(index)
    }

    /// What is already filed under this id: the same thing, something else, or
    /// nothing readable?
    ///
    /// The id digests the INPUTS — the engine build, the options, the source and
    /// configuration digests — and not the findings. Two reports can therefore
    /// carry one id and different conclusions, and one of them is then a forgery
    /// or a non-deterministic run. `reused: true` used to be answered without
    /// looking, so a caller was told their report was kept while a different
    /// document stayed in place and answered every later question.
    ///
    /// A store this cannot read is NOT an integrity failure — a half-written
    /// object from an interrupted save is a file to overwrite — but it is not a
    /// reuse either, and [`Store::save`] writes over it.
    fn what_is_already_there(&self, id: &str, report: &AnalysisReport) -> Result<Existing> {
        let Ok(stored) = self.load(id) else {
            return Ok(Existing::Unreadable);
        };
        let divergent = crate::verify::diverging_source_fields(&stored, report);
        if divergent.is_empty() {
            return Ok(Existing::Matches);
        }
        Err(StoreError::new(
            StoreErrorKind::InvalidReport,
            format!(
                "snapshot {id} is already stored with different findings ({});                  the same inputs cannot have produced both, so one of the two is                  not what it says it is",
                divergent.join(", "),
            ),
        ))
    }

    /// The index file beside a snapshot, when it is one this build can trust.
    ///
    /// [`OnDisk::Rebuild`] for a file that is missing, truncated, stale or about
    /// another snapshot — each is answered by rebuilding from the report.
    /// [`OnDisk::Oversized`] for one longer than `max_bytes`, which is refused.
    ///
    /// **Read under a cap, streaming, not with `fs::read`.** The store is this
    /// process's own directory, but a file on disk is still a document — a
    /// truncated write, a disk that filled, a directory somebody pointed at us —
    /// and the whole file was loaded into memory before anything looked at it.
    /// Every other place a report enters this engine goes through
    /// `from_any_reader_with_limits`; this one did not. The byte cap is what
    /// bounds the structure here: [`crate::index::SnapshotIndex`] has no
    /// recursive field, so its node count cannot exceed its size.
    ///
    /// **And the id is checked.** The index records the snapshot it was built
    /// from. A file whose `snapshot_id` is not the one asked for answers every
    /// question about the wrong tree, and nothing said so.
    fn index_on_disk(&self, id: &str, max_bytes: u64) -> OnDisk {
        let Ok(file) = fs::File::open(self.index_path(id)) else {
            return OnDisk::Rebuild;
        };
        let size = file.metadata().map_or(0, |m| m.len());
        if size > max_bytes {
            return OnDisk::Oversized(size);
        }
        let capped = std::io::BufReader::new(std::io::Read::take(file, max_bytes));
        match serde_json::from_reader::<_, crate::index::SnapshotIndex>(capped) {
            Ok(index)
                if index.version == crate::index::INDEX_VERSION && index.snapshot_id == id =>
            {
                OnDisk::Usable(Box::new(index))
            }
            _ => OnDisk::Rebuild,
        }
    }

    /// What is recorded about one snapshot.
    pub fn meta(&self, reference: &str) -> Result<StoredMeta> {
        let id = self.resolve(reference)?;
        self.meta_of(&id)
    }

    /// The record filed under `id`, when it parses and names that snapshot.
    fn meta_of(&self, id: &str) -> Result<StoredMeta> {
        let body = fs::read(self.meta_path(id)).map_err(|e| {
            StoreError::new(
                StoreErrorKind::NotFound,
                format!("snapshot {id} has no record: {e}"),
            )
        })?;
        let meta: StoredMeta = serde_json::from_slice(&body).map_err(|e| {
            StoreError::new(
                StoreErrorKind::InvalidReport,
                format!("the record of snapshot {id} does not parse: {e}"),
            )
        })?;
        if meta.id != id {
            return Err(StoreError::new(
                StoreErrorKind::InvalidReport,
                format!("the record filed under {id} describes {}", meta.id),
            ));
        }
        Ok(meta)
    }

    /// Every snapshot in the store, newest analysis first.
    pub fn list(&self) -> Result<Vec<StoredMeta>> {
        let mut out = Vec::new();
        let entries = fs::read_dir(self.dir.join("objects")).map_err(|e| {
            StoreError::new(
                StoreErrorKind::Unavailable,
                format!("cannot read the store: {e}"),
            )
        })?;
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            let Some(id) = name.strip_suffix(".meta.json") else {
                continue; // the report and the index are not records
            };
            // BY ID, never through `resolve`: a reference is resolved by
            // reading this list, and resolving each id here would ask for the
            // list again.
            if let Ok(meta) = self.meta_of(id) {
                out.push(meta);
            }
        }
        // `created_at` counts whole seconds and several snapshots of one tree
        // routinely share it, so `stored_at` — written by this store, in
        // nanoseconds — is what actually orders them. The id stays last so the
        // order is total whatever happens.
        out.sort_by(|a, b| {
            b.created_at
                .cmp(&a.created_at)
                .then(b.stored_at.cmp(&a.stored_at))
                .then(a.id.cmp(&b.id))
        });
        Ok(out)
    }

    /// Point a name at a snapshot.
    pub fn set_ref(&self, name: &str, reference: &str) -> Result<String> {
        check_ref_name(name)?;
        let id = self.resolve(reference)?;
        write_atomic(&self.ref_path(name), id.as_bytes())?;
        Ok(id)
    }

    /// Every name in the store, with what it points at.
    pub fn refs(&self) -> Result<Vec<(String, String)>> {
        let mut out = Vec::new();
        let Ok(entries) = fs::read_dir(self.dir.join("refs")) else {
            return Ok(out);
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            // A write in progress is a dot-file beside the ref; it names nothing.
            if !is_ref_name(&name) {
                continue;
            }
            if let Ok(id) = fs::read_to_string(entry.path()) {
                out.push((name, id.trim().to_string()));
            }
        }
        out.sort();
        Ok(out)
    }

    /// The id a reference names: a ref name, a whole id, or an unambiguous
    /// prefix of one (eight characters or more).
    pub fn resolve(&self, reference: &str) -> Result<String> {
        let reference = reference.strip_prefix('@').unwrap_or(reference);
        if reference.is_empty() {
            return Err(StoreError::new(
                StoreErrorKind::InvalidName,
                "no snapshot named".to_string(),
            ));
        }
        // A NAME FIRST. A person who called a snapshot `base` means that one,
        // even in the unlikely event a digest starts the same way.
        if let Some(named) = self.resolve_name(reference) {
            return named;
        }
        let hex = reference.chars().all(|c| c.is_ascii_hexdigit());
        // Ids are written lower case. On a file system that ignores case the
        // file would be found under `ABC…` too, and the id handed back would
        // then not be the one the store holds.
        let lowered = reference.to_ascii_lowercase();
        if hex && self.object(&lowered).is_file() {
            return Ok(lowered);
        }
        // THEN A LABEL, the word `snapshot save --label` recorded. A person
        // who wrote it once expects to ask by it; a label several snapshots
        // carry names none of them, and the refusal says which.
        if let Some(labelled) = self.resolve_label(reference)? {
            return Ok(labelled);
        }
        if !hex {
            return Err(StoreError::new(
                StoreErrorKind::NotFound,
                format!(
                    "no snapshot is named or labelled `{reference}`: save one under that name \
                     (`muundo snapshot save --ref {reference}`), or ask about the tree as it is \
                     now (`--current DIR`, `current` over MCP; over HTTP, post `/snapshot` \
                     first)"
                ),
            ));
        }
        self.resolve_prefix(reference)
    }

    /// The snapshot a NAME points at, or `None` when nothing is named that.
    ///
    /// `Some(Err(..))` is a name that exists and points at nothing — a
    /// different answer from "no such name", and the one a reader can act on.
    fn resolve_name(&self, reference: &str) -> Option<Result<String>> {
        if !is_ref_name(reference) {
            return None;
        }
        let id = fs::read_to_string(self.ref_path(reference)).ok()?;
        let id = id.trim().to_ascii_lowercase();
        // THE FILE IS NOT TRUSTED. What a ref holds becomes a file name, so a
        // ref edited to `../../x` would read a report outside the store.
        if let Err(refused) = check_id(&id) {
            return Some(Err(StoreError::new(
                StoreErrorKind::NotFound,
                format!("`{reference}` holds no snapshot id: {refused}"),
            )));
        }
        if self.object(&id).is_file() {
            return Some(Ok(id));
        }
        Some(Err(StoreError::new(
            StoreErrorKind::NotFound,
            format!("`{reference}` points at {id}, which is not in this store"),
        )))
    }

    /// The one snapshot that carries `label`, if any does.
    fn resolve_label(&self, label: &str) -> Result<Option<String>> {
        let carrying: Vec<StoredMeta> = self
            .list()?
            .into_iter()
            .filter(|m| m.label.as_deref() == Some(label))
            .collect();
        match carrying.as_slice() {
            [] => Ok(None),
            [one] => Ok(Some(one.id.clone())),
            several => Err(StoreError::new(
                StoreErrorKind::Ambiguous,
                format!(
                    "{} snapshots carry the label `{label}`: {}; ask by id or by a name",
                    several.len(),
                    several
                        .iter()
                        .map(|m| format!("{} ({})", &m.id[..12], m.created_at))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            )),
        }
    }

    /// The snapshot of `root` as the tree is now: the newest one this store
    /// keeps for that root, when it still reads the same files with the same
    /// bytes; otherwise a new analysis, kept, which is then the newest.
    ///
    /// WHAT "THE SAME" MEANS. Every file the snapshot read hashes to what it
    /// recorded, and the walk over the tree today admits exactly those files
    /// — so a file added, removed or changed is a new analysis, and an
    /// unchanged tree costs a hash of each file and no parse. A configuration
    /// moved without a source file moving is what `verify` catches and this
    /// does not; `refreshed` says which happened.
    pub fn current(
        &self,
        root: &Path,
        options: &crate::AnalyzeOptions,
        limits: crate::verify::VerifyLimits,
        cancel: &crate::CancellationToken,
        analyze: impl FnOnce() -> crate::error::Result<AnalysisReport>,
    ) -> std::result::Result<Current, CurrentError> {
        let canonical = root
            .canonicalize()
            .map_err(|e| {
                CurrentError::Verify(crate::verify::VerifyRefusal::invalid_root(format!(
                    "cannot resolve root {}: {e}",
                    root.display()
                )))
            })?
            .to_string_lossy()
            .to_string();
        let newest = self.list()?.into_iter().find(|m| m.root == canonical);
        if let Some(meta) = newest {
            let index = self.load_index(&meta.id)?;
            if self.still_the_tree(&index, root, options, limits, cancel)? {
                return Ok(Current {
                    id: meta.id,
                    refreshed: false,
                    complete: index.complete,
                });
            }
        }
        let report = analyze().map_err(CurrentError::Analysis)?;
        let saved = self.save(&report, root, None, None)?;
        Ok(Current {
            id: saved.id,
            refreshed: true,
            complete: report.is_complete(),
        })
    }

    /// Whether the tree still holds exactly the files `index` read, each with
    /// the bytes it read.
    fn still_the_tree(
        &self,
        index: &crate::index::SnapshotIndex,
        root: &Path,
        options: &crate::AnalyzeOptions,
        limits: crate::verify::VerifyLimits,
        cancel: &crate::CancellationToken,
    ) -> std::result::Result<bool, CurrentError> {
        let walked = crate::discover_source_files(options).map_err(CurrentError::Analysis)?;
        let same_files = walked.is_complete
            && walked.files.len() == index.file_hashes.len()
            && walked
                .files
                .iter()
                .all(|f| index.file_hashes.contains_key(f));
        if !same_files {
            return Ok(false);
        }
        let found = crate::verify::freshness(&index.file_hashes, root, limits, cancel)
            .map_err(CurrentError::Verify)?;
        Ok(found.fresh)
    }

    /// The one snapshot whose id starts this way, if there is exactly one.
    fn resolve_prefix(&self, prefix: &str) -> Result<String> {
        if prefix.len() < 8 {
            return Err(StoreError::new(
                StoreErrorKind::InvalidName,
                format!("`{prefix}` is too short to name a snapshot; use eight characters or more"),
            ));
        }
        let matches: Vec<String> = self
            .list()?
            .into_iter()
            .map(|m| m.id)
            .filter(|id| id.starts_with(prefix))
            .collect();
        match matches.len() {
            1 => Ok(matches[0].clone()),
            0 => Err(StoreError::new(
                StoreErrorKind::NotFound,
                format!("no snapshot starts with `{prefix}`"),
            )),
            _ => Err(StoreError::new(
                StoreErrorKind::Ambiguous,
                format!(
                    "`{prefix}` names {} snapshots: {}",
                    matches.len(),
                    matches
                        .iter()
                        .map(|id| id[..12].to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            )),
        }
    }

    /// Keep the newest `keep` snapshots of each tree, and anything a ref pins.
    ///
    /// A PINNED SNAPSHOT IS NEVER COLLECTED. That is what makes a ref usable as
    /// a base: a comparison that works today must not stop working because
    /// somebody analysed the tree ten more times.
    pub fn prune(&self, keep: usize, max_age_days: Option<u64>) -> Result<Pruned> {
        let pinned: std::collections::HashSet<String> =
            self.refs()?.into_iter().map(|(_, id)| id).collect();
        let mut pruned = Pruned::default();
        let mut seen_per_root: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();
        let cutoff = max_age_days.map(days_ago);

        for meta in self.list()? {
            // `list` is newest first, so the count per tree is a rank.
            let rank = seen_per_root.entry(meta.root.clone()).or_insert(0);
            *rank += 1;
            let too_many = *rank > keep;
            let too_old = cutoff
                .as_ref()
                .is_some_and(|cutoff| meta.created_at.as_str() < cutoff.as_str());
            if !(too_many || too_old) {
                continue;
            }
            if pinned.contains(&meta.id) {
                pruned.kept_pinned.push(meta.id.clone());
                continue;
            }
            let _ = fs::remove_file(self.object(&meta.id));
            let _ = fs::remove_file(self.meta_path(&meta.id));
            let _ = fs::remove_file(self.index_path(&meta.id));
            pruned.freed_bytes += meta.bytes;
            pruned.removed.push(meta.id);
        }
        Ok(pruned)
    }

    /// Where a snapshot's report is written.
    fn object(&self, id: &str) -> PathBuf {
        self.dir.join("objects").join(format!("{id}.json"))
    }

    /// Where a snapshot's index is written.
    fn index_path(&self, id: &str) -> PathBuf {
        self.dir.join("objects").join(format!("{id}.index.json"))
    }

    /// Where a snapshot's record is written.
    fn meta_path(&self, id: &str) -> PathBuf {
        self.dir.join("objects").join(format!("{id}.meta.json"))
    }

    /// Where a name is written. The name is checked BEFORE this is called:
    /// it becomes a file name.
    fn ref_path(&self, name: &str) -> PathBuf {
        self.dir.join("refs").join(name)
    }
}

/// An id is 64 hex characters and nothing else — it becomes a file name.
fn check_id(id: &str) -> Result<()> {
    if id.len() == 64 && id.chars().all(|c| c.is_ascii_hexdigit()) {
        return Ok(());
    }
    Err(StoreError::new(
        StoreErrorKind::InvalidName,
        format!("`{id}` is not a snapshot id"),
    ))
}

/// Could this be a ref name? Letters, digits, dot, dash, underscore.
fn is_ref_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_')
}

/// A ref name becomes a file name, so it may not be a path.
fn check_ref_name(name: &str) -> Result<()> {
    if is_ref_name(name) {
        return Ok(());
    }
    Err(StoreError::new(
        StoreErrorKind::InvalidName,
        format!(
            "`{name}` cannot name a snapshot: use letters, digits, `.`, `-` or `_`, \
             at most 64 characters, not starting with a dot"
        ),
    ))
}

/// The record of a snapshot, from its report and the arguments of a save.
fn record(
    id: &str,
    report: &AnalysisReport,
    root: &Path,
    bytes: u64,
    label: Option<String>,
    revision: Option<String>,
) -> StoredMeta {
    StoredMeta {
        root: root
            .canonicalize()
            .unwrap_or_else(|_| root.to_path_buf())
            .to_string_lossy()
            .to_string(),
        created_at: report.extracted_at.clone(),
        engine: report.analyzer_provenance.muundo_version.clone(),
        bytes,
        label,
        revision,
        id: id.to_string(),
        stored_at: now_nanos(),
    }
}

/// Write the whole file or none of it: a reader must never meet half a report.
///
/// **Each call owns its temporary file.** The name used to be the destination
/// with its extension swapped for the process id, so two threads of one server
/// saving the same snapshot shared it — and so did the refs `v1.2` and `v1.3`,
/// whose "extensions" are `2` and `3`. One rename then moved the other's file,
/// or failed on a file already gone. The temporary is now created exclusively,
/// beside the destination so the rename stays on one filesystem, written whole,
/// flushed and closed before it replaces anything, and only this call's own
/// file is removed when something fails.
fn write_atomic(path: &Path, body: &[u8]) -> Result<()> {
    let failed = |e: std::io::Error| {
        StoreError::new(
            StoreErrorKind::Unavailable,
            format!("cannot write {}: {e}", path.display()),
        )
    };
    let (temporary, mut file) = create_temporary(path).map_err(failed)?;
    let written = file.write_all(body).and_then(|()| file.sync_all());
    drop(file);
    written
        .and_then(|()| fs::rename(&temporary, path))
        .map_err(|e| {
            let _ = fs::remove_file(&temporary);
            failed(e)
        })
}

/// A new, empty file beside `path` that no other call can be handed.
///
/// A dot-file ending in `.tmp`: `list` reads only `.meta.json` records and
/// `refs` only valid names, so neither mistakes one for a snapshot.
fn create_temporary(path: &Path) -> std::io::Result<(PathBuf, fs::File)> {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut attempts = 0;
    loop {
        let candidate = dir.join(format!(
            ".{name}.{}.{}.{}.tmp",
            std::process::id(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            now_nanos(),
        ));
        // `create_new` is the exclusivity: it fails rather than open a file
        // somebody else made, whoever they are.
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => return Ok((candidate, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && attempts < 16 => {
                attempts += 1;
            }
            Err(e) => return Err(e),
        }
    }
}

/// The timestamp `days` ago, in the same shape a report writes.
fn days_ago(days: u64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    iso_utc(now.saturating_sub(days.saturating_mul(86_400)))
}

/// Now, in nanoseconds since the epoch — the store's own record of order.
fn now_nanos() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

/// Seconds since the epoch as `YYYY-MM-DDTHH:MM:SSZ`, which sorts as text.
fn iso_utc(seconds: u64) -> String {
    let (mut days, rest) = (seconds / 86_400, seconds % 86_400);
    let (hour, minute, second) = (rest / 3600, (rest % 3600) / 60, rest % 60);
    let mut year = 1970;
    loop {
        let length = if is_leap(year) { 366 } else { 365 };
        if days < length {
            break;
        }
        days -= length;
        year += 1;
    }
    let lengths = [
        31,
        if is_leap(year) { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    let mut month = 0;
    while days >= lengths[month] {
        days -= lengths[month];
        month += 1;
    }
    format!(
        "{year:04}-{:02}-{:02}T{hour:02}:{minute:02}:{second:02}Z",
        month + 1,
        days + 1,
    )
}

/// Gregorian leap year.
fn is_leap(year: u64) -> bool {
    (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "muundo-store-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("a scratch dir");
        dir
    }

    #[test]
    fn a_ref_holding_a_path_is_refused_not_followed() {
        let dir = scratch("refpath");
        let store = Store::open(dir.join("store")).expect("a store");
        fs::write(dir.join("outside.json"), "{}").expect("a file outside");
        fs::write(dir.join("store").join("refs").join("evil"), "../../outside").expect("a ref");
        let refused = store.resolve("evil").expect_err("not an id");
        assert!(
            refused.to_string().contains("holds no snapshot id"),
            "{refused}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_name_points_at_what_each_surface_offers() {
        let dir = scratch("hint");
        let store = Store::open(&dir).expect("a store");
        let refused = store.resolve("nothere").expect_err("no such name");
        let said = refused.to_string();
        // `/query` takes no `current`: over HTTP the tree as it is goes
        // through `/snapshot`, which the hint has to say rather than name an
        // option the server refuses.
        assert!(said.contains("`/snapshot`"), "{said}");
        assert!(!said.contains("over MCP and HTTP"), "{said}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A tree, analysed.
    fn analysed(dir: &Path, body: &str) -> AnalysisReport {
        fs::write(dir.join("m.py"), body).expect("a file");
        crate::analyze(&crate::AnalyzeOptions {
            root: dir.to_path_buf(),
            ..crate::AnalyzeOptions::default()
        })
        .expect("analysis succeeds")
    }

    /// THE POINT OF THE STORE: an analysis asked for once, read back later.
    #[test]
    fn a_saved_snapshot_comes_back_as_the_report_it_was() {
        let dir = scratch("roundtrip");
        let tree = dir.join("tree");
        fs::create_dir_all(&tree).unwrap();
        let report = analysed(&tree, "def f():\n    return 1\n");
        let store = Store::open(dir.join("store")).expect("a store");

        let saved = store.save(&report, &tree, None, None).expect("saved");
        assert!(!saved.reused, "the first save writes it");
        let back = store.load(&saved.id).expect("loaded");
        assert_eq!(back.snapshot_id, report.snapshot_id);
        assert_eq!(back.entities.len(), report.entities.len());
        assert_eq!(back.file_hashes, report.file_hashes);
        let _ = fs::remove_dir_all(&dir);
    }

    /// The same analysis stored twice is stored once: same inputs, same
    /// engine, same id, same bytes.
    #[test]
    fn saving_the_same_snapshot_twice_writes_it_once() {
        let dir = scratch("idempotent");
        let tree = dir.join("tree");
        fs::create_dir_all(&tree).unwrap();
        let report = analysed(&tree, "def f():\n    return 1\n");
        let store = Store::open(dir.join("store")).expect("a store");

        let first = store.save(&report, &tree, None, None).expect("saved");
        let second = store.save(&report, &tree, None, None).expect("saved again");
        assert_eq!(first.id, second.id);
        assert!(second.reused, "nothing was rewritten");
        assert_eq!(store.list().expect("listed").len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A name is how a person says "this one is the base".
    #[test]
    fn a_ref_names_a_snapshot_and_a_bad_name_is_refused() {
        let dir = scratch("refs");
        let tree = dir.join("tree");
        fs::create_dir_all(&tree).unwrap();
        let report = analysed(&tree, "def f():\n    return 1\n");
        let store = Store::open(dir.join("store")).expect("a store");
        let saved = store.save(&report, &tree, None, None).expect("saved");

        store.set_ref("base", &saved.id).expect("named");
        assert_eq!(store.resolve("base").expect("resolved"), saved.id);
        assert_eq!(store.resolve("@base").expect("resolved"), saved.id);

        // A name that is a path is not a name.
        let refused = store.set_ref("../escape", &saved.id).expect_err("refused");
        assert_eq!(refused.kind(), StoreErrorKind::InvalidName);
        assert!(
            !dir.join("escape").exists(),
            "and nothing was written outside the store",
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// A prefix is enough, until it is not.
    #[test]
    fn a_prefix_resolves_and_a_short_one_is_refused() {
        let dir = scratch("prefix");
        let tree = dir.join("tree");
        fs::create_dir_all(&tree).unwrap();
        let report = analysed(&tree, "def f():\n    return 1\n");
        let store = Store::open(dir.join("store")).expect("a store");
        let saved = store.save(&report, &tree, None, None).expect("saved");

        assert_eq!(store.resolve(&saved.id[..12]).expect("resolved"), saved.id);
        assert_eq!(
            store.resolve(&saved.id[..4]).expect_err("refused").kind(),
            StoreErrorKind::InvalidName,
        );
        assert_eq!(
            store
                .resolve("deadbeefdeadbeef")
                .expect_err("refused")
                .kind(),
            StoreErrorKind::NotFound,
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// NEWEST FIRST HAS TO MEAN NEWEST, and `created_at` counts whole
    /// seconds — four analyses of a small tree share one. Everything that
    /// keeps or drops a snapshot reads this order.
    #[test]
    fn the_listing_is_newest_first_even_when_the_second_is_the_same() {
        let dir = scratch("order");
        let tree = dir.join("tree");
        fs::create_dir_all(&tree).unwrap();
        let store = Store::open(dir.join("store")).expect("a store");

        let mut ids = Vec::new();
        for n in 0..4 {
            let report = analysed(&tree, &format!("def f():\n    return {n}\n"));
            ids.push(store.save(&report, &tree, None, None).expect("saved").id);
        }
        let listed: Vec<String> = store
            .list()
            .expect("listed")
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(
            listed.first(),
            ids.last(),
            "the snapshot saved last must come first: {listed:?} for {ids:?}",
        );
        ids.reverse();
        assert_eq!(listed, ids, "and the whole order is the reverse of saving");
        let _ = fs::remove_dir_all(&dir);
    }

    /// A PINNED BASE SURVIVES EVERY POLICY. A comparison that works today
    /// must not stop working because the tree was analysed ten more times.
    #[test]
    fn prune_keeps_the_newest_and_never_collects_a_pinned_base() {
        let dir = scratch("prune");
        let tree = dir.join("tree");
        fs::create_dir_all(&tree).unwrap();
        let store = Store::open(dir.join("store")).expect("a store");

        let mut ids = Vec::new();
        for n in 0..4 {
            let report = analysed(&tree, &format!("def f():\n    return {n}\n"));
            let saved = store.save(&report, &tree, None, None).expect("saved");
            ids.push(saved.id);
        }
        assert_eq!(store.list().expect("listed").len(), 4);
        // The oldest is the base.
        store.set_ref("base", &ids[0]).expect("named");

        let pruned = store.prune(1, None).expect("pruned");
        let kept: Vec<String> = store
            .list()
            .expect("listed")
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert!(
            kept.contains(&ids[0]),
            "the pinned base was collected: {pruned:?}",
        );
        assert!(
            pruned.kept_pinned.contains(&ids[0]),
            "and the prune says it kept it: {pruned:?}",
        );
        assert!(kept.len() <= 2, "everything else went: {kept:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    /// A report that claims an id its own inputs do not digest to is refused.
    ///
    /// The id is an address the content derives, so taking the caller's word for
    /// it let `snapshot save --report` file a document anywhere — including a
    /// free address nobody would look at, and an address already taken.
    #[test]
    fn a_report_claiming_someone_elses_id_is_refused() {
        let dir = scratch("forged-new");
        let tree = dir.join("tree");
        fs::create_dir_all(&tree).unwrap();
        let mut report = analysed(&tree, "def f():\n    return 1\n");
        let store = Store::open(dir.join("store")).expect("a store");

        let honest = crate::snapshot::snapshot_id(&report);
        report.snapshot_id = Some("0".repeat(honest.len()));
        let refused = store
            .save(&report, &tree, None, None)
            .expect_err("a claimed id that is not its own is refused");
        assert_eq!(refused.kind(), StoreErrorKind::InvalidReport);
        assert!(
            refused.message().contains(&honest),
            "the refusal names the id the inputs actually digest to: {}",
            refused.message(),
        );
        // AND NOTHING WAS WRITTEN under either address.
        assert!(!store.object("0".repeat(honest.len()).as_str()).is_file());
        assert!(!store.object(&honest).is_file());
        let _ = fs::remove_dir_all(&dir);
    }

    /// Two reports with one id and different findings cannot both be true.
    ///
    /// The id digests the INPUTS — engine, options, source digests — and not the
    /// conclusions, so a forged document can carry a real id. `reused: true` used
    /// to be answered without looking, so the caller was told their report was
    /// kept while a different one stayed and answered every later question.
    #[test]
    fn the_same_id_with_different_findings_is_an_integrity_error() {
        let dir = scratch("forged-existing");
        let tree = dir.join("tree");
        fs::create_dir_all(&tree).unwrap();
        let report = analysed(&tree, "def f():\n    return 1\n");
        let store = Store::open(dir.join("store")).expect("a store");
        let saved = store.save(&report, &tree, None, None).expect("saved");

        let mut forged = report.clone();
        forged.entities.clear();
        let refused = store
            .save(&forged, &tree, None, None)
            .expect_err("the same inputs cannot have produced both");
        assert_eq!(refused.kind(), StoreErrorKind::InvalidReport);
        assert!(
            refused.message().contains("different findings"),
            "and it says why: {}",
            refused.message(),
        );
        // THE ORIGINAL IS UNTOUCHED, which is the other half of the answer.
        assert_eq!(
            store.load(&saved.id).expect("still there").entities.len(),
            report.entities.len(),
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// A stored object nobody can open is written over, not reported as reused.
    ///
    /// An interrupted save leaves one. `reused: true` was answered without
    /// looking, so the caller was told their report was kept while the store held
    /// something unopenable — and every later question about that snapshot failed.
    #[test]
    fn an_unreadable_object_is_rewritten_rather_than_reused() {
        let dir = scratch("half-written");
        let tree = dir.join("tree");
        fs::create_dir_all(&tree).unwrap();
        let report = analysed(&tree, "def f():\n    return 1\n");
        let store = Store::open(dir.join("store")).expect("a store");
        let saved = store.save(&report, &tree, None, None).expect("saved");

        // Truncate it the way an interrupted write would.
        fs::write(store.object(&saved.id), br#"{"version":"0.1.0","entit"#).unwrap();
        assert!(
            store.load(&saved.id).is_err(),
            "it really is unreadable now"
        );

        let again = store
            .save(&report, &tree, None, None)
            .expect("the honest report is saved again");
        assert!(
            !again.reused,
            "an unreadable object is not a reuse: {again:?}",
        );
        let back = store.load(&again.id).expect("and it is readable again");
        assert_eq!(back.entities.len(), report.entities.len());
        let _ = fs::remove_dir_all(&dir);
    }

    /// An index file that is not the one asked for is not used.
    ///
    /// It records the snapshot it was built from. One whose `snapshot_id` is
    /// another answers every question about the wrong tree, and nothing said so.
    /// The report beside it is the source of truth, so the index is rebuilt.
    #[test]
    fn an_index_naming_another_snapshot_is_rebuilt() {
        let dir = scratch("wrong-index");
        let tree = dir.join("tree");
        fs::create_dir_all(&tree).unwrap();
        let report = analysed(
            &tree,
            "def f():\n    return 1\n\n\ndef g():\n    return f()\n",
        );
        let store = Store::open(dir.join("store")).expect("a store");
        let saved = store.save(&report, &tree, None, None).expect("saved");

        let mut index = crate::index::SnapshotIndex::build(&report);
        index.snapshot_id = "f".repeat(saved.id.len());
        index.entities.clear();
        fs::write(
            store.index_path(&saved.id),
            serde_json::to_vec(&index).unwrap(),
        )
        .unwrap();

        let loaded = store.load_index(&saved.id).expect("an index");
        assert_eq!(
            loaded.snapshot_id, saved.id,
            "it names the snapshot asked for"
        );
        assert!(
            !loaded.entities.is_empty(),
            "and it was rebuilt from the report rather than trusted",
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// A truncated or empty index file is rebuilt, not read.
    ///
    /// The store is this process's own directory, but a file on disk is still a
    /// document: an interrupted write leaves half of one, and the whole file used
    /// to be loaded into memory before anything looked at it.
    #[test]
    fn a_broken_index_file_is_rebuilt_rather_than_read() {
        let dir = scratch("broken-index");
        let tree = dir.join("tree");
        fs::create_dir_all(&tree).unwrap();
        let report = analysed(&tree, "def f():\n    return 1\n");
        let store = Store::open(dir.join("store")).expect("a store");
        let saved = store.save(&report, &tree, None, None).expect("saved");

        for broken in [br#"{"version":1,"snapshot"#.to_vec(), Vec::new()] {
            fs::write(store.index_path(&saved.id), &broken).unwrap();
            let loaded = store.load_index(&saved.id).expect("an index all the same");
            assert_eq!(loaded.snapshot_id, saved.id);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// A saved snapshot, plus the store holding it, in a scratch directory.
    fn stored(tag: &str, body: &str) -> (PathBuf, PathBuf, AnalysisReport, Store, Saved) {
        let dir = scratch(tag);
        let tree = dir.join("tree");
        fs::create_dir_all(&tree).unwrap();
        let report = analysed(&tree, body);
        let store = Store::open(dir.join("store")).expect("a store");
        let saved = store.save(&report, &tree, None, None).expect("saved");
        (dir, tree, report, store, saved)
    }

    /// THE CALLER'S CEILING HOLDS WHATEVER STATE THE INDEX IS IN.
    ///
    /// A missing, broken or oversized index used to send the question to the
    /// report, read under the engine's own ceiling — so a limit of zero bought
    /// the whole report's cost. Each state is now either answered within the
    /// limit or refused as `snapshot_too_large`, and a refusal writes nothing.
    #[test]
    fn a_small_ceiling_is_kept_whatever_state_the_index_is_in() {
        let (dir, _tree, _report, store, saved) = stored(
            "ceiling",
            "def f():\n    return 1\n\n\ndef g():\n    return f()\n",
        );
        let index_path = store.index_path(&saved.id);
        let index_bytes = fs::metadata(&index_path).unwrap().len();
        let report_bytes = fs::metadata(store.object(&saved.id)).unwrap().len();
        let good_index = fs::read(&index_path).unwrap();

        // Zero, and a ceiling that holds the index file but not a rebuild.
        let small = index_bytes.max(report_bytes * INDEX_REBUILD_RATIO / INDEX_RESIDENT_RATIO - 1);
        assert!(
            small >= index_bytes,
            "the small ceiling still holds the index file"
        );

        // Present and within the ceiling: answered.
        assert!(store.load_index_within(&saved.id, small).is_ok());
        // Present, any ceiling below its size: refused, not rebuilt.
        for limit in [0, index_bytes - 1] {
            let refused = store
                .load_index_within(&saved.id, limit)
                .expect_err("an index over the ceiling is refused");
            assert_eq!(refused.kind(), StoreErrorKind::TooLarge, "{refused}");
            assert_eq!(refused.code(), "snapshot_too_large");
        }

        // Missing, and corrupt: a rebuild that does not fit is refused, and
        // writes no index.
        for broken in [None, Some(br#"{"version":1,"snaps"#.to_vec())] {
            match &broken {
                None => fs::remove_file(&index_path).unwrap(),
                Some(body) => fs::write(&index_path, body).unwrap(),
            }
            for limit in [0, small] {
                let refused = store
                    .load_index_within(&saved.id, limit)
                    .expect_err("a rebuild over the ceiling is refused");
                assert_eq!(refused.kind(), StoreErrorKind::TooLarge, "{refused}");
                assert_eq!(
                    fs::read(&index_path).ok(),
                    broken,
                    "and nothing was rebuilt behind the refusal",
                );
            }
            // A ceiling that fits the rebuild answers, and puts the index back.
            let roomy = report_bytes * INDEX_REBUILD_RATIO;
            let rebuilt = store.load_index_within(&saved.id, roomy).expect("rebuilt");
            assert_eq!(rebuilt.snapshot_id, saved.id);
            assert_eq!(fs::read(&index_path).unwrap(), good_index);
        }

        // Oversized on disk: refused even when a rebuild would fit, because a
        // rebuild yields the same size again.
        let mut padded = good_index.clone();
        padded.extend(std::iter::repeat_n(b' ', 4096));
        fs::write(&index_path, &padded).unwrap();
        let ceiling = good_index.len() as u64 + 1;
        let refused = store
            .load_index_within(&saved.id, ceiling)
            .expect_err("an oversized file is refused");
        assert_eq!(refused.kind(), StoreErrorKind::TooLarge, "{refused}");
        assert_eq!(fs::read(&index_path).unwrap(), padded, "and left alone");
        let _ = fs::remove_dir_all(&dir);
    }

    /// Many questions at once against a missing index: each one either
    /// rebuilds within its ceiling or is refused, and none of them collides
    /// with another's write.
    #[test]
    fn concurrent_rebuilds_respect_the_ceiling_and_do_not_collide() {
        let (dir, _tree, _report, store, saved) =
            stored("rebuild-race", "def f():\n    return 1\n");
        let index_path = store.index_path(&saved.id);
        let report_bytes = fs::metadata(store.object(&saved.id)).unwrap().len();
        let good_index = fs::read(&index_path).unwrap();

        for (limit, fits) in [(0, false), (report_bytes * INDEX_REBUILD_RATIO, true)] {
            let _ = fs::remove_file(&index_path);
            let barrier = std::sync::Barrier::new(8);
            std::thread::scope(|scope| {
                for _ in 0..8 {
                    scope.spawn(|| {
                        barrier.wait();
                        let answer = store.load_index_within(&saved.id, limit);
                        match (fits, answer) {
                            (true, Ok(index)) => assert_eq!(index.snapshot_id, saved.id),
                            (false, Err(e)) => assert_eq!(e.kind(), StoreErrorKind::TooLarge),
                            (_, other) => panic!("limit {limit}: {:?}", other.map(|_| ())),
                        }
                    });
                }
            });
            if fits {
                assert_eq!(fs::read(&index_path).unwrap(), good_index);
            } else {
                assert!(!index_path.exists(), "a refused rebuild wrote an index");
            }
        }
        assert_no_temporaries(&store);
        let _ = fs::remove_dir_all(&dir);
    }

    /// No write left a temporary file behind.
    fn assert_no_temporaries(store: &Store) {
        for sub in ["objects", "refs"] {
            let left: Vec<String> = fs::read_dir(store.dir().join(sub))
                .unwrap()
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|name| name.ends_with(".tmp") || name.contains(".tmp"))
                .collect();
            assert!(left.is_empty(), "temporaries left in {sub}: {left:?}");
        }
    }

    /// TWO WRITERS, ONE DESTINATION. Both used to write the same temporary
    /// file, named after the destination and the process — so one rename moved
    /// the other's half-written bytes, or failed on a file already moved.
    #[test]
    fn concurrent_writes_to_one_destination_each_land_whole() {
        let dir = scratch("write-race");
        let target = dir.join("one.json");
        let bodies: Vec<Vec<u8>> = (0..8u8)
            .map(|n| vec![b'a' + n; 64 * 1024 + usize::from(n)])
            .collect();
        let barrier = std::sync::Barrier::new(bodies.len());
        std::thread::scope(|scope| {
            for body in &bodies {
                let (barrier, target) = (&barrier, &target);
                scope.spawn(move || {
                    barrier.wait();
                    for _ in 0..50 {
                        write_atomic(target, body).expect("every write succeeds");
                    }
                });
            }
        });
        let landed = fs::read(&target).unwrap();
        assert!(
            bodies.contains(&landed),
            "the file is one writer's whole body, not a mix",
        );
        let names: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["one.json".to_string()], "no temporary is left");
        let _ = fs::remove_dir_all(&dir);
    }

    /// `v1.2` and `v1.3` ARE TWO NAMES. Swapping the "extension" for the
    /// process id gave both refs the temporary `v1.tmp<pid>`, so naming one
    /// while naming the other failed or crossed them.
    #[test]
    fn concurrent_dotted_ref_names_do_not_share_a_temporary() {
        let (dir, tree, _report, store, first) = stored("dotted-refs", "def f():\n    return 1\n");
        let second = store
            .save(
                &analysed(&tree, "def f():\n    return 2\n"),
                &tree,
                None,
                None,
            )
            .expect("a second snapshot");
        let names = ["v1.2", "v1.3", "v1.4", "v1.5"];
        let barrier = std::sync::Barrier::new(names.len());
        std::thread::scope(|scope| {
            for (n, name) in names.iter().enumerate() {
                let (barrier, store) = (&barrier, &store);
                let id = if n % 2 == 0 { &first.id } else { &second.id };
                scope.spawn(move || {
                    barrier.wait();
                    for _ in 0..50 {
                        store.set_ref(name, id).expect("every name is written");
                    }
                });
            }
        });
        let refs = store.refs().expect("refs");
        let expected: Vec<(String, String)> = names
            .iter()
            .enumerate()
            .map(|(n, name)| {
                let id = if n % 2 == 0 { &first.id } else { &second.id };
                (name.to_string(), id.clone())
            })
            .collect();
        assert_eq!(refs, expected, "each name points where it was told to");
        assert_no_temporaries(&store);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A SAVE INTERRUPTED AFTER THE REPORT, RETRIED, IS WHOLE AGAIN.
    ///
    /// The report is written first, so an interrupted save leaves only it. The
    /// retry found a matching report and answered `reused: true` — while the
    /// snapshot had no record, so `list`, a prefix and `prune` could not see it,
    /// and it was never collected.
    #[test]
    fn a_retried_save_repairs_what_an_interrupted_one_left_out() {
        let (dir, tree, report, store, saved) = stored("interrupted", "def f():\n    return 1\n");
        fs::remove_file(store.meta_path(&saved.id)).unwrap();
        fs::remove_file(store.index_path(&saved.id)).unwrap();
        assert!(store.list().unwrap().is_empty(), "the orphan is invisible");
        assert!(store.resolve(&saved.id[..12]).is_err());

        let again = store.save(&report, &tree, None, None).expect("retried");
        assert!(again.reused, "the report itself was kept: {again:?}");
        let listed = store.list().expect("listed");
        assert_eq!(listed.len(), 1, "{listed:?}");
        assert_eq!(listed[0].id, saved.id);
        assert_eq!(
            listed[0].bytes,
            fs::metadata(store.object(&saved.id)).unwrap().len()
        );
        assert_eq!(store.resolve(&saved.id[..12]).expect("by prefix"), saved.id);
        assert!(store.index_path(&saved.id).is_file(), "the index is back");

        // And it is collected like any other once something newer exists.
        let newer = store
            .save(
                &analysed(&tree, "def f():\n    return 2\n"),
                &tree,
                None,
                None,
            )
            .expect("a newer snapshot");
        let pruned = store.prune(1, None).expect("pruned");
        assert_eq!(pruned.removed, vec![saved.id.clone()], "{pruned:?}");
        for path in [
            store.object(&saved.id),
            store.meta_path(&saved.id),
            store.index_path(&saved.id),
        ] {
            assert!(!path.exists(), "{} survived the prune", path.display());
        }
        assert_eq!(store.resolve(&newer.id[..12]).expect("kept"), newer.id);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A record that is there and sound is kept by a retried save: its label is
    /// what a person already reads. A broken one is replaced.
    #[test]
    fn a_retried_save_keeps_a_sound_record_and_replaces_a_broken_one() {
        let dir = scratch("keep-record");
        let tree = dir.join("tree");
        fs::create_dir_all(&tree).unwrap();
        let report = analysed(&tree, "def f():\n    return 1\n");
        let store = Store::open(dir.join("store")).expect("a store");
        let saved = store
            .save(&report, &tree, Some("first".into()), Some("abc".into()))
            .expect("saved");
        fs::remove_file(store.index_path(&saved.id)).unwrap();

        store
            .save(&report, &tree, Some("second".into()), None)
            .expect("retried");
        let meta = store.meta(&saved.id).expect("a record");
        assert_eq!(meta.label.as_deref(), Some("first"));
        assert_eq!(meta.revision.as_deref(), Some("abc"));
        assert!(store.index_path(&saved.id).is_file());

        fs::write(store.meta_path(&saved.id), b"{not json").unwrap();
        store
            .save(&report, &tree, Some("second".into()), None)
            .expect("retried");
        let meta = store.meta(&saved.id).expect("a record again");
        assert_eq!(meta.label.as_deref(), Some("second"));
        let _ = fs::remove_dir_all(&dir);
    }

    /// The remote sentence is fixed per kind and names no path; the local one
    /// still does, because a person on their own machine needs it.
    #[test]
    fn a_remote_message_never_names_the_store() {
        let dir = scratch("public-message");
        let blocker = dir.join("SENTINEL-not-a-directory");
        fs::write(&blocker, b"a file").unwrap();
        let refused = Store::open(blocker.join("store")).expect_err("cannot open");
        assert_eq!(refused.kind(), StoreErrorKind::Unavailable);
        assert!(
            refused.message().contains("SENTINEL"),
            "the local detail stays"
        );
        for kind in StoreErrorKind::ALL {
            let public = kind.public_message();
            assert!(!public.contains('/') && !public.contains('\\'), "{public}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// Every code the store answers is in the published reference. A code
    /// nobody can look up is a promise nobody can keep.
    #[test]
    fn every_store_code_is_in_the_published_reference() {
        let reference =
            fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../docs/REFERENCE.md"))
                .expect("the published reference is beside this crate");
        for kind in StoreErrorKind::ALL {
            assert!(
                reference.contains(&format!("`{}`", kind.code())),
                "the reference does not explain `{}`",
                kind.code(),
            );
        }
    }

    /// The store is never inside the tree it describes — a store under the
    /// root would be read by the next analysis and change the snapshot.
    #[test]
    fn the_default_store_is_not_in_any_tree() {
        let dir = Store::default_dir();
        assert!(
            dir.ends_with("muundo/snapshots"),
            "an unexpected default: {}",
            dir.display(),
        );
    }

    /// The timestamp helper is a calendar, not an approximation: prune
    /// compares it as text, so a wrong month deletes the wrong snapshots.
    #[test]
    fn the_timestamp_helper_is_a_calendar() {
        assert_eq!(iso_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(iso_utc(86_399), "1970-01-01T23:59:59Z");
        assert_eq!(iso_utc(86_400), "1970-01-02T00:00:00Z");
        // 2024-02-29, a leap day, at noon.
        assert_eq!(iso_utc(1_709_208_000), "2024-02-29T12:00:00Z");
        assert_eq!(iso_utc(1_788_912_000), "2026-09-09T00:00:00Z");
        assert_eq!(iso_utc(1_789_905_168), "2026-09-20T11:52:48Z");
    }
}
