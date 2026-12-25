//! Verification: re-read what a report rests on, and re-run the analysis.
//!
//! IT LIVED IN THE COMMAND LINE, WHICH MADE IT THE ONE THING NOBODY ELSE COULD
//! CALL. An agent over MCP and a service over HTTP could ask muundo to analyse
//! a tree and could not ask it to check an answer — the operation the product
//! is built around. The engine is here so every surface runs the same code,
//! with the same ceilings, and answers the same verdict.
//!
//! # What a verification is
//!
//! 1. The report's own id is checked against its own inputs, before a file is
//!    opened (`AnalysisReport::check_verifiable`).
//! 2. Every file and configuration the report lists is re-read and re-hashed,
//!    and every place it recorded an ABSENCE is checked to be absent still.
//! 3. Only if all of that held, the analysis is re-run from the report's own
//!    recorded options and compared field by field. A hash cannot see a metric
//!    edited while its file's bytes were left alone, or a file added since.
//!
//! The verdict says which of the three happened, and
//! [`Reproduction`] says whether step 3 ran at all — an empty divergence list
//! from a step that never ran is the defect this type exists to prevent.
//!
//! # Bounded, because the report is untrusted
//!
//! A report is a document someone hands you: it names the files to hash and
//! the options to replay. [`VerifyLimits`] bounds both, the cheapest refusal is
//! made first, and the replay is clamped to what is left.

use std::io::Read;
use std::path::{Path, PathBuf};

use crate::analyzer::{AnalysisPlan, AnalyzeOptions};
use crate::models::AnalysisReport;
use crate::parser::TsStateflowStrategy;
use serde::Serialize;
use serde_json::json;

/// Why a verification could not be performed.
///
/// A REFUSAL IS NOT A VERDICT. "This report is not a report", "this root does
/// not resolve" and "checking it would cost more than the operator allows" all
/// mean *nothing was proven*, and a caller must be able to tell them from
/// `verified: false`, which means *it was checked and the answer is no*. Every
/// surface maps these to its own shape — an exit code, an HTTP status, an MCP
/// error — and keeps the distinction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyRefusal {
    /// The stable code. Never reworded once published.
    kind: VerifyRefusalKind,
    /// The sentence, which may be reworded freely.
    message: String,
}

/// Which refusal it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerifyRefusalKind {
    /// The document is not a report this build can check: malformed, a schema
    /// it does not know, claims its own manifest does not cover, or an id that
    /// is not the id of its own inputs.
    InvalidReport,
    /// The root does not resolve, or the report needs a containment boundary
    /// that was not supplied.
    InvalidRoot,
    /// Checking it would cost more than the configured ceilings allow.
    WorkloadTooLarge,
    /// The caller went away, or the surface timed the request out, while the
    /// verifier was still reading. Nothing was proven and nothing is claimed.
    ///
    /// The spelling is the engine's own `cancelled`, because it is the same
    /// event an analysis reports — one word for one thing.
    Cancelled,
}

impl VerifyRefusalKind {
    /// The wire spelling, identical to the one the CLI has published since it
    /// was the only surface.
    pub const fn code(self) -> &'static str {
        match self {
            Self::InvalidReport => "invalid_report",
            Self::InvalidRoot => "invalid_root",
            Self::WorkloadTooLarge => "verification_workload_too_large",
            Self::Cancelled => "cancelled",
        }
    }
}

impl VerifyRefusal {
    /// The document is not a checkable report.
    pub fn invalid_report(message: impl Into<String>) -> Self {
        Self {
            kind: VerifyRefusalKind::InvalidReport,
            message: message.into(),
        }
    }

    /// The root, or the boundary it needs, is not usable.
    pub fn invalid_root(message: impl Into<String>) -> Self {
        Self {
            kind: VerifyRefusalKind::InvalidRoot,
            message: message.into(),
        }
    }

    /// The caller went away while the verifier was still reading.
    pub fn cancelled() -> Self {
        Self {
            kind: VerifyRefusalKind::Cancelled,
            message: "the verification was stopped before it finished".to_string(),
        }
    }

    /// Checking it would cost more than the configured ceilings allow.
    pub fn workload_too_large(message: impl Into<String>) -> Self {
        Self {
            kind: VerifyRefusalKind::WorkloadTooLarge,
            message: message.into(),
        }
    }

    /// Which refusal this is.
    pub fn kind(&self) -> VerifyRefusalKind {
        self.kind
    }

    /// Its stable code.
    pub fn code(&self) -> &'static str {
        self.kind.code()
    }

    /// Its sentence.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl std::fmt::Display for VerifyRefusal {
    /// The sentence, so a refusal prints as what it says.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// What a verification may spend on an UNTRUSTED document.
///
/// The report names the files to hash and the options to replay, so both are
/// bounded before either is acted on. Each surface fills these from its own
/// configuration — the command line from `MUUNDO_MAX_VERIFY_*`, a server from
/// its own — and the engine enforces them identically.
#[derive(Debug, Clone, Copy)]
pub struct VerifyLimits {
    /// How many inputs the report may name: source files, configurations, and
    /// the places a configuration had to stay absent, counted together —
    /// because all three are re-opened.
    pub max_files: usize,
    /// How many bytes may be hashed in all, across the whole run. The replay
    /// then reads from what is left, so the two phases share one ceiling.
    pub max_verify_total_bytes: u64,
    /// The most source bytes the REPLAY may read.
    ///
    /// Separate from the hash budget above, because a surface reserves memory
    /// for the replay and only for the replay. Hashing streams a file and holds
    /// none of it; the re-analysis holds the tree. A server that admitted a
    /// verification against a 64 MiB reservation was replaying up to the
    /// report's own recorded ceiling — 8 GiB by default — under that
    /// reservation.
    pub max_replay_total_bytes: u64,
    /// The most files the replay may walk.
    pub max_replay_file_count: usize,
    /// The largest single file the replay may read.
    pub max_replay_file_size: u64,
}

impl Default for VerifyLimits {
    /// The published defaults: 200 000 inputs and 8 GiB hashed, and a replay
    /// bounded by the same two numbers — which is what the verifier did before
    /// the replay had limits of its own, so the command line is unchanged.
    fn default() -> Self {
        Self {
            max_files: DEFAULT_MAX_VERIFY_FILE_COUNT,
            max_verify_total_bytes: DEFAULT_MAX_VERIFY_TOTAL_BYTES,
            max_replay_total_bytes: DEFAULT_MAX_VERIFY_TOTAL_BYTES,
            max_replay_file_count: DEFAULT_MAX_VERIFY_FILE_COUNT,
            max_replay_file_size: DEFAULT_MAX_VERIFY_TOTAL_BYTES,
        }
    }
}

/// What a verification found. One shape, whichever surface asked.
#[derive(Debug, Clone, Serialize)]
pub struct Verdict {
    /// `true` only when every re-read claim held AND a fresh analysis ran and
    /// matched every source-derived field.
    pub verified: bool,
    /// How many inputs the report named: source, configurations, and the
    /// places one had to stay absent. A count of only the source files would
    /// understate what the verdict rests on.
    pub checked: usize,
    /// How many of those are source files.
    pub checked_source: usize,
    /// How many are configurations that were read.
    pub checked_configuration: usize,
    /// How many are places re-checked as still holding no configuration.
    pub checked_configuration_absent: usize,
    /// Files whose bytes no longer hash to what the report recorded.
    pub mismatches: Vec<serde_json::Value>,
    /// Files the report names that are no longer there.
    pub missing: Vec<String>,
    /// Files that could not be read, with the cause.
    pub errors: Vec<serde_json::Value>,
    /// What the fresh analysis did, and why — see [`Reproduction`].
    pub reproduction: ReproductionReport,
    /// Which source-derived fields the fresh analysis produced differently.
    pub divergent_fields: Vec<String>,
}

