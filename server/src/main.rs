//! Muundo Analysis Server — HTTP API for code analysis.
//!
//! This is a minimal scaffold. Runtime functionality (endpoints, state management)
//! is deferred to a later phase. The binary compiles, starts an Axum server on
//! the configured port, and exposes health/info endpoints.

use std::io::{Read, Seek, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::{
    body::{Body, Bytes},
    error_handling::HandleErrorLayer,
    extract::{rejection::JsonRejection, DefaultBodyLimit, FromRequest, Json, Request, State},
    http::{header, HeaderValue, Method, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
    BoxError, Router,
};
use serde::{Deserialize, Serialize};
use tower::ServiceBuilder;
use tower_http::cors::CorsLayer;
use tower_http::trace::TraceLayer;

use muundo_core::{
    resolve_memory_admission, AnalysisPlan, AnalysisReport, AnalyzeOptions, CancellationToken,
    Language, SkipReason, SkippedFile, TsStateflowStrategy, DEFAULT_RSS_AMPLIFICATION,
};

/// Default ceiling on concurrent in-flight `/analyze` requests.
const DEFAULT_ANALYZE_MAX_CONCURRENT: usize = 4;
/// Default wall-clock timeout for a single `/analyze` request.
const DEFAULT_ANALYZE_TIMEOUT_SECS: u64 = 60;
/// Default IDLE timeout for streaming an `/analyze` response BODY
/// (`MUUNDO_ANALYZE_BODY_IDLE_TIMEOUT_SECS`): the body expires only when the
/// client makes NO progress (no chunk polled) for this long. A healthy but slow
/// download resets it with every chunk, so total transfer time is unbounded by
/// this knob — only stalls are.
const DEFAULT_ANALYZE_BODY_IDLE_TIMEOUT_SECS: u64 = 60;
/// Default HARD ceiling on a single body transmission
/// (`MUUNDO_ANALYZE_BODY_TIMEOUT_SECS`): even a technically-progressing client
/// (e.g. 1 byte/min trickle attack) cannot hold the spooled response longer
/// than this. Deliberately generous — the idle timeout is the primary guard.
const DEFAULT_ANALYZE_BODY_TIMEOUT_SECS: u64 = 3600;

/// Default server-wide memory budget for concurrent analyses (`MUUNDO_MAX_SERVER_BYTES`).
/// 4 GiB — a conservative ceiling for a typical container; operators with more
/// RAM should raise it (and may then raise `MUUNDO_MAX_TOTAL_BYTES`).
const DEFAULT_MAX_SERVER_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// Default ceiling on a single serialized response's ENCODED size
/// (`MUUNDO_MAX_ENCODED_REPORT_BYTES`). The report is spooled incrementally and
/// aborts once it crosses this, so a pathologically large graph cannot spool an
/// unbounded file. Generous by default (the source caps already bound input);
/// this is a safety net, not a routine limit.
const DEFAULT_MAX_ENCODED_REPORT_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// Divisor applied to `MUUNDO_MAX_SERVER_BYTES` to derive BOTH the DEFAULT
/// spool budget AND the hard cap on any configured spool budget when the temp
/// directory is memory-backed (tmpfs). Spool bytes on a tmpfs TMPDIR are process
/// RAM that escapes the analysis memory semaphore — see [`resolve_spool_budget`]
/// — so they must stay a bounded share of the process budget. `2` ⇒ at most half
/// the server budget goes to spool, leaving the other half for analysis, so
/// analysis-RAM + spool-RAM never exceeds `MUUNDO_MAX_SERVER_BYTES` (main()
/// subtracts the resolved spool from the analysis budget on a memory-backed
/// TMPDIR). Formerly a fixed 8 GiB, which could be 2× the server budget and, on
/// tmpfs, silently double the process's real RAM ceiling.
const SPOOL_BUDGET_SERVER_DIVISOR: u64 = 2;

/// Fraction (num/den) of the temp filesystem's *available* space the spool may
/// claim, leaving headroom for everything else writing there (and for the file
/// the OS may not reclaim until an open handle is dropped). `4/5` ⇒ 80%.
const SPOOL_TEMPFS_HEADROOM_NUM: u64 = 4;
const SPOOL_TEMPFS_HEADROOM_DEN: u64 = 5;

/// What the temp filesystem is backed by. THREE states, because "we asked and
/// it is disk" and "we could not tell" must not collapse into the same `false`:
/// capacity (`statvfs`) and backing (`statfs`) are separate syscalls, so a
/// probe can succeed at measuring free space while failing to identify the
/// filesystem type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TempBacking {
    /// Positively identified as a non-memory filesystem — spool bytes are real
    /// storage and do not compete with analysis memory.
    Disk,
    /// Positively identified as tmpfs/ramfs — spool bytes ARE process RAM.
    Memory,
    /// Could not be determined: the `statfs` call failed, or this platform has
    /// no reliable detector. Treated exactly like `Memory` everywhere it
    /// matters — assuming disk here is what lets a configured budget exceed
    /// both memory and disk on the hosts we cannot measure.
    Unknown,
}

/// Capacity and backing of the temporary filesystem the spool writes to,
/// probed once at startup.
#[derive(Clone, Copy, Debug)]
struct TempCapacity {
    available_bytes: u64,
    backing: TempBacking,
}

/// Is the spool's storage PROVEN to be real disk — i.e. bytes that do not
/// compete with the process's analysis memory?
///
/// True ONLY for an explicit [`TempBacking::Disk`] classification. A failed
/// probe (`None`), an unidentifiable filesystem (`Unknown`), or a memory-backed
/// one all return false and are routed through the conservative clamp and the
/// analysis-budget subtraction.
fn spool_storage_proven_disk(temp: Option<TempCapacity>) -> bool {
    matches!(temp.map(|t| t.backing), Some(TempBacking::Disk))
}

/// The analysis memory budget that remains once the streaming buffers and the
/// spool reservation are taken out of `MUUNDO_MAX_SERVER_BYTES`.
///
/// * Streaming buffers come out ALWAYS: they are process RAM wherever the temp
///   dir lives. Leaving them out is what let a stalled client push the process
///   past the ceiling it advertises.
/// * Proven-disk spool storage → nothing more (spool bytes are on separate
///   storage and do not compete for process RAM).
/// * Otherwise (tmpfs, or an unprobeable temp dir) → also minus the spool, each
///   step computed with `checked_sub`, so `analysis + buffers + spool ≤
///   server_mem_budget` holds by construction.
///
/// Returns `None` when the combination is UNSATISFIABLE — the spool consumes the
/// whole budget (or all but a sliver too small to admit any analysis). Callers
/// must fail startup rather than floor the value: booting with a token analysis
/// budget accepts requests that can never be admitted.
fn resolve_analysis_budget(
    server_mem_budget: u64,
    spool_capacity: u64,
    buffer_capacity: u64,
    temp: Option<TempCapacity>,
) -> Option<u64> {
    // Streaming buffers are ALWAYS process RAM. Unlike the spool there is no
    // disk to move them to, so they come out of the budget on every host.
    let after_buffers = server_mem_budget.checked_sub(buffer_capacity)?;
    if spool_storage_proven_disk(temp) {
        return Some(after_buffers).filter(|analysis| *analysis >= MIB);
    }
    after_buffers
        .checked_sub(spool_capacity)
        .filter(|analysis| *analysis >= MIB)
}

/// The share of the server budget streaming buffers may take when nothing is
/// configured: enough for the concurrency the operator asked for, capped.
const BUFFER_BUDGET_SERVER_DIVISOR: u64 = 16;

/// Resolve the aggregate streaming-buffer budget.
///
/// The nominal figure is what `max_concurrent` responses need to each read a
/// FULL batch: `max_concurrent * (batch + floor)`. It is capped at a fraction of
/// the server budget so a large concurrency setting cannot quietly claim the
/// whole process, and floored at one reader's minimum — below that no response
/// could stream at all, which is a worse failure than reading in smaller bites.
///
/// Returns `(effective, Some(reason))` when it clamped, so main() can say WHY.
/// `None` for the whole result means the server budget cannot even cover one
/// reader; startup fails rather than advertising a ceiling it will exceed on the
/// first response.
fn resolve_buffer_budget(
    server_mem_budget: u64,
    max_concurrent: usize,
    chunk_size: usize,
    batch_chunks: usize,
) -> Option<(u64, Option<String>)> {
    let floor = BufferPermit::floor(chunk_size);
    let per_reader = floor + (chunk_size as u64) * (batch_chunks as u64);
    let nominal = per_reader.saturating_mul(max_concurrent.max(1) as u64);
    let cap = server_mem_budget / BUFFER_BUDGET_SERVER_DIVISOR;

    if cap < floor {
        return None;
    }
    if nominal > cap {
        return Some((
            cap,
            Some(format!(
                "streaming-buffer budget {nominal} (concurrency {max_concurrent} x \
                 {per_reader} bytes) exceeds 1/{BUFFER_BUDGET_SERVER_DIVISOR} of \
                 MUUNDO_MAX_SERVER_BYTES ({server_mem_budget}); capping to {cap}. Responses \
                 read in smaller batches under load rather than exceeding the process budget."
            )),
        ));
    }
    Some((nominal, None))
}

/// Resolve the effective aggregate spool budget from the configured value, the
/// server memory budget, and the temp filesystem's capacity/backing.
///
/// Two clamps, each fail-safe (never raises the value, only lowers it):
/// 1. **Process-budget cap** — applied whenever the storage is NOT proven to be
///    real disk (tmpfs, or an unprobeable temp dir): spooled bytes may be
///    process RAM the analysis semaphore does not account for, so the budget is
///    capped at `server_mem_budget / SPOOL_BUDGET_SERVER_DIVISOR`. Combined with
///    main() subtracting the result from the analysis budget, this keeps
///    analysis-RAM + spool-RAM ≤ `MUUNDO_MAX_SERVER_BYTES`.
/// 2. **Capacity cap** — when capacity IS known, the budget never exceeds a
///    headroom fraction of the filesystem's actually-available space, so a full
///    spool cannot ENOSPC the temp dir (whether it is RAM or real disk).
///
/// Returns `(effective_budget, Some(reason))` when it clamped, so main() can log
/// WHY the configured value was reduced. Pure arithmetic (capacity is probed by
/// the caller) so the invariants are unit-tested directly.
fn resolve_spool_budget(
    configured_spool: u64,
    server_mem_budget: u64,
    temp: Option<TempCapacity>,
) -> (u64, Option<String>) {
    let mut effective = configured_spool;
    let mut reasons: Vec<String> = Vec::new();

    // Fail CLOSED on unknown backing: only proven-disk storage escapes the
    // process-budget cap.
    if !spool_storage_proven_disk(temp) {
        let server_cap = default_spool_budget(server_mem_budget);
        if effective > server_cap {
            let why = match temp.map(|t| t.backing) {
                Some(TempBacking::Memory) => {
                    "temp dir is memory-backed (tmpfs) so spool bytes are RAM"
                }
                Some(TempBacking::Unknown) => {
                    "temp dir capacity was measured but its filesystem type could not be \
                     identified, so it may be RAM"
                }
                // Disk never reaches here (it is proven storage).
                _ => "temp dir capacity/backing could not be probed, so it may be RAM",
            };
            reasons.push(format!(
                "{why}; capping {} to 1/{} of MUUNDO_MAX_SERVER_BYTES ({} bytes) = {} so \
                 analysis + spool stay within the process budget",
                effective, SPOOL_BUDGET_SERVER_DIVISOR, server_mem_budget, server_cap,
            ));
            effective = server_cap;
        }
    }

    if let Some(t) = temp {
        let fs_cap = (t.available_bytes / SPOOL_TEMPFS_HEADROOM_DEN)
            .saturating_mul(SPOOL_TEMPFS_HEADROOM_NUM)
            .max(1);
        if effective > fs_cap {
            reasons.push(format!(
                "temp filesystem has {} bytes available; capping spool to {}/{} of that = {} \
                 to leave headroom and avoid exhausting it",
                t.available_bytes, SPOOL_TEMPFS_HEADROOM_NUM, SPOOL_TEMPFS_HEADROOM_DEN, fs_cap,
            ));
            effective = fs_cap;
        }
    }

    effective = effective.max(1);
    let reason = if reasons.is_empty() {
        None
    } else {
        Some(reasons.join("; "))
    };
    (effective, reason)
}

/// Probe the temp filesystem's available capacity and its backing.
///
/// Best-effort and never blocks startup. A `statvfs` failure (or a non-Unix
/// target) yields `None` — nothing is known. A `statvfs` SUCCESS paired with a
/// backing that cannot be identified yields `Some` with
/// [`TempBacking::Unknown`], so the capacity clamp still applies while the
/// storage is treated as possibly-RAM.
#[cfg(unix)]
#[allow(
    unsafe_code,
    reason = "statvfs(3) fills a caller-owned struct. The buffer is stack-owned and \
              zeroed, the path a `CString` that outlives the call, and the result is \
              read only when the return code says it was written."
)]
fn probe_temp_capacity(dir: &std::path::Path) -> Option<TempCapacity> {
    use std::os::unix::ffi::OsStrExt;
    let c_path = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;

    // Available bytes: statvfs is portable across Unix. f_bavail is the count of
    // blocks available to a non-root process; f_frsize is the fragment size.
    let available_bytes = unsafe {
        let mut vfs: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(c_path.as_ptr(), &mut vfs) != 0 {
            return None;
        }
        (vfs.f_bavail as u64).saturating_mul(vfs.f_frsize as u64)
    };

    Some(TempCapacity {
        available_bytes,
        backing: temp_backing(&c_path),
    })
}

// MUTATION NOTE: this body is NOT COMPILED on Linux, so no test running here
// can cover it. Mutants against it survive every measurement taken on this
// platform and would have to be measured on the target that compiles it.
/// No `statvfs` on this target: nothing is known about the temp filesystem.
#[cfg(not(unix))]
fn probe_temp_capacity(_dir: &std::path::Path) -> Option<TempCapacity> {
    None
}

/// Classify what `path` is stored on. Linux-only via `statfs().f_type`.
///
/// A failed `statfs` returns [`TempBacking::Unknown`] — NOT `Disk`. Reporting
/// disk on a syscall failure is exactly the fail-open that lets the spool budget
/// escape the process ceiling.
#[cfg(target_os = "linux")]
#[allow(
    unsafe_code,
    reason = "statfs(2) fills a caller-owned struct, under the same rules as the \
              capacity probe above."
)]
fn temp_backing(c_path: &std::ffi::CStr) -> TempBacking {
    unsafe {
        let mut fs: libc::statfs = std::mem::zeroed();
        if libc::statfs(c_path.as_ptr(), &mut fs) != 0 {
            // The probe itself failed: we do not know, and not knowing means
            // the bytes may be RAM.
            return TempBacking::Unknown;
        }
        // f_type is i64 on some arches, u32/i32 on others; widen through i64.
        backing_from_fs_magic(fs.f_type as i64)
    }
}

/// Which storage a filesystem magic number names.
///
/// Split out from the `statfs` call so the decision can be tested without one:
/// it is what decides whether spooled bytes count against the process memory
/// budget. Read a tmpfs as disk and the spool escapes the ceiling it exists to
/// respect — the server then holds the whole spool in RAM on top of every
/// analysis, which is how a box runs out of memory under load.
#[cfg(target_os = "linux")]
fn backing_from_fs_magic(ty: i64) -> TempBacking {
    // From <linux/magic.h>.
    const TMPFS_MAGIC: i64 = 0x0102_1994;
    const RAMFS_MAGIC: i64 = 0x8584_58f6;
    if ty == TMPFS_MAGIC || ty == RAMFS_MAGIC {
        TempBacking::Memory
    } else {
        TempBacking::Disk
    }
}

// MUTATION NOTE: not compiled on Linux — same as the `probe_temp_capacity`
// fallback above. Measured only on a non-Linux Unix.
/// No reliable detector on this platform, so the backing is UNKNOWN — never
/// assumed to be disk.
#[cfg(all(unix, not(target_os = "linux")))]
fn temp_backing(_c_path: &std::ffi::CStr) -> TempBacking {
    TempBacking::Unknown
}

/// Server-wide byte admission: bounds the SUM of concurrent reservations to a
/// fixed capacity. Grows via CAS so the total can never overshoot; releases are
/// exact (each holder returns precisely what it reserved).
///
/// Two of these exist. One bounds spool-FILE bytes ([`SpoolReservation`]); the
/// other bounds streaming-BUFFER bytes ([`BufferPermit`]). They were one
/// mechanism and one budget for a long time, and the buffers were simply not
/// admitted at all — see [`BufferPermit`] for what that cost.
struct ByteBudget {
    capacity: u64,
    used: AtomicU64,
}

impl ByteBudget {
    /// A budget of `capacity` bytes with nothing reserved, shared through `Arc`
    /// by every holder.
    fn new(capacity: u64) -> Arc<Self> {
        Arc::new(Self {
            capacity,
            used: AtomicU64::new(0),
        })
    }

    /// Currently-reserved bytes. Exercised by the lifecycle tests; kept on the
    /// type (rather than test-local) as the budget's operational introspection
    /// point.
    #[cfg_attr(not(test), allow(dead_code))]
    fn used(&self) -> u64 {
        self.used.load(AtomicOrdering::Acquire)
    }

    /// The configured ceiling. Read by the writer to tell a report that can
    /// NEVER fit from one that merely lost a race for shared space.
    fn capacity(&self) -> u64 {
        self.capacity
    }

    /// Try to reserve `n` more bytes; `false` when it would exceed capacity.
    fn try_reserve(&self, n: u64) -> bool {
        let mut cur = self.used.load(AtomicOrdering::Relaxed);
        loop {
            let next = match cur.checked_add(n) {
                Some(v) if v <= self.capacity => v,
                _ => return false,
            };
            match self.used.compare_exchange_weak(
                cur,
                next,
                AtomicOrdering::AcqRel,
                AtomicOrdering::Relaxed,
            ) {
                Ok(_) => return true,
                Err(actual) => cur = actual,
            }
        }
    }

    /// Return `n` bytes.
    ///
    /// Saturating, not wrapping. A release of more than is held is a bug in the
    /// caller, and `fetch_sub` answers it with ~2^64 — a budget that then admits
    /// everything, silently, which is worse than the leak that a floor at zero
    /// costs. The debug assertion makes it loud where it can be.
    fn release(&self, n: u64) {
        debug_assert!(
            self.used.load(AtomicOrdering::Acquire) >= n,
            "releasing {n} bytes against {} reserved",
            self.used.load(AtomicOrdering::Acquire),
        );
        let mut cur = self.used.load(AtomicOrdering::Relaxed);
        loop {
            let next = cur.saturating_sub(n);
            match self.used.compare_exchange_weak(
                cur,
                next,
                AtomicOrdering::AcqRel,
                AtomicOrdering::Relaxed,
            ) {
                Ok(_) => return,
                Err(actual) => cur = actual,
            }
        }
    }
}

/// RAII share of the spool [`ByteBudget`]: grows incrementally while the encoder
/// writes, releases everything it reserved on drop — whether the spool
/// completed, failed mid-encode, timed out, or the client disconnected.
struct SpoolReservation {
    budget: Arc<ByteBudget>,
    reserved: u64,
}

impl SpoolReservation {
    /// An empty reservation against `budget`; it grows as the encoder writes.
    fn new(budget: Arc<ByteBudget>) -> Self {
        Self {
            budget,
            reserved: 0,
        }
    }

    /// Reserve `additional` bytes on top of what this reservation holds.
    fn grow(&mut self, additional: u64) -> bool {
        if self.budget.try_reserve(additional) {
            self.reserved += additional;
            true
        } else {
            false
        }
    }

    /// Bytes this reservation currently holds.
    fn held(&self) -> u64 {
        self.reserved
    }

    /// The whole budget's ceiling — what "this report alone cannot fit" means.
    fn capacity(&self) -> u64 {
        self.budget.capacity()
    }

    /// Give `refunded` bytes back to the budget immediately, without waiting for
    /// drop.
    ///
    /// A single `write()` reserves the FULL slice, but the inner writer may
    /// accept fewer bytes (a legal short write). The caller then retries the
    /// remainder — reserving it AGAIN — so unless the shortfall is returned
    /// right away it is charged twice, and a stream of short writes can exhaust
    /// spool capacity though the file on disk never grew past the reserved sum.
    /// `used()` must always track the real spool length.
    fn refund(&mut self, refunded: u64) {
        let give_back = refunded.min(self.reserved);
        // MUTATION NOTE: `> 0` reading as `>= 0` is EQUIVALENT, not untested.
        // `release(0)` is `fetch_sub(0)` — no notify, no log, no other effect —
        // and `reserved -= 0` changes nothing. The guard skips two no-ops; it
        // is not a correctness boundary, and no test can distinguish the two.
        if give_back > 0 {
            self.budget.release(give_back);
            self.reserved -= give_back;
        }
    }
}

impl Drop for SpoolReservation {
    /// Return every byte still held, on every path out: success, error or
    /// cancellation.
    fn drop(&mut self) {
        self.budget.release(self.reserved);
    }
}
/// One mebibyte, the unit in which memory permits are counted (keeps the
/// semaphore's permit total small even for multi-GiB budgets). The same unit
/// [`resolve_memory_admission`] counts in; kept here because the spool and
/// buffer arithmetic below also measure in MiB.
const MIB: u64 = 1024 * 1024;

/// Plan the weighted-memory admission for the HTTP server, refusing a
/// configuration that squeezes the per-request source cap below a meaningful
/// workload.
///
/// A pure wrapper around [`resolve_memory_admission`]: it returns the same
/// `(max_total_bytes, budget_units, request_weight)` triple, but as an `Err`
/// naming the three settings that produced an unusable cap — a budget so small,
/// a concurrency so high, or an amplification so large that
/// [`resolve_memory_admission`] reduced `max_total_bytes` to zero or below
/// [`muundo_core::MIN_EFFECTIVE_TOTAL_BYTES`] (the same floor the MCP server
/// enforces). `main` turns that error into a **start-up failure**, so the
/// process never binds a listener only to answer 500 to every analysis.
fn plan_http_admission(
    analysis_mem_budget: u64,
    rss_amplification: u64,
    max_concurrent: usize,
    configured_total: u64,
) -> Result<(u64, u64, u32), String> {
    let (max_total_bytes, budget_units, request_weight) = resolve_memory_admission(
        analysis_mem_budget,
        rss_amplification,
        max_concurrent,
        configured_total,
    );
    if max_total_bytes < muundo_core::MIN_EFFECTIVE_TOTAL_BYTES {
        return Err(format!(
            "the memory budget admits only {max_total_bytes} bytes of source per analysis \
             (below the {}-byte floor for a meaningful workload): {max_concurrent} concurrent \
             analyses at ~{rss_amplification}x amplification do not fit the analysis budget \
             {analysis_mem_budget}. Raise MUUNDO_MAX_SERVER_BYTES, lower \
             MUUNDO_ANALYZE_MAX_CONCURRENT, or lower MUUNDO_RSS_AMPLIFICATION.",
            muundo_core::MIN_EFFECTIVE_TOTAL_BYTES,
        ));
    }
    Ok((max_total_bytes, budget_units, request_weight))
}

// ============================================================================
// Application State
// ============================================================================

/// Test-only: a point where a blocking task parks, so a test can look at what
/// it holds before letting it go.
///
/// It gives up after 30 s on its own: a test that panics before releasing it
/// must fail, not hang the runtime's shutdown on a thread that never returns.
#[cfg(test)]
#[derive(Default)]
struct TestHold {
    entered: std::sync::atomic::AtomicBool,
    released: std::sync::Mutex<bool>,
    wake: std::sync::Condvar,
}

#[cfg(test)]
impl TestHold {
    /// Called by the task: say it is here, then wait to be released.
    fn park(&self) {
        self.entered.store(true, AtomicOrdering::SeqCst);
        let released = self.released.lock().unwrap_or_else(|e| e.into_inner());
        let _ = self
            .wake
            .wait_timeout_while(released, Duration::from_secs(30), |r| !*r);
    }

    /// Whether a task has parked here.
    fn entered(&self) -> bool {
        self.entered.load(AtomicOrdering::SeqCst)
    }

    /// Let every parked task go.
    fn release(&self) {
        *self.released.lock().unwrap_or_else(|e| e.into_inner()) = true;
        self.wake.notify_all();
    }
}

/// Everything a handler needs, resolved once at start-up from the `MUUNDO_*`
/// settings and shared by every request.
struct AppState {
    /// This build's version, as `/health` and `/info` report it.
    version: String,
    /// Canonicalized workspace base directory; `/analyze` rejects any `root`
    /// outside this directory.
    workspace_base: PathBuf,
    /// The spellings a request may name the base by, for the lexical check
    /// that runs before anything is resolved: the canonical base, and the
    /// base as the operator wrote it. See [`base_spellings`].
    workspace_base_spellings: Vec<PathBuf>,
    /// Required value of the `X-API-Key` header, if configured.
    api_key: Option<String>,
    /// Whether this deployment may serve from storage it cannot vouch for.
    ///
    /// Resolved once at start-up and applied to EVERY request's canonical root,
    /// not only to the workspace base: a base on local storage can contain a
    /// mount, and `/analyze` takes the subdirectory as its root. Checking only
    /// the base classified the wrong path.
    shared_workspace_policy: SharedWorkspacePolicy,
    /// Test-only: how many times `analyze_handler` was ENTERED **through this
    /// app**. The auth tests assert it stays at zero for a request that must be
    /// refused earlier — the handler sits behind both the concurrency guard and
    /// the `Json` extractor, so never entering it is what proves neither ran.
    ///
    /// Per state, not a process-global static. Cargo runs tests in parallel, so
    /// a global counter made `before == after` an assertion about every OTHER
    /// test as well: any test that legitimately entered the handler in the same
    /// window failed this one. Proven by pausing 400 ms inside the window, where
    /// it fails on unmodified code.
    #[cfg(test)]
    handler_entries: Arc<AtomicU64>,
    /// TypeScript state-flow strategy, resolved once at start-up from
    /// `MUUNDO_TS_STATEFLOW_STRATEGY` and applied to every `/analyze` request —
    /// like every other `MUUNDO_*` knob on this struct, and for the same
    /// reason: an invalid value must stop the process, not each request.
    ts_stateflow_strategy: TsStateflowStrategy,
    /// Analyzer resource limits, resolved once at startup from the
    /// `MUUNDO_MAX_*` env vars (falling back to the core defaults) and
    /// applied to every `/analyze` request.
    max_file_size: u64,
    max_total_bytes: u64,
    max_file_count: usize,
    /// Call text one file may keep (`MUUNDO_MAX_CALL_TEXT_BYTES`); a file
    /// past it is read in part, and the report says so.
    max_call_text_bytes: u64,
    /// Gate on concurrently *running* analyses. Distinct from tower's
    /// `concurrency_limit`, whose permit is bound to the handler future and is
    /// released the instant that future is dropped (timeout / client
    /// disconnect). A `spawn_blocking` analysis cannot be forcibly aborted, so
    /// it keeps burning a CPU thread after the future is gone. This permit is
    /// moved *into* the blocking closure, so it is released only when the
    /// analysis thread truly exits — making the cap reflect real in-flight CPU
    /// work, not just live request futures.
    analyze_permits: Arc<tokio::sync::Semaphore>,
    /// Server-wide WEIGHTED memory admission. A fixed request-count semaphore
    /// alone lets N analyses each admit up to `max_total_bytes` of source, and
    /// tree-sitter + the extracted graphs amplify that by a large factor
    /// (`MUUNDO_RSS_AMPLIFICATION`, ~150× measured on dense input), so N
    /// concurrent maximum-size inputs can exhaust host memory. This semaphore
    /// holds `MUUNDO_MAX_SERVER_BYTES` worth of permits (in MiB units) and each
    /// request reserves `request_memory_weight` of them for its worst-case
    /// retained footprint — bounding the SUM of concurrent analyses' memory to
    /// the configured global budget regardless of the count cap. The permit is
    /// moved into the blocking closure, released only at true thread exit.
    analyze_memory_permits: Arc<tokio::sync::Semaphore>,
    /// How many MiB units `analyze_memory_permits` was created with — the
    /// whole budget, which the semaphore itself does not report. `/verify`
    /// sizes its body cap on it, so a reservation can never ask for more than
    /// exists and wait for ever.
    memory_budget_units: u64,
    /// Test-only: how many `/verify` reports have STARTED decoding, so a test
    /// can prove none starts without its reservation.
    #[cfg(test)]
    report_decodes: Arc<AtomicU64>,
    /// Test-only: when set, a `/verify` task parks here after decoding its
    /// report, holding its reservation, until the test releases it.
    #[cfg(test)]
    verify_hold: Option<Arc<TestHold>>,
    /// Test-only: the same, for an `/analyze` task holding its permits.
    #[cfg(test)]
    analyze_hold: Option<Arc<TestHold>>,
    /// The most bytes one index question may read, and the MiB-unit weight it
    /// reserves for them.
    ///
    /// AN INDEX QUESTION IS NOT FREE. It answers from a file the server wrote,
    /// so it runs no analysis and took no permit at all — but it parses that file
    /// into memory, and several questions at once each held a copy. The cap is
    /// the same per-analysis source ceiling admission already resolved, so it
    /// falls with the host's budget instead of staying at the report ceiling.
    index_budget_bytes: u64,
    index_memory_weight: u32,
    /// MiB-unit weight each request reserves from `analyze_memory_permits`:
    /// `ceil(max_total_bytes × rss_amplification / MiB)`, clamped to the budget.
    request_memory_weight: u32,
    /// Deadline for transmitting an `/analyze` response BODY, from the moment the
    /// serialized bytes are handed to the response. The handler timeout only
    /// covers producing the response headers/body handle — NOT the streaming of
    /// the body to the client — so a slow or stalled client could otherwise hold
    /// its weighted memory permit indefinitely. When this deadline elapses the
    /// permit is released and the body is ended (see `json_report_response`).
    /// Body-transmission IDLE timeout: expires the response only when the
    /// client polls no chunk for this long; every emitted chunk resets it.
    /// Configured via `MUUNDO_ANALYZE_BODY_IDLE_TIMEOUT_SECS`.
    body_idle_timeout: Duration,
    /// HARD ceiling on one body transmission regardless of progress (bounds a
    /// deliberate trickle). Configured via `MUUNDO_ANALYZE_BODY_TIMEOUT_SECS`.
    body_hard_timeout: Duration,
    /// Hard ceiling on a single response's encoded size. The report is spooled
    /// incrementally to a temp file and aborts once it crosses this — bounding
    /// disk/transmission for a pathological graph. Configured via
    /// `MUUNDO_MAX_ENCODED_REPORT_BYTES`.
    max_encoded_report_bytes: u64,
    /// Where `/snapshot` writes and `/query` reads, resolved ONCE at start-up
    /// from `MUUNDO_SNAPSHOT_DIR` (else the machine's cache directory) — like
    /// every other `MUUNDO_*` knob here, and for the same reason: a setting
    /// read per request is a setting that can change under two requests of the
    /// same session. Never a path from a request: that would be a place a
    /// caller could make this process write.
    snapshot_store: PathBuf,
    /// Server-wide temporary-disk budget shared by all in-flight spooled
    /// responses (`MUUNDO_MAX_SPOOL_BYTES`); reservations grow with the
    /// encoder and release when each response finishes streaming.
    spool_budget: Arc<ByteBudget>,
    /// Server-wide RAM budget for the read buffers of in-flight responses.
    /// Derived at startup from `MUUNDO_ANALYZE_MAX_CONCURRENT` and
    /// `MUUNDO_MAX_SERVER_BYTES` — there is no knob of its own, because an
    /// operator setting it independently of the concurrency it must serve can
    /// only get the two into contradiction. Streaming is NOT bounded by the
    /// analysis semaphore — that permit is released when the response starts,
    /// not when its body ends — so without this the buffers of N stalled
    /// clients sit outside the advertised process ceiling. See
    /// [`BufferPermit`].
    buffer_budget: Arc<ByteBudget>,
}

// ============================================================================
// Request / Response Models
// ============================================================================

/// A JSON body, refused in the SAME shape as everything else this server
/// refuses.
///
/// `Json<T>` answers a bad body with axum's own plain-text rejection, so a
/// caller who mistypes a field gets a different document from every other
/// error the server produces — and has to parse two formats to find out what
/// went wrong. This wrapper keeps the rejection's status (400 for a body that
/// is not JSON, 422 for one that is JSON but not this request) and puts the
/// reason in `ErrorResponse`.
///
/// It rejects BEFORE the handler, which is what keeps `AppState::handler_entries`
/// meaning "a request the server accepted".
struct RequestJson<T>(T);

impl<S, T> FromRequest<S> for RequestJson<T>
where
    Json<T>: FromRequest<S, Rejection = JsonRejection>,
    S: Send + Sync,
{
    type Rejection = (StatusCode, Json<ErrorResponse>);

    /// Parse the body as `T`, or refuse with axum's status in this server's
    /// envelope.
    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        match Json::<T>::from_request(req, state).await {
            Ok(Json(value)) => Ok(Self(value)),
            Err(rejection) => {
                // Two different answers wear axum's statuses here: a body this
                // server will not buffer, and a body it could not read. A
                // caller shrinks the first and fixes the second, so they do not
                // share a code.
                let reason = if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
                    Refusal::RequestTooLarge
                } else {
                    Refusal::InvalidRequest
                };
                Err((
                    rejection.status(),
                    Json(ErrorResponse::refused(reason, rejection.body_text())),
                ))
            }
        }
    }
}

/// A field this server does not know is a REFUSAL, not a shrug.
///
/// Without `deny_unknown_fields`, `{"languages_": ["rust"]}` parsed, the typo
/// was dropped, and the analysis ran over every language — a different job from
/// the one asked for, reported as a success. The same for
/// `include_call_graph` misspelled: the caller gets the default and no way to
/// know their setting never arrived.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AnalyzeRequest {
    root: String,
    #[serde(default)]
    languages: Vec<String>,
    #[serde(default = "default_true")]
    include_call_graph: bool,
    #[serde(default = "default_true")]
    include_doc_coverage: bool,
}

/// Serde default for the `include_*` switches: on unless the request turns it off.
fn default_true() -> bool {
    true
}

/// An empty `MUUNDO_API_KEY` means NO key is configured — never a key whose
/// value is the empty string, which every caller could then present. The
/// inverse slip is worse: dropping a key the operator really set leaves the
/// server running with NO authentication while its configuration says it is
/// protected. Extracted from `main` so the rule is testable.
fn sanitize_api_key(raw: Option<String>) -> Option<String> {
    raw.filter(|s| !s.is_empty())
}

/// The spool budget an operator gets when they configure none: a fraction of
/// the server budget, so the two can never be set into contradiction. Never
/// zero — a zero spool budget refuses every response instead of spooling a
/// small one. Extracted from `main` so the arithmetic is testable.
fn default_spool_budget(server_mem_budget: u64) -> u64 {
    (server_mem_budget / SPOOL_BUDGET_SERVER_DIVISOR).max(1)
}

/// The `/health` answer: that the process is up, and which version it runs.
#[derive(Debug, Serialize)]
struct HealthResponse {
    /// Always `ok`.
    status: String,
    /// This build's version.
    version: String,
}

/// What a refused request gets back.
///
/// Two fields, and the split is the point: `error` is a sentence for a person
/// and may be reworded at any time; `reason`
/// is a stable code a client, a CI gate or a metric can compare, and is never
/// re-spelled once published. It is absent where a refusal has no code yet —
/// absent is honest, where a value like "unknown" is not.
#[derive(Debug, Serialize)]
struct ErrorResponse {
    error: String,
    reason: &'static str,
}

impl ErrorResponse {
    /// A refusal this server names.
    fn refused(reason: Refusal, error: impl Into<String>) -> Self {
        Self {
            error: error.into(),
            reason: reason.code(),
        }
    }

    /// A refusal the ENGINE decided: its code comes from the engine, so the
    /// same failure is called the same thing here, on the command line, and in
    /// a report. Only the HTTP status is this surface's business.
    ///
    /// The SENTENCE is the engine's path-free one, never its `Display`. A
    /// `Display` interpolates what the failure carried, and what it carries is
    /// often a path on this machine: the canonical root a walk resolved, the
    /// file a parse died in. That went out in the body — so a caller who could
    /// provoke an internal failure read the server's layout off the answer,
    /// under a contract that promises no refusal names a path. The full error
    /// goes to the log, where the operator is.
    fn engine(error: &muundo_core::Error) -> Self {
        Self {
            error: error.public_reason().to_string(),
            reason: error.code(),
        }
    }

    /// A path inside the analysed tree that broke containment — classified by
    /// the engine, and named with the code a report carries for it.
    fn containment(code: SkipReason, error: impl Into<String>) -> Self {
        Self {
            error: error.into(),
            reason: code.code(),
        }
    }
}

/// Every refusal this server answers, as the stable code beside its sentence.
///
/// THERE IS NO WAY TO BUILD AN UNCODED REFUSAL. That is the point of the enum:
/// `ErrorResponse` has no constructor that leaves `reason` out, so a refusal
/// added tomorrow has to name itself, and a client can rely on the field being
/// there rather than on it being there *sometimes*. A half-populated code is
/// worse than none — it sends a caller back to matching English prose while
/// looking like it does not.
///
/// A code is never re-spelled once published. The prose beside it may be
/// reworded freely.
///
/// Two rules that decide when two sites share a code:
/// * the same EVENT gets one code even when it is detected in two places —
///   `root_outside_boundary` is answered by the handler and, on a rename in
///   between, by the engine a moment later;
/// * a different ACTION gets a different code — `report_over_encoded_cap` and
///   `report_exceeds_spool_capacity` are both 413 and name different settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refusal {
    /// The body did not parse, or carried a field this server does not know.
    InvalidRequest,
    /// The body was larger than this server accepts.
    RequestTooLarge,
    /// `/analyze` is not served at all: no `MUUNDO_API_KEY` is configured.
    AnalysisDisabled,
    /// The `X-API-Key` header was missing or wrong.
    InvalidApiKey,
    /// The requested root could not be resolved.
    InvalidRoot,
    /// The root lives on storage this deployment will not analyse.
    StorageNotPermitted,
    /// The encoded report is larger than `MUUNDO_MAX_ENCODED_REPORT_BYTES`.
    ReportOverEncodedCap,
    /// The encoded report is larger than the whole spool.
    ReportExceedsSpoolCapacity,
    /// The spool is full of other responses right now.
    SpoolCapacityUnavailable,
    /// No analysis capacity right now.
    CapacityUnavailable,
    /// The deadline passed — the timeout elapsed, or the caller left.
    AnalysisTimeout,
    /// The report could not be encoded.
    ReportEncodeFailed,
    /// The architecture declaration cannot be read, or says two things.
    InvalidDeclaration,
    /// The declaration cannot be drawn in the language asked so that the
    /// drawing reads back as the same declaration.
    NotDrawable,
    /// Even with every list emptied, the answer is larger than `max_bytes`.
    AnswerTooLarge,
    /// Something in this server broke.
    InternalError,
}

/// The published code of each [`Refusal`], in the order the variants are
/// declared: a variant's discriminant is its index here. The length follows the
/// last variant, so a variant inserted before it without a line here stops the
/// build; one appended after it must extend the length as well.
const REFUSAL_CODES: [&str; Refusal::InternalError as usize + 1] = [
    "invalid_request",               // InvalidRequest
    "request_too_large",             // RequestTooLarge
    "analysis_disabled",             // AnalysisDisabled
    "invalid_api_key",               // InvalidApiKey
    "invalid_root",                  // InvalidRoot
    "storage_not_permitted",         // StorageNotPermitted
    "report_over_encoded_cap",       // ReportOverEncodedCap
    "report_exceeds_spool_capacity", // ReportExceedsSpoolCapacity
    "spool_capacity_unavailable",    // SpoolCapacityUnavailable
    "capacity_unavailable",          // CapacityUnavailable
    "analysis_timeout",              // AnalysisTimeout
    "report_encode_failed",          // ReportEncodeFailed
    "invalid_declaration",           // InvalidDeclaration
    "not_drawable",                  // NotDrawable
    "answer_too_large",              // AnswerTooLarge
    "internal_error",                // InternalError
];

impl Refusal {
    /// The stable machine code sent as `reason`, read from [`REFUSAL_CODES`].
    const fn code(self) -> &'static str {
        REFUSAL_CODES[self as usize]
    }

    /// Every code there is, for the guards that check each one is published
    /// and each one is spelled once. The match is exhaustive on purpose: a
    /// variant added without a line in the list stops the build.
    ///
    /// Test-only: nothing at runtime enumerates the vocabulary — a response
    /// names one refusal — so a shipped binary carries no copy of the list.
    #[cfg(test)]
    fn all() -> &'static [Refusal] {
        /// Never called. Its exhaustive match is what stops the build when a
        /// variant is added without a line in the list below.
        fn _every_variant_is_listed_below(r: Refusal) {
            match r {
                Refusal::InvalidRequest
                | Refusal::RequestTooLarge
                | Refusal::AnalysisDisabled
                | Refusal::InvalidApiKey
                | Refusal::InvalidRoot
                | Refusal::StorageNotPermitted
                | Refusal::ReportOverEncodedCap
                | Refusal::ReportExceedsSpoolCapacity
                | Refusal::SpoolCapacityUnavailable
                | Refusal::CapacityUnavailable
                | Refusal::AnalysisTimeout
                | Refusal::ReportEncodeFailed
                | Refusal::InvalidDeclaration
                | Refusal::NotDrawable
                | Refusal::AnswerTooLarge
                | Refusal::InternalError => (),
            }
        }
        &[
            Refusal::InvalidRequest,
            Refusal::RequestTooLarge,
            Refusal::AnalysisDisabled,
            Refusal::InvalidApiKey,
            Refusal::InvalidRoot,
            Refusal::StorageNotPermitted,
            Refusal::ReportOverEncodedCap,
            Refusal::ReportExceedsSpoolCapacity,
            Refusal::SpoolCapacityUnavailable,
            Refusal::CapacityUnavailable,
            Refusal::AnalysisTimeout,
            Refusal::ReportEncodeFailed,
            Refusal::InvalidDeclaration,
            Refusal::NotDrawable,
            Refusal::AnswerTooLarge,
            Refusal::InternalError,
        ]
    }
}

// ============================================================================
// Handlers
// ============================================================================

/// `GET /health`: the liveness probe — `ok` and the running version.
async fn health_handler(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    Json(HealthResponse {
        status: "ok".to_string(),
        version: state.version.clone(),
    })
}

/// `GET /info`: the server's name, version, description and supported languages.
async fn info_handler(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    Json(serde_json::json!({
        "name": "muundo-server",
        "version": state.version,
        "description": "Muundo HTTP API — a typed code graph, computed from the source",
        "supported_languages": Language::supported_names(),
    }))
}

/// Constant-time byte-slice equality. `!=` on `&str`/`&[u8]` short-circuits on
/// the first differing byte, which leaks a prefix/length oracle through response
/// timing; an attacker can then recover the API key byte-by-byte. The length
/// comparison is intentionally the only early return (slice lengths are not a
/// useful secret here); the byte loop itself runs in time independent of *where*
/// the mismatch is. Dep-free to avoid pulling `subtle`/`ring` for one compare.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// An engine failure, as a response: the status this surface chose, the code
/// and sentence the engine owns — and the whole error in the log.
///
/// ONE place, because the rule it enforces is one a call site can only get
/// wrong: what reaches a caller is `public_reason`, never `Display`. The
/// `Display` is where the paths are, and the paths belong to this machine.
fn engine_refusal(
    status: StatusCode,
    error: &muundo_core::Error,
) -> (StatusCode, Json<ErrorResponse>) {
    tracing::warn!(
        reason = error.code(),
        detail = %error,
        "the engine refused an analysis"
    );
    (status, Json(ErrorResponse::engine(error)))
}

/// The analysis thread panicked or was dropped, as a response.
///
/// The message is FIXED, like every other refusal's. It used to interpolate the
/// `JoinError`, and a `JoinError` for a panic carries the panic's own message —
/// which is written by whichever `expect` or `unwrap` failed, deep in the
/// engine, and is routinely `"cannot read /srv/.../src/main.rs"`. So the one
/// answer that means "something in this server broke" was also the one that
/// described the server, past every other refusal that had been made path-free.
///
/// The whole error goes to the log, where the operator is and where the panic
/// message is the only thing worth having.
fn task_failure(join_err: &tokio::task::JoinError) -> (StatusCode, Json<ErrorResponse>) {
    tracing::error!(detail = %join_err, "the analysis task did not finish");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(ErrorResponse::refused(
            Refusal::InternalError,
            "the analysis did not finish",
        )),
    )
}

/// The first CONTAINMENT rejection in a report, if any — a path in the analyzed
/// tree that escaped the sandbox or was swapped under the reader, as opposed to
/// a benign parse skip. Benign partiality is normal for code analysis and stays
/// a 200; a containment escape is a security event that must not be silently
/// reported as full success.
///
/// It reads the engine's CODE. It used to search the reason SENTENCE for the
/// word "containment", which made two things true and both were wrong: the
/// engine could not reword a message without silently downgrading an escape to
/// a routine skip, and the sentence had to keep naming the boundary — a
/// directory on this server — for the match to work, so the path went out in
/// the 422 body.
fn containment_rejection(report: &AnalysisReport) -> Option<&SkippedFile> {
    report
        .skipped_files
        .iter()
        .find(|s| s.reason_code.is_some_and(SkipReason::is_containment))
}

/// The one path-free public response for every containment refusal.
fn containment_response(code: SkipReason) -> (StatusCode, Json<ErrorResponse>) {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(ErrorResponse::containment(
            code,
            format!(
                "the analyzed tree contains a path refused by the containment boundary: {}",
                code.public_reason()
            ),
        )),
    )
}
/// Maximum accepted `/analyze` request body. The payload is a small JSON object
/// (a root path plus a handful of options), so anything larger is malformed or
/// hostile — and without an explicit cap axum's default (2 MiB) would still let
/// an UNAUTHENTICATED caller make the server buffer megabytes per request.
const MAX_ANALYZE_BODY_BYTES: usize = 64 * 1024;

/// Maximum accepted `/verify` request body. Here the report IS the body — the
/// caller sends the document it wants checked — so the cap is the size of a
/// report this server will hold in memory while it parses it, not the size of
/// a path plus some options. 64 MiB covers muundo's own `core/` (11 MB) many
/// times over; a tree that needs more should be verified where it lives, by
/// the command line, rather than posted.
const MAX_VERIFY_BODY_BYTES: usize = 64 * 1024 * 1024;

/// A `/snapshot` request: analyse a tree and keep it.
///
/// The STORE IS THIS SERVER'S — its `MUUNDO_SNAPSHOT_DIR` or the machine's
/// cache directory — and never a path from the request: that would be a place
/// a caller could make this process write.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SnapshotRequest {
    root: String,
    #[serde(default, rename = "ref")]
    ref_name: Option<String>,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    revision: Option<String>,
}

/// A `/query` request: one question, against a stored snapshot.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct QueryRequest {
    /// `entity`, `callers`, `callees`, `impact`, `file`, `files`, `summary`,
    /// `search` or `freshness`.
    kind: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    path: Option<String>,
    /// For `freshness`: the tree to check against, resolved and sandboxed the
    /// same way `/analyze` resolves a root.
    #[serde(default)]
    root: Option<String>,
    #[serde(default)]
    snapshot: Option<String>,
    #[serde(default)]
    depth: Option<usize>,
    #[serde(default)]
    max_items: Option<usize>,
    /// The largest answer wanted, in bytes of its JSON: the largest
    /// `max_items` that fits is chosen, and named in `fitted_to_bytes`.
    #[serde(default)]
    max_bytes: Option<u64>,
    /// How many items of each list to pass over: the next page of a cut
    /// list, from the `next_offset` its cut declared.
    #[serde(default)]
    offset: Option<usize>,
    #[serde(default)]
    top: Option<usize>,
    /// For `search`: the words a name would hold.
    #[serde(default)]
    words: Option<String>,
    /// Give each place the code there — read from the snapshot's own tree,
    /// beneath this server's workspace, from a file that still hashes the same.
    #[serde(default)]
    excerpts: bool,
}

/// A `/architecture` request: a declaration's text, and the stored snapshot
/// to check against it.
///
/// THE REPORT IS ONE THIS SERVER STORED (`POST /snapshot`), named like a query
/// names one. The declaration travels whole: it is a few kilobytes a person
/// wrote, and a path would be a place on this machine to read.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ArchitectureRequest {
    declaration: String,
    /// `toml`, `json`, `yaml`, `structurizr`, `plantuml`, `mermaid`, `markdown`.
    format: String,
    #[serde(default)]
    snapshot: Option<String>,
    #[serde(default)]
    max_items: Option<usize>,
    /// `mermaid`, `plantuml`, `structurizr` or `markdown`: also answer the
    /// drawing, under `diagram`.
    #[serde(default)]
    draw: Option<String>,
}

/// The largest `/architecture` body: a declaration, which a person writes.
const MAX_ARCHITECTURE_BODY_BYTES: usize = 1024 * 1024;

/// The most evidence one rule may list over HTTP.
const MAX_ARCHITECTURE_ITEMS: usize = 1000;

/// A `/verify` request: the tree, and the report to check against it.
///
/// The report travels WHOLE, as JSON, because this server may be nowhere near
/// the machine that produced it. Its own containment boundary is this server's
/// workspace base and is never taken from the request: a caller that could name
/// the boundary could name one that contains a tree it was not given.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VerifyRequest<'a> {
    root: String,
    /// Kept as raw JSON so the report is parsed by the engine's own reader,
    /// under the structural budget that bounds what a document may expand into.
    /// BORROWED from the body, not copied: an owned `RawValue` was a second
    /// copy of the encoded report that no reservation counted.
    #[serde(borrow)]
    report: &'a serde_json::value::RawValue,
}

/// What a decoded report costs in resident memory, as a multiple of its
/// encoded size.
///
/// Taken from the store's measurement (`muundo_core::store::INDEX_REBUILD_RATIO`):
/// parsing a report, building its index AND encoding that index peaked at 3.0x
/// and 3.1x the report's size. The parsed report alone is inside that, so the
/// same rounded-up 4 covers it with room to spare. It is a measured ratio for
/// reports muundo writes, not a worst case for a hostile document — that one is
/// bounded by the structural node budget the reader enforces.
const REPORT_DECODED_RATIO: u64 = 4;

/// The MiB units a `/verify` body of `body_bytes` holds while it is checked:
/// the encoded bytes, plus the report decoded from them.
fn report_units(body_bytes: u64) -> u64 {
    body_bytes
        .saturating_mul(1 + REPORT_DECODED_RATIO)
        .div_ceil(MIB)
        .max(1)
}

/// The largest `/verify` body this server admits.
///
/// The fixed cap, lowered so the report's own reservation never takes more than
/// half the memory budget: the other half stays for the replay. Without the
/// lowering, a server whose one analysis already fills the budget would park a
/// verification for ever instead of refusing it. Zero when the budget cannot
/// hold any report, and every body is then refused.
fn verify_body_cap(budget_units: u64) -> u64 {
    let half_units = budget_units / 2;
    let fits = half_units.saturating_mul(MIB) / (1 + REPORT_DECODED_RATIO);
    fits.min(MAX_VERIFY_BODY_BYTES as u64)
}

/// The units one verification reserves in all, and the replay's share of them.
///
/// The report takes `report_units`; the replay takes its ordinary weight, or
/// what is left of the budget when that is less. Together they never exceed
/// the budget, so the acquisition can always complete.
fn verify_reservation(budget_units: u64, request_weight: u32, report_units: u64) -> (u64, u64) {
    let replay_units = u64::from(request_weight)
        .min(budget_units.saturating_sub(report_units))
        .max(1);
    (report_units + replay_units, replay_units)
}
/// Authentication for `/analyze`, as a MIDDLEWARE rather than a check inside the
/// handler.
///
/// Placement is the whole point. As a handler step it ran *after* axum had
/// already polled and deserialized `Json<AnalyzeRequest>`, and *after* the
/// concurrency guard had admitted the request — so an anonymous caller could
/// occupy every analysis slot and make the server parse arbitrary JSON before
/// being told it was unauthorized. Layered OUTSIDE the guard, an unauthenticated
/// request is rejected without touching the body and without consuming a slot.
async fn require_api_key(
    State(state): State<Arc<AppState>>,
    request: Request,
    next: Next,
) -> Response {
    let Some(expected) = state.api_key.as_deref() else {
        // No API key configured → refuse to serve /analyze rather than exposing
        // filesystem analysis to anonymous callers.
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(ErrorResponse::refused(
                Refusal::AnalysisDisabled,
                "analysis endpoint disabled: set MUUNDO_API_KEY to enable",
            )),
        )
            .into_response();
    };
    let provided = request
        .headers()
        .get("x-api-key")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !constant_time_eq(provided.as_bytes(), expected.as_bytes()) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(ErrorResponse::refused(
                Refusal::InvalidApiKey,
                "missing or invalid X-API-Key",
            )),
        )
            .into_response();
    }
    next.run(request).await
}

/// `POST /analyze`: resolve and authorise the requested root, admit the
/// analysis against the memory and count gates, run it on a blocking thread,
/// and answer with the spooled report or the refusal its outcome names.
async fn analyze_handler(
    State(state): State<Arc<AppState>>,
    RequestJson(req): RequestJson<AnalyzeRequest>,
) -> Result<Response, (StatusCode, Json<ErrorResponse>)> {
    // Authentication already happened in `require_api_key`, which runs before
    // this handler's extractors and before the concurrency guard.
    #[cfg(test)]
    state.handler_entries.fetch_add(1, AtomicOrdering::Relaxed);

    let canonical = resolve_request_root(&state, &req.root)?;
    let options = request_options(&state, req, canonical);

    // Run the CPU-bound analysis on a blocking thread so the request future
    // has an `.await` point. Without this, the outer timeout guard could
    // not actually interrupt the handler — it would observe only the
    // polling boundary, and `analyze()` never yields between calls.
    //
    // Cancellation layering:
    //   - `cancel` is a cooperative `CancellationToken` checked at safe
    //     boundaries inside `analyze_with_cancel` (file walk, parse loop,
    //     entity aggregation, metric passes). Tripping it makes the
    //     pipeline unwind with `Error::Cancelled` at its next check
    //     point rather than running to completion.
    //   - `AbortOnDrop` wraps the `JoinHandle`. When this handler future
    //     is dropped (tower timeout elapses, client disconnect, load-shed
    //     rejection), its drop first calls `cancel.cancel()` so the
    //     already-running analysis actively winds down, then aborts the
    //     `JoinHandle` to detach it from the runtime.
    //   - A permit from `state.analyze_permits` is acquired here and MOVED into
    //     the blocking closure, so it is released only when the analysis thread
    //     truly exits. Because `spawn_blocking` work cannot be forcibly aborted,
    //     a timed-out request's thread keeps running detached; binding the permit
    //     to the thread (not the handler future) makes the concurrency cap count
    //     that still-running work. The `.await` applies backpressure when every
    //     real slot is occupied by such detached threads.
    let (mem_permit, permit) = acquire_analysis_permits(&state).await?;
    let cancel = CancellationToken::new();
    let task_cancel = cancel.clone();
    let max_encoded_report_bytes = state.max_encoded_report_bytes;
    let spool_budget = state.spool_budget.clone();
    let buffer_budget = state.buffer_budget.clone();
    #[cfg(test)]
    let analyze_hold = state.analyze_hold.clone();
    let join = AbortOnDrop::with_cancel(
        tokio::task::spawn_blocking(move || {
            // BOTH permits are held for the whole blocking task — analysis AND
            // serialization — and released at true thread exit. The in-memory
            // report dies with this closure: once it is spooled to disk, RAM
            // holds at most one streamed chunk, so the WEIGHTED memory permit
            // must NOT outlive this task (holding it through transmission would
            // reserve memory the response no longer uses; the spooled bytes are
            // guarded by the separate aggregate disk budget instead).
            // Crucially, the (potentially large) JSON serialization runs HERE,
            // on the blocking thread — NOT on an async worker in the handler —
            // so it never stalls the runtime.
            let _permit = permit;
            let _mem_permit = mem_permit;
            #[cfg(test)]
            if let Some(hold) = &analyze_hold {
                hold.park();
            }
            analyze_and_spool(
                &options,
                &task_cancel,
                max_encoded_report_bytes,
                spool_budget,
                buffer_budget,
            )
        }),
        cancel,
    )
    .await;
    match join {
        Ok(outcome) => outcome.respond(state.body_idle_timeout, state.body_hard_timeout),
        // The blocking thread panicked or was dropped: nothing about this
        // request is at fault, and nothing the caller changes helps.
        Err(join_err) => Err(task_failure(&join_err)),
    }
}

/// The MiB units one index question reserves.
///
/// Its cap times [`muundo_core::store::INDEX_RESIDENT_RATIO`], rounded up, and
/// never more than the whole budget — a weight above the semaphore's total would
/// park the request for ever instead of refusing it.
fn index_weight(index_budget_bytes: u64, budget_units: u64) -> u32 {
    let units = index_budget_bytes
        .saturating_mul(muundo_core::store::INDEX_RESIDENT_RATIO)
        .div_ceil(MIB)
        .max(1)
        .min(budget_units);
    u32::try_from(units).unwrap_or(u32::MAX)
}

/// The index ceiling that the reservation [`index_weight`] takes really covers.
///
/// The store spends up to the ceiling times
/// [`muundo_core::store::INDEX_RESIDENT_RATIO`] — on reading an index, or on
/// rebuilding a missing one. The weight is clamped to the whole budget, so on a
/// small host the reservation can be less than that; the ceiling follows it down
/// rather than promising memory nobody reserved.
fn index_cap(max_total_bytes: u64, budget_units: u64) -> u64 {
    let reserved = u64::from(index_weight(max_total_bytes, budget_units)).saturating_mul(MIB);
    max_total_bytes.min(reserved / muundo_core::store::INDEX_RESIDENT_RATIO)
}

/// The verification limits this server admits a replay under.
///
/// The replay IS an analysis and takes the same memory permit as one, sized on
/// this server's own per-analysis ceilings — so the replay gets exactly those. A
/// report recorded under wider ones is refused before the replay starts, rather
/// than replayed against a reservation it does not fit.
fn replay_limits(state: &AppState) -> muundo_core::verify::VerifyLimits {
    muundo_core::verify::VerifyLimits {
        max_replay_total_bytes: state.max_total_bytes,
        max_replay_file_count: state.max_file_count,
        max_replay_file_size: state.max_file_size,
        ..muundo_core::verify::VerifyLimits::default()
    }
}

/// The replay limits for a replay that holds `replay_units` rather than the
/// full analysis weight.
///
/// The source ceiling shrinks in proportion, rounding down, so the replay never
/// reads more than the units it holds pay for. A tree over the smaller ceiling
/// is refused with `verification_workload_too_large`, which is the truth: this
/// server, with this report in memory, cannot replay it.
fn replay_limits_within(state: &AppState, replay_units: u64) -> muundo_core::verify::VerifyLimits {
    let mut limits = replay_limits(state);
    let weight = u64::from(state.request_memory_weight).max(1);
    if replay_units < weight {
        let scaled =
            u128::from(state.max_total_bytes) * u128::from(replay_units) / u128::from(weight);
        limits.max_replay_total_bytes = u64::try_from(scaled).unwrap_or(u64::MAX);
        limits.max_replay_file_size = limits
            .max_replay_file_size
            .min(limits.max_replay_total_bytes);
    }
    limits
}

/// Whether a request says its body is JSON, as axum's `Json` decides it:
/// `application/json` or any `application/*+json`.
fn declares_json(headers: &axum::http::HeaderMap) -> bool {
    let Some(value) = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    let essence = value
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let Some(subtype) = essence.strip_prefix("application/") else {
        return false;
    };
    subtype == "json" || subtype.ends_with("+json")
}

/// The refusal for a `/verify` body over what this server admits.
fn verify_body_too_large(cap: u64) -> (StatusCode, Json<ErrorResponse>) {
    (
        StatusCode::PAYLOAD_TOO_LARGE,
        Json(ErrorResponse::refused(
            Refusal::RequestTooLarge,
            format!(
                "the /verify body is larger than this server admits ({cap} bytes; the cap \
                 follows MUUNDO_MAX_SERVER_BYTES)"
            ),
        )),
    )
}

/// Read a `/verify` body into memory, refusing it past `limit` bytes.
///
/// Only ever called with the memory for `limit` bytes already reserved.
async fn read_verify_body(
    body: Body,
    limit: u64,
) -> Result<Vec<u8>, (StatusCode, Json<ErrorResponse>)> {
    use futures_util::StreamExt;
    let mut stream = body.into_data_stream();
    let mut buf = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| {
            (
                StatusCode::BAD_REQUEST,
                Json(ErrorResponse::refused(
                    Refusal::InvalidRequest,
                    "the request body could not be read",
                )),
            )
        })?;
        if buf.len() as u64 + chunk.len() as u64 > limit {
            return Err(verify_body_too_large(limit));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

/// The blocking half of `/verify`: parse the request, resolve its root, decode
/// the report, replay it.
///
/// Every step that touches the report runs HERE, on a blocking thread that
/// holds the reservation — never on a runtime worker, and never before the
/// reservation exists.
fn decode_and_verify(
    state: &AppState,
    body: &[u8],
    replay: muundo_core::verify::VerifyLimits,
    cancel: &muundo_core::CancellationToken,
) -> Result<muundo_core::verify::Verdict, (StatusCode, Json<ErrorResponse>)> {
    let req: VerifyRequest<'_> = serde_json::from_slice(body).map_err(|e| {
        // The statuses `Json` answered before: 400 for a body that is not
        // JSON, 422 for JSON that is not this request.
        let status = if e.is_data() {
            StatusCode::UNPROCESSABLE_ENTITY
        } else {
            StatusCode::BAD_REQUEST
        };
        (
            status,
            Json(ErrorResponse::refused(
                Refusal::InvalidRequest,
                format!("the request body does not parse: {e}"),
            )),
        )
    })?;
    let canonical = resolve_request_root(state, &req.root)?;

    #[cfg(test)]
    state.report_decodes.fetch_add(1, AtomicOrdering::SeqCst);
    // The document is parsed by the ENGINE's reader, under the structural
    // budget: a body inside the byte cap can still expand into something that
    // is not, and that is the number an attacker controls.
    let report = muundo_core::AnalysisReport::from_any_reader_with_limits(
        req.report.get().as_bytes(),
        MAX_VERIFY_BODY_BYTES as u64,
        muundo_core::MAX_REPORT_NODE_BUDGET,
    )
    .map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse {
                error: format!("the report does not parse: {e}"),
                reason: muundo_core::verify::VerifyRefusalKind::InvalidReport.code(),
            }),
        )
    })?;

    // Test-only: park here, report decoded and reservation held, until the test
    // has looked.
    #[cfg(test)]
    if let Some(hold) = &state.verify_hold {
        hold.park();
    }

    // The boundary is THIS SERVER'S, never the caller's: a report produced here
    // records a containment root wider than the analysis root, and only the
    // server knows which one that was.
    muundo_core::verify::verify(
        &report,
        &canonical,
        Some(&state.workspace_base),
        replay,
        cancel,
    )
    .map_err(|refusal| verification_refused(&refusal))
}

/// `POST /verify` — check a report against the tree it describes.
///
/// THE ONE THING THIS SERVER COULD NOT DO. It could analyse a tree and hand
/// back a report; it could not be asked whether a report it produced yesterday
/// still holds. A service acting on an earlier answer needs that, and until now
/// only a command line on the same machine could give it.
///
/// It costs what an analysis costs — the replay IS an analysis — so it takes
/// the same guards: the API key, the concurrency limit, the request timeout,
/// the weighted memory permit, and a cancellation token that stops the replay
/// when the caller goes away.
///
/// IT ALSO COSTS ITS REPORT, which an analysis does not: the encoded body and
/// the report decoded from it. Both are reserved from the same memory budget
/// as the replay, in ONE acquisition, BEFORE the body is read — so a report
/// waiting for replay capacity waits as a reservation, not as megabytes
/// nobody counted. The body used to be buffered and decoded first, on a
/// runtime worker, outside any reservation.
///
/// The verdict is small (counts and a handful of names), so it is returned
/// directly rather than spooled like a report.
async fn verify_handler(
    State(state): State<Arc<AppState>>,
    request: Request,
) -> Result<Response, (StatusCode, Json<ErrorResponse>)> {
    #[cfg(test)]
    state.handler_entries.fetch_add(1, AtomicOrdering::Relaxed);

    let (parts, body) = request.into_parts();
    if !declares_json(&parts.headers) {
        return Err((
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            Json(ErrorResponse::refused(
                Refusal::InvalidRequest,
                "expected request with `Content-Type: application/json`",
            )),
        ));
    }

    // Size the reservation from what the caller declares, or — for a body sent
    // without a length — from the most this server admits. Either way it is
    // taken before one byte of the body is read.
    let cap = verify_body_cap(state.memory_budget_units);
    let declared = parts
        .headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok());
    if declared.is_some_and(|n| n > cap) || cap == 0 {
        return Err(verify_body_too_large(cap));
    }
    let limit = declared.unwrap_or(cap);
    let (total_units, _) = verify_reservation(
        state.memory_budget_units,
        state.request_memory_weight,
        report_units(limit),
    );
    // Memory first, then the count gate: the order `/analyze` takes them in.
    let mut mem_permit = state
        .analyze_memory_permits
        .clone()
        .acquire_many_owned(u32::try_from(total_units).unwrap_or(u32::MAX))
        .await
        .map_err(|_| capacity_unavailable())?;

    let body = read_verify_body(body, limit).await?;

    // A body sent without a length reserved the ceiling; give back what it did
    // not use. The replay's share is recomputed on what is kept, and can only
    // grow by it.
    let (needed, replay_units) = verify_reservation(
        state.memory_budget_units,
        state.request_memory_weight,
        report_units(body.len() as u64),
    );
    if let Some(excess) = usize::try_from(total_units.saturating_sub(needed))
        .ok()
        .filter(|n| *n > 0)
    {
        drop(mem_permit.split(excess));
    }
    let permit = state
        .analyze_permits
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| capacity_unavailable())?;

    let cancel = CancellationToken::new();
    let task_cancel = cancel.clone();
    let replay = replay_limits_within(&state, replay_units);
    let task_state = Arc::clone(&state);
    let join = AbortOnDrop::with_cancel(
        tokio::task::spawn_blocking(move || {
            // MOVED IN, with the body: the reservation is released when the
            // THREAD exits, not when the request future is dropped. A timed-out
            // verification keeps decoding until it notices the cancellation,
            // and its memory stays counted until then.
            let _permit = permit;
            let _mem_permit = mem_permit;
            decode_and_verify(&task_state, &body, replay, &task_cancel)
        }),
        cancel,
    )
    .await;

    match join {
        Ok(Ok(verdict)) => Ok(Json(verdict).into_response()),
        Ok(Err(refusal)) => Err(refusal),
        Err(join_err) => Err(task_failure(&join_err)),
    }
}

/// A verification refusal as an HTTP answer.
///
/// NOTHING WAS PROVEN, and the status says which of the three reasons. The
/// CODES are the engine's, identical to the ones the command line has always
/// printed, so a client that reads one reads the other.
fn verification_refused(
    refusal: &muundo_core::verify::VerifyRefusal,
) -> (StatusCode, Json<ErrorResponse>) {
    use muundo_core::verify::VerifyRefusalKind;
    let status = match refusal.kind() {
        // The document is not a checkable report: the caller fixes the body.
        VerifyRefusalKind::InvalidReport => StatusCode::BAD_REQUEST,
        // The root does not resolve from here.
        VerifyRefusalKind::InvalidRoot => StatusCode::BAD_REQUEST,
        // It would cost more than this deployment allows. Not a verdict.
        VerifyRefusalKind::WorkloadTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
        // 499: the caller closed the connection or the request timed out. Not a
        // 5xx — nothing failed here — and not a 200, because nothing was proven.
        VerifyRefusalKind::Cancelled => {
            StatusCode::from_u16(499).unwrap_or(StatusCode::BAD_REQUEST)
        }
    };
    (
        status,
        Json(ErrorResponse {
            error: refusal.message().to_string(),
            reason: refusal.code(),
        }),
    )
}

/// A refusal of an `/architecture` request that did not parse into one.
fn architecture_invalid(message: impl Into<String>) -> (StatusCode, Json<ErrorResponse>) {
    (
        StatusCode::BAD_REQUEST,
        Json(ErrorResponse::refused(Refusal::InvalidRequest, message)),
    )
}

/// What an `/architecture` request asks: the declaration's language, the
/// drawing's, and how much evidence to list.
type ArchitectureTerms = (
    muundo_core::architecture::Format,
    Option<muundo_core::architecture::Format>,
    usize,
);

/// The languages and the evidence count an `/architecture` request names.
fn architecture_request_terms(
    req: &ArchitectureRequest,
) -> Result<ArchitectureTerms, (StatusCode, Json<ErrorResponse>)> {
    use muundo_core::architecture::{check, Format};
    let format = Format::named(&req.format).ok_or_else(|| {
        architecture_invalid(format!("`format` is one of {}", Format::names().join(", ")))
    })?;
    let draw = match req.draw.as_deref() {
        None => None,
        Some(name) => Some(
            Format::named(name)
                .filter(|f| {
                    matches!(
                        f,
                        Format::Mermaid | Format::PlantUml | Format::Structurizr | Format::Markdown
                    )
                })
                .ok_or_else(|| {
                    architecture_invalid(
                        "`draw` is one of mermaid, plantuml, structurizr, markdown",
                    )
                })?,
        ),
    };
    let max_items = req.max_items.unwrap_or(check::KEPT);
    if max_items == 0 || max_items > MAX_ARCHITECTURE_ITEMS {
        return Err(architecture_invalid(format!(
            "`max_items` is between 1 and {MAX_ARCHITECTURE_ITEMS}"
        )));
    }
    Ok((format, draw, max_items))
}

/// `POST /architecture` — check a stored snapshot against a declared
/// architecture, and draw both when asked.
///
/// NO ANALYSIS RUNS, but the snapshot is read back WHOLE, which is what an
/// analysis holds: the request reserves what the largest report this server
/// admits costs decoded, and takes an analysis slot, before it reads anything.
async fn architecture_handler(
    State(state): State<Arc<AppState>>,
    RequestJson(req): RequestJson<ArchitectureRequest>,
) -> Result<Response, (StatusCode, Json<ErrorResponse>)> {
    #[cfg(test)]
    state.handler_entries.fetch_add(1, AtomicOrdering::Relaxed);

    let (format, draw, max_items) = architecture_request_terms(&req)?;
    let cap = verify_body_cap(state.memory_budget_units);
    let units = u32::try_from(report_units(cap)).unwrap_or(u32::MAX);
    let mem_permit = state
        .analyze_memory_permits
        .clone()
        .acquire_many_owned(units)
        .await
        .map_err(|_| capacity_unavailable())?;
    let permit = state
        .analyze_permits
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| capacity_unavailable())?;
    let store_dir = state.snapshot_store.clone();
    let join = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let _mem_permit = mem_permit;
        let store = muundo_core::store::Store::open(&store_dir).map_err(store_refused)?;
        let report = store
            .load_bounded(req.snapshot.as_deref().unwrap_or("head"), cap)
            .map_err(store_refused)?;
        muundo_core::architecture::answer(&req.declaration, format, &report, max_items, draw)
            .map_err(architecture_refused)
    })
    .await;
    match join {
        Ok(Ok(answer)) => Ok(Json(answer).into_response()),
        Ok(Err(refusal)) => Err(refusal),
        Err(join_err) => Err(task_failure(&join_err)),
    }
}

/// An architecture question the engine refused, with the engine's code.
fn architecture_refused(
    refused: muundo_core::architecture::Refused,
) -> (StatusCode, Json<ErrorResponse>) {
    let (status, reason) = match refused.code {
        "not_drawable" => (StatusCode::UNPROCESSABLE_ENTITY, Refusal::NotDrawable),
        _ => (StatusCode::BAD_REQUEST, Refusal::InvalidDeclaration),
    };
    (
        status,
        Json(ErrorResponse::refused(reason, refused.message)),
    )
}

/// `POST /snapshot` — analyse a tree and keep it, so later questions are free.
///
/// Same guards as `/analyze`, because it IS an analysis plus a write.
async fn snapshot_handler(
    State(state): State<Arc<AppState>>,
    RequestJson(req): RequestJson<SnapshotRequest>,
) -> Result<Response, (StatusCode, Json<ErrorResponse>)> {
    #[cfg(test)]
    state.handler_entries.fetch_add(1, AtomicOrdering::Relaxed);

    let canonical = resolve_request_root(&state, &req.root)?;
    let options = request_options(
        &state,
        AnalyzeRequest {
            root: req.root.clone(),
            languages: Vec::new(),
            include_call_graph: true,
            include_doc_coverage: true,
        },
        canonical.clone(),
    );
    let (mem_permit, permit) = acquire_analysis_permits(&state).await?;
    let cancel = CancellationToken::new();
    let task_cancel = cancel.clone();
    let store_dir = state.snapshot_store.clone();
    let join = AbortOnDrop::with_cancel(
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let _mem_permit = mem_permit;
            // Two failures with different answers: the analysis refuses the
            // way `/analyze` refuses, the store refuses with its own code.
            let report = analyze_through_cache(&options, &task_cancel)
                .map_err(engine_outcome_rejection)?;
            let complete = report.is_complete();
            if let Some(sf) = containment_rejection(&report) {
                tracing::warn!(path = %sf.path, reason = %sf.reason, "containment refusal in the analyzed tree");
                return Err(containment_response(
                    sf.reason_code.unwrap_or(SkipReason::ContainmentEscape),
                ));
            }
            let store = muundo_core::store::Store::open(&store_dir).map_err(store_refused)?;
            let saved = store
                .save(&report, &canonical, req.label, req.revision)
                .map_err(store_refused)?;
            let named = match &req.ref_name {
                Some(name) => {
                    store.set_ref(name, &saved.id).map_err(store_refused)?;
                    Some(name.clone())
                }
                None => None,
            };
            Ok::<_, (StatusCode, Json<ErrorResponse>)>(serde_json::json!({
                "id": saved.id,
                "reused": saved.reused,
                "ref": named,
                "complete": complete,
            }))
        }),
        cancel,
    )
    .await;

    match join {
        Ok(Ok(answer)) => Ok(Json(answer).into_response()),
        Ok(Err(refusal)) => Err(refusal),
        Err(join_err) => Err(task_failure(&join_err)),
    }
}

/// `POST /query` — one question, answered from the index beside a snapshot.
///
/// NO ANALYSIS RUNS, so this takes no analysis permit: there is no tree to
/// hold. Measured on a 259 000-line tree, 85 ms against the 3.90 s analysing
/// it would cost.
async fn query_handler(
    State(state): State<Arc<AppState>>,
    RequestJson(req): RequestJson<QueryRequest>,
) -> Result<Response, (StatusCode, Json<ErrorResponse>)> {
    #[cfg(test)]
    state.handler_entries.fetch_add(1, AtomicOrdering::Relaxed);

    // `freshness` is the one question that touches the filesystem, so its root
    // goes through the same sandbox every other path does.
    let root = match (req.kind.as_str(), req.root.as_deref()) {
        ("freshness", Some(root)) => Some(resolve_request_root(&state, root)?),
        ("freshness", None) => {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(ErrorResponse::refused(
                    Refusal::InvalidRequest,
                    "freshness needs the `root` to check the snapshot against",
                )),
            ))
        }
        _ => None,
    };

    let store_dir = state.snapshot_store.clone();
    // FRESHNESS IS NOT A QUESTION ABOUT AN INDEX. It re-hashes every file the
    // snapshot lists, which is the same order of work as an analysis and the
    // same memory, so it takes the analysis permits and the cancel-on-drop
    // lifecycle. Every other kind reads the index and answers in milliseconds;
    // making those wait behind an analysis would be a cost for nothing.
    if req.kind == "freshness" {
        return hashed_freshness(&state, req, root, store_dir).await;
    }
    // AND AN INDEX QUESTION RESERVES WHAT IT PARSES. Much less than an analysis,
    // from the same budget — so a host given 256 MiB cannot be asked the same
    // question eight times and hold eight copies of a large index. The permit is
    // MOVED IN, so it covers the parse, the traversal and the encoding, and is
    // released when the thread exits.
    let mem_permit = match state
        .analyze_memory_permits
        .clone()
        .acquire_many_owned(state.index_memory_weight)
        .await
    {
        Ok(permit) => permit,
        Err(_) => return Err(capacity_unavailable()),
    };
    let budget = state.index_budget_bytes;
    let workspace_base = state.workspace_base.clone();
    let join = tokio::task::spawn_blocking(move || {
        let _mem_permit = mem_permit;
        answer_query(&req, root.as_deref(), &store_dir, budget, &workspace_base)
    })
    .await;
    match join {
        Ok(Ok(answer)) => Ok(Json(answer).into_response()),
        Ok(Err(refusal)) => Err(refusal),
        Err(join_err) => Err(task_failure(&join_err)),
    }
}

/// `freshness`, with the permits and the lifecycle its hashing needs.
///
/// Split from [`query_handler`] to stay under the complexity ceiling, and the
/// split is the shape: one path holds an analysis's worth of capacity, the other
/// reads an index.
async fn hashed_freshness(
    state: &Arc<AppState>,
    req: QueryRequest,
    root: Option<std::path::PathBuf>,
    store_dir: std::path::PathBuf,
) -> Result<Response, (StatusCode, Json<ErrorResponse>)> {
    let (mem_permit, permit) = acquire_analysis_permits(state).await?;
    let cancel = CancellationToken::new();
    let task_cancel = cancel.clone();
    let limits = replay_limits(state);
    let index_budget = state.index_budget_bytes;
    let join = AbortOnDrop::with_cancel(
        tokio::task::spawn_blocking(move || {
            // MOVED IN, so the capacity is released when the THREAD exits and
            // not when the request does: a caller that disconnects mid-hash must
            // not let a replacement start against the same memory.
            let _permit = permit;
            let _mem_permit = mem_permit;
            answer_freshness(
                &req,
                root.as_deref(),
                &store_dir,
                index_budget,
                limits,
                &task_cancel,
            )
        }),
        cancel,
    )
    .await;
    match join {
        Ok(Ok(answer)) => Ok(Json(answer).into_response()),
        Ok(Err(refusal)) => Err(refusal),
        Err(join_err) => Err(task_failure(&join_err)),
    }
}

/// `query kind=freshness`: re-hash what the snapshot listed, under this
/// server's own replay ceilings and a token the request owns.
fn answer_freshness(
    req: &QueryRequest,
    root: Option<&Path>,
    store_dir: &Path,
    index_budget_bytes: u64,
    limits: muundo_core::verify::VerifyLimits,
    cancel: &muundo_core::CancellationToken,
) -> Result<serde_json::Value, (StatusCode, Json<ErrorResponse>)> {
    let store = muundo_core::store::Store::open(store_dir).map_err(store_refused)?;
    // It already holds an analysis's worth of capacity, which is more than an
    // index; its cap is the same number all the same, so one ceiling governs
    // every index this server parses — read or rebuilt.
    let snapshot = store
        .load_index_within(
            req.snapshot.as_deref().unwrap_or("head"),
            index_budget_bytes,
        )
        .map_err(store_refused)?;
    let root = root.ok_or_else(|| {
        (
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse::refused(
                Refusal::InvalidRequest,
                "freshness needs a root",
            )),
        )
    })?;
    let found = muundo_core::verify::freshness(&snapshot.file_hashes, root, limits, cancel)
        .map_err(|refusal| verification_refused(&refusal))?;
    Ok(serde_json::json!({
        "of": snapshot.snapshot_id,
        "repository_name": snapshot.repository_name,
        "result": found,
    }))
}

/// One query, against this server's own store.
fn answer_query(
    req: &QueryRequest,
    root: Option<&Path>,
    store_dir: &Path,
    index_budget_bytes: u64,
    workspace_base: &Path,
) -> Result<serde_json::Value, (StatusCode, Json<ErrorResponse>)> {
    let store = muundo_core::store::Store::open(store_dir).map_err(store_refused)?;
    let snapshot = store
        .load_index_within(
            req.snapshot.as_deref().unwrap_or("head"),
            index_budget_bytes,
        )
        .map_err(store_refused)?;
    // THE SNAPSHOT'S OWN TREE, and only beneath this server's workspace: a
    // snapshot records an absolute path, and a store shared with another
    // tool may hold one this server was never meant to read.
    let excerpts_from = req
        .excerpts
        .then(|| store.meta(&snapshot.snapshot_id).ok())
        .flatten()
        .and_then(|m| PathBuf::from(m.root).canonicalize().ok())
        .filter(|r| {
            workspace_base
                .canonicalize()
                .is_ok_and(|base| muundo_core::verify_path::is_beneath(&base, r))
        });
    let answer_cut_to = |max_items: Option<usize>| {
        let mut answer = answer_from_the_index(req, max_items, root, &snapshot)?;
        if let Some(tree) = &excerpts_from {
            muundo_core::excerpt::attach(
                &mut answer,
                tree,
                &snapshot.file_hashes,
                muundo_core::excerpt::EXCERPT_LINES,
            );
        }
        Ok(answer)
    };
    match req.max_bytes {
        None => answer_cut_to(req.max_items),
        Some(limit) => fitted_within(limit, req.max_items, answer_cut_to),
    }
}

/// The largest answer `answer_cut_to` makes within `limit` bytes of JSON,
/// declaring the bound it chose; `answer_too_large` when even one with every
/// list emptied is larger.
fn fitted_within(
    limit: u64,
    asked: Option<usize>,
    answer_cut_to: impl Fn(
        Option<usize>,
    ) -> Result<serde_json::Value, (StatusCode, Json<ErrorResponse>)>,
) -> Result<serde_json::Value, (StatusCode, Json<ErrorResponse>)> {
    let encode_failed = || {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse::refused(
                Refusal::InternalError,
                "the answer could not be encoded",
            )),
        )
    };
    let fitted = muundo_core::bounded::largest_within(Some(limit), asked, |max_items, fit| {
        let mut answer = answer_cut_to(max_items)?;
        muundo_core::bounded::declare_the_fit(&mut answer, fit);
        serde_json::to_vec(&answer).map_err(|_| encode_failed())
    })
    .map_err(|refused| {
        refused.unwrap_or_else(|| {
            (
                StatusCode::BAD_REQUEST,
                Json(ErrorResponse::refused(
                    Refusal::AnswerTooLarge,
                    format!("even with every list emptied the answer is larger than {limit} bytes"),
                )),
            )
        })
    })?;
    serde_json::from_slice(&fitted).map_err(|_| encode_failed())
}

/// The qualified name a question starts from, or the refusal that says why
/// there is none: nothing of that name (404), or several (400).
fn starting_name(
    snapshot: &muundo_core::index::SnapshotIndex,
    name: &str,
) -> Result<String, (StatusCode, Json<ErrorResponse>)> {
    muundo_core::index::resolve_name(snapshot, name).map_err(|e| name_error(name, e))
}

/// The refusal for a name that answers to no single declaration.
fn name_error(
    name: &str,
    error: muundo_core::index::NameError,
) -> (StatusCode, Json<ErrorResponse>) {
    use muundo_core::index::NameError;
    match error {
        NameError::NotFound => (
            StatusCode::NOT_FOUND,
            Json(ErrorResponse {
                error: format!("no declaration is named '{name}' in this snapshot"),
                reason: "entity_not_found",
            }),
        ),
        NameError::Ambiguous(shown, total) => (
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse {
                error: format!(
                    "{total} declarations answer to '{name}': {}{}",
                    shown.join(", "),
                    if total > shown.len() { ", …" } else { "" }
                ),
                reason: "entity_ambiguous",
            }),
        ),
    }
}

/// `search`: every declaration whose name holds the words — refused when
/// there are none, since every name holds nothing.
fn answer_search(
    req: &QueryRequest,
    snapshot: &muundo_core::index::SnapshotIndex,
    spec: &muundo_core::index::QuerySpec,
) -> Result<
    muundo_core::index::Answer<Vec<muundo_core::index::Found>>,
    (StatusCode, Json<ErrorResponse>),
> {
    let words = req.words.clone().unwrap_or_default();
    if words.trim().is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse::refused(
                Refusal::InvalidRequest,
                "search needs `words`: what a name would hold",
            )),
        ));
    }
    Ok(muundo_core::index::search(snapshot, &[words], spec))
}

/// The answer to one kind of question, from the index.
fn answer_from_the_index(
    req: &QueryRequest,
    max_items: Option<usize>,
    root: Option<&Path>,
    snapshot: &muundo_core::index::SnapshotIndex,
) -> Result<serde_json::Value, (StatusCode, Json<ErrorResponse>)> {
    use muundo_core::index;
    let spec = index::QuerySpec {
        depth: req.depth.unwrap_or(1).clamp(1, MAX_QUERY_DEPTH),
        max_items,
        offset: req.offset.unwrap_or(0),
    };
    let name = req.name.as_deref().unwrap_or_default();
    let gone = || {
        (
            StatusCode::NOT_FOUND,
            Json(ErrorResponse {
                error: format!("no declaration is named '{name}' in this snapshot"),
                reason: "entity_not_found",
            }),
        )
    };
    let answer = match req.kind.as_str() {
        "entity" => serde_json::to_value(
            index::entity(snapshot, &starting_name(snapshot, name)?).ok_or_else(gone)?,
        ),
        "callers" => serde_json::to_value(
            index::traverse(
                snapshot,
                &starting_name(snapshot, name)?,
                index::Direction::In,
                &spec,
            )
            .ok_or_else(gone)?,
        ),
        "callees" => serde_json::to_value(
            index::traverse(
                snapshot,
                &starting_name(snapshot, name)?,
                index::Direction::Out,
                &spec,
            )
            .ok_or_else(gone)?,
        ),
        "impact" => serde_json::to_value(
            muundo_core::impact::impact(snapshot, name, &spec).map_err(|e| name_error(name, e))?,
        ),
        kind @ ("file" | "files") => index::by_path(
            snapshot,
            kind == "files",
            req.path.as_deref().unwrap_or_default(),
            &spec,
        ),
        "summary" => serde_json::to_value(index::summary(
            snapshot,
            req.top.unwrap_or(10).clamp(1, 1000),
        )),
        "search" => serde_json::to_value(answer_search(req, snapshot, &spec)?),
        // `freshness` never arrives here: [`query_handler`] sends it to
        // [`answer_freshness`], which holds the permits its hashing needs. One
        // path, so a second copy cannot drift out of admission.
        "freshness" => {
            let _ = root;
            return Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse {
                    error: "freshness was routed to the index path".to_string(),
                    reason: "internal_error",
                }),
            ));
        }
        other => {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(ErrorResponse {
                    error: format!("unknown query kind '{other}'"),
                    reason: "invalid_request",
                }),
            ))
        }
    };
    answer.map_err(|e| {
        tracing::error!(detail = %e, "a query answer could not be encoded");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse::refused(
                Refusal::InternalError,
                "the answer could not be encoded",
            )),
        )
    })
}

/// A store failure as an HTTP answer, with the store's own code.
///
/// THE SENTENCE IS THE KIND'S, NOT THE STORE'S. The store's own message names
/// its directory and the files in it — this host's layout, which a caller has no
/// use for and a prober does. It goes to the log; the answer carries the code
/// and a fixed sentence.
fn store_refused(error: muundo_core::store::StoreError) -> (StatusCode, Json<ErrorResponse>) {
    use muundo_core::store::StoreErrorKind;
    let kind = error.kind();
    let status = match kind {
        StoreErrorKind::NotFound => StatusCode::NOT_FOUND,
        StoreErrorKind::Ambiguous | StoreErrorKind::InvalidName => StatusCode::BAD_REQUEST,
        StoreErrorKind::TooLarge => StatusCode::PAYLOAD_TOO_LARGE,
        StoreErrorKind::Unavailable | StoreErrorKind::InvalidReport => {
            StatusCode::INTERNAL_SERVER_ERROR
        }
    };
    if status.is_server_error() {
        tracing::error!(reason = kind.code(), detail = %error.message(), "the snapshot store failed");
    } else {
        tracing::info!(reason = kind.code(), detail = %error.message(), "the snapshot store refused");
    }
    (
        status,
        Json(ErrorResponse {
            error: kind.public_message().to_string(),
            reason: kind.code(),
        }),
    )
}

/// Furthest a query walks the call graph, whatever a caller asks for.
const MAX_QUERY_DEPTH: usize = 32;

/// The 403 for a root outside the workspace base. Names NEITHER path: the base
/// is the deployment's own layout, and the resolved target is where a
/// planted symlink pointed — the one thing a prober wants confirmed. Only the
/// caller's own `root` string is echoed. The code is the engine's, so a
/// rename-race refusal a moment later reads identically.
fn root_outside_base(root: &str) -> (StatusCode, Json<ErrorResponse>) {
    (
        StatusCode::FORBIDDEN,
        Json(ErrorResponse {
            error: format!("root '{}' is outside the configured workspace base", root),
            reason: muundo_core::Error::RootOutsideContainment.code(),
        }),
    )
}

/// Is `path` lexically under `base`, folding `.`/`..` WITHOUT touching the
/// filesystem? Used only to DENY an out-of-base path before `canonicalize`,
/// so it never has to be sound about symlinks — a path it admits is still
/// canonicalised and re-checked. `base` is already absolute and canonical.
fn lexically_within(base: &Path, path: &Path) -> bool {
    use std::path::Component;
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                // Never pop past the root. `/..` stays `/`, so `<base>/../x`
                // that climbs above the base lands outside it and is denied.
                if !normalized.pop() {
                    return false;
                }
            }
            Component::CurDir => {}
            other => normalized.push(other.as_os_str()),
        }
    }
    without_verbatim_prefix(&normalized).starts_with(without_verbatim_prefix(base))
}

/// `path` with a Windows verbatim prefix written the ordinary way:
/// `\\?\C:\x` as `C:\x`, `\\?\UNC\host\share\x` as `\\host\share\x`.
///
/// `canonicalize` answers in the verbatim form, so the base is held in it, and
/// `starts_with` compares prefixes by kind: a caller's `C:\work\proj` was never
/// under `\\?\C:\work`, and every absolute root a Windows client sent was
/// refused as outside the base. The two prefixes name the same volume; nothing
/// else is folded (case, short names), so this can only stop a false denial.
/// Off Windows there is no verbatim form, and the path is returned as is.
fn without_verbatim_prefix(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        let mut components = path.components();
        let plain = match components.next() {
            Some(Component::Prefix(prefix)) => match prefix.kind() {
                Prefix::VerbatimDisk(drive) => format!("{}:", char::from(drive)),
                Prefix::VerbatimUNC(host, share) => {
                    let (Some(host), Some(share)) = (host.to_str(), share.to_str()) else {
                        return path.to_path_buf();
                    };
                    format!(r"\\{host}\{share}")
                }
                _ => return path.to_path_buf(),
            },
            _ => return path.to_path_buf(),
        };
        let mut out = PathBuf::from(plain);
        for component in components {
            out.push(component.as_os_str());
        }
        out
    }
    #[cfg(not(windows))]
    {
        path.to_path_buf()
    }
}

/// The spellings under which a request may name the workspace base.
///
/// The base is held canonical, and the lexical pre-check compares the root a
/// request sends against it BEFORE anything is resolved — so a root written
/// through the very path the operator configured was refused whenever that
/// path was not already canonical: `MUUNDO_WORKSPACE_BASE=/tmp/w` on macOS
/// (where `/tmp` is `/private/tmp`), or a Windows base written with an 8.3
/// short name. The configured spelling, made absolute without resolving it, is
/// therefore admitted too. It cannot widen the boundary: a root admitted here
/// is still canonicalised and checked against the canonical base. A configured
/// path that climbs with `..` is left out, because folding `..` lexically is
/// not what the filesystem does through a symlink.
fn base_spellings(canonical: &Path, configured: &Path) -> Vec<PathBuf> {
    let mut spellings = vec![canonical.to_path_buf()];
    let climbs = configured
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir));
    let written = (!climbs)
        .then(|| std::path::absolute(configured).ok())
        .flatten()
        .filter(|written| !spellings.contains(written));
    spellings.extend(written);
    spellings
}

/// The canonical root a request may analyse, or the refusal that stops it: the
/// root resolved against the workspace base, inside that base, and on storage
/// this deployment serves.
fn resolve_request_root(
    state: &AppState,
    root: &str,
) -> Result<PathBuf, (StatusCode, Json<ErrorResponse>)> {
    // 2. Canonicalize and sandbox the requested root inside the workspace base.
    //
    // A RELATIVE root is relative to the WORKSPACE BASE, which is the directory
    // this server was told to serve. It used to be relative to the process's
    // working directory — a directory the caller cannot see, that depends on
    // how the server was launched, and that has nothing to do with the base the
    // root is then checked against. Sending `proj` for a `proj/` sitting in the
    // base answered "no such file or directory" about a directory that is
    // there.
    //
    // This cannot widen the boundary: the result is canonicalised and checked
    // against the base exactly as before. With no base configured the base IS
    // the working directory, so nothing changes there.
    let requested = PathBuf::from(root);
    let requested = if requested.is_absolute() {
        requested
    } else {
        state.workspace_base.join(requested)
    };

    // Refuse anything outside the base BEFORE touching the filesystem.
    //
    // `canonicalize` used to run first, and its `io::Error` told the caller
    // whether the path exists, is unreadable, or is not a directory — for ANY
    // path on the host, not only ones inside the base. A key holder could walk
    // `/root/.ssh/…`, `/etc/…`, `/proc/<pid>/…` by the difference between "no
    // such file", "permission denied" and the 403 that means "it is there but
    // outside the base". The lexical check below denies an out-of-base path
    // without a single syscall, so it leaks nothing about the host. It only
    // ever DENIES: a path it lets through is still canonicalised and re-checked
    // against the base, so a symlink cannot use it to escape.
    if !state
        .workspace_base_spellings
        .iter()
        .any(|base| lexically_within(base, &requested))
    {
        return Err(root_outside_base(root));
    }

    let canonical = match requested.canonicalize() {
        Ok(p) => p,
        Err(e) => {
            // The path is inside the base (checked above), so its existence is
            // the caller's own business. The OS's wording still does not go in
            // the response — a fixed sentence out, the detail to the log — so a
            // relative-path typo and a permission quirk read the same to a
            // client and the message can never carry a server path.
            tracing::warn!(root = %root, detail = %e, "requested root could not be resolved");
            return Err((
                StatusCode::BAD_REQUEST,
                Json(ErrorResponse::refused(
                    Refusal::InvalidRoot,
                    "the requested root could not be resolved",
                )),
            ));
        }
    };
    if !canonical.starts_with(&state.workspace_base) {
        // A symlink inside the base pointed out of it. The lexical pre-check
        // could not see this (it does not follow links); the authoritative
        // `starts_with` on the canonical path does.
        return Err(root_outside_base(root));
    }

    // The policy, applied to the root that will actually be walked. The base
    // being local says nothing about a subdirectory: a mount inside it is a
    // different filesystem, and `/analyze` takes that subdirectory as its root.
    //
    // 403, like the containment refusal beside it: the caller asked for
    // something this deployment will not serve, which is an authorisation
    // answer and not a fault. The message names no path — it says what kind of
    // storage, which is what an operator needs and a prober does not.
    if let Some(reason) = refusal_for(classify_storage(&canonical), state.shared_workspace_policy) {
        return Err((
            StatusCode::FORBIDDEN,
            Json(ErrorResponse::refused(Refusal::StorageNotPermitted, reason)),
        ));
    }
    Ok(canonical)
}

/// The options one `/analyze` request runs with: what the caller asked for,
/// under the limits and the strategy this server resolved at start-up.
fn request_options(state: &AppState, req: AnalyzeRequest, canonical: PathBuf) -> AnalyzeOptions {
    AnalyzeOptions {
        // A deployment that has accepted storage it cannot vouch for has, by
        // the same act, accepted a mount nested inside it: refusing to descend
        // would leave it with reports that declare themselves incomplete for a
        // boundary it already said it was willing to cross.
        cross_filesystem: state.shared_workspace_policy == SharedWorkspacePolicy::Allowed,
        root: canonical,
        language_server: None,
        language_server_budget: 0,
        language_server_start_seconds: 0,
        // Not offered over HTTP: it changes what an `in_tree` edge MEANS, and
        // a deployment that turned it on for everyone would answer a question
        // no caller asked.
        bind_unique_names: false,
        // Nor are library types: they are read from the server's own disk,
        // which a caller neither sees nor chooses.
        python_env: None,
        typescript_lib: None,
        languages: req.languages,
        include_call_graph: req.include_call_graph,
        include_doc_coverage: req.include_doc_coverage,
        // Not offered over HTTP yet: the request type has no field for it, and
        // a server that collected it for everyone would make every caller pay
        // for a family none of them asked for.
        extract_boundary_contracts: false,
        // Resolved at start-up, not here. Read per request, an invalid value
        // let the process boot and `/health` pass while every analysis failed.
        ts_stateflow_strategy: state.ts_stateflow_strategy,
        max_file_size: state.max_file_size,
        max_total_bytes: state.max_total_bytes,
        max_file_count: state.max_file_count,
        max_call_text_bytes: state.max_call_text_bytes,
        // The engine performs the authoritative containment check at file-read
        // time against the workspace base. The `starts_with` check above stays
        // as cheap defense-in-depth, but the engine — not this handler — is the
        // single source of truth, closing the TOCTOU window between the
        // handler's canonicalize and the engine's own file access.
        containment_root: Some(state.workspace_base.clone()),
        // The HTTP surface always serves the full report (call graph,
        // reachability, hotspots, …); the fast fragility plan is a CLI-only
        // shortcut for the standalone `fragility` command.
        plan: AnalysisPlan::Full,
    }
}

/// Admit one analysis, returning the memory permit and the count permit to be
/// moved into its blocking task.
///
/// Weighted MEMORY admission first, then the count gate. Acquiring in a fixed
/// order across all requests avoids a hold-and-wait cycle between the two
/// semaphores. The memory permit bounds the SUM of concurrent retained
/// footprints to `MUUNDO_MAX_SERVER_BYTES`; the count permit bounds in-flight
/// CPU threads. Both are moved into the blocking closure so they are released
/// only when the analysis thread truly exits (a detached, timed-out analysis
/// keeps holding its share until it winds down).
async fn acquire_analysis_permits(
    state: &AppState,
) -> Result<
    (
        tokio::sync::OwnedSemaphorePermit,
        tokio::sync::OwnedSemaphorePermit,
    ),
    (StatusCode, Json<ErrorResponse>),
> {
    let mem_permit = match state
        .analyze_memory_permits
        .clone()
        .acquire_many_owned(state.request_memory_weight)
        .await
    {
        Ok(p) => p,
        Err(_) => return Err(capacity_unavailable()),
    };
    let permit = match state.analyze_permits.clone().acquire_owned().await {
        Ok(p) => p,
        Err(_) => return Err(capacity_unavailable()),
    };
    Ok((mem_permit, permit))
}

/// The refusal for an admission gate that cannot admit: no analysis capacity.
fn capacity_unavailable() -> (StatusCode, Json<ErrorResponse>) {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(ErrorResponse::refused(
            Refusal::CapacityUnavailable,
            "analysis capacity unavailable",
        )),
    )
}

/// One analysis of a request, through the parse cache this process keeps
/// (see [`muundo_core::ParseCache::shared`]): only the files that changed are
/// parsed again, and a tree where nothing moved is given its last report. The
/// report is the one an analysis from nothing gives, but for the time it was
/// made.
fn analyze_through_cache(
    options: &AnalyzeOptions,
    cancel: &CancellationToken,
) -> muundo_core::error::Result<Arc<AnalysisReport>> {
    muundo_core::analyze_reusing(
        options,
        cancel,
        muundo_core::ParseCache::shared(),
        "http-report-json",
    )
}

/// The blocking half of `/analyze`: analyse, refuse a tree that broke
/// containment, and spool the report to disk. Everything CPU-bound happens
/// here, so the async handler only maps the outcome to a response.
fn analyze_and_spool(
    options: &AnalyzeOptions,
    cancel: &CancellationToken,
    max_encoded_report_bytes: u64,
    spool_budget: Arc<ByteBudget>,
    buffer_budget: Arc<ByteBudget>,
) -> AnalyzeOutcome {
    let report = match analyze_through_cache(options, cancel) {
        Ok(report) => report,
        Err(e) => return AnalyzeOutcome::Error(e),
    };
    // A containment rejection recorded in skipped_files means a
    // path in the analyzed tree escaped the sandbox — a request/
    // security event, not full success (422). Benign parse skips
    // stay a normal 200 (visible in report.skipped_files).
    if let Some(sf) = containment_rejection(&report) {
        // The path stays HERE, in this server's log, where the
        // operator can see which file was refused. What goes
        // back is the code and one sentence: the caller asked
        // about a tree, and which path inside it resolved where
        // describes this machine's layout.
        tracing::warn!(
            path = %sf.path,
            reason = %sf.reason,
            "containment refusal in the analyzed tree"
        );
        return AnalyzeOutcome::Containment(
            sf.reason_code.unwrap_or(SkipReason::ContainmentEscape),
        );
    }
    // Spool the report INCREMENTALLY to a private temp file
    // instead of materializing the whole JSON in memory. Peak
    // resident serialized bytes is then one streamed chunk,
    // independent of report size. Encoding still runs HERE on
    // the blocking thread (both permits held), and the thread
    // is released as soon as spooling finishes — the body
    // streams from the file, not from a held thread.
    AnalyzeOutcome::from_spool(spool_report(
        report.as_ref(),
        max_encoded_report_bytes,
        spool_budget,
        buffer_budget,
        cancel,
    ))
}

/// Outcome of the `/analyze` blocking task. Everything the blocking thread can
/// compute — analysis, containment classification, and JSON serialization — is
/// resolved HERE so the async handler only maps a variant to an HTTP response,
/// never doing CPU work on a runtime worker.
enum AnalyzeOutcome {
    /// Report spooled INCREMENTALLY to a temp file on the blocking thread (both
    /// permits held). The body streams bounded chunks from the file.
    Serialized(SpooledReport),
    /// A sandbox-escaping path was found in the analyzed tree → 422. Carries the
    /// CODE, not a message: what the client is told is derived from it at the
    /// response, so the sentence and the code cannot drift apart.
    Containment(SkipReason),
    /// serde/IO/size failure while spooling the report → 500. Carries NOTHING:
    /// the cause is a temp-file or serializer error, written by code that owes
    /// a caller no explanation and may name anything at all. It is logged where
    /// it happens; a variant that carried it would be a variant somebody
    /// interpolates.
    SerializeError,
    /// The server-wide spool budget is exhausted by concurrent responses → 503.
    SpoolCapacity,
    /// This report alone needs more than the whole spool budget (carries the
    /// capacity). Permanent: retrying cannot shrink it.
    ReportTooLargeForSpool(u64),
    /// The encoded report crossed `MUUNDO_MAX_ENCODED_REPORT_BYTES`. PERMANENT
    /// and the operator's own setting, so it is neither a 500 (nothing failed)
    /// nor a 503 (no waiting makes it fit). It used to be folded into
    /// `SerializeError`, which told a client its request had broken the server
    /// when the truth was that the server had been configured to refuse a
    /// report this size.
    ReportOverEncodedCap(u64),
    /// The analysis itself failed (cancelled / limit / bad filter / other).
    Error(muundo_core::Error),
}

impl AnalyzeOutcome {
    /// The outcome of spooling a report that passed the containment check.
    fn from_spool(spooled: Result<SpooledReport, SpoolError>) -> Self {
        match spooled {
            Ok(spooled) => AnalyzeOutcome::Serialized(spooled),
            Err(SpoolError::TooLarge(max)) => AnalyzeOutcome::ReportOverEncodedCap(max),
            Err(SpoolError::Capacity) => AnalyzeOutcome::SpoolCapacity,
            Err(SpoolError::ExceedsSpoolCapacity(cap)) => {
                AnalyzeOutcome::ReportTooLargeForSpool(cap)
            }
            // Logged HERE, where the cause exists, and carried
            // no further: an outcome with no message in it is
            // an outcome nothing downstream can interpolate.
            Err(SpoolError::Io(e)) | Err(SpoolError::Serde(e)) => {
                tracing::error!(detail = %e, "the report could not be written");
                AnalyzeOutcome::SerializeError
            }
            // The request is gone: answered exactly as a
            // cancelled ANALYSIS is (408), because from the
            // caller's side it is the same event — the deadline
            // passed. The permits and the spool reservation are
            // released by the blocking closure returning.
            Err(SpoolError::Cancelled) => AnalyzeOutcome::Error(muundo_core::Error::Cancelled),
        }
    }

    /// The HTTP answer to this outcome: the streamed report, or the refusal the
    /// outcome names.
    fn respond(
        self,
        idle_timeout: Duration,
        hard_timeout: Duration,
    ) -> Result<Response, (StatusCode, Json<ErrorResponse>)> {
        match self {
            // Success: the report was serialized off the async worker and both
            // permits already RETURNED at thread exit (post-spool, RAM holds one
            // chunk at most). The body streams from disk under the spool budget.
            AnalyzeOutcome::Serialized(spooled) => {
                Ok(json_report_response(spooled, idle_timeout, hard_timeout))
            }
            // Same status as before — a client branching on 422 keeps behaving the
            // same — with a code beside the sentence and no path in either.
            AnalyzeOutcome::Containment(code) => Err(containment_response(code)),
            AnalyzeOutcome::SerializeError => Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse::refused(
                    Refusal::ReportEncodeFailed,
                    "the report could not be written",
                )),
            )),
            // PERMANENT, unlike the aggregate exhaustion below: this one report is
            // larger than the entire spool. No arrival order and no waiting makes it
            // fit, so a retryable 503 would send the client into a loop that cannot
            // terminate. 413 says what is true: the payload is too large for this
            // server as configured.
            AnalyzeOutcome::ReportTooLargeForSpool(capacity) => Err((
                StatusCode::PAYLOAD_TOO_LARGE,
                Json(ErrorResponse::refused(
                    Refusal::ReportExceedsSpoolCapacity,
                    format!(
                        "the encoded report exceeds the entire spool capacity \
                         (MUUNDO_MAX_SPOOL_BYTES = {capacity} bytes); retrying will not \
                         help — raise the spool budget or narrow the analysis"
                    ),
                )),
            )),
            // The operator's OWN ceiling, crossed. 413 like the case above and for
            // the same reason — no retry and no arrival order makes the report
            // smaller — but it names a different setting, because a different
            // setting is what has to change.
            AnalyzeOutcome::ReportOverEncodedCap(max) => Err((
                StatusCode::PAYLOAD_TOO_LARGE,
                Json(ErrorResponse::refused(
                    Refusal::ReportOverEncodedCap,
                    format!(
                        "the encoded report exceeds the configured maximum \
                         (MUUNDO_MAX_ENCODED_REPORT_BYTES = {max} bytes); retrying \
                         unchanged will not help — raise the cap or narrow the analysis"
                    ),
                )),
            )),
            // The AGGREGATE spool budget is exhausted by other in-flight responses:
            // a transient capacity condition (retryable), same class as the
            // admission gates — not a fault of this request → 503.
            AnalyzeOutcome::SpoolCapacity => Err((
                StatusCode::SERVICE_UNAVAILABLE,
                Json(ErrorResponse::refused(
                    Refusal::SpoolCapacityUnavailable,
                    "report spool capacity unavailable (MUUNDO_MAX_SPOOL_BYTES); retry later",
                )),
            )),
            AnalyzeOutcome::Error(e) => Err(engine_outcome_rejection(e)),
        }
    }
}

/// The HTTP answer to an analysis the engine did not finish: the status is this
/// surface's choice, the code and the sentence are the engine's.
fn engine_outcome_rejection(error: muundo_core::Error) -> (StatusCode, Json<ErrorResponse>) {
    match error {
        // NOTE: The server intentionally returns errors as JSON `{ "error": "..." }`
        // rather than plain-text stderr, unlike the CLI, so HTTP clients receive
        // machine-parseable error responses.
        // Cooperative cancellation is reported as REQUEST_TIMEOUT: the token is
        // only tripped by our own drop guard (tower timeout / client disconnect),
        // so this arm is only reachable in the rare race where the analysis
        // yielded `Err(Cancelled)` before the handler future was actually dropped.
        muundo_core::Error::Cancelled => (
            StatusCode::REQUEST_TIMEOUT,
            // The SAME code the guard's own timeout answers with: from the
            // caller's side it is one event — the deadline passed — and two
            // codes for it would make a client handle a race it cannot see.
            Json(ErrorResponse::refused(
                Refusal::AnalysisTimeout,
                "analysis cancelled",
            )),
        ),
        // A configured resource limit (file count / total bytes) was exceeded by
        // the requested workload — a property of the request, not a server fault,
        // so 413 PAYLOAD_TOO_LARGE rather than 500.
        e @ muundo_core::Error::LimitExceeded { .. } => {
            engine_refusal(StatusCode::PAYLOAD_TOO_LARGE, &e)
        }
        // The engine refused the ROOT itself: it is not inside the containment
        // boundary. The handler already answers 403 for a root outside the
        // workspace base, and this is the same refusal reached a moment later —
        // the engine re-resolves the path, so a rename between the handler's
        // check and the engine's lands here. Same status, so a client that
        // branches on 403 keeps behaving the same; mapped explicitly because
        // the default arm would call an authorisation decision a server fault.
        //
        // The engine's message names no path: the boundary is the deployment's
        // own layout and the caller supplied the root.
        // The same code the handler's own check answers with: one refusal,
        // reached a moment later because the path was renamed in between.
        e @ muundo_core::Error::RootOutsideContainment => engine_refusal(StatusCode::FORBIDDEN, &e),
        // An unrecognized `--languages` token is a malformed request → 400.
        e @ muundo_core::Error::UnknownLanguageFilter(..) => {
            engine_refusal(StatusCode::BAD_REQUEST, &e)
        }
        // Everything else the engine can answer — a grammar version drift, an
        // I/O failure, a graph fault. The code names WHICH, rather than folding
        // them into one word an operator cannot alert on.
        e => engine_refusal(StatusCode::INTERNAL_SERVER_ERROR, &e),
    }
}

/// Why spooling a report to its temp file failed.
#[derive(Debug)]
enum SpoolError {
    /// The encoded report crossed the configured maximum size (carries the cap).
    TooLarge(u64),
    /// The SERVER-WIDE spool budget (`MUUNDO_MAX_SPOOL_BYTES`) is exhausted by
    /// other in-flight responses — a capacity condition (retryable), not a
    /// property of this request.
    Capacity,
    /// THIS report alone needs more than the entire spool budget (carries the
    /// capacity). Retrying can never help: no arrival order and no amount of
    /// waiting makes a report smaller than the ceiling it already exceeds.
    /// Returning it as a retryable 503 sent clients into a loop that could not
    /// terminate.
    ExceedsSpoolCapacity(u64),
    /// A filesystem error creating / writing / rewinding the temp file.
    Io(String),
    /// serde failed to encode the report (not a size / IO fault).
    Serde(String),
    /// The request was cancelled (its timeout elapsed, or the client left)
    /// while the report was being written. Distinct from every other variant
    /// because nothing failed: the work was ABANDONED, and the caller maps it
    /// to the same answer a cancelled analysis gets.
    Cancelled,
}

/// A report serialized INCREMENTALLY to an anonymous temp file
/// (`tempfile::tempfile`) rather than materialized as one contiguous in-memory
/// buffer. The tempfile crate guarantees the file is removed by the OS when the
/// LAST handle closes on every platform — on Unix by an immediate unlink, on
/// Windows via delete-on-close share semantics — so there is no path to manage
/// and no close-before-delete ordering to get wrong: dropping this struct drops
/// the handle, and the OS reclaims the storage. Streaming reads bounded chunks
/// back, so peak resident serialized memory is one chunk — independent of
/// report size.
struct SpooledReport {
    /// The open handle AND its budget share, as ONE inseparable unit (see
    /// [`SpoolHandle`]). `Option` because the async read MOVES it into a
    /// blocking task and puts it back; `None` only transiently mid-read.
    handle: Option<SpoolHandle>,
    /// Bytes not yet streamed. Tracked explicitly so the body knows when it is
    /// done without a trailing zero-length read racing the deadline.
    remaining: u64,
    /// Server-wide admission for the reader's buffers — see [`BufferPermit`].
    buffer_budget: Arc<ByteBudget>,
    /// Test-only: artificial latency executed INSIDE the blocking read task, to
    /// prove disk stalls never execute on (or block) an async worker.
    #[cfg(test)]
    test_read_delay: Option<Duration>,
    /// Test-only per-response reader instrumentation.
    #[cfg(test)]
    counters: Option<Arc<ReaderCounters>>,
    /// Test-only: gate acquired by each body poll between taking the payload
    /// and entering its select (see `BodyGuard::poll_gate`).
    #[cfg(test)]
    poll_gate: Option<Arc<tokio::sync::Semaphore>>,
    /// Test-only: make the reader's blocking read return an ERROR on the
    /// given 1-based batch, to exercise the error-send path.
    #[cfg(test)]
    test_error_on_batch: Option<u32>,
    /// Test-only: make the reader's blocking hop PANIC on the given 1-based
    /// batch. Distinct from `test_error_on_batch`: a panic comes back as a
    /// JoinError, a different branch with its own delivery rules, and it drops
    /// the spool handle inside the unwind instead of returning it.
    #[cfg(test)]
    test_panic_on_batch: Option<u32>,
    /// Test-only: receives the response's `BodyCancel` so a test can drive
    /// expiry DETERMINISTICALLY (in place of the watchdog's timers).
    #[cfg(test)]
    cancel_probe: Option<Arc<std::sync::OnceLock<Arc<BodyCancel>>>>,
}

/// Chunks that can still be resident AFTER a batch's permit is released: one
/// queued in the channel and one checked out by the body poll.
const CHANNEL_RESIDENT_CHUNKS: u64 = 2;

/// RAII share of the streaming-buffer [`ByteBudget`]: the read buffers ONE
/// response's reader is allowed to allocate.
///
/// WHY THIS EXISTS. `MUUNDO_MAX_SERVER_BYTES` was advertised as the process
/// ceiling, and two things were admitted against it: analysis memory and spool
/// FILE bytes. The reader's buffers were not. Each in-flight response allocated
/// a batch of `READ_BATCH_CHUNKS * BODY_CHUNK_BYTES` — 1 MiB — plus the frames
/// still in the channel, and nothing counted them. A stalled client holds that
/// for as long as it stalls, and the number of streaming responses is not
/// bounded by the analysis semaphore (that permit is released when the response
/// STARTS, not when its body finishes). N stalled clients therefore put N MiB
/// beyond the advertised ceiling, on the exact hosts where the ceiling was set
/// because memory is scarce.
///
/// HOW IT IS SIZED. A permit starts at one chunk plus [`CHANNEL_RESIDENT_CHUNKS`]
/// — the minimum a reader needs to make progress, and the amount that can still
/// be resident from the PREVIOUS batch while the next one is being read. It then
/// grows opportunistically to a full batch and shrinks back once the batch's
/// frames are handed over. Under pressure the reader reads smaller batches
/// rather than exceeding the budget; it never blocks waiting for space, because
/// the holder it would wait on may be a client that never reads again.
struct BufferPermit {
    budget: Arc<ByteBudget>,
    held: u64,
}

impl BufferPermit {
    /// The floor: what one reader must hold to read at all.
    fn floor(chunk_size: usize) -> u64 {
        (chunk_size as u64) * (1 + CHANNEL_RESIDENT_CHUNKS)
    }

    /// Admit a reader, or refuse it. `None` means the server is already at its
    /// streaming ceiling — the response fails rather than overshooting it.
    fn acquire(budget: Arc<ByteBudget>, bytes: u64) -> Option<Self> {
        // NOT `then_some(Self { .. })`: that builds the permit before it knows
        // whether the reservation succeeded, and the refused one is then
        // DROPPED — releasing bytes it never took. The budget underflowed to
        // ~2^64 and admitted everything, which is the opposite of the point.
        if budget.try_reserve(bytes) {
            Some(Self {
                budget,
                held: bytes,
            })
        } else {
            None
        }
    }

    /// Hand `bytes` of this reservation to a new permit.
    ///
    /// The budget is not touched: the same total stays charged, only who holds
    /// it changes. This is what lets a frame carry its own admission out of the
    /// reader and keep it for as long as the frame exists.
    fn split_off(&mut self, bytes: u64) -> Option<Self> {
        if bytes > self.held {
            return None;
        }
        self.held -= bytes;
        Some(Self {
            budget: self.budget.clone(),
            held: bytes,
        })
    }

    /// Admit up to `wanted` bytes, halving the ask under pressure down to one
    /// chunk — the smallest bite a reader can take. Returns the permit and the
    /// bytes it covers, or `None` when not even one chunk fits.
    fn acquire_shrinking(
        budget: &Arc<ByteBudget>,
        wanted: u64,
        chunk_size: usize,
    ) -> Option<(Self, u64)> {
        let mut ask = wanted;
        loop {
            if let Some(p) = Self::acquire(budget.clone(), ask) {
                return Some((p, ask));
            }
            if ask <= chunk_size as u64 {
                return None;
            }
            ask = (ask / 2).max(chunk_size as u64);
        }
    }
}

impl Drop for BufferPermit {
    /// Give the held bytes back to the streaming-buffer budget.
    fn drop(&mut self) {
        // One release covering every path out: the batch loop finishing, a read
        // error, a cancelled deadline, a client that disconnected, the task
        // being dropped mid-await — and, for a permit that travelled out with a
        // frame, the moment that frame's last clone is dropped.
        self.budget.release(self.held);
    }
}

/// A read buffer that owns its own admission.
///
/// A permit released when the READER finishes is not the same thing as a permit
/// released when the BYTES are gone, and the difference is the whole point.
/// Frames handed to the channel outlive the reader: a stalled client holds
/// them for as long as it stalls. Charging them to a permit that dropped when
/// the file was fully read left exactly the bypass this admission exists to
/// close — the accounting said zero while the memory was still resident.
///
/// `Bytes::from_owner` ties the owner's life to the buffer's: the permit goes
/// back to the budget when the last clone of the frame is dropped, wherever
/// that happens — in the channel, in the body, or inside hyper.
struct PermittedBuf {
    buf: Vec<u8>,
    _permit: BufferPermit,
}

impl AsRef<[u8]> for PermittedBuf {
    /// The frame's bytes, for `Bytes::from_owner`.
    fn as_ref(&self) -> &[u8] {
        &self.buf
    }
}

/// The spool's open file handle bound to its share of the aggregate disk
/// budget, so the two can NEVER be separated.
///
/// This binding is what keeps the budget invariant EXACT across cancellation.
/// The async read moves this whole handle into a `spawn_blocking` task — and a
/// blocking task cannot be aborted. If the body is dropped or expires mid-read,
/// the detached task keeps running and keeps the file OPEN (still consuming
/// disk); because the reservation travels WITH the file, the budget stays
/// reserved until that task finishes and drops both together. Holding the
/// reservation in the parent struct instead would release capacity while the
/// detached read still owned the file, letting the server admit new spools
/// against disk that is not actually free.
struct SpoolHandle {
    /// The spool file, positioned at the next byte to stream.
    file: std::fs::File,
    /// This file's share of the spool budget, released when the handle drops.
    _reservation: SpoolReservation,
}

/// Chunks read per blocking hop. Trades a bounded amount of resident memory
/// (one batch buffer) for a proportional cut in blocking-task spawns on large
/// reports.
const READ_BATCH_CHUNKS: usize = 16;

/// Cancellation signal shared by the watchdog, the body stream, and the
/// reader task of ONE response.
///
/// `expired` alone was not enough: it is only OBSERVED at poll boundaries, so
/// a body poll already parked inside `chunks.recv().await` (its payload
/// checked out of the slot, the underlying blocking read stalled) slept
/// through the deadline — the watchdog found the slot empty, flagged
/// `expired`, and nothing woke the in-flight await. The `Notify` is fired by
/// the watchdog after the flag is set, so every pending await
/// (`recv`, a parked `send`) can `select!` against it and wake immediately.
struct BodyCancel {
    expired: std::sync::atomic::AtomicBool,
    notify: tokio::sync::Notify,
}

/// Test-only, PER RESPONSE (global counters would be polluted by the tests
/// running concurrently): reader tasks spawned and blocking read hops
/// performed, proving ONE reader per response and far fewer hops than frames.
#[cfg(test)]
#[derive(Default)]
struct ReaderCounters {
    tasks: AtomicU64,
    hops: AtomicU64,
    /// Bumped when the injected read error ACTUALLY fires. A test meaning to
    /// exercise the error path must wait on this rather than sleep: without
    /// it the test still passes when the injection never happened, and then
    /// proves the frame path instead of the error path it is named for.
    errors_injected: AtomicU64,
    /// The thread each hop ran on: what tells a read done on the blocking pool
    /// from one done on an async worker, whatever the clock says.
    hop_threads: std::sync::Mutex<Vec<std::thread::ThreadId>>,
}

impl SpooledReport {
    /// Spawn ONE reader task for this response and return the receiving end of
    /// a bounded channel of chunks.
    ///
    /// Two failure modes to avoid at once:
    /// - a `spawn_blocking` PER 64 KiB chunk makes a large report pay thousands
    ///   of task spawns and blocking-pool round-trips just to stream itself;
    /// - a long-lived BLOCKING task per response parks an OS thread for the
    ///   whole download, so N slow clients park N threads — worse than the
    ///   per-chunk cost it would replace.
    ///
    /// So the reader is an ASYNC task (it awaits the channel, parking no
    /// thread) that pulls from disk in BATCHES: one blocking hop per
    /// [`READ_BATCH_CHUNKS`] chunks, sliced into `chunk_size` frames. Task
    /// count drops by that factor while every blocking op stays short.
    ///
    /// Lifetime and cancellation: the task owns the `SpoolHandle`, so the file
    /// and its budget reservation are released together when it exits — never
    /// while a read is in flight. Dropping the receiver (client disconnect,
    /// body drop, or the idle/hard-timeout watchdog clearing the slot) makes
    /// the next `send` fail and stops the producer at the next frame.
    fn spawn_reader(
        self,
        chunk_size: usize,
        cancel: Arc<BodyCancel>,
    ) -> tokio::sync::mpsc::Receiver<std::io::Result<Bytes>> {
        // Depth 1: one frame in flight plus one queued bounds resident frames
        // to ~2 while still letting the reader work ahead of the socket.
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        tokio::spawn(self.stream_batches(tx, chunk_size, cancel));
        rx
    }

    /// The reader task: stream the spool one admitted batch at a time, until it
    /// is exhausted, the deadline fires, or the consumer is gone.
    async fn stream_batches(mut self, tx: ChunkSender, chunk_size: usize, cancel: Arc<BodyCancel>) {
        #[cfg(test)]
        if let Some(c) = &self.counters {
            c.tasks.fetch_add(1, AtomicOrdering::Relaxed);
        }
        let Some(mut handle) = self.handle.take() else {
            let _ = tx
                .send(Err(std::io::Error::other("spool handle missing")))
                .await;
            return;
        };
        let batch_bytes = chunk_size * READ_BATCH_CHUNKS;
        #[cfg(test)]
        let mut batch_no: u32 = 0;
        while self.remaining > 0 {
            #[cfg(test)]
            {
                batch_no += 1;
            }
            // Deadline fired → stop BEFORE the next blocking hop. The hop
            // already in flight below is non-abortable by design; the
            // `SpoolHandle` (file + budget reservation) travels INTO it and
            // back, so the reservation stays attached until that read
            // actually exits — never released mid-read.
            if cancel.expired.load(AtomicOrdering::Acquire) {
                return; // `handle` drops here → file + budget released
            }
            // Admitted BEFORE the allocation, for exactly what is about to
            // be allocated. Under pressure the reader takes smaller bites
            // rather than overshooting the ceiling; one chunk is the
            // smallest bite there is.
            let wanted = self.remaining.min(batch_bytes as u64);
            let Some((mut permit, ask)) =
                BufferPermit::acquire_shrinking(&self.buffer_budget, wanted, chunk_size)
            else {
                // Not even one chunk. Refusing is the point: allocating
                // anyway would put the process over the ceiling it
                // advertises, which is what this admission exists to stop.
                let _ = tx
                    .send(Err(std::io::Error::other(
                        "server streaming-buffer budget exhausted",
                    )))
                    .await;
                return; // `handle` drops here → file + spool budget released
            };
            let want = ask as usize;
            #[cfg(test)]
            let faults = self.hop_faults(batch_no);
            // ONE short blocking hop per batch; the handle moves in and back.
            // The batch is read into INDEPENDENTLY OWNED chunk buffers
            // (one Vec per frame, filled by sequential exact reads inside
            // the single hop): a frame queued in the channel then retains
            // only its OWN bytes. Slicing one batch allocation
            // (`Bytes::from(batch)` + `split_to`) pinned the WHOLE batch
            // for as long as any queued 64 KiB frame lived — a stalled
            // client at a batch boundary held ~2 batches per response
            // (the pinned previous batch + the next one being read).
            let joined = tokio::task::spawn_blocking(move || {
                #[cfg(test)]
                if let Some(injected) = faults.fire() {
                    return (handle, Err(injected));
                }
                read_batch(handle, want, chunk_size)
            })
            .await;
            let Some((returned, bufs)) = settle_batch(joined, &tx, &cancel).await else {
                return;
            };
            handle = returned;
            self.remaining -= want as u64;
            // ZERO-COPY framing over INDEPENDENT buffers: each chunk was
            // read into its own Vec inside the blocking hop, and
            // `Bytes::from_owner` takes that allocation over without a
            // copy. Invariant: resident streaming memory per response is
            // bounded by one batch worth of chunk buffers DURING the
            // read, and afterwards only the frames still queued or held
            // by the client — a queued frame retains its own 64 KiB, not
            // the whole batch.
            if !send_frames(&tx, &cancel, &mut permit, bufs).await {
                return;
            }
            // `permit` now holds only what the read did not produce, and
            // is dropped here. Every byte still resident is charged to the
            // frame that owns it.
        }
        // `handle` (file + spool reservation) drops here. The frames still
        // in flight keep their own admission until they are dropped.
    }

    /// Test-only: the injected faults and counters for the hop that reads
    /// batch `batch_no` (1-based).
    #[cfg(test)]
    fn hop_faults(&self, batch_no: u32) -> HopFaults {
        HopFaults {
            delay: self.test_read_delay,
            counters: self.counters.clone(),
            error: self.test_error_on_batch == Some(batch_no),
            panic: self.test_panic_on_batch == Some(batch_no),
        }
    }
}

/// The sending half of a response's chunk channel: frames, or the one error
/// that ends the body.
type ChunkSender = tokio::sync::mpsc::Sender<std::io::Result<Bytes>>;

/// What one blocking read hop hands back: the spool handle, and either the
/// batch's chunk buffers or the read error.
type BatchRead = (SpoolHandle, std::io::Result<Vec<Vec<u8>>>);

/// Read `want` bytes of the spool into independently owned buffers of at most
/// `chunk_size` each. Runs on the blocking pool: the handle travels in and back
/// out, so its reservation stays attached for as long as the read runs.
fn read_batch(mut handle: SpoolHandle, want: usize, chunk_size: usize) -> BatchRead {
    let mut bufs: Vec<Vec<u8>> = Vec::with_capacity(want.div_ceil(chunk_size));
    let mut left = want;
    while left > 0 {
        let n = left.min(chunk_size);
        let mut b = vec![0u8; n];
        if let Err(e) = handle.file.read_exact(&mut b) {
            return (handle, Err(e));
        }
        bufs.push(b);
        left -= n;
    }
    (handle, Ok(bufs))
}

/// The handle and the buffers one read hop produced, or `None` once its failure
/// has been delivered to the body and the reader must stop.
async fn settle_batch(
    joined: Result<BatchRead, tokio::task::JoinError>,
    tx: &ChunkSender,
    cancel: &BodyCancel,
) -> Option<(SpoolHandle, Vec<Vec<u8>>)> {
    let (handle, result) = match joined {
        Ok(v) => v,
        // The blocking task died; nothing left to release here.
        // Deliver the error, but do NOT park indefinitely on a
        // full channel (stalled client) — wake on the deadline
        // notification too, so the handle + reservation are
        // released as promptly as the frame path, not only when
        // the watchdog later drops the receiver.
        Err(e) => {
            let err = std::io::Error::other(format!("spool read task failed: {e}"));
            deliver_unless_expired(tx, cancel, err).await;
            return None;
        }
    };
    match result {
        Ok(bufs) => Some((handle, bufs)),
        Err(e) => {
            // Same as above: deliver the read error but wake on the
            // deadline notification instead of parking on a full
            // channel, so `handle` (file + reservation) drops
            // promptly on a stalled client.
            deliver_unless_expired(tx, cancel, e).await;
            None // `handle` drops here → file + budget released
        }
    }
}

/// Deliver a read failure to the body, unless the deadline already fired. The
/// send races the deadline notification, so a full channel (a stalled client)
/// cannot park the reader past expiry.
async fn deliver_unless_expired(tx: &ChunkSender, cancel: &BodyCancel, err: std::io::Error) {
    let notified = cancel.notify.notified();
    tokio::pin!(notified);
    if !cancel.expired.load(AtomicOrdering::Acquire) {
        tokio::select! {
            _ = tx.send(Err(err)) => {}
            _ = &mut notified => {}
        }
    }
}

/// Hand a batch's buffers to the body as frames. `false` when the reader must
/// stop: the deadline fired or the consumer is gone.
///
/// Each frame carries its OWN share of the batch's admission
/// and gives it back when its last clone is dropped, wherever
/// that happens — in the channel, in the body, or inside hyper.
/// The remainder — buffers never framed because the loop broke —
/// stays with `permit` and is released with it.
async fn send_frames(
    tx: &ChunkSender,
    cancel: &BodyCancel,
    permit: &mut BufferPermit,
    bufs: Vec<Vec<u8>>,
) -> bool {
    for buf in bufs {
        let share = permit
            .split_off(buf.len() as u64)
            .expect("the batch permit covers every byte it read");
        let frame = Bytes::from_owner(PermittedBuf {
            buf,
            _permit: share,
        });
        // Stop on EITHER a closed channel (consumer gone) or the
        // deadline notification — a send parked on a full channel
        // whose receiver is checked out by an in-flight body poll
        // would otherwise only notice at the next frame.
        let notified = cancel.notify.notified();
        tokio::pin!(notified);
        if cancel.expired.load(AtomicOrdering::Acquire) {
            return false;
        }
        tokio::select! {
            sent = tx.send(Ok(frame)) => {
                if sent.is_err() {
                    return false;
                }
            }
            _ = &mut notified => return false,
        }
    }
    true
}

/// Test-only faults and instrumentation for ONE blocking read hop, taken from
/// the report's hooks for the batch about to be read.
#[cfg(test)]
struct HopFaults {
    /// Artificial latency inside the hop, modelling a slow disk.
    delay: Option<Duration>,
    /// Per-response reader instrumentation.
    counters: Option<Arc<ReaderCounters>>,
    /// Return an injected read error from this hop.
    error: bool,
    /// Panic inside this hop.
    panic: bool,
}

#[cfg(test)]
impl HopFaults {
    /// Run inside the blocking hop, before the read: count the hop, sleep the
    /// delay, then panic or hand back the injected error when this is the batch
    /// a test named.
    fn fire(self) -> Option<std::io::Error> {
        if let Some(c) = &self.counters {
            c.hops.fetch_add(1, AtomicOrdering::Relaxed);
            c.hop_threads
                .lock()
                .unwrap()
                .push(std::thread::current().id());
        }
        if let Some(d) = self.delay {
            std::thread::sleep(d); // models a slow/contended disk
        }
        if self.panic {
            panic!("injected read-task panic");
        }
        if !self.error {
            return None;
        }
        if let Some(c) = &self.counters {
            c.errors_injected.fetch_add(1, AtomicOrdering::Relaxed);
        }
        Some(std::io::Error::other("injected read error"))
    }
}

/// A `Write` wrapper that caps total bytes written AND reserves each write
/// against the server-wide spool budget as the encoder grows the file. On
/// either violation it returns an error (flagging which one), which propagates
/// out of `serde_json::to_writer` and aborts encoding — so a pathologically
/// large report never spools an unbounded file, and aggregate temp usage never
/// crosses the configured budget even transiently.
struct CountingWriter<'a, W> {
    inner: W,
    written: u64,
    max: u64,
    over: bool,
    reservation: &'a mut SpoolReservation,
    capacity_over: bool,
    /// Set when THIS report's own reservation reached the whole budget — a
    /// permanent condition, unlike losing space to another response.
    exceeds_total_capacity: bool,
    /// The REQUEST's token. Encoding runs on a blocking thread that cannot be
    /// aborted, so this is the only thing that can stop it.
    cancel: &'a CancellationToken,
    /// Set when a write or flush found the token tripped.
    cancelled: bool,
}

/// The most a single delegated write may carry.
///
/// Cancellation is checked once per `write` call, so the size of one call is
/// the granularity at which a cancelled request can still be working. A
/// serializer is free to hand over a slice of any size — a long string field is
/// one — and a single multi-megabyte write would run to completion after the
/// deadline had passed. 64 KiB bounds that to one buffer's worth; `write_all`
/// re-offers the remainder, and each re-offer checks again.
const SPOOL_WRITE_CHUNK_BYTES: usize = 64 * 1024;

impl<W: Write> Write for CountingWriter<'_, W> {
    /// Write at most one bounded slice, after checking, in order, cancellation,
    /// the per-report cap and the spool budget.
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        // BEFORE the bytes, every time. A timed-out request used to keep
        // encoding its whole report and spooling it to disk — holding the
        // analysis slot, the weighted memory share and the disk reservation the
        // whole time — for a response nobody would ever read.
        if self.cancel.is_cancelled() {
            self.cancelled = true;
            return Err(std::io::Error::other("request cancelled while encoding"));
        }
        // Bounded, so one enormous slice cannot run past the check above.
        let data = &data[..data.len().min(SPOOL_WRITE_CHUNK_BYTES)];
        let n = data.len() as u64;
        if self.written.saturating_add(n) > self.max {
            self.over = true;
            return Err(std::io::Error::other(
                "encoded report exceeds the configured maximum size",
            ));
        }
        // Reserve BEFORE the bytes hit the file: the budget bounds real usage,
        // not an after-the-fact tally. (A short write leaves a small
        // over-reservation that the reservation's drop returns in full.)
        if !self.reservation.grow(n) {
            // Which of the two is it? If this reservation alone would cross the
            // TOTAL capacity, no other response is to blame and no retry can
            // succeed. Otherwise the space is simply held by someone else right
            // now, and retrying is exactly the right advice.
            let capacity = self.reservation.capacity();
            if self.reservation.held().saturating_add(n) > capacity {
                self.exceeds_total_capacity = true;
                return Err(std::io::Error::other(
                    "encoded report exceeds the entire spool capacity",
                ));
            }
            self.capacity_over = true;
            return Err(std::io::Error::other(
                "server-wide spool capacity exhausted",
            ));
        }
        // `write` may legally accept fewer bytes than offered. Refund the
        // shortfall NOW: the caller re-offers the remainder on the next call and
        // reserves it again, so holding the surplus here would double-charge the
        // retried bytes. On error, the reservation's Drop returns everything.
        let w = self.inner.write(data)?;
        self.reservation.refund(n - w as u64);
        self.written += w as u64;
        Ok(w)
    }
    /// Flush the inner writer, unless the request was cancelled.
    fn flush(&mut self) -> std::io::Result<()> {
        if self.cancel.is_cancelled() {
            self.cancelled = true;
            return Err(std::io::Error::other("request cancelled while encoding"));
        }
        self.inner.flush()
    }
}

/// Resolve `MUUNDO_MAX_ENCODED_REPORT_BYTES` against the spool that must hold
/// the report.
///
/// The two knobs were read independently, and nothing related them. When the
/// per-report cap exceeded the whole spool capacity — easy to reach, since the
/// spool is clamped against the temp filesystem's real size — a report between
/// the two limits passed the per-report check and then failed to reserve. That
/// came back as a retryable 503, so a client retried a request that could never
/// succeed.
///
/// Returns the effective cap and, when it had to be lowered, why.
fn resolve_encoded_report_cap(configured: u64, spool_capacity: u64) -> (u64, Option<String>) {
    if configured <= spool_capacity {
        return (configured, None);
    }
    (
        spool_capacity,
        Some(format!(
            "MUUNDO_MAX_ENCODED_REPORT_BYTES={configured} exceeds the effective spool \
             capacity {spool_capacity}; a report between the two would be admitted and \
             then fail to spool. Clamped to the spool capacity — raise \
             MUUNDO_MAX_SPOOL_BYTES to allow larger reports"
        )),
    )
}

/// Serialize `payload` to an anonymous temp file, capped at `max_encoded_bytes`
/// per response and drawing on the server-wide `budget` as it grows. Generic
/// over the payload so tests can drive error paths with arbitrary
/// `Serialize` impls; production passes the `AnalysisReport`.
///
/// Cleanup is structural on EVERY path: `tempfile::tempfile` files are removed
/// by the OS when the last handle closes (Unix unlink-at-create; Windows
/// delete-on-close), so an error return simply drops `file` — there is no
/// separate delete step whose ordering against the open handle could leak.
fn spool_report<S: Serialize>(
    payload: &S,
    max_encoded_bytes: u64,
    budget: Arc<ByteBudget>,
    buffer_budget: Arc<ByteBudget>,
    cancel: &CancellationToken,
) -> Result<SpooledReport, SpoolError> {
    // Nothing is created for a request that is already gone.
    if cancel.is_cancelled() {
        return Err(SpoolError::Cancelled);
    }
    let mut reservation = SpoolReservation::new(budget);
    let mut file = tempfile::tempfile().map_err(|e| SpoolError::Io(e.to_string()))?;

    let write_result = {
        let mut cw = CountingWriter {
            inner: std::io::BufWriter::new(&mut file),
            written: 0,
            max: max_encoded_bytes,
            over: false,
            reservation: &mut reservation,
            capacity_over: false,
            exceeds_total_capacity: false,
            cancel,
            cancelled: false,
        };
        let r = serde_json::to_writer(&mut cw, payload);
        let over = cw.over;
        let capacity_over = cw.capacity_over;
        let exceeds_total = cw.exceeds_total_capacity;
        let spool_capacity = cw.reservation.capacity();
        let flush = cw.flush();
        let cancelled = cw.cancelled;
        (
            r,
            over,
            capacity_over,
            exceeds_total,
            spool_capacity,
            flush,
            cancelled,
        )
    };
    // On every error path `reservation` AND `file` drop here — the budget share
    // returns and the OS reclaims the anonymous file when the handle closes.
    match write_result {
        // CANCELLATION FIRST. It is the only one of these that is not a fault,
        // and reading it as a serialization failure would answer 500 to a
        // request that simply timed out.
        (_, _, _, _, _, _, true) => return Err(SpoolError::Cancelled),
        (Ok(()), _, _, _, _, Ok(()), _) => {}
        (Err(_), true, _, _, _, _, _) => return Err(SpoolError::TooLarge(max_encoded_bytes)),
        // Permanent BEFORE transient: a report that cannot fit the whole budget
        // is not waiting for anyone.
        (Err(_), _, _, true, cap, _, _) => return Err(SpoolError::ExceedsSpoolCapacity(cap)),
        (Err(_), _, true, _, _, _, _) => return Err(SpoolError::Capacity),
        (Err(e), false, false, false, _, _, _) => return Err(SpoolError::Serde(e.to_string())),
        (Ok(()), _, _, _, _, Err(e), _) => return Err(SpoolError::Io(e.to_string())),
    }

    let len = file
        .metadata()
        .map_err(|e| SpoolError::Io(e.to_string()))?
        .len();
    file.seek(std::io::SeekFrom::Start(0))
        .map_err(|e| SpoolError::Io(e.to_string()))?;
    Ok(SpooledReport {
        handle: Some(SpoolHandle {
            file,
            _reservation: reservation,
        }),
        remaining: len,
        buffer_budget,
        #[cfg(test)]
        test_read_delay: None,
        #[cfg(test)]
        counters: None,
        #[cfg(test)]
        poll_gate: None,
        #[cfg(test)]
        cancel_probe: None,
        #[cfg(test)]
        test_error_on_batch: None,
        #[cfg(test)]
        test_panic_on_batch: None,
    })
}

/// Bounded chunk emitted per body poll — the serialized report is streamed in
/// pieces under backpressure, NOT handed to the transport as one giant frame.
/// This keeps the UNSENT remainder in our own cancellable state (so the deadline
/// can drop it), and bounds how much a stalled client can leave buffered in the
/// transport to at most one chunk.
const BODY_CHUNK_BYTES: usize = 64 * 1024;

/// Build the `application/json` response, streaming the SPOOLED report to the
/// client in bounded chunks read from its temp file — guarded by an IDLE
/// timeout that resets on every client poll, plus a HARD ceiling.
///
/// The response holds NO analysis-memory permit: once the report is spooled,
/// RAM carries at most one streamed chunk, so the weighted permit was already
/// returned at blocking-thread exit. What the body DOES hold is the spooled
/// file handle and its share of the aggregate disk budget
/// (`SpooledReport::_reservation`) — released by whichever comes FIRST:
/// - the body draining or being dropped (client done / disconnect) — the guard in
///   the stream state takes + drops the slot and cancels the watchdog; or
/// - the background watchdog — it ATOMICALLY takes + drops the slot (the
///   `SpooledReport` handle, and with it the disk-budget share) and flags the
///   body expired, so the transport is actively terminated (the next poll
///   yields an error) even if the client never reads a byte.
///
/// Timeout semantics (a fixed total deadline would abort HEALTHY long
/// downloads whose transfer time legitimately exceeds it):
/// - `idle_timeout` — expiry only when the client makes NO progress: each body
///   poll bumps a progress counter; the watchdog ticks every `idle_timeout`
///   and expires only if the counter did not move since its previous tick
///   (worst-case expiry latency is therefore < 2 × idle after the last poll).
/// - `hard_timeout` — an unconditional ceiling so a deliberate 1-byte-trickle
///   client cannot hold the spooled response forever.
///
/// This does NO analysis CPU work: encoding already ran on the blocking thread
/// (see [`AnalyzeOutcome`]). Each chunk is read ASYNCHRONOUSLY (the file read
/// runs on the blocking pool — see `SpooledReport::read_chunk`) so disk
/// pressure never stalls an async worker inside body polling.
fn json_report_response(
    spooled: SpooledReport,
    idle_timeout: Duration,
    hard_timeout: Duration,
) -> Response {
    // ONE reader task per response owns the spool handle (file + disk-budget
    // reservation) and feeds a bounded channel. The cancellable slot holds the
    // RECEIVER: dropping it stops the producer at its next chunk boundary,
    // which then releases the handle and the budget together.
    //
    // Shared by the watchdog (sets + notifies), the body stream (selects
    // against it inside `recv`), and the reader (selects against it inside a
    // parked `send`) — see [`BodyCancel`].
    let cancel = Arc::new(BodyCancel {
        expired: std::sync::atomic::AtomicBool::new(false),
        notify: tokio::sync::Notify::new(),
    });
    #[cfg(test)]
    let poll_gate = spooled.poll_gate.clone();
    #[cfg(test)]
    if let Some(probe) = &spooled.cancel_probe {
        let _ = probe.set(cancel.clone());
    }
    let slot: PayloadSlot = Arc::new(std::sync::Mutex::new(Some(Payload {
        chunks: spooled.spawn_reader(BODY_CHUNK_BYTES, cancel.clone()),
    })));
    // Progress signal: bumped on every body poll (the client asked for data).
    let progress = Arc::new(AtomicU64::new(0));

    let timer = spawn_body_watchdog(
        slot.clone(),
        cancel.clone(),
        progress.clone(),
        idle_timeout,
        hard_timeout,
    );

    let guard = BodyGuard {
        slot: slot.clone(),
        timer,
        cancel,
        progress,
        finished: false,
        #[cfg(test)]
        poll_gate,
    };

    let body = Body::from_stream(futures_util::stream::unfold(guard, next_body_frame));
    let mut resp = Response::new(body);
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    resp
}

/// The cancellable part of a streaming response: the receiving end of its
/// reader task's chunk channel. Dropping it stops the producer at its next
/// chunk boundary, which then releases the handle and the budget together.
struct Payload {
    /// Frames from the reader task, or the one error that ends the body.
    chunks: tokio::sync::mpsc::Receiver<std::io::Result<Bytes>>,
}

/// Where a response's [`Payload`] lives: shared by the body and the watchdog,
/// so whichever acts first takes it out and drops it.
type PayloadSlot = Arc<std::sync::Mutex<Option<Payload>>>;

/// Guard in the body's stream state: on drain OR body drop (client disconnect)
/// it takes + drops any remaining payload and cancels the watchdog, so a
/// promptly-consumed or abandoned body frees capacity immediately and leaves
/// no timer task lingering.
struct BodyGuard {
    /// The response's payload, shared with the watchdog.
    slot: PayloadSlot,
    /// The watchdog task, aborted when the body ends.
    timer: tokio::task::AbortHandle,
    /// The response's cancellation signal.
    cancel: Arc<BodyCancel>,
    /// Bumped on every poll; the watchdog reads it as client progress.
    progress: Arc<AtomicU64>,
    /// TERMINAL flag: a timeout/read error (which axum surfaces as an
    /// aborted transport) has been emitted. Exactly ONE error per body —
    /// every later poll returns clean EOF instead of repeating it.
    finished: bool,
    /// Test-only: a semaphore acquired between taking the payload and
    /// entering the select, so a test can deterministically interleave
    /// the watchdog + reader exit into that window.
    #[cfg(test)]
    poll_gate: Option<Arc<tokio::sync::Semaphore>>,
}

impl Drop for BodyGuard {
    /// Take and drop whatever payload is left, and stop the watchdog.
    fn drop(&mut self) {
        let _ = self.slot.lock().unwrap_or_else(|e| e.into_inner()).take();
        self.timer.abort();
    }
}

/// Watchdog: expire on the FIRST of (a) no progress across one full idle
/// interval, (b) the hard ceiling. Then atomically take + drop the WHOLE
/// payload (file handle + disk-budget share) and flag the body expired.
fn spawn_body_watchdog(
    slot: PayloadSlot,
    cancel: Arc<BodyCancel>,
    progress: Arc<AtomicU64>,
    idle_timeout: Duration,
    hard_timeout: Duration,
) -> tokio::task::AbortHandle {
    tokio::spawn(async move {
        let hard = tokio::time::sleep(hard_timeout);
        tokio::pin!(hard);
        let mut last_seen = 0u64;
        loop {
            let idle_tick = tokio::time::sleep(idle_timeout);
            tokio::select! {
                _ = &mut hard => break, // unconditional ceiling
                _ = idle_tick => {
                    let now = progress.load(AtomicOrdering::Acquire);
                    if now == last_seen {
                        break; // a full idle interval with zero client polls
                    }
                    last_seen = now;
                }
            }
        }
        cancel.expired.store(true, AtomicOrdering::Release);
        let _ = slot.lock().unwrap_or_else(|e| e.into_inner()).take();
        // Wake every await parked on this response (an in-flight body `recv`,
        // a reader `send`) — the flag alone is only seen at poll boundaries.
        cancel.notify.notify_waiters();
    })
    .abort_handle()
}

/// The error a response body ends with once its transmission deadline passed.
fn body_timeout_error() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        "response body transmission deadline exceeded",
    )
}

/// One poll of the response body: the next chunk, the one terminal error, or
/// the end. Every poll counts as client progress, and an expired response ends
/// with an error, never a clean EOF.
async fn next_body_frame(mut guard: BodyGuard) -> Option<(std::io::Result<Bytes>, BodyGuard)> {
    // Terminal: the one timeout/read error was already emitted — later
    // polls are clean EOF, never a repeat of the error.
    if guard.finished {
        return None;
    }
    // The client polled us — that IS progress; reset the idle window
    // BEFORE the read so a slow disk read cannot be mistaken for a
    // stalled client.
    guard.progress.fetch_add(1, AtomicOrdering::AcqRel);
    // Arm the cancellation wakeup BEFORE checking the flag: a notify that
    // fires between the check and the select would otherwise be lost, and
    // this poll would sleep through the deadline it just missed. (The Arc
    // is cloned so the pinned future borrows a local, not `guard`.)
    let cancel = guard.cancel.clone();
    let notified = cancel.notify.notified();
    tokio::pin!(notified);
    // Expired → actively terminate the transport with an error. The payload
    // (file handle + disk-budget share) was already dropped atomically by
    // the timer.
    if guard.cancel.expired.load(AtomicOrdering::Acquire) {
        guard.finished = true;
        return Some((Err(body_timeout_error()), guard));
    }
    // TAKE the payload out of the slot (sync lock, never held across an
    // await), read one bounded chunk ASYNCHRONOUSLY with the payload owned
    // locally, then put it back — unless the deadline fired meanwhile, in
    // which case we honor it by dropping the payload here.
    let payload = guard.slot.lock().unwrap_or_else(|e| e.into_inner()).take();
    let Some(mut p) = payload else {
        // Slot empty: the timer took it (expired) or a previous poll drained it.
        if guard.cancel.expired.load(AtomicOrdering::Acquire) {
            guard.finished = true;
            return Some((Err(body_timeout_error()), guard));
        }
        return None;
    };
    #[cfg(test)]
    if let Some(gate) = guard.poll_gate.clone() {
        gate.acquire().await.expect("gate never closed").forget();
    }
    // Await the next chunk AGAINST the deadline notification: with the
    // payload checked out of the slot, the watchdog cannot reach it —
    // without this select, a poll parked here over a stalled read slept
    // through the configured deadline indefinitely.
    // Biased toward the CHANNEL: when a chunk (or the closure) and the
    // cancellation notification are ready together, the channel outcome
    // wins deterministically — a delivered chunk is still valid, and a
    // cancellation-closed channel is handled by the expired re-check
    // below rather than depending on which future the select happens to
    // pick.
    let received = tokio::select! {
        biased;
        r = p.chunks.recv() => r,
        _ = &mut notified => {
            // Deadline fired mid-read. Drop the RECEIVER (the reader task
            // stops at its next boundary; the SpoolHandle stays attached
            // to any blocking read still in flight and is released when
            // that read exits) and terminate the transport now.
            drop(p);
            guard.finished = true;
            return Some((Err(body_timeout_error()), guard));
        }
    };
    settle_received(guard, p, received)
}

/// What a poll answers once the channel produced a chunk, an error, or its end.
///
/// Re-check expiry immediately AFTER the select: the notification can
/// be lost when the watchdog fires between this poll's flag check and
/// the select arming its waiter, and the reader may then close the
/// channel on cancellation — without these checks that ordering
/// surfaced as a CLEAN EOF instead of the required transport error.
fn settle_received(
    mut guard: BodyGuard,
    p: Payload,
    received: Option<std::io::Result<Bytes>>,
) -> Option<(std::io::Result<Bytes>, BodyGuard)> {
    match received {
        Some(Ok(chunk)) => {
            if guard.cancel.expired.load(AtomicOrdering::Acquire) {
                // Deadline fired while we were reading: release everything
                // NOW (the timer found the slot empty) and terminate.
                drop(p);
                guard.finished = true;
                return Some((Err(body_timeout_error()), guard));
            }
            *guard.slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(p);
            Some((Ok(chunk), guard))
        }
        None => {
            drop(p);
            if guard.cancel.expired.load(AtomicOrdering::Acquire) {
                // The channel was closed BY CANCELLATION (the reader saw
                // the flag and exited) — this is the timeout, not a
                // completed body.
                guard.finished = true;
                return Some((Err(body_timeout_error()), guard));
            }
            None // producer finished → handle + budget already released
        }
        Some(Err(e)) => {
            drop(p); // read failed → stop and release everything
            guard.finished = true;
            Some((Err(e), guard))
        }
    }
}

/// RAII guard that aborts a `tokio::task::JoinHandle` — and, when paired
/// via [`AbortOnDrop::with_cancel`], trips a cooperative
/// [`CancellationToken`] — when the wrapper is dropped before the handle
/// resolves.
///
/// The `/analyze` handler wraps its `spawn_blocking` task in this guard so
/// that request cancellation paths — tower timeout elapsed, load-shed
/// rejection, client disconnect — actively signal the background task
/// instead of leaving it detached on the blocking pool.
///
/// Two-layer cancellation semantics:
/// - **Cooperative (preferred).** If the guard holds a `CancellationToken`,
///   drop sets its flag first. The analysis pipeline polls the flag at
///   safe boundaries (file walk, parse loop, metric passes) and returns
///   `Error::Cancelled` at its next check point, releasing backend
///   capacity even though the blocking thread is technically still
///   running the closure to the point where it notices.
/// - **Fallback `abort()`.** `spawn_blocking` tasks cannot be forcibly
///   interrupted once their closure has started on a blocking thread —
///   that is a hard tokio constraint. `abort()` still fires (cleaning up
///   not-yet-started tasks and detaching the handle from the runtime's
///   join path), so it remains the defensive outer layer.
struct AbortOnDrop<T> {
    handle: Option<tokio::task::JoinHandle<T>>,
    cancel: Option<CancellationToken>,
}

impl<T> AbortOnDrop<T> {
    /// Pair the `JoinHandle` with a `CancellationToken` so that dropping
    /// the guard trips the token before aborting the handle.
    fn with_cancel(handle: tokio::task::JoinHandle<T>, cancel: CancellationToken) -> Self {
        Self {
            handle: Some(handle),
            cancel: Some(cancel),
        }
    }
}

#[cfg(test)]
impl<T> AbortOnDrop<T> {
    /// Test-only: wrap a `JoinHandle` without a cooperative cancellation
    /// token. Used by tests that exercise the bare `abort()` behavior.
    fn new(handle: tokio::task::JoinHandle<T>) -> Self {
        Self {
            handle: Some(handle),
            cancel: None,
        }
    }
}

impl<T> Drop for AbortOnDrop<T> {
    /// Trip the cancellation token, then abort the task — each only if the task
    /// has not already resolved.
    fn drop(&mut self) {
        // Cooperative signal first — gives a running analysis a chance to
        // unwind gracefully before we abort the handle.
        if let Some(c) = self.cancel.take() {
            c.cancel();
        }
        if let Some(h) = self.handle.take() {
            h.abort();
        }
    }
}

impl<T: Send + 'static> std::future::Future for AbortOnDrop<T> {
    type Output = Result<T, tokio::task::JoinError>;
    /// Poll the task. Once it resolves, the handle and the token are released,
    /// so dropping the guard afterwards cancels nothing.
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let handle = match self.handle.as_mut() {
            Some(h) => h,
            None => return Poll::Pending,
        };
        match Pin::new(handle).poll(cx) {
            Poll::Ready(result) => {
                // Resolved successfully — no need to abort on drop.
                self.handle = None;
                // Also clear the cancel token so drop doesn't trip it for
                // an already-completed task.
                self.cancel = None;
                Poll::Ready(result)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

/// Resolve `MUUNDO_TS_STATEFLOW_STRATEGY` into the strategy every analysis runs.
///
/// Pure, so the refusal can be tested without an environment: `raw` is what the
/// variable holds, `None` when it is unset.
///
/// This used to be read INSIDE the request handler, once per request. A typo
/// therefore passed start-up, passed `/health`, and turned every authenticated
/// `/analyze` into a 500 — the one surface an operator does not exercise while
/// deploying. A value that decides how the server behaves is configuration, and
/// configuration is checked when the process starts or the process does not
/// start.
fn read_ts_stateflow_strategy(raw: Option<&str>) -> Result<TsStateflowStrategy, String> {
    TsStateflowStrategy::parse_opt(raw).map_err(|e| format!("MUUNDO_TS_STATEFLOW_STRATEGY: {e}"))
}

/// Read a `u64` safety-limit env var, or fail.
///
/// A MISSING var falls back to `default`. A PRESENT one that cannot be parsed,
/// or that is below `min`, is a deployment ERROR — not something to paper over
/// with the permissive default. Silently restoring the default there hid typos
/// (`MUUNDO_MAX_SERVER_BYTES=4GB`) and, worse, a `…=0` that a reader took to
/// mean "unlimited" while the code fell back to a small default, invalidating
/// every memory expectation built on top of it.
///
/// `min` is the smallest meaningful value; pass `0` for the rare setting that
/// genuinely accepts it. The error names the variable and the expected range.
fn read_u64_env(key: &str, default: u64, min: u64) -> Result<u64, String> {
    match std::env::var(key) {
        Err(_) => Ok(default), // unset (or non-UTF-8) → default
        Ok(raw) => {
            let v = raw.trim();
            let parsed: u64 = v.parse().map_err(|_| {
                format!("{key}={v:?} is not a valid unsigned integer (expected >= {min})")
            })?;
            if parsed < min {
                return Err(format!(
                    "{key}={parsed} is below the minimum {min}; a zero or too-small value \
                     would silently break the guarantees this limit enforces"
                ));
            }
            Ok(parsed)
        }
    }
}

/// `usize` counterpart of [`read_u64_env`], with the same fail-on-invalid policy.
fn read_usize_env(key: &str, default: usize, min: usize) -> Result<usize, String> {
    let v = read_u64_env(key, default as u64, min as u64)?;
    usize::try_from(v).map_err(|_| format!("{key}={v} overflows this platform's usize"))
}

/// Translate tower middleware errors on the `/analyze` guard chain into
/// structured JSON responses. Timeout → 408, load-shed saturation → 503,
/// everything else → 500.
async fn handle_analyze_guard_error(err: BoxError) -> (StatusCode, Json<ErrorResponse>) {
    if err.is::<tower::timeout::error::Elapsed>() {
        return (
            StatusCode::REQUEST_TIMEOUT,
            Json(ErrorResponse::refused(
                Refusal::AnalysisTimeout,
                "analysis timed out; increase MUUNDO_ANALYZE_TIMEOUT_SECS if this is expected",
            )),
        );
    }
    if err.is::<tower::load_shed::error::Overloaded>() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            // The same code the admission gates answer with: no capacity now,
            // retry later. Which gate turned the request away is the server's
            // business, not the caller's.
            Json(ErrorResponse::refused(
                Refusal::CapacityUnavailable,
                "analysis capacity exhausted; retry later or raise MUUNDO_ANALYZE_MAX_CONCURRENT",
            )),
        );
    }
    // THE CATCH-ALL OF A MIDDLEWARE CHAIN. Whatever ends up here was written
    // by a layer, and which layers are in the chain changes over time — so the
    // one thing that can be said about this string is that nobody here decides
    // what is in it. Fixed sentence, and the error to the log.
    tracing::error!(detail = %err, "the analysis guard chain failed");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(ErrorResponse::refused(
            Refusal::InternalError,
            "the request could not be served",
        )),
    )
}

/// Build an explicit CORS layer from `MUUNDO_CORS_ORIGINS`
/// (comma-separated list of allowed origins). If unset, CORS is effectively
/// closed — only same-origin requests are accepted.
fn build_cors_layer() -> CorsLayer {
    cors_layer_from(std::env::var("MUUNDO_CORS_ORIGINS").ok().as_deref())
}

/// The CORS layer for a given `MUUNDO_CORS_ORIGINS` value (`None` = unset).
/// Split from the env read so the `*` handling is testable without mutating the
/// process environment.
fn cors_layer_from(raw: Option<&str>) -> CorsLayer {
    let mut layer = CorsLayer::new()
        .allow_methods([Method::GET, Method::POST])
        .allow_headers([
            header::CONTENT_TYPE,
            header::HeaderName::from_static("x-api-key"),
        ]);

    if let Some(raw) = raw {
        // `*` is the wildcard, and `CorsLayer::allow_origin(vec![…])` PANICS if
        // a `*` value is in the list (tower-http rejects it as not a valid
        // single origin). A misconfiguration must not abort the process at
        // boot: read `*` as "any origin" deliberately. muundo never allows
        // credentials, so `*` here is the safe, spec-legal any-origin — not a
        // credentialed wildcard.
        let entries: Vec<&str> = raw
            .split(',')
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect();
        if entries.contains(&"*") {
            layer = layer.allow_origin(tower_http::cors::AllowOrigin::any());
        } else {
            let origins: Vec<HeaderValue> = entries
                .iter()
                .filter_map(|s| HeaderValue::from_str(s).ok())
                .collect();
            if !origins.is_empty() {
                layer = layer.allow_origin(origins);
            }
        }
    }
    layer
}

// ============================================================================
// Main
// ============================================================================

/// Assemble the router with its full middleware stack.
///
/// Extracted from `main` so route behaviour — above all the ORDER of the
/// `/analyze` guard stack — is testable without binding a socket.
fn build_app(
    state: Arc<AppState>,
    analyze_max_concurrent: usize,
    analyze_timeout_secs: u64,
    cors: CorsLayer,
) -> Router {
    // ServiceBuilder applies the FIRST layer outermost, so this stack runs:
    //   require_api_key → body limit → HandleError → load-shed → concurrency
    //   → timeout → handler (whose `Json` extractor only then reads the body).
    // Authentication ahead of the concurrency limit is the point: an anonymous
    // request must not occupy an analysis slot, nor have its body buffered and
    // deserialized, before being rejected.
    // ONE GUARD STACK, BUILT TWICE. `/analyze` and `/verify` cost the same —
    // the replay a verification runs IS an analysis — so they are admitted the
    // same way: the key first, then the body cap, then load-shedding, the
    // concurrency limit and the timeout. Only the body cap differs, because on
    // `/verify` the body carries the report.
    let guard = |body_limit: usize| {
        ServiceBuilder::new()
            .layer(middleware::from_fn_with_state(
                state.clone(),
                require_api_key,
            ))
            .layer(DefaultBodyLimit::max(body_limit))
            // HandleErrorLayer converts the guard stack's `BoxError` back into
            // a structured JSON response so clients see `application/json`
            // instead of axum's default plain-text 500 on timeout / overload.
            .layer(HandleErrorLayer::new(handle_analyze_guard_error))
            .load_shed()
            .concurrency_limit(analyze_max_concurrent)
            .timeout(Duration::from_secs(analyze_timeout_secs))
    };

    Router::new()
        .route("/health", get(health_handler))
        .route("/info", get(info_handler))
        .route(
            "/analyze",
            post(analyze_handler).layer(guard(MAX_ANALYZE_BODY_BYTES)),
        )
        .route(
            "/verify",
            post(verify_handler).layer(guard(MAX_VERIFY_BODY_BYTES)),
        )
        .route(
            "/snapshot",
            post(snapshot_handler).layer(guard(MAX_ANALYZE_BODY_BYTES)),
        )
        .route(
            "/query",
            post(query_handler).layer(guard(MAX_ANALYZE_BODY_BYTES)),
        )
        .route(
            "/architecture",
            post(architecture_handler).layer(guard(MAX_ARCHITECTURE_BODY_BYTES)),
        )
        // A panic in a handler future would otherwise drop the connection with
        // no response (and, on older axum, could take the worker with it). The
        // `/analyze` blocking thread already maps its own panics to a 500; this
        // is the async-side counterpart, so every panic becomes one clean JSON
        // 500 and the process keeps serving. It does NOT catch a stack overflow
        // — that is an abort, not a panic, which is why the parser guards exist.
        .layer(tower_http::catch_panic::CatchPanicLayer::custom(
            handle_service_panic,
        ))
        .layer(TraceLayer::new_for_http())
        .layer(cors)
        .with_state(state)
}

/// Turn a caught handler panic into the same JSON 500 every other refusal
/// uses. The panic payload is logged, never returned — it is written by
/// whatever panicked and may name internals.
fn handle_service_panic(err: Box<dyn std::any::Any + Send + 'static>) -> Response {
    let detail = err
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| err.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "non-string panic payload".to_string());
    tracing::error!(detail = %detail, "a request handler panicked");
    let body = Json(ErrorResponse::refused(
        Refusal::InternalError,
        "the request could not be served",
    ));
    (StatusCode::INTERNAL_SERVER_ERROR, body).into_response()
}

/// Filesystems where the analysis root can change under the walk, and where the
/// engine's traversal precondition therefore does not hold.
///
/// The engine proves the root is inside the boundary and proves it is the same
/// directory immediately before walking, but discovery traverses BY PATH — the
/// walker takes no directory handle — so a root replaced in that instant is
/// walked as its replacement. Every FILE is still re-checked before admission,
/// so nothing outside the boundary is ever read; what a replacement changes is
/// which files are offered. See `AnalyzeOptions::containment_root`.
///
/// On a local filesystem that instant is only reachable by something already on
/// the host. On a network or shared mount it is reachable by anyone who can
/// write to the export, which is a different proposition.
///
/// Magic numbers from `statfs(2)`.
#[cfg(target_os = "linux")]
const SHARED_FILESYSTEM_MAGIC: &[(i64, &str)] = &[
    (0x6969, "NFS"),
    (0xFF53_4D42, "CIFS/SMB"),
    (0xFE53_4D42, "SMB2"),
    (0x0187, "AutoFS"),
    (0x0128_4392, "9p"),
];

/// Filesystems positively known to be local, so a probe that lands on one is an
/// answer rather than an absence of one.
///
/// Everything NOT in either list is `Unknown` — not "local". The first version
/// of this treated an unclassified filesystem as safe, which meant every
/// filesystem nobody had thought about passed, and the one platform with no
/// probe at all (everything that is not Linux) passed silently while logging
/// that the precondition held.
///
/// **tmpfs is here, not in the shared list.** It was on that one for a draft,
/// which would have refused every deployment serving from `/tmp` — this
/// repository's devcontainer included. "Not a disk" is not "shared".
///
/// **FUSE is in neither.** Its magic covers sshfs and object-storage mounts,
/// which belong in the shared list, and a great many local filesystems, which
/// do not. It is therefore `Unknown`: the operator is asked, rather than
/// guessed at in either direction.
#[cfg(target_os = "linux")]
const LOCAL_FILESYSTEM_MAGIC: &[(i64, &str)] = &[
    (0xEF53, "ext2/3/4"),
    (0x5846_5342, "XFS"),
    (0x9123_683E, "btrfs"),
    (0x0102_1994, "tmpfs"),
    (0x2FC1_2FC1, "ZFS"),
    (0x4244, "HFS"),
    (0x6165_6773, "AUFS"),
    (0x794C_7630, "OverlayFS"),
];

/// What is known about the storage a path lives on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Storage {
    /// Positively identified as local to this host.
    Local(&'static str),
    /// Positively identified as reachable by another party.
    Shared(&'static str),
    /// Not classified: an unlisted filesystem, a probe that failed, or a
    /// platform with no probe. Treated as needing the operator's word — the
    /// one thing it must never be treated as is local.
    Unknown,
}

/// Classify the storage `path` lives on. Pure apart from the one `statfs` call,
/// so the policy above it is testable without a filesystem.
#[cfg(target_os = "linux")]
#[allow(
    unsafe_code,
    reason = "statfs(2) fills a caller-owned struct from a NUL-terminated path \
              this function owns. The struct is zeroed before the call, the \
              return value is checked, and it is only read on success — so no \
              uninitialised field is ever observed."
)]
pub(crate) fn classify_storage(path: &std::path::Path) -> Storage {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
        return Storage::Unknown;
    };
    let mut buf: libc::statfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statfs(c_path.as_ptr(), &mut buf) };
    if rc != 0 {
        return Storage::Unknown;
    }
    classify_magic(buf.f_type as i64)
}

/// The lookup, split out so it can be exercised without a real mount.
#[cfg(target_os = "linux")]
pub(crate) fn classify_magic(magic: i64) -> Storage {
    if let Some((_, name)) = SHARED_FILESYSTEM_MAGIC.iter().find(|(m, _)| *m == magic) {
        return Storage::Shared(name);
    }
    if let Some((_, name)) = LOCAL_FILESYSTEM_MAGIC.iter().find(|(m, _)| *m == magic) {
        return Storage::Local(name);
    }
    Storage::Unknown
}

/// No `statfs` magic numbers off Linux: every path is `Unknown`, which the
/// policy treats as needing the operator's word.
#[cfg(not(target_os = "linux"))]
pub(crate) fn classify_storage(_path: &std::path::Path) -> Storage {
    // `statfs` magic numbers are a Linux notion. Nothing is known here, and
    // "nothing is known" is not "it is fine".
    Storage::Unknown
}

/// Whether this deployment may serve from storage it cannot vouch for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SharedWorkspacePolicy {
    /// Only positively-local storage is served. The default.
    LocalOnly,
    /// The operator has accepted the traversal precondition for storage this
    /// server cannot vouch for.
    Allowed,
}

/// Read a switch, strictly: the ONE reading of every on/off `MUUNDO_*`
/// setting of the server.
///
/// Absent is off. So is any documented negative. A value that is neither is a
/// REFUSAL rather than a default, because `MUUNDO_ALLOW_SHARED_WORKSPACE=no`
/// silently meaning "yes" — which is what "set means allowed" did — is the
/// failure this parser exists to prevent; and `MUUNDO_BIND_ALL=on` silently
/// meaning "no" was the same failure the other way.
pub(crate) fn parse_switch(name: &str, raw: Option<&str>) -> Result<bool, String> {
    match raw.map(str::trim) {
        None | Some("") => Ok(false),
        Some(v) => match v.to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Ok(true),
            "0" | "false" | "no" | "off" => Ok(false),
            _ => Err(format!(
                "{name}={v:?} is not a value this understands. Use one of \
                 1/true/yes/on to turn it on, or 0/false/no/off (or leave it \
                 unset) to leave it off."
            )),
        },
    }
}

/// Read the shared-workspace override, strictly (see [`parse_switch`]).
pub(crate) fn parse_shared_workspace_override(
    raw: Option<&str>,
) -> Result<SharedWorkspacePolicy, String> {
    Ok(match parse_switch("MUUNDO_ALLOW_SHARED_WORKSPACE", raw)? {
        true => SharedWorkspacePolicy::Allowed,
        false => SharedWorkspacePolicy::LocalOnly,
    })
}

/// Whether `storage` may be served under `policy`, and why not when it may not.
///
/// Pure: the decision is separated from the probe so every branch is testable
/// without mounting anything.
pub(crate) fn refusal_for(storage: Storage, policy: SharedWorkspacePolicy) -> Option<String> {
    if policy == SharedWorkspacePolicy::Allowed {
        return None;
    }
    let what = match storage {
        Storage::Local(_) => return None,
        Storage::Shared(kind) => format!("is on a {kind} filesystem"),
        Storage::Unknown => {
            "is on storage this server could not classify (an unlisted filesystem, \
             a probe that failed, or a platform with no probe)"
                .to_string()
        }
    };
    Some(format!(
        "the analysis root {what}. Discovery walks by path, so a root replaced \
         during a walk is walked as its replacement — every file is still \
         re-checked against the boundary before it is read, but which files are \
         OFFERED is not under this server's control there. Serve from local \
         storage, or set MUUNDO_ALLOW_SHARED_WORKSPACE=1 to accept that."
    ))
}

/// The shared-workspace policy this deployment runs under, or a refusal to
/// start when the workspace base itself sits on storage the policy does not
/// accept. Logs what kind of storage the base is on.
fn resolve_shared_workspace_policy(
    workspace_base: &std::path::Path,
) -> Result<SharedWorkspacePolicy, Box<dyn std::error::Error>> {
    // The engine's traversal precondition, enforced at start-up rather than
    // discovered per request: the root must not change under the walk, and on a
    // shared mount anyone with write access to the export can change it.
    //
    // Refused by default and overridable, because "this export is mine alone"
    // is a fact only the operator has. The override says what is being accepted,
    // so it cannot be set by someone who has not read what it costs.
    // The engine's traversal precondition, resolved once at start-up and
    // carried on the state so every request is judged by the same rule.
    //
    // A malformed override is a refusal to start, not a default: an operator
    // who wrote `MUUNDO_ALLOW_SHARED_WORKSPACE=no` and got "allowed" — which is
    // what "set means allowed" did — would have been told nothing.
    let shared_workspace_policy = parse_shared_workspace_override(
        std::env::var("MUUNDO_ALLOW_SHARED_WORKSPACE")
            .ok()
            .as_deref(),
    )
    .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;

    let base_storage = classify_storage(workspace_base);
    if let Some(reason) = refusal_for(base_storage, shared_workspace_policy) {
        return Err(format!("MUUNDO_WORKSPACE_BASE: {reason}").into());
    }
    match base_storage {
        Storage::Local(kind) => tracing::info!(
            "workspace base is on {kind}: local storage, so the engine's traversal \
             precondition (the root does not change during a walk) holds as far as \
             this server can establish it",
        ),
        other => tracing::warn!(
            "workspace base storage is {:?} and MUUNDO_ALLOW_SHARED_WORKSPACE accepts \
             it: a root replaced mid-walk changes which files are offered. Every file \
             is still re-checked against the boundary before it is read.",
            other,
        ),
    }
    Ok(shared_workspace_policy)
}

/// `MUUNDO_MAX_ENCODED_REPORT_BYTES`, lowered to the spool capacity when it
/// exceeds it, with a warning saying why.
fn encoded_report_cap_from_env(spool_capacity: u64) -> Result<u64, String> {
    let configured = read_u64_env(
        "MUUNDO_MAX_ENCODED_REPORT_BYTES",
        DEFAULT_MAX_ENCODED_REPORT_BYTES,
        1,
    )?;
    let (effective, clamp_reason) = resolve_encoded_report_cap(configured, spool_capacity);
    if let Some(reason) = clamp_reason {
        tracing::warn!("{}", reason);
    }
    Ok(effective)
}

/// The address to listen on: `PORT` (default 8080), on loopback unless
/// `MUUNDO_BIND_ALL` opens every interface.
fn bind_address(bind_all: bool) -> SocketAddr {
    let port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(8080);

    // Default to loopback; external binding is opt-in via MUUNDO_BIND_ALL.
    let bind_ip: IpAddr = if bind_all {
        IpAddr::V4(Ipv4Addr::UNSPECIFIED)
    } else {
        IpAddr::V4(Ipv4Addr::LOCALHOST)
    };
    SocketAddr::from((bind_ip, port))
}

/// Start the analysis server: resolve every `MUUNDO_*` setting, refuse to start
/// on one that is invalid, then serve until the listener fails.
#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Configure tracing
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    // Refuse to open every interface without a workspace base. `MUUNDO_BIND_ALL`
    // makes `root` reachable from the network; with no `MUUNDO_WORKSPACE_BASE`
    // the base is the process's working directory, so `root` is then ANY path
    // the server's uid can read. The pairing is documented as the thing to set
    // before exposing the server (docs/REFERENCE.md); this makes forgetting it
    // a refusal at start-up, not a live exposure.
    let bind_all = parse_switch(
        "MUUNDO_BIND_ALL",
        std::env::var("MUUNDO_BIND_ALL").ok().as_deref(),
    )?;
    let workspace_base_set = std::env::var_os("MUUNDO_WORKSPACE_BASE").is_some();
    if bind_all && !workspace_base_set {
        return Err(
            "MUUNDO_BIND_ALL is set but MUUNDO_WORKSPACE_BASE is not: refusing to \
             expose every path this process can read. Set MUUNDO_WORKSPACE_BASE to the \
             directory to serve before binding all interfaces."
                .into(),
        );
    }
    if bind_all {
        tracing::warn!(
            "MUUNDO_BIND_ALL binds every interface in cleartext: terminate TLS at a reverse \
             proxy and do not expose this port directly on an untrusted network."
        );
    }

    // Workspace base: /analyze may only read paths inside this directory.
    let workspace_base_raw =
        std::env::var("MUUNDO_WORKSPACE_BASE").unwrap_or_else(|_| ".".to_string());
    let workspace_base = PathBuf::from(&workspace_base_raw).canonicalize().map_err(
        |e| -> Box<dyn std::error::Error> {
            format!(
                "MUUNDO_WORKSPACE_BASE '{}' cannot be resolved: {}",
                workspace_base_raw, e
            )
            .into()
        },
    )?;
    let workspace_base_spellings = base_spellings(&workspace_base, Path::new(&workspace_base_raw));

    let shared_workspace_policy = resolve_shared_workspace_policy(&workspace_base)?;

    // API key: required to serve /analyze.
    let api_key = sanitize_api_key(std::env::var("MUUNDO_API_KEY").ok());
    if api_key.is_none() {
        tracing::warn!(
            "MUUNDO_API_KEY is not set — /analyze will reject all requests until configured"
        );
    }

    let max_file_size = read_u64_env(
        "MUUNDO_MAX_FILE_SIZE",
        muundo_core::DEFAULT_MAX_FILE_SIZE,
        1,
    )?;
    let max_file_count = read_usize_env(
        "MUUNDO_MAX_FILE_COUNT",
        muundo_core::DEFAULT_MAX_FILE_COUNT,
        1,
    )?;
    let max_call_text_bytes = read_u64_env(
        "MUUNDO_MAX_CALL_TEXT_BYTES",
        muundo_core::DEFAULT_MAX_CALL_TEXT_BYTES,
        1,
    )?;

    let analyze_max_concurrent = read_usize_env(
        "MUUNDO_ANALYZE_MAX_CONCURRENT",
        DEFAULT_ANALYZE_MAX_CONCURRENT,
        1,
    )?;

    // Weighted memory admission (see `AppState::analyze_memory_permits`). The
    // configured per-request source cap (`MUUNDO_MAX_TOTAL_BYTES`, default the
    // core 512 MiB) is REDUCED to whatever keeps `analyze_max_concurrent`
    // worst-case analyses within the global budget: with ~150× amplification a
    // single 512 MiB source input would retain ~80 GiB, so admitting several
    // concurrently exhausts host memory. `safe_total_bytes` makes the count cap
    // and the memory budget mutually consistent — N concurrent worst-case
    // analyses fit `MUUNDO_MAX_SERVER_BYTES` exactly.
    let server_mem_budget = read_u64_env("MUUNDO_MAX_SERVER_BYTES", DEFAULT_MAX_SERVER_BYTES, MIB)?;
    let rss_amplification = read_u64_env("MUUNDO_RSS_AMPLIFICATION", DEFAULT_RSS_AMPLIFICATION, 1)?;
    let configured_total = read_u64_env(
        "MUUNDO_MAX_TOTAL_BYTES",
        muundo_core::DEFAULT_MAX_TOTAL_BYTES,
        1,
    )?;

    // Resolve the spool budget BEFORE memory admission: on a memory-backed
    // TMPDIR the spool competes with analysis for the same RAM, so we subtract
    // the resolved spool from the analysis budget to keep the two within one
    // combined ceiling (MUUNDO_MAX_SERVER_BYTES). The DEFAULT spool is a
    // fraction of the server budget (not a fixed constant), and the configured
    // value is clamped against the temp filesystem's real capacity.
    let temp_capacity = probe_temp_capacity(&std::env::temp_dir());
    let configured_spool = read_u64_env(
        "MUUNDO_MAX_SPOOL_BYTES",
        default_spool_budget(server_mem_budget),
        1,
    )?;
    let (spool_capacity, spool_clamp_reason) =
        resolve_spool_budget(configured_spool, server_mem_budget, temp_capacity);

    // The read buffers of in-flight responses. Resolved here because the
    // analysis budget is what is LEFT after them: streaming is not bounded by
    // the analysis semaphore, so buffers the budget does not know about are
    // memory the process uses beyond what it advertises.
    let Some((buffer_capacity, buffer_clamp_reason)) = resolve_buffer_budget(
        server_mem_budget,
        analyze_max_concurrent,
        BODY_CHUNK_BYTES,
        READ_BATCH_CHUNKS,
    ) else {
        eprintln!(
            "FATAL: MUUNDO_MAX_SERVER_BYTES ({server_mem_budget}) cannot cover the read \
             buffers of even ONE streaming response ({} bytes). Raise \
             MUUNDO_MAX_SERVER_BYTES.",
            BufferPermit::floor(BODY_CHUNK_BYTES),
        );
        std::process::exit(1);
    };
    if let Some(reason) = &buffer_clamp_reason {
        tracing::warn!("{}", reason);
    }
    if let Some(reason) = &spool_clamp_reason {
        tracing::warn!(
            "reducing MUUNDO_MAX_SPOOL_BYTES {} -> {}: {}",
            configured_spool,
            spool_capacity,
            reason,
        );
    }

    // Unless the temp storage is PROVEN to be real disk, carve the spool out of
    // the analysis budget so worst-case analysis RAM + live spool RAM ≤
    // MUUNDO_MAX_SERVER_BYTES. Unknown backing (probe failed) is treated like
    // tmpfs — reserving is the conservative choice; assuming disk would let the
    // process exceed its budget on exactly the hosts we cannot measure.
    //
    // The subtraction is CHECKED, not floored: if the spool leaves no usable
    // analysis budget the configuration is unsatisfiable, and starting anyway
    // (with a token 1 MiB of analysis memory) would accept requests it can never
    // admit. Fail fast with an actionable message instead.
    let analysis_mem_budget = {
        let resolved = resolve_analysis_budget(
            server_mem_budget,
            spool_capacity,
            buffer_capacity,
            temp_capacity,
        );
        let Some(reduced) = resolved else {
            eprintln!(
                "FATAL: MUUNDO_MAX_SPOOL_BYTES ({spool_capacity}) plus the streaming-buffer \
                 budget ({buffer_capacity}) leaves no usable analysis memory within \
                 MUUNDO_MAX_SERVER_BYTES ({server_mem_budget}). The temp dir is \
                 {} , so spooled bytes count against the SAME process budget as analysis. \
                 Lower MUUNDO_MAX_SPOOL_BYTES, raise MUUNDO_MAX_SERVER_BYTES, or point TMPDIR \
                 at real disk.",
                match temp_capacity.map(|t| t.backing) {
                    Some(TempBacking::Memory) => "memory-backed (tmpfs)",
                    Some(TempBacking::Unknown) =>
                        "of an unidentifiable filesystem type (assumed RAM)",
                    Some(TempBacking::Disk) => "disk-backed",
                    None => "unprobeable (assumed RAM)",
                },
            );
            std::process::exit(1);
        };
        // MUTATION NOTE: this branch only chooses whether an advisory line is
        // logged; it changes no value and no refusal. The predicate itself is
        // tested (`spool_storage_proven_disk`), and `main` cannot be called
        // from a test, so mutants here survive by construction.
        if !spool_storage_proven_disk(temp_capacity) {
            tracing::info!(
                "temp storage is not proven disk-backed: reserving {} bytes of \
                 MUUNDO_MAX_SERVER_BYTES ({}) for spool, leaving {} for analysis memory \
                 admission (analysis + spool ≤ budget)",
                spool_capacity,
                server_mem_budget,
                reduced,
            );
        }
        reduced
    };

    let (max_total_bytes, budget_units, request_memory_weight) = plan_http_admission(
        analysis_mem_budget,
        rss_amplification,
        analyze_max_concurrent,
        configured_total,
    )?;
    // MUTATION NOTE: advisory only, same as above — the reduction has already
    // been decided by `resolve_memory_admission`, which is tested; this
    // comparison decides nothing but whether to warn about it.
    if max_total_bytes < configured_total {
        tracing::warn!(
            "reducing per-request max_total_bytes {} -> {} to keep {} concurrent analyses within \
             the analysis memory budget={} (MUUNDO_MAX_SERVER_BYTES={}, minus spool on a \
             memory-backed temp dir) at ~{}x RSS amplification; raise MUUNDO_MAX_SERVER_BYTES \
             (or MUUNDO_RSS_AMPLIFICATION if your corpus is measured to amplify less) to admit larger inputs",
            configured_total, max_total_bytes, analyze_max_concurrent, analysis_mem_budget,
            server_mem_budget, rss_amplification,
        );
    }

    tracing::info!(
        "analyzer limits: max_file_size={} max_total_bytes={} max_file_count={} \
         max_call_text_bytes={} | memory admission: \
         server_budget={} amplification={}x weight/req={} MiB budget_units={}",
        max_file_size,
        max_total_bytes,
        max_file_count,
        max_call_text_bytes,
        server_mem_budget,
        rss_amplification,
        request_memory_weight,
        budget_units,
    );

    let body_idle_timeout = Duration::from_secs(read_u64_env(
        "MUUNDO_ANALYZE_BODY_IDLE_TIMEOUT_SECS",
        DEFAULT_ANALYZE_BODY_IDLE_TIMEOUT_SECS,
        1,
    )?);
    let body_hard_timeout = Duration::from_secs(read_u64_env(
        "MUUNDO_ANALYZE_BODY_TIMEOUT_SECS",
        DEFAULT_ANALYZE_BODY_TIMEOUT_SECS,
        1,
    )?);

    // Before the listener: a server that cannot serve an analysis must not
    // accept a connection and answer 500 to each one.
    let ts_stateflow_strategy = read_ts_stateflow_strategy(
        std::env::var("MUUNDO_TS_STATEFLOW_STRATEGY")
            .ok()
            .as_deref(),
    )?;
    tracing::info!(
        "typescript state-flow strategy: {}",
        ts_stateflow_strategy.name()
    );

    // Resolved ONCE, here, like every other setting this server reads.
    let snapshot_store = std::env::var_os("MUUNDO_SNAPSHOT_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(muundo_core::store::Store::default_dir);
    tracing::info!(store = %snapshot_store.display(), "snapshot store");
    let state = Arc::new(AppState {
        snapshot_store,
        version: env!("CARGO_PKG_VERSION").to_string(),
        workspace_base,
        workspace_base_spellings,
        api_key,
        shared_workspace_policy,
        #[cfg(test)]
        handler_entries: Arc::new(AtomicU64::new(0)),
        ts_stateflow_strategy,
        max_file_size,
        max_total_bytes,
        max_file_count,
        max_call_text_bytes,
        analyze_permits: Arc::new(tokio::sync::Semaphore::new(analyze_max_concurrent)),
        analyze_memory_permits: Arc::new(tokio::sync::Semaphore::new(budget_units as usize)),
        memory_budget_units: budget_units,
        #[cfg(test)]
        report_decodes: Arc::new(AtomicU64::new(0)),
        #[cfg(test)]
        verify_hold: None,
        #[cfg(test)]
        analyze_hold: None,
        index_budget_bytes: index_cap(max_total_bytes, budget_units),
        index_memory_weight: index_weight(max_total_bytes, budget_units),
        request_memory_weight,
        body_idle_timeout,
        body_hard_timeout,
        max_encoded_report_bytes: encoded_report_cap_from_env(spool_capacity)?,
        spool_budget: {
            tracing::info!(
                "spool admission: aggregate temporary-disk budget for concurrent \
                 responses = {} bytes (MUUNDO_MAX_SPOOL_BYTES, resolved against server budget \
                 and temp-fs capacity)",
                spool_capacity,
            );
            ByteBudget::new(spool_capacity)
        },
        buffer_budget: {
            tracing::info!(
                "streaming-buffer admission: aggregate read-buffer budget for concurrent \
                 response bodies = {} bytes ({} per reader at concurrency {}), carved out of \
                 MUUNDO_MAX_SERVER_BYTES ({}) — analysis + buffers + spool stay within it",
                buffer_capacity,
                BufferPermit::floor(BODY_CHUNK_BYTES)
                    + (BODY_CHUNK_BYTES * READ_BATCH_CHUNKS) as u64,
                analyze_max_concurrent,
                server_mem_budget,
            );
            ByteBudget::new(buffer_capacity)
        },
    });

    // Explicit CORS: only allow origins configured via MUUNDO_CORS_ORIGINS
    // (comma-separated). Defaults to no cross-origin access.
    let cors = build_cors_layer();

    // /analyze-only guardrails: a single long-running analysis could starve
    // the runtime or exhaust memory under parallel expensive requests. Apply
    // a timeout + concurrency cap + load-shed layer around that route only
    // — /health and /info stay lightweight and are unaffected by the cap.
    let analyze_timeout_secs = read_u64_env(
        "MUUNDO_ANALYZE_TIMEOUT_SECS",
        DEFAULT_ANALYZE_TIMEOUT_SECS,
        1,
    )?;
    tracing::info!(
        "/analyze guardrails: max_concurrent={} timeout_secs={}",
        analyze_max_concurrent,
        analyze_timeout_secs,
    );
    let app = build_app(state, analyze_max_concurrent, analyze_timeout_secs, cors);

    let addr = bind_address(bind_all);
    tracing::info!("Muundo analysis server listening on {}", addr);

    let listener = tokio::net::TcpListener::bind(addr).await?;
    serve(listener, app).await
}

/// How long a connection has to finish sending its request headers. Without a
/// bound, `axum::serve` leaves hyper's header read open forever (its 30 s
/// default needs a timer that `axum::serve` never installs), so an
/// unauthenticated client can hold a task and a descriptor by sending one byte
/// and stopping — the classic slowloris. Fixed, not tunable: it is a safety
/// floor, not a knob.
const HEADER_READ_TIMEOUT_SECS: u64 = 15;

/// Ceiling on concurrent connections, so the same slow-client trick cannot
/// exhaust descriptors even below the header timeout. Generous: real request
/// throughput is bounded by `MUUNDO_ANALYZE_MAX_CONCURRENT` and load-shedding,
/// long before this. A connection beyond the cap is dropped, not queued.
const MAX_INFLIGHT_CONNECTIONS: usize = 1024;

/// Serve `app` on `listener`, driving hyper directly so the header-read timeout
/// and the connection cap are actually applied — the two things `axum::serve`
/// does not give us.
async fn serve(
    listener: tokio::net::TcpListener,
    app: Router,
) -> Result<(), Box<dyn std::error::Error>> {
    use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
    use hyper_util::server::conn::auto::Builder as ConnBuilder;
    use hyper_util::service::TowerToHyperService;

    let mut builder = ConnBuilder::new(TokioExecutor::new());
    builder
        .http1()
        .timer(TokioTimer::new())
        .header_read_timeout(Duration::from_secs(HEADER_READ_TIMEOUT_SECS));
    let builder = Arc::new(builder);
    let conn_limit = Arc::new(tokio::sync::Semaphore::new(MAX_INFLIGHT_CONNECTIONS));

    loop {
        let (stream, _peer) = match listener.accept().await {
            Ok(pair) => pair,
            // A per-connection accept error (a fd limit, a reset) must not kill
            // the loop: log and keep serving.
            Err(e) => {
                tracing::warn!(detail = %e, "accept failed");
                continue;
            }
        };
        // At the cap the new connection is dropped immediately — a bounded,
        // honest refusal rather than an unbounded backlog.
        let Ok(permit) = conn_limit.clone().try_acquire_owned() else {
            tracing::warn!("connection cap reached; dropping a new connection");
            continue;
        };
        let io = TokioIo::new(stream);
        let service = TowerToHyperService::new(app.clone());
        let builder = builder.clone();
        tokio::spawn(async move {
            let _permit = permit;
            if let Err(e) = builder.serve_connection_with_upgrades(io, service).await {
                tracing::debug!(detail = %e, "connection closed");
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use muundo_core::analyze_with_cancel;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    /// `InvalidApiKey` -> `invalid_api_key`.
    fn snake_case(name: &str) -> String {
        let mut out = String::new();
        for (i, c) in name.chars().enumerate() {
            if c.is_ascii_uppercase() && i > 0 {
                out.push('_');
            }
            out.push(c.to_ascii_lowercase());
        }
        out
    }

    #[test]
    fn every_refusal_reads_its_own_row_of_the_code_table() {
        // `Refusal::code` indexes `REFUSAL_CODES` by the variant's position. The
        // array's length stops the build when a variant has no row, but two
        // rows out of order would still compile and send one refusal's code
        // for another. Every code is its variant's name in snake_case, so the
        // names check the order.
        for &refusal in Refusal::all() {
            assert_eq!(
                refusal.code(),
                snake_case(&format!("{refusal:?}")),
                "{refusal:?}"
            );
        }
    }

    /// The HTTP surface serves the report the engine made, options included.
    ///
    /// A gateway that hands a filtered report to a caller who cannot see the
    /// request has handed them a document that looks like a full analysis. The
    /// configuration block is what makes the two tell apart, and it has to
    /// survive the serialization the handler does — not just exist in memory.
    #[tokio::test]
    async fn the_served_report_carries_the_options_it_ran_with() {
        let dir = std::env::temp_dir().join(format!("muundo-server-config-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.py"), "def f():\n    return 1\n").unwrap();

        // The shape the handler builds: a containment root is always supplied
        // over HTTP, and the plan is always full.
        let options = AnalyzeOptions {
            root: dir.clone(),
            languages: vec!["python".to_string()],
            include_call_graph: false,
            ts_stateflow_strategy: TsStateflowStrategy::Inversion,
            containment_root: Some(dir.clone()),
            plan: AnalysisPlan::Full,
            ..AnalyzeOptions::default()
        };
        let report = tokio::task::spawn_blocking(move || {
            analyze_with_cancel(&options, &CancellationToken::new())
        })
        .await
        .unwrap()
        .expect("analysis succeeds");

        let wire = serde_json::to_value(&report).expect("serializes");
        let config = &wire["analyzer_provenance"]["configuration"];
        assert_eq!(
            config["languages"],
            serde_json::json!(["python"]),
            "{config}"
        );
        assert_eq!(config["ts_stateflow_strategy"], "inversion", "{config}");
        assert_eq!(config["include_call_graph"], false, "{config}");
        assert_eq!(config["plan"], "full", "{config}");
        assert_eq!(
            config["containment_root_supplied"], true,
            "the handler always sets one: {config}",
        );
        // The sandbox base is a server-side path and must not be published.
        assert!(
            !serde_json::to_string(&wire)
                .unwrap()
                .contains(&dir.display().to_string()),
            "the server's workspace path must not reach the client",
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- /analyze authentication ordering -------------------------------
    //
    // These build the REAL router (`build_app`), so they exercise the actual
    // middleware order rather than a re-creation of it.

    // ---- Safety-limit env parsing ---------------------------------------
    //
    // A present-but-invalid value must FAIL, never silently restore the
    // permissive default. Uses a unique key per case so tests never race on the
    // shared process environment.

    fn with_env<T>(key: &str, val: Option<&str>, f: impl FnOnce() -> T) -> T {
        match val {
            Some(v) => std::env::set_var(key, v),
            None => std::env::remove_var(key),
        }
        let out = f();
        std::env::remove_var(key);
        out
    }

    #[test]
    fn read_u64_env_rejects_malformed_present_values() {
        let k = "MUUNDO_TEST_U64_MALFORMED";
        for bad in ["4GB", "abc", "1.5", "-1", "0x10", ""] {
            let err = with_env(k, Some(bad), || read_u64_env(k, 100, 1)).unwrap_err();
            assert!(err.contains(k), "the error must name the variable: {err}");
        }
    }

    /// A typo in the strategy stops the process, and does so before anything
    /// is served.
    ///
    /// Read per request, an invalid value passed start-up AND `/health` —
    /// which is what a deploy checks — and then failed every authenticated
    /// `/analyze` with a 500. The server looked healthy and analysed nothing.
    #[test]
    fn an_invalid_stateflow_strategy_is_refused_at_configuration_time() {
        let err = read_ts_stateflow_strategy(Some("inverison")).unwrap_err();
        assert!(
            err.contains("MUUNDO_TS_STATEFLOW_STRATEGY"),
            "the error must name the variable an operator has to fix: {err}"
        );
    }

    /// And `main` resolves it BEFORE the listener exists.
    ///
    /// The refusal is only worth anything if it happens first: this pins the
    /// order in the source, since `main` binds a port and cannot be called from
    /// a test. `?` on the resolver sits above the `TcpListener::bind` line, so
    /// an invalid value returns from `main` with nothing listening.
    #[test]
    fn the_strategy_is_resolved_before_the_listener_is_bound() {
        let source = include_str!("main.rs");
        // Anchored on things rustfmt cannot move: an identifier followed by its
        // opening parenthesis, and a path. An earlier version searched for
        // `read_ts_stateflow_strategy(std::env::var(` and broke the moment
        // rustfmt wrapped that call over four lines — a test that fails on
        // formatting says nothing about the order it is meant to guard.
        let main_at = source.find("async fn main(").expect("this file has a main");
        let body = &source[main_at..];
        let resolved = body
            .find("read_ts_stateflow_strategy(")
            .expect("main resolves the strategy");
        let bound = body
            .find("TcpListener::bind")
            .expect("main binds a listener");
        assert!(
            resolved < bound,
            "the strategy must be resolved before the listener is bound",
        );
    }

    /// A root replaced by a link out of the workspace base is refused, and
    /// nothing outside it is read.
    ///
    /// `root` is created as an ordinary directory and then swapped for a
    /// symlink pointing outside the base the server authorises against — the
    /// shape a rename or a link swap produces between the moment a path is
    /// checked and the moment it is walked. The refusal must be an
    /// authorisation answer (403), and no file behind the link may appear in
    /// the response.
    ///
    /// **The swap here happens before the request**, which is what this crate
    /// can stage: the engine's swap seams are `#[cfg(test)]` inside
    /// `muundo-core` and reach no other crate. Staging them from here would
    /// mean shipping a "replace the analysis root" hook in the library's
    /// public surface, which costs more than the coverage is worth. The two
    /// moments INSIDE the engine — after the containment decision and after the
    /// identity re-check — are staged deterministically by
    /// `a_root_swapped_inside_the_engine_window_analyses_nothing_outside` in
    /// `core/src/analyzer.rs`. What this test adds is the answer a CLIENT
    /// receives.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_root_replaced_after_authorisation_is_refused_by_the_engine() {
        use std::fs;
        use std::os::unix::fs::symlink;

        let workspace = std::env::temp_dir().canonicalize().unwrap();
        let base = workspace.join(format!(
            "muundo-swaproot-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = fs::remove_dir_all(&base);
        // `outside` must be genuinely outside the workspace base, which for the
        // test app is the temp directory — so it goes under the crate's own
        // `target/`, which is gitignored and disposable. Putting it in the temp
        // directory made an earlier version of this test assert nothing: the
        // swap target was authorised, and the analysis of it was correct.
        let outside = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!(
                "muundo-swaptarget-{}-{}",
                std::process::id(),
                line!()
            ));
        let _ = fs::remove_dir_all(&outside);
        fs::create_dir_all(&base).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(
            outside.join("secret.py"),
            "def outside_secret():\n    return 1\n",
        )
        .unwrap();

        let root = base.join("proj");
        fs::create_dir_all(&root).unwrap();
        fs::write(
            root.join("api.py"),
            "def handle_request(b):\n    return b\n",
        )
        .unwrap();

        // Authorised as itself, then replaced by a link to somewhere else —
        // the swap the handler's earlier check cannot see.
        fs::remove_dir_all(&root).unwrap();
        symlink(&outside, &root).unwrap();

        let body: &'static str =
            Box::leak(format!(r#"{{"root":{:?}}}"#, root.to_string_lossy()).into_boxed_str());
        let (status, response) =
            post_analyze_full(test_app(Some("secret")), Some("secret"), body).await;

        assert!(
            !response.contains("outside_secret"),
            "a swapped root must not be analysed: {status} {response}",
        );
        assert!(
            !response.contains(&outside.to_string_lossy().into_owned()),
            "no absolute path may reach the response: {response}",
        );
        assert_eq!(
            status,
            axum::http::StatusCode::FORBIDDEN,
            "the refusal is an authorisation decision, not a server fault: {response}",
        );

        let _ = fs::remove_dir_all(&base);
        let _ = fs::remove_dir_all(&outside);
    }

    /// The published reference must name this variable and the same values the
    /// parser accepts.
    ///
    /// A security-sensitive switch documented nowhere is one an operator cannot
    /// use correctly — and on a platform with no storage probe, the server does
    /// not start without it, so a reader who cannot find it is stuck. This
    /// fails the build when the parser and the reference drift apart.
    #[test]
    fn every_switch_of_the_server_reads_the_same_words() {
        for on in ["1", "true", "YES", " on "] {
            assert_eq!(
                parse_switch("MUUNDO_BIND_ALL", Some(on)),
                Ok(true),
                "{on:?}"
            );
        }
        for off in ["0", "false", "No", "off", ""] {
            assert_eq!(
                parse_switch("MUUNDO_BIND_ALL", Some(off)),
                Ok(false),
                "{off:?}"
            );
        }
        assert_eq!(parse_switch("MUUNDO_BIND_ALL", None), Ok(false));
        // `on` used to leave the server on loopback without a word; a value
        // that is neither is now a refusal to start, naming the setting.
        let refused = parse_switch("MUUNDO_BIND_ALL", Some("maybe")).expect_err("refused");
        assert!(
            refused.contains("MUUNDO_BIND_ALL") && refused.contains("maybe"),
            "{refused}"
        );
    }

    #[test]
    fn the_reference_documents_the_shared_workspace_override() {
        let reference = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../docs/REFERENCE.md"),
        )
        .expect("the published reference is beside this crate");

        // Flattened: a phrase that wraps across two lines is one phrase to a
        // reader and two to a naive `contains`. Matching line-shaped text is
        // how a guard comes to find nothing and pass.
        let flat = reference.split_whitespace().collect::<Vec<_>>().join(" ");

        assert!(
            flat.contains("MUUNDO_ALLOW_SHARED_WORKSPACE"),
            "the reference does not name the variable at all",
        );

        // Every value the parser accepts has to appear, and be documented on
        // the side it actually lands on.
        for affirmative in ["1", "true", "yes", "on"] {
            assert_eq!(
                parse_shared_workspace_override(Some(affirmative)),
                Ok(SharedWorkspacePolicy::Allowed),
                "the test's own list drifted from the parser",
            );
            assert!(
                flat.contains(&format!("`{affirmative}`")),
                "the reference does not list the accepted value {affirmative:?}",
            );
        }
        for negative in ["0", "false", "no", "off"] {
            assert_eq!(
                parse_shared_workspace_override(Some(negative)),
                Ok(SharedWorkspacePolicy::LocalOnly),
                "the test's own list drifted from the parser",
            );
            assert!(
                flat.contains(&format!("`{negative}`")),
                "the reference does not list the refusing value {negative:?}",
            );
        }

        // And the three behaviours an operator has to know before setting it.
        for (what, needle) in [
            (
                "that a malformed value stops the server",
                "stops the server",
            ),
            ("that unclassified storage is refused", "could not classify"),
            (
                "that it does not weaken per-file containment",
                "not** weaken per-file containment",
            ),
        ] {
            assert!(flat.contains(needle), "the reference does not say {what}",);
        }
    }

    /// The override is read strictly, and every branch is named.
    ///
    /// It used to be "set means allowed", so `MUUNDO_ALLOW_SHARED_WORKSPACE=no`
    /// meant yes and a typo meant yes. A value this does not understand is now
    /// a refusal to start rather than a guess in either direction.
    #[test]
    fn the_shared_workspace_override_accepts_only_what_it_documents() {
        use SharedWorkspacePolicy::*;

        for (raw, expected) in [
            (None, LocalOnly),
            (Some(""), LocalOnly),
            (Some("   "), LocalOnly),
            (Some("1"), Allowed),
            (Some("true"), Allowed),
            (Some("TRUE"), Allowed),
            (Some("yes"), Allowed),
            (Some("on"), Allowed),
            (Some("0"), LocalOnly),
            (Some("false"), LocalOnly),
            (Some("no"), LocalOnly),
            (Some("off"), LocalOnly),
        ] {
            assert_eq!(
                parse_shared_workspace_override(raw),
                Ok(expected),
                "{raw:?}",
            );
        }

        for bad in ["maybe", "2", "y", "sure", "-1", "allowed"] {
            let err = parse_shared_workspace_override(Some(bad))
                .expect_err("a value it does not understand must refuse");
            assert!(
                err.contains("MUUNDO_ALLOW_SHARED_WORKSPACE") && err.contains(bad),
                "the refusal must name the variable and the value: {err}",
            );
        }
    }

    /// What each classification means under each policy.
    ///
    /// Injected rather than probed, so every branch is covered without mounting
    /// anything — including the one no test machine can produce on demand.
    #[test]
    fn the_policy_refuses_what_it_cannot_vouch_for() {
        use SharedWorkspacePolicy::*;

        // Local storage is served under either policy.
        assert!(refusal_for(Storage::Local("ext2/3/4"), LocalOnly).is_none());
        assert!(refusal_for(Storage::Local("tmpfs"), Allowed).is_none());

        // Shared storage is refused by default, and the refusal says which.
        let refused = refusal_for(Storage::Shared("NFS"), LocalOnly)
            .expect("a network mount must be refused by default");
        assert!(refused.contains("NFS"), "{refused}");
        assert!(
            refused.contains("MUUNDO_ALLOW_SHARED_WORKSPACE"),
            "the refusal must say how to accept it deliberately: {refused}",
        );

        // UNKNOWN is refused too. It used to read as local, which meant every
        // filesystem nobody had classified passed — and on a platform with no
        // probe at all, everything did.
        let unknown = refusal_for(Storage::Unknown, LocalOnly)
            .expect("storage that could not be classified must be refused");
        assert!(
            unknown.contains("could not classify"),
            "the refusal must say it does not know, not invent a reason: {unknown}",
        );

        // And the override accepts both, deliberately.
        assert!(refusal_for(Storage::Shared("NFS"), Allowed).is_none());
        assert!(refusal_for(Storage::Unknown, Allowed).is_none());
    }

    /// A request root on storage the base does not share is judged on its own.
    ///
    /// The check used to run once, on `MUUNDO_WORKSPACE_BASE`. A base on local
    /// storage says nothing about a subdirectory: a mount inside it is a
    /// different filesystem, and `/analyze` takes that subdirectory as its root
    /// — so the wrong path was being classified.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_request_root_is_classified_on_its_own_not_on_the_base() {
        // The magics are what a nested mount would produce. Injected, because a
        // test cannot mount NFS.
        const NFS: i64 = 0x6969;
        const EXT: i64 = 0xEF53;
        assert!(matches!(classify_magic(EXT), Storage::Local(_)));
        assert!(matches!(classify_magic(NFS), Storage::Shared(_)));

        // A local base and a shared root: the base passes, the root does not.
        assert!(refusal_for(classify_magic(EXT), SharedWorkspacePolicy::LocalOnly).is_none());
        assert!(
            refusal_for(classify_magic(NFS), SharedWorkspacePolicy::LocalOnly).is_some(),
            "a nested shared mount must be refused even under a local base",
        );

        // An unlisted filesystem is unknown, not local.
        assert_eq!(classify_magic(0x1234_5678), Storage::Unknown);
    }

    /// The filesystems this server refuses to serve from, and the ones it must
    /// not refuse.
    ///
    /// A false refusal blocks a working deployment, so the list is checked
    /// against what a local host actually reports. `tmpfs` was on it for one
    /// draft — which would have refused every deployment serving from `/tmp`,
    /// this repository's own devcontainer included.
    #[test]
    fn local_storage_is_not_mistaken_for_shared_storage() {
        for local in [
            std::env::temp_dir(),
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")),
        ] {
            // Classification is `statfs(2)` magic numbers, which exist on Linux
            // only; everywhere else the documented answer is `Unknown`, and the
            // server needs MUUNDO_ALLOW_SHARED_WORKSPACE to start (REFERENCE.md,
            // `MUUNDO_ALLOW_SHARED_WORKSPACE`). What must hold there is that
            // "no probe" is never read as local.
            #[cfg(target_os = "linux")]
            assert!(
                matches!(classify_storage(&local), Storage::Local(_)),
                "{} is local storage and must be classified as such, not left \
                 unknown — an unknown base is refused by default: {:?}",
                local.display(),
                classify_storage(&local),
            );
            #[cfg(not(target_os = "linux"))]
            {
                assert_eq!(
                    classify_storage(&local),
                    Storage::Unknown,
                    "{}: there is no probe off Linux, and no probe is not local",
                    local.display(),
                );
                assert!(
                    refusal_for(classify_storage(&local), SharedWorkspacePolicy::LocalOnly)
                        .is_some(),
                    "so it is refused unless the operator accepts it",
                );
            }
        }

        #[cfg(target_os = "linux")]
        {
            let magics: Vec<i64> = SHARED_FILESYSTEM_MAGIC
                .iter()
                .chain(LOCAL_FILESYSTEM_MAGIC.iter())
                .map(|(m, _)| *m)
                .collect();
            let mut unique = magics.clone();
            unique.sort_unstable();
            unique.dedup();
            assert_eq!(
                magics.len(),
                unique.len(),
                "a magic number listed twice means two names for one filesystem",
            );
            const TMPFS: i64 = 0x0102_1994;
            assert!(
                matches!(classify_magic(TMPFS), Storage::Local(_)),
                "tmpfs is local memory; classifying it as shared or unknown \
                 would refuse every deployment serving from /tmp",
            );
        }
    }

    /// A symlink out of the requested directory does not smuggle a sibling into
    /// the response.
    ///
    /// The server authorises `root` against the workspace base and hands the
    /// engine that BASE as the containment boundary, so a link inside the
    /// requested directory pointing at a sibling under the same base passes
    /// containment while sitting outside the analysis root. It was analysed, and
    /// named by its absolute path because it had no name relative to the
    /// anchor — so the client received a file it never asked for and the
    /// server's own directory layout with it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_symlinked_sibling_is_not_analysed_and_leaks_no_server_path() {
        use std::fs;
        use std::os::unix::fs::symlink;

        let workspace = std::env::temp_dir().canonicalize().unwrap();
        let base = workspace.join(format!(
            "muundo-httplink-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = fs::remove_dir_all(&base);
        let proj = base.join("proj");
        let other = base.join("other");
        fs::create_dir_all(&proj).unwrap();
        fs::create_dir_all(&other).unwrap();
        fs::write(
            proj.join("api.py"),
            "def handle_request(b):\n    return b\n",
        )
        .unwrap();
        fs::write(
            other.join("secret.py"),
            "def sibling_secret():\n    return 1\n",
        )
        .unwrap();
        symlink(other.join("secret.py"), proj.join("link.py")).unwrap();

        let root = proj.canonicalize().unwrap();
        let body: &'static str =
            Box::leak(format!(r#"{{"root":{:?}}}"#, root.to_string_lossy()).into_boxed_str());
        let (status, response) =
            post_analyze_full(test_app(Some("secret")), Some("secret"), body).await;
        assert!(status.is_success(), "{status} {response}");

        assert!(
            !response.contains("sibling_secret"),
            "a file outside the requested root reached the client: {response}",
        );
        for leak in [
            other.to_string_lossy().into_owned(),
            base.to_string_lossy().into_owned(),
        ] {
            assert!(
                !response.contains(&leak),
                "an absolute server path reached the client: {leak}",
            );
        }

        let _ = fs::remove_dir_all(&base);
    }

    /// A tree where nothing could be analysed still answers a portable report.
    ///
    /// The engine's all-skipped branch returned before path relativization, so
    /// the response carried the SERVER's absolute paths — the workspace base and
    /// the canonical root — to whoever asked. Asserted here, at the HTTP surface,
    /// because that is where the leak reaches someone: the engine's own test
    /// checks the serialized report, and this checks what a client is handed.
    ///
    /// Both ways of emptying a tree are covered: names the engine refuses to
    /// spell, and files past the size limit.
    #[tokio::test]
    async fn an_analysis_that_skipped_everything_leaks_no_server_path() {
        use std::fs;

        let base = std::env::temp_dir().canonicalize().unwrap();

        for (label, make) in [
            (
                "refused name",
                (|dir: &std::path::Path| fs::write(dir.join("a::b.py"), "x = 1\n"))
                    as fn(&std::path::Path) -> std::io::Result<()>,
            ),
            ("oversized", |dir: &std::path::Path| {
                fs::write(dir.join("big.py"), "x = 1\n".repeat(400_000))
            }),
        ] {
            let dir = base.join(format!(
                "muundo-httpleak-{}-{}-{}",
                std::process::id(),
                line!(),
                label.replace(' ', "-"),
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            if make(&dir).is_err() {
                let _ = fs::remove_dir_all(&dir);
                continue;
            }
            let root = dir.canonicalize().unwrap();
            let body: &'static str =
                Box::leak(format!(r#"{{"root":{:?}}}"#, root.to_string_lossy()).into_boxed_str());

            let (status, response) =
                post_analyze_full(test_app(Some("secret")), Some("secret"), body).await;
            assert!(status.is_success(), "{label}: {status} {response}");

            let root_text = root.to_string_lossy().into_owned();
            assert!(
                !response.contains(&root_text),
                "{label}: the response carries the analysis root {root_text}",
            );
            let base_text = base.to_string_lossy().into_owned();
            assert!(
                !response.contains(&base_text),
                "{label}: the response carries the workspace base {base_text}",
            );

            let _ = fs::remove_dir_all(&dir);
        }
    }

    /// A running server ignores the variable entirely — the value it was
    /// started with is the value it serves.
    ///
    /// Asserted by BEHAVIOUR rather than by counting the literal in this file:
    /// the count was 2, because this module's own tests name the variable, and
    /// a guard that breaks when a test mentions the thing it guards is noise.
    ///
    /// The environment is set to a value that would refuse at start-up. A
    /// request must still be served, which is only possible if nothing consults
    /// it per request.
    #[tokio::test]
    async fn a_running_server_does_not_consult_the_environment_per_request() {
        let dir =
            std::env::temp_dir().join(format!("muundo-sf-env-{}-{}", std::process::id(), line!()));
        let _ = std::fs::create_dir_all(&dir);
        std::fs::write(dir.join("a.ts"), "export function f() { return 1; }\n").unwrap();
        let root = dir.canonicalize().unwrap();
        let body: &'static str =
            Box::leak(format!(r#"{{"root":{:?}}}"#, root.to_string_lossy()).into_boxed_str());

        std::env::set_var("MUUNDO_TS_STATEFLOW_STRATEGY", "inverison");
        let (status, envelope) =
            post_analyze_full(test_app(Some("secret")), Some("secret"), body).await;
        std::env::remove_var("MUUNDO_TS_STATEFLOW_STRATEGY");

        assert!(
            !envelope.contains("server misconfiguration"),
            "the handler must not re-read the environment: {status} {envelope}",
        );
        assert!(
            status.is_success(),
            "the request must be served: {status} {envelope}",
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Every accepted value reaches the analysis unchanged, and is what the
    /// served report says it used.
    ///
    /// `Evidence` is the default, so a strategy that silently failed to
    /// propagate would still produce a plausible report — provenance is the
    /// only place the difference is visible.
    #[tokio::test]
    async fn the_configured_strategy_reaches_the_served_reports_provenance() {
        for (raw, expected) in [
            (None, TsStateflowStrategy::Evidence),
            (Some("evidence"), TsStateflowStrategy::Evidence),
            (Some("INVERSION"), TsStateflowStrategy::Inversion),
        ] {
            let strategy = read_ts_stateflow_strategy(raw).expect("valid value");
            assert_eq!(strategy, expected, "{raw:?}");

            let dir =
                std::env::temp_dir().join(format!("muundo-sf-{}-{}", std::process::id(), line!()));
            let _ = std::fs::create_dir_all(&dir);
            std::fs::write(dir.join("a.ts"), "export function f() { return 1; }\n").unwrap();

            let report = muundo_core::analyzer::analyze(&muundo_core::analyzer::AnalyzeOptions {
                root: dir.canonicalize().unwrap(),
                ts_stateflow_strategy: strategy,
                ..Default::default()
            })
            .expect("analysis succeeds");

            assert_eq!(
                report
                    .analyzer_provenance
                    .configuration
                    .as_ref()
                    .expect("provenance carries the configuration")
                    .ts_stateflow_strategy,
                expected.name(),
                "the report must state the strategy it was given ({raw:?})",
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn read_u64_env_rejects_zero_and_below_min() {
        let k = "MUUNDO_TEST_U64_ZERO";
        // min = 1: zero is rejected, and the message names the variable.
        let err = with_env(k, Some("0"), || read_u64_env(k, 100, 1)).unwrap_err();
        assert!(err.contains(k) && err.contains("minimum"), "{err}");
        // A larger min rejects an in-between value too.
        let err = with_env(k, Some("512"), || read_u64_env(k, 4096, 1024)).unwrap_err();
        assert!(err.contains("1024"), "{err}");
        // A setting that genuinely accepts zero (min = 0) takes it.
        assert_eq!(with_env(k, Some("0"), || read_u64_env(k, 100, 0)), Ok(0));
    }

    #[test]
    fn read_u64_env_unset_uses_default_and_valid_passes_through() {
        let k = "MUUNDO_TEST_U64_UNSET";
        assert_eq!(with_env(k, None, || read_u64_env(k, 777, 1)), Ok(777));
        assert_eq!(
            with_env(k, Some("4096"), || read_u64_env(k, 777, 1)),
            Ok(4096)
        );
        // Surrounding whitespace is tolerated.
        assert_eq!(
            with_env(k, Some("  4096  "), || read_u64_env(k, 777, 1)),
            Ok(4096)
        );
    }

    #[test]
    fn read_usize_env_rejects_overflow_on_32bit_but_accepts_valid() {
        let k = "MUUNDO_TEST_USIZE";
        // A value beyond u64 fails to parse at the u64 layer already.
        let huge = "99999999999999999999999999";
        let err = with_env(k, Some(huge), || read_usize_env(k, 8, 1)).unwrap_err();
        assert!(err.contains(k), "{err}");
        // A normal value round-trips.
        assert_eq!(with_env(k, Some("16"), || read_usize_env(k, 8, 1)), Ok(16));
        // usize::try_from only truncates above usize::MAX; on 64-bit that equals
        // u64::MAX, so exercise the layer that CAN fail: an over-u64 value, done
        // above. Here assert the boundary value passes.
        assert_eq!(with_env(k, None, || read_usize_env(k, 8, 1)), Ok(8));
    }

    /// Like `test_state`, with the ENCODED-report ceiling set. Separate rather
    /// than a parameter on `test_state` so the twenty existing callers keep
    /// reading as "the ordinary state".
    /// A store of this test's own.
    ///
    /// NOT AN ENVIRONMENT VARIABLE. Two tests in one binary run at the same
    /// time, and a process-global setting one of them writes is a setting the
    /// other one reads — which is a flake that appears on a busy machine and
    /// nowhere else.
    fn snapshot_store_for_tests() -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        std::env::temp_dir().join(format!(
            "muundo-srv-store-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, AtomicOrdering::Relaxed),
        ))
    }

    /// The base the test states serve: the temp directory, configured as the
    /// platform names it and held canonical, as `main` holds it — on macOS the
    /// two differ (`/var` is `/private/var`), and on Windows the canonical one
    /// is verbatim and the configured one may carry an 8.3 short name.
    fn test_workspace_base() -> PathBuf {
        std::env::temp_dir()
            .canonicalize()
            .unwrap_or_else(|_| std::env::temp_dir())
    }

    fn test_state_with_encoded_cap(api_key: Option<&str>, cap: u64) -> Arc<AppState> {
        Arc::new(AppState {
            version: "test".to_string(),
            workspace_base: test_workspace_base(),
            workspace_base_spellings: base_spellings(&test_workspace_base(), &std::env::temp_dir()),
            api_key: api_key.map(|k| k.to_string()),
            // Tests run against the temp directory, which is `tmpfs` here and
            // classified local — but a test host could differ, and a test that
            // depends on the host's filesystem is a test that fails somewhere
            // else. Accepted explicitly; the policy itself is exercised by the
            // injected-policy tests.
            shared_workspace_policy: SharedWorkspacePolicy::Allowed,
            handler_entries: Arc::new(AtomicU64::new(0)),
            ts_stateflow_strategy: TsStateflowStrategy::default(),
            max_file_size: 1024 * 1024,
            max_total_bytes: 1024 * 1024,
            max_file_count: 100,
            max_call_text_bytes: muundo_core::DEFAULT_MAX_CALL_TEXT_BYTES,
            analyze_permits: Arc::new(tokio::sync::Semaphore::new(4)),
            analyze_memory_permits: Arc::new(tokio::sync::Semaphore::new(1024)),
            memory_budget_units: 1024,
            report_decodes: Arc::new(AtomicU64::new(0)),
            verify_hold: None,
            analyze_hold: None,
            index_budget_bytes: muundo_core::DEFAULT_MAX_TOTAL_BYTES,
            index_memory_weight: 1,
            request_memory_weight: 1,
            body_idle_timeout: Duration::from_secs(30),
            body_hard_timeout: Duration::from_secs(60),
            max_encoded_report_bytes: cap,
            // Deliberately unbounded: aggregate spool exhaustion is a DIFFERENT
            // answer (503), and a test for the cap must not be able to trip it.
            snapshot_store: snapshot_store_for_tests(),
            spool_budget: ByteBudget::new(u64::MAX),
            buffer_budget: ByteBudget::new(u64::MAX),
        })
    }

    fn test_state(api_key: Option<&str>) -> Arc<AppState> {
        Arc::new(AppState {
            version: "test".to_string(),
            // Canonical, because the handler canonicalizes the requested root
            // before comparing: a symlinked temp dir would otherwise make every
            // inside path look outside.
            workspace_base: test_workspace_base(),
            workspace_base_spellings: base_spellings(&test_workspace_base(), &std::env::temp_dir()),
            api_key: api_key.map(|k| k.to_string()),
            // Tests run against the temp directory, which is `tmpfs` here and
            // classified local — but a test host could differ, and a test that
            // depends on the host's filesystem is a test that fails somewhere
            // else. Accepted explicitly; the policy itself is exercised by the
            // injected-policy tests.
            shared_workspace_policy: SharedWorkspacePolicy::Allowed,
            handler_entries: Arc::new(AtomicU64::new(0)),
            ts_stateflow_strategy: TsStateflowStrategy::default(),
            max_file_size: 1024 * 1024,
            max_total_bytes: 1024 * 1024,
            max_file_count: 100,
            max_call_text_bytes: muundo_core::DEFAULT_MAX_CALL_TEXT_BYTES,
            analyze_permits: Arc::new(tokio::sync::Semaphore::new(4)),
            analyze_memory_permits: Arc::new(tokio::sync::Semaphore::new(1024)),
            memory_budget_units: 1024,
            report_decodes: Arc::new(AtomicU64::new(0)),
            verify_hold: None,
            analyze_hold: None,
            index_budget_bytes: muundo_core::DEFAULT_MAX_TOTAL_BYTES,
            index_memory_weight: 1,
            request_memory_weight: 1,
            body_idle_timeout: Duration::from_secs(30),
            body_hard_timeout: Duration::from_secs(60),
            max_encoded_report_bytes: u64::MAX,
            snapshot_store: snapshot_store_for_tests(),
            spool_budget: ByteBudget::new(u64::MAX),
            buffer_budget: ByteBudget::new(u64::MAX),
        })
    }

    fn test_app(api_key: Option<&str>) -> Router {
        build_app(test_state(api_key), 1, 30, CorsLayer::new())
    }

    /// An app and the entry counter belonging to IT.
    ///
    /// The two tests that assert "this never reached the handler" need to look
    /// at their own app, not at a number every other test in the binary is also
    /// moving.
    fn test_app_counting(api_key: Option<&str>) -> (Router, Arc<AtomicU64>) {
        let state = test_state(api_key);
        let entries = Arc::clone(&state.handler_entries);
        (build_app(state, 1, 30, CorsLayer::new()), entries)
    }

    async fn post_analyze(app: Router, key: Option<&str>, body: &'static str) -> StatusCode {
        use tower::ServiceExt;
        let mut req = axum::http::Request::builder()
            .method("POST")
            .uri("/analyze")
            .header("content-type", "application/json");
        if let Some(k) = key {
            req = req.header("x-api-key", k);
        }
        let response = app
            .oneshot(req.body(Body::from(body)).unwrap())
            .await
            .expect("router responds");
        response.status()
    }

    /// Analyse a tree through the app and return the report body as JSON.
    async fn analyze_body(app: Router, key: &str, root: &std::path::Path) -> serde_json::Value {
        use tower::ServiceExt;
        let body = serde_json::json!({ "root": root.to_string_lossy() }).to_string();
        let response = app
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/analyze")
                    .header("content-type", "application/json")
                    .header("x-api-key", key)
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .expect("router responds");
        assert_eq!(response.status(), StatusCode::OK, "the analysis succeeds");
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("a body");
        serde_json::from_slice(&bytes).expect("the report is JSON")
    }

    /// POST a report to `/verify` and return (status, body).
    async fn post_verify(
        app: Router,
        key: &str,
        root: &std::path::Path,
        report: &serde_json::Value,
    ) -> (StatusCode, serde_json::Value) {
        use tower::ServiceExt;
        let body =
            serde_json::json!({ "root": root.to_string_lossy(), "report": report }).to_string();
        let response = app
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/verify")
                    .header("content-type", "application/json")
                    .header("x-api-key", key)
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .expect("router responds");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("a body");
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
        )
    }

    /// A throwaway tree under the workspace base these tests serve.
    fn verify_tree(tag: &str) -> std::path::PathBuf {
        let base = std::env::temp_dir()
            .canonicalize()
            .unwrap_or_else(|_| std::env::temp_dir());
        let dir = base.join(format!("muundo-srv-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a tree");
        std::fs::write(dir.join("m.py"), "def f():\n    return 1\n").expect("a file");
        dir
    }

    /// THE SERVER CAN NOW BE ASKED WHETHER WHAT IT SAID IS STILL TRUE.
    ///
    /// A round trip: analyse a tree, post the report back, and require the
    /// verdict to say a fresh analysis ran and matched.
    #[tokio::test]
    async fn a_report_this_server_produced_verifies_against_the_same_tree() {
        let dir = verify_tree("ok");
        let report = analyze_body(test_app(Some("k")), "k", &dir).await;
        let (status, verdict) = post_verify(test_app(Some("k")), "k", &dir, &report).await;
        assert_eq!(status, StatusCode::OK, "{verdict}");
        assert_eq!(verdict["verified"], true, "{verdict}");
        assert_eq!(verdict["reproduction"]["state"], "matched", "{verdict}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A changed file is a VERDICT — 200 with `verified: false` — and not an
    /// error. The distinction is the whole point: "I checked and the answer is
    /// no" is not "I could not check".
    #[tokio::test]
    async fn a_changed_tree_is_a_verdict_not_a_refusal() {
        let dir = verify_tree("changed");
        let report = analyze_body(test_app(Some("k")), "k", &dir).await;
        std::fs::write(dir.join("m.py"), "def f():\n    return 2\n").expect("a change");
        let (status, verdict) = post_verify(test_app(Some("k")), "k", &dir, &report).await;
        assert_eq!(status, StatusCode::OK, "a verdict is an answer: {verdict}");
        assert_eq!(verdict["verified"], false, "{verdict}");
        assert_eq!(
            verdict["reproduction"]["state"], "not_attempted",
            "the replay was skipped, and the verdict says so: {verdict}",
        );
        assert!(
            !verdict["mismatches"]
                .as_array()
                .expect("mismatches")
                .is_empty(),
            "{verdict}",
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A document that is not a checkable report is a 400 with the engine's own
    /// code — the same `invalid_report` the command line prints.
    #[tokio::test]
    async fn a_report_that_does_not_parse_is_refused_with_the_engine_code() {
        let dir = verify_tree("bad");
        let (status, body) = post_verify(
            test_app(Some("k")),
            "k",
            &dir,
            &serde_json::json!({"not": "a report"}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["reason"], "invalid_report", "{body}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// THE SERVER CAN NOW BE ASKED A QUESTION IT ALREADY ANSWERED ONCE.
    ///
    /// Save a snapshot, then ask it who calls what — with no analysis running
    /// the second time.
    #[tokio::test]
    async fn a_stored_snapshot_answers_a_query_without_re_analysing() {
        let dir = verify_tree("query");
        std::fs::write(
            dir.join("m.py"),
            "def helper():\n    return 1\n\n\ndef run():\n    return helper()\n",
        )
        .expect("a file");
        // ONE app for both calls, so both see the same store.
        let app = test_app(Some("k"));
        let saved = post_json(
            app.clone(),
            "k",
            "/snapshot",
            serde_json::json!({ "root": dir.to_string_lossy(), "ref": "head" }),
        )
        .await;
        assert_eq!(saved.0, StatusCode::OK, "{:?}", saved.1);
        assert_eq!(saved.1["complete"], true, "{:?}", saved.1);

        let (status, answer) = post_json(
            app,
            "k",
            "/query",
            serde_json::json!({ "kind": "callers", "name": "helper" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert_eq!(answer["result"][0]["entity"], "m.py::run", "{answer}");
        assert_eq!(answer["of"], saved.1["id"], "the answer names its snapshot");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `max_bytes` keeps the most callers that fit, says which bound it kept,
    /// and refuses by code when even an answer with no caller is larger.
    #[tokio::test]
    async fn a_query_answer_is_kept_within_the_bytes_asked() {
        let dir = verify_tree("query-bytes");
        let mut source = "def helper():\n    return 1\n".to_string();
        for n in 0..30 {
            source.push_str(&format!("\n\ndef caller_{n}():\n    return helper()\n"));
        }
        std::fs::write(dir.join("m.py"), source).expect("a file");
        let app = test_app(Some("k"));
        let saved = post_json(
            app.clone(),
            "k",
            "/snapshot",
            serde_json::json!({ "root": dir.to_string_lossy(), "ref": "head" }),
        )
        .await;
        assert_eq!(saved.0, StatusCode::OK, "{:?}", saved.1);
        let ask = |max_bytes: u64| {
            post_json(
                app.clone(),
                "k",
                "/query",
                serde_json::json!({ "kind": "callers", "name": "helper", "max_bytes": max_bytes }),
            )
        };
        let (status, answer) = ask(2000).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        let kept = answer["fitted_to_bytes"]["max_items"]
            .as_u64()
            .expect("a fit");
        assert!((1..30).contains(&kept), "{answer}");
        assert_eq!(
            answer["result"].as_array().map(Vec::len),
            Some(kept as usize)
        );
        assert!(serde_json::to_vec(&answer).expect("json").len() <= 2000);
        let (status, refused) = ask(10).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
        assert_eq!(refused["reason"], "answer_too_large");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A cut list is read whole in pages through `/query`: `next_offset`
    /// leads to the next page, and `files` names every file to walk.
    #[tokio::test]
    async fn a_cut_list_is_read_whole_in_pages() {
        let dir = verify_tree("query-pages");
        let mut source = "def helper():\n    return 1\n".to_string();
        for n in 0..12 {
            source.push_str(&format!("\n\ndef caller_{n}():\n    return helper()\n"));
        }
        std::fs::write(dir.join("m.py"), source).expect("a file");
        let app = test_app(Some("k"));
        let saved = post_json(
            app.clone(),
            "k",
            "/snapshot",
            serde_json::json!({ "root": dir.to_string_lossy(), "ref": "head" }),
        )
        .await;
        assert_eq!(saved.0, StatusCode::OK, "{:?}", saved.1);
        let mut callers = std::collections::BTreeSet::new();
        let mut offset = Some(0);
        while let Some(at) = offset {
            let (status, answer) = post_json(
                app.clone(),
                "k",
                "/query",
                serde_json::json!({ "kind": "callers", "name": "helper", "max_items": 5, "offset": at }),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{answer}");
            for site in answer["result"].as_array().expect("callers") {
                assert!(callers.insert(site["entity"].to_string()), "{answer}");
            }
            offset = answer["limits"]["truncated"][0]["next_offset"].as_u64();
        }
        assert_eq!(callers.len(), 12);
        let (status, files) =
            post_json(app, "k", "/query", serde_json::json!({ "kind": "files" })).await;
        assert_eq!(status, StatusCode::OK, "{files}");
        assert_eq!(files["result"][0]["file_path"], "m.py", "{files}");
        assert_eq!(files["result"][0]["declarations"], 13, "{files}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `impact` over HTTP: the same answer, from the same index.
    #[tokio::test]
    async fn a_stored_snapshot_answers_what_a_change_reaches() {
        let dir = verify_tree("impact");
        std::fs::write(
            dir.join("m.py"),
            "def helper():\n    return 1\n\n\ndef run():\n    return helper()\n",
        )
        .expect("a file");
        let app = test_app(Some("k"));
        let saved = post_json(
            app.clone(),
            "k",
            "/snapshot",
            serde_json::json!({ "root": dir.to_string_lossy(), "ref": "head" }),
        )
        .await;
        assert_eq!(saved.0, StatusCode::OK, "{:?}", saved.1);
        let (status, answer) = post_json(
            app.clone(),
            "k",
            "/query",
            serde_json::json!({ "kind": "impact", "name": "helper" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert_eq!(
            answer["result"]["callers"][0]["entity"], "m.py::run",
            "{answer}"
        );
        assert_eq!(
            answer["result"]["files_to_recheck"],
            serde_json::json!(["m.py"])
        );
        assert_eq!(answer["limits"]["unresolved_imports"], 0, "{answer}");
        let (status, refused) = post_json(
            app,
            "k",
            "/query",
            serde_json::json!({ "kind": "impact", "name": "nothing_here" }),
        )
        .await;
        assert_eq!(
            (status, refused["reason"].as_str()),
            (StatusCode::NOT_FOUND, Some("entity_not_found")),
            "{refused}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A stored snapshot is checked against a declaration sent as text, and
    /// drawn; a declaration that cannot be read, or drawn, is refused with
    /// the engine's code.
    #[tokio::test]
    async fn a_stored_snapshot_is_checked_against_a_declared_architecture() {
        let dir = verify_tree("architecture");
        for (path, text) in [
            (
                "web/page.py",
                "from db.store import load\n\n\ndef show():\n    return load()\n",
            ),
            ("db/store.py", "def load():\n    return 1\n"),
        ] {
            std::fs::create_dir_all(dir.join(path).parent().expect("dir")).expect("dir");
            std::fs::write(dir.join(path), text).expect("source");
        }
        let app = test_app(Some("k"));
        let saved = post_json(
            app.clone(),
            "k",
            "/snapshot",
            serde_json::json!({ "root": dir.to_string_lossy(), "ref": "head" }),
        )
        .await;
        assert_eq!(saved.0, StatusCode::OK, "{:?}", saved.1);
        let declaration = "version = 1\n[[container]]\nname = \"web\"\npaths = [\"web/**\"]\n[[container]]\nname = \"db\"\npaths = [\"db/**\"]\n[[rule]]\nfrom = \"web\"\nto = \"db\"\nallowed = false\n";
        let ask = |body: serde_json::Value| post_json(app.clone(), "k", "/architecture", body);

        let (status, answer) = ask(serde_json::json!({
            "declaration": declaration, "format": "toml", "draw": "mermaid"
        }))
        .await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert_eq!(answer["verdict"], "violated", "{answer}");
        assert_eq!(
            answer["report"]["snapshot_id"], saved.1["id"],
            "it names its snapshot"
        );
        assert!(answer["diagram"]
            .as_str()
            .expect("a diagram")
            .starts_with("C4Container"));

        let (status, answer) =
            ask(serde_json::json!({ "declaration": "version = 2", "format": "toml" })).await;
        assert_eq!(
            (status, answer["reason"].as_str()),
            (StatusCode::BAD_REQUEST, Some("invalid_declaration")),
            "{answer}"
        );

        let loose = "version = 1\n[[container]]\nname = \"web\"\npaths = [\"web/**\"]\n";
        let (status, answer) = ask(
            serde_json::json!({ "declaration": loose, "format": "toml", "draw": "structurizr" }),
        )
        .await;
        assert_eq!(
            (status, answer["reason"].as_str()),
            (StatusCode::UNPROCESSABLE_ENTITY, Some("not_drawable")),
            "{answer}"
        );

        let (status, answer) =
            ask(serde_json::json!({ "declaration": declaration, "format": "docx" })).await;
        assert_eq!(
            (status, answer["reason"].as_str()),
            (StatusCode::BAD_REQUEST, Some("invalid_request")),
            "{answer}"
        );

        let (status, answer) = ask(
            serde_json::json!({ "declaration": declaration, "format": "toml", "snapshot": "nope" }),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{answer}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Words find the declaration, a short name reaches it, the code comes
    /// with it from the snapshot's own tree, and a name two declarations
    /// answer to is a 400 that names them.
    #[tokio::test]
    async fn a_stored_snapshot_is_searched_and_quoted() {
        let dir = verify_tree("search");
        for (path, text) in [
            ("app/catalog.py", "class Catalog:\n    def rank(self):\n        return 1\n\n\ndef load_catalog():\n    return Catalog()\n"),
            ("app/other.py", "class Other:\n    def rank(self):\n        return 2\n"),
        ] {
            std::fs::create_dir_all(dir.join(path).parent().expect("dir")).expect("dir");
            std::fs::write(dir.join(path), text).expect("source");
        }
        let app = test_app(Some("k"));
        let saved = post_json(
            app.clone(),
            "k",
            "/snapshot",
            serde_json::json!({ "root": dir.to_string_lossy(), "ref": "head" }),
        )
        .await;
        assert_eq!(saved.0, StatusCode::OK, "{:?}", saved.1);
        let ask = |body: serde_json::Value| post_json(app.clone(), "k", "/query", body);
        let (status, found) =
            ask(serde_json::json!({ "kind": "search", "words": "load catalog", "excerpts": true }))
                .await;
        assert_eq!(status, StatusCode::OK, "{found}");
        assert_eq!(
            found["result"][0]["qualified_name"],
            "app/catalog.py::load_catalog"
        );
        assert_eq!(
            found["result"][0]["excerpt"]["text"],
            "def load_catalog():\n    return Catalog()"
        );
        let (status, one) =
            ask(serde_json::json!({ "kind": "entity", "name": "Catalog.rank" })).await;
        assert_eq!(
            (status, one["result"]["qualified_name"].as_str()),
            (StatusCode::OK, Some("app/catalog.py::Catalog::rank")),
            "{one}"
        );
        let (status, two) = ask(serde_json::json!({ "kind": "callers", "name": "rank" })).await;
        assert_eq!(
            (status, two["reason"].as_str()),
            (StatusCode::BAD_REQUEST, Some("entity_ambiguous")),
            "{two}"
        );
        let (status, empty) = ask(serde_json::json!({ "kind": "search", "words": "  " })).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{empty}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A question about nothing is a 404 with the published code, not an
    /// empty list.
    #[tokio::test]
    async fn a_query_for_an_unknown_name_is_refused() {
        let dir = verify_tree("unknown");
        std::fs::write(dir.join("m.py"), "def f():\n    return 1\n").expect("a file");
        let app = test_app(Some("k"));
        post_json(
            app.clone(),
            "k",
            "/snapshot",
            serde_json::json!({ "root": dir.to_string_lossy(), "ref": "head" }),
        )
        .await;

        let (status, answer) = post_json(
            app,
            "k",
            "/query",
            serde_json::json!({ "kind": "entity", "name": "nothing_here" }),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{answer}");
        assert_eq!(answer["reason"], "entity_not_found", "{answer}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The ordinary test state, with its own store and index ceiling.
    fn test_state_with_store(store: PathBuf, index_budget_bytes: u64) -> Arc<AppState> {
        let mut state = Arc::into_inner(test_state(Some("k"))).expect("a fresh state");
        state.snapshot_store = store;
        state.index_budget_bytes = index_budget_bytes;
        Arc::new(state)
    }

    /// THE QUESTION'S CEILING HOLDS WHEN THE INDEX IS MISSING, BROKEN OR TOO
    /// BIG, under eight questions at once.
    ///
    /// Each of those used to send the question to the report, read under the
    /// engine's own ceiling, whatever this server had reserved for it. Now the
    /// answer is a 413 with `snapshot_too_large`, no index is written behind
    /// it, and every reservation is returned.
    #[tokio::test]
    async fn concurrent_queries_keep_the_index_ceiling_whatever_the_index_is() {
        let dir = verify_tree("index-ceiling");
        let store_dir = dir.join("store");
        // Saved through a roomy state; questioned through small ones.
        // Eight at once: the load-shed layer in front would otherwise answer
        // seven of them before the store is reached.
        let roomy = build_app(
            test_state_with_store(store_dir.clone(), muundo_core::DEFAULT_MAX_TOTAL_BYTES),
            8,
            30,
            CorsLayer::new(),
        );
        let (status, saved) = post_json(
            roomy.clone(),
            "k",
            "/snapshot",
            serde_json::json!({ "root": dir.to_string_lossy(), "ref": "head" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{saved}");
        let id = saved["id"].as_str().expect("an id").to_string();
        let index = store_dir.join("objects").join(format!("{id}.index.json"));
        let good = std::fs::read(&index).expect("the save wrote an index");
        let mut padded = good.clone();
        padded.extend(std::iter::repeat_n(b' ', 4096));

        for (state_of_index, body) in [
            ("missing", None),
            ("corrupt", Some(b"{\"version\":1,\"snap".to_vec())),
            ("oversized", Some(padded)),
        ] {
            // Zero, and a ceiling that holds the real index but neither the
            // padded one nor a rebuild.
            for budget in [0, good.len() as u64] {
                match &body {
                    None => {
                        let _ = std::fs::remove_file(&index);
                    }
                    Some(bytes) => std::fs::write(&index, bytes).unwrap(),
                }
                let state = test_state_with_store(store_dir.clone(), budget);
                let permits = Arc::clone(&state.analyze_memory_permits);
                let before = permits.available_permits();
                let app = build_app(state, 8, 30, CorsLayer::new());
                let asked: Vec<_> = (0..8)
                    .map(|_| {
                        tokio::spawn(post_json(
                            app.clone(),
                            "k",
                            "/query",
                            serde_json::json!({ "kind": "summary" }),
                        ))
                    })
                    .collect();
                for question in asked {
                    let (status, answer) = question.await.expect("answered");
                    assert_eq!(
                        status,
                        StatusCode::PAYLOAD_TOO_LARGE,
                        "{state_of_index} at {budget}: {answer}",
                    );
                    assert_eq!(answer["reason"], "snapshot_too_large", "{answer}");
                }
                assert_eq!(
                    std::fs::read(&index).ok(),
                    body,
                    "{state_of_index} at {budget}: nothing was rebuilt behind a refusal",
                );
                assert_eq!(
                    permits.available_permits(),
                    before,
                    "every reservation came back"
                );
            }
            // And a ceiling that fits answers all eight, rebuilding once or
            // more without one write colliding with another.
            if state_of_index != "oversized" {
                let asked: Vec<_> = (0..8)
                    .map(|_| {
                        tokio::spawn(post_json(
                            roomy.clone(),
                            "k",
                            "/query",
                            serde_json::json!({ "kind": "summary" }),
                        ))
                    })
                    .collect();
                for question in asked {
                    let (status, answer) = question.await.expect("answered");
                    assert_eq!(status, StatusCode::OK, "{state_of_index}: {answer}");
                }
                assert_eq!(std::fs::read(&index).unwrap(), good, "rebuilt whole");
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A STORE FAILURE NAMES NO PATH ON THE WIRE.
    ///
    /// The store's own sentence names its directory — this host's layout. It
    /// went straight into the response. Forced here two ways, an open that
    /// fails and a write that fails, under a directory named with a sentinel
    /// so a leak of any part of it is visible.
    #[tokio::test]
    async fn a_store_failure_answers_its_code_and_no_path() {
        let dir = verify_tree("store-sentinel");
        let sentinel = dir.join("SENTINEL-7f3a");
        std::fs::write(&sentinel, b"a file where a directory should be").unwrap();

        // The store cannot even be opened: it sits under a file.
        let app = build_app(
            test_state_with_store(sentinel.join("store"), muundo_core::DEFAULT_MAX_TOTAL_BYTES),
            1,
            30,
            CorsLayer::new(),
        );
        for (uri, body) in [
            ("/query", serde_json::json!({ "kind": "summary" })),
            (
                "/snapshot",
                serde_json::json!({ "root": dir.to_string_lossy() }),
            ),
        ] {
            let (status, answer) = post_json(app.clone(), "k", uri, body).await;
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{uri}: {answer}");
            assert_eq!(answer["reason"], "store_unavailable", "{uri}: {answer}");
            let text = answer.to_string();
            assert!(
                !text.contains("SENTINEL") && !text.contains(&*dir.to_string_lossy()),
                "{uri}: {text}"
            );
        }

        // The store opens, and a write inside it fails: the ref `head` is a
        // directory with something in it, which no rename replaces.
        let store_dir = dir.join("SENTINEL-store");
        std::fs::create_dir_all(store_dir.join("refs").join("head")).unwrap();
        std::fs::write(store_dir.join("refs").join("head").join("x"), b"x").unwrap();
        let app = build_app(
            test_state_with_store(store_dir.clone(), muundo_core::DEFAULT_MAX_TOTAL_BYTES),
            1,
            30,
            CorsLayer::new(),
        );
        let (status, answer) = post_json(
            app,
            "k",
            "/snapshot",
            serde_json::json!({ "root": dir.to_string_lossy(), "ref": "head" }),
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{answer}");
        assert_eq!(answer["reason"], "store_unavailable", "{answer}");
        let text = answer.to_string();
        assert!(
            !text.contains("SENTINEL") && !text.contains(&*dir.to_string_lossy()),
            "{text}"
        );
        assert_eq!(
            answer["error"],
            muundo_core::store::StoreErrorKind::Unavailable.public_message(),
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The index ceiling follows the reservation down when the weight is
    /// clamped to a small budget, and is the source ceiling otherwise.
    #[test]
    fn the_index_ceiling_is_what_the_reservation_covers() {
        let ratio = muundo_core::store::INDEX_RESIDENT_RATIO;
        assert_eq!(index_cap(8 * MIB, 4096), 8 * MIB);
        // A budget of 4 MiB cannot reserve 2 x 8 MiB: the ceiling is 4 / 2.
        assert_eq!(index_cap(8 * MIB, 4), 4 * MIB / ratio);
    }

    /// `/query` sits behind the same door as everything else.
    #[tokio::test]
    async fn query_needs_the_api_key() {
        use tower::ServiceExt;
        let (app, entries) = test_app_counting(Some("k"));
        let response = app
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/query")
                    .header("content-type", "application/json")
                    .body(Body::from("{\"kind\":\"summary\"}"))
                    .unwrap(),
            )
            .await
            .expect("router responds");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(entries.load(AtomicOrdering::Relaxed), 0);
    }

    /// POST a body to a route; return (status, parsed body).
    async fn post_json(
        app: Router,
        key: &str,
        uri: &str,
        body: serde_json::Value,
    ) -> (StatusCode, serde_json::Value) {
        use tower::ServiceExt;
        let response = app
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header("content-type", "application/json")
                    .header("x-api-key", key)
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .expect("router responds");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("a body");
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
        )
    }

    /// `/verify` sits behind the same door as `/analyze`: no key, no answer.
    #[tokio::test]
    async fn verify_needs_the_api_key() {
        use tower::ServiceExt;
        let (app, entries) = test_app_counting(Some("k"));
        let response = app
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/verify")
                    .header("content-type", "application/json")
                    .body(Body::from("{\"root\":\".\",\"report\":{}}"))
                    .unwrap(),
            )
            .await
            .expect("router responds");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            entries.load(AtomicOrdering::Relaxed),
            0,
            "an unauthenticated request must not reach the handler",
        );
    }

    /// The test state with a memory budget of `budget_units` MiB units, of
    /// which one analysis takes `request_weight`.
    fn budgeted_state(budget_units: u64, request_weight: u32) -> AppState {
        let mut state = Arc::into_inner(test_state(Some("k"))).expect("a fresh state");
        state.analyze_memory_permits = Arc::new(tokio::sync::Semaphore::new(budget_units as usize));
        state.memory_budget_units = budget_units;
        state.request_memory_weight = request_weight;
        state
    }

    /// Yield until `cond` holds. No sleep: the runtime is driven, and a
    /// condition that never comes fails the test after 30 s instead of hanging
    /// it.
    async fn yield_until(what: &str, mut cond: impl FnMut() -> bool) {
        tokio::time::timeout(Duration::from_secs(30), async {
            while !cond() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("never reached: {what}"));
    }

    /// A `/verify` request whose body records whether anything read it.
    fn verify_request_watched(
        body: String,
        content_length: bool,
        read: Arc<std::sync::atomic::AtomicBool>,
    ) -> axum::http::Request<Body> {
        let len = body.len();
        let stream = futures_util::stream::once(async move {
            read.store(true, AtomicOrdering::SeqCst);
            Ok::<_, std::io::Error>(Bytes::from(body))
        });
        let mut req = axum::http::Request::builder()
            .method("POST")
            .uri("/verify")
            .header("content-type", "application/json")
            .header("x-api-key", "k");
        if content_length {
            req = req.header("content-length", len);
        }
        req.body(Body::from_stream(stream)).unwrap()
    }

    /// The status and JSON body of a response.
    async fn status_and_json(response: Response) -> (StatusCode, serde_json::Value) {
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("a body");
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
        )
    }

    /// A VERIFICATION WAITING FOR CAPACITY HAS NOT READ ITS BODY, NOR DECODED
    /// ITS REPORT.
    ///
    /// One analysis holds the whole budget. A verification arriving then used
    /// to be buffered and decoded first — up to 64 MiB, plus the report built
    /// from it — and only then wait for memory, holding all of it uncounted.
    /// Now it waits as a reservation: the body stays unread and nothing is
    /// decoded until the analysis gives its memory back.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_verification_reads_and_decodes_nothing_until_memory_is_free() {
        use tower::ServiceExt;
        let dir = verify_tree("admit-wait");
        let report = analyze_body(test_app(Some("k")), "k", &dir).await;

        let hold = Arc::new(TestHold::default());
        let mut state = budgeted_state(8, 8);
        state.analyze_hold = Some(Arc::clone(&hold));
        let state = Arc::new(state);
        let app = build_app(Arc::clone(&state), 4, 30, CorsLayer::new());

        // The analysis takes all eight units and parks holding them.
        let analysis = tokio::spawn(post_json(
            app.clone(),
            "k",
            "/analyze",
            serde_json::json!({ "root": dir.to_string_lossy() }),
        ));
        yield_until("the analysis holds its memory", || hold.entered()).await;
        assert_eq!(state.analyze_memory_permits.available_permits(), 0);

        // The verification arrives with no length declared, so it reserves
        // the ceiling — which cannot be had.
        let read = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let body =
            serde_json::json!({ "root": dir.to_string_lossy(), "report": report }).to_string();
        let verification = tokio::spawn(app.clone().oneshot(verify_request_watched(
            body,
            false,
            Arc::clone(&read),
        )));
        yield_until("the verification is in its handler", || {
            state.handler_entries.load(AtomicOrdering::SeqCst) == 2
        })
        .await;
        for _ in 0..64 {
            tokio::task::yield_now().await;
        }
        assert!(
            !read.load(AtomicOrdering::SeqCst),
            "the body was read before memory was reserved for it",
        );
        assert_eq!(
            state.report_decodes.load(AtomicOrdering::SeqCst),
            0,
            "a report was decoded without capacity",
        );
        assert!(!verification.is_finished(), "it waits; it is not refused");

        // The analysis lets go: the verification is admitted, reads, decodes,
        // and checks.
        hold.release();
        let (status, answer) = analysis.await.expect("the analysis task");
        assert_eq!(status, StatusCode::OK, "{answer}");
        let response = verification.await.expect("the task").expect("a response");
        let (status, verdict) = status_and_json(response).await;
        assert_eq!(status, StatusCode::OK, "{verdict}");
        assert_eq!(verdict["verified"], true, "{verdict}");
        assert!(read.load(AtomicOrdering::SeqCst));
        assert_eq!(state.report_decodes.load(AtomicOrdering::SeqCst), 1);
        yield_until("every unit came back", || {
            state.analyze_memory_permits.available_permits() == 8
        })
        .await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A VERIFICATION HOLDS ITS REPORT AND ITS REPLAY IN ONE RESERVATION, AND
    /// KEEPS IT UNTIL ITS THREAD ENDS — not until its request goes away.
    ///
    /// The budget is sized so that a held verification leaves too little for
    /// an analysis. The verification's caller leaves while its thread is
    /// still running: the memory stays counted, and an analysis arriving then
    /// waits. Only when the thread ends does the analysis run.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_verification_keeps_its_reservation_until_its_task_ends() {
        use tower::ServiceExt;
        let dir = verify_tree("admit-hold");
        let report = analyze_body(test_app(Some("k")), "k", &dir).await;
        let body =
            serde_json::json!({ "root": dir.to_string_lossy(), "report": report }).to_string();
        // A small report is one unit; the replay is the analysis weight, 16.
        let held = report_units(body.len() as u64) + 16;
        assert_eq!(held, 17, "the sizing this test is built on");

        let hold = Arc::new(TestHold::default());
        let budget = held + 15; // what is left cannot hold one analysis of 16
        let mut state = budgeted_state(budget, 16);
        state.verify_hold = Some(Arc::clone(&hold));
        let state = Arc::new(state);
        let app = build_app(Arc::clone(&state), 4, 30, CorsLayer::new());

        let read = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let verification = tokio::spawn(app.clone().oneshot(verify_request_watched(
            body,
            true,
            Arc::clone(&read),
        )));
        yield_until("the report is decoded, or the request answered", || {
            hold.entered() || verification.is_finished()
        })
        .await;
        assert!(!verification.is_finished(), "answered before decoding");
        assert_eq!(state.report_decodes.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(
            state.analyze_memory_permits.available_permits() as u64,
            budget - held,
            "the reservation is the encoded report, the decoded one, and the replay",
        );

        // The caller goes away. The thread has not.
        verification.abort();
        assert!(verification.await.is_err_and(|e| e.is_cancelled()));
        assert_eq!(
            state.analyze_memory_permits.available_permits() as u64,
            budget - held,
            "a dropped request must not hand back memory its thread still uses",
        );

        let analysis = tokio::spawn(post_json(
            app.clone(),
            "k",
            "/analyze",
            serde_json::json!({ "root": dir.to_string_lossy() }),
        ));
        yield_until("the analysis is in its handler", || {
            state.handler_entries.load(AtomicOrdering::SeqCst) == 2
        })
        .await;
        for _ in 0..64 {
            tokio::task::yield_now().await;
        }
        assert!(!analysis.is_finished(), "the analysis waits for the memory");

        // The thread ends; the analysis is admitted and runs.
        hold.release();
        let (status, answer) = analysis.await.expect("the analysis task");
        assert_eq!(status, StatusCode::OK, "{answer}");
        yield_until("every unit came back", || {
            state.analyze_memory_permits.available_permits() as u64 == budget
        })
        .await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A body this server could never hold is refused with
    /// `request_too_large` — before it is read when its length says so, and
    /// at the cap when it was sent without one. Nothing is decoded, and no
    /// unit stays reserved.
    #[tokio::test]
    async fn a_verify_body_over_the_budget_is_refused_without_decoding() {
        use tower::ServiceExt;
        let state = Arc::new(budgeted_state(8, 8));
        let app = build_app(Arc::clone(&state), 4, 30, CorsLayer::new());
        let cap = verify_body_cap(8);
        assert!(cap > 0 && cap < MAX_VERIFY_BODY_BYTES as u64);

        // Declared too long: refused unread.
        let read = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut req = verify_request_watched("{}".into(), false, Arc::clone(&read));
        req.headers_mut()
            .insert(header::CONTENT_LENGTH, HeaderValue::from(cap + 1));
        let (status, answer) =
            status_and_json(app.clone().oneshot(req).await.expect("a response")).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{answer}");
        assert_eq!(answer["reason"], "request_too_large", "{answer}");
        assert!(!read.load(AtomicOrdering::SeqCst), "refused before reading");

        // No length, and too long: refused at the cap.
        let read = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let long = " ".repeat(usize::try_from(cap).unwrap() + 1);
        let req = verify_request_watched(long, false, Arc::clone(&read));
        let (status, answer) =
            status_and_json(app.clone().oneshot(req).await.expect("a response")).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{answer}");
        assert_eq!(answer["reason"], "request_too_large", "{answer}");

        assert_eq!(state.report_decodes.load(AtomicOrdering::SeqCst), 0);
        assert_eq!(state.analyze_memory_permits.available_permits(), 8);
    }

    /// The body still answers in the server's envelope when it is not JSON,
    /// not this request, or not declared as JSON — the three answers the
    /// `Json` extractor gave before the body moved into the handler.
    #[tokio::test]
    async fn a_verify_body_that_is_not_the_request_keeps_its_answers() {
        use tower::ServiceExt;
        let app = test_app(Some("k"));
        let send = |body: &'static str, content_type: &'static str| {
            axum::http::Request::builder()
                .method("POST")
                .uri("/verify")
                .header("content-type", content_type)
                .header("x-api-key", "k")
                .body(Body::from(body))
                .unwrap()
        };
        for (body, ct, want) in [
            ("{not json", "application/json", StatusCode::BAD_REQUEST),
            (
                "{\"root\":\".\",\"report\":{},\"extra\":1}",
                "application/json",
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                "{\"root\":\".\",\"report\":{}}",
                "text/plain",
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
            ),
        ] {
            let (status, answer) = status_and_json(
                app.clone()
                    .oneshot(send(body, ct))
                    .await
                    .expect("a response"),
            )
            .await;
            assert_eq!(status, want, "{body}: {answer}");
            assert_eq!(answer["reason"], "invalid_request", "{body}: {answer}");
        }
    }

    /// The reservation arithmetic: a verification never asks for more than the
    /// budget, so it can never wait for ever; and a replay given less than an
    /// analysis's weight reads proportionally less.
    #[test]
    fn a_verification_reservation_always_fits_the_budget() {
        for budget in [1u64, 2, 3, 8, 17, 100, 4096] {
            let cap = verify_body_cap(budget);
            for weight in [1u32, 2, 8, 16, 4096] {
                let weight = weight.min(budget as u32);
                for body in [0, 1, cap / 2, cap] {
                    if cap == 0 {
                        continue;
                    }
                    let (total, replay) = verify_reservation(budget, weight, report_units(body));
                    assert!(
                        total <= budget,
                        "budget {budget} weight {weight} body {body}"
                    );
                    assert!(replay >= 1 && replay <= u64::from(weight));
                }
            }
        }
        assert_eq!(verify_body_cap(1), 0, "a one-unit budget holds no report");
        assert_eq!(
            verify_body_cap(1 << 20),
            MAX_VERIFY_BODY_BYTES as u64,
            "a roomy budget keeps the fixed cap",
        );

        let state = budgeted_state(64, 16);
        assert_eq!(
            replay_limits_within(&state, 16).max_replay_total_bytes,
            state.max_total_bytes
        );
        assert_eq!(
            replay_limits_within(&state, 4).max_replay_total_bytes,
            state.max_total_bytes / 4
        );
    }

    /// The `access-control-allow-origin` a preflight comes back with, if any.
    async fn preflight_allow_origin(cors: CorsLayer, origin: &str) -> Option<String> {
        use tower::ServiceExt;
        let app = build_app(test_state(None), 1, 30, cors);
        let req = axum::http::Request::builder()
            .method("OPTIONS")
            .uri("/analyze")
            .header("origin", origin)
            .header("access-control-request-method", "POST")
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(req).await.expect("router responds");
        response
            .headers()
            .get("access-control-allow-origin")
            .map(|v| v.to_str().unwrap_or_default().to_string())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_memory_backed_temp_dir_is_named_memory_and_anything_else_is_disk() {
        // This one decision says whether spooled report bytes count against
        // the process memory budget. Read a tmpfs as disk and the spool
        // escapes the ceiling it exists to respect: the server then holds the
        // whole spool in RAM on top of every concurrent analysis, which is how
        // a box runs out of memory under load rather than refusing work.
        //
        // The two magic numbers are the kernel's, from <linux/magic.h>.
        assert_eq!(
            backing_from_fs_magic(0x0102_1994),
            TempBacking::Memory,
            "tmpfs"
        );
        assert_eq!(
            backing_from_fs_magic(0x8584_58f6),
            TempBacking::Memory,
            "ramfs"
        );
        assert_eq!(backing_from_fs_magic(0xEF53), TempBacking::Disk, "ext4");
        assert_eq!(
            backing_from_fs_magic(0x9123_683E),
            TempBacking::Disk,
            "btrfs"
        );
        assert_eq!(
            backing_from_fs_magic(0),
            TempBacking::Disk,
            "an unknown filesystem"
        );

        // And end to end on this machine: whatever `/proc/mounts` says a
        // directory is, the probe must agree.
        let mounts = std::fs::read_to_string("/proc/mounts").unwrap_or_default();
        for dir in ["/tmp", "/dev/shm"] {
            let is_tmpfs = mounts.lines().any(|l| {
                let mut f = l.split_whitespace();
                let (_, mount, kind) = (f.next(), f.next(), f.next());
                mount == Some(dir) && matches!(kind, Some("tmpfs") | Some("ramfs"))
            });
            if !is_tmpfs {
                continue;
            }
            let c = std::ffi::CString::new(dir).unwrap();
            assert_eq!(
                temp_backing(&c),
                TempBacking::Memory,
                "{dir} is a tmpfs according to /proc/mounts",
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_unprobeable_path_is_unknown_not_disk() {
        // A failed probe means we do not know, and not knowing must never be
        // read as "safe to keep out of the budget". Fail closed.
        let missing = std::ffi::CString::new("/definitely/not/a/directory/here").unwrap();
        assert_eq!(temp_backing(&missing), TempBacking::Unknown);
    }

    #[tokio::test]
    async fn cors_allows_exactly_the_configured_origins_and_nothing_when_unset() {
        // CORS is the browser's rule about who may call this API from a page.
        // Getting it wrong does not fail loudly: a deployment that configured
        // its origins finds every browser request blocked, with a working
        // server and no error anywhere to explain it.
        //
        // Unset means no cross-origin caller is named, so none is allowed.
        let allowed = with_env(
            "MUUNDO_CORS_ORIGINS",
            Some("https://app.example,https://admin.example"),
            build_cors_layer,
        );
        assert_eq!(
            preflight_allow_origin(allowed.clone(), "https://app.example")
                .await
                .as_deref(),
            Some("https://app.example"),
            "a configured origin is allowed",
        );
        assert_eq!(
            preflight_allow_origin(allowed.clone(), "https://admin.example")
                .await
                .as_deref(),
            Some("https://admin.example"),
            "the second one in the list too — a separator that stops splitting loses it",
        );
        assert_eq!(
            preflight_allow_origin(allowed, "https://evil.example").await,
            None,
            "an origin nobody configured is not allowed",
        );

        let unset = with_env("MUUNDO_CORS_ORIGINS", None, build_cors_layer);
        assert_eq!(
            preflight_allow_origin(unset, "https://app.example").await,
            None,
            "with nothing configured, no cross-origin caller is named",
        );

        // Blank entries are noise, not origins: a trailing comma must not
        // empty the list and take the real origins down with it.
        let padded = with_env(
            "MUUNDO_CORS_ORIGINS",
            Some(" https://app.example , , "),
            build_cors_layer,
        );
        assert_eq!(
            preflight_allow_origin(padded, "https://app.example")
                .await
                .as_deref(),
            Some("https://app.example"),
            "surrounding blanks and empty entries are trimmed away, not fatal",
        );
    }

    /// Same as `post_analyze`, but keeps the BODY so the envelope can be read.
    async fn post_analyze_full(
        app: Router,
        key: Option<&str>,
        body: &'static str,
    ) -> (StatusCode, String) {
        use tower::ServiceExt;
        let mut req = axum::http::Request::builder()
            .method("POST")
            .uri("/analyze")
            .header("content-type", "application/json");
        if let Some(k) = key {
            req = req.header("x-api-key", k);
        }
        let response = app
            .oneshot(req.body(Body::from(body)).unwrap())
            .await
            .expect("router responds");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .expect("body");
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    /// A field the server does not know is a refusal, in the server's own shape.
    ///
    /// `{"root":"/x","languages_":["rust"]}` used to parse: the typo was
    /// dropped, the analysis ran over every language, and the caller was told
    /// it succeeded. And a body axum could not parse came back as axum's own
    /// plain text, so a caller had two formats to handle to find out what went
    /// wrong.
    #[tokio::test]
    async fn a_misspelled_field_is_refused_in_the_error_envelope() {
        let (app, entries) = test_app_counting(Some("secret"));

        for (label, body) in [
            ("languages", r#"{"root":"/tmp","languages_":["rust"]}"#),
            (
                "include_call_graph",
                r#"{"root":"/tmp","include_call_graphs":false}"#,
            ),
            (
                "include_doc_coverage",
                r#"{"root":"/tmp","include_doc_coverag":false}"#,
            ),
        ] {
            let (status, envelope) = post_analyze_full(app.clone(), Some("secret"), body).await;
            assert!(
                status.is_client_error(),
                "a misspelled `{label}` must be a client error, got {status}",
            );
            let parsed: serde_json::Value = serde_json::from_str(&envelope).unwrap_or_else(|e| {
                panic!("the refusal must be JSON in the error envelope ({label}): {e}: {envelope}")
            });
            assert!(
                parsed["error"]
                    .as_str()
                    .is_some_and(|m| m.contains("unknown field")),
                "the envelope must name the field that was not understood ({label}): {envelope}",
            );
        }

        // A body that is not JSON at all comes back in the SAME shape, rather
        // than as the extractor's plain text.
        let (status, envelope) = post_analyze_full(app.clone(), Some("secret"), "not json").await;
        assert!(status.is_client_error(), "malformed JSON is a client error");
        let parsed: serde_json::Value = serde_json::from_str(&envelope).unwrap_or_else(|e| {
            panic!("malformed JSON must still answer the envelope: {e}: {envelope}")
        });
        assert!(parsed["error"].is_string(), "envelope: {envelope}");

        // None of it reached the handler: the extractor refused first, so no
        // analysis slot was taken and no root was canonicalized.
        assert_eq!(
            entries.load(AtomicOrdering::Relaxed),
            0,
            "a rejected body must never reach the handler",
        );
    }

    #[tokio::test]
    async fn unauthenticated_analyze_is_rejected_before_body_or_slot() {
        let (secured, secured_entries) = test_app_counting(Some("secret"));
        let (disabled, disabled_entries) = test_app_counting(None);

        // MISSING credentials, with a body that is NOT valid JSON. If auth ran
        // after the `Json` extractor this would be a 400/422 deserialization
        // error; a 401 proves the body was never parsed.
        assert_eq!(
            post_analyze(secured.clone(), None, "this is not json at all").await,
            StatusCode::UNAUTHORIZED,
        );
        // INVALID credentials, same reasoning.
        assert_eq!(
            post_analyze(secured.clone(), Some("wrong"), "{{{{ broken").await,
            StatusCode::UNAUTHORIZED,
        );
        // No API key configured at all → the endpoint is disabled, still
        // without touching the body.
        assert_eq!(
            post_analyze(disabled.clone(), Some("anything"), "nope").await,
            StatusCode::SERVICE_UNAVAILABLE,
        );

        // The handler sits BEHIND the concurrency guard and the extractor, so
        // never entering it is what proves neither consumed anything.
        assert_eq!(
            secured_entries.load(AtomicOrdering::Relaxed)
                + disabled_entries.load(AtomicOrdering::Relaxed),
            0,
            "an unauthenticated request must never reach the handler",
        );
    }

    #[tokio::test]
    async fn unauthenticated_burst_never_exhausts_the_analysis_slots() {
        // The router is built with concurrency_limit(1) + load_shed. If auth ran
        // after the guard, a burst of anonymous requests would contend for that
        // single slot and some would come back 503 (shed) instead of 401.
        let mut statuses = Vec::new();
        for _ in 0..16 {
            statuses.push(post_analyze(test_app(Some("secret")), None, "{}").await);
        }
        assert!(
            statuses.iter().all(|s| *s == StatusCode::UNAUTHORIZED),
            "every anonymous request must be rejected on auth, never shed by the \
             concurrency guard: {statuses:?}",
        );
    }

    #[tokio::test]
    async fn oversized_analyze_body_is_rejected_by_the_explicit_limit() {
        // Authenticated, but a body far past MAX_ANALYZE_BODY_BYTES.
        use tower::ServiceExt;
        let huge = "x".repeat(MAX_ANALYZE_BODY_BYTES * 2);
        let response = test_app(Some("secret"))
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/analyze")
                    .header("content-type", "application/json")
                    .header("x-api-key", "secret")
                    .body(Body::from(huge))
                    .unwrap(),
            )
            .await
            .expect("router responds");
        assert_eq!(
            response.status(),
            StatusCode::PAYLOAD_TOO_LARGE,
            "an oversized body must be capped explicitly, not buffered",
        );
    }

    /// A byte stays charged for as long as it EXISTS, not until the reader ends.
    ///
    /// The reader used to hand its buffers to the channel and then release the
    /// permit when the file was fully read. A stalled client still holds those
    /// frames — that is what stalled means — so the accounting said zero while
    /// the memory was resident, and the ceiling was back to being advisory.
    ///
    /// One-chunk responses, so each is exactly one frame with nothing left in
    /// the reader: every reserved byte belongs to a frame somebody is holding.
    #[tokio::test]
    async fn a_frame_nobody_reads_stays_charged_until_it_is_dropped() {
        let chunk = 4096usize;
        let budget = ByteBudget::new(chunk as u64 * 2); // exactly two responses
        let payload = vec![b'q'; chunk]; // one chunk, one frame, one batch

        let start = |b: Arc<ByteBudget>| {
            let spooled = SpooledReport::for_test(&payload).with_buffer_budget(b);
            let cancel = Arc::new(BodyCancel {
                expired: AtomicBool::new(false),
                notify: tokio::sync::Notify::new(),
            });
            spooled.spawn_reader(chunk, cancel)
        };

        // Two responses. Their receivers are kept and NEVER polled: the frame
        // sits in the channel, and the reader has finished the file.
        let mut held = vec![start(budget.clone()), start(budget.clone())];
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;

        assert_eq!(
            budget.used(),
            chunk as u64 * 2,
            "both frames are still resident, so both must still be charged — \
             releasing on reader exit is exactly the bypass this closes",
        );

        // At capacity, a third response is refused rather than allocating.
        let mut third = start(budget.clone());
        match tokio::time::timeout(Duration::from_millis(200), third.recv()).await {
            Ok(Some(Err(e))) => assert!(
                e.to_string().contains("streaming-buffer budget"),
                "a refusal must say why: {e}",
            ),
            other => panic!("a third response must be refused at capacity, got {other:?}"),
        }
        assert_eq!(
            budget.used(),
            chunk as u64 * 2,
            "a refused reader must not have taken anything",
        );

        // Take ONE frame out and drop it: only that one's bytes come back.
        let frame = held[0].recv().await.expect("a frame").expect("no error");
        assert_eq!(frame.len(), chunk);
        assert_eq!(
            budget.used(),
            chunk as u64 * 2,
            "a frame handed to the body is still resident, so still charged",
        );
        drop(frame);
        assert_eq!(
            budget.used(),
            chunk as u64,
            "dropping the frame — not the reader — is what returns its bytes",
        );

        // And dropping the other receiver returns the rest.
        held.clear();
        drop(third);
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        assert_eq!(budget.used(), 0, "nothing may outlive the bytes it charged");
    }

    /// The sum of what streaming responses hold can never pass the ceiling.
    ///
    /// The reader allocates a 1 MiB batch per response and keeps it while the
    /// client is slow. Nothing admitted those bytes: the analysis semaphore
    /// released its permit when the response STARTED, and the spool budget
    /// counts file bytes, not buffers. So N stalled clients put N MiB beyond
    /// `MUUNDO_MAX_SERVER_BYTES` on exactly the hosts where that ceiling was
    /// set because memory is scarce.
    ///
    /// This starts several readers against a budget that fits only two of them,
    /// stalls every one by never reading its channel, and checks two things: the
    /// budget never goes over capacity, and the readers that could not be
    /// admitted say so instead of allocating anyway.
    #[tokio::test]
    async fn concurrent_stalled_responses_cannot_exceed_the_buffer_budget() {
        let chunk = 4096usize;
        let floor = BufferPermit::floor(chunk);
        // Room for exactly two readers at their floor.
        let capacity = floor * 2;
        let budget = ByteBudget::new(capacity);

        // Enough payload that every reader wants several batches.
        let payload = vec![b'z'; chunk * READ_BATCH_CHUNKS * 3];

        let mut receivers = Vec::new();
        for _ in 0..5 {
            let spooled = SpooledReport::for_test(&payload).with_buffer_budget(budget.clone());
            let cancel = Arc::new(BodyCancel {
                expired: AtomicBool::new(false),
                notify: tokio::sync::Notify::new(),
            });
            // The receiver is HELD and never polled: the client is stalled, and
            // whatever the reader allocated stays allocated.
            receivers.push((spooled.spawn_reader(chunk, cancel.clone()), cancel));
        }

        // Let every reader get as far as it can.
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;

        assert!(
            budget.used() <= capacity,
            "streaming buffers reserved {} against a {capacity}-byte ceiling",
            budget.used(),
        );

        // The readers that were refused said so. Without admission all five
        // would have allocated and nothing would have been refused.
        let mut refused = 0;
        for (rx, _cancel) in &mut receivers {
            if let Ok(Some(Err(e))) =
                tokio::time::timeout(Duration::from_millis(50), rx.recv()).await
            {
                assert!(
                    e.to_string().contains("streaming-buffer budget"),
                    "a refusal must say why: {e}",
                );
                refused += 1;
            }
        }
        assert!(
            refused >= 1,
            "a budget that fits two of five readers must refuse the rest",
        );

        // Dropping the responses returns every byte — no reservation outlives
        // the reader that took it, on any path out.
        for (_, cancel) in &receivers {
            cancel.expired.store(true, AtomicOrdering::Release);
            cancel.notify.notify_waiters();
        }
        drop(receivers);
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            budget.used(),
            0,
            "every buffer reservation must be released when its response ends",
        );
    }

    impl SpooledReport {
        /// Spool raw bytes to a temp file for exercising the streaming machinery.
        /// Unlike the production path it KEEPS the path observable (no create-time
        /// unlink), so a test can assert the file is removed when the handle drops.
        fn for_test(bytes: &[u8]) -> SpooledReport {
            Self::for_test_with_budget(bytes, ByteBudget::new(u64::MAX))
        }

        /// Same as `for_test`, but drawing on a caller-supplied budget so tests
        /// can observe the reservation's release across the body lifecycle —
        /// the cross-platform observable for "the spooled response was freed"
        /// (anonymous tempfiles have no path to probe).
        fn for_test_with_budget(bytes: &[u8], budget: Arc<ByteBudget>) -> SpooledReport {
            let mut reservation = SpoolReservation::new(budget);
            assert!(
                reservation.grow(bytes.len() as u64),
                "test budget too small for the test payload",
            );
            let mut file = tempfile::tempfile().unwrap();
            file.write_all(bytes).unwrap();
            file.flush().unwrap();
            file.seek(std::io::SeekFrom::Start(0)).unwrap();
            SpooledReport {
                handle: Some(SpoolHandle {
                    file,
                    _reservation: reservation,
                }),
                remaining: bytes.len() as u64,
                // Tests that do not care about buffer admission get a budget
                // that never refuses; the ones that DO pass their own.
                buffer_budget: ByteBudget::new(u64::MAX),
                test_read_delay: None,
                counters: None,
                poll_gate: None,
                cancel_probe: None,
                test_error_on_batch: None,
                test_panic_on_batch: None,
            }
        }

        /// Inject artificial per-chunk read latency (runs inside the blocking
        /// read task) — models a slow disk for the off-worker test.
        /// Same, with a streaming-buffer budget the test controls.
        fn with_buffer_budget(mut self, budget: Arc<ByteBudget>) -> SpooledReport {
            self.buffer_budget = budget;
            self
        }

        fn with_read_delay(mut self, delay: Duration) -> SpooledReport {
            self.test_read_delay = Some(delay);
            self
        }

        /// Attach per-response reader instrumentation.
        fn with_counters(mut self, c: Arc<ReaderCounters>) -> SpooledReport {
            self.counters = Some(c);
            self
        }

        /// Attach the per-poll gate (see `BodyGuard::poll_gate`).
        fn with_poll_gate(mut self, g: Arc<tokio::sync::Semaphore>) -> SpooledReport {
            self.poll_gate = Some(g);
            self
        }

        /// Expose the response's `BodyCancel` for deterministic expiry.
        fn with_cancel_probe(
            mut self,
            probe: Arc<std::sync::OnceLock<Arc<BodyCancel>>>,
        ) -> SpooledReport {
            self.cancel_probe = Some(probe);
            self
        }

        /// Inject a read error on the given 1-based batch.
        fn with_error_on_batch(mut self, batch: u32) -> SpooledReport {
            self.test_error_on_batch = Some(batch);
            self
        }

        /// Make the reader's blocking hop panic on `batch`.
        fn with_panic_on_batch(mut self, batch: u32) -> SpooledReport {
            self.test_panic_on_batch = Some(batch);
            self
        }
    }

    /// Wait (bounded) for the spool budget to fall back to zero.
    ///
    /// Release is ASYNCHRONOUS by design: the response-scoped reader task owns
    /// the spool handle, so the file and its reservation are freed when that
    /// task exits — strictly AFTER the last read, never during one. Tests
    /// therefore assert "still held now" (no premature release) and "zero
    /// within a bound" (no leak), rather than expecting an instantaneous drop.
    async fn await_budget_release(budget: &Arc<ByteBudget>, within: Duration) {
        let deadline = std::time::Instant::now() + within;
        while budget.used() != 0 && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            budget.used(),
            0,
            "spool budget must be released once the reader task exits",
        );
    }

    /// Drain a streamed response body fully into one buffer.
    async fn collect_body(resp: Response) -> Vec<u8> {
        use futures_util::StreamExt;
        let mut stream = resp.into_body().into_data_stream();
        let mut out = Vec::new();
        while let Some(chunk) = stream.next().await {
            out.extend_from_slice(&chunk.expect("body chunk"));
        }
        out
    }

    /// A writer that accepts only `chunk` bytes per call, so a full slice takes
    /// several short writes. Models pipes / sockets / a full disk backing off.
    struct ShortWriter {
        buf: Vec<u8>,
        chunk: usize,
    }
    impl Write for ShortWriter {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            let n = self.chunk.min(data.len());
            self.buf.extend_from_slice(&data[..n]);
            Ok(n)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn short_writes_charge_the_budget_exactly_the_spool_length() {
        use std::io::Write as _;
        let budget = ByteBudget::new(1024);
        let mut reservation = SpoolReservation::new(budget.clone());
        let payload = vec![b'x'; 500];
        {
            let mut cw = CountingWriter {
                inner: ShortWriter {
                    buf: Vec::new(),
                    chunk: 7,
                }, // dribble 7 at a time
                written: 0,
                max: u64::MAX,
                over: false,
                reservation: &mut reservation,
                capacity_over: false,
                exceeds_total_capacity: false,
                cancel: &CancellationToken::new(),
                cancelled: false,
            };
            // A single logical write of 500 bytes takes ~72 short writes of 7.
            // `write_all` retries the remainder each time.
            cw.write_all(&payload)
                .expect("write_all completes over short writes");
            assert_eq!(cw.written, 500, "all bytes are written");
            assert_eq!(
                cw.inner.buf.len(),
                500,
                "the sink received exactly the payload"
            );
        }
        // The charge equals the real spool length — never the sum of the
        // (many) reserved-then-refunded slice lengths.
        assert_eq!(
            reservation.reserved, 500,
            "the reservation holds exactly the written bytes, not the retried sum",
        );
        assert_eq!(
            budget.used(),
            500,
            "used() equals the spool length; retried bytes are not double-counted",
        );
        drop(reservation);
        assert_eq!(budget.used(), 0, "drop returns everything");
    }

    #[test]
    fn refund_never_underflows_below_what_is_held() {
        let budget = ByteBudget::new(100);
        let mut r = SpoolReservation::new(budget.clone());
        assert!(r.grow(40));
        // Refunding more than held gives back only what is held.
        r.refund(1000);
        assert_eq!(r.reserved, 0);
        assert_eq!(budget.used(), 0);
    }

    /// TEMPORARY: another response holds the space. Retrying is right.
    #[test]
    fn capacity_lost_to_another_response_is_reported_as_temporary() {
        // Two ~602-byte payloads against a 1024-byte budget. Neither exceeds the
        // budget on its own — the second only fails because the first is alive.
        let payload = "x".repeat(600);
        let budget = ByteBudget::new(1024);

        let first = spool_report(
            &payload,
            u64::MAX,
            budget.clone(),
            ByteBudget::new(u64::MAX),
            &CancellationToken::new(),
        )
        .expect("first fits");
        match spool_report(
            &payload,
            u64::MAX,
            budget.clone(),
            ByteBudget::new(u64::MAX),
            &CancellationToken::new(),
        ) {
            Err(SpoolError::Capacity) => {}
            other => panic!(
                "contention with another response is TEMPORARY and must stay \
                 retryable, got {}",
                spool_err_label(&other)
            ),
        }
        drop(first);
        // Proof it was temporary: with the space back, the same payload spools.
        let second = spool_report(
            &payload,
            u64::MAX,
            budget.clone(),
            ByteBudget::new(u64::MAX),
            &CancellationToken::new(),
        )
        .expect("the same report fits once the space is returned");
        drop(second);
        assert_eq!(budget.used(), 0);
    }

    /// PERMANENT: one report is larger than the whole spool. Retrying is a loop.
    #[test]
    fn a_report_larger_than_the_whole_spool_is_reported_as_permanent() {
        // Nothing else is in flight — the budget is completely free — and the
        // report still cannot fit. It never will.
        let payload = "z".repeat(4096);
        let budget = ByteBudget::new(1024);
        assert_eq!(budget.used(), 0, "the budget starts empty: no contention");

        match spool_report(
            &payload,
            u64::MAX,
            budget.clone(),
            ByteBudget::new(u64::MAX),
            &CancellationToken::new(),
        ) {
            Err(SpoolError::ExceedsSpoolCapacity(cap)) => {
                assert_eq!(cap, 1024, "the error carries the capacity it exceeded");
            }
            other => panic!(
                "a report that cannot fit an EMPTY budget must not be reported as \
                 retryable capacity contention, got {}",
                spool_err_label(&other)
            ),
        }
        assert_eq!(budget.used(), 0, "the failed attempt leaks no reservation");

        // And it stays permanent however many times it is retried.
        for _ in 0..3 {
            assert!(matches!(
                spool_report(
                    &payload,
                    u64::MAX,
                    budget.clone(),
                    ByteBudget::new(u64::MAX),
                    &CancellationToken::new(),
                ),
                Err(SpoolError::ExceedsSpoolCapacity(_))
            ));
        }
    }

    /// The startup resolution: an unsatisfiable per-report cap is clamped, and
    /// says so, instead of admitting reports that can never spool.
    #[test]
    fn the_report_cap_is_resolved_against_the_spool_it_must_fit_in() {
        // Fits: left alone, no warning.
        let (effective, reason) = resolve_encoded_report_cap(512, 1024);
        assert_eq!(effective, 512);
        assert!(reason.is_none(), "a satisfiable cap is not touched");

        // Exactly equal: still satisfiable.
        let (effective, reason) = resolve_encoded_report_cap(1024, 1024);
        assert_eq!(effective, 1024);
        assert!(reason.is_none());

        // Larger than the spool: clamped, with a reason naming both knobs, so
        // the operator can act instead of guessing.
        let (effective, reason) = resolve_encoded_report_cap(8192, 1024);
        assert_eq!(effective, 1024, "clamped to what can actually be spooled");
        let reason = reason.expect("an unsatisfiable cap must be explained");
        assert!(
            reason.contains("MUUNDO_MAX_ENCODED_REPORT_BYTES"),
            "{reason}"
        );
        assert!(reason.contains("MUUNDO_MAX_SPOOL_BYTES"), "{reason}");
    }

    #[test]
    fn spool_budget_bounds_aggregate_usage_and_releases_on_drop() {
        // Two spooled responses share one small budget: the second is rejected
        // with `Capacity` while the first is alive, and admitted once the first
        // drops (its reservation returns to the pool). Exercises reserve-while-
        // encoding + exact release.
        let payload = "x".repeat(600); // ~602 encoded bytes as a JSON string
        let budget = ByteBudget::new(1024);

        let first = spool_report(
            &payload,
            u64::MAX,
            budget.clone(),
            ByteBudget::new(u64::MAX),
            &CancellationToken::new(),
        )
        .expect("first fits");
        assert!(budget.used() >= 600, "reservation grows with the encoder");
        match spool_report(
            &payload,
            u64::MAX,
            budget.clone(),
            ByteBudget::new(u64::MAX),
            &CancellationToken::new(),
        ) {
            Err(SpoolError::Capacity) => {}
            other => panic!(
                "second spool must hit Capacity, got {}",
                spool_err_label(&other)
            ),
        }
        // The FAILED attempt must not leak: after dropping the first response,
        // the ONLY reservation in the pool was the first's, so usage returns to
        // exactly zero.
        drop(first);
        assert_eq!(
            budget.used(),
            0,
            "budget fully released after drop; a rejected spool leaks nothing",
        );
        // With capacity back, the same payload now spools.
        let second = spool_report(
            &payload,
            u64::MAX,
            budget.clone(),
            ByteBudget::new(u64::MAX),
            &CancellationToken::new(),
        )
        .expect("fits after release");
        drop(second);
        assert_eq!(budget.used(), 0);
    }

    #[test]
    fn spool_budget_holds_under_concurrent_reports() {
        // N threads race to spool against a budget sized for exactly TWO
        // payloads: at no point can aggregate usage exceed capacity, successes
        // hold their share until dropped, and every reservation returns.
        let payload = "y".repeat(500); // ~502 encoded bytes
        let budget = ByteBudget::new(1100); // fits 2, not 3
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(4));

        let handles: Vec<_> = (0..4)
            .map(|_| {
                let budget = budget.clone();
                let barrier = barrier.clone();
                let payload = payload.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    spool_report(
                        &payload,
                        u64::MAX,
                        budget,
                        ByteBudget::new(u64::MAX),
                        &CancellationToken::new(),
                    )
                    .ok()
                })
            })
            .collect();
        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        let successes = results.iter().filter(|r| r.is_some()).count();
        assert!(
            successes <= 2,
            "the aggregate budget admits at most two concurrent spools, got {successes}",
        );
        assert!(
            budget.used() <= 1100,
            "aggregate usage never exceeds capacity: {}",
            budget.used(),
        );
        drop(results);
        assert_eq!(
            budget.used(),
            0,
            "all reservations return once responses drop"
        );
    }

    /// Every refusal this server can answer is explained in the published
    /// reference.
    ///
    /// A code is a promise to whoever integrates: they compare it, branch on
    /// it, alert on it. One that comes back from the server and appears nowhere
    /// in the documentation is a promise nobody can keep — and the first thing
    /// they do is go back to matching the sentence, which is what the code
    /// exists to stop.
    #[test]
    fn every_refusal_code_is_in_the_published_reference() {
        let reference = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../docs/REFERENCE.md"),
        )
        .expect("the published reference is beside this crate");
        // Flattened: a phrase that wraps across two lines is one phrase to a
        // reader and two to a naive `contains`.
        let flat = reference.split_whitespace().collect::<Vec<_>>().join(" ");

        for refusal in Refusal::all() {
            assert!(
                flat.contains(&format!("`{}`", refusal.code())),
                "the reference does not explain the refusal code `{}`",
                refusal.code(),
            );
            assert!(
                refusal
                    .code()
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c == '_'),
                "a code must stay comparable as a plain token: {}",
                refusal.code(),
            );
        }

        // No two refusals share a spelling — a duplicate would silently merge
        // two answers a caller is meant to tell apart.
        let mut seen = std::collections::HashSet::new();
        for refusal in Refusal::all() {
            assert!(
                seen.insert(refusal.code()),
                "two refusals spell themselves `{}`",
                refusal.code(),
            );
        }
    }

    /// Every refusal answers a code, not just the ones somebody remembered.
    ///
    /// `reason` was `Option` for a day, and the value of a field that is there
    /// *sometimes* is nearly zero: a client cannot branch on it without also
    /// keeping the prose-matching it was meant to replace. There is now no
    /// constructor that omits it, so this asserts the shape end to end rather
    /// than the type.
    #[tokio::test]
    async fn every_refusal_carries_its_code_on_the_wire() {
        let reference = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../docs/REFERENCE.md"),
        )
        .expect("the published reference is beside this crate");
        let published = reference.split_whitespace().collect::<Vec<_>>().join(" ");

        // Unauthenticated, malformed, and a root nobody may analyse: three
        // different doors, one shape.
        for (label, key, body) in [
            ("no key", None, r#"{"root":"/tmp"}"#),
            (
                "unknown field",
                Some("secret"),
                r#"{"root":"/tmp","languages_":["rust"]}"#,
            ),
            ("root outside", Some("secret"), r#"{"root":"/etc"}"#),
            (
                "root that does not exist",
                Some("secret"),
                r#"{"root":"/tmp/muundo-no-such-root-at-all"}"#,
            ),
        ] {
            let (status, body) = post_analyze_full(test_app(Some("secret")), key, body).await;
            assert!(status.is_client_error(), "{label}: {status} {body}");
            let envelope: serde_json::Value =
                serde_json::from_str(&body).unwrap_or_else(|e| panic!("{label}: {e} in {body}"));
            let reason = envelope["reason"]
                .as_str()
                .unwrap_or_else(|| panic!("{label} answered no code: {body}"));
            // Against the PUBLISHED list, not against this file's enum: a
            // refusal the engine names (`root_outside_boundary`) is answered
            // from its vocabulary, and both end up in the same table — which is
            // the only place a caller can look them up.
            assert!(
                published.contains(&format!("`{reason}`")),
                "{label} answered a code the reference does not explain: {reason}",
            );
        }
    }

    /// An engine failure carrying a path on this machine must reach the caller
    /// without it.
    ///
    /// The body used to be the error's `Display`, which interpolates whatever
    /// the failure carried — and what an engine failure carries is a canonical
    /// root, or the file a parse died in. A caller who could provoke one read
    /// the server's directory layout off the answer, under a contract that says
    /// no refusal names a path. The sentinel below is what such a path looks
    /// like; it must be in the log and nowhere else.
    #[test]
    fn an_engine_failure_never_carries_a_path_into_the_body() {
        const SENTINEL: &str = "/srv/muundo-workspace/customer-42/secret-project";

        for (label, error, expected_status) in [
            (
                "a parse that died in a file",
                muundo_core::Error::parse_at(
                    std::path::Path::new(&format!("{SENTINEL}/src/main.rs")),
                    format!("{SENTINEL}/src/main.rs: unexpected byte"),
                ),
                StatusCode::INTERNAL_SERVER_ERROR,
            ),
            (
                "a root that would not resolve",
                muundo_core::Error::refused(
                    std::path::Path::new(SENTINEL),
                    SkipReason::UnresolvablePath,
                    format!("Cannot resolve root path '{SENTINEL}': No such file or directory"),
                ),
                StatusCode::INTERNAL_SERVER_ERROR,
            ),
            (
                "a filesystem failure",
                muundo_core::Error::IoError(std::io::Error::other(format!(
                    "{SENTINEL}: input/output error"
                ))),
                StatusCode::INTERNAL_SERVER_ERROR,
            ),
            (
                "a workload over a ceiling",
                muundo_core::Error::LimitExceeded {
                    kind: muundo_core::LimitKind::FileCount,
                    detail: format!("under {SENTINEL}: too many files"),
                },
                StatusCode::PAYLOAD_TOO_LARGE,
            ),
        ] {
            // The error DOES carry it — otherwise this test proves nothing
            // about the mapping.
            assert!(
                error.to_string().contains(SENTINEL) || error.code() == "unresolvable_path",
                "{label}: the fixture must carry the path",
            );

            let (status, body) = engine_refusal(expected_status, &error);
            assert_eq!(status, expected_status, "{label}: the status does not move");
            let wire = serde_json::to_string(&body.0).expect("the envelope serializes");
            assert!(
                !wire.contains(SENTINEL),
                "{label}: the response names a path on this machine: {wire}",
            );
            assert!(
                !wire.contains("/srv/"),
                "{label}: nor any part of one: {wire}",
            );
            assert_eq!(
                body.0.reason,
                error.code(),
                "{label}: the code is the engine's own",
            );
            assert!(
                !body.0.error.is_empty(),
                "{label}: and a caller is still told something",
            );
        }
    }

    /// A panic in the analysis thread must not describe the server either.
    ///
    /// A `JoinError` for a panic carries the panic's own message, and a panic
    /// message is written by whichever `expect` failed — routinely with the
    /// path it was working on. Interpolating it made the one answer that means
    /// "something in this server broke" the one that said where the server
    /// keeps its files, past every other refusal that had been made path-free.
    #[tokio::test]
    async fn a_panicking_analysis_never_carries_a_path_into_the_body() {
        const SENTINEL: &str = "/srv/muundo-workspace/customer-42/secret-project";

        // A real `JoinError`, from a real panic, carrying a real path — built
        // the way the handler gets one so the test cannot drift from it.
        let join_err = tokio::task::spawn_blocking(|| {
            panic!("cannot read {SENTINEL}/src/main.rs");
        })
        .await
        .expect_err("the task panicked");
        assert!(
            join_err.to_string().contains(SENTINEL),
            "the fixture must carry the path, or this test proves nothing: {join_err}",
        );

        let (status, body) = task_failure(&join_err);
        assert_eq!(
            status,
            StatusCode::INTERNAL_SERVER_ERROR,
            "the status does not move",
        );
        assert_eq!(body.0.reason, "internal_error", "nor the code");
        let wire = serde_json::to_string(&body.0).expect("the envelope serializes");
        assert!(
            !wire.contains(SENTINEL),
            "the response names a path on this machine: {wire}",
        );
        assert!(!wire.contains("/srv/"), "nor any part of one: {wire}");
        assert!(
            !body.0.error.is_empty(),
            "and a caller is still told something",
        );
    }

    /// Nor does the middleware chain's catch-all.
    ///
    /// Whatever reaches it was written by a layer, and which layers are in the
    /// chain changes over time — so nobody at that point decides what is in the
    /// string. The two answers it CAN give with certainty (a timeout, no
    /// capacity) are fixed sentences already; this is the third.
    #[tokio::test]
    async fn a_guard_chain_failure_never_carries_a_path_into_the_body() {
        const SENTINEL: &str = "/srv/muundo-workspace/customer-42/secret-project";

        let err: BoxError = Box::new(std::io::Error::other(format!(
            "layer gave up on {SENTINEL}/src/main.rs"
        )));
        assert!(
            err.to_string().contains(SENTINEL),
            "the fixture must carry the path, or this test proves nothing",
        );

        let (status, body) = handle_analyze_guard_error(err).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body.0.reason, "internal_error");
        let wire = serde_json::to_string(&body.0).expect("the envelope serializes");
        assert!(
            !wire.contains(SENTINEL),
            "the response names a path: {wire}"
        );
        assert!(!wire.contains("/srv/"), "nor any part of one: {wire}");

        // And the two it answers with certainty keep their own codes.
        let (status, body) =
            handle_analyze_guard_error(Box::new(tower::timeout::error::Elapsed::new())).await;
        assert_eq!(status, StatusCode::REQUEST_TIMEOUT);
        assert_eq!(body.0.reason, "analysis_timeout");
    }

    /// A skip carrying a containment CODE is a security refusal; every other
    /// code — and the wording of any sentence — is ordinary partiality.
    #[test]
    fn containment_rejection_discriminated_from_benign_skips() {
        let dir = std::env::temp_dir().join(format!(
            "muundo-classify-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let options = AnalyzeOptions {
            root: dir.clone(),
            ..Default::default()
        };
        let mut report = analyze_with_cancel(&options, &CancellationToken::new()).unwrap();

        let skip = |code: SkipReason| SkippedFile::new("x.py", code, code.public_reason());

        for code in [
            SkipReason::ContainmentEscape,
            SkipReason::ContainmentSwap,
            SkipReason::ContainmentOpenRefused,
        ] {
            report.skipped_files = vec![skip(code)];
            assert!(
                containment_rejection(&report).is_some(),
                "{} is a security refusal",
                code.code()
            );
        }

        // Benign partiality must NOT be treated as a security rejection — a
        // broken symlink in a checkout included.
        for code in [
            SkipReason::ParseError,
            SkipReason::NestedTooDeep,
            SkipReason::FileTooLarge,
            SkipReason::UnresolvablePath,
            SkipReason::DuplicateAlias,
            SkipReason::MountBoundary,
            SkipReason::NotARegularFile,
            SkipReason::UnnamablePath,
            SkipReason::Unreadable,
            SkipReason::DiscoveryError,
        ] {
            report.skipped_files = vec![skip(code)];
            assert!(
                containment_rejection(&report).is_none(),
                "{} is ordinary partiality",
                code.code()
            );
        }

        // The SENTENCE decides nothing: a benign skip whose prose happens to
        // say "containment" used to be a 422.
        report.skipped_files = vec![SkippedFile::new(
            "x.py",
            SkipReason::ParseError,
            "parse error: unexpected token `containment`",
        )];
        assert!(containment_rejection(&report).is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn constant_time_eq_correctness() {
        assert!(constant_time_eq(b"s3cr3t-key", b"s3cr3t-key"));
        assert!(!constant_time_eq(b"s3cr3t-key", b"s3cr3t-keX"));
        assert!(!constant_time_eq(b"s3cr3t-key", b"different-length"));
        assert!(!constant_time_eq(b"", b"x"));
        assert!(constant_time_eq(b"", b""));
    }

    /// Dropping an `AbortOnDrop` wrapper before the task resolves must abort
    /// the underlying `JoinHandle`. This is the mechanism `/analyze` relies
    /// on: when the tower timeout elapses and cancels the handler future,
    /// the analysis task must be aborted rather than silently detached.
    #[tokio::test]
    async fn abort_on_drop_aborts_pending_task() {
        let reached_end = Arc::new(AtomicBool::new(false));
        let reached_end_clone = reached_end.clone();

        let handle = tokio::spawn(async move {
            // Long enough that it cannot finish before we drop the guard.
            tokio::time::sleep(Duration::from_secs(30)).await;
            reached_end_clone.store(true, Ordering::SeqCst);
        });

        let guard = AbortOnDrop::new(handle);
        // Simulate the handler future being dropped (tower timeout, etc.).
        drop(guard);

        // Give the runtime a moment to observe the abort.
        tokio::time::sleep(Duration::from_millis(50)).await;

        assert!(
            !reached_end.load(Ordering::SeqCst),
            "AbortOnDrop must prevent the pending task from running to completion",
        );
    }

    /// When the wrapped task resolves normally, `AbortOnDrop` must not call
    /// `abort()` on the already-completed handle. We assert this indirectly
    /// by checking that the future yields the task's real output.
    #[tokio::test]
    async fn abort_on_drop_returns_task_result_when_completed() {
        let handle = tokio::spawn(async { 7u32 });
        let got = AbortOnDrop::new(handle).await.expect("task must complete");
        assert_eq!(got, 7);
    }

    /// Documented behavior check referenced in the module docs: dropping the
    /// handler future *after* a `spawn_blocking` closure has started running
    /// cannot forcibly stop the synchronous CPU work — that is a hard tokio
    /// constraint. `AbortOnDrop` still fires `abort()`, which detaches the
    /// handle from the runtime's join path; fully stopping the work itself
    /// requires cooperative cancellation inside `analyze()`. This test pins
    /// that behavior so nobody assumes otherwise.
    #[tokio::test]
    async fn abort_on_drop_cannot_interrupt_running_spawn_blocking() {
        let started = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(AtomicBool::new(false));
        let started_c = started.clone();
        let finished_c = finished.clone();

        let handle = tokio::task::spawn_blocking(move || {
            started_c.store(true, Ordering::SeqCst);
            // Short synchronous busy-sleep to simulate CPU-bound work.
            std::thread::sleep(Duration::from_millis(150));
            finished_c.store(true, Ordering::SeqCst);
        });

        // Wait until the closure is actually running on a blocking thread.
        while !started.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }

        let guard = AbortOnDrop::new(handle);
        drop(guard);

        // The blocking closure keeps running to completion despite abort.
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            finished.load(Ordering::SeqCst),
            "spawn_blocking work already in progress is not forcibly interruptible; \
             fully stopping analysis requires cooperative cancellation inside analyze()",
        );
    }

    /// Dropping the guard must trip the paired cooperative cancellation token
    /// *before* aborting the handle. This is the bridge that lets a
    /// timed-out request stop analysis that is already running on a
    /// blocking thread (where `abort()` alone cannot forcibly interrupt
    /// it).
    #[tokio::test]
    async fn abort_on_drop_trips_cancel_token_on_drop() {
        let cancel = CancellationToken::new();
        let observed = cancel.clone();
        assert!(!observed.is_cancelled());

        // Pending task — we only care that the guard fires its drop logic.
        let handle = tokio::spawn(async {
            tokio::time::sleep(Duration::from_secs(30)).await;
        });
        let guard = AbortOnDrop::with_cancel(handle, cancel);
        drop(guard);

        assert!(
            observed.is_cancelled(),
            "AbortOnDrop::with_cancel must trip its paired token when dropped; \
             this is what lets timed-out /analyze requests stop running analysis",
        );
    }

    /// A cancellation that arrives **while a large file is actively being parsed
    /// and walked** interrupts the analysis mid-flight and releases the
    /// concurrency permit promptly — it is not held until the whole file would
    /// have finished.
    ///
    /// This is a *synchronized* test, not a pre-trip: we first measure a full
    /// uncancelled run of a single ~1.6 MiB source file to learn its baseline
    /// duration, then a second run bound to a permit is cancelled after a slice
    /// of that known window has elapsed. Because the cancel fires strictly inside
    /// `[0, full]`, the analysis is *guaranteed* to still be mid parse/walk when
    /// tripped, exercising the within-file cancellation path (parse progress
    /// callback + `walk_tree*` polling), not merely the between-files boundary.
    #[tokio::test]
    async fn cancel_mid_parse_interrupts_and_releases_permit_promptly() {
        use std::sync::Arc;
        use std::time::Instant;
        use tokio::sync::Semaphore;

        let dir =
            std::env::temp_dir().join(format!("muundo-permit-{}-{}", std::process::id(), line!()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // One large file (just under the 2 MiB default per-file cap) so the
        // expensive work lives WITHIN a single file's parse + walk passes.
        let mut src = String::with_capacity(1_700_000);
        src.push_str("def base(x):\n    return x\n\n");
        for i in 0..26_000 {
            src.push_str(&format!(
                "def f_{0}(a, b):\n    y = a + b\n    return base(y) + {0}\n\n",
                i
            ));
        }
        std::fs::write(dir.join("big.py"), &src).unwrap();
        let opts = AnalyzeOptions {
            root: dir.clone(),
            ..Default::default()
        };

        // 1) Baseline: a full, uncancelled run establishes how long the analysis
        //    of this file takes. If it is too fast, the test cannot meaningfully
        //    distinguish "interrupted" from "ran to completion".
        let full_opts = opts.clone();
        let full_start = Instant::now();
        let full = tokio::task::spawn_blocking(move || {
            let token = CancellationToken::new();
            analyze_with_cancel(&full_opts, &token)
        })
        .await
        .unwrap();
        let full_elapsed = full_start.elapsed();
        assert!(full.is_ok(), "baseline (uncancelled) run must succeed");
        assert!(
            full_elapsed >= Duration::from_millis(60),
            "baseline too fast ({full_elapsed:?}) to be a meaningful cancellation test",
        );

        // 2) Cancelled run: bind a single permit to the blocking analysis exactly
        //    like the handler, then trip the token after a slice of the known run
        //    window — a synchronized cancel while the parse/walk is in-flight.
        let permits = Arc::new(Semaphore::new(1));
        let cancel = CancellationToken::new();
        let task_cancel = cancel.clone();
        let run_opts = opts.clone();
        let permit = permits.clone().acquire_owned().await.unwrap();
        let cancel_start = Instant::now();
        let join = tokio::task::spawn_blocking(move || {
            let _permit = permit; // released only when this thread exits
            analyze_with_cancel(&run_opts, &task_cancel)
        });

        // Fire a quarter of the way into the known window: provably before the run
        // would finish, so the analysis is still parsing/walking when cancelled.
        tokio::time::sleep(full_elapsed / 4).await;
        cancel.cancel();
        let result = join.await.unwrap();
        let cancel_elapsed = cancel_start.elapsed();

        assert!(
            matches!(result, Err(muundo_core::Error::Cancelled)),
            "in-flight analysis must unwind as Cancelled, got {:?}",
            result.map(|_| "Ok"),
        );
        // Prompt exit: the cancelled run stops well short of a full run. If the
        // walk/parse ignored the token it would run to ~full_elapsed instead.
        assert!(
            cancel_elapsed < full_elapsed * 3 / 4,
            "cancel must cut the run short: cancelled in {cancel_elapsed:?} vs full {full_elapsed:?}",
        );

        // The permit is free again promptly — a fresh acquire succeeds at once.
        // The 5 s timeout IS the assertion: it succeeds only if the permit was
        // released. A second check on how long the acquire took added nothing —
        // the timeout already proved release — and turned a busy machine into a
        // failure. Under `cargo mutants` such a failure is scored as "the mutant
        // was caught", so the measurement over-reports coverage.
        let second = tokio::time::timeout(Duration::from_secs(5), permits.acquire_owned()).await;
        assert!(
            second.is_ok(),
            "permit must be released after cancellation, not held for the file's full run",
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Companion to the mid-parse test above, but the cancellation lands during
    /// the POST-PARSE AST passes — TypeScript Request-shape promotion and
    /// cyclomatic computation — which walk the retained trees on the analyzer's
    /// own thread. Those passes are now under a `CancelScope`, so an in-flight
    /// timeout must still unwind promptly as `Cancelled` and release the permit,
    /// not run the whole post-parse pipeline to completion.
    ///
    /// The workspace is TypeScript with a shared Request-shaped interface each
    /// handler imports (drives promotion's cross-file re-walk) and many branchy
    /// functions (drives cyclomatic), so a large share of the run is post-parse.
    #[tokio::test]
    async fn cancel_during_post_parse_releases_permit_promptly() {
        use std::sync::Arc;
        use std::time::Instant;
        use tokio::sync::Semaphore;

        let dir = std::env::temp_dir().join(format!(
            "muundo-postparse-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Shared Request-shaped interface — importing it makes each handler file
        // eligible for cross-file promotion (a full re-walk per TS file).
        std::fs::write(
            dir.join("types.ts"),
            "export interface AuthedRequest { body: any; query: any; user: string; }\n",
        )
        .unwrap();
        for f in 0..60 {
            let mut src = String::from("import { AuthedRequest } from './types';\n\n");
            for i in 0..40 {
                // Branchy body → cyclomatic work; req.body access → state-flow work.
                src.push_str(&format!(
                    "export function handler_{f}_{i}(req: AuthedRequest, n: number) {{\n\
                     \x20 const v = req.body;\n\
                     \x20 if (n > {i}) {{ return v.a; }}\n\
                     \x20 for (let k = 0; k < n; k++) {{ if (v.b) {{ return k; }} }}\n\
                     \x20 return v.c ?? n;\n\
                     }}\n\n"
                ));
            }
            std::fs::write(dir.join(format!("h_{f}.ts")), &src).unwrap();
        }
        let opts = AnalyzeOptions {
            root: dir.clone(),
            ..Default::default()
        };

        // Baseline: a full, uncancelled run.
        let full_opts = opts.clone();
        let full_start = Instant::now();
        let full = tokio::task::spawn_blocking(move || {
            let token = CancellationToken::new();
            analyze_with_cancel(&full_opts, &token)
        })
        .await
        .unwrap();
        let full_elapsed = full_start.elapsed();
        assert!(full.is_ok(), "baseline (uncancelled) run must succeed");
        assert!(
            full_elapsed >= Duration::from_millis(60),
            "baseline too fast ({full_elapsed:?}) to be a meaningful cancellation test",
        );

        // Cancelled run bound to a single permit, exactly like the handler; trip
        // the token a slice into the known window so the analysis is provably
        // still working (parse or post-parse) when cancelled.
        let permits = Arc::new(Semaphore::new(1));
        let cancel = CancellationToken::new();
        let task_cancel = cancel.clone();
        let run_opts = opts.clone();
        let permit = permits.clone().acquire_owned().await.unwrap();
        let cancel_start = Instant::now();
        let join = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            analyze_with_cancel(&run_opts, &task_cancel)
        });

        tokio::time::sleep(full_elapsed / 4).await;
        cancel.cancel();
        let result = join.await.unwrap();
        let cancel_elapsed = cancel_start.elapsed();

        assert!(
            matches!(result, Err(muundo_core::Error::Cancelled)),
            "in-flight analysis must unwind as Cancelled, got {:?}",
            result.map(|_| "Ok"),
        );
        assert!(
            cancel_elapsed < full_elapsed * 3 / 4,
            "cancel must cut the run short: cancelled in {cancel_elapsed:?} vs full {full_elapsed:?}",
        );

        // The 5 s timeout IS the assertion: it succeeds only if the permit was
        // released. A second check on how long the acquire took added nothing —
        // the timeout already proved release — and turned a busy machine into a
        // failure. Under `cargo mutants` such a failure is scored as "the mutant
        // was caught", so the measurement over-reports coverage.
        let second = tokio::time::timeout(Duration::from_secs(5), permits.acquire_owned()).await;
        assert!(
            second.is_ok(),
            "permit must be released after cancellation, not held for the full post-parse run",
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Post-spool lifecycle: the response body holds its DISK-budget share (the
    /// spooled bytes) until dropped — while the analysis MEMORY permit was
    /// already returned at blocking-thread exit and is NOT part of the body.
    #[tokio::test]
    async fn body_holds_disk_budget_not_the_memory_permit() {
        // The spooled report holds its disk share while the body is alive…
        let budget = ByteBudget::new(u64::MAX);
        let payload = b"{\"repository_name\":\"x\"}";
        let spooled = SpooledReport::for_test_with_budget(payload, budget.clone());
        let resp = json_report_response(
            spooled,
            Duration::from_secs(3600),
            Duration::from_secs(7200),
        );
        assert_eq!(
            budget.used(),
            payload.len() as u64,
            "disk budget stays reserved while the response body is alive",
        );

        // …and releases it once the reader task notices the body is gone.
        drop(resp);
        await_budget_release(&budget, Duration::from_secs(5)).await;
    }

    /// A slow/stalled client that never consumes the response body must not hold
    /// its spooled bytes past the transmission deadline: the background timer
    /// releases the disk-budget share even while the body is still alive/unread.
    #[tokio::test(start_paused = true)]
    async fn body_transmission_deadline_releases_the_spool_for_a_slow_client() {
        let budget = ByteBudget::new(u64::MAX);
        let spooled =
            SpooledReport::for_test_with_budget(b"{\"repository_name\":\"x\"}", budget.clone());
        let deadline = Duration::from_secs(30);
        // Build the response but NEVER consume/drop it — model a stalled client.
        let resp = json_report_response(spooled, deadline, Duration::from_secs(3600));

        // Before the deadline the spool share is still held.
        assert!(
            budget.used() > 0,
            "spool capacity is reserved while the body is in flight, before the deadline",
        );

        // Advance PAST the deadline (paused clock auto-advances through the timer's
        // sleep, running the release task) without touching the response.
        tokio::time::sleep(deadline + Duration::from_secs(1)).await;

        // The share is released by the DEADLINE TIMER even though the body was
        // never read or dropped — the reservation is bounded by the deadline.
        assert_eq!(
            budget.used(),
            0,
            "the deadline timer must release the spool for an unconsumed body",
        );

        drop(resp);
    }

    /// The deadline must drop BOTH the spooled report handle AND the permit —
    /// not just the reservation — for a large body that is never polled, and do
    /// so before any other response is admitted against the spool budget. The
    /// budget release is the cross-platform observable that the handle (and
    /// with it the OS-reclaimed anonymous file) was dropped.
    #[tokio::test(start_paused = true)]
    async fn body_deadline_drops_the_whole_payload_for_a_stalled_client() {
        // A LARGE spooled payload (many chunks), never polled, drawing on an
        // observable budget.
        let payload = vec![b'x'; 4 * 1024 * 1024];
        let budget = ByteBudget::new(u64::MAX);
        let spooled = SpooledReport::for_test_with_budget(&payload, budget.clone());
        assert_eq!(
            budget.used(),
            payload.len() as u64,
            "spool holds its reservation"
        );

        let deadline = Duration::from_secs(30);
        let resp = json_report_response(spooled, deadline, Duration::from_secs(3600)); // NEVER polled

        // Before the deadline: the spooled report is retained.
        assert!(
            budget.used() > 0,
            "spooled report retained before the deadline"
        );

        // Advance past the deadline without touching the response.
        tokio::time::sleep(deadline + Duration::from_secs(1)).await;

        // The WHOLE payload (file handle + budget share) is released by the
        // deadline timer, before another response is admitted.
        assert_eq!(
            budget.used(),
            0,
            "the spooled report handle must be dropped at the deadline (budget released)",
        );

        drop(resp);
    }

    /// A HEALTHY but slow download — every chunk arriving within the idle
    /// window — must survive far beyond the initial timeout value: the idle
    /// timer resets on progress, so total transfer time is unbounded by it.
    #[tokio::test(start_paused = true)]
    async fn progressing_download_survives_beyond_the_initial_idle_timeout() {
        use futures_util::StreamExt;

        let budget = ByteBudget::new(u64::MAX);
        // 6 chunks of a slow-but-steady download.
        let spooled =
            SpooledReport::for_test_with_budget(&vec![b'p'; 6 * BODY_CHUNK_BYTES], budget.clone());
        let idle = Duration::from_secs(30);
        let resp = json_report_response(spooled, idle, Duration::from_secs(3600));
        let mut stream = resp.into_body().into_data_stream();

        // Each chunk arrives 25s apart: total transfer 150s >> the 30s idle
        // window that would have killed a FIXED-deadline body long ago.
        for i in 0..6 {
            let chunk = stream
                .next()
                .await
                .unwrap_or_else(|| panic!("chunk {i} present"))
                .unwrap_or_else(|e| panic!("chunk {i} must not time out: {e}"));
            assert!(!chunk.is_empty());
            tokio::time::sleep(Duration::from_secs(25)).await;
        }
        assert!(
            stream.next().await.is_none(),
            "body ends cleanly after 6 chunks"
        );
        assert_eq!(
            budget.used(),
            0,
            "spool released after the full slow download"
        );
    }

    /// The HARD ceiling still bounds a technically-progressing trickle: even
    /// with polls inside every idle window, the body expires at the hard cap.
    #[tokio::test(start_paused = true)]
    async fn hard_ceiling_bounds_a_progressing_trickle() {
        use futures_util::StreamExt;

        let budget = ByteBudget::new(u64::MAX);
        let spooled = SpooledReport::for_test_with_budget(
            &vec![b't'; 100 * BODY_CHUNK_BYTES],
            budget.clone(),
        );
        let idle = Duration::from_secs(30);
        let hard = Duration::from_secs(100);
        let resp = json_report_response(spooled, idle, hard);
        let mut stream = resp.into_body().into_data_stream();

        // Poll every 25s (inside each idle window) — pure trickle. The hard
        // ceiling at t=100s must still terminate the body with an error and
        // release the spool.
        let mut expired = false;
        for _ in 0..8 {
            match stream.next().await {
                Some(Ok(_)) => tokio::time::sleep(Duration::from_secs(25)).await,
                Some(Err(_)) => {
                    expired = true;
                    break;
                }
                None => break,
            }
        }
        assert!(
            expired,
            "the hard ceiling must terminate a progressing trickle"
        );
        assert_eq!(budget.used(), 0, "spool released at the hard ceiling");
        drop(stream);
    }

    /// Each emitted chunk is an INDEPENDENT copy read from the spool file — never
    /// a slice pinning the whole report. After one bounded chunk is emitted and
    /// kept alive, the deadline must reclaim the spooled report (budget released,
    /// handle dropped) while only that chunk remains.
    #[tokio::test(start_paused = true)]
    async fn deadline_reclaims_full_report_while_a_bounded_chunk_stays_alive() {
        use futures_util::StreamExt;

        // A multi-chunk spooled payload on an observable budget.
        let payload = vec![b'x'; 4 * 1024 * 1024];
        let budget = ByteBudget::new(u64::MAX);
        let spooled = SpooledReport::for_test_with_budget(&payload, budget.clone());

        let deadline = Duration::from_secs(30);
        let resp = json_report_response(spooled, deadline, Duration::from_secs(3600));

        // Emit exactly ONE bounded chunk and keep it alive.
        let mut stream = resp.into_body().into_data_stream();
        let chunk = stream.next().await.expect("a chunk").expect("ok chunk");
        assert!(chunk.len() <= BODY_CHUNK_BYTES, "chunk must be bounded");
        // The spooled report is still backed (more chunks remain).
        assert!(
            budget.used() > 0,
            "spooled report retained before the deadline"
        );

        // Trigger the idle expiry while the stream (and the remaining spool)
        // are alive. The emitted chunk was progress, so it reset the idle
        // window: worst-case expiry latency is < 2 × idle after the last poll.
        tokio::time::sleep(deadline * 2 + Duration::from_secs(1)).await;

        // The spooled report is reclaimed at the deadline (budget released) even
        // though the emitted chunk is STILL alive — the chunk owns an independent
        // copy read from disk and does not pin the report.
        assert_eq!(
            budget.used(),
            0,
            "the spooled report must be dropped at the deadline; the emitted chunk must not pin it",
        );
        assert!(!chunk.is_empty(), "the bounded chunk is still usable");
        drop(stream);
    }

    /// Encoding must run on the BLOCKING thread (not the async worker) with BOTH
    /// permits held across it, and the response body must stream from the SPOOLED
    /// file — so a large report never stalls the runtime. The MEMORY permit is
    /// held through analysis + encoding and RELEASED at blocking-thread exit
    /// (post-spool, RAM holds one chunk at most); the body then streams under
    /// the DISK budget only. The streamed body must reassemble to the exact
    /// serialized report.
    ///
    /// A single-worker runtime makes the point: the encoding happens in
    /// `spawn_blocking`, off that one async worker.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn serialization_runs_off_the_async_worker_under_capacity() {
        use std::sync::Arc;
        use tokio::sync::Semaphore;

        let dir =
            std::env::temp_dir().join(format!("muundo-serblk-{}-{}", std::process::id(), line!()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("m.py"), "def f():\n    return 1\n").unwrap();
        let options = AnalyzeOptions {
            root: dir.clone(),
            ..Default::default()
        };

        let weight = 4u32;
        let sem = Arc::new(Semaphore::new(weight as usize));
        let mem_permit = sem.clone().acquire_many_owned(weight).await.unwrap();
        let disk_budget = ByteBudget::new(u64::MAX);

        // Production shape: analyze AND spool inside spawn_blocking with the
        // memory permit held ACROSS both, then dropped at thread exit; the
        // async side receives only the spool handle.
        let async_thread = std::thread::current().id();
        let task_budget = disk_budget.clone();
        let (spooled, worker_thread) = tokio::task::spawn_blocking(move || {
            let _mem_permit = mem_permit; // held through analysis + encode
            let report = analyze_with_cancel(&options, &CancellationToken::new()).unwrap();
            let spooled = spool_report(
                &report,
                u64::MAX,
                task_budget,
                ByteBudget::new(u64::MAX),
                &CancellationToken::new(),
            )
            .expect("spool succeeds");
            (spooled, std::thread::current().id())
        })
        .await
        .unwrap();

        assert_ne!(
            worker_thread, async_thread,
            "encoding must run on a blocking thread, not the async worker",
        );
        // The memory permit was returned at thread exit — BEFORE streaming —
        // while the spooled bytes are guarded by the disk budget instead.
        assert!(
            sem.clone().try_acquire_many_owned(weight).is_ok(),
            "memory capacity must be free once analysis + encoding finished",
        );
        assert!(
            disk_budget.used() > 0,
            "the disk budget guards the spooled bytes"
        );

        // Drain the streamed body and confirm it reassembles to the serialized report.
        let resp = json_report_response(
            spooled,
            Duration::from_secs(3600),
            Duration::from_secs(7200),
        );
        let collected = collect_body(resp).await;
        let v: serde_json::Value = serde_json::from_slice(&collected).unwrap();
        assert!(
            v.get("repository_name").is_some(),
            "streamed report JSON: {v}"
        );
        assert_eq!(
            disk_budget.used(),
            0,
            "disk budget released once fully drained"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A payload that trips the request's token WHILE it is being written.
    ///
    /// Deterministic on purpose: the cancel happens between two elements of the
    /// same serialization, so the test never depends on a timer, a sleep or how
    /// fast the machine is. `tail` is the work that comes AFTER the cancel — a
    /// writer that ignores the token writes every byte of it.
    struct CancelsWhileSerializing<'a> {
        cancel: &'a CancellationToken,
        tail: usize,
    }

    impl Serialize for CancelsWhileSerializing<'_> {
        fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
            use serde::ser::SerializeSeq;
            let mut seq = s.serialize_seq(Some(2))?;
            seq.serialize_element("head")?;
            // The request goes away here — its timeout elapses, or the client
            // disconnects. Everything after this point is work for nobody.
            self.cancel.cancel();
            seq.serialize_element(&"x".repeat(self.tail))?;
            seq.end()
        }
    }

    /// A request cancelled DURING serialization stops there and gives back
    /// everything it was holding.
    ///
    /// Cancellation used to reach the analysis and stop at its door: the
    /// pipeline wound down, and then the blocking thread serialized the whole
    /// report and spooled it to disk for a response nobody would read —
    /// holding the analysis slot, the weighted memory share and the disk
    /// reservation for the entire time. On a large report that is minutes of
    /// CPU, a full temp file, and one of a handful of concurrency slots, all
    /// after the deadline the operator configured.
    #[tokio::test]
    async fn a_cancelled_encode_stops_and_returns_what_it_held() {
        use tokio::sync::Semaphore;
        let count = Arc::new(Semaphore::new(1));
        let memory = Arc::new(Semaphore::new(8));
        let weight = 8u32;
        let permit = count.clone().acquire_owned().await.unwrap();
        let mem_permit = memory.clone().acquire_many_owned(weight).await.unwrap();

        let spool = ByteBudget::new(u64::MAX);
        let cancel = CancellationToken::new();
        let task_spool = spool.clone();
        let task_cancel = cancel.clone();

        // The production shape: both permits held across encode, released only
        // when the blocking thread truly exits.
        let outcome = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let _mem_permit = mem_permit;
            let payload = CancelsWhileSerializing {
                cancel: &task_cancel,
                // Far more than one write's worth, so a writer that does not
                // check would have to be caught in the act.
                tail: 4 * 1024 * 1024,
            };
            spool_report(
                &payload,
                u64::MAX,
                task_spool,
                ByteBudget::new(u64::MAX),
                &task_cancel,
            )
        })
        .await
        .unwrap();

        assert!(
            matches!(outcome, Err(SpoolError::Cancelled)),
            "a cancelled encode is its own outcome, not a serialization fault \
             (the handler answers it with 408, as it does a cancelled analysis, \
             where a serialization fault is a 500): {}",
            spool_err_label(&outcome),
        );
        assert_eq!(
            spool.used(),
            0,
            "the disk reservation is returned, not held by an abandoned encode",
        );
        assert!(
            count.clone().try_acquire_owned().is_ok(),
            "the analysis slot is free again",
        );
        assert!(
            memory.clone().try_acquire_many_owned(weight).is_ok(),
            "the weighted memory permit is free again",
        );
        // The temp file itself is anonymous — `tempfile::tempfile` unlinks it at
        // creation, so it has no name to look for and the OS reclaims it when
        // the last handle closes. What can be asserted is that no handle
        // escaped: the call returned an error, so there is no `SpooledReport`
        // holding one, and the disk reservation that travels WITH that handle
        // is back at zero above. Counting this process's open descriptors was
        // tried and is not that assertion: every other test spooling in
        // parallel moves the number. The outcome above is an error, so nothing
        // came back holding one.
    }

    /// The incremental spool path is byte-for-byte identical to a single
    /// `serde_json::to_vec` of the same report — streaming does not alter the JSON.
    #[tokio::test]
    async fn incremental_spool_roundtrips_to_identical_json() {
        let dir = std::env::temp_dir().join(format!(
            "muundo-spool-rt-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("m.py"),
            "def f(x):\n    if x:\n        return 1\n    return 2\n",
        )
        .unwrap();
        let options = AnalyzeOptions {
            root: dir.clone(),
            ..Default::default()
        };
        let report = analyze_with_cancel(&options, &CancellationToken::new()).unwrap();
        let expected = serde_json::to_vec(&report).unwrap();

        let spooled = spool_report(
            &report,
            u64::MAX,
            ByteBudget::new(u64::MAX),
            ByteBudget::new(u64::MAX),
            &CancellationToken::new(),
        )
        .expect("spool succeeds");
        let resp = json_report_response(
            spooled,
            Duration::from_secs(3600),
            Duration::from_secs(7200),
        );
        let streamed = collect_body(resp).await;

        assert_eq!(
            streamed, expected,
            "streamed body must equal a single-shot serde_json::to_vec of the report",
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A report whose encoded size crosses the configured cap is rejected by
    /// `spool_report` (never spooling an unbounded file); the aborted attempt
    /// releases its whole budget share — with anonymous tempfiles the storage
    /// itself is OS-reclaimed the moment the handle drops, on every platform.
    #[test]
    fn spool_rejects_a_report_exceeding_the_encoded_cap() {
        let dir = std::env::temp_dir().join(format!(
            "muundo-spool-cap-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("m.py"), "def f():\n    return 1\n").unwrap();
        let options = AnalyzeOptions {
            root: dir.clone(),
            ..Default::default()
        };
        let report = analyze_with_cancel(&options, &CancellationToken::new()).unwrap();

        // A tiny cap the report's JSON certainly exceeds; a private budget so
        // the release is exactly observable.
        let budget = ByteBudget::new(u64::MAX);
        match spool_report(
            &report,
            8,
            budget.clone(),
            ByteBudget::new(u64::MAX),
            &CancellationToken::new(),
        ) {
            Err(SpoolError::TooLarge(8)) => {}
            other => panic!(
                "expected TooLarge(8), got a different outcome: {}",
                spool_err_label(&other)
            ),
        }
        assert_eq!(
            budget.used(),
            0,
            "an aborted oversize spool must release its entire budget share",
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A payload whose `Serialize` impl FAILS mid-encode aborts the spool with
    /// `Serde` and releases everything — the file handle (OS reclaims the
    /// anonymous file) and the budget share.
    #[test]
    fn spool_serialization_failure_releases_everything() {
        struct ExplodesMidway;
        impl Serialize for ExplodesMidway {
            fn serialize<Ser: serde::Serializer>(
                &self,
                serializer: Ser,
            ) -> Result<Ser::Ok, Ser::Error> {
                use serde::ser::SerializeSeq;
                // Emit some elements so bytes ARE written (a reservation exists),
                // then fail — modelling a mid-encode serde error.
                let mut seq = serializer.serialize_seq(None)?;
                for i in 0..100 {
                    seq.serialize_element(&i)?;
                }
                Err(serde::ser::Error::custom("boom mid-encode"))
            }
        }

        let budget = ByteBudget::new(u64::MAX);
        match spool_report(
            &ExplodesMidway,
            u64::MAX,
            budget.clone(),
            ByteBudget::new(u64::MAX),
            &CancellationToken::new(),
        ) {
            Err(SpoolError::Serde(msg)) => {
                assert!(msg.contains("boom"), "carries the serde cause: {msg}")
            }
            other => panic!("expected Serde error, got {}", spool_err_label(&other)),
        }
        assert_eq!(
            budget.used(),
            0,
            "a failed serialization must release its entire budget share",
        );
    }

    /// Successful completion: draining the body to the end releases the spool
    /// budget (handle dropped → anonymous file reclaimed) without waiting for
    /// any timer.
    #[tokio::test]
    async fn successful_body_completion_releases_the_spool() {
        let budget = ByteBudget::new(u64::MAX);
        let payload = vec![b'z'; 300 * 1024]; // several chunks
        let spooled = SpooledReport::for_test_with_budget(&payload, budget.clone());
        let resp = json_report_response(
            spooled,
            Duration::from_secs(3600),
            Duration::from_secs(7200),
        );

        let collected = collect_body(resp).await;
        assert_eq!(collected.len(), payload.len(), "body reassembles fully");
        assert_eq!(
            budget.used(),
            0,
            "full drain releases the spool immediately"
        );
    }

    /// A body dropped DURING a read must keep its budget share reserved until
    /// the detached blocking read actually closes the file — otherwise the
    /// server admits new spools against disk that is still occupied.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn budget_stays_reserved_until_a_detached_read_closes_the_file() {
        use futures_util::StreamExt;

        let budget = ByteBudget::new(u64::MAX);
        let payload = vec![b'r'; 4 * BODY_CHUNK_BYTES];
        let reserved = payload.len() as u64;
        // Long per-chunk read latency so we can drop the body mid-read.
        let spooled = SpooledReport::for_test_with_budget(&payload, budget.clone())
            .with_read_delay(Duration::from_millis(600));
        let resp = json_report_response(spooled, Duration::from_secs(60), Duration::from_secs(120));
        let mut stream = resp.into_body().into_data_stream();

        // Start a read, then drop the stream while the blocking read is still
        // in flight (the future is cancelled at its await point).
        let read = tokio::time::timeout(Duration::from_millis(100), stream.next()).await;
        assert!(
            read.is_err(),
            "the read must still be in flight when we drop"
        );
        drop(stream);

        // The detached blocking task still owns the open file → the budget must
        // NOT have been released yet.
        assert_eq!(
            budget.used(),
            reserved,
            "budget must stay reserved while a detached read still holds the file",
        );

        // Once the blocking read finishes, it drops the handle — file closed AND
        // budget released, atomically.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while budget.used() != 0 && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(
            budget.used(),
            0,
            "budget must be released once the detached read closes the file",
        );
    }

    /// A body poll parked in `chunks.recv().await` over a STALLED read used to
    /// sleep through both configured deadlines: with the payload checked out
    /// of the slot, the watchdog could only flag `expired` — nothing woke the
    /// in-flight await, so the transport hung as long as the read did. The
    /// shared `BodyCancel` notification must wake it immediately, while the
    /// budget stays attached to the non-abortable blocking read until that
    /// read actually exits.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn watchdog_interrupts_a_body_poll_parked_on_a_stalled_read() {
        use futures_util::StreamExt;

        let budget = ByteBudget::new(u64::MAX);
        let payload = vec![b's'; 2 * BODY_CHUNK_BYTES];
        let reserved = payload.len() as u64;
        // Injected read delay LONGER than BOTH deadlines below.
        let spooled = SpooledReport::for_test_with_budget(&payload, budget.clone())
            .with_read_delay(Duration::from_millis(2000));
        let resp = json_report_response(
            spooled,
            Duration::from_millis(100), // idle
            Duration::from_millis(400), // hard ceiling
        );
        let mut stream = resp.into_body().into_data_stream();

        let started = std::time::Instant::now();
        let first = stream.next().await;
        let waited = started.elapsed();
        match first {
            Some(Err(e)) => assert!(
                e.to_string().contains("deadline"),
                "the parked poll must terminate with the deadline error: {e}",
            ),
            other => panic!(
                "expected a timeout error from the parked poll, got {:?}",
                other.map(|r| r.map(|b| b.len())),
            ),
        }
        // Woken BY THE NOTIFICATION — well before the 2 s read completes.
        assert!(
            waited < Duration::from_millis(1500),
            "the deadline must interrupt the in-flight poll, not wait out the read: {waited:?}",
        );
        // NO premature release: the non-abortable blocking read still owns the
        // SpoolHandle (file + reservation) until it exits.
        assert_eq!(
            budget.used(),
            reserved,
            "budget must stay attached to the in-flight blocking read",
        );
        // Once the read exits, the reader observes the cancellation and drops
        // the handle — file and budget released together.
        //
        // The bound is generous on purpose. What is being tested is that the
        // budget IS released, not how fast; a tight bound turns a busy machine
        // into a failure that names the wrong thing. This assertion has already
        // failed that way under a `cargo mutants` run, where a test failing for
        // load reasons is scored as "the mutant was caught" and the measurement
        // silently over-reports coverage.
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        while budget.used() != 0 && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(
            budget.used(),
            0,
            "budget released once the stalled read exits"
        );
    }

    /// The ordering the notification alone cannot cover: the watchdog fires
    /// BETWEEN a poll's expired check and its select arming the waiter (the
    /// notify is lost), and the READER — seeing the flag — exits and closes
    /// the channel. `recv()` then yields `None`, which used to surface as a
    /// CLEAN EOF: the client got a truncated-but-"successful" body instead of
    /// the required transport error. Also locks the terminal contract: the
    /// error is emitted exactly ONCE, later polls are EOF.
    ///
    /// Deterministic: every step is gated on an observable state — the poll
    /// is parked on a test gate INSIDE that window (payload taken, select not
    /// yet entered), expiry is driven directly through the probe (exactly
    /// what the watchdog does: flag, take slot, notify), and the gate is only
    /// released after the reader's exit is proven by the budget release.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancellation_closed_channel_yields_a_timeout_error_not_clean_eof() {
        use futures_util::StreamExt;

        let budget = ByteBudget::new(u64::MAX);
        // 2 read batches: 16 chunks (batch 1) + 1 chunk (batch 2, never sent).
        let payload = vec![b'y'; (READ_BATCH_CHUNKS + 1) * BODY_CHUNK_BYTES];
        let gate = Arc::new(tokio::sync::Semaphore::new(
            READ_BATCH_CHUNKS as u32 as usize,
        ));
        let probe: Arc<std::sync::OnceLock<Arc<BodyCancel>>> = Arc::new(std::sync::OnceLock::new());
        let spooled = SpooledReport::for_test_with_budget(&payload, budget.clone())
            .with_read_delay(Duration::from_millis(200)) // keeps the reader IN batch 2
            .with_poll_gate(gate.clone())
            .with_cancel_probe(probe.clone());
        // Timeouts far away: expiry is driven through the probe, not timers.
        let resp = json_report_response(
            spooled,
            Duration::from_secs(3600),
            Duration::from_secs(7200),
        );
        let mut stream = resp.into_body().into_data_stream();

        // Batch 1 drains normally (the gate holds 16 permits).
        for i in 0..READ_BATCH_CHUNKS {
            let chunk = stream
                .next()
                .await
                .unwrap_or_else(|| panic!("chunk {i} present"));
            assert!(chunk.is_ok(), "chunk {i} streams cleanly before expiry");
        }
        // Poll 17 takes the payload and parks at the gate — the exact window
        // between the expired check and the select.
        let poll17 = tokio::spawn(async move {
            let it = stream.next().await;
            (it, stream)
        });
        // Give poll 17 time to reach the gate (0 permits left), then expire —
        // the same three steps the watchdog performs. The notification is
        // LOST by construction: the poll's waiter is not armed yet.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let cancel = probe.get().expect("probe wired").clone();
        cancel.expired.store(true, AtomicOrdering::Release);
        cancel.notify.notify_waiters();
        // The reader finishes its in-flight batch-2 read, sees the flag, and
        // exits ON CANCELLATION without sending — proven by the budget
        // release (handle dropped), with chunk 17 never delivered.
        await_budget_release(&budget, Duration::from_secs(10)).await;
        // Only now may the parked poll proceed into its select: the channel
        // is closed-empty and the notification is long lost.
        gate.add_permits(1);

        let (it, mut stream) = poll17.await.expect("poll task");
        match it {
            Some(Err(e)) => assert!(
                e.to_string().contains("deadline"),
                "cancellation-closed channel must surface the timeout error: {e}",
            ),
            other => panic!(
                "expected the timeout error, got {:?} — a clean EOF here hands \
                 the client a truncated body as success",
                other.map(|r| r.map(|b| b.len())),
            ),
        }
        // Terminal contract: exactly ONE error, then clean EOF — not a
        // repeating error on the next poll. (One check only: `unfold` forbids
        // polling again after `Ready(None)`, as the real transport never does.)
        assert!(
            stream.next().await.is_none(),
            "after the error the stream is EOF"
        );
    }

    /// Throughput measurement over a LARGE spooled payload (64 MiB), printed
    /// for before/after comparison of the zero-copy frame path. Asserts
    /// correctness only (byte-exact reassembly within a generous deadline) —
    /// wall-clock is machine-dependent and printed, not gated.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn throughput_large_stream_reassembles_byte_exact() {
        let budget = ByteBudget::new(u64::MAX);
        let mb = 64usize;
        let mut payload = vec![0u8; mb * 1024 * 1024];
        for (i, b) in payload.iter_mut().enumerate() {
            *b = (i % 251) as u8; // non-uniform so corruption cannot alias
        }
        let spooled = SpooledReport::for_test_with_budget(&payload, budget.clone());
        let resp = json_report_response(
            spooled,
            Duration::from_secs(3600),
            Duration::from_secs(7200),
        );
        let started = std::time::Instant::now();
        let collected = collect_body(resp).await;
        let secs = started.elapsed().as_secs_f64();
        assert_eq!(collected, payload, "byte-exact reassembly");
        println!(
            "stream throughput: {mb} MiB in {secs:.3}s = {:.0} MiB/s",
            mb as f64 / secs
        );
        await_budget_release(&budget, Duration::from_secs(5)).await;
    }

    /// Stress: MANY response bodies stalled exactly at a batch boundary —
    /// each has drained batch 1 and holds batch 2's first frame QUEUED in
    /// its channel (the state where slicing one batch allocation pinned a
    /// full megabyte per response). With independently owned chunk buffers a
    /// queued frame retains only its own bytes; this locks the lifecycle:
    /// every stalled body later drains byte-exact and every budget share is
    /// released.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn many_stalled_bodies_at_a_batch_boundary_stay_correct() {
        use futures_util::StreamExt;

        let budget = ByteBudget::new(u64::MAX);
        let bodies = 8usize;
        let chunks = 2 * READ_BATCH_CHUNKS; // exactly two full batches
        let mut streams = Vec::new();
        let mut payloads = Vec::new();
        for i in 0..bodies {
            let mut payload = vec![0u8; chunks * BODY_CHUNK_BYTES];
            for (j, b) in payload.iter_mut().enumerate() {
                *b = ((i * 31 + j) % 251) as u8;
            }
            let spooled = SpooledReport::for_test_with_budget(&payload, budget.clone());
            let resp = json_report_response(
                spooled,
                Duration::from_secs(3600),
                Duration::from_secs(7200),
            );
            streams.push(resp.into_body().into_data_stream());
            payloads.push(payload);
        }

        // Drain exactly batch 1 from every body, then STALL them all — the
        // readers proceed into batch 2 and park with its first frame queued.
        let mut collected: Vec<Vec<u8>> = vec![Vec::new(); bodies];
        for (i, stream) in streams.iter_mut().enumerate() {
            for _ in 0..READ_BATCH_CHUNKS {
                let chunk = stream.next().await.expect("frame").expect("ok");
                collected[i].extend_from_slice(&chunk);
            }
        }
        // Let every reader reach the parked-at-boundary state.
        tokio::time::sleep(Duration::from_millis(100)).await;
        // Budgets all still held: every spool is mid-stream.
        assert!(
            budget.used() > 0,
            "spools are live while bodies are stalled"
        );

        // Resume: drain everything, byte-exact.
        for (i, mut stream) in streams.into_iter().enumerate() {
            while let Some(item) = stream.next().await {
                collected[i].extend_from_slice(&item.expect("clean frame"));
            }
            assert_eq!(
                collected[i], payloads[i],
                "body {i} must reassemble byte-exact after the stall",
            );
        }
        await_budget_release(&budget, Duration::from_secs(10)).await;
    }

    /// On a READ ERROR with a full channel and a still-alive receiver (a
    /// stalled client), the reader's error-send must not park indefinitely
    /// holding the SpoolHandle (file + reservation). It now wakes on the
    /// deadline notification and releases promptly — deterministic via
    /// injected read error + the cancel probe (no timers).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn read_error_send_releases_the_budget_on_deadline_not_only_on_disconnect() {
        use futures_util::StreamExt;

        let budget = ByteBudget::new(u64::MAX);
        // Two batches: batch 1 (16 frames) drains, batch 2 errors.
        let payload = vec![b'e'; 2 * READ_BATCH_CHUNKS * BODY_CHUNK_BYTES];
        let reserved = payload.len() as u64;
        let probe: Arc<std::sync::OnceLock<Arc<BodyCancel>>> = Arc::new(std::sync::OnceLock::new());
        let counters = Arc::new(ReaderCounters::default());
        let spooled = SpooledReport::for_test_with_budget(&payload, budget.clone())
            .with_error_on_batch(2)
            .with_counters(counters.clone())
            .with_cancel_probe(probe.clone());
        let resp = json_report_response(
            spooled,
            Duration::from_secs(3600),
            Duration::from_secs(7200),
        );
        let mut stream = resp.into_body().into_data_stream();

        // Drain 15 of batch 1's 16 frames; leave frame 16 buffered (channel
        // full) and STALL — the reader proceeds to batch 2, errors, and its
        // error-send parks on the full channel while the receiver is alive.
        for _ in 0..(READ_BATCH_CHUNKS - 1) {
            let c = stream.next().await.expect("frame").expect("ok");
            assert!(!c.is_empty());
        }
        // Wait for the injected error to ACTUALLY fire. A fixed sleep let this
        // test pass when it never did — the reader then simply parked on a
        // FRAME send, so the test proved the frame path and left the
        // error-send path it is named for entirely uncovered.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while counters.errors_injected.load(AtomicOrdering::Relaxed) == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "the injected read error never fired, so the error-send path was never entered",
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // The parked error-send holds the handle → the budget stays reserved.
        // Checked over a WINDOW, not at one instant: an error-send that does
        // not park returns immediately, dropping the handle, and a single
        // assertion fired microseconds after the error can still catch the
        // reservation alive and call that a pass.
        for _ in 0..20 {
            assert_eq!(
                budget.used(),
                reserved,
                "the parked error-send holds the spool reservation while stalled",
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // Fire the deadline notification (what the watchdog does) — the fix
        // makes the parked error-send wake on it and the reader return,
        // dropping the handle. WITHOUT the notify path it would wait for the
        // receiver to be dropped instead.
        let cancel = probe.get().expect("probe wired").clone();
        cancel.expired.store(true, AtomicOrdering::Release);
        cancel.notify.notify_waiters();

        // Keep the receiver ALIVE (do not drop `stream`) so the only wakeup is
        // the notification — proving the fix, not a disconnect.
        await_budget_release(&budget, Duration::from_secs(5)).await;
        drop(stream);
    }

    /// Client disconnect: dropping the body mid-stream releases the spool
    /// budget promptly.
    #[tokio::test]
    async fn body_drop_releases_the_spool() {
        use futures_util::StreamExt;

        let budget = ByteBudget::new(u64::MAX);
        let spooled = SpooledReport::for_test_with_budget(&vec![b'q'; 1024 * 1024], budget.clone());
        let resp = json_report_response(
            spooled,
            Duration::from_secs(3600),
            Duration::from_secs(7200),
        );

        // Read ONE chunk, then drop the stream — a client that went away.
        let mut stream = resp.into_body().into_data_stream();
        let _ = stream.next().await.expect("first chunk").expect("ok");
        drop(stream);

        await_budget_release(&budget, Duration::from_secs(5)).await;
    }

    /// ONE reader task per response, not one per chunk. The per-chunk model
    /// spawned a blocking task for every 64 KiB, so a large report paid
    /// thousands of spawns and blocking-pool round-trips just to stream itself.
    #[tokio::test]
    async fn a_large_body_uses_exactly_one_reader_task() {
        let budget = ByteBudget::new(u64::MAX);
        // 16 chunks — the old shape would have spawned 16 tasks.
        let chunks = 16;
        let counters = Arc::new(ReaderCounters::default());
        let spooled = SpooledReport::for_test_with_budget(
            &vec![b'm'; chunks * BODY_CHUNK_BYTES],
            budget.clone(),
        )
        .with_counters(counters.clone());
        let resp = json_report_response(
            spooled,
            Duration::from_secs(3600),
            Duration::from_secs(7200),
        );

        let collected = collect_body(resp).await;
        assert_eq!(
            collected.len(),
            chunks * BODY_CHUNK_BYTES,
            "the whole body must still be delivered",
        );
        let spawned = counters.tasks.load(AtomicOrdering::Relaxed);
        assert_eq!(
            spawned, 1,
            "a {chunks}-chunk body must use ONE reader task, not one per chunk \
             (spawned {spawned})",
        );
        // And the blocking hops are batched, not one per emitted frame.
        let hops = counters.hops.load(AtomicOrdering::Relaxed);
        let expected = chunks.div_ceil(READ_BATCH_CHUNKS) as u64;
        assert_eq!(
            hops, expected,
            "{chunks} frames must take {expected} batched blocking hops, not \
             one per frame (took {hops})",
        );
        await_budget_release(&budget, Duration::from_secs(5)).await;
    }

    /// Slow-disk body reads must NOT block the async worker: every read hop
    /// runs on the blocking pool, never on the runtime's worker thread, so the
    /// worker stays free for /health-style routes and timers while a slow
    /// disk is read.
    ///
    /// THE THREAD, NOT THE CLOCK. Two earlier versions judged it by time — how
    /// many 10ms ticks a concurrent task fit in, then its longest pause — and
    /// both failed on Windows runners where nothing was blocked: isolated, the
    /// test passed ten times in ten there, the hops on a pool thread and the
    /// ticker on the worker; under the whole suite, 120 tests on four cores,
    /// the scheduler sometimes left the worker unwoken for one 200ms hop. A
    /// read moved onto the worker is a hop whose thread IS the worker's, and
    /// that is what is checked.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn delayed_body_reads_do_not_block_the_worker() {
        // THREE blocking hops, each delayed INSIDE the read task.
        let len = 3 * READ_BATCH_CHUNKS * BODY_CHUNK_BYTES;
        let counters = Arc::new(ReaderCounters::default());
        let spooled = SpooledReport::for_test(&vec![b'd'; len])
            .with_read_delay(Duration::from_millis(50))
            .with_counters(counters.clone());
        let resp = json_report_response(
            spooled,
            Duration::from_secs(3600),
            Duration::from_secs(7200),
        );

        // The one worker of this runtime, by the thread a spawned task runs on.
        let worker = tokio::spawn(async { std::thread::current().id() })
            .await
            .expect("a task on the worker");

        let collected = collect_body(resp).await;
        assert_eq!(collected.len(), len, "body fully drained");

        let hops = counters.hop_threads.lock().unwrap().clone();
        assert_eq!(hops.len(), 3, "three read hops: {hops:?}");
        assert!(
            hops.iter().all(|t| *t != worker),
            "a read hop ran on the async worker {worker:?}: {hops:?}",
        );
    }

    /// The first bounded chunk is available before the whole body is produced —
    /// the body is genuinely streamed, not buffered whole then handed over.
    #[tokio::test]
    async fn first_chunk_available_before_full_body() {
        use futures_util::StreamExt;

        let spooled = SpooledReport::for_test(&vec![b'y'; 4 * 1024 * 1024]); // many chunks
        let resp = json_report_response(
            spooled,
            Duration::from_secs(3600),
            Duration::from_secs(7200),
        );

        let mut stream = resp.into_body().into_data_stream();
        let first = stream
            .next()
            .await
            .expect("a first chunk")
            .expect("ok chunk");
        assert!(!first.is_empty(), "first chunk is non-empty");
        assert!(
            first.len() <= BODY_CHUNK_BYTES,
            "first chunk is bounded ({} <= {})",
            first.len(),
            BODY_CHUNK_BYTES,
        );
        drop(stream);
    }

    fn spool_err_label(r: &Result<SpooledReport, SpoolError>) -> String {
        match r {
            Ok(_) => "Ok(spooled)".to_string(),
            Err(SpoolError::TooLarge(n)) => format!("TooLarge({n})"),
            Err(SpoolError::Capacity) => "Capacity".to_string(),
            Err(SpoolError::ExceedsSpoolCapacity(n)) => format!("ExceedsSpoolCapacity({n})"),
            Err(SpoolError::Io(e)) => format!("Io({e})"),
            Err(SpoolError::Serde(e)) => format!("Serde({e})"),
            Err(SpoolError::Cancelled) => "Cancelled".to_string(),
        }
    }

    #[test]
    fn memory_admission_keeps_concurrent_worst_case_within_budget() {
        // 4 GiB budget, 160x amplification, 4 concurrent: the per-request source
        // cap is reduced so 4 worst-case analyses exactly fit the budget, and the
        // configured 512 MiB is honoured as a ceiling (reduced, not raised).
        let budget = 4 * 1024 * 1024 * 1024u64;
        let (max_total, budget_units, weight) =
            resolve_memory_admission(budget, 160, 4, muundo_core::DEFAULT_MAX_TOTAL_BYTES);
        assert!(
            max_total < muundo_core::DEFAULT_MAX_TOTAL_BYTES,
            "512 MiB must be reduced under a 4 GiB/160x/4-way budget, got {max_total}",
        );
        // Worst-case retained bytes for one request must fit the budget...
        assert!(
            (weight as u64) <= budget_units,
            "weight {weight} must never exceed budget_units {budget_units} (else acquire hangs)",
        );
        // ...and `max_concurrent` of them must not overflow it.
        assert!(
            weight as u64 * 4 <= budget_units,
            "4 concurrent worst-case requests ({}x{}) must fit budget_units {}",
            weight,
            4,
            budget_units,
        );
    }

    #[test]
    fn memory_admission_never_reduces_below_a_generous_budget() {
        // A huge budget relative to a modest configured cap leaves the cap as-is.
        let budget = 512u64 * 1024 * 1024 * 1024; // 512 GiB
        let configured = 16 * 1024 * 1024; // 16 MiB source cap
        let (max_total, budget_units, weight) =
            resolve_memory_admission(budget, 160, 4, configured);
        assert_eq!(
            max_total, configured,
            "generous budget keeps the configured cap"
        );
        assert!(weight as u64 <= budget_units);
        assert!(weight >= 1, "weight is at least one unit");
    }

    #[test]
    fn http_admission_rejects_an_unusable_source_cap() {
        // Concurrency far above the whole-unit permits: the per-request cap is
        // squeezed below the floor, so planning must fail and name the three
        // settings — not bind a listener that answers 500 to every analysis.
        let tiny_budget = 4 * MIB; // 4 whole units
        let err = plan_http_admission(tiny_budget, 160, 64, muundo_core::DEFAULT_MAX_TOTAL_BYTES)
            .expect_err("64-way on a 4 MiB budget cannot admit a meaningful workload");
        assert!(
            err.contains("MUUNDO_MAX_SERVER_BYTES"),
            "names the budget: {err}"
        );
        assert!(
            err.contains("MUUNDO_ANALYZE_MAX_CONCURRENT"),
            "names the concurrency: {err}",
        );
        assert!(
            err.contains("MUUNDO_RSS_AMPLIFICATION"),
            "names the amplification: {err}",
        );

        // A tiny but non-zero cap (just under the 1 MiB floor) is still refused.
        // 160x amplification over ~1 unit/req yields ~6.5 KiB of source — nonzero
        // but useless.
        let just_below = 2 * MIB; // 2 units, 1-way ⇒ ~2 MiB/160 ≈ 13 KiB cap
        assert!(
            plan_http_admission(just_below, 160, 1, u64::MAX).is_err(),
            "a nonzero cap below the floor is still a start-up failure",
        );
    }

    #[test]
    fn http_admission_accepts_the_default_configuration() {
        // 4 GiB / 160x / 4-way — the shipped defaults — plans a usable cap at or
        // above the floor.
        let (max_total, _units, weight) =
            plan_http_admission(4 * 1024 * MIB, 160, 4, muundo_core::DEFAULT_MAX_TOTAL_BYTES)
                .expect("the default configuration is usable");
        assert!(
            max_total >= muundo_core::MIN_EFFECTIVE_TOTAL_BYTES,
            "the default cap {max_total} clears the floor",
        );
        assert!(weight >= 1);
    }

    #[test]
    fn spool_default_is_a_fraction_of_the_server_budget_not_a_fixed_constant() {
        // main() derives the default spool as server_budget / SPOOL_BUDGET_SERVER_DIVISOR.
        // A 4 GiB server budget therefore defaults to 2 GiB of spool (not the old
        // fixed 8 GiB, which was 2x the budget).
        let server = 4 * 1024 * 1024 * 1024u64;
        let default_spool = (server / SPOOL_BUDGET_SERVER_DIVISOR).max(1);
        assert_eq!(default_spool, 2 * 1024 * 1024 * 1024);
        // On a roomy real-disk temp dir it passes through unchanged.
        let (spool, reason) = resolve_spool_budget(
            default_spool,
            server,
            Some(TempCapacity {
                available_bytes: u64::MAX,
                backing: TempBacking::Disk,
            }),
        );
        assert_eq!(spool, default_spool);
        assert!(reason.is_none(), "a within-limits default is not clamped");
    }

    #[test]
    fn spool_on_memory_backed_temp_shares_the_process_budget_with_analysis() {
        // tmpfs TMPDIR with ample space, but an absurdly large configured spool.
        // It must be capped to server/2, and the analysis budget main() derives
        // (server - spool) plus the spool must not exceed the process budget.
        let server = 4 * 1024 * 1024 * 1024u64;
        let (spool, reason) = resolve_spool_budget(
            64 * 1024 * 1024 * 1024, // 64 GiB configured — insane on a 4 GiB-RAM box
            server,
            Some(TempCapacity {
                available_bytes: u64::MAX,
                backing: TempBacking::Memory,
            }),
        );
        assert!(
            reason.is_some(),
            "an oversized tmpfs spool must be clamped, with a reason"
        );
        assert!(
            spool <= server / SPOOL_BUDGET_SERVER_DIVISOR,
            "capped at half the server budget, got {spool}"
        );
        // The combined ceiling main() enforces (checked, never floored).
        assert_within_process_budget(
            server,
            spool,
            Some(TempCapacity {
                available_bytes: u64::MAX,
                backing: TempBacking::Memory,
            }),
        );
    }

    #[test]
    fn spool_is_clamped_to_available_temp_capacity() {
        // Huge server budget so the server-fraction cap is NOT the binding limit;
        // a nearly-full disk with only 1000 bytes free must bound the spool to
        // 80% of that, regardless of what was configured.
        let server = 64 * 1024 * 1024 * 1024u64;
        let (spool, reason) = resolve_spool_budget(
            8 * 1024 * 1024 * 1024,
            server,
            Some(TempCapacity {
                available_bytes: 1000,
                backing: TempBacking::Disk,
            }),
        );
        assert_eq!(spool, 800, "clamped to 80% of the 1000 available bytes");
        assert!(reason.is_some());
    }

    /// The combined ceiling main() enforces, expressed once so every test below
    /// asserts the SAME invariant: analysis memory + streaming buffers + spool
    /// capacity must never exceed `MUUNDO_MAX_SERVER_BYTES`.
    ///
    /// The buffers joined this sum on 2026-08-26. They were allocated by every
    /// streaming response and admitted by nothing, so the invariant held on
    /// paper while the process used more.
    fn assert_within_process_budget(server: u64, spool: u64, temp: Option<TempCapacity>) {
        let (buffers, _) = resolve_buffer_budget(
            server,
            DEFAULT_ANALYZE_MAX_CONCURRENT,
            BODY_CHUNK_BYTES,
            READ_BATCH_CHUNKS,
        )
        .expect("a usable buffer budget must remain");
        let analysis = resolve_analysis_budget(server, spool, buffers, temp)
            .expect("a usable analysis budget must remain");
        if spool_storage_proven_disk(temp) {
            // Spool is separate storage; analysis and buffers draw on the budget.
            assert!(
                analysis.saturating_add(buffers) <= server,
                "analysis ({analysis}) + buffers ({buffers}) must fit {server}",
            );
        } else {
            assert!(
                analysis.saturating_add(buffers).saturating_add(spool) <= server,
                "analysis ({analysis}) + buffers ({buffers}) + spool ({spool}) must stay \
                 within the process budget ({server})",
            );
        }
    }

    /// The four probe outcomes, each asserted end to end. The critical one is
    /// the LAST: `statvfs` succeeded (capacity known) while `statfs` failed
    /// (type unidentifiable). With a two-state `memory_backed: bool` that
    /// collapsed to `false` = "disk", so a measurable-but-unidentifiable tmpfs
    /// escaped the process ceiling entirely.
    #[test]
    fn spool_backing_states_are_three_valued_not_two() {
        let server = 4 * 1024 * 1024 * 1024u64;
        let oversized = 8 * 1024 * 1024 * 1024u64; // 2x the whole budget
        let roomy = u64::MAX;

        // (1) KNOWN DISK — proven storage: not capped by the server fraction,
        //     and the full budget stays available to analysis.
        let disk = Some(TempCapacity {
            available_bytes: roomy,
            backing: TempBacking::Disk,
        });
        assert!(spool_storage_proven_disk(disk));
        let (spool, reason) = resolve_spool_budget(oversized, server, disk);
        assert_eq!(spool, oversized, "disk-backed spool is not RAM");
        assert!(reason.is_none());
        assert_eq!(
            resolve_analysis_budget(server, spool, 0, disk),
            Some(server),
            "with no buffer budget, a disk-backed spool leaves the whole budget",
        );

        // (2) KNOWN MEMORY — capped and reserved.
        let mem = Some(TempCapacity {
            available_bytes: roomy,
            backing: TempBacking::Memory,
        });
        assert!(!spool_storage_proven_disk(mem));
        let (spool, reason) = resolve_spool_budget(oversized, server, mem);
        assert!(spool <= server / SPOOL_BUDGET_SERVER_DIVISOR);
        assert!(reason
            .as_deref()
            .is_some_and(|r| r.contains("memory-backed")));
        assert_within_process_budget(server, spool, mem);

        // (3) TOTAL PROBE FAILURE — nothing known: capped and reserved.
        assert!(!spool_storage_proven_disk(None));
        let (spool, reason) = resolve_spool_budget(oversized, server, None);
        assert!(spool <= server / SPOOL_BUDGET_SERVER_DIVISOR);
        assert!(reason.is_some());
        assert_within_process_budget(server, spool, None);

        // (4) CAPACITY SUCCESS + BACKING FAILURE — the state a bool cannot
        //     express. Must behave like memory, NOT like disk, while the
        //     measured capacity still bounds the spool.
        let unknown = Some(TempCapacity {
            available_bytes: roomy,
            backing: TempBacking::Unknown,
        });
        assert!(
            !spool_storage_proven_disk(unknown),
            "an unidentifiable filesystem is NOT proof of disk storage",
        );
        let (spool, reason) = resolve_spool_budget(oversized, server, unknown);
        assert!(
            spool <= server / SPOOL_BUDGET_SERVER_DIVISOR,
            "unknown backing must be capped at the server fraction, got {spool}",
        );
        assert!(
            reason
                .as_deref()
                .is_some_and(|r| r.contains("could not be identified")),
            "the reason must name the unidentifiable filesystem: {reason:?}",
        );
        assert_within_process_budget(server, spool, unknown);

        // …and its MEASURED capacity still applies (unlike a total failure).
        let tight = Some(TempCapacity {
            available_bytes: 1000,
            backing: TempBacking::Unknown,
        });
        let (spool, _) = resolve_spool_budget(oversized, server, tight);
        assert_eq!(spool, 800, "80% of the measured 1000 available bytes");
    }

    #[test]
    fn spool_unknown_capacity_fails_closed_and_is_reserved_from_analysis() {
        // A FAILED probe is UNKNOWN backing — it might be tmpfs. Failing open
        // here (the old behaviour: no clamp at all) let a configured budget
        // exceed both memory and disk on exactly the hosts we cannot measure.
        // Unknown must be treated like memory-backed: capped AND reserved.
        let server = 4 * 1024 * 1024 * 1024u64;
        let configured = 8 * 1024 * 1024 * 1024u64; // 2x the whole server budget
        let (spool, reason) = resolve_spool_budget(configured, server, None);
        assert!(
            reason
                .as_deref()
                .is_some_and(|r| r.contains("could not be probed")),
            "an unprobeable temp dir must be clamped, naming why: {reason:?}",
        );
        assert!(
            spool <= server / SPOOL_BUDGET_SERVER_DIVISOR,
            "unknown backing is capped at the server fraction, got {spool}",
        );
        // …and the reservation still leaves a usable analysis budget.
        assert_within_process_budget(server, spool, None);
    }

    #[test]
    fn spool_unknown_capacity_leaves_a_modest_value_alone_but_still_reserves_it() {
        // A configured value already under the server fraction is not clamped —
        // but because backing is unknown it is STILL reserved out of analysis.
        let server = 4 * 1024 * 1024 * 1024u64;
        let configured = 512 * 1024 * 1024u64;
        let (spool, reason) = resolve_spool_budget(configured, server, None);
        assert_eq!(spool, configured, "a within-fraction value needs no clamp");
        assert!(reason.is_none());
        let analysis = resolve_analysis_budget(server, spool, 0, None).expect("usable");
        assert_eq!(
            analysis,
            server - configured,
            "unknown backing reserves the spool from analysis memory",
        );
        assert_within_process_budget(server, spool, None);
    }

    #[test]
    fn spool_that_consumes_the_whole_budget_is_rejected_at_startup() {
        // Small/degenerate budgets must FAIL rather than be floored to 1 MiB:
        // booting with a token analysis budget accepts requests it can never
        // admit. `resolve_analysis_budget` returns None; main() exits.
        let server = 64 * 1024 * 1024u64;
        // Spool == the entire budget → nothing left for analysis.
        assert!(
            resolve_analysis_budget(server, server, 0, None).is_none(),
            "a spool equal to the whole budget must be unsatisfiable",
        );
        // Spool leaving less than one MiB → still unusable.
        assert!(
            resolve_analysis_budget(server, server - (MIB / 2), 0, None).is_none(),
            "a sub-MiB analysis remainder must be unsatisfiable",
        );
        // Proven disk is exempt: the spool does not draw on process RAM.
        assert_eq!(
            resolve_analysis_budget(
                server,
                server,
                0,
                Some(TempCapacity {
                    available_bytes: u64::MAX,
                    backing: TempBacking::Disk
                }),
            ),
            Some(server),
            "a disk-backed spool leaves the analysis budget intact",
        );
        // The buffers are NOT exempt: they are process RAM on every host, so a
        // buffer budget that eats the whole thing is unsatisfiable even when
        // the spool is on real disk.
        assert!(
            resolve_analysis_budget(
                server,
                0,
                server,
                Some(TempCapacity {
                    available_bytes: u64::MAX,
                    backing: TempBacking::Disk
                }),
            )
            .is_none(),
            "streaming buffers draw on the budget wherever the temp dir lives",
        );
    }

    #[test]
    fn spool_disk_backed_is_not_capped_by_the_server_fraction() {
        // On a real disk with room, spool bytes are separate storage — a
        // configured value larger than server/2 is allowed (only the capacity
        // clamp applies, and here capacity is ample).
        let server = 4 * 1024 * 1024 * 1024u64;
        let configured = 8 * 1024 * 1024 * 1024u64; // 2x server, but on disk
        let (spool, reason) = resolve_spool_budget(
            configured,
            server,
            Some(TempCapacity {
                available_bytes: u64::MAX,
                backing: TempBacking::Disk,
            }),
        );
        assert_eq!(
            spool, configured,
            "disk-backed spool is not RAM, so the server cap does not apply"
        );
        assert!(reason.is_none());
    }

    #[tokio::test]
    async fn weighted_semaphore_admits_only_budgeted_count() {
        use std::sync::Arc;
        use tokio::sync::Semaphore;
        // budget_units / weight == 3 → at most 3 concurrent holders; the 4th waits.
        let budget = 3 * 160 * MIB; // 3 worst-case requests at 160x, 1 MiB source each
        let (_max_total, budget_units, weight) = resolve_memory_admission(budget, 160, 3, u64::MAX);
        assert_eq!(budget_units / weight as u64, 3, "expected exactly 3 slots");

        let sem = Arc::new(Semaphore::new(budget_units as usize));
        let mut held = Vec::new();
        for _ in 0..3 {
            held.push(sem.clone().acquire_many_owned(weight).await.unwrap());
        }
        // A 4th weighted acquire must NOT be immediately available.
        let fourth = tokio::time::timeout(
            Duration::from_millis(100),
            sem.clone().acquire_many_owned(weight),
        )
        .await;
        assert!(
            fourth.is_err(),
            "4th request must be blocked until a slot frees"
        );

        // Release one → the 4th now succeeds promptly.
        held.pop();
        let fourth =
            tokio::time::timeout(Duration::from_secs(2), sem.acquire_many_owned(weight)).await;
        assert!(fourth.is_ok(), "4th request admitted after a slot frees");
    }

    /// The inverse of `abort_on_drop_trips_cancel_token_on_drop`: a task that
    /// completes normally — and whose guard is awaited to completion — must
    /// NOT trip the paired cancellation token. `Future::poll` clears the token
    /// on `Ready`, so the subsequent drop is a no-op. This pins the invariant
    /// that a successful `/analyze` request never signals cooperative
    /// cancellation.
    #[tokio::test]
    async fn abort_on_drop_does_not_trip_token_on_normal_completion() {
        let cancel = CancellationToken::new();
        let observed = cancel.clone();
        assert!(!observed.is_cancelled());

        // Task resolves quickly; we await it to completion.
        let guard = AbortOnDrop::with_cancel(tokio::spawn(async { 42u32 }), cancel);
        let got = guard.await.expect("task must complete");
        assert_eq!(got, 42);

        assert!(
            !observed.is_cancelled(),
            "normal task completion must NOT trip the cooperative cancellation token",
        );
    }

    /// Integration test for the `/analyze` cancellation pipeline: a pre-tripped
    /// cancellation token must cause `analyze_with_cancel` to unwind at its
    /// first check point instead of running the full pipeline. This matches
    /// the production shape — `spawn_blocking(move || analyze_with_cancel(...))`
    /// wrapped in `AbortOnDrop::with_cancel` — and pins the behavior that
    /// timed-out requests stop consuming backend capacity even when the
    /// target root contains many source files.
    #[tokio::test]
    async fn timed_out_analyze_request_stops_inflight_analysis() {
        use std::fs;

        // Create a test tree with enough files that a full pipeline would be
        // clearly measurable. Kept small to keep the test fast when it
        // *isn't* cancelled promptly (failure mode produces a loud signal).
        let tmp = std::env::temp_dir().join(format!(
            "muundo-cancel-integration-{}-{}",
            std::process::id(),
            line!(),
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        for i in 0..40 {
            fs::write(
                tmp.join(format!("mod_{}.py", i)),
                format!(
                    "class C_{0}:\n    def m_{0}(self, x, y):\n        return x + y\n\ndef f_{0}(x):\n    return x\n",
                    i
                ),
            )
            .unwrap();
        }

        let options = AnalyzeOptions {
            root: tmp.clone(),
            languages: Vec::new(),
            include_call_graph: true,
            include_doc_coverage: true,
            ts_stateflow_strategy: TsStateflowStrategy::Evidence,
            containment_root: None,
            ..AnalyzeOptions::default()
        };

        // Production shape: cooperative token cloned into the blocking task,
        // guard owns the handle + another clone of the token for the drop
        // path. Pre-trip the token so the pipeline must bail at the first
        // check (right after `parser::verify_versions()`), well before the
        // parse/metrics passes ever start.
        let cancel = CancellationToken::new();
        let task_cancel = cancel.clone();
        cancel.cancel();

        let start = std::time::Instant::now();
        let guard = AbortOnDrop::with_cancel(
            tokio::task::spawn_blocking(move || analyze_with_cancel(&options, &task_cancel)),
            cancel,
        );
        let result = guard.await.expect("blocking task must join");
        let elapsed = start.elapsed();

        let _ = fs::remove_dir_all(&tmp);

        // Pipeline must have returned Err(Cancelled), not a full report.
        match result {
            Err(muundo_core::Error::Cancelled) => {}
            other => panic!(
                "cancelled analysis must return Err(Cancelled); got {:?}",
                other.map(|_| "Ok(AnalysisReport)")
            ),
        }
        // And it must have bailed fast — orders of magnitude under the
        // cost of actually parsing 40 files + metric passes. 2s is a
        // loose ceiling that still catches "ran to completion anyway".
        assert!(
            elapsed < Duration::from_secs(2),
            "cancelled analysis took {:?}; the pipeline must stop at its first \
             check point, not keep running",
            elapsed,
        );
    }

    /// A workload that trips a configured limit must surface as a client error
    /// (413 PAYLOAD_TOO_LARGE), not a generic 500. This mirrors the
    /// `analyze_handler` match arm: the engine returns `Error::LimitExceeded`,
    /// which the handler maps to `StatusCode::PAYLOAD_TOO_LARGE`.
    #[tokio::test]
    async fn limit_exceeded_maps_to_payload_too_large() {
        use std::fs;

        let tmp = std::env::temp_dir().join(format!(
            "muundo-limit-413-{}-{}",
            std::process::id(),
            line!(),
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        for i in 0..5 {
            fs::write(tmp.join(format!("f{i}.py")), "x = 1\n").unwrap();
        }

        let options = AnalyzeOptions {
            root: tmp.clone(),
            max_file_count: 2, // 5 files > 2 → LimitExceeded
            ..AnalyzeOptions::default()
        };

        let result = analyze_with_cancel(&options, &CancellationToken::new());
        let _ = fs::remove_dir_all(&tmp);

        // Engine side: the over-limit workload must produce LimitExceeded.
        let err = match result {
            Err(e @ muundo_core::Error::LimitExceeded { .. }) => e,
            other => panic!(
                "expected LimitExceeded; got {:?}",
                other.map(|_| "Ok(report)")
            ),
        };

        // Handler side: that variant maps to 413, never 500. This is the exact
        // arm used in `analyze_handler`.
        let status = match err {
            muundo_core::Error::LimitExceeded { .. } => StatusCode::PAYLOAD_TOO_LARGE,
            muundo_core::Error::Cancelled => StatusCode::REQUEST_TIMEOUT,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    }

    // ========================================================================
    // Published budgets, boundaries and startup decisions
    // ========================================================================

    /// The byte budgets are a CONTRACT with the operator: they are written in
    /// the doc comments above, they appear in the deployment documentation, and
    /// an operator sizes a container from them. An arithmetic slip that turns
    /// `4 * 1024 * 1024 * 1024` into `4 * 1024 * 1024 + 1024` is invisible to
    /// every behavioural test — the server still starts, still analyses, still
    /// spools — and surfaces only as an out-of-memory, or a refusal, on a real
    /// workload. Pin the exact numbers so a change has to be deliberate.
    #[test]
    fn the_published_byte_budgets_are_the_documented_values() {
        assert_eq!(DEFAULT_MAX_SERVER_BYTES, 4_294_967_296, "4 GiB");
        assert_eq!(DEFAULT_MAX_ENCODED_REPORT_BYTES, 4_294_967_296, "4 GiB");
        assert_eq!(
            MIB, 1_048_576,
            "1 MiB — the unit MUUNDO_MAX_SERVER_BYTES is read in"
        );
        assert_eq!(MAX_ANALYZE_BODY_BYTES, 65_536, "64 KiB request body");
        assert_eq!(BODY_CHUNK_BYTES, 65_536, "64 KiB response chunk");
    }

    /// A budget that sits EXACTLY on the cap has not been reduced, and the
    /// operator must not be told it was. `>=` leaves the value untouched but
    /// still emits the explanation, sending an operator to hunt a limit they
    /// have not reached.
    #[test]
    fn a_spool_budget_exactly_at_the_server_cap_is_not_reported_as_capped() {
        let server = 4 * 1024 * 1024 * 1024u64;
        let cap = server / SPOOL_BUDGET_SERVER_DIVISOR;
        // No temp probe → fail closed → the server fraction is what applies.
        let (effective, reason) = resolve_spool_budget(cap, server, None);
        assert_eq!(effective, cap, "already within the cap, so unchanged");
        assert_eq!(reason, None, "nothing was reduced, so nothing is explained");
        // One byte over IS capped, and says so.
        let (over, why) = resolve_spool_budget(cap + 1, server, None);
        assert_eq!(over, cap);
        assert!(why.is_some(), "a real reduction is always explained");
    }

    /// Same boundary against the temp filesystem's share. Disk-backed so the
    /// server fraction cannot fire and only the filesystem share can cap.
    #[test]
    fn a_spool_budget_exactly_at_the_temp_share_is_not_reported_as_capped() {
        let temp = TempCapacity {
            available_bytes: 100 * 1024 * 1024 * 1024,
            backing: TempBacking::Disk,
        };
        let share = (temp.available_bytes / SPOOL_TEMPFS_HEADROOM_DEN)
            .saturating_mul(SPOOL_TEMPFS_HEADROOM_NUM);
        let server = 1024 * 1024 * 1024 * 1024u64; // far above, so it never bites
        let (effective, reason) = resolve_spool_budget(share, server, Some(temp));
        assert_eq!(effective, share);
        assert_eq!(reason, None, "exactly the share is within the share");
        let (over, why) = resolve_spool_budget(share + 1, server, Some(temp));
        assert_eq!(over, share);
        assert!(why.is_some());
    }

    /// `held()` is what the budget is charged and what decides "this report
    /// alone cannot fit". A constant answer makes both wrong without failing
    /// anything visibly.
    #[test]
    fn a_reservation_reports_exactly_what_it_holds() {
        let budget = ByteBudget::new(1000);
        let mut r = SpoolReservation::new(budget.clone());
        assert_eq!(r.held(), 0, "nothing reserved yet");
        assert!(r.grow(300));
        assert_eq!(r.held(), 300);
        assert!(r.grow(200));
        assert_eq!(r.held(), 500, "growth accumulates");
        r.refund(150);
        assert_eq!(r.held(), 350, "a refund lowers what is held");
        assert_eq!(budget.used(), 350, "and what the budget is charged");
    }

    /// The two response flags default to ON when the client omits them. A
    /// default of `false` silently strips the call graph and the doc coverage
    /// from every request that does not name them — the report parses, and is
    /// missing half of what it is for.
    #[test]
    fn omitted_analysis_flags_default_to_enabled() {
        let req: AnalyzeRequest =
            serde_json::from_str(r#"{"root":"."}"#).expect("a minimal request parses");
        assert!(req.include_call_graph, "call graph is on unless refused");
        assert!(
            req.include_doc_coverage,
            "doc coverage is on unless refused"
        );
        // And an explicit false is still honoured.
        let off: AnalyzeRequest =
            serde_json::from_str(r#"{"root":".","include_call_graph":false}"#).unwrap();
        assert!(!off.include_call_graph);
        assert!(off.include_doc_coverage);
    }

    /// A report whose encoded size lands EXACTLY on the configured maximum is
    /// within it. `>=` refuses it, so the documented cap would really be
    /// "cap minus one" — and the refusal blames the client for a report that
    /// fits.
    #[test]
    fn a_report_exactly_at_the_encoded_cap_is_written_not_refused() {
        use std::io::Write as _;
        let budget = ByteBudget::new(u64::MAX);
        let mut reservation = SpoolReservation::new(budget.clone());
        let mut cw = CountingWriter {
            inner: Vec::new(),
            written: 0,
            max: 10,
            over: false,
            reservation: &mut reservation,
            capacity_over: false,
            exceeds_total_capacity: false,
            cancel: &CancellationToken::new(),
            cancelled: false,
        };
        cw.write_all(&[b'x'; 10]).expect("exactly the cap fits");
        assert_eq!(cw.written, 10);
        assert!(!cw.over, "a report at the cap has not exceeded it");
        // One byte more does exceed it.
        assert!(cw.write(&[b'x'; 1]).is_err());
        assert!(cw.over, "and that IS flagged as over the cap");
    }

    /// Two refusals, two different pieces of advice: "the whole budget is
    /// smaller than your report" is permanent, "someone else holds the space
    /// right now" is worth retrying. A report that would land EXACTLY on the
    /// total capacity fits — it is only blocked by the other holder — so it
    /// must get the retryable answer. `>=` calls it permanent and tells a
    /// client to give up on a request that would succeed a second later.
    #[test]
    fn a_report_that_would_exactly_fill_the_budget_is_temporary_not_permanent() {
        use std::io::Write as _;
        let budget = ByteBudget::new(100);
        // Another response holds 10 bytes, so only 90 are free.
        let mut other = SpoolReservation::new(budget.clone());
        assert!(other.grow(10));

        let mut reservation = SpoolReservation::new(budget.clone());
        let mut cw = CountingWriter {
            inner: Vec::new(),
            written: 0,
            max: u64::MAX,
            over: false,
            reservation: &mut reservation,
            capacity_over: false,
            exceeds_total_capacity: false,
            cancel: &CancellationToken::new(),
            cancelled: false,
        };
        // Take 60 of the 90 free bytes, then ask for 40: held(60) + 40 == 100,
        // exactly the capacity, so this report DOES fit the budget — it is the
        // other holder's 10 bytes that make the reservation fail right now.
        cw.write_all(&[b'x'; 60]).expect("60 of the 90 free bytes");
        let err = cw.write(&[b'x'; 40]).expect_err("only 30 are free");
        assert!(
            cw.capacity_over,
            "blocked by another response — retrying is the right advice",
        );
        assert!(
            !cw.exceeds_total_capacity,
            "this report fits the budget exactly; it is not permanently too large",
        );
        assert!(err.to_string().contains("spool capacity exhausted"));
    }

    /// A failing flush must reach the caller. Swallowing it reports a spooled
    /// report as complete when its last bytes never left the buffer.
    #[test]
    fn a_failing_flush_is_reported_not_swallowed() {
        use std::io::Write as _;
        struct FlushFails;
        impl Write for FlushFails {
            fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                Ok(data.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Err(std::io::Error::other("disk went away"))
            }
        }
        let budget = ByteBudget::new(u64::MAX);
        let mut reservation = SpoolReservation::new(budget.clone());
        let mut cw = CountingWriter {
            inner: FlushFails,
            written: 0,
            max: u64::MAX,
            over: false,
            reservation: &mut reservation,
            capacity_over: false,
            exceeds_total_capacity: false,
            cancel: &CancellationToken::new(),
            cancelled: false,
        };
        cw.write_all(b"hello").expect("writes succeed");
        let err = cw.flush().expect_err("the inner failure propagates");
        assert!(err.to_string().contains("disk went away"));
    }

    /// An empty `MUUNDO_API_KEY` means "no key configured", not "the key is the
    /// empty string" — otherwise an unset-but-present variable would let every
    /// caller in with `X-API-Key: `. The inverse slip is worse: it drops a key
    /// the operator really set, and the server then runs WITH NO
    /// AUTHENTICATION while its configuration says otherwise.
    #[test]
    fn only_a_non_empty_api_key_configures_authentication() {
        assert_eq!(sanitize_api_key(None), None, "unset → no authentication");
        assert_eq!(
            sanitize_api_key(Some(String::new())),
            None,
            "set to empty → no authentication, never a key of \"\"",
        );
        assert_eq!(
            sanitize_api_key(Some("s3cret".to_string())),
            Some("s3cret".to_string()),
            "a real key is KEPT — dropping it disables auth silently",
        );
    }

    /// The default spool budget is derived from the server budget, so the two
    /// can never be configured into contradiction. The expression lives in one
    /// place and is exercised here rather than re-typed by each test.
    #[test]
    fn the_default_spool_budget_is_a_fraction_of_the_server_budget() {
        let server = 4 * 1024 * 1024 * 1024u64;
        assert_eq!(default_spool_budget(server), 2 * 1024 * 1024 * 1024);
        assert_eq!(
            default_spool_budget(server),
            server / SPOOL_BUDGET_SERVER_DIVISOR,
            "a fraction, not a fixed constant",
        );
        // Never zero, however small the server budget: a zero spool budget
        // refuses every response instead of spooling a small one.
        assert_eq!(default_spool_budget(1), 1);
        assert_eq!(default_spool_budget(0), 1);
    }

    /// `/analyze` is refused outright (503) when no API key is configured, so a
    /// test that means to reach the handler must configure one and present it.
    const ANALYZE_TEST_KEY: &str = "analyze-test-key";

    /// POST /analyze with an arbitrary root, returning status AND body.
    async fn analyze_root(app: Router, root: &str) -> (StatusCode, String) {
        use tower::ServiceExt;
        let body = serde_json::json!({ "root": root }).to_string();
        let req = axum::http::Request::builder()
            .method("POST")
            .uri("/analyze")
            .header("content-type", "application/json")
            .header("x-api-key", ANALYZE_TEST_KEY)
            .body(Body::from(body))
            .unwrap();
        let response = app.oneshot(req).await.expect("router responds");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .expect("body");
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    /// A relative root is relative to the workspace base, and still confined.
    ///
    /// It used to be relative to the process's working directory — a directory
    /// the caller cannot see, that depends on how the server was launched, and
    /// that has nothing to do with the base the root is then checked against.
    /// Asking for `proj` when `proj/` sits in the base answered "no such file
    /// or directory" about a directory that is there.
    #[tokio::test]
    async fn a_relative_root_is_relative_to_the_workspace_base() {
        let base = std::env::temp_dir()
            .canonicalize()
            .expect("the temp dir resolves");
        let name = format!("muundo-relroot-{}-{}", std::process::id(), line!());
        let inside = base.join(&name);
        let _ = std::fs::remove_dir_all(&inside);
        std::fs::create_dir_all(&inside).expect("the fixture directory is created");
        std::fs::write(inside.join("a.py"), "def parse(x):\n    return x\n").unwrap();

        let (status, body) = analyze_root(test_app(Some(ANALYZE_TEST_KEY)), &name).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "a directory sitting in the base is analysable by its plain name: {body}",
        );

        // And the boundary still holds for a relative path that climbs out of
        // it: joining happens first, the check happens after, exactly as for an
        // absolute root.
        let (status, body) = analyze_root(test_app(Some(ANALYZE_TEST_KEY)), "..").await;
        assert_eq!(status, StatusCode::FORBIDDEN, "got: {body}");
        assert!(
            body.contains("root_outside_boundary"),
            "and says which rule refused it: {body}",
        );

        let _ = std::fs::remove_dir_all(&inside);
    }

    /// The ONE thing standing between `/analyze` and reading any path on the
    /// host is this containment check, and nothing exercised it: the sandbox
    /// could be inverted — every outside root admitted, every inside root
    /// refused — with the whole suite still green.
    #[tokio::test]
    async fn analyze_refuses_a_root_outside_the_workspace_base() {
        let base = std::env::temp_dir()
            .canonicalize()
            .expect("the temp dir resolves");
        assert!(
            !base.starts_with("/etc"),
            "this test uses /etc as the outside path",
        );

        // OUTSIDE → refused, and told which rule refused it.
        let (status, body) = analyze_root(test_app(Some(ANALYZE_TEST_KEY)), "/etc").await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "a root outside the workspace base is refused",
        );
        assert!(
            body.contains("outside the configured workspace base"),
            "the refusal names the rule; got: {body}",
        );

        // INSIDE → containment does not refuse it.
        let inside = base.join("muundo_sandbox_inside");
        std::fs::create_dir_all(&inside).expect("create the inside dir");
        let (status, body) =
            analyze_root(test_app(Some(ANALYZE_TEST_KEY)), inside.to_str().unwrap()).await;
        assert_ne!(
            status,
            StatusCode::FORBIDDEN,
            "a root inside the base is admitted; got: {body}",
        );
        let _ = std::fs::remove_dir_all(&inside);
    }

    /// A link OUT of the workspace base is a refusal, and the refusal says
    /// nothing about this machine.
    ///
    /// The status is 422 and stays 422 — a client that branches on it keeps
    /// behaving the same. What changed is what comes with it: a `reason` code
    /// to branch on, and no paths. The body used to be built by pasting the
    /// skipped file's path and its sentence together, and that sentence quoted
    /// the containment root, so a caller who was refused learned the server's
    /// directory layout from the refusal.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_link_out_of_the_workspace_base_is_refused_without_naming_a_path() {
        use std::os::unix::fs::symlink;

        let base = std::env::temp_dir()
            .canonicalize()
            .expect("the temp dir resolves");
        let root = base.join(format!("muundo-http-escape-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        // `/etc/hosts` is outside the workspace base by construction — the
        // test above asserts the base is not under `/etc` — and, unlike
        // `/etc/hostname`, exists on macOS too: a link to nothing is not an
        // escape, it is a file that is not there.
        let target = std::path::Path::new("/etc/hosts");
        assert!(target.is_file(), "the escape needs a real target");
        symlink(target, root.join("escape.py")).unwrap();

        let (status, body) =
            analyze_root(test_app(Some(ANALYZE_TEST_KEY)), root.to_str().unwrap()).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "a path escaping the sandbox is refused: {body}",
        );
        let envelope: serde_json::Value = serde_json::from_str(&body).expect("json envelope");
        assert_eq!(
            envelope["reason"], "containment_escape",
            "the refusal carries a code a caller can branch on: {body}",
        );
        for path in [
            root.display().to_string(),
            base.display().to_string(),
            "/etc/hosts".to_string(),
            // What the link resolves to (`/private/etc/hosts` on macOS).
            target.canonicalize().unwrap().display().to_string(),
        ] {
            assert!(
                !body.contains(&path),
                "no absolute path may appear in the refusal: {path} in {body}",
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A link out of the ANALYSED tree but still inside the workspace base is
    /// not a security refusal — it is a file the report has no name for.
    ///
    /// The analysis succeeds, says it is incomplete, and names the LINK (which
    /// is inside the tree the caller asked about) and never its target.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_link_out_of_the_analysis_root_is_reported_not_refused() {
        use std::os::unix::fs::symlink;

        let base = std::env::temp_dir()
            .canonicalize()
            .expect("the temp dir resolves");
        let root = base.join(format!("muundo-http-outside-{}", std::process::id()));
        let sibling = base.join(format!("muundo-http-sibling-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&sibling);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&sibling).unwrap();
        std::fs::write(root.join("own.py"), "def f():\n    return 1\n").unwrap();
        std::fs::write(sibling.join("other.py"), "def g():\n    return 2\n").unwrap();
        symlink(sibling.join("other.py"), root.join("link.py")).unwrap();

        let (status, body) =
            analyze_root(test_app(Some(ANALYZE_TEST_KEY)), root.to_str().unwrap()).await;
        assert_eq!(status, StatusCode::OK, "the analysis runs: {body}");
        let report: serde_json::Value = serde_json::from_str(&body).expect("json report");
        let skipped = report["skipped_files"].as_array().expect("skipped_files");
        let entry = skipped
            .iter()
            .find(|s| s["path"] == "link.py")
            .unwrap_or_else(|| panic!("the link must be reported: {skipped:?}"));
        assert_eq!(entry["reason_code"], "outside_analysis_root");
        for path in [root.display().to_string(), sibling.display().to_string()] {
            assert!(
                !body.contains(&path),
                "no absolute path may appear in the report: {path}",
            );
        }

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&sibling);
    }

    /// `MUUNDO_CORS_ORIGINS=*` used to panic the process at boot (tower-http
    /// rejects a `*` inside an origin list). It is read as any-origin now;
    /// reaching the assertion proves no panic.
    #[test]
    fn cors_wildcard_does_not_panic() {
        let _ = cors_layer_from(Some("*"));
        let _ = cors_layer_from(Some("https://a.example, https://b.example"));
        let _ = cors_layer_from(Some(" , *, https://a.example"));
        let _ = cors_layer_from(None);
    }

    /// A path is admitted only if it is lexically under the base — the check
    /// that denies an out-of-base probe before `canonicalize` can turn its OS
    /// error into an existence/permission oracle on the host.
    #[test]
    fn lexical_containment_admits_only_paths_under_the_base() {
        let base = Path::new("/srv/work");
        assert!(lexically_within(base, Path::new("/srv/work")));
        assert!(lexically_within(base, Path::new("/srv/work/proj")));
        assert!(lexically_within(
            base,
            Path::new("/srv/work/./proj/../proj")
        ));
        // Escapes and neighbours are refused, filesystem untouched.
        assert!(!lexically_within(base, Path::new("/srv/work/../secrets")));
        assert!(!lexically_within(base, Path::new("/srv/work-evil")));
        assert!(!lexically_within(base, Path::new("/etc/shadow")));
        assert!(!lexically_within(
            base,
            Path::new("/srv/work/../../etc/shadow")
        ));
    }

    /// The base is recognised under the spelling the operator gave it, and
    /// under no other alias: `/tmp/w` configured, `/private/tmp/w` held.
    #[test]
    fn the_base_is_recognised_as_the_operator_spelled_it() {
        let spellings = [PathBuf::from("/private/tmp/w"), PathBuf::from("/tmp/w")];
        let within = |p: &str| {
            spellings
                .iter()
                .any(|base| lexically_within(base, Path::new(p)))
        };
        assert!(within("/tmp/w/proj"));
        assert!(within("/private/tmp/w/proj"));
        assert!(!within("/tmp/w/../other"), "a climb out is still out");
        assert!(!within("/tmp/w-evil"));
        assert!(
            !within("/var/w/proj"),
            "an alias nobody configured is not one"
        );

        // A configured `..` is not folded: through a symlink it means
        // something else than it reads.
        assert_eq!(
            base_spellings(Path::new("/c"), Path::new("/a/../b")),
            vec![PathBuf::from("/c")],
        );
    }

    /// `canonicalize` is verbatim on Windows; a caller writes `C:\`.
    #[cfg(windows)]
    #[test]
    fn a_verbatim_base_contains_the_plain_spelling_of_its_paths() {
        let base = Path::new(r"\\?\C:\work");
        assert!(lexically_within(base, Path::new(r"C:\work\proj")));
        assert!(lexically_within(base, Path::new(r"\\?\C:\work\proj")));
        assert!(!lexically_within(base, Path::new(r"C:\work-evil")));
        assert!(!lexically_within(base, Path::new(r"D:\work\proj")));
        assert!(!lexically_within(base, Path::new(r"C:\work\..\x")));
        let share = Path::new(r"\\?\UNC\host\share\work");
        assert!(lexically_within(share, Path::new(r"\\host\share\work\p")));
        assert!(!lexically_within(share, Path::new(r"\\other\share\work\p")));
    }

    /// A root that does not exist is a client mistake (400), not a containment
    /// refusal (403) — the two send an operator looking in different places.
    #[tokio::test]
    async fn analyze_separates_a_bad_root_from_a_forbidden_one() {
        let missing = std::env::temp_dir().join("muundo_no_such_root_at_all");
        let _ = std::fs::remove_dir_all(&missing);
        let (status, body) =
            analyze_root(test_app(Some(ANALYZE_TEST_KEY)), missing.to_str().unwrap()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "missing root → 400");
        // The stable code is the contract; the prose no longer echoes the OS
        // error (that was an existence/permission oracle on the host).
        assert!(body.contains("invalid_root"), "got: {body}");
        assert!(
            !body.contains("No such file"),
            "the OS error must not reach the client: {body}",
        );
    }

    /// The probe that measures the temp filesystem was never called by a test:
    /// only the magic-number decision it feeds was. Both of its answers matter.
    #[cfg(unix)]
    #[test]
    fn the_temp_probe_measures_a_real_directory_and_gives_up_on_a_missing_one() {
        // An existing directory IS measurable. Answering `None` here makes the
        // caller fail closed and cap the spool at a fraction of the memory
        // budget on a host with terabytes of free disk — a permanent, silent
        // reduction with nothing in the logs to explain it.
        let probed = probe_temp_capacity(&std::env::temp_dir())
            .expect("an existing directory is measurable");
        assert!(
            probed.available_bytes > 0,
            "a mounted filesystem has free space"
        );

        // A path that does not exist is NOT measurable, and not knowing is
        // answered with `None`. Reading the failed call as a success hands the
        // caller a zeroed measurement — 0 bytes available — which clamps the
        // spool to 1 byte and refuses every report on the machine.
        assert!(
            probe_temp_capacity(std::path::Path::new("/muundo/no/such/dir")).is_none(),
            "an unmeasurable path is None, never a zeroed measurement",
        );
    }

    /// The reader has TWO failure branches with different rules: a read that
    /// returns an error, and a read task that PANICS (a JoinError). Only the
    /// first was covered. On a panic the spool handle is dropped inside the
    /// unwind, so the budget comes back either way — what is at stake is
    /// whether the client is TOLD. Skip that send and the client sees a stream
    /// that simply stops, holding a truncated report it has no reason to
    /// distrust.
    ///
    /// This test panics a blocking task on purpose: a panic message in the
    /// output is expected here, not a broken suite.
    #[tokio::test]
    async fn a_panicking_read_task_still_reaches_the_client_as_an_error() {
        use futures_util::StreamExt;

        let budget = ByteBudget::new(u64::MAX);
        // Two batches: batch 1 streams, batch 2 panics.
        let payload = vec![b'p'; 2 * READ_BATCH_CHUNKS * BODY_CHUNK_BYTES];
        let spooled =
            SpooledReport::for_test_with_budget(&payload, budget.clone()).with_panic_on_batch(2);
        let resp = json_report_response(
            spooled,
            Duration::from_secs(3600),
            Duration::from_secs(7200),
        );
        let mut stream = resp.into_body().into_data_stream();

        let mut failure = None;
        while let Some(item) = stream.next().await {
            if let Err(e) = item {
                failure = Some(e.to_string());
                break;
            }
        }
        let msg = failure.expect("a panicking read task must reach the client as an error");
        assert!(msg.contains("spool read task failed"), "got: {msg}");

        drop(stream);
        await_budget_release(&budget, Duration::from_secs(5)).await;
    }

    /// Three ways a report can fail to reach the client, and they are not the
    /// same answer. Crossing the operator's OWN encoded ceiling is permanent
    /// and explainable — it used to come back as a 500 "serialization failure",
    /// telling a client its request had broken the server when the truth was
    /// that the server had been configured to refuse a report this size.
    #[tokio::test]
    async fn a_report_over_the_encoded_cap_is_413_and_names_the_setting() {
        use std::fs;
        let dir =
            std::env::temp_dir().join(format!("muundo-413-{}-{}", std::process::id(), line!()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("m.py"), "def f():\n    return 1\n").unwrap();

        // A cap the report's JSON certainly exceeds, and a spool budget large
        // enough that aggregate exhaustion (503) cannot be what fires.
        let app = build_app(
            test_state_with_encoded_cap(Some(ANALYZE_TEST_KEY), 8),
            1,
            30,
            CorsLayer::new(),
        );

        let (status, body) = analyze_root(app, dir.canonicalize().unwrap().to_str().unwrap()).await;
        assert_eq!(
            status,
            StatusCode::PAYLOAD_TOO_LARGE,
            "an over-cap report is a payload problem, not a server fault: {body}",
        );
        assert!(
            body.contains("MUUNDO_MAX_ENCODED_REPORT_BYTES"),
            "the refusal must name the setting that has to change: {body}",
        );
        assert!(
            body.contains("retrying"),
            "and say that retrying unchanged will not help: {body}",
        );
        // Not confusable with the OTHER 413, which names the spool budget.
        assert!(
            !body.contains("MUUNDO_MAX_SPOOL_BYTES"),
            "this is the encoded cap, not the spool capacity: {body}",
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