/// The reproduction state, as a verdict carries it: a state to branch on and a
/// code to explain it, rendered from one value.
#[derive(Debug, Clone, Serialize)]
pub struct ReproductionReport {
    /// `matched`, `diverged` or `not_attempted`.
    pub state: &'static str,
    /// The stable reason code behind that state.
    pub reason: &'static str,
}

impl From<Reproduction> for ReproductionReport {
    /// The two views of one value: the state to branch on, the code to
    /// explain it.
    fn from(reproduction: Reproduction) -> Self {
        Self {
            state: reproduction.state(),
            reason: reproduction.code(),
        }
    }
}

/// Is a snapshot still the tree it describes?
#[derive(Debug, Clone, Serialize)]
pub struct Freshness {
    /// True when every file the snapshot listed is there and unchanged.
    pub fresh: bool,
    /// How many files were re-read.
    pub checked: usize,
    /// Files whose bytes no longer hash to what the snapshot recorded.
    pub changed: Vec<String>,
    /// Files the snapshot names that are no longer there.
    pub missing: Vec<String>,
    /// Files that could not be read, with the cause.
    pub errors: Vec<serde_json::Value>,
    /// WHAT THIS CHECK CANNOT SEE, said every time it answers.
    pub caveat: &'static str,
}

/// The sentence [`Freshness::caveat`] carries. It is not a footnote: a cheap
/// check that hides what it skipped is worse than no check.
const FRESHNESS_CAVEAT: &str = "only the files this snapshot listed were re-read:      a file ADDED since is invisible here, and so is anything the analysis would      now say differently about unchanged bytes. `verify` answers both.";

/// Re-read the files a snapshot listed and say whether they still match.
///
/// THE CHEAP HALF OF A VERIFICATION, and it exists because the expensive half
/// is an analysis. This opens and hashes what the manifest names — 0.003 s for
/// muundo's own `core/` — and answers the one question a caller with a stored
/// snapshot actually asks: is it still worth reading?
///
/// It is NOT a verification and never claims to be. A file added since is not
/// in the manifest, so nothing here looks at it; a metric edited while its
/// file's bytes were left alone reproduces perfectly. Both are `verify`'s job,
/// and the caveat travels with every answer so nobody has to remember this
/// paragraph.
pub fn freshness(
    manifest: &std::collections::BTreeMap<String, String>,
    root: &Path,
    limits: VerifyLimits,
    cancel: &crate::CancellationToken,
) -> std::result::Result<Freshness, VerifyRefusal> {
    if manifest.len() > limits.max_files {
        return Err(VerifyRefusal::workload_too_large(format!(
            "the snapshot lists {} files, exceeding the {} the verifier allows \
             (raise MUUNDO_MAX_VERIFY_FILE_COUNT)",
            manifest.len(),
            limits.max_files,
        )));
    }
    let pinned = crate::verify_path::PinnedRoot::pin(root).map_err(|e| {
        VerifyRefusal::invalid_root(format!("cannot resolve root {}: {e}", root.display()))
    })?;
    let mut budget = limits.max_verify_total_bytes;
    let mut found = Freshness {
        fresh: true,
        checked: 0,
        changed: Vec::new(),
        missing: Vec::new(),
        errors: Vec::new(),
        caveat: FRESHNESS_CAVEAT,
    };
    for (path, recorded) in manifest {
        found.checked += 1;
        match hash_file_streaming(path, &pinned, &mut budget, cancel)? {
            HashOutcome::Digest(digest) if &digest == recorded => {}
            HashOutcome::Digest(_) => found.changed.push(path.clone()),
            HashOutcome::Missing => found.missing.push(path.clone()),
            HashOutcome::Unreadable(cause) => found.errors.push(json!({
                "file": path,
                "error": cause,
            })),
        }
    }
    found.fresh = found.changed.is_empty() && found.missing.is_empty() && found.errors.is_empty();
    Ok(found)
}

/// Check a report against a tree: re-read what it lists, then re-run the
/// analysis and compare.
///
/// `workspace_base` is the containment boundary a report produced with one
/// WIDER than its root needs re-supplied; a report whose boundary was its own
/// root passes `None`.
///
/// The order is the cheapest refusal first, and it matters: a document that
/// will be refused must not be able to buy work with its own claims.
///
/// `cancel` stops the replay. A verification costs about what an analysis
/// costs, so a surface that can drop a request has to be able to stop one.
pub fn verify(
    report: &AnalysisReport,
    root: &Path,
    workspace_base: Option<&Path>,
    limits: VerifyLimits,
    cancel: &crate::CancellationToken,
) -> Result<Verdict, VerifyRefusal> {
    // CHEAPEST REFUSAL FIRST. A manifest bigger than the configured workload is
    // refused before any claim is looked at: walking the claims of a report we
    // are about to refuse is work an untrusted document got for free.
    let claimed_absences: usize = report
        .config_selections
        .iter()
        .chain(&report.module_selections)
        .chain(&report.composer_selections)
        .map(|s| s.candidates.len())
        .sum();
    let claimed_inputs = report.file_hashes.len() + report.config_inputs.len() + claimed_absences;
    if claimed_inputs > limits.max_files {
        return Err(VerifyRefusal::workload_too_large(format!(
            "report references {} files, exceeding the {} the verifier allows \
             (raise MUUNDO_MAX_VERIFY_FILE_COUNT to verify more files)",
            claimed_inputs, limits.max_files,
        )));
    }

    // STRUCTURE before work: a report whose claims its own manifest does not
    // cover cannot be verified, and hashing what it did list would answer a
    // narrower question while looking like the whole one.
    report
        .check_verifiable()
        .map_err(VerifyRefusal::invalid_report)?;

    // The file-count cap was applied above, before the claim walk. What is left
    // to bound is the bytes hashed.
    let mut budget = limits.max_verify_total_bytes;
    // The root anchor for the beneath-resolved opens: resolved and OPENED once,
    // and every file below is opened from that directory — never from its name
    // again. Keeping only the canonical path meant reopening it per file, so a
    // root swapped for a symlink mid-run sent the next open, and the digest a
    // mismatch prints, to another tree.
    let pinned = crate::verify_path::PinnedRoot::pin(root).map_err(|e| {
        VerifyRefusal::invalid_root(format!("cannot resolve root {}: {e}", root.display()))
    })?;

    let mut findings = VerifyFindings::default();
    findings.probe_absent_configurations(
        &report.config_selections,
        &[
            report.module_selections.as_slice(),
            &report.composer_selections,
        ]
        .concat(),
        &pinned,
    );
    findings.hash_configuration_inputs(&report.config_inputs, &pinned, &mut budget, cancel)?;
    findings.hash_source_files(report, &pinned, &mut budget, cancel)?;

    // Beyond re-hashing what the report LISTED: REPRODUCE it. Only when the
    // hash checks passed — if re-reading already found a mismatch, a missing
    // file or a read error, the verdict is already "no" and a replay could only
    // confirm it, so it is skipped and the verdict SAYS it was skipped.
    // `budget` now holds what is left after hashing, so the two phases stay
    // under one ceiling.
    let (reproduction, divergent) = if let Some(refused) = replay_refused(report, &findings) {
        (refused, Vec::new())
    } else {
        // BEFORE THE REPLAY. A file this verifier cannot open is a ceiling of
        // ours, and running the replay first would answer `verified: false` and
        // name the tree.
        findings.too_big_for_the_replay(&limits)?;
        reproduce_and_compare(report, root, budget, workspace_base, &limits, cancel)?
    };

    Ok(Verdict {
        verified: findings.all_claims_hold() && reproduction.is_match(),
        checked: claimed_inputs,
        checked_source: report.file_hashes.len(),
        checked_configuration: report.config_inputs.len(),
        checked_configuration_absent: claimed_absences,
        mismatches: findings.mismatches,
        missing: findings.missing,
        errors: findings.errors,
        reproduction: reproduction.into(),
        divergent_fields: divergent,
    })
}

/// The configuration evidence a report carries for a verifier: what it read,
/// and where it found nothing. Kept on its own beside a report served again
/// (see `report_store`).
#[derive(Debug, Default, Serialize, serde::Deserialize)]
pub(crate) struct ConfigurationEvidence {
    pub(crate) inputs: Vec<crate::models::ConfigInput>,
    pub(crate) selections: Vec<crate::models::ConfigSelection>,
    pub(crate) module_selections: Vec<crate::models::ConfigSelection>,
    /// The `composer.json` walk, kept apart from the `go.mod` one; absent
    /// from evidence kept before PHP was read.
    #[serde(default)]
    pub(crate) composer_selections: Vec<crate::models::ConfigSelection>,
}

impl ConfigurationEvidence {
    /// The evidence `report` carries.
    pub(crate) fn of(report: &AnalysisReport) -> Self {
        ConfigurationEvidence {
            inputs: report.config_inputs.clone(),
            selections: report.config_selections.clone(),
            module_selections: report.module_selections.clone(),
            composer_selections: report.composer_selections.clone(),
        }
    }

    /// Whether it still holds under `root`: each place it found no
    /// configuration is still empty, and each configuration it read still
    /// hashes to what it recorded.
    pub(crate) fn holds(&self, root: &Path) -> bool {
        let Ok(pinned) = crate::verify_path::PinnedRoot::pin(root) else {
            return false;
        };
        let mut findings = VerifyFindings::default();
        findings.probe_absent_configurations(
            &self.selections,
            &[self.module_selections.as_slice(), &self.composer_selections].concat(),
            &pinned,
        );
        let mut budget = DEFAULT_MAX_VERIFY_TOTAL_BYTES;
        findings
            .hash_configuration_inputs(
                &self.inputs,
                &pinned,
                &mut budget,
                &crate::CancellationToken::new(),
            )
            .is_ok()
            && findings.all_claims_hold()
    }
}

/// Fixed streaming buffer for verification hashing — a referenced source file is
/// hashed chunk-by-chunk through this, never loaded whole into memory.
pub const VERIFY_HASH_BUF_BYTES: usize = 64 * 1024;
/// Default cap on the TOTAL bytes hashed across a whole `verify` run — bounds
/// runtime (not just per-file memory). Override via `MUUNDO_MAX_VERIFY_TOTAL_BYTES`.
pub const DEFAULT_MAX_VERIFY_TOTAL_BYTES: u64 = 8 * 1024 * 1024 * 1024;
/// Default cap on the number of files a report may reference for verification.
/// Override via `MUUNDO_MAX_VERIFY_FILE_COUNT`.
pub const DEFAULT_MAX_VERIFY_FILE_COUNT: usize = 200_000;

/// What hashing one file the report names found.
#[cfg_attr(test, derive(Debug))]
pub enum HashOutcome {
    /// The file was read whole: its BLAKE3 digest, in hex.
    Digest(String),
    /// The file does not exist (`ErrorKind::NotFound` on open) — the one case a
    /// report legitimately describes as "missing".
    Missing,
    /// The file exists (or its status is unknown) but could not be opened or
    /// read — permission denied, I/O/storage failure, path is a directory, …
    /// Carries the cause so the verification report distinguishes real failures
    /// from absence instead of concealing them as "missing".
    Unreadable(String),
}

/// Stream a file through BLAKE3 with a FIXED-size buffer, returning its hex
/// digest — the whole file is never allocated in memory. `remaining_budget` caps
/// the TOTAL bytes hashed across the verification: it is decremented as bytes are
/// read, and running out is an explicit verification-workload-limit error
/// (propagated), keeping runtime bounded. An absent file yields `Missing`; any
/// OTHER open/read failure yields `Unreadable(cause)` — never silently folded
/// into `Missing`.
///
/// The path comes from the REPORT (untrusted): it is validated BEFORE any
/// open (containment under `root`, regular non-symlink file —
/// [`crate::verify_path::check_verification_path`]), opened with
/// no-follow / non-blocking flags, and the OPENED handle is re-checked with
/// `fstat` so a swap between validation and open cannot redirect the hash to
/// a special file.
pub(crate) fn hash_file_streaming(
    path: &str,
    root: &crate::verify_path::PinnedRoot,
    remaining_budget: &mut u64,
    cancel: &crate::CancellationToken,
) -> Result<HashOutcome, VerifyRefusal> {
    let mut file = match open_for_verification(path, root) {
        Ok(file) => file,
        Err(NotOpened::Missing) => return Ok(HashOutcome::Missing),
        Err(NotOpened::Unreadable(cause)) => return Ok(HashOutcome::Unreadable(cause)),
    };
    let mut hasher = blake3::Hasher::new();
    let mut buf = [0u8; VERIFY_HASH_BUF_BYTES];
    loop {
        // INSIDE THE READ LOOP, not only between files. One file can be the
        // whole workload — a report may name a single multi-gigabyte input — and
        // a check between files would leave that one running after the caller
        // has gone, holding the permit its request reserved.
        if cancel.is_cancelled() {
            return Err(VerifyRefusal::cancelled());
        }
        let n = match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => return Ok(HashOutcome::Unreadable(format!("read failed: {e}"))),
        };
        *remaining_budget = remaining_budget.checked_sub(n as u64).ok_or_else(|| {
            VerifyRefusal::workload_too_large(
                "verification workload exceeds MUUNDO_MAX_VERIFY_TOTAL_BYTES \
                 (raise it to verify more total bytes)",
            )
        })?;
        hasher.update(&buf[..n]);
    }
    Ok(HashOutcome::Digest(hasher.finalize().to_hex().to_string()))
}

/// Why a file a report names was not opened.
#[derive(Debug)]
pub enum NotOpened {
    /// Not there — see [`HashOutcome::Missing`].
    Missing,
    /// There, or unknown, and refused or unreadable — see
    /// [`HashOutcome::Unreadable`].
    Unreadable(String),
}

/// Is a file the report says was ABSENT there now? Answered by opening it
/// through the same guard as a hash, and reading NOTHING.
///
/// This used to hash the file whole and throw the digest away. A large config
/// dropped where none had been was then charged in full to the verification
/// byte budget, and exhausting it turned the one answer this check exists to
/// give — the tree changed, exit 1 — into "workload too large", exit 2, which
/// says nothing was proven. Existence and type need an open, not the bytes.
pub(crate) fn probe_presence(
    path: &str,
    root: &crate::verify_path::PinnedRoot,
) -> Result<(), NotOpened> {
    open_for_verification(path, root).map(drop)
}

/// Open a file a report names, beneath the PINNED verification root — the one
/// door both the hash and the presence probe go through.
pub(crate) fn open_for_verification(
    path: &str,
    root: &crate::verify_path::PinnedRoot,
) -> Result<std::fs::File, NotOpened> {
    use crate::verify_path::VerifyPathError;
    // ONE normalized target for BOTH the advisory pre-check and the
    // authoritative open: a relative report path is anchored at the
    // VERIFICATION ROOT, never at the process working directory — the
    // pre-check used to receive the raw path (which `canonicalize` resolves
    // against the cwd), so the two layers evaluated DIFFERENT files whenever
    // --root was not the cwd.
    let abs;
    let target: &Path = if Path::new(path).is_absolute() {
        Path::new(path)
    } else {
        abs = root.path().join(path);
        &abs
    };
    // ADVISORY pre-check: gives the structured error taxonomy (missing vs
    // out-of-root vs symlink vs special file) in the right, oracle-free order.
    // It compares with the root as it was pinned and never resolves the root
    // again. It is NOT the enforcement — the open below proves containment on
    // the handle itself, so a swap after this check gains nothing.
    if let Err(e) = root.check(target) {
        return Err(match e {
            VerifyPathError::Missing => NotOpened::Missing,
            other => NotOpened::Unreadable(other.to_string()),
        });
    }
    // AUTHORITATIVE open: every component resolved from the PINNED root
    // directory with symlinks refused, non-blocking, and the handle
    // fstat-proven regular (openat2 RESOLVE_BENEATH|RESOLVE_NO_SYMLINKS on
    // Linux; an O_NOFOLLOW openat walk on other Unixes). Replacing the root's
    // name after it was pinned changes nothing about which tree is read.
    //
    // The two arms below are the SECOND half of a check-then-act pair, and no
    // deterministic test can reach them: the advisory check above already
    // answered for every state a single-threaded test can arrange. They exist
    // for the window BETWEEN the two — a file deleted, or swapped for a
    // symlink, after the check and before the open. Mutating either arm
    // therefore survives the suite permanently. That is the price of the
    // guard, not a gap in the tests: what a test CAN pin is the taxonomy the
    // check produces, and `a_file_that_is_absent_is_missing_not_unreadable`
    // does.
    match root.open(target) {
        Ok(file) => Ok(file),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(NotOpened::Missing),
        Err(e) => Err(NotOpened::Unreadable(format!("open refused: {e}"))),
    }
}

/// What the reproduction step did, and why.
///
/// It exists because `divergent_fields: []` answered two different questions
/// with one value. The replay is SKIPPED when re-reading already found a
/// mismatch, so a tampered tree came back with an empty divergence list — and
/// the verdict said `reproduced: true` about an analysis that never ran. The
/// overall `verified` was still false, so the lie was invisible to anyone
/// reading the verdict as a whole and total to anyone reading that one field.
///
/// A state that was not reached must say so in its own value, never by the
/// emptiness of a list that means something else.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reproduction {
    /// A fresh analysis ran and every source-derived field matched.
    Matched,
    /// A fresh analysis ran and some source-derived fields differ;
    /// `divergent_fields` names them.
    FieldsDiffer,
    /// A fresh analysis stopped at a ceiling THE REPORT itself recorded: the
    /// tree now holds more files or bytes than the analysis that produced the
    /// report was allowed to read. A divergence — the tree grew — rather than
    /// the verifier running out of its own allowance, which is a refusal.
    SourceWorkloadExceedsReport,
    /// No fresh analysis ran: re-reading the manifest had already answered no,
    /// and a replay could only confirm it.
    NotAttemptedClaimsFailed,
    /// No fresh analysis ran: the report was produced with a LANGUAGE SERVER,
    /// named in `analyzer_provenance.resolvers`, and this replay asks nobody.
    ///
    /// Replaying without it would compare the report against a WEAKER analysis
    /// and report the difference as the tree having changed. Refusing to
    /// attempt it is the only answer that does not lie: the claims above still
    /// hold or not on their own evidence, and the reproduction says why it was
    /// not tried.
    NotAttemptedResolverAbsent,
    /// No fresh analysis ran: the report is written in an OLDER schema than
    /// this build's, so a fresh analysis would differ in fields the schema
    /// added or changed, whatever the code. The files were checked; they are
    /// what says whether the code moved.
    NotAttemptedOlderSchema,
    /// No fresh analysis ran: the report was made by a binary reading other
    /// LANGUAGE MODULES than this one — named in
    /// `analyzer_provenance.language_modules` — or other builds of them.
    ///
    /// A replay would read some files another way, or not at all, and report
    /// the difference as the tree having changed. The binary that made the
    /// report can replay it.
    NotAttemptedLanguageModulesDiffer,
}

/// The published code of each [`Reproduction`], in the order the variants are
/// declared: a variant's discriminant is its index here. The length follows the
/// last variant, so a variant inserted before it without a line here stops the
/// build; one appended after it must extend the length as well.
const REPRODUCTION_CODES: [&str; Reproduction::NotAttemptedLanguageModulesDiffer as usize + 1] = [
    "reproduced_exactly",             // Matched
    "fields_differ",                  // FieldsDiffer
    "source_workload_exceeds_report", // SourceWorkloadExceedsReport
    "claims_already_failed",          // NotAttemptedClaimsFailed
    "resolver_absent",                // NotAttemptedResolverAbsent
    "older_schema",                   // NotAttemptedOlderSchema
    "language_modules_differ",        // NotAttemptedLanguageModulesDiffer
];

impl Reproduction {
    /// Every state, for the guard that checks each one is published.
    /// Test-only — nothing at runtime enumerates it.
    #[cfg(test)]
    fn all() -> [Reproduction; REPRODUCTION_CODES.len()] {
        [
            Reproduction::Matched,
            Reproduction::FieldsDiffer,
            Reproduction::SourceWorkloadExceedsReport,
            Reproduction::NotAttemptedClaimsFailed,
            Reproduction::NotAttemptedResolverAbsent,
            Reproduction::NotAttemptedOlderSchema,
            Reproduction::NotAttemptedLanguageModulesDiffer,
        ]
    }

    /// The stable code a script compares. Never reworded once published.
    fn code(self) -> &'static str {
        REPRODUCTION_CODES[self as usize]
    }

    /// The three states a consumer branches on. Two reasons can share one:
    /// the state says what happened, the code says why.
    fn state(self) -> &'static str {
        match self {
            Reproduction::Matched => "matched",
            Reproduction::FieldsDiffer | Reproduction::SourceWorkloadExceedsReport => "diverged",
            Reproduction::NotAttemptedClaimsFailed
            | Reproduction::NotAttemptedResolverAbsent
            | Reproduction::NotAttemptedOlderSchema
            | Reproduction::NotAttemptedLanguageModulesDiffer => "not_attempted",
        }
    }

    /// Whether a fresh analysis ran AND matched. A state that was never
    /// reached is not a match.
    fn is_match(self) -> bool {
        matches!(self, Reproduction::Matched)
    }
}

/// Why no fresh analysis is attempted, or `None` when one is.
fn replay_refused(report: &AnalysisReport, findings: &VerifyFindings) -> Option<Reproduction> {
    let provenance = &report.analyzer_provenance;
    if !provenance.resolvers.is_empty() {
        Some(Reproduction::NotAttemptedResolverAbsent)
    } else if provenance.language_modules != crate::parser::language_module::registered_versions() {
        Some(Reproduction::NotAttemptedLanguageModulesDiffer)
    } else if !findings.all_claims_hold() {
        Some(Reproduction::NotAttemptedClaimsFailed)
    } else if report.is_of_an_older_schema() {
        Some(Reproduction::NotAttemptedOlderSchema)
    } else {
        None
    }
}

/// Reproduce the report from the verified root and return the source-derived
/// fields that no longer match.
///
/// Rebuilds the analysis options from the report's recorded configuration —
/// clamped to the verifier's ceilings, so an untrusted report cannot make the
/// verifier read more than the operator allowed — re-runs the analysis, and
/// compares the fresh report against the stored one over every source-derived
/// field, excluding only the non-semantic extraction timestamps and the
/// tool-provenance block (which carries the tool version and the configuration,
/// not anything derived from the source).
///
/// Returns WHAT THE REPLAY DID together with the fields it found differing: an
/// empty field list is the detail behind [`Reproduction::Matched`] and never
/// the claim itself.
pub(crate) fn reproduce_and_compare(
    report: &AnalysisReport,
    root: &std::path::Path,
    remaining_bytes: u64,
    workspace_base: Option<&std::path::Path>,
    limits: &VerifyLimits,
    cancel: &crate::CancellationToken,
) -> Result<(Reproduction, Vec<String>), VerifyRefusal> {
    // A report without configuration cannot be reproduced: without the options
    // it ran with, an empty report's "I found nothing" cannot be checked against
    // the current root, and a non-empty one's fields cannot be re-derived.
    // `check_verifiable` refuses such a report before this runs; refusing here
    // too keeps the guarantee even if this is reached another way.
    let Some(config) = report.configuration() else {
        return Err(VerifyRefusal::invalid_report(
            "report carries no analyzer_provenance.configuration, so it cannot be \
             reproduced and verified"
                .to_string(),
        ));
    };
    let (options, clamps) = rebuild_options(config, root, remaining_bytes, workspace_base, limits)?;
    match crate::analyze_with_cancel(&options, cancel) {
        Ok(fresh) => {
            let divergent = diverging_source_fields(report, &fresh);
            let state = if divergent.is_empty() {
                Reproduction::Matched
            } else {
                Reproduction::FieldsDiffer
            };
            Ok((state, divergent))
        }
        Err(error) => classify_replay_failure(&error, &clamps),
    }
}

/// Which effective replay ceilings came from the VERIFIER (its `MUUNDO_MAX_VERIFY_*`
/// or the byte allowance left after hashing) rather than from the report's own
/// recorded configuration.
pub struct VerifierClamps {
    /// The verifier's remaining byte allowance is below the report's own
    /// `max_total_bytes`.
    total_bytes: bool,
    /// The verifier's file-count ceiling is below the report's own
    /// `max_file_count`.
    file_count: bool,
}

/// Classify a re-analysis failure using the STRUCTURED limit kind (never the
/// prose) and which ceiling the verifier clamped.
///
/// - A workload ceiling the VERIFIER imposed → `verification_workload_too_large`:
///   the operator raises `MUUNDO_MAX_VERIFY_*`; the report is not blamed.
/// - A workload ceiling at the report's OWN recorded cap → the current tree has
///   more files or bytes than the report was produced with, a failed
///   reproduction: return it as a divergent field so the ordinary
///   failed-verification verdict is emitted (`verified: false`).
/// - Anything else → the report or root is un-analysable: `invalid_report`.
pub(crate) fn classify_replay_failure(
    error: &crate::Error,
    clamps: &VerifierClamps,
) -> Result<(Reproduction, Vec<String>), VerifyRefusal> {
    match error.limit_kind() {
        Some(crate::LimitKind::TotalBytes) if clamps.total_bytes => Err(workload_failure(error)),
        Some(crate::LimitKind::TotalBytes) => Ok((
            Reproduction::SourceWorkloadExceedsReport,
            vec!["source_total_bytes".to_string()],
        )),
        Some(crate::LimitKind::FileCount) if clamps.file_count => Err(workload_failure(error)),
        Some(crate::LimitKind::FileCount) => Ok((
            Reproduction::SourceWorkloadExceedsReport,
            vec!["source_file_count".to_string()],
        )),
        None => Err(VerifyRefusal::invalid_report(format!(
            "cannot reproduce the report: re-analysis of the root failed: {} ({})",
            error.public_reason(),
            error.code(),
        ))),
    }
}

/// The refusal for a replay stopped by the verifier's OWN ceiling.
pub(crate) fn workload_failure(error: &crate::Error) -> VerifyRefusal {
    VerifyRefusal::workload_too_large(format!(
        "reproducing the report crossed a verification ceiling ({}); raise \
             MUUNDO_MAX_VERIFY_TOTAL_BYTES or MUUNDO_MAX_VERIFY_FILE_COUNT to verify a \
             report this large",
        error.public_reason(),
    ))
}

/// The containment boundary the replay confines to. A report produced with a
/// boundary WIDER than its root (`containment_root_supplied`) needs the operator
/// to re-supply that boundary (`--workspace-base`), since the report never
/// stores the absolute path; `--root` must be beneath it. A report whose
/// boundary was its own root uses the root itself (`None`).
pub(crate) fn resolve_replay_containment(
    config: &crate::AnalysisConfiguration,
    root: &std::path::Path,
    workspace_base: Option<&std::path::Path>,
) -> Result<Option<PathBuf>, VerifyRefusal> {
    if !config.containment_root_supplied {
        return Ok(None);
    }
    let Some(base) = workspace_base else {
        return Err(VerifyRefusal::invalid_root(
            "this report was produced with a containment boundary wider than its root \
             (`containment_root_supplied`), so reproducing it needs the same boundary: pass \
             `--workspace-base <dir>`"
                .to_string(),
        ));
    };
    let base = base.canonicalize().map_err(|e| {
        VerifyRefusal::invalid_root(format!(
            "cannot resolve --workspace-base {}: {e}",
            base.display()
        ))
    })?;
    let canonical_root = root.canonicalize().map_err(|e| {
        VerifyRefusal::invalid_root(format!("cannot resolve --root {}: {e}", root.display()))
    })?;
    if !canonical_root.starts_with(&base) {
        return Err(VerifyRefusal::invalid_root(
            "the verification --root is not beneath --workspace-base: it must live inside the \
             boundary the report was produced with"
                .to_string(),
        ));
    }
    Ok(Some(base))
}

/// Rebuild the `AnalyzeOptions` a report ran with, from its recorded
/// configuration, the verified root, and the byte allowance LEFT after hashing.
///
/// Two guards make the replay faithful and bounded:
///
/// - **Strict configuration.** The plan must be exactly `full` or `fragility`
///   and the TypeScript strategy a value the engine knows; an unknown value is
///   refused as `invalid_report` rather than silently normalised into a
///   different analysis. `cross_filesystem` is carried over so a report that
///   descended through a nested mount is reproduced the same way.
/// - **Aggregate byte budget.** The replay's `max_total_bytes` comes from the
///   allowance REMAINING after hashing, not a fresh copy of
///   `MUUNDO_MAX_VERIFY_TOTAL_BYTES` — so hashing and the replay together stay
///   under one ceiling, not nearly twice it. The file-count cap is the minimum
///   of the report's and the verifier's.
pub(crate) fn rebuild_options(
    config: &crate::AnalysisConfiguration,
    root: &std::path::Path,
    remaining_bytes: u64,
    workspace_base: Option<&std::path::Path>,
    limits: &VerifyLimits,
) -> Result<(AnalyzeOptions, VerifierClamps), VerifyRefusal> {
    let plan = match config.plan.as_str() {
        "full" => AnalysisPlan::Full,
        "fragility" => AnalysisPlan::Fragility,
        other => {
            return Err(VerifyRefusal::invalid_report(format!(
                "report configuration records an unknown analysis plan `{other}` \
                     (expected `full` or `fragility`); it cannot be reproduced"
            )))
        }
    };
    let strategy = TsStateflowStrategy::parse_opt(Some(config.ts_stateflow_strategy.as_str()))
        .map_err(|e| {
            VerifyRefusal::invalid_report(format!(
                "report configuration records an unknown TypeScript state-flow strategy \
                     `{}`: {e}; it cannot be reproduced",
                config.ts_stateflow_strategy,
            ))
        })?;
    let containment_root = resolve_replay_containment(config, root, workspace_base)?;
    // THE REPLAY READS NO MORE THAN THE SURFACE RESERVED FOR IT. `max_total_bytes`
    // below is the aggregate the engine enforces during the walk, so clamping it
    // here is what keeps a replay inside its admission — a report records the
    // ceilings it RAN UNDER (512 MiB by default, whatever the tree's size), which
    // is not a number this can refuse on: a two-file tree records the same 512
    // MiB as a two-million-file one. A replay that does cross the clamp stops
    // with `LimitExceeded`, and `VerifierClamps` below says it was our ceiling
    // and not the report's.
    let replay_bytes = remaining_bytes.min(limits.max_replay_total_bytes);
    // Which hard dimensions the VERIFIER's ceiling binds below the report's own,
    // so a `LimitExceeded` during replay can be classified.
    let clamps = VerifierClamps {
        total_bytes: replay_bytes < config.max_total_bytes,
        file_count: limits.max_replay_file_count.min(limits.max_files) < config.max_file_count,
    };
    let options = AnalyzeOptions {
        root: root.to_path_buf(),
        languages: config.languages.clone(),
        // A REPLAY ASKS NOBODY. A language server's answer depends on a
        // toolchain and a project this machine may not have, so a replay that
        // tried would compare a report against a different analysis and blame
        // the difference on the tree. A report that USED one says so in
        // `analyzer_provenance.resolvers`, and `resolver_gap` refuses the
        // replay outright rather than running a weaker one.
        language_server: None,
        language_server_budget: 0,
        language_server_start_seconds: 0,
        // Nor does it read libraries: the types they declare are the
        // environment's, recorded in the same place and refused the same way.
        python_env: None,
        typescript_lib: None,
        include_call_graph: config.include_call_graph,
        include_doc_coverage: config.include_doc_coverage,
        // A replay must reproduce the report it is checking. The report's own
        // configuration says whether the family was collected; reading it from
        // anywhere else would make a verify fail on a difference the analysis
        // never had.
        extract_boundary_contracts: config.boundary_contracts,
        bind_unique_names: config.bind_unique_names,
        ts_stateflow_strategy: strategy,
        // Per-file cap: the report's own, bounded by the verifier's TOTAL ceiling
        // (never a single file larger than the whole allowance). The AGGREGATE
        // cap is what carries the remaining allowance, so hashing + replay stay
        // under one ceiling: a file within the per-file cap that would cross the
        // remaining aggregate is a hard `LimitExceeded`, not a silent skip.
        max_file_size: config.max_file_size.min(limits.max_replay_file_size),
        max_total_bytes: config.max_total_bytes.min(replay_bytes),
        max_file_count: config
            .max_file_count
            .min(limits.max_replay_file_count)
            .min(limits.max_files),
        // The containment boundary: the root itself for an ordinary report, or an
        // operator-supplied wider boundary for a server-produced one.
        containment_root,
        cross_filesystem: config.cross_filesystem,
        // What a call keeps depends on it, so the replay spends what the
        // analysis spent — bounded, like the per-file size, by the verifier's
        // whole allowance, so a report cannot ask a replay for unbounded text.
        max_call_text_bytes: config
            .max_call_text_bytes
            .min(limits.max_replay_total_bytes),
        plan,
    };
    Ok((options, clamps))
}

/// The source-derived top-level fields that differ between the stored report and
/// a fresh re-analysis, in sorted order. Excludes the fields NOT derived from
/// the source content: `extracted_at` (a timestamp), `repository_name` (the
/// analysed root's own name, which changes with where the tree is checked out,
/// not with the code), and `analyzer_provenance` (the tool version and the
/// options). Everything else is compared, so a changed metric, score, snippet,
/// entity, dependency, hotspot, or the addition or removal of a source file,
/// shows up here.
pub(crate) fn diverging_source_fields(
    stored: &AnalysisReport,
    fresh: &AnalysisReport,
) -> Vec<String> {
    let strip = |report: &AnalysisReport| -> serde_json::Map<String, serde_json::Value> {
        let mut value = serde_json::to_value(report).unwrap_or(serde_json::Value::Null);
        if let Some(object) = value.as_object_mut() {
            object.remove("extracted_at");
            object.remove("repository_name");
            object.remove("analyzer_provenance");
            // AND THE SNAPSHOT ID, for two reasons that both hold.
            //
            // It is already checked, and more strictly than a comparison here
            // could: before anything is opened, the id a report carries is
            // re-derived from that report's own manifest, configurations,
            // absences and provenance, and a disagreement is refused
            // (`check_snapshot_id`).
            //
            // And the replay cannot honestly be asked to reproduce it. The
            // verifier CLAMPS the re-analysis to its own ceilings, so the fresh
            // report's configuration is legitimately not the stored one — and
            // the id covers the configuration. Comparing it would turn every
            // verification run under a byte budget into a divergence about a
            // limit the verifier itself imposed.
            object.remove("snapshot_id");
            // AND THE COMPLETENESS SUMMARY, which is the two gap lists
            // counted. The lists themselves are compared right here, and a
            // summary that disagrees with its own lists was refused on read
            // (`check_completeness`) — so a report written before the summary
            // existed, or by a tool that leaves it out, is not a divergence.
            object.remove("completeness");
        }
        value.as_object().cloned().unwrap_or_default()
    };
    let stored = strip(stored);
    let fresh = strip(fresh);
    let mut fields: std::collections::BTreeSet<String> = stored.keys().cloned().collect();
    fields.extend(fresh.keys().cloned());
    fields
        .into_iter()
        .filter(|key| stored.get(key) != fresh.get(key))
        .collect()
}

/// What re-reading the tree found against the report's claims: the three lists
/// the verdict prints.
#[derive(Default)]
pub struct VerifyFindings {
    /// Inputs whose digest, or whose absence, is not what the report recorded.
    mismatches: Vec<serde_json::Value>,
    /// Inputs the report hashed that are no longer there.
    missing: Vec<String>,
    /// Inputs that could not be opened or read, with the cause.
    errors: Vec<serde_json::Value>,
    /// The size of the largest source file the report listed, and its path.
    ///
    /// Counted while hashing, where it costs nothing, and read once before the
    /// replay — see [`Self::too_big_for_the_replay`].
    largest_source: u64,
    largest_source_path: String,
}

impl VerifyFindings {
    /// Re-check every place the report says held NO configuration.
    ///
    /// WOULD THE SAME CONFIGURATIONS STILL BE CHOSEN? Asked BEFORE anything is
    /// hashed, because a hash that matches answers a narrower question.
    ///
    /// Hashing the configs that were read proves they have not changed. It
    /// proves nothing about a config that did not exist when the report was
    /// made: drop a `tsconfig.json` into a source directory and it becomes the
    /// nearest one for everything under it, every alias below resolves
    /// somewhere else, and every file and config the report listed is still
    /// byte for byte what it was. The verdict was `ok` on a graph that had been
    /// rewritten by a file the report had never heard of.
    ///
    /// The records themselves are not taken on trust: `check_verifiable` has
    /// already required one for every directory of source the manifest lists,
    /// and re-derived each candidate chain from the walk rule — so a record
    /// that was deleted, or shortened to hide a place, never reaches here. What
    /// is left is the filesystem question: one guarded open per path, no bytes
    /// read, nothing charged to the byte budget.
    fn probe_absent_configurations(
        &mut self,
        selections: &[crate::models::ConfigSelection],
        walks: &[crate::models::ConfigSelection],
        root: &crate::verify_path::PinnedRoot,
    ) {
        for selection in selections.iter().chain(walks) {
            for path in &selection.candidates {
                match probe_presence(path, root) {
                    Err(NotOpened::Missing) => {}
                    Ok(()) => self.mismatches.push(json!({
                        "file": path,
                        "expected": "absent",
                        "actual": "present",
                        "kind": "configuration",
                        "context": selection.context,
                    })),
                    // It exists and could not be opened: it is no longer absent,
                    // and whether it changes resolution cannot be decided from here.
                    Err(NotOpened::Unreadable(cause)) => self.errors.push(json!({
                        "file": path,
                        "error": cause,
                        "kind": "configuration",
                        "context": selection.context,
                    })),
                }
            }
        }
    }

    /// Re-hash every configuration file the analysis read.
    ///
    /// THE CONFIGURATION IS AN INPUT, so it is verified like one.
    ///
    /// A report's claims are about source, and this command used to re-read
    /// source alone. But a TypeScript `tsconfig.json` says what `@app/db` points
    /// at: repoint that alias, or edit a config an analysed one inherits with
    /// `extends`, and every dependency and call edge that crossed it is
    /// different while every source byte is unchanged. The verdict was `ok`, on
    /// a report describing a graph that no longer existed.
    ///
    /// Re-opened through the SAME guarded path as a source file — resolved
    /// beneath `--root`, no symlink followed, charged to the same byte budget —
    /// because a report is an untrusted document and a config path in it is a
    /// path it chose.
    fn hash_configuration_inputs(
        &mut self,
        inputs: &[crate::models::ConfigInput],
        root: &crate::verify_path::PinnedRoot,
        budget: &mut u64,
        cancel: &crate::CancellationToken,
    ) -> Result<(), VerifyRefusal> {
        for input in inputs {
            match hash_file_streaming(&input.path, root, budget, cancel)? {
                HashOutcome::Digest(actual) => {
                    if actual != input.hash {
                        self.mismatches.push(json!({
                            "file": input.path,
                            "expected": input.hash,
                            "actual": actual,
                            "kind": "configuration",
                        }));
                    }
                }
                HashOutcome::Missing => self.missing.push(input.path.clone()),
                HashOutcome::Unreadable(cause) => self.errors.push(json!({
                    "file": input.path,
                    "error": cause,
                    "kind": "configuration",
                })),
            }
        }
        Ok(())
    }

    /// The one source file that would make the replay a different analysis.
    ///
    /// A file over the replay's per-file cap is SKIPPED by the engine, not
    /// refused — so the replay finishes, its `skipped_files` differs from the
    /// report's, and the verdict came out `verified: false`: the tree was blamed
    /// for a ceiling of ours.
    ///
    /// It is provable before the replay runs. Every path in `file_hashes` was
    /// READ by the analysis that produced the report — a skipped file carries no
    /// digest — so one of them larger than what the replay may open cannot be
    /// read again, and the difference is certain rather than likely.
    fn too_big_for_the_replay(&self, limits: &VerifyLimits) -> Result<(), VerifyRefusal> {
        if self.largest_source <= limits.max_replay_file_size {
            return Ok(());
        }
        Err(VerifyRefusal::workload_too_large(format!(
            "reproducing the report needs to read {} ({} bytes), and this verifier \
             opens at most {} bytes of any one file; the report is not at fault and \
             nothing about the tree is claimed",
            self.largest_source_path, self.largest_source, limits.max_replay_file_size,
        )))
    }

    /// Re-hash every source file the report recorded a digest for.
    fn hash_source_files(
        &mut self,
        report: &AnalysisReport,
        root: &crate::verify_path::PinnedRoot,
        budget: &mut u64,
        cancel: &crate::CancellationToken,
    ) -> Result<(), VerifyRefusal> {
        for (path, expected) in &report.file_hashes {
            // THE SIZE IS FREE HERE, and it decides whether the replay can happen
            // at all: the budget is decremented by exactly the bytes read, so the
            // difference across one call IS the file's size. See
            // [`Self::too_big_for_the_replay`].
            let before = *budget;
            // Stream each file through BLAKE3 — never load it whole. A budget overrun
            // fails the whole verify with an explicit workload-limit error.
            let outcome = hash_file_streaming(path, root, budget, cancel)?;
            let read = before.saturating_sub(*budget);
            if read > self.largest_source {
                self.largest_source = read;
                self.largest_source_path = path.clone();
            }
            match outcome {
                HashOutcome::Digest(actual) => {
                    if &actual != expected {
                        self.mismatches.push(json!({
                            "file": path,
                            "expected": expected,
                            "actual": actual,
                        }));
                    }
                }
                HashOutcome::Missing => self.missing.push(path.clone()),
                // Permission/storage/read failures are REAL verification errors —
                // reported structurally with their cause, never disguised as absence.
                HashOutcome::Unreadable(cause) => self.errors.push(json!({
                    "file": path,
                    "error": cause,
                })),
            }
        }
        Ok(())
    }

    /// True when every claim held: nothing differs, nothing is gone, nothing
    /// failed to read.
    fn all_claims_hold(&self) -> bool {
        self.mismatches.is_empty() && self.missing.is_empty() && self.errors.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every reproduction state is published, spelled as a plain token, and
    /// spelled once — the same promise the refusal codes make.
    ///
    /// A verdict field is read by a CI gate, which compares it. `matched` and
    /// `not_attempted` decide opposite things about whether anything was
    /// proven, so a state that exists in the binary and nowhere in the
    /// reference is a branch nobody can write.
    #[test]
    fn every_reproduction_code_is_in_the_published_reference() {
        let reference = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../docs/REFERENCE.md"),
        )
        .expect("the published reference is beside this crate");
        let flat = reference.split_whitespace().collect::<Vec<_>>().join(" ");

        let mut seen = std::collections::HashSet::new();
        for state in Reproduction::all() {
            assert!(
                flat.contains(&format!("`{}`", state.code())),
                "the reference does not explain the reproduction code `{}`",
                state.code(),
            );
            assert!(
                flat.contains(&format!("`{}`", state.state())),
                "the reference does not explain the reproduction state `{}`",
                state.state(),
            );
            for token in [state.code(), state.state()] {
                assert!(
                    token.chars().all(|c| c.is_ascii_lowercase() || c == '_'),
                    "a code must stay comparable as a plain token: {token}",
                );
            }
            assert!(
                seen.insert(state.code()),
                "two reproduction states spell themselves `{}`",
                state.code(),
            );
        }
    }

    /// Only a replay that RAN and matched counts as a match. The state that
    /// stands for "no replay ran" must never pass for one — that substitution
    /// is the defect this type exists to remove.
    #[test]
    fn a_replay_that_did_not_run_is_not_a_match() {
        assert!(Reproduction::Matched.is_match());
        for state in [
            Reproduction::FieldsDiffer,
            Reproduction::SourceWorkloadExceedsReport,
            Reproduction::NotAttemptedClaimsFailed,
        ] {
            assert!(!state.is_match(), "{state:?} is not a reproduction");
        }
        assert_eq!(
            Reproduction::NotAttemptedClaimsFailed.state(),
            "not_attempted"
        );
        assert_eq!(Reproduction::FieldsDiffer.state(), "diverged");
        assert_eq!(
            Reproduction::SourceWorkloadExceedsReport.state(),
            "diverged",
            "a tree that outgrew its report diverged from it",
        );
    }

    #[test]
    fn a_file_that_cannot_be_opened_for_another_reason_is_not_missing() {
        // "Missing" is reserved for the file that is not there. Every other
        // open failure — a directory named where a file was expected,
        // permissions, a device — is UNREADABLE: something is there and could
        // not be read. Answer Missing to all of them and an operator is told
        // to restore a file that exists, while the real problem goes unnamed.
        let dir = std::env::temp_dir().join(format!(
            "muundo-cli-unreadable-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("subdir")).unwrap();
        let root = dir.canonicalize().unwrap();
        let pinned = crate::verify_path::PinnedRoot::pin(&root).unwrap();
        let mut budget = u64::MAX;

        let on_a_directory = hash_file_streaming(
            root.join("subdir").to_str().unwrap(),
            &pinned,
            &mut budget,
            &crate::CancellationToken::new(),
        )
        .expect("a directory is a verdict, not an error");
        assert!(
            matches!(on_a_directory, HashOutcome::Unreadable(_)),
            "a directory IS there; it just is not a file to hash: {on_a_directory:?}",
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_that_is_absent_is_missing_not_unreadable() {
        // Two verdicts a `verify` report keeps apart. "Missing" means the file
        // the manifest names is not there — an ordinary finding an operator
        // acts on. "Unreadable" means something went wrong while reading a
        // file that IS there, which points at permissions or corruption.
        // Collapse them and a deleted file is reported as a broken one, so the
        // operator looks for the wrong problem.
        let dir = std::env::temp_dir().join(format!(
            "muundo-cli-missing-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("here.txt"), b"content").unwrap();
        let root = dir.canonicalize().unwrap();
        let pinned = crate::verify_path::PinnedRoot::pin(&root).unwrap();
        let mut budget = u64::MAX;

        let present = hash_file_streaming(
            root.join("here.txt").to_str().unwrap(),
            &pinned,
            &mut budget,
            &crate::CancellationToken::new(),
        )
        .expect("a readable file hashes");
        assert!(
            matches!(present, HashOutcome::Digest(_)),
            "a file that is there yields its digest: {present:?}",
        );

        let absent = hash_file_streaming(
            root.join("gone.txt").to_str().unwrap(),
            &pinned,
            &mut budget,
            &crate::CancellationToken::new(),
        )
        .expect("an absent file is a verdict, not an error");
        assert!(
            matches!(absent, HashOutcome::Missing),
            "a file that is not there is MISSING, not unreadable: {absent:?}",
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_root_swapped_after_pinning_yields_no_outside_digest() {
        // `verify` pins --root once and then hashes file after file. Swap the
        // root's NAME for a symlink to another tree in between, and a per-file
        // reopen of that name read the other tree — and printed its digest in
        // the mismatch output. What comes back now is the original file's
        // digest or a refusal, never the outside one, whether the report
        // names the file relatively or absolutely.
        let dir = std::env::temp_dir().join(format!(
            "muundo-cli-pinned-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("root");
        let outside = dir.join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(root.join("a.txt"), b"inside").unwrap();
        std::fs::write(outside.join("a.txt"), b"outside").unwrap();

        let pinned = crate::verify_path::PinnedRoot::pin(&root).unwrap();
        std::fs::rename(&root, dir.join("root.old")).unwrap();
        std::os::unix::fs::symlink(&outside, &root).unwrap();

        let outside_digest = blake3::hash(b"outside").to_hex().to_string();
        let absolute = pinned.path().join("a.txt");
        let mut budget = u64::MAX;
        for path in ["a.txt", absolute.to_str().unwrap()] {
            let outcome =
                hash_file_streaming(path, &pinned, &mut budget, &crate::CancellationToken::new())
                    .expect("a verdict, not an error");
            assert!(
                !matches!(&outcome, HashOutcome::Digest(d) if *d == outside_digest),
                "{path}: the digest of a file outside the root came back: {outcome:?}",
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A replay reads no more than the surface reserved memory for.
    ///
    /// A report records the CEILINGS it ran under, not the bytes it read: a
    /// two-file tree records the same 512 MiB as a two-million-file one. So the
    /// recorded numbers cannot be refused — they are clamped, and the replay then
    /// stops at the clamp with a workload error the verifier owns.
    ///
    /// Both surfaces passed `VerifyLimits::default()`, so a verification admitted
    /// against a 64 MiB reservation was replaying up to 8 GiB under it.
    #[test]
    fn the_replay_is_clamped_to_what_the_surface_reserved() {
        let dir = std::env::temp_dir().join(format!(
            "muundo-replay-clamp-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let root = dir.canonicalize().unwrap();

        let config = crate::AnalysisConfiguration {
            languages: Vec::new(),
            include_call_graph: true,
            include_doc_coverage: true,
            boundary_contracts: false,
            bind_unique_names: false,
            ts_stateflow_strategy: "evidence".to_string(),
            plan: "full".to_string(),
            max_file_size: 512 * 1024 * 1024,
            max_total_bytes: 8 * 1024 * 1024 * 1024,
            max_file_count: 1_000_000,
            max_call_text_bytes: u64::MAX,
            containment_root_supplied: false,
            cross_filesystem: false,
        };
        let limits = VerifyLimits {
            max_replay_total_bytes: 4 * 1024 * 1024,
            max_replay_file_count: 32,
            max_replay_file_size: 1024 * 1024,
            ..VerifyLimits::default()
        };
        let (options, clamps) = rebuild_options(&config, &root, u64::MAX, None, &limits)
            .expect("the options are built, not refused");

        assert_eq!(options.max_total_bytes, 4 * 1024 * 1024);
        assert_eq!(options.max_file_count, 32);
        assert_eq!(options.max_file_size, 1024 * 1024);
        assert_eq!(options.max_call_text_bytes, 4 * 1024 * 1024);
        assert!(
            clamps.total_bytes && clamps.file_count,
            "and the clamps say the ceiling was OURS, so a replay that crosses it \
             is a verification workload error and not the tree's fault",
        );

        // AND THE DEFAULTS DO NOT CLAMP, so the command line is unchanged.
        let (wide, none) =
            rebuild_options(&config, &root, u64::MAX, None, &VerifyLimits::default())
                .expect("built");
        assert_eq!(wide.max_total_bytes, config.max_total_bytes);
        assert!(!none.total_bytes, "nothing of ours bound it");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Hashing stops when the caller goes away.
    ///
    /// The check is INSIDE the read loop, not only between files: one file can be
    /// the whole workload, and a check between files would leave it running after
    /// the request that reserved its permit had gone.
    #[test]
    fn a_cancelled_hash_stops_and_says_so() {
        let dir = std::env::temp_dir().join(format!(
            "muundo-hash-cancel-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), vec![b'x'; 4096]).unwrap();
        let root = dir.canonicalize().unwrap();
        let pinned = crate::verify_path::PinnedRoot::pin(&root).unwrap();

        let cancel = crate::CancellationToken::new();
        cancel.cancel();
        let mut budget = u64::MAX;
        let stopped = hash_file_streaming(
            root.join("a.txt").to_str().unwrap(),
            &pinned,
            &mut budget,
            &cancel,
        )
        .expect_err("a cancelled hash is a refusal, not a digest");
        assert_eq!(stopped.kind(), VerifyRefusalKind::Cancelled);
        assert_eq!(stopped.code(), "cancelled");

        // AND `freshness` carries it up, rather than finishing the manifest.
        let manifest: std::collections::BTreeMap<String, String> =
            [("a.txt".to_string(), "deadbeef".to_string())]
                .into_iter()
                .collect();
        let refused = freshness(&manifest, &root, VerifyLimits::default(), &cancel)
            .expect_err("freshness stops too");
        assert_eq!(refused.kind(), VerifyRefusalKind::Cancelled);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A file this verifier may not open is a workload refusal, not a `no`.
    ///
    /// The engine SKIPS a file over the per-file cap rather than failing, so the
    /// replay finished, its `skipped_files` differed from the report's, and the
    /// verdict came out `verified: false` — the tree blamed for a ceiling of
    /// ours. Nothing about the tree changed here: the hashes all match.
    #[test]
    fn a_file_the_replay_may_not_open_is_a_workload_refusal() {
        let dir = std::env::temp_dir().join(format!(
            "muundo-replay-perfile-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Well within the engine's 2 MiB default, so the report READ it and
        // carries its digest — a skipped file would carry none.
        let body = format!("def f():\n    return \"{}\"\n", "x".repeat(8192));
        std::fs::write(dir.join("m.py"), &body).unwrap();
        let root = dir.canonicalize().unwrap();

        let report = crate::analyze(&crate::AnalyzeOptions {
            root: root.clone(),
            ..crate::AnalyzeOptions::default()
        })
        .expect("analysed");
        assert!(
            report.file_hashes.contains_key("m.py"),
            "the report must have READ the file for this test to mean anything",
        );

        let cancel = crate::CancellationToken::new();
        // The tree is untouched, so a verification under ordinary limits passes.
        let ok = verify(&report, &root, None, VerifyLimits::default(), &cancel)
            .expect("the untouched tree verifies");
        assert!(ok.verified, "nothing changed: {ok:?}");

        // Now the same tree, with a verifier that may open 1 KiB of any one file.
        let refused = verify(
            &report,
            &root,
            None,
            VerifyLimits {
                max_replay_file_size: 1024,
                ..VerifyLimits::default()
            },
            &cancel,
        )
        .expect_err("a ceiling of ours is a refusal, not a verdict");
        assert_eq!(refused.kind(), VerifyRefusalKind::WorkloadTooLarge);
        assert!(
            refused.message().contains("m.py") && refused.message().contains("not at fault"),
            "it names the file and says the report is not to blame: {}",
            refused.message(),
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
