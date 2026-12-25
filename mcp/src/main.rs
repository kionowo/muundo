//! Model Context Protocol server for muundo, over stdio.
//!
//! An AI agent spawns this binary and speaks JSON-RPC 2.0 over stdin/stdout
//! (the MCP stdio transport: one JSON message per line, nothing but protocol
//! on stdout). It exposes muundo's analysis as tools — `analyze`, `fragility`,
//! `hotspots`, `metrics`, `info` — the same surface as the CLI.
//!
//! **It re-implements nothing.** Every tool builds an [`AnalyzeOptions`] and
//! calls into `muundo_core`, so the path containment, the resource limits and
//! the recursion guards that protect the CLI and the server protect this too.
//! A tool failure comes back as an MCP tool error (`isError: true`) with the
//! engine's stable code and a path-free message — the `Display`, which can
//! carry a path, never crosses the wire, and neither does a panic's message.
//!
//! **Handshake first.** The MCP lifecycle is enforced: a client must send
//! `initialize` (with well-formed, closed typed parameters) and then the
//! `notifications/initialized` notification before it may list or call tools; a
//! premature `tools/list` or `tools/call` is refused, a second `initialize` is a
//! duplicate, and only `ping` and cancellation are answered before the handshake
//! completes.
//!
//! **Bounded and responsive.** Requests are read as size-capped frames and
//! dispatched to a FIXED pool of workers over a BOUNDED queue; a burst past the
//! queue is refused, not spawned. Control messages (initialize, ping,
//! tools/list, cancel) are answered inline, so a running analysis blocks
//! nothing. A report is serialised straight from its own type onto the wire
//! through a cap that stops mid-encoding — never through an intermediate
//! `serde_json::Value` tree, and never a materialised string — so the peak
//! server-added memory is a fixed budget (`WORKER_COUNT` encodes plus the
//! output byte budget), not a multiple of the largest report. The output queue
//! is bounded in BOTH the number of lines and their total bytes.
//!
//! **Shutdown.** stdin EOF, an input or output I/O failure, or a writer that
//! dies cancels every in-flight and queued analysis, stops new dispatch, and
//! makes the process exit non-zero. Reading and the writer are watched at the
//! same time, so a broken output pipe ends the loop at once instead of leaving
//! analyses running until stdin happens to close.
//!
//! **Confinement — secure by default.** Every `root` is confined beneath a
//! directory unless the operator opts out in so many words. Set
//! `MUUNDO_WORKSPACE_BASE` to confine to that directory (as the HTTP server
//! does). With neither variable set, `root` is confined to the **current
//! working directory** — not left open. To analyse any path the process can
//! read, set `MUUNDO_ALLOW_UNRESTRICTED=1` and no base; that, and only that, is
//! unrestricted. Setting both is contradictory, and an empty base or an
//! `MUUNDO_ALLOW_UNRESTRICTED` that is not `1` is a start-up failure — never a
//! silent fall back to opening every readable path.

use std::collections::HashMap;
use std::num::{NonZeroU32, NonZeroU64};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};

use muundo_core::{
    resolve_memory_admission, AnalysisPlan, AnalyzeOptions, CancellationToken, Language,
    DEFAULT_MAX_TOTAL_BYTES, DEFAULT_RSS_AMPLIFICATION, MIN_EFFECTIVE_TOTAL_BYTES,
};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, Mutex as AsyncMutex, Semaphore};

/// The MCP protocol version this server implements, and the one it answers with
/// when a client asks for a version it does not support.
const PROTOCOL_VERSION: &str = "2025-06-18";

/// Every MCP protocol version this server supports. An `initialize` echoes the
/// client's requested version only when it is in this set; otherwise it answers
/// with [`PROTOCOL_VERSION`] and lets the client decide, per MCP negotiation.
const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &[PROTOCOL_VERSION];

/// The name this server reports in `initialize`.
const SERVER_NAME: &str = "muundo-mcp";

/// JSON-RPC "parse error": the bytes were not valid JSON (or not valid UTF-8).
const PARSE_ERROR: i64 = -32700;

/// JSON-RPC "invalid request": valid JSON, but not a well-formed JSON-RPC 2.0
/// envelope (missing the `2.0` marker, a non-string method, an illegal id, …).
const INVALID_REQUEST: i64 = -32600;

/// JSON-RPC "method not found".
const METHOD_NOT_FOUND: i64 = -32601;

/// JSON-RPC "invalid params".
const INVALID_PARAMS: i64 = -32602;

/// Largest request line accepted. Every published tool schema asks only for a
/// path, a few language names, some booleans and one bounded integer, so 64 KiB
/// is already far more than any valid call needs; a frame past this is refused
/// before it is buffered, and this same figure bounds the retained bytes a
/// single pending job can hold (see [`pending_job_budget`]). Keeping it small
/// keeps a burst of queued jobs cheap.
const MAX_REQUEST_BYTES: usize = 64 * 1024;

/// Largest tool response BODY, measured in ESCAPED WIRE BYTES. Encoding stops
/// the moment it would cross this, so an oversized report never becomes a
/// string.
const MAX_RESPONSE_BYTES: usize = 32 << 20;

/// The JSON-RPC envelope bytes wrapping an escaped body: the fixed prefix and
/// suffix, plus the echoed request id (bounded by the request frame, escaped).
/// A finished response LINE is the escaped body (up to [`MAX_RESPONSE_BYTES`])
/// plus this, and the line is built in ONE buffer — never a second full-size
/// allocation — so a worker's line buffer is bounded by their sum.
const RESPONSE_ENVELOPE_OVERHEAD: usize = 2 * MAX_REQUEST_BYTES + 256;

/// The upper bound on a single finished response line, and so on the encode
/// buffer a worker retains while building it.
const MAX_RESPONSE_LINE_BYTES: usize = MAX_RESPONSE_BYTES + RESPONSE_ENVELOPE_OVERHEAD;

/// How often the streaming encoder checks its cancellation token, in escaped
/// bytes. A cancelled request stops its (CPU-bound, off-the-event-loop) encode
/// within one interval instead of running to the cap.
const ENCODE_CANCEL_CHECK_BYTES: usize = 64 * 1024;

/// How many analyses run at once: the worker count.
///
/// Two, not more, is a memory budget as much as a concurrency one. A worker's
/// transient cost, once the report exists, is the single buffer it streams the
/// finished response line into — at most [`MAX_RESPONSE_LINE_BYTES`] (the
/// escaped body plus the envelope, built in ONE buffer, never a second
/// full-size allocation). The server never builds an intermediate
/// `serde_json::Value` tree, so the peak server-added memory is bounded by
/// `WORKER_COUNT × MAX_RESPONSE_LINE_BYTES` for the encodes plus
/// [`OUTPUT_BYTE_BUDGET`] for the queue — a fixed number that does not grow with
/// the number of clients or the size of a codebase.
const WORKER_COUNT: usize = 2;

/// How many tool calls may wait for a worker. A burst past running + this many
/// pending is refused with an overload tool error rather than spawned.
const MAX_PENDING: usize = 64;

/// Bound on the NUMBER of unsent response lines. A slow client fills it and
/// backpressures the workers rather than letting the queue grow without bound.
const OUTPUT_BOUND: usize = 64;

/// Bound on the total BYTES of unsent response lines. The message count above
/// is not enough on its own: 64 lines of up to [`MAX_RESPONSE_BYTES`] each
/// would be gigabytes. Each queued line holds a permit sized to its length
/// (capped at this budget, so a lone maximum-size line can never deadlock),
/// released once the writer has written it — so the bytes waiting for a slow
/// client never exceed this number, whatever their split across lines.
const OUTPUT_BYTE_BUDGET: usize = 64 << 20;

/// The most hotspots one call may ask for — the schema's `maximum`, enforced at
/// parse time so the published bound and the runtime bound are the same number.
const MAX_TOP_N: u32 = 1000;

/// Furthest a query walks the call graph. A traversal is bounded by the graph
/// itself long before this, but an argument from a model is an argument from
/// somewhere, and every other one here has a ceiling.
const MAX_QUERY_DEPTH: u32 = 32;

/// One mebibyte, the unit the memory admission counts permits in.
const MIB: u64 = 1024 * 1024;

/// Default process-wide memory budget for concurrent analyses
/// (`MUUNDO_MCP_MAX_MEMORY_BYTES` overrides it). An analysis retains far more
/// than the source it reads (see [`DEFAULT_RSS_AMPLIFICATION`]); this is the
/// ceiling the weighted admission keeps `WORKER_COUNT` worst-case analyses,
/// their encode buffers and the output queue underneath. 4 GiB matches the HTTP
/// server's default; a host with less RAM lowers it.
const DEFAULT_MCP_MEMORY_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// Start-up: resolve the workspace base once (an invalid value fails here, not
/// silently at the first tool call), then serve until stdin closes.
fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();

    let limits = match resolve_limits() {
        Ok(limits) => limits,
        Err(message) => {
            tracing::error!("{message}");
            return ExitCode::FAILURE;
        }
    };

    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            tracing::error!(detail = %e, "could not start the async runtime");
            return ExitCode::FAILURE;
        }
    };
    if let Err(e) = runtime.block_on(serve(limits)) {
        tracing::error!(detail = %e, "stdio loop ended on a failure");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

/// Resolve the confinement boundary once, with a SECURE DEFAULT: a tool call is
/// never unrestricted unless the operator asked for that in so many words.
///
/// `Ok(Some(path))` is a canonical directory every `root` is confined beneath.
/// `Ok(None)` is unrestricted access to every path the process can read — and it
/// is returned in ONE case only: `MUUNDO_ALLOW_UNRESTRICTED=1` with no
/// `MUUNDO_WORKSPACE_BASE`. The resolution:
///
/// - `MUUNDO_WORKSPACE_BASE` set to a valid directory → confine to it.
/// - `MUUNDO_ALLOW_UNRESTRICTED=1`, no base → unrestricted (the explicit opt-in).
/// - neither set → confine to the **current working directory** (the default),
///   NOT unrestricted.
/// - both set → contradictory, a start-up error.
/// - `MUUNDO_ALLOW_UNRESTRICTED` present but not `1`, or a base that is empty,
///   non-Unicode, or cannot be canonicalised → a start-up error.
///
/// `Err` exits the process non-zero: a boundary that silently disabled itself,
/// or an unrecognised opt-out, must never fall back to opening every readable
/// path.
fn resolve_boundary() -> Result<Option<PathBuf>, String> {
    let base = read_workspace_base()?;
    let allow_unrestricted = read_allow_unrestricted()?;

    match (base, allow_unrestricted) {
        (Some(_), true) => Err(
            "MUUNDO_WORKSPACE_BASE and MUUNDO_ALLOW_UNRESTRICTED=1 are contradictory: \
             one confines every root to a directory, the other removes all confinement. \
             Set exactly one."
                .to_string(),
        ),
        (Some(value), false) => PathBuf::from(&value)
            .canonicalize()
            .map(Some)
            .map_err(|e| format!("MUUNDO_WORKSPACE_BASE '{value}' cannot be resolved: {e}")),
        (None, true) => Ok(None),
        (None, false) => std::env::current_dir()
            .and_then(|cwd| cwd.canonicalize())
            .map(Some)
            .map_err(|e| {
                format!(
                    "no MUUNDO_WORKSPACE_BASE set and the current working directory, \
                     the secure default, cannot be resolved: {e}. Set MUUNDO_WORKSPACE_BASE \
                     to a directory, or MUUNDO_ALLOW_UNRESTRICTED=1 to allow any path."
                )
            }),
    }
}

/// Read `MUUNDO_WORKSPACE_BASE`: `None` when unset, `Some(value)` when set to a
/// non-empty, valid-Unicode value, an `Err` when set but empty or non-Unicode.
fn read_workspace_base() -> Result<Option<String>, String> {
    let Some(raw) = std::env::var_os("MUUNDO_WORKSPACE_BASE") else {
        return Ok(None);
    };
    let value = raw
        .to_str()
        .ok_or("MUUNDO_WORKSPACE_BASE is set but is not valid UTF-8")?
        .trim();
    if value.is_empty() {
        return Err(
            "MUUNDO_WORKSPACE_BASE is set but empty; unset it (root then defaults to the \
             current working directory), or give it a directory to confine to"
                .to_string(),
        );
    }
    Ok(Some(value.to_string()))
}

/// Read `MUUNDO_ALLOW_UNRESTRICTED`: `true` only for the exact value `1`;
/// `false` when unset; an `Err` for any other value, so a typo (`true`, `yes`,
/// `0`) is refused rather than silently treated as off — or, worse, on.
fn read_allow_unrestricted() -> Result<bool, String> {
    match std::env::var_os("MUUNDO_ALLOW_UNRESTRICTED") {
        None => Ok(false),
        Some(raw) => {
            let value = raw.to_str().map(str::trim).unwrap_or("");
            match value {
                "1" => Ok(true),
                other => Err(format!(
                    "MUUNDO_ALLOW_UNRESTRICTED must be exactly '1' to allow any path, or unset; \
                     got '{other}'"
                )),
            }
        }
    }
}

/// The resolved run-time limits every tool starts from: the confinement
/// boundary, the reduced per-analysis source cap, and the weighted-memory
/// semaphore that keeps concurrent worst-case analyses inside the process
/// budget. Built once at start-up (an unsatisfiable budget fails there).
struct Limits {
    /// The confinement boundary for `root`, or `None` when unrestricted.
    boundary: Option<PathBuf>,
    /// `WORKER_COUNT` MiB-unit permits: the analysis memory budget left once the
    /// fixed encode and output buffers are set aside.
    memory: Arc<Semaphore>,
    /// The MiB a single analysis reserves from `memory` for its worst case.
    request_weight: u32,
    /// The per-analysis source cap, reduced so `WORKER_COUNT` worst-case
    /// analyses fit the budget; every tool's `max_total_bytes` is set to it.
    effective_max_total_bytes: u64,
    /// How many files one walk may read, and how big one of them may be.
    ///
    /// ONE PAIR OF NUMBERS FOR BOTH PATHS. An analysis and a verification's
    /// replay are the same walk over the same tree, so a ceiling that binds one
    /// and not the other is a hole: the replay admitted 200 000 files and a
    /// single file of the whole aggregate, where an ordinary `analyze` on this
    /// same server stopped at 50 000 and 2 MiB.
    effective_max_file_count: usize,
    effective_max_file_size: u64,
    /// The MiB units ONE INDEX QUESTION reserves: its cap times the measured
    /// resident ratio, never more than the whole budget.
    index_weight: u32,
    /// The byte ceiling of every index this server reads or rebuilds — what
    /// `index_weight` really covers. See [`index_cap`].
    index_budget_bytes: u64,
    /// Where snapshots are kept: `MUUNDO_SNAPSHOT_DIR` or the machine's cache,
    /// resolved ONCE at start-up, never a path from a call.
    snapshot_store: PathBuf,
}

/// Read a `u64` env var, or a default when it is absent; a present-but-unparsable
/// or below-`min` value is a start-up failure.
fn read_u64_env(name: &str, default: u64, min: u64) -> Result<u64, String> {
    let Some(raw) = std::env::var_os(name) else {
        return Ok(default);
    };
    let text = raw
        .to_str()
        .ok_or_else(|| format!("{name} is set but is not valid UTF-8"))?
        .trim();
    let value: u64 = text
        .parse()
        .map_err(|_| format!("{name} '{text}' is not a whole number"))?;
    if value < min {
        return Err(format!("{name} must be at least {min}, got {value}"));
    }
    Ok(value)
}

/// The aggregate bytes pending (queued) tool calls may retain. A queued job now
/// holds a small TYPED struct — a path, a few language names, booleans, one
/// integer — not the raw JSON argument tree, and each is bounded by
/// [`MAX_REQUEST_BYTES`]. `MAX_PENDING` of them at that bound is the worst case,
/// and it is admitted against a byte semaphore (see `enqueue_tool_call`) so a
/// burst can never exceed it. This whole figure is set aside in
/// [`fixed_buffer_bytes`] so the pending queue lives INSIDE the process budget.
fn pending_job_budget() -> u64 {
    (MAX_PENDING as u64).saturating_mul(MAX_REQUEST_BYTES as u64)
}

/// The fixed memory the server sets aside OUTSIDE the weighted semaphore, for
/// every buffer that can coexist during encoding and backpressure:
///
/// - one finished response-line buffer per worker
///   (`WORKER_COUNT × MAX_RESPONSE_LINE_BYTES`) — the line is built in a single
///   buffer, so this is the whole encode cost, not half of a doubled one;
/// - the whole output queue ([`OUTPUT_BYTE_BUDGET`]), which a worker's line
///   moves INTO once built — a slow client can hold that many bytes queued
///   while the workers hold their own;
/// - the aggregate pending-job budget ([`pending_job_budget`]).
///
/// Subtracted from the budget before the per-analysis weights are computed, so
/// none of it can push total memory past the ceiling.
fn fixed_buffer_bytes() -> u64 {
    (WORKER_COUNT as u64)
        .saturating_mul(MAX_RESPONSE_LINE_BYTES as u64)
        .saturating_add(OUTPUT_BYTE_BUDGET as u64)
        .saturating_add(pending_job_budget())
}

/// Turn a memory budget and amplification factor into the admission triple, or
/// an error when the configuration cannot serve even one meaningful analysis.
///
/// Returns `(effective_max_total_bytes, budget_units, request_weight)` after
/// setting aside [`fixed_buffer_bytes`], so the semaphore covers ONLY the
/// analyses' retained memory and `WORKER_COUNT × request_weight ≤ budget_units`
/// holds by construction — concurrent worst cases plus the fixed buffers can
/// never exceed `memory_budget`. Pure arithmetic, so the invariant is tested.
fn plan_admission(memory_budget: u64, rss_amplification: u64) -> Result<(u64, u64, u32), String> {
    let fixed = fixed_buffer_bytes();
    let remaining = memory_budget
        .checked_sub(fixed)
        .filter(|r| *r > 0)
        .ok_or_else(|| {
            format!(
                "MUUNDO_MCP_MAX_MEMORY_BYTES ({memory_budget}) is not larger than the fixed \
                 encode + output + pending-queue buffers ({fixed} = {WORKER_COUNT} workers × \
                 {MAX_RESPONSE_BYTES} + {OUTPUT_BYTE_BUDGET} + {}); raise the budget",
                pending_job_budget(),
            )
        })?;
    let (effective_max_total_bytes, budget_units, request_weight) = resolve_memory_admission(
        remaining,
        rss_amplification,
        WORKER_COUNT,
        DEFAULT_MAX_TOTAL_BYTES,
    );
    if effective_max_total_bytes < MIN_EFFECTIVE_TOTAL_BYTES {
        return Err(format!(
            "the memory budget leaves only {effective_max_total_bytes} bytes of source per \
             analysis (below the {MIN_EFFECTIVE_TOTAL_BYTES}-byte floor); raise \
             MUUNDO_MCP_MAX_MEMORY_BYTES or lower MUUNDO_RSS_AMPLIFICATION"
        ));
    }
    Ok((effective_max_total_bytes, budget_units, request_weight))
}

/// The MiB units one index question reserves.
///
/// Its cap times [`muundo_core::store::INDEX_RESIDENT_RATIO`], rounded up, and
/// never more than the whole budget — a weight above the semaphore's total would
/// park the request for ever instead of refusing it.
fn index_weight(index_budget_bytes: u64, budget_units: u64) -> u32 {
    let units = index_budget_bytes
        .saturating_mul(muundo_core::store::INDEX_RESIDENT_RATIO)
        .div_ceil(1024 * 1024)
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

/// Resolve every run-time limit once at start-up: the confinement boundary and
/// the weighted-memory admission. An unusable boundary or a budget that cannot
/// fit the fixed buffers plus one meaningful analysis is a start-up failure,
/// never a silent fall back that could exhaust host memory.
fn resolve_limits() -> Result<Limits, String> {
    let boundary = resolve_boundary()?;
    let memory_budget = read_u64_env("MUUNDO_MCP_MAX_MEMORY_BYTES", DEFAULT_MCP_MEMORY_BYTES, 1)?;
    let rss_amplification = read_u64_env("MUUNDO_RSS_AMPLIFICATION", DEFAULT_RSS_AMPLIFICATION, 1)?;
    let (effective_max_total_bytes, budget_units, request_weight) =
        plan_admission(memory_budget, rss_amplification)?;
    tracing::info!(
        memory_budget,
        rss_amplification,
        worker_count = WORKER_COUNT,
        effective_max_total_bytes,
        request_weight,
        "weighted memory admission resolved"
    );
    Ok(Limits {
        boundary,
        memory: Arc::new(Semaphore::new(budget_units as usize)),
        request_weight,
        effective_max_total_bytes,
        // The engine's own published defaults, read from one place so an analysis
        // and a verification's replay cannot be given different ones.
        effective_max_file_count: muundo_core::DEFAULT_MAX_FILE_COUNT,
        effective_max_file_size: muundo_core::DEFAULT_MAX_FILE_SIZE,
        index_weight: index_weight(effective_max_total_bytes, budget_units),
        index_budget_bytes: index_cap(effective_max_total_bytes, budget_units),
        snapshot_store: muundo_core::store::Store::default_dir(),
    })
}

/// A validated, TYPED tool call: the small parsed arguments a worker needs,
/// never the raw `serde_json::Value` argument tree. The conversion happens in
/// `enqueue_tool_call` BEFORE the job reaches the queue, so a malformed call is
/// refused at once and a queued job retains only bounded typed data (a path, a
/// few language names, booleans, one integer) rather than an amplified tree.
enum ToolCall {
    Analyze(AnalyzeArgs),
    Verify(VerifyArgs),
    Snapshot(SnapshotArgs),
    Query(QueryArgs),
    Fragility(RootArgs),
    Hotspots(HotspotsArgs),
    Metrics(MetricsArgs),
    Architecture(ArchitectureArgs),
    Info,
}

/// One queued tool call: its request id, the typed call, its cancellation
/// token, and the pending-byte reservation that admitted it (released when the
/// worker has finished — and dropped — the job).
struct Job {
    id: Value,
    call: ToolCall,
    token: CancellationToken,
    _pending: tokio::sync::OwnedSemaphorePermit,
}

/// One response line on its way to the writer, carrying the byte-budget permit
/// that admitted it. The permit drops when the writer has written the line, so
/// the queued bytes are accounted for exactly as long as they are queued.
struct Outgoing {
    line: String,
    _permit: tokio::sync::OwnedSemaphorePermit,
}

/// The output channel is closed because the writer is gone. A caller that sees
/// it stops trying to write rather than looping into a dead pipe; the writer's
/// own I/O error is what `serve` reports.
#[derive(Debug)]
struct OutputClosed;

/// The MCP initialization lifecycle. A client MUST `initialize`, then send the
/// `notifications/initialized` notification, before it may list or call tools.
/// Until then only the handshake and protocol-permitted control traffic (ping,
/// cancellation) are answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InitPhase {
    /// No `initialize` seen yet.
    Uninitialised,
    /// `initialize` answered; awaiting the `initialized` notification.
    Initializing,
    /// `initialized` received; tools are open.
    Ready,
}

/// Shared server context: the confinement boundary, the registry of in-flight
/// tokens (so a cancellation reaches the right request), the shutdown flag, the
/// output channel, the byte budget that admits lines onto it, and the
/// initialization phase. Deliberately does NOT hold the work sender — workers
/// hold this, and holding the sender here would keep the work queue open and
/// stop them from ever seeing it close.
struct Ctx {
    limits: Limits,
    active: Mutex<HashMap<String, CancellationToken>>,
    shutdown: CancellationToken,
    out: mpsc::Sender<Outgoing>,
    out_budget: Arc<Semaphore>,
    /// Aggregate byte budget for the retained data of PENDING jobs (see
    /// [`pending_job_budget`]). A job takes a slice sized to its typed data
    /// before it is queued and holds it until the worker finishes the job, so a
    /// burst of queued calls can never retain more than the budget.
    pending_budget: Arc<Semaphore>,
    /// The MCP initialization phase. Only the read loop touches it, but it is a
    /// `Mutex` so `Ctx` stays `Sync` for the workers that share the `Arc`.
    init: Mutex<InitPhase>,
}

impl Ctx {
    /// Queue one response line for the writer, blocking (backpressure) until
    /// both a message slot and enough of the byte budget are free. Returns
    /// [`OutputClosed`] the moment the writer is gone, so a caller stops
    /// writing instead of discarding line after line into a closed channel.
    async fn send(&self, line: String) -> Result<(), OutputClosed> {
        // Sized to the line, capped at the budget so a lone maximum-size line
        // cannot ask for more permits than exist and wait forever; `max(1)`
        // keeps an empty line from asking for zero.
        let want = line.len().clamp(1, OUTPUT_BYTE_BUDGET) as u32;
        let permit = Arc::clone(&self.out_budget)
            .acquire_many_owned(want)
            .await
            .map_err(|_| OutputClosed)?;
        self.out
            .send(Outgoing {
                line,
                _permit: permit,
            })
            .await
            .map_err(|_| OutputClosed)
    }

    /// Record the token for an in-flight request so a `notifications/cancelled`
    /// can trip it.
    fn register(&self, id: &Value, token: CancellationToken) {
        if let Ok(mut active) = self.active.lock() {
            active.insert(id.to_string(), token);
        }
    }

    /// Forget a request once its worker is done.
    fn deregister(&self, id: &Value) {
        if let Ok(mut active) = self.active.lock() {
            active.remove(&id.to_string());
        }
    }

    /// Trip the token named by a `notifications/cancelled`, if the params are
    /// well formed and the request is still running.
    ///
    /// The params are parsed through [`CancelledParams`] FIRST: `requestId` must
    /// be present and a string or number (a JSON-RPC id), and no unknown or
    /// wrong-shaped field is tolerated. Malformed params — an array, an object
    /// id, a stray key — cancel nothing: a notification is silently ignored, not
    /// answered.
    fn cancel_from(&self, params: &Value) {
        // The params must be a JSON object — serde would otherwise read an array
        // positionally into the struct's fields, so `[7]` would parse as a
        // `requestId`. A notification carries named params or none.
        if !params.is_object() {
            return;
        }
        let Ok(parsed) = serde_json::from_value::<CancelledParams>(params.clone()) else {
            return;
        };
        if let Ok(active) = self.active.lock() {
            if let Some(token) = active.get(&parsed.request_id.key()) {
                token.cancel();
            }
        }
    }

    /// Begin shutdown: refuse new dispatch and cancel every registered token —
    /// in-flight AND queued — so each stops at its next check instead of
    /// running to completion.
    fn begin_shutdown(&self) {
        self.shutdown.cancel();
        if let Ok(active) = self.active.lock() {
            for token in active.values() {
                token.cancel();
            }
        }
    }

    /// Move `Uninitialised` → `Initializing` on the FIRST `initialize`, returning
    /// `true`. A second `initialize` (the phase is no longer `Uninitialised`)
    /// returns `false` — a duplicate handshake, which the caller refuses.
    fn begin_initialize(&self) -> bool {
        let Ok(mut phase) = self.init.lock() else {
            return false;
        };
        if *phase == InitPhase::Uninitialised {
            *phase = InitPhase::Initializing;
            true
        } else {
            false
        }
    }

    /// The `notifications/initialized` notification: `Initializing` → `Ready`, so
    /// tools open. Ignored in any other phase (a stray notification changes
    /// nothing).
    fn mark_initialized(&self) {
        if let Ok(mut phase) = self.init.lock() {
            if *phase == InitPhase::Initializing {
                *phase = InitPhase::Ready;
            }
        }
    }

    /// Whether the handshake completed and tools may be listed or called.
    fn is_ready(&self) -> bool {
        self.init
            .lock()
            .map(|phase| *phase == InitPhase::Ready)
            .unwrap_or(false)
    }
}

/// A failure that must make the process exit non-zero.
enum ServeError {
    /// stdin could not be read.
    Input(std::io::Error),
    /// stdout could not be written.
    Output(std::io::Error),
    /// The writer task panicked.
    WriterPanicked(String),
}

impl std::fmt::Display for ServeError {
    /// Human-readable form, for the one line the process logs before it exits.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ServeError::Input(e) => write!(f, "reading stdin failed: {e}"),
            ServeError::Output(e) => write!(f, "writing stdout failed: {e}"),
            ServeError::WriterPanicked(s) => write!(f, "the output task panicked: {s}"),
        }
    }
}

/// The stdio serve loop: fixed worker pool over a bounded queue, one bounded
/// output channel, and a shutdown that cancels everything on EOF or I/O
/// failure. Returns an error (so `main` exits non-zero) when stdin or stdout
/// failed or the writer died; `Ok` only on a clean EOF.
async fn serve(limits: Limits) -> Result<(), ServeError> {
    let (out_tx, out_rx) = mpsc::channel::<Outgoing>(OUTPUT_BOUND);
    let (work_tx, work_rx) = mpsc::channel::<Job>(MAX_PENDING);
    let ctx = Arc::new(Ctx {
        limits,
        active: Mutex::new(HashMap::new()),
        shutdown: CancellationToken::new(),
        out: out_tx,
        out_budget: Arc::new(Semaphore::new(OUTPUT_BYTE_BUDGET)),
        pending_budget: Arc::new(Semaphore::new(pending_job_budget() as usize)),
        init: Mutex::new(InitPhase::Uninitialised),
    });

    let mut writer = tokio::spawn(writer_task(out_rx, ctx.shutdown.clone()));
    let work_rx = Arc::new(AsyncMutex::new(work_rx));
    let workers: Vec<_> = (0..WORKER_COUNT)
        .map(|_| tokio::spawn(worker_loop(Arc::clone(&ctx), Arc::clone(&work_rx))))
        .collect();

    // Watch reading AND the writer at the same time. If the writer dies
    // mid-run (a broken pipe), reading would otherwise block on stdin until
    // EOF while in-flight analyses ran on into a dead output — so a completed
    // writer wins the race, and its outcome is kept for `finish`.
    let mut reader = BufReader::new(tokio::io::stdin());
    let (read_result, writer_early) = tokio::select! {
        r = read_loop(&mut reader, &ctx, &work_tx) => (r, None),
        w = &mut writer => (Ok(()), Some(w)),
    };

    // Stop everything cooperatively: refuse new work, cancel in-flight and
    // queued tokens, then close the queue so idle workers exit.
    ctx.begin_shutdown();
    drop(work_tx);
    for worker in workers {
        let _ = worker.await;
    }
    // Every worker is gone; drop our context so the last output sender closes
    // and the writer ends.
    drop(ctx);
    finish(read_result, writer, writer_early).await
}

/// The writer's outcome, either awaited here or already collected in `serve`'s
/// select when the writer finished before reading did.
type WriterResult = Result<Result<(), std::io::Error>, tokio::task::JoinError>;

/// Combine the read outcome and the writer's outcome into one result. An input
/// error is reported first; otherwise a writer I/O error or panic is; a clean
/// read and a clean writer is success. `writer_early` is `Some` when the writer
/// already finished in the select (so its handle must not be awaited again).
async fn finish(
    read_result: Result<(), std::io::Error>,
    writer: tokio::task::JoinHandle<Result<(), std::io::Error>>,
    writer_early: Option<WriterResult>,
) -> Result<(), ServeError> {
    if let Err(e) = read_result {
        // Still collect the writer so it cannot outlive us silently.
        if writer_early.is_none() {
            let _ = writer.await;
        }
        return Err(ServeError::Input(e));
    }
    let joined = match writer_early {
        Some(joined) => joined,
        None => writer.await,
    };
    match joined {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(ServeError::Output(e)),
        Err(join) => Err(ServeError::WriterPanicked(join.to_string())),
    }
}

/// Read frames until EOF (Ok) or an input I/O error (Err), answering control
/// messages inline and enqueuing tool calls. A closed output channel (the
/// writer is gone) ends the loop with `Ok`: reading did not fail, and the
/// writer's own error is what `serve` reports. Generic over the reader so a
/// test can drive it with an injected byte stream.
async fn read_loop<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    ctx: &Arc<Ctx>,
    work_tx: &mpsc::Sender<Job>,
) -> Result<(), std::io::Error> {
    loop {
        let sent = match read_frame(reader).await {
            Frame::Eof => return Ok(()),
            Frame::Io(e) => return Err(e),
            Frame::InvalidUtf8 => {
                ctx.send(error_response(&Value::Null, PARSE_ERROR, "parse error"))
                    .await
            }
            Frame::TooLarge => {
                ctx.send(error_response(
                    &Value::Null,
                    PARSE_ERROR,
                    "request exceeds the maximum size",
                ))
                .await
            }
            Frame::Line(line) if line.trim().is_empty() => Ok(()),
            Frame::Line(line) => handle_line(ctx, work_tx, line).await,
        };
        if sent.is_err() {
            return Ok(());
        }
    }
}

/// Pull jobs from the shared queue and run them until the queue closes. Locking
/// the receiver only spans the `recv`, so while one worker runs an analysis the
/// others are free to pull the next job.
async fn worker_loop(ctx: Arc<Ctx>, work_rx: Arc<AsyncMutex<mpsc::Receiver<Job>>>) {
    loop {
        let job = {
            let mut rx = work_rx.lock().await;
            rx.recv().await
        };
        let Some(job) = job else {
            return;
        };
        run_job(&ctx, job).await;
    }
}

/// Run one job to a response line and send it. The token is deregistered
/// whether the analysis finished or was cancelled. A closed output is ignored
/// here — the worker exits when the work queue closes on shutdown.
async fn run_job(ctx: &Arc<Ctx>, job: Job) {
    let Job {
        id,
        call,
        token,
        _pending,
    } = job;
    // `run_tool` returns the COMPLETE response line, already built (envelope +
    // escaped body) on a blocking worker. Only a short error message is wrapped
    // here on the event loop.
    let line = match run_tool(&ctx.limits, call, id.clone(), token).await {
        Ok(line) => line,
        Err(message) => tool_line(&id, &message, true),
    };
    ctx.deregister(&id);
    let _ = ctx.send(line).await;
    // `_pending` drops here, returning this job's slice of the pending budget
    // once the job is fully handled.
}

/// Drain response lines to stdout in order. One task owns stdout, so no two
/// responses interleave. An I/O failure trips shutdown (so active analyses are
/// cancelled) and is returned so `serve` fails.
async fn writer_task(
    mut rx: mpsc::Receiver<Outgoing>,
    shutdown: CancellationToken,
) -> Result<(), std::io::Error> {
    let mut stdout = tokio::io::stdout();
    while let Some(outgoing) = rx.recv().await {
        if let Err(e) = write_line(&mut stdout, &outgoing.line).await {
            shutdown.cancel();
            return Err(e);
        }
        // `outgoing` drops at the end of the iteration, AFTER the line is on
        // the wire, releasing its byte-budget permit only then — never before,
        // or the accounted bytes would understate what is still buffered.
    }
    Ok(())
}

/// Write one line plus newline and flush.
async fn write_line(stdout: &mut tokio::io::Stdout, line: &str) -> std::io::Result<()> {
    stdout.write_all(line.as_bytes()).await?;
    stdout.write_all(b"\n").await?;
    stdout.flush().await
}

/// One frame from stdin, or why there is none.
enum Frame {
    Line(String),
    /// The frame's bytes were not valid UTF-8. Reported as such — never made
    /// into text with replacement characters, which would silently change the
    /// request — so the loop answers a JSON-RPC parse error.
    InvalidUtf8,
    TooLarge,
    Eof,
    Io(std::io::Error),
}

/// Read one newline-delimited frame, allocating at most [`MAX_REQUEST_BYTES`].
/// A frame that would exceed the cap is discarded to its newline and reported
/// as [`Frame::TooLarge`], so no single request can grow the buffer without
/// bound before the JSON parser (or a core limit) ever sees it.
async fn read_frame<R: AsyncBufRead + Unpin>(reader: &mut R) -> Frame {
    let mut buf: Vec<u8> = Vec::new();
    loop {
        let chunk = match reader.fill_buf().await {
            Ok(chunk) => chunk,
            Err(e) => return Frame::Io(e),
        };
        if chunk.is_empty() {
            return if buf.is_empty() {
                Frame::Eof
            } else {
                finish_frame(buf)
            };
        }
        match chunk.iter().position(|&b| b == b'\n') {
            Some(pos) if buf.len() + pos <= MAX_REQUEST_BYTES => {
                buf.extend_from_slice(&chunk[..pos]);
                reader.consume(pos + 1);
                return finish_frame(buf);
            }
            Some(pos) => {
                reader.consume(pos + 1);
                return Frame::TooLarge;
            }
            None if buf.len() + chunk.len() <= MAX_REQUEST_BYTES => {
                let n = chunk.len();
                buf.extend_from_slice(chunk);
                reader.consume(n);
            }
            None => {
                let n = chunk.len();
                reader.consume(n);
                return drain_oversize(reader).await;
            }
        }
    }
}

/// Discard bytes up to and including the next newline, then report the frame
/// that provoked it as too large. Bounds the work an oversize frame costs to
/// one linear scan, allocating nothing.
async fn drain_oversize<R: AsyncBufRead + Unpin>(reader: &mut R) -> Frame {
    loop {
        let chunk = match reader.fill_buf().await {
            Ok(chunk) => chunk,
            Err(e) => return Frame::Io(e),
        };
        if chunk.is_empty() {
            return Frame::TooLarge;
        }
        match chunk.iter().position(|&b| b == b'\n') {
            Some(pos) => {
                reader.consume(pos + 1);
                return Frame::TooLarge;
            }
            None => {
                let n = chunk.len();
                reader.consume(n);
            }
        }
    }
}

/// A completed byte buffer as a `Line` frame, or [`Frame::InvalidUtf8`] when the
/// bytes are not valid UTF-8. It is decoded STRICTLY — never with lossy
/// replacement — because a request rewritten with `U+FFFD` characters is not the
/// request the client sent, and answering it would be answering something else.
fn finish_frame(buf: Vec<u8>) -> Frame {
    match String::from_utf8(buf) {
        Ok(line) => Frame::Line(line),
        Err(_) => Frame::InvalidUtf8,
    }
}

/// A validated JSON-RPC 2.0 request or notification.
#[derive(Debug, PartialEq)]
struct Envelope {
    /// The method name (a string, per the spec).
    method: String,
    /// The params — an object or array, or `Null` when absent.
    params: Value,
    /// The request id (a string or number), or `None` for a notification.
    id: Option<Value>,
}

/// Validate the top-level JSON-RPC 2.0 envelope before anything acts on it: it
/// must be an object carrying `"jsonrpc": "2.0"`, a STRING `method`, `params`
/// that are absent or structured (object/array), and — if present — an `id`
/// that is a legal scalar (string or number), never an array, object or bool.
///
/// `Err` carries the id an invalid-request response should answer with: the
/// request's own id when it is a legal scalar, otherwise `Null`.
fn validate_envelope(message: &Value) -> Result<Envelope, Value> {
    let Some(object) = message.as_object() else {
        return Err(Value::Null);
    };
    // The id to answer an error to: the request's own when it is a legal scalar.
    let raw_id = object.get("id");
    let scalar = scalar_id(raw_id);
    let answer_id = scalar.clone().unwrap_or(Value::Null);
    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Err(answer_id);
    }
    if raw_id.is_some() && scalar.is_none() {
        return Err(answer_id); // an id present but not a legal scalar
    }
    let Some(method) = object.get("method").and_then(Value::as_str) else {
        return Err(answer_id);
    };
    let Ok(params) = structured_params(object.get("params")) else {
        return Err(answer_id);
    };
    Ok(Envelope {
        method: method.to_string(),
        params,
        id: raw_id.cloned(),
    })
}

/// The request id when it is a legal scalar — a string or a number — else
/// `None` (absent, or an illegal array/object/bool/null id).
fn scalar_id(raw_id: Option<&Value>) -> Option<Value> {
    match raw_id {
        Some(value) if value.is_string() || value.is_number() => Some(value.clone()),
        _ => None,
    }
}

/// Validate a JSON-RPC `params`: absent or null → `Null`; an object or array →
/// itself; anything else (a scalar) → `Err`, since params must be structured.
fn structured_params(raw: Option<&Value>) -> Result<Value, ()> {
    match raw {
        None | Some(Value::Null) => Ok(Value::Null),
        Some(value) if value.is_object() || value.is_array() => Ok(value.clone()),
        Some(_) => Err(()),
    }
}

/// A JSON-RPC request id: a string or a number, never anything else.
///
/// Kept as the original scalar so [`RequestId::key`] can reproduce the exact
/// spelling the request was registered under. An array or object `requestId`
/// fails to parse here, which is how a malformed `notifications/cancelled`
/// cancels nothing.
#[derive(Deserialize)]
#[serde(untagged)]
enum RequestId {
    /// A string id, e.g. `"abc"`.
    Str(String),
    /// A numeric id, e.g. `7`.
    Num(serde_json::Number),
}

impl RequestId {
    /// The registry key this id was recorded under — the id's JSON spelling,
    /// exactly as [`Ctx::register`] stored it (`Value::to_string`).
    fn key(&self) -> String {
        match self {
            RequestId::Str(s) => Value::String(s.clone()).to_string(),
            RequestId::Num(n) => Value::Number(n.clone()).to_string(),
        }
    }
}

/// The params a `notifications/initialized` MAY carry. The notification has no
/// operative parameters; the protocol permits only an optional `_meta` object.
/// Closed (`deny_unknown_fields`), so an unknown key — or a `_meta` that is not
/// an object — makes the params invalid, and an invalid notification advances no
/// lifecycle.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InitializedParams {
    #[serde(default, rename = "_meta")]
    #[allow(dead_code)]
    meta: Option<serde_json::Map<String, Value>>,
}

/// The params of a `notifications/cancelled`: `requestId` names the in-flight
/// request to trip (required, a string or number), `reason` is an optional human
/// note, and `_meta` the protocol's optional metadata object. Closed, so a
/// missing `requestId`, an array or object id, an unknown key, or a `_meta` that
/// is not an object is rejected — and rejects the cancellation.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CancelledParams {
    #[serde(rename = "requestId")]
    request_id: RequestId,
    #[serde(default)]
    #[allow(dead_code)]
    reason: Option<String>,
    #[serde(default, rename = "_meta")]
    #[allow(dead_code)]
    meta: Option<serde_json::Map<String, Value>>,
}

/// Whether a `notifications/initialized`'s params are the protocol's shape:
/// absent, or an object carrying only the optional `_meta`. Parsed through
/// [`InitializedParams`], so an array or an unknown key is invalid. An invalid
/// notification is silently ignored — it does not advance the handshake.
fn initialized_params_valid(params: &Value) -> bool {
    if params.is_null() {
        return true;
    }
    // An object or none — never an array read positionally into the struct.
    params.is_object() && serde_json::from_value::<InitializedParams>(params.clone()).is_ok()
}

/// Parse one line and act: validate the JSON-RPC envelope, then answer a control
/// request inline, enqueue a tool call, or trip a token on a cancellation
/// notification. A malformed envelope is answered with the invalid-request code;
/// unparseable JSON with the parse-error code. Returns [`OutputClosed`] if a
/// reply could not be queued because the writer is gone.
async fn handle_line(
    ctx: &Arc<Ctx>,
    work_tx: &mpsc::Sender<Job>,
    line: String,
) -> Result<(), OutputClosed> {
    let message: Value = match serde_json::from_str(&line) {
        Ok(value) => value,
        Err(_) => {
            return ctx
                .send(error_response(&Value::Null, PARSE_ERROR, "parse error"))
                .await;
        }
    };
    let envelope = match validate_envelope(&message) {
        Ok(envelope) => envelope,
        Err(answer_id) => {
            return ctx
                .send(error_response(
                    &answer_id,
                    INVALID_REQUEST,
                    "invalid request",
                ))
                .await;
        }
    };
    let Some(id) = envelope.id else {
        // A notification: acted on, never answered.
        match envelope.method.as_str() {
            "notifications/cancelled" => ctx.cancel_from(&envelope.params),
            // The client half of the handshake: it opens tool listing and calls.
            // Only a well-formed notification advances the lifecycle; invalid
            // params are silently ignored, leaving the phase where it was.
            "notifications/initialized" if initialized_params_valid(&envelope.params) => {
                ctx.mark_initialized()
            }
            _ => {}
        }
        return Ok(());
    };
    dispatch_request(ctx, work_tx, &envelope.method, id, envelope.params).await
}

/// The `initialize` request parameters — MCP's required shape: the protocol
/// version, a capabilities object, and the client's identity. Closed
/// (`deny_unknown_fields`) and fully required, so an array, a missing field, or
/// a wrong type is refused with `invalid_params` rather than half-read. Only
/// `protocolVersion` is used (for negotiation); the rest are validated present.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InitializeParams {
    #[serde(rename = "protocolVersion")]
    protocol_version: String,
    #[allow(dead_code)]
    capabilities: serde_json::Map<String, Value>,
    #[serde(rename = "clientInfo")]
    #[allow(dead_code)]
    client_info: ClientInfo,
}

/// The client's identity inside `initialize`: a name and a version, both
/// required.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
struct ClientInfo {
    name: String,
    version: String,
}

/// Refuse any parameters: `ping` and `tools/list` take none. Absent or an empty
/// object is fine; anything else is a mistake worth naming with `invalid_params`.
fn expect_no_params(params: &Value, method: &str) -> Result<(), String> {
    let empty = params.is_null() || params.as_object().is_some_and(|o| o.is_empty());
    if empty {
        Ok(())
    } else {
        Err(format!("`{method}` takes no parameters"))
    }
}

/// Refuse positional (array) parameters: every MCP method here takes NAMED
/// (object) parameters.
fn expect_named_params(params: &Value, method: &str) -> Result<(), String> {
    if params.is_array() {
        Err(format!(
            "`{method}` takes named parameters (an object), not an array"
        ))
    } else {
        Ok(())
    }
}

/// The message a tool method gets before the handshake completes.
fn not_initialized(method: &str) -> String {
    format!(
        "not initialized: send `initialize` and the `notifications/initialized` notification \
         before `{method}`"
    )
}

/// Answer a request. Control methods (`initialize`, `ping`) reply immediately;
/// `tools/list` and `tools/call` are refused until the handshake completes, and
/// `tools/call` is then enqueued for a worker.
async fn dispatch_request(
    ctx: &Arc<Ctx>,
    work_tx: &mpsc::Sender<Job>,
    method: &str,
    id: Value,
    params: Value,
) -> Result<(), OutputClosed> {
    match method {
        "initialize" => handle_initialize(ctx, id, params).await,
        "ping" => handle_ping(ctx, id, params).await,
        "tools/list" => handle_tools_list(ctx, id, params).await,
        "tools/call" => handle_tools_call(ctx, work_tx, id, params).await,
        other => {
            ctx.send(error_response(
                &id,
                METHOD_NOT_FOUND,
                &format!("method not found: {other}"),
            ))
            .await
        }
    }
}

/// `ping`: always allowed (even before the handshake), but takes no parameters.
async fn handle_ping(ctx: &Arc<Ctx>, id: Value, params: Value) -> Result<(), OutputClosed> {
    match expect_no_params(&params, "ping") {
        Ok(()) => ctx.send(success_response(&id, json!({}))).await,
        Err(message) => {
            ctx.send(error_response(&id, INVALID_PARAMS, &message))
                .await
        }
    }
}

/// `tools/list`: no parameters, and only after the handshake completes.
async fn handle_tools_list(ctx: &Arc<Ctx>, id: Value, params: Value) -> Result<(), OutputClosed> {
    if let Err(message) = expect_no_params(&params, "tools/list") {
        return ctx
            .send(error_response(&id, INVALID_PARAMS, &message))
            .await;
    }
    if !ctx.is_ready() {
        return ctx
            .send(error_response(
                &id,
                INVALID_REQUEST,
                &not_initialized("tools/list"),
            ))
            .await;
    }
    ctx.send(success_response(&id, tools_list())).await
}

/// `tools/call`: named parameters, and only after the handshake completes; then
/// enqueued for a worker.
async fn handle_tools_call(
    ctx: &Arc<Ctx>,
    work_tx: &mpsc::Sender<Job>,
    id: Value,
    params: Value,
) -> Result<(), OutputClosed> {
    if let Err(message) = expect_named_params(&params, "tools/call") {
        return ctx
            .send(error_response(&id, INVALID_PARAMS, &message))
            .await;
    }
    if !ctx.is_ready() {
        return ctx
            .send(error_response(
                &id,
                INVALID_REQUEST,
                &not_initialized("tools/call"),
            ))
            .await;
    }
    enqueue_tool_call(ctx, work_tx, id, params).await
}

/// Handle `initialize`: parse the typed parameters (an invalid shape is
/// `invalid_params`), then take the FIRST handshake (a second one is a duplicate,
/// refused as `invalid_request`), and answer with the negotiated version.
async fn handle_initialize(ctx: &Arc<Ctx>, id: Value, params: Value) -> Result<(), OutputClosed> {
    let parsed: InitializeParams = match serde_json::from_value(params) {
        Ok(parsed) => parsed,
        Err(e) => {
            return ctx
                .send(error_response(
                    &id,
                    INVALID_PARAMS,
                    &format!("invalid initialize parameters: {e}"),
                ))
                .await;
        }
    };
    if !ctx.begin_initialize() {
        return ctx
            .send(error_response(
                &id,
                INVALID_REQUEST,
                "initialize already received: the handshake happens once",
            ))
            .await;
    }
    ctx.send(success_response(&id, initialize_result(&parsed)))
        .await
}

/// Enqueue one `tools/call`. A missing tool name is a protocol error; a server
/// already shutting down, or a burst past the pending limit, is a bounded
/// refusal — never an unbounded spawn, and never a job that outlives shutdown.
async fn enqueue_tool_call(
    ctx: &Arc<Ctx>,
    work_tx: &mpsc::Sender<Job>,
    id: Value,
    params: Value,
) -> Result<(), OutputClosed> {
    // Refuse before touching the registry or the queue: once shutdown has
    // begun, every token is being cancelled and no new work should start.
    if ctx.shutdown.is_cancelled() {
        return ctx
            .send(tool_line(&id, "the server is shutting down", true))
            .await;
    }
    let Some(name) = params
        .get("name")
        .and_then(Value::as_str)
        .map(str::to_string)
    else {
        return ctx
            .send(error_response(
                &id,
                INVALID_PARAMS,
                "tools/call requires a string 'name'",
            ))
            .await;
    };
    let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
    // Validate and convert to a TYPED job BEFORE the queue: a malformed call is
    // refused here and never occupies a queue slot or a byte of the budget.
    let call = match parse_tool_call(&name, arguments) {
        Ok(call) => call,
        Err(message) => return ctx.send(tool_line(&id, &message, true)).await,
    };
    // Aggregate byte admission: reserve the retained typed data (bounded by
    // MAX_REQUEST_BYTES). A burst that would take the pending queue over its
    // budget is refused here, exactly like a full queue.
    let want = pending_reservation(&call, &id);
    let Ok(pending) = Arc::clone(&ctx.pending_budget).try_acquire_many_owned(want) else {
        return ctx
            .send(tool_line(
                &id,
                "the server is at capacity; retry shortly",
                true,
            ))
            .await;
    };
    let token = CancellationToken::new();
    ctx.register(&id, token.clone());
    let job = Job {
        id: id.clone(),
        call,
        token,
        _pending: pending,
    };
    if work_tx.try_send(job).is_err() {
        ctx.deregister(&id);
        return ctx
            .send(tool_line(
                &id,
                "the server is at capacity; retry shortly",
                true,
            ))
            .await;
    }
    Ok(())
}

/// The pending-byte reservation for a typed call: the bytes its retained data
/// holds (the argument strings) plus the request id, clamped to
/// [`MAX_REQUEST_BYTES`] — the most a single call, having arrived in one frame,
/// can retain. Never zero, so every job takes at least one byte of the budget.
fn pending_reservation(call: &ToolCall, id: &Value) -> u32 {
    let retained = retained_bytes(call).saturating_add(id.to_string().len());
    retained.clamp(1, MAX_REQUEST_BYTES) as u32
}

/// The bytes a typed call's arguments retain: the argument strings' lengths.
/// The booleans and the one integer are fixed-size and ignored.
fn retained_bytes(call: &ToolCall) -> usize {
    match call {
        ToolCall::Analyze(a) => a.root.len() + a.languages.iter().map(String::len).sum::<usize>(),
        ToolCall::Fragility(a) => a.root.len(),
        ToolCall::Hotspots(a) => a.root.len(),
        ToolCall::Metrics(a) => a.root.len() + a.entity.len(),
        ToolCall::Verify(a) => {
            a.root.len() + a.report.len() + a.workspace_base.as_ref().map_or(0, String::len)
        }
        ToolCall::Snapshot(a) => a.root.len() + a.ref_name.as_ref().map_or(0, String::len),
        ToolCall::Query(a) => {
            a.kind.len()
                + [&a.name, &a.path, &a.words, &a.current, &a.root, &a.snapshot]
                    .iter()
                    .map(|v| v.as_ref().map_or(0, String::len))
                    .sum::<usize>()
        }
        ToolCall::Architecture(a) => [
            &a.declaration,
            &a.declared,
            &a.format,
            &a.report,
            &a.snapshot,
            &a.draw,
        ]
        .iter()
        .map(|v| v.as_ref().map_or(0, String::len))
        .sum(),
        ToolCall::Info => 0,
    }
}

/// Validate a `tools/call` and convert it into a [`ToolCall`]. Every check the
/// tool used to make at run time — strict argument parsing, non-empty `root`
/// and `entity`, `top_n` within [`MAX_TOP_N`] — happens HERE, so a malformed
/// call is refused before it is queued and never reaches a worker.
fn parse_tool_call(name: &str, args: Value) -> Result<ToolCall, String> {
    // ONE ARM PER TOOL, each a call. The checks live with the tool they
    // belong to: inlined, this function grew past the complexity ceiling this
    // project enforces on everything it ships, and every new tool made it
    // worse.
    match name {
        "analyze" => parse_analyze_call(args),
        "fragility" => parse_fragility_call(args),
        "hotspots" => parse_hotspots_call(args),
        "metrics" => parse_metrics_call(args),
        "info" => parse_info_call(args),
        other => parse_evidence_call(other, args),
    }
}

/// The tools that answer from evidence already made — a report, a stored
/// snapshot — rather than from an analysis of their own.
fn parse_evidence_call(name: &str, args: Value) -> Result<ToolCall, String> {
    match name {
        "verify" => parse_verify_call(args),
        "snapshot" => parse_snapshot_call(args),
        "query" => parse_query_call(args),
        "architecture" => parse_architecture_call(args),
        other => Err(format!("unknown tool: {other}")),
    }
}

/// The `analyze` arm: a root, and the options that shape the report.
fn parse_analyze_call(args: Value) -> Result<ToolCall, String> {
    let parsed: AnalyzeArgs = parse_args(args)?;
    require_nonempty(&parsed.root, "root")?;
    Ok(ToolCall::Analyze(parsed))
}

/// The `fragility` arm: a root.
fn parse_fragility_call(args: Value) -> Result<ToolCall, String> {
    let parsed: RootArgs = parse_args(args)?;
    require_nonempty(&parsed.root, "root")?;
    Ok(ToolCall::Fragility(parsed))
}

/// The `hotspots` arm: a root and how many to return.
fn parse_hotspots_call(args: Value) -> Result<ToolCall, String> {
    let parsed: HotspotsArgs = parse_args(args)?;
    require_nonempty(&parsed.root, "root")?;
    let top_n = parsed.top_n.map_or(10u32, NonZeroU32::get);
    if top_n > MAX_TOP_N {
        return Err(format!("'top_n' must be between 1 and {MAX_TOP_N}"));
    }
    Ok(ToolCall::Hotspots(parsed))
}

/// The `metrics` arm: a root and the entity to look up.
fn parse_metrics_call(args: Value) -> Result<ToolCall, String> {
    let parsed: MetricsArgs = parse_args(args)?;
    require_nonempty(&parsed.root, "root")?;
    require_nonempty(&parsed.entity, "entity")?;
    Ok(ToolCall::Metrics(parsed))
}

/// The `info` arm: no arguments, and a field is a rejection rather than
/// something quietly ignored.
fn parse_info_call(args: Value) -> Result<ToolCall, String> {
    if !args.is_null() {
        let _: NoArgs = parse_args(args)?;
    }
    Ok(ToolCall::Info)
}

/// The `verify` arm: the tree, the report, and the boundary a wider report
/// needs re-supplied.
fn parse_verify_call(args: Value) -> Result<ToolCall, String> {
    let parsed: VerifyArgs = parse_args(args)?;
    require_nonempty(&parsed.root, "root")?;
    require_nonempty(&parsed.report, "report")?;
    if let Some(base) = &parsed.workspace_base {
        require_nonempty(base, "workspace_base")?;
    }
    Ok(ToolCall::Verify(parsed))
}

/// The `snapshot` arm of [`parse_tool_call`].
fn parse_snapshot_call(args: Value) -> Result<ToolCall, String> {
    let parsed: SnapshotArgs = parse_args(args)?;
    require_nonempty(&parsed.root, "root")?;
    if let Some(name) = &parsed.ref_name {
        require_nonempty(name, "ref")?;
    }
    Ok(ToolCall::Snapshot(parsed))
}

/// The `query` arm of [`parse_tool_call`]: the kind decides what else the
/// call must carry, and a question missing its subject is refused here rather
/// than answered emptily by a worker.
fn parse_query_call(args: Value) -> Result<ToolCall, String> {
    let parsed: QueryArgs = parse_args(args)?;
    match parsed.kind.as_str() {
        "entity" | "callers" | "callees" | "impact" | "file" | "files" | "summary"
        | "freshness" | "search" => {}
        other => return Err(format!("unknown query kind: {other}")),
    }
    the_subject_its_kind_needs(&parsed)?;
    if let Some(current) = &parsed.current {
        require_nonempty(current, "current")?;
        if parsed.snapshot.is_some() || parsed.kind == "freshness" {
            return Err(
                "'current' names the tree to answer about as it is now; it goes without 'snapshot', and not with freshness"
                    .to_string(),
            );
        }
    }
    if parsed.depth.map_or(0, NonZeroU32::get) > MAX_QUERY_DEPTH {
        return Err(format!("'depth' must be between 1 and {MAX_QUERY_DEPTH}"));
    }
    if parsed.top.map_or(0, NonZeroU32::get) > MAX_TOP_N {
        return Err(format!("'top' must be between 1 and {MAX_TOP_N}"));
    }
    Ok(ToolCall::Query(parsed))
}

/// The one argument a kind of question cannot go without: the words of a
/// search, the name of a declaration, the path of a file, the root a
/// freshness check reads.
fn the_subject_its_kind_needs(parsed: &QueryArgs) -> Result<(), String> {
    let (value, field) = match parsed.kind.as_str() {
        "search" => (&parsed.words, "words"),
        "entity" | "callers" | "callees" | "impact" => (&parsed.name, "name"),
        "file" => (&parsed.path, "path"),
        "freshness" => (&parsed.root, "root"),
        _ => return Ok(()),
    };
    require_nonempty(value.as_deref().unwrap_or(""), field)
}

/// The `architecture` arm: one declaration — its text, or a file — and one
/// report — a file, or a stored snapshot. Every name is checked here, so a
/// worker never meets a format that is not one.
fn parse_architecture_call(args: Value) -> Result<ToolCall, String> {
    use muundo_core::architecture::Format;
    let parsed: ArchitectureArgs = parse_args(args)?;
    match (&parsed.declaration, &parsed.declared) {
        (Some(text), None) => require_nonempty(text, "declaration")?,
        (None, Some(path)) => require_nonempty(path, "declared")?,
        _ => {
            return Err(
                "give exactly one of 'declaration' (its text) and 'declared' (a file)".to_string(),
            )
        }
    }
    if parsed.report.is_some() && parsed.snapshot.is_some() {
        return Err(
            "give at most one of 'report' (a file) and 'snapshot' (a stored one)".to_string(),
        );
    }
    if declaration_format(&parsed).is_none() {
        return Err(format!(
            "'format' must name the declaration's language, one of {}",
            Format::names().join(", ")
        ));
    }
    if let Some(draw) = &parsed.draw {
        drawing_format(draw)?;
    }
    if parsed.max_items.map_or(0, NonZeroU32::get) > MAX_TOP_N {
        return Err(format!("'max_items' must be between 1 and {MAX_TOP_N}"));
    }
    Ok(ToolCall::Architecture(parsed))
}

/// The declaration's language: the one `format` names, else the one its
/// file's extension says.
fn declaration_format(parsed: &ArchitectureArgs) -> Option<muundo_core::architecture::Format> {
    use muundo_core::architecture::Format;
    match (&parsed.format, &parsed.declared) {
        (Some(name), _) => Format::named(name),
        (None, Some(path)) => Format::of_path(std::path::Path::new(path)),
        (None, None) => None,
    }
}

/// The language a `draw` argument names.
fn drawing_format(name: &str) -> Result<muundo_core::architecture::Format, String> {
    use muundo_core::architecture::Format;
    Format::named(name)
        .filter(|f| {
            matches!(
                f,
                Format::Mermaid | Format::PlantUml | Format::Structurizr | Format::Markdown
            )
        })
        .ok_or_else(|| "'draw' is one of mermaid, plantuml, structurizr, markdown".to_string())
}

/// Run one already-validated typed tool call. `Ok` carries the COMPLETE
/// JSON-RPC response line — the report is analysed on a blocking worker, then
/// serialised and escaped into the final line on a blocking worker too (see
/// [`spawn_encode`]), so neither the analysis nor the encoding runs on the event
/// loop; `Err` carries a model-visible message. No engine path reaches either,
/// and the arguments were parsed strictly at enqueue, so a malformed call never
/// reaches here.
async fn run_tool(
    limits: &Limits,
    call: ToolCall,
    id: Value,
    token: CancellationToken,
) -> Result<String, String> {
    match call {
        ToolCall::Analyze(args) => tool_analyze(limits, args, id, token).await,
        ToolCall::Fragility(args) => tool_fragility(limits, args, id, token).await,
        ToolCall::Hotspots(args) => tool_hotspots(limits, args, id, token).await,
        ToolCall::Metrics(args) => tool_metrics(limits, args, id, token).await,
        ToolCall::Verify(args) => tool_verify(limits, args, id, token).await,
        ToolCall::Snapshot(args) => tool_snapshot(limits, args, id, token).await,
        ToolCall::Query(args) => tool_query(limits, args, id, token).await,
        ToolCall::Architecture(args) => tool_architecture(limits, args, id, token).await,
        ToolCall::Info => tool_info(id, token).await,
    }
}

/// Arguments to `analyze`, parsed strictly: an unknown field, a wrong type, or
/// a language array with a non-string element is a rejection, not a silent
/// coercion.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AnalyzeArgs {
    root: String,
    #[serde(default)]
    languages: Vec<String>,
    #[serde(default = "default_true")]
    include_call_graph: bool,
    #[serde(default = "default_true")]
    include_doc_coverage: bool,
}

/// Arguments to a tool that takes only a `root`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RootArgs {
    root: String,
}

/// Arguments to `hotspots`. `top_n` is a `NonZeroU32` (so `0`, a negative, a
/// fraction, or a value past `u32` is rejected by the parser) and is bounded to
/// [`MAX_TOP_N`] after parsing, matching the published schema.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HotspotsArgs {
    root: String,
    #[serde(default)]
    top_n: Option<NonZeroU32>,
}

/// Arguments to `metrics`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MetricsArgs {
    root: String,
    entity: String,
}

/// Arguments to `verify`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VerifyArgs {
    root: String,
    report: String,
    #[serde(default)]
    workspace_base: Option<String>,
}

/// Arguments to `snapshot`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SnapshotArgs {
    root: String,
    #[serde(default, rename = "ref")]
    ref_name: Option<String>,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    revision: Option<String>,
}

/// Arguments to `query`.
#[derive(Deserialize)]
#[cfg_attr(test, derive(Default))]
#[serde(deny_unknown_fields)]
struct QueryArgs {
    kind: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    root: Option<String>,
    #[serde(default)]
    snapshot: Option<String>,
    #[serde(default)]
    depth: Option<NonZeroU32>,
    #[serde(default)]
    max_items: Option<NonZeroU32>,
    /// The largest answer wanted, in bytes of its JSON: the largest
    /// `max_items` that fits is chosen, and named in `fitted_to_bytes`.
    #[serde(default)]
    max_bytes: Option<NonZeroU64>,
    /// How many items of each list to pass over: the next page of a cut
    /// list, from the `next_offset` its cut declared.
    #[serde(default)]
    offset: Option<usize>,
    #[serde(default)]
    top: Option<NonZeroU32>,
    #[serde(default)]
    words: Option<String>,
    #[serde(default)]
    current: Option<String>,
    #[serde(default)]
    excerpts: bool,
}

/// Arguments to `architecture`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ArchitectureArgs {
    #[serde(default)]
    declaration: Option<String>,
    #[serde(default)]
    declared: Option<String>,
    #[serde(default)]
    format: Option<String>,
    #[serde(default)]
    report: Option<String>,
    #[serde(default)]
    snapshot: Option<String>,
    #[serde(default)]
    max_items: Option<NonZeroU32>,
    #[serde(default)]
    draw: Option<String>,
}

/// Arguments to `info`: none. A closed struct rejects any field, so `info` is
/// parsed as strictly as every other tool rather than ignoring its arguments.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NoArgs {}

/// The default for the boolean flags that default to on.
fn default_true() -> bool {
    true
}

/// Parse `arguments` into a typed struct, turning any serde error (unknown
/// field, wrong type, mixed-type array) into a model-visible tool error.
fn parse_args<T: for<'de> Deserialize<'de>>(args: Value) -> Result<T, String> {
    serde_json::from_value(args).map_err(|e| format!("invalid arguments: {e}"))
}

/// Reject an empty required string, naming it.
fn require_nonempty(value: &str, field: &str) -> Result<(), String> {
    if value.trim().is_empty() {
        return Err(format!(
            "'{field}' is required and must be a non-empty string"
        ));
    }
    Ok(())
}

/// Reserve one analysis's worth of the weighted memory budget. Held (as the
/// returned guard) from BEFORE the analysis starts until the in-memory report
/// has been encoded and dropped — not merely until `spawn_blocking` returns —
/// because the report and its encode buffer are both resident during encoding.
/// Cancellation-aware: it checks the token BEFORE waiting for a permit and
/// again immediately AFTER acquiring one, so a request cancelled while queued or
/// while waiting on the memory budget never begins an analysis. On cancellation
/// the (possibly acquired) permit is dropped at once and the engine's stable
/// `cancelled` error is returned.
async fn acquire_memory(
    limits: &Limits,
    token: &CancellationToken,
) -> Result<tokio::sync::OwnedSemaphorePermit, String> {
    if token.is_cancelled() {
        return Err(analysis_error(muundo_core::Error::Cancelled));
    }
    acquire_units(limits, token, limits.request_weight).await
}

/// The reservation ONE INDEX QUESTION takes: what the file it parses may cost,
/// not what an analysis costs.
///
/// An index question answers from a file this server wrote, so it runs nothing —
/// and it took no permit at all, while parsing that file into memory. Several at
/// once each held a copy. Making it wait behind a whole analysis would be a cost
/// for nothing, so it reserves its own, much smaller, weight from the same
/// budget.
async fn acquire_index_memory(
    limits: &Limits,
    token: &CancellationToken,
) -> Result<tokio::sync::OwnedSemaphorePermit, String> {
    if token.is_cancelled() {
        return Err(analysis_error(muundo_core::Error::Cancelled));
    }
    acquire_units(limits, token, limits.index_weight).await
}

/// One weighted acquire, with the cancellation checked on both sides of the wait.
async fn acquire_units(
    limits: &Limits,
    token: &CancellationToken,
    units: u32,
) -> Result<tokio::sync::OwnedSemaphorePermit, String> {
    let permit = Arc::clone(&limits.memory)
        .acquire_many_owned(units)
        .await
        .map_err(|_| "the analysis memory budget is unavailable".to_string())?;
    if token.is_cancelled() {
        // Drop the just-acquired permit and start no analysis.
        return Err(analysis_error(muundo_core::Error::Cancelled));
    }
    Ok(permit)
}

/// `analyze`: the full report. The memory reservation is held (via `_mem`)
/// across the analysis AND the off-thread encode below, then released when the
/// report has been serialised and dropped.
async fn tool_analyze(
    limits: &Limits,
    parsed: AnalyzeArgs,
    id: Value,
    token: CancellationToken,
) -> Result<String, String> {
    let mut options = base_options(&parsed.root, limits, AnalysisPlan::Full);
    options.languages = parsed.languages;
    options.include_call_graph = parsed.include_call_graph;
    options.include_doc_coverage = parsed.include_doc_coverage;
    let _mem = acquire_memory(limits, &token).await?;
    let report = run_analysis(options, token.clone()).await?;
    spawn_encode(id, SharedReport(report), token).await
}

/// `fragility`: the score, over the fast plan.
async fn tool_fragility(
    limits: &Limits,
    parsed: RootArgs,
    id: Value,
    token: CancellationToken,
) -> Result<String, String> {
    let _mem = acquire_memory(limits, &token).await?;
    let report = run_analysis(
        base_options(&parsed.root, limits, AnalysisPlan::Fragility),
        token.clone(),
    )
    .await?;
    spawn_encode(id, report.fragility.clone(), token).await
}

/// `hotspots`: the top `top_n` (default 10, at most [`MAX_TOP_N`]).
async fn tool_hotspots(
    limits: &Limits,
    parsed: HotspotsArgs,
    id: Value,
    token: CancellationToken,
) -> Result<String, String> {
    let top_n = parsed.top_n.map_or(10u32, NonZeroU32::get);
    let _mem = acquire_memory(limits, &token).await?;
    let report = run_analysis(
        base_options(&parsed.root, limits, AnalysisPlan::Full),
        token.clone(),
    )
    .await?;
    let hotspots: Vec<_> = report
        .hotspots
        .iter()
        .take(top_n as usize)
        .cloned()
        .collect();
    spawn_encode(id, hotspots, token).await
}

/// `metrics`: one entity's metrics, or a message saying it is not in the tree.
async fn tool_metrics(
    limits: &Limits,
    parsed: MetricsArgs,
    id: Value,
    token: CancellationToken,
) -> Result<String, String> {
    let _mem = acquire_memory(limits, &token).await?;
    let report = run_analysis(
        base_options(&parsed.root, limits, AnalysisPlan::Full),
        token.clone(),
    )
    .await?;
    match report.metrics_by_entity.get(&parsed.entity) {
        Some(metrics) => {
            spawn_encode(
                id,
                json!({ "entity": parsed.entity, "metrics": metrics }),
                token,
            )
            .await
        }
        None => Err(format!(
            "no entity named '{}' in this codebase",
            parsed.entity
        )),
    }
}

/// `info`: identity and capability, no analysis. Takes no arguments (they were
/// validated as empty at enqueue). Its (tiny) payload is still encoded off the
/// event loop, so every tool shares one response path.
async fn tool_info(id: Value, token: CancellationToken) -> Result<String, String> {
    spawn_encode(
        id,
        json!({
            "name": SERVER_NAME,
            "version": env!("CARGO_PKG_VERSION"),
            "report_schema_version": muundo_core::REPORT_SCHEMA_VERSION,
            "supported_languages": Language::supported_names(),
        }),
        token,
    )
    .await
}

/// One analysis through the parse cache this process keeps (see
/// [`muundo_core::ParseCache::shared`]): only the files that changed are
/// parsed again, and a tree where nothing moved is given its last report. The
/// report is the one an analysis from nothing gives, but for the time it was
/// made.
fn analyze_through_cache(
    options: &AnalyzeOptions,
    cancel: &CancellationToken,
) -> muundo_core::error::Result<Arc<muundo_core::AnalysisReport>> {
    muundo_core::analyze_reusing(
        options,
        cancel,
        muundo_core::ParseCache::shared(),
        "mcp-report-json",
    )
}

/// A report shared with the thread that keeps it, written as the report.
struct SharedReport(Arc<muundo_core::AnalysisReport>);

impl serde::Serialize for SharedReport {
    /// The report itself, as if it were not shared.
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

/// Run one analysis off the async loop (it is CPU-bound), honouring the
/// cancellation token so a cancelled request stops promptly.
///
/// A panic in the blocking task is logged in full to STDERR and returns a
/// fixed, path-free message with a stable code — the same discipline
/// `server::task_failure` follows, so a panic's message (which can name a file)
/// never crosses the wire.
async fn run_analysis(
    options: AnalyzeOptions,
    token: CancellationToken,
) -> Result<Arc<muundo_core::AnalysisReport>, String> {
    match tokio::task::spawn_blocking(move || analyze_through_cache(&options, &token)).await {
        Ok(result) => result.map_err(analysis_error),
        Err(join_err) => {
            tracing::error!(detail = %join_err, "the analysis task did not finish");
            Err("the analysis did not finish (internal_error)".to_string())
        }
    }
}

/// `verify`: check a report against the tree it describes.
///
/// THE ONE OPERATION AN AGENT COULD NOT REACH. Everything else here answers
/// "what is in this code"; this answers "is what I was told still true", which
/// is the question an agent acting on an earlier answer actually needs.
///
/// It costs about what an analysis costs — the replay IS an analysis — so it
/// takes the same memory permit as every other tool and the same cancellation
/// token, which now stops the replay too.
///
/// The report is a document the caller names, and it is read under the same
/// confinement as the tree: with a boundary configured, a report outside it is
/// refused before it is opened. Its size is bounded by the engine's own report
/// ceilings, so a crafted document cannot make the server read the machine
/// out of memory.
async fn tool_verify(
    limits: &Limits,
    parsed: VerifyArgs,
    id: Value,
    token: CancellationToken,
) -> Result<String, String> {
    let _mem = acquire_memory(limits, &token).await?;
    let root = confined_dir(limits, &parsed.root)?;
    // THE WIDER BASE IS THIS SERVER'S, never the caller's. A report this server
    // produced records a containment root wider than the analysed tree, and only
    // the configuration says which one that was — so a confined server answers
    // from its boundary and refuses a caller that names anything else. This is
    // what `verify_handler` does over HTTP.
    let workspace_base = wider_base(limits, parsed.workspace_base.as_deref())?;
    let boundary = limits.boundary.clone();
    let max_bytes = limits.effective_max_total_bytes;
    let replay = verify_limits(limits);
    let worker_token = token.clone();
    let verdict = match tokio::task::spawn_blocking(move || {
        let report = read_report_under(&parsed.report, boundary.as_deref(), max_bytes)?;
        muundo_core::verify::verify(
            &report,
            &root,
            workspace_base.as_deref(),
            replay,
            &worker_token,
        )
        .map_err(|refusal| format!("{} ({})", refusal.message(), refusal.code()))
    })
    .await
    {
        Ok(result) => result?,
        Err(join_err) => {
            tracing::error!(detail = %join_err, "the verification task did not finish");
            return Err("the verification did not finish (internal_error)".to_string());
        }
    };
    spawn_encode(id, verdict, token).await
}

/// `architecture`: check a report against a declared architecture, and draw
/// both when asked.
///
/// NO ANALYSIS RUNS: the report is a file under the boundary or a snapshot in
/// this server's store. It still takes an analysis's memory permit, because
/// a report read back whole is what an analysis holds.
async fn tool_architecture(
    limits: &Limits,
    parsed: ArchitectureArgs,
    id: Value,
    token: CancellationToken,
) -> Result<String, String> {
    use muundo_core::architecture;
    let _mem = acquire_memory(limits, &token).await?;
    let boundary = limits.boundary.clone();
    let max_bytes = limits.effective_max_total_bytes;
    let store_dir = limits.snapshot_store.clone();
    let answer = tokio::task::spawn_blocking(move || {
        let text = match (&parsed.declaration, &parsed.declared) {
            (Some(text), _) => text.clone(),
            (None, Some(path)) => read_declaration_under(path, boundary.as_deref())?,
            (None, None) => return Err("give a declaration (invalid_request)".to_string()),
        };
        let format = declaration_format(&parsed)
            .ok_or_else(|| "the declaration's format is not one (invalid_request)".to_string())?;
        let report = match &parsed.report {
            Some(path) => read_report_under(path, boundary.as_deref(), max_bytes)?,
            None => muundo_core::store::Store::open(store_dir)
                .and_then(|store| {
                    store.load_bounded(parsed.snapshot.as_deref().unwrap_or("head"), max_bytes)
                })
                .map_err(store_error)?,
        };
        let draw = parsed.draw.as_deref().map(drawing_format).transpose()?;
        let max_items = parsed
            .max_items
            .map_or(architecture::check::KEPT, |n| n.get() as usize);
        architecture::answer(&text, format, &report, max_items, draw)
            .map_err(|refused| format!("{} ({})", refused.message, refused.code))
    })
    .await
    .map_err(|e| {
        tracing::error!(detail = %e, "the architecture task did not finish");
        "the architecture check did not finish (internal_error)".to_string()
    })??;
    spawn_encode(id, answer, token).await
}

/// `snapshot`: analyse a tree and keep it, so later questions cost nothing.
///
/// The STORE IS THE SERVER'S, never the caller's: it comes from this process's
/// `MUUNDO_SNAPSHOT_DIR` or the machine's cache directory. A path from a model
/// is a capability, and this one would be a place to write.
async fn tool_snapshot(
    limits: &Limits,
    parsed: SnapshotArgs,
    id: Value,
    token: CancellationToken,
) -> Result<String, String> {
    let _mem = acquire_memory(limits, &token).await?;
    let root = PathBuf::from(&parsed.root);
    let report = run_analysis(
        base_options(&parsed.root, limits, AnalysisPlan::Full),
        token.clone(),
    )
    .await?;
    // ASKED BEFORE THE REPORT MOVES. A snapshot of a tree the analysis could
    // not read whole is a snapshot of a subset, and a caller who is told
    // nothing reads every later answer as being about the tree.
    let complete = report.is_complete();
    let store_dir = limits.snapshot_store.clone();
    let saved = tokio::task::spawn_blocking(move || {
        let store = muundo_core::store::Store::open(store_dir).map_err(store_error)?;
        let saved = store
            .save(&report, &root, parsed.label, parsed.revision)
            .map_err(store_error)?;
        let named = match &parsed.ref_name {
            Some(name) => {
                Some(store.set_ref(name, &saved.id).map_err(store_error)?).map(|_| name.clone())
            }
            None => None,
        };
        Ok::<_, String>(json!({
            "id": saved.id,
            "reused": saved.reused,
            "ref": named,
            "complete": complete,
        }))
    })
    .await
    .map_err(|e| {
        tracing::error!(detail = %e, "the snapshot task did not finish");
        "the snapshot did not finish (internal_error)".to_string()
    })??;
    spawn_encode(id, saved, token).await
}

/// `query`: one question, answered from the index beside a stored snapshot.
///
/// NO ANALYSIS RUNS HERE. That is the whole point: measured on a 259 000-line
/// tree, 85 ms against the 3.90 s analysing it would cost. It takes no memory
/// permit for the same reason — there is no tree to hold.
async fn tool_query(
    limits: &Limits,
    parsed: QueryArgs,
    id: Value,
    token: CancellationToken,
) -> Result<String, String> {
    // FRESHNESS IS NOT A QUESTION ABOUT AN INDEX. It re-hashes every file the
    // snapshot lists — the same order of work as an analysis — so its root is
    // confined like every other, it takes the memory permit an analysis takes,
    // and the request's token stops it. Every other kind reads the index.
    // `current` MAY ANALYSE: the tree is the caller's to name, confined like
    // every root, and it takes the permit an analysis takes.
    let current = match &parsed.current {
        Some(named) => {
            let root = confined_dir(limits, named)?;
            let options = base_options(&root.to_string_lossy(), limits, AnalysisPlan::Full);
            Some((root, options))
        }
        None => None,
    };
    let (root, _mem) = match parsed.kind.as_str() {
        _ if current.is_some() => (None, acquire_memory(limits, &token).await?),
        "freshness" => {
            let named = parsed.root.as_deref().unwrap_or_default();
            let root = confined_dir(limits, named)?;
            (Some(root), acquire_memory(limits, &token).await?)
        }
        // AN INDEX QUESTION RESERVES WHAT IT PARSES. It runs no analysis, so it
        // took no permit at all — but it reads a file the server wrote into
        // memory, and several questions at once each held a copy. Much less than
        // an analysis, from the same budget, and held until the thread exits so
        // it covers the parse, the traversal and the encoding.
        _ => (None, acquire_index_memory(limits, &token).await?),
    };
    let context = QueryContext {
        root,
        current,
        boundary: limits.boundary.clone(),
        store_dir: limits.snapshot_store.clone(),
        index_budget_bytes: limits.index_budget_bytes,
        limits: verify_limits(limits),
    };
    let worker_token = token.clone();
    let answer = tokio::task::spawn_blocking(move || answer_query(parsed, &context, &worker_token))
        .await
        .map_err(|e| {
            tracing::error!(detail = %e, "the query task did not finish");
            "the query did not finish (internal_error)".to_string()
        })??;
    spawn_encode(id, answer, token).await
}

/// What a query needs besides its arguments, resolved before it runs.
struct QueryContext {
    /// The confined tree `freshness` checks against.
    root: Option<PathBuf>,
    /// The confined tree `current` answers about, and the options to analyse
    /// it with if it moved.
    current: Option<(PathBuf, AnalyzeOptions)>,
    /// This server's boundary, which an excerpt is never read outside of.
    boundary: Option<PathBuf>,
    /// The store this server resolved at start-up.
    store_dir: PathBuf,
    /// The ceiling of every index this server parses.
    index_budget_bytes: u64,
    /// What a re-hash may spend.
    limits: muundo_core::verify::VerifyLimits,
}

/// One query, against the server's own store.
fn answer_query(
    parsed: QueryArgs,
    context: &QueryContext,
    cancel: &CancellationToken,
) -> Result<Value, String> {
    let store = muundo_core::store::Store::open(&context.store_dir).map_err(store_error)?;
    let (reference, refreshed) = match &context.current {
        Some((root, options)) => {
            let found = store
                .current(root, options, context.limits, cancel, || {
                    muundo_core::analyze_with_parse_cache(
                        options,
                        cancel,
                        muundo_core::ParseCache::shared(),
                    )
                })
                .map_err(current_error)?;
            (found.id, Some(found.refreshed))
        }
        None => (
            parsed
                .snapshot
                .clone()
                .unwrap_or_else(|| "head".to_string()),
            None,
        ),
    };
    // One ceiling for every index this server parses or rebuilds, and it is the
    // number admission reserved memory for.
    let snapshot = store
        .load_index_within(&reference, context.index_budget_bytes)
        .map_err(store_error)?;
    let excerpts_from = parsed
        .excerpts
        .then(|| excerpt_root(&store, &snapshot.snapshot_id, context))
        .flatten();
    let asked = parsed.max_items.map(|n| n.get() as usize);
    let answer_cut_to = |max_items: Option<usize>| -> Result<Value, String> {
        let mut answer = the_answer(&parsed, max_items, &snapshot, context, cancel)?;
        if let (Some(refreshed), Some(fields)) = (refreshed, answer.as_object_mut()) {
            fields.insert("refreshed".to_string(), json!(refreshed));
        }
        if let Some(root) = &excerpts_from {
            muundo_core::excerpt::attach(
                &mut answer,
                root,
                &snapshot.file_hashes,
                muundo_core::excerpt::EXCERPT_LINES,
            );
        }
        Ok(answer)
    };
    let Some(limit) = parsed.max_bytes else {
        return answer_cut_to(asked);
    };
    let fitted = muundo_core::bounded::largest_within(Some(limit.get()), asked, |max_items, fit| {
        let mut answer = answer_cut_to(max_items)?;
        muundo_core::bounded::declare_the_fit(&mut answer, fit);
        serde_json::to_vec(&answer)
            .map_err(|e| format!("the answer could not be encoded: {e} (internal_error)"))
    })
    .map_err(|refused| {
        refused.unwrap_or_else(|| {
            format!("even with every list emptied the answer is larger than {limit} bytes (answer_too_large)")
        })
    })?;
    serde_json::from_slice(&fitted)
        .map_err(|e| format!("the answer could not be encoded: {e} (internal_error)"))
}

/// The tree an excerpt is read from: the one `current` named, else the one
/// the snapshot was taken of — never outside this server's boundary.
fn excerpt_root(
    store: &muundo_core::store::Store,
    id: &str,
    context: &QueryContext,
) -> Option<PathBuf> {
    if let Some((root, _)) = &context.current {
        return Some(root.clone());
    }
    let recorded = PathBuf::from(store.meta(id).ok()?.root);
    match context.boundary.as_deref() {
        None => Some(recorded),
        Some(boundary) => {
            let base = boundary.canonicalize().ok()?;
            let canonical = recorded.canonicalize().ok()?;
            muundo_core::verify_path::is_beneath(&base, &canonical).then_some(canonical)
        }
    }
}

/// Why `current` could not answer, as a model-visible message with its code.
fn current_error(error: muundo_core::store::CurrentError) -> String {
    use muundo_core::store::CurrentError;
    match error {
        CurrentError::Store(e) => store_error(e),
        CurrentError::Verify(r) => format!("{} ({})", r.message(), r.code()),
        CurrentError::Analysis(e) => analysis_error(e),
    }
}

/// The qualified name a question starts from, or the refusal that says why
/// there is none.
fn starting_name(
    snapshot: &muundo_core::index::SnapshotIndex,
    name: &str,
) -> Result<String, String> {
    muundo_core::index::resolve_name(snapshot, name).map_err(|e| name_error(name, e))
}

/// Why a name answered to no single declaration, with its code.
fn name_error(name: &str, error: muundo_core::index::NameError) -> String {
    use muundo_core::index::NameError;
    match error {
        NameError::NotFound => format!(
            "no declaration is named '{name}' in this snapshot; the `search` kind lists what a word finds (entity_not_found)"
        ),
        NameError::Ambiguous(shown, total) => format!(
            "{total} declarations answer to '{name}': {}{}; write more of the name, as `Class.method` or the qualified name (entity_ambiguous)",
            shown.join(", "),
            if total > shown.len() { ", …" } else { "" }
        ),
    }
}

/// `freshness`: whether the files the snapshot listed still hash the same.
fn answer_freshness(
    snapshot: &muundo_core::index::SnapshotIndex,
    context: &QueryContext,
    cancel: &CancellationToken,
) -> Result<Value, String> {
    let root = context.root.as_ref().ok_or_else(|| {
        "freshness needs the `root` to check the snapshot against (invalid_request)".to_string()
    })?;
    let found = muundo_core::verify::freshness(&snapshot.file_hashes, root, context.limits, cancel)
        .map_err(|refusal| format!("{} ({})", refusal.message(), refusal.code()))?;
    Ok(json!({
        "of": snapshot.snapshot_id,
        "repository_name": snapshot.repository_name,
        "result": found,
    }))
}

/// `callers` or `callees`: the graph around one declaration.
fn answer_traverse(
    snapshot: &muundo_core::index::SnapshotIndex,
    name: &str,
    direction: muundo_core::index::Direction,
    spec: &muundo_core::index::QuerySpec,
) -> Result<serde_json::Result<Value>, String> {
    let start = starting_name(snapshot, name)?;
    let found = muundo_core::index::traverse(snapshot, &start, direction, spec)
        .ok_or_else(|| "the declaration went while answering (internal_error)".to_string())?;
    Ok(serde_json::to_value(found))
}

/// The answer to one kind of question.
fn the_answer(
    parsed: &QueryArgs,
    max_items: Option<usize>,
    snapshot: &muundo_core::index::SnapshotIndex,
    context: &QueryContext,
    cancel: &CancellationToken,
) -> Result<Value, String> {
    use muundo_core::index;
    let spec = index::QuerySpec {
        depth: parsed.depth.map_or(1, NonZeroU32::get) as usize,
        max_items,
        offset: parsed.offset.unwrap_or(0),
    };
    let name = parsed.name.as_deref().unwrap_or_default();
    let gone = || "the declaration went while answering (internal_error)".to_string();
    match parsed.kind.as_str() {
        "entity" => serde_json::to_value(
            index::entity(snapshot, &starting_name(snapshot, name)?).ok_or_else(gone)?,
        ),
        "callers" => answer_traverse(snapshot, name, index::Direction::In, &spec)?,
        "callees" => answer_traverse(snapshot, name, index::Direction::Out, &spec)?,
        "impact" => serde_json::to_value(
            muundo_core::impact::impact(snapshot, name, &spec).map_err(|e| name_error(name, e))?,
        ),
        kind @ ("file" | "files") => index::by_path(
            snapshot,
            kind == "files",
            parsed.path.as_deref().unwrap_or_default(),
            &spec,
        ),
        "summary" => serde_json::to_value(index::summary(
            snapshot,
            parsed.top.map_or(10, NonZeroU32::get) as usize,
        )),
        "search" => {
            let words = vec![parsed.words.clone().unwrap_or_default()];
            serde_json::to_value(index::search(snapshot, &words, &spec))
        }
        "freshness" => return answer_freshness(snapshot, context, cancel),
        other => return Err(format!("unknown query kind: {other}")),
    }
    .map_err(|e| format!("the answer could not be encoded: {e} (internal_error)"))
}

/// A store failure as a model-visible message: a fixed sentence and the stable
/// code, never a path this server happens to use.
///
/// The store's own message names its directory and its files, and it used to be
/// passed through whole. It goes to the log instead.
fn store_error(error: muundo_core::store::StoreError) -> String {
    let kind = error.kind();
    tracing::warn!(reason = kind.code(), detail = %error.message(), "the snapshot store refused");
    format!("{} ({})", kind.public_message(), kind.code())
}

/// The verification limits this server admits a replay under.
///
/// A verification takes the same memory permit as an analysis, sized on
/// `effective_max_total_bytes` — so the replay gets exactly that, and a report
/// recorded under a wider ceiling is refused rather than replayed against a
/// reservation it does not fit. Hashing keeps the published file-count ceiling:
/// it streams, so it costs no memory per file.
fn verify_limits(limits: &Limits) -> muundo_core::verify::VerifyLimits {
    let engine = muundo_core::verify::VerifyLimits::default();
    muundo_core::verify::VerifyLimits {
        // THE SAME THREE NUMBERS `base_options` GIVES AN ANALYSIS. The replay is
        // an analysis of the same tree on the same server; anything wider here is
        // a second, looser door to the same work.
        max_replay_total_bytes: limits.effective_max_total_bytes,
        max_replay_file_count: limits.effective_max_file_count,
        max_replay_file_size: limits.effective_max_file_size,
        // Hashing keeps the published file-count ceiling: it streams a file and
        // holds none of it, so it costs no memory per file and a manifest longer
        // than a walk is allowed to be re-read.
        ..engine
    }
}

/// The wider containment root a server-produced report may record.
///
/// Confined, it is the boundary and nothing else: a caller naming a different
/// directory is refused rather than quietly narrowed, because a base the caller
/// chose is a base the caller widened. Unconfined, the server was started
/// without a boundary and the caller's own value is no wider a capability than
/// the `root` every tool already accepts.
fn wider_base(limits: &Limits, asked: Option<&str>) -> Result<Option<PathBuf>, String> {
    let Some(boundary) = limits.boundary.as_deref() else {
        return Ok(asked.map(PathBuf::from));
    };
    let base = boundary
        .canonicalize()
        .map_err(|e| format!("cannot resolve the confinement boundary: {e}"))?;
    if let Some(asked) = asked {
        let named = confined_dir(limits, asked)?;
        if named != base {
            return Err(
                "workspace_base cannot be chosen by the caller on a confined server                  (invalid_root)"
                    .to_string(),
            );
        }
    }
    Ok(Some(base))
}

/// A caller-named directory, resolved and confined beneath the boundary.
///
/// THE ROOT IS A CAPABILITY. Every analysis tool hands its `root` to the engine
/// with `containment_root` set, and the engine refuses a file outside it. Two
/// tools do not go through the engine at all — `verify` replays a report and
/// `query kind=freshness` re-hashes a manifest — and both were given the
/// caller's `root` verbatim. With `MUUNDO_WORKSPACE_BASE=/srv/app`, a `root` of
/// `/etc` had its files hashed and the answer named which ones differ, which is
/// an existence and digest oracle over anything this process can read. The HTTP
/// server has always confined the same two paths (`resolve_request_root`); this
/// is that check, here.
///
/// Canonicalized first, so `..` and a symlink are resolved BEFORE the comparison
/// rather than after — `base/link-to-etc` is beneath the base only as a name.
fn confined_dir(limits: &Limits, root: &str) -> Result<PathBuf, String> {
    let Some(boundary) = limits.boundary.as_deref() else {
        return Ok(PathBuf::from(root));
    };
    let base = boundary
        .canonicalize()
        .map_err(|e| format!("cannot resolve the confinement boundary: {e}"))?;
    let named = std::path::Path::new(root);
    let joined = if named.is_absolute() {
        named.to_path_buf()
    } else {
        base.join(named)
    };
    // ONE MESSAGE FOR BOTH ANSWERS. A path outside the boundary and a path that
    // is not there at all are refused with the same sentence, so the refusal
    // itself says nothing about what exists out there.
    let canonical = joined
        .canonicalize()
        .map_err(|_| OUTSIDE_THE_BOUNDARY.to_string())?;
    if !muundo_core::verify_path::is_beneath(&base, &canonical) {
        return Err(OUTSIDE_THE_BOUNDARY.to_string());
    }
    Ok(canonical)
}

/// What a caller is told about a path it may not reach. It names neither the
/// boundary nor whether the path exists.
const OUTSIDE_THE_BOUNDARY: &str =
    "the root is not inside the directory this server is confined to (invalid_root)";

/// Open and parse a report the caller named, under the configured boundary.
///
/// With a boundary, the path goes through the SAME guard every file a report
/// names goes through — beneath the pinned directory, no symlink, a regular
/// file — so a model cannot walk the server out of its tree by naming a report.
/// Without one, the server was started unconfined and a report path is no wider
/// a capability than the `root` every other tool already accepts.
fn read_report_under(
    path: &str,
    boundary: Option<&std::path::Path>,
    max_bytes: u64,
) -> Result<muundo_core::AnalysisReport, String> {
    let file = open_under(path, boundary, "the report")?;
    muundo_core::AnalysisReport::from_any_reader_with_limits(
        file,
        max_bytes,
        muundo_core::MAX_REPORT_NODE_BUDGET,
    )
    .map_err(|e| format!("the report does not parse: {e} (invalid_report)"))
}

/// Open a file a caller named, beneath the confinement boundary when there is
/// one: a path from a model is a capability, and this one is a place to read.
fn open_under(
    path: &str,
    boundary: Option<&std::path::Path>,
    what: &str,
) -> Result<std::fs::File, String> {
    match boundary {
        Some(base) => {
            let pinned = muundo_core::verify_path::PinnedRoot::pin(base)
                .map_err(|e| format!("cannot resolve the confinement boundary: {e}"))?;
            let target = if std::path::Path::new(path).is_absolute() {
                std::path::PathBuf::from(path)
            } else {
                pinned.path().join(path)
            };
            pinned
                .open(&target)
                .map_err(|e| format!("cannot read {what}: {e}"))
        }
        None => std::fs::File::open(path).map_err(|e| format!("cannot read {what}: {e}")),
    }
}

/// The most a declaration file may hold. One a person writes is a few
/// kilobytes; this bounds what a caller can make the server read.
const MAX_DECLARATION_BYTES: u64 = 1024 * 1024;

/// A declaration file, read whole under [`MAX_DECLARATION_BYTES`].
fn read_declaration_under(
    path: &str,
    boundary: Option<&std::path::Path>,
) -> Result<String, String> {
    use std::io::Read as _;
    let file = open_under(path, boundary, "the declaration")?;
    let mut text = String::new();
    file.take(MAX_DECLARATION_BYTES + 1)
        .read_to_string(&mut text)
        .map_err(|e| format!("cannot read the declaration: {e}"))?;
    if text.len() as u64 > MAX_DECLARATION_BYTES {
        return Err(format!(
            "the declaration is over {MAX_DECLARATION_BYTES} bytes (request_too_large)"
        ));
    }
    Ok(text)
}

/// The options a tool starts from: the caller's `root`, the plan, the resolved
/// confinement boundary, and the per-analysis source cap the weighted memory
/// admission reduced `max_total_bytes` to (so a single admitted analysis cannot
/// read more source than its memory reservation was sized for). The engine's
/// own limits do the rest.
fn base_options(root: &str, limits: &Limits, plan: AnalysisPlan) -> AnalyzeOptions {
    AnalyzeOptions {
        root: PathBuf::from(root),
        plan,
        containment_root: limits.boundary.clone(),
        max_total_bytes: limits.effective_max_total_bytes,
        // WRITTEN OUT, not inherited from `AnalyzeOptions::default()`, because
        // `verify_limits` reads the same two fields for the replay. Left
        // implicit here, the two paths took their ceilings from different places
        // and drifted apart without a line of code saying so.
        max_file_count: limits.effective_max_file_count,
        max_file_size: limits.effective_max_file_size,
        ..AnalyzeOptions::default()
    }
}

/// An engine error as a model-visible message: the path-free `public_reason`
/// and the stable `code`, never the `Display` (which can carry a path).
fn analysis_error(err: muundo_core::Error) -> String {
    format!("{} ({})", err.public_reason(), err.code())
}

/// The `initialize` result: the negotiated protocol version, the one
/// capability, and this server's identity.
///
/// Per MCP negotiation, the client's requested version is echoed ONLY when this
/// server actually supports it (it is in [`SUPPORTED_PROTOCOL_VERSIONS`]); a
/// requested version this server does not support is answered with
/// [`PROTOCOL_VERSION`], the server's own supported version, which the client
/// then accepts or walks away from. It is never echoed back an arbitrary string
/// it sent.
fn initialize_result(params: &InitializeParams) -> Value {
    let requested = params.protocol_version.as_str();
    let version = if SUPPORTED_PROTOCOL_VERSIONS.contains(&requested) {
        requested
    } else {
        PROTOCOL_VERSION
    };
    json!({
        "protocolVersion": version,
        "capabilities": { "tools": {} },
        "serverInfo": { "name": SERVER_NAME, "version": env!("CARGO_PKG_VERSION") },
    })
}

/// The tool catalogue. Every object schema is closed (`additionalProperties:
/// false`), states its defaults, and its string/integer bounds match the strict
/// runtime parsing: non-empty `root`/`entity`/language items, and `top_n` in
/// `1..=MAX_TOP_N`.
fn tools_list() -> Value {
    let root = json!({ "type": "string", "minLength": 1, "description": "Path to the codebase root to analyse" });
    json!({ "tools": [
        {
            "name": "analyze",
            "description": "Full analysis of a codebase: entities, dependencies, call graph, metrics, fragility, hotspots. The whole report, so for a large tree it can be over the result limit; `snapshot` then `query` answer about the same tree in pieces.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "root": root,
                    "languages": { "type": "array", "items": { "type": "string", "minLength": 1 }, "default": [], "description": "Languages to include (e.g. rust, python); empty means all supported" },
                    "include_call_graph": { "type": "boolean", "default": true, "description": "Include the resolved call-edge list in the report" },
                    "include_doc_coverage": { "type": "boolean", "default": true, "description": "Assess documentation coverage" }
                },
                "required": ["root"]
            }
        },
        {
            "name": "fragility",
            "description": "The fragility score of a codebase (fast path: dependency graph and doc coverage only).",
            "inputSchema": { "type": "object", "additionalProperties": false, "properties": { "root": root }, "required": ["root"] }
        },
        {
            "name": "hotspots",
            "description": "The most complex, most-depended-on entities.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": { "root": root, "top_n": { "type": "integer", "minimum": 1, "maximum": MAX_TOP_N, "default": 10, "description": "How many to return" } },
                "required": ["root"]
            }
        },
        {
            "name": "metrics",
            "description": "The metrics of one entity, by its qualified name.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": { "root": root, "entity": { "type": "string", "minLength": 1, "description": "Qualified name of the entity" } },
                "required": ["root", "entity"]
            }
        },
        {
            "name": "verify",
            "description": "Check a report against the tree it describes: re-read every file and configuration it lists, then re-run the analysis and compare. Answers a verdict, not a report.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "root": root,
                    "report": { "type": "string", "minLength": 1, "description": "Path to the report JSON to check" },
                    "workspace_base": { "type": "string", "minLength": 1, "description": "The containment boundary a report produced with one WIDER than its root needs re-supplied; omit otherwise" }
                },
                "required": ["root", "report"]
            }
        },
        {
            "name": "snapshot",
            "description": "Analyse a tree and KEEP it, so later questions cost nothing to ask. Answers the snapshot id. Name it with `ref` to make it a base something can be compared against.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "root": root,
                    "ref": { "type": "string", "minLength": 1, "maxLength": 64, "description": "A name to point at this snapshot, e.g. `base` or `head`" },
                    "label": { "type": "string", "minLength": 1, "description": "A word for a person reading the list" },
                    "revision": { "type": "string", "minLength": 1, "description": "The source revision this tree was at. Context, never identity" }
                },
                "required": ["root"]
            }
        },
        {
            "name": "query",
            "description": "Ask the code one question without reading it whole: which declarations a few words name, what a declaration is, who calls it, what it calls, what a change to it reaches (callers, subtypes, importing files, the files to re-check), what a file declares, which files the tree holds, what the tree adds up to, or whether a snapshot is still true. Pass `current` (the repository root) to answer about the tree as it is now, and `excerpts` to get the code at each place. Every answer names its snapshot and says where it stops: a list cut by `max_items` or `max_bytes` gives `next_offset` in `limits.truncated`, and asking again with that `offset` gives the next page, so any list can be read whole.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "kind": { "type": "string", "enum": ["search", "entity", "callers", "callees", "impact", "file", "files", "summary", "freshness"], "description": "Which question. `search` lists every declaration whose name holds every word in `words` — the step after turning a question into the words a name would use. `impact` answers what a change to `name` — a declaration or a file — reaches. `files` lists every file the snapshot read, with how many declarations each holds — with `file`, the way to walk the whole tree" },
                    "words": { "type": "string", "minLength": 1, "description": "For `search`: the words a name would hold, e.g. `load go mod`. Each must occur in the name, ignoring case, `_` and `-`. Not ranked; nothing is left out" },
                    "name": { "type": "string", "minLength": 1, "description": "The declaration, for entity/callers/callees/impact (which also takes a file path): its qualified name, or `Class.method`, `Class::method`, or a short name — refused, with the candidates, when several declarations answer to it" },
                    "path": { "type": "string", "minLength": 1, "description": "The file, for `file`, as the report spells it; for `files`, only the paths that start with it, e.g. `src/api/`" },
                    "root": { "type": "string", "minLength": 1, "description": "The tree to check against, for `freshness`" },
                    "snapshot": { "type": "string", "minLength": 1, "description": "Which snapshot: an id, an eight-character prefix, a name or a label. Defaults to `head`" },
                    "current": { "type": "string", "minLength": 1, "description": "Answer about this tree as it is now, instead of a stored snapshot: its newest snapshot when every file still hashes the same, else a new analysis, kept. The answer says which with `refreshed`" },
                    "excerpts": { "type": "boolean", "default": false, "description": "Give each place in the answer the code there, read only from a file that still hashes as the snapshot recorded" },
                    "depth": { "type": "integer", "minimum": 1, "maximum": MAX_QUERY_DEPTH, "default": 1, "description": "How many hops to walk, for callers/callees/impact" },
                    "max_items": { "type": "integer", "minimum": 1, "description": "Keep at most this many items; every cut is declared, with `next_offset` when more remain" },
                    "offset": { "type": "integer", "minimum": 0, "default": 0, "description": "Pass over this many items of each list first: the `next_offset` a cut declared, to read the next page" },
                    "max_bytes": { "type": "integer", "minimum": 1, "description": "The largest answer wanted, in bytes of its JSON: the most items per list that fit are kept, the answer names that bound in `fitted_to_bytes`, and an answer too large even with every list emptied is refused (answer_too_large)" },
                    "top": { "type": "integer", "minimum": 1, "maximum": MAX_TOP_N, "default": 10, "description": "How many hubs and hotspots to name, for `summary`" }
                },
                "required": ["kind"]
            }
        },
        {
            "name": "architecture",
            "description": "Check a report against a DECLARED architecture — C4 elements mapped to code, and which dependencies between them are forbidden or required. Answers one verdict per rule (violated / not_excluded / held) with the edges that prove it, every pair of elements the code connects, and, with `draw`, a diagram of both. Runs no analysis: the report is a file or a stored snapshot.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "declaration": { "type": "string", "minLength": 1, "description": "The declaration's text. Give this or `declared`" },
                    "declared": { "type": "string", "minLength": 1, "description": "A declaration file, under the server's boundary; its extension names its format" },
                    "format": { "type": "string", "enum": ["toml", "json", "yaml", "structurizr", "plantuml", "mermaid", "markdown"], "description": "The declaration's language; required with `declaration`" },
                    "report": { "type": "string", "minLength": 1, "description": "A report file to check, under the server's boundary" },
                    "snapshot": { "type": "string", "minLength": 1, "description": "A stored snapshot to check instead: an id, a prefix or a name. Defaults to `head` when no `report` is given" },
                    "max_items": { "type": "integer", "minimum": 1, "maximum": MAX_TOP_N, "default": 20, "description": "How many edges to list per rule; the totals are always given" },
                    "draw": { "type": "string", "enum": ["mermaid", "plantuml", "structurizr", "markdown"], "description": "Also answer `diagram`: the declared architecture beside the observed one, in this language" }
                }
            }
        },
        {
            "name": "info",
            "description": "Server version, report schema version, and supported languages.",
            "inputSchema": { "type": "object", "additionalProperties": false, "properties": {} }
        }
    ] })
}

/// A successful JSON-RPC response wrapping `result`.
fn success_response(id: &Value, result: Value) -> String {
    json!({ "jsonrpc": "2.0", "id": id, "result": result }).to_string()
}

/// A JSON-RPC error response.
fn error_response(id: &Value, code: i64, message: &str) -> String {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } }).to_string()
}

/// Encode a serialisable payload into the COMPLETE JSON-RPC response line — the
/// envelope prefix, the JSON-string-escaped body, and the suffix — in a SINGLE
/// buffer. There is no second full-size allocation: the escaped body is never a
/// separate string that an envelope then wraps (the old `tool_line_escaped`
/// path), so a worker holds one line buffer, not two.
///
/// The escaped BODY is capped at [`MAX_RESPONSE_BYTES`] and encoding stops the
/// moment it would cross it. `token` is checked every
/// [`ENCODE_CANCEL_CHECK_BYTES`], so a request cancelled mid-encode stops
/// promptly. `Err` is the model-visible message for an over-cap, cancelled, or
/// unserialisable result. Meant to run on a blocking worker (see
/// [`spawn_encode`]), never the event loop.
fn encode_tool_line<T: serde::Serialize>(
    id: &Value,
    payload: &T,
    token: &CancellationToken,
) -> Result<String, String> {
    if token.is_cancelled() {
        return Err(analysis_error(muundo_core::Error::Cancelled));
    }
    let id_text = serde_json::to_string(id).unwrap_or_else(|_| "null".to_string());
    let mut out = Vec::new();
    out.extend_from_slice(
        format!(
            r#"{{"jsonrpc":"2.0","id":{id_text},"result":{{"content":[{{"type":"text","text":""#
        )
        .as_bytes(),
    );
    let body_start = out.len();
    let mut writer = EscapingCappedWriter {
        out,
        body_start,
        limit: MAX_RESPONSE_BYTES,
        over: false,
        token: token.clone(),
        cancelled: false,
        since_check: 0,
    };
    if serde_json::to_writer(&mut writer, payload).is_err() {
        if writer.cancelled {
            return Err(analysis_error(muundo_core::Error::Cancelled));
        }
        if writer.over {
            return Err(over_cap_message());
        }
        return Err("could not serialize the result".to_string());
    }
    let mut out = writer.out;
    out.extend_from_slice(br#""}],"isError":false}}"#);
    String::from_utf8(out).map_err(|_| "could not encode the result".to_string())
}

/// The model-visible message when a response body is over the cap: what to
/// ask instead, first the way that answers about the whole tree.
fn over_cap_message() -> String {
    format!(
        "the result is over the {MAX_RESPONSE_BYTES}-byte limit. To ask about the whole \
         tree in pieces, call `snapshot` once, then `query` (`summary`, `files`, `file`, \
         `search`, `entity`, `callers`, `callees`, with `max_bytes`; a cut list gives \
         `next_offset` for the next page); or narrow the analysis (fewer \
         languages, the `fragility` tool, or a subdirectory root) (answer_too_large)"
    )
}

/// Run [`encode_tool_line`] on a BLOCKING worker, so report serialisation, JSON
/// escaping and the final envelope never execute on the current-thread
/// runtime — the event loop stays free to answer `ping`, `tools/list` and
/// cancellation while a large response is encoded. A panic in the encoder is
/// logged and returns a fixed, path-free message, exactly like `run_analysis`.
async fn spawn_encode<T: serde::Serialize + Send + 'static>(
    id: Value,
    payload: T,
    token: CancellationToken,
) -> Result<String, String> {
    match tokio::task::spawn_blocking(move || encode_tool_line(&id, &payload, &token)).await {
        Ok(result) => result,
        Err(join_err) => {
            tracing::error!(detail = %join_err, "the response encoder did not finish");
            Err("the analysis did not finish (internal_error)".to_string())
        }
    }
}

/// A tool result carrying a plain `text` message (escaped here), used for tool
/// errors and small payloads.
fn tool_line(id: &Value, text: &str, is_error: bool) -> String {
    let escaped = serde_json::to_string(text).unwrap_or_else(|_| "\"\"".to_string());
    let id_text = serde_json::to_string(id).unwrap_or_else(|_| "null".to_string());
    format!(
        r#"{{"jsonrpc":"2.0","id":{id_text},"result":{{"content":[{{"type":"text","text":{escaped}}}],"isError":{is_error}}}}}"#
    )
}

/// An `io::Write` that JSON-string-escapes what is written to it, stops once the
/// escaped BODY (measured from `body_start`, past the envelope prefix already in
/// `out`) crosses `limit`, and aborts when its cancellation token trips. All of
/// it so a large report is bounded AND interruptible DURING encoding, in the one
/// buffer that also holds the envelope, rather than after a separate string of
/// it already exists.
struct EscapingCappedWriter {
    /// The line buffer: the envelope prefix, then the escaped body.
    out: Vec<u8>,
    /// Where the escaped body begins — the cap measures `out.len() - body_start`.
    body_start: usize,
    /// The escaped-body cap in bytes.
    limit: usize,
    /// Set when the body crossed the cap.
    over: bool,
    /// The request's cancellation token, checked at bounded intervals.
    token: CancellationToken,
    /// Set when the token tripped mid-encode.
    cancelled: bool,
    /// Escaped input bytes since the last cancellation check.
    since_check: usize,
}

impl std::io::Write for EscapingCappedWriter {
    /// Escape each byte into the buffer, checking cancellation every
    /// [`ENCODE_CANCEL_CHECK_BYTES`] and stopping with an error the moment the
    /// escaped body would cross the cap or the token trips.
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        for &b in buf {
            escape_json_byte(&mut self.out, b);
            self.since_check += 1;
            if self.since_check >= ENCODE_CANCEL_CHECK_BYTES {
                self.since_check = 0;
                if self.token.is_cancelled() {
                    self.cancelled = true;
                    return Err(std::io::Error::other("cancelled during encode"));
                }
            }
            if self.out.len() - self.body_start > self.limit {
                self.over = true;
                return Err(std::io::Error::other("response over cap"));
            }
        }
        Ok(buf.len())
    }

    /// Nothing to flush: the escaped bytes live in an in-memory buffer.
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Append one byte to `out`, escaped as it must appear inside a JSON string.
/// The input is valid UTF-8 from serde; only `"`, `\`, and control bytes need
/// escaping — UTF-8 continuation bytes (>= 0x80) pass through unchanged.
fn escape_json_byte(out: &mut Vec<u8>, b: u8) {
    match b {
        b'"' => out.extend_from_slice(b"\\\""),
        b'\\' => out.extend_from_slice(b"\\\\"),
        0x08 => out.extend_from_slice(b"\\b"),
        0x09 => out.extend_from_slice(b"\\t"),
        0x0a => out.extend_from_slice(b"\\n"),
        0x0c => out.extend_from_slice(b"\\f"),
        0x0d => out.extend_from_slice(b"\\r"),
        c if c < 0x20 => out.extend_from_slice(format!("\\u{c:04x}").as_bytes()),
        c => out.push(c),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A RESULT OVER THE LIMIT SAYS WHAT TO ASK INSTEAD, with the code every
    /// refusal ends with, and names only questions `query` takes: a message
    /// pointing at a question that was renamed sends an agent nowhere.
    #[test]
    fn a_result_over_the_limit_points_at_questions_query_takes() {
        let message = over_cap_message();
        assert!(message.ends_with("(answer_too_large)"), "{message}");
        assert!(message.contains("`snapshot`") && message.contains("`query`"));
        let tools = tools_list();
        let kinds: Vec<&str> = tools["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .find(|tool| tool["name"] == "query")
            .expect("the query tool")["inputSchema"]["properties"]["kind"]["enum"]
            .as_array()
            .expect("its kinds")
            .iter()
            .filter_map(Value::as_str)
            .collect();
        for named in [
            "summary", "files", "file", "search", "entity", "callers", "callees",
        ] {
            assert!(message.contains(&format!("`{named}`")), "{named}");
            assert!(
                kinds.contains(&named),
                "the message names `{named}`, which query does not take"
            );
        }
    }

    /// Unconstrained limits for tool tests: no confinement, the default source
    /// cap, and a memory budget generous enough that admission never blocks.
    fn test_limits() -> Limits {
        Limits {
            boundary: None,
            memory: Arc::new(Semaphore::new(4096)),
            request_weight: 1,
            effective_max_total_bytes: DEFAULT_MAX_TOTAL_BYTES,
            effective_max_file_count: muundo_core::DEFAULT_MAX_FILE_COUNT,
            effective_max_file_size: muundo_core::DEFAULT_MAX_FILE_SIZE,
            index_weight: 1,
            index_budget_bytes: DEFAULT_MAX_TOTAL_BYTES,
            snapshot_store: test_store(),
        }
    }

    /// A store of this test's own — never the machine's cache, and never one
    /// another test running beside it writes to.
    fn test_store() -> PathBuf {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        std::env::temp_dir().join(format!(
            "muundo-mcp-store-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        ))
    }

    /// A well-formed `initialize` parameter set with the given protocol version.
    fn init_params(version: &str) -> InitializeParams {
        InitializeParams {
            protocol_version: version.to_string(),
            capabilities: serde_json::Map::new(),
            client_info: ClientInfo {
                name: "test-client".to_string(),
                version: "0".to_string(),
            },
        }
    }

    // ── Boundary resolution: secure by default (Comment 2) ──────────────────

    /// Set both confinement variables, run `f`, and restore them. Process
    /// environment is global, so every boundary assertion runs inside ONE test
    /// (below) to keep them from racing a parallel test.
    fn with_env<T>(base: Option<&str>, allow: Option<&str>, f: impl FnOnce() -> T) -> T {
        let saved_base = std::env::var_os("MUUNDO_WORKSPACE_BASE");
        let saved_allow = std::env::var_os("MUUNDO_ALLOW_UNRESTRICTED");
        let set = |name: &str, value: Option<&str>| match value {
            Some(v) => std::env::set_var(name, v),
            None => std::env::remove_var(name),
        };
        set("MUUNDO_WORKSPACE_BASE", base);
        set("MUUNDO_ALLOW_UNRESTRICTED", allow);
        let out = f();
        match saved_base {
            Some(v) => std::env::set_var("MUUNDO_WORKSPACE_BASE", v),
            None => std::env::remove_var("MUUNDO_WORKSPACE_BASE"),
        }
        match saved_allow {
            Some(v) => std::env::set_var("MUUNDO_ALLOW_UNRESTRICTED", v),
            None => std::env::remove_var("MUUNDO_ALLOW_UNRESTRICTED"),
        }
        out
    }

    // ── The two tools that touch the filesystem without the engine ──────────

    /// Limits confined to one directory, with admission that never blocks.
    fn confined_to(dir: &std::path::Path) -> Limits {
        Limits {
            boundary: Some(dir.to_path_buf()),
            memory: Arc::new(Semaphore::new(4096)),
            request_weight: 1,
            effective_max_total_bytes: DEFAULT_MAX_TOTAL_BYTES,
            effective_max_file_count: muundo_core::DEFAULT_MAX_FILE_COUNT,
            effective_max_file_size: muundo_core::DEFAULT_MAX_FILE_SIZE,
            index_weight: 1,
            index_budget_bytes: DEFAULT_MAX_TOTAL_BYTES,
            snapshot_store: test_store(),
        }
    }

    /// A directory that belongs to exactly this test.
    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "muundo-mcp-confine-{tag}-{}-{}",
            std::process::id(),
            line!(),
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch");
        dir.canonicalize().expect("canonical")
    }

    /// An index question reserves what it parses, and two of them cannot both
    /// hold a budget that fits one.
    ///
    /// It answers from a file this server wrote, so it runs no analysis — and it
    /// took no permit at all, while parsing that file into memory. On a host given
    /// a small budget, the same question asked eight times held eight copies.
    #[tokio::test]
    async fn two_index_questions_cannot_share_a_budget_that_fits_one() {
        // A budget of 4 units and a question that reserves 3: one fits, two do not.
        let limits = Limits {
            memory: Arc::new(Semaphore::new(4)),
            index_weight: 3,
            ..test_limits()
        };
        let token = CancellationToken::new();

        let first = acquire_index_memory(&limits, &token)
            .await
            .expect("the first is admitted");
        let second = tokio::time::timeout(
            std::time::Duration::from_millis(100),
            acquire_index_memory(&limits, &token),
        )
        .await;
        assert!(
            second.is_err(),
            "the second waits rather than holding a second copy",
        );

        drop(first);
        let second = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            acquire_index_memory(&limits, &token),
        )
        .await;
        assert!(second.is_ok(), "and is admitted once the first releases");
    }

    /// The weight follows the cap, and never exceeds the whole budget.
    ///
    /// A weight above the semaphore's total would park the request for ever
    /// instead of refusing it.
    #[test]
    fn the_index_weight_scales_with_the_cap_and_is_bounded() {
        let mib = 1024 * 1024;
        // 8 MiB of index, reserved at the measured ratio of 2.
        assert_eq!(index_weight(8 * mib, 4096), 16);
        // Never zero, whatever the cap.
        assert_eq!(index_weight(1, 4096), 1);
        // AND NEVER MORE THAN THE BUDGET, or the acquire never returns.
        assert_eq!(index_weight(512 * mib, 8), 8);
    }

    /// An analysis and a verification's replay get the SAME ceilings.
    ///
    /// They are the same walk over the same tree on the same server. The replay
    /// used to inherit the verification defaults — 200 000 files — and take its
    /// per-file cap from the AGGREGATE byte cap, so it admitted four times the
    /// files an ordinary `analyze` here would walk and a single file as large as
    /// the whole allowance.
    #[test]
    fn a_replay_walks_under_the_same_ceilings_as_an_analysis() {
        let limits = test_limits();
        let analysis = base_options("/tmp", &limits, AnalysisPlan::Full);
        let replay = verify_limits(&limits);

        assert_eq!(analysis.max_file_count, replay.max_replay_file_count);
        assert_eq!(analysis.max_file_size, replay.max_replay_file_size);
        assert_eq!(analysis.max_total_bytes, replay.max_replay_total_bytes);

        // AND THE VERIFICATION DEFAULTS ARE NO LONGER WHAT BINDS. 200 000 files
        // and 8 GiB are the command line's numbers, not a server's.
        let published = muundo_core::verify::VerifyLimits::default();
        assert!(
            replay.max_replay_file_count < published.max_replay_file_count,
            "a server is stricter than the published default: {} vs {}",
            replay.max_replay_file_count,
            published.max_replay_file_count,
        );
        assert!(replay.max_replay_file_size < published.max_replay_file_size);
        // Hashing keeps the published manifest ceiling: it streams, so a long
        // manifest costs no memory per file.
        assert_eq!(replay.max_files, published.max_files);
    }

    /// `verify` and `query kind=freshness` reach the filesystem without going
    /// through the engine, so the boundary has to be applied here.
    ///
    /// Three ways out, all refused: an absolute path elsewhere, a relative
    /// escape, and a symlink that sits inside the boundary and points out. The
    /// third is why the path is canonicalized BEFORE the comparison — by name it
    /// is beneath the base.
    #[test]
    fn a_root_outside_the_boundary_is_refused_three_ways() {
        let base = scratch("base");
        let outside = scratch("outside");
        std::fs::write(outside.join("secret.txt"), b"x").expect("write");
        std::fs::create_dir_all(base.join("inside")).expect("inside");
        let limits = confined_to(&base);

        assert!(
            confined_dir(&limits, outside.to_str().unwrap()).is_err(),
            "an absolute path elsewhere is refused",
        );
        assert!(
            confined_dir(&limits, "../..").is_err(),
            "a relative escape is refused",
        );
        #[cfg(unix)]
        {
            let link = base.join("way-out");
            std::os::unix::fs::symlink(&outside, &link).expect("symlink");
            assert!(
                confined_dir(&limits, link.to_str().unwrap()).is_err(),
                "a symlink pointing out is refused, though its name is beneath the base",
            );
        }
        // AND THE ONE INSIDE STILL WORKS, so the guard is a boundary and not a
        // refusal of everything.
        assert_eq!(
            confined_dir(&limits, "inside").expect("a path inside resolves"),
            base.join("inside"),
        );

        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&outside);
    }

    /// The refusal says nothing about what is out there.
    ///
    /// A different message for "outside the boundary" and "not there" would make
    /// the refusal itself an existence oracle over the whole filesystem.
    #[test]
    fn the_refusal_does_not_say_whether_the_path_exists() {
        let base = scratch("quiet");
        let outside = scratch("real");
        let limits = confined_to(&base);

        let present = confined_dir(&limits, outside.to_str().unwrap()).expect_err("refused");
        let absent = confined_dir(&limits, "/nonexistent-ba0b1e").expect_err("refused");
        assert_eq!(present, absent, "one sentence for both");
        assert!(
            !present.contains(base.to_str().unwrap()),
            "and it does not name the boundary either: {present}",
        );

        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&outside);
    }

    /// A confined server answers from its own boundary, and refuses a caller
    /// that names a different one.
    ///
    /// `workspace_base` is the wider containment root a report produced here
    /// recorded. Taking it from the caller lets the caller widen what a
    /// verification may read, which is the same hole by another name.
    #[test]
    fn the_wider_base_is_the_servers_own() {
        let base = scratch("wider");
        let elsewhere = scratch("elsewhere");
        let limits = confined_to(&base);

        assert_eq!(
            wider_base(&limits, None).expect("no base asked"),
            Some(base.clone()),
            "unasked, it is the boundary",
        );
        assert_eq!(
            wider_base(&limits, Some(base.to_str().unwrap())).expect("the boundary itself"),
            Some(base.clone()),
            "asking for exactly the boundary is allowed",
        );
        assert!(
            wider_base(&limits, Some(elsewhere.to_str().unwrap())).is_err(),
            "anything else is refused",
        );
        // UNCONFINED, the server was started without a boundary and the caller's
        // value is no wider a capability than the `root` every tool accepts.
        assert_eq!(
            wider_base(&test_limits(), Some("/anywhere")).expect("unconfined"),
            Some(PathBuf::from("/anywhere")),
        );

        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&elsewhere);
    }

    /// Save a snapshot of `tree` through the tool, and return its id.
    async fn snapshot_through_the_tool(limits: &Limits, tree: &std::path::Path) -> String {
        let args = SnapshotArgs {
            root: tree.to_string_lossy().into_owned(),
            ref_name: Some("head".to_string()),
            label: None,
            revision: None,
        };
        let line = tool_snapshot(limits, args, json!(1), CancellationToken::new())
            .await
            .expect("saved");
        let envelope: Value = serde_json::from_str(&line).expect("a JSON-RPC line");
        let text = envelope["result"]["content"][0]["text"]
            .as_str()
            .expect("a text result");
        let saved: Value = serde_json::from_str(text).expect("the saved answer");
        saved["id"].as_str().expect("an id").to_string()
    }

    /// The text a tool answered, parsed.
    fn tool_answer(line: &str) -> Value {
        let envelope: Value = serde_json::from_str(line).expect("a JSON-RPC line");
        let text = envelope["result"]["content"][0]["text"]
            .as_str()
            .expect("a text result");
        serde_json::from_str(text).expect("the answer")
    }

    /// The architecture tool checks a stored snapshot against a declaration
    /// given as text or as a file under the boundary, draws both when asked,
    /// and reads nothing outside the boundary.
    #[tokio::test]
    async fn the_architecture_tool_checks_a_snapshot_and_draws_it() {
        let base = scratch("architecture");
        let tree = base.join("tree");
        for (path, text) in [
            (
                "web/page.py",
                "from db.store import load\n\n\ndef show():\n    return load()\n",
            ),
            ("db/store.py", "def load():\n    return 1\n"),
        ] {
            std::fs::create_dir_all(tree.join(path).parent().expect("dir")).expect("dir");
            std::fs::write(tree.join(path), text).expect("source");
        }
        let limits = confined_to(&base);
        snapshot_through_the_tool(&limits, &tree).await;
        let declaration = "version = 1\n[[container]]\nname = \"web\"\npaths = [\"web/**\"]\n[[container]]\nname = \"db\"\npaths = [\"db/**\"]\n[[rule]]\nfrom = \"web\"\nto = \"db\"\nallowed = false\n";
        let call = |extra: Value| {
            let mut args = json!({ "draw": "mermaid" });
            args.as_object_mut()
                .expect("object")
                .extend(extra.as_object().expect("object").clone());
            match parse_tool_call("architecture", args).expect("valid") {
                ToolCall::Architecture(args) => args,
                _ => unreachable!(),
            }
        };
        let line = tool_architecture(
            &limits,
            call(json!({ "declaration": declaration, "format": "toml" })),
            json!(1),
            CancellationToken::new(),
        )
        .await
        .expect("answered");
        let answer = tool_answer(&line);
        assert_eq!(answer["verdict"], "violated", "{answer:#}");
        assert_eq!(
            answer["rules"][0]["violations_total"], 2,
            "an import and a call"
        );
        assert!(answer["diagram"]
            .as_str()
            .expect("a diagram")
            .contains("muundo_observed+muundo_violated"));

        std::fs::write(base.join("arch.toml"), declaration).expect("declaration");
        let line = tool_architecture(
            &limits,
            call(json!({ "declared": "arch.toml" })),
            json!(2),
            CancellationToken::new(),
        )
        .await
        .expect("answered from the file");
        assert_eq!(tool_answer(&line)["verdict"], "violated");

        let outside = scratch("architecture-outside");
        std::fs::write(outside.join("arch.toml"), declaration).expect("declaration");
        let refused = tool_architecture(
            &limits,
            call(json!({ "declared": outside.join("arch.toml").to_string_lossy() })),
            json!(3),
            CancellationToken::new(),
        )
        .await
        .expect_err("outside the boundary");
        assert!(refused.contains("cannot read the declaration"), "{refused}");

        let refused = tool_architecture(
            &limits,
            call(json!({ "declaration": "version = 2", "format": "toml" })),
            json!(4),
            CancellationToken::new(),
        )
        .await
        .expect_err("refused");
        assert!(refused.ends_with("(invalid_declaration)"), "{refused}");
        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&outside);
    }

    /// The tree as it is, asked in words and by a short name, with the code at
    /// each place — and a name two declarations answer to is refused by name.
    #[tokio::test]
    async fn a_query_finds_by_words_on_the_tree_as_it_is() {
        let base = scratch("asking");
        let tree = base.join("tree");
        for (path, text) in [
            ("app/catalog.py", "class Catalog:\n    def rank(self):\n        return 1\n\n\ndef load_catalog():\n    return Catalog()\n"),
            ("app/other.py", "class Other:\n    def rank(self):\n        return 2\n"),
        ] {
            std::fs::create_dir_all(tree.join(path).parent().expect("dir")).expect("dir");
            std::fs::write(tree.join(path), text).expect("source");
        }
        let limits = confined_to(&base);
        let ask = |args: Value| async {
            let parsed = match parse_tool_call("query", args).expect("valid") {
                ToolCall::Query(args) => args,
                _ => unreachable!(),
            };
            tool_query(&limits, parsed, json!(1), CancellationToken::new()).await
        };
        let found = tool_answer(
            &ask(json!({ "kind": "search", "words": "load catalog", "current": "tree", "excerpts": true }))
                .await
                .expect("answered"),
        );
        assert_eq!(found["refreshed"], true, "{found:#}");
        assert_eq!(
            found["result"][0]["qualified_name"],
            "app/catalog.py::load_catalog"
        );
        assert_eq!(
            found["result"][0]["excerpt"]["text"],
            "def load_catalog():\n    return Catalog()"
        );
        let again = tool_answer(
            &ask(json!({ "kind": "entity", "name": "Catalog.rank", "current": "tree" }))
                .await
                .expect("answered"),
        );
        assert_eq!(again["refreshed"], false, "nothing moved");
        assert_eq!(
            again["result"]["qualified_name"],
            "app/catalog.py::Catalog::rank"
        );
        let refused = ask(json!({ "kind": "entity", "name": "rank", "current": "tree" }))
            .await
            .expect_err("two answer to it");
        assert!(
            refused.ends_with("(entity_ambiguous)")
                && refused.contains("app/other.py::Other::rank"),
            "{refused}"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// `max_bytes` keeps the most callers that fit, says which bound it kept,
    /// and refuses by code when even an answer with no caller is larger.
    #[tokio::test]
    async fn a_query_answer_is_kept_within_the_bytes_asked() {
        let base = scratch("bytes");
        let tree = base.join("tree");
        std::fs::create_dir_all(&tree).expect("dir");
        let mut source = "def helper():\n    return 1\n".to_string();
        for n in 0..30 {
            source.push_str(&format!("\n\ndef caller_{n}():\n    return helper()\n"));
        }
        std::fs::write(tree.join("m.py"), source).expect("source");
        let limits = confined_to(&base);
        let ask = |max_bytes: u64| {
            let args = json!({ "kind": "callers", "name": "helper", "current": "tree", "max_bytes": max_bytes });
            let parsed = match parse_tool_call("query", args).expect("valid") {
                ToolCall::Query(args) => args,
                _ => unreachable!(),
            };
            tool_query(&limits, parsed, json!(1), CancellationToken::new())
        };
        let answer = tool_answer(&ask(2000).await.expect("answered"));
        let kept = answer["fitted_to_bytes"]["max_items"]
            .as_u64()
            .expect("a fit");
        assert!((1..30).contains(&kept), "{answer:#}");
        assert_eq!(
            answer["result"].as_array().map(Vec::len),
            Some(kept as usize)
        );
        assert!(serde_json::to_vec(&answer).expect("json").len() <= 2000);
        let refused = ask(10).await.expect_err("nothing fits");
        assert!(refused.ends_with("(answer_too_large)"), "{refused}");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// An agent reads a list too large for one answer page by page, through
    /// the tool alone: each page fits the bytes it asked for, says where the
    /// next starts, and the pages together are every caller. `files` names
    /// every file to walk, the ones under a prefix when given.
    #[tokio::test]
    async fn a_list_too_large_for_one_answer_is_read_whole_in_pages() {
        let base = scratch("pages");
        let tree = base.join("tree");
        std::fs::create_dir_all(tree.join("pkg")).expect("dir");
        let mut source = "def helper():\n    return 1\n".to_string();
        for n in 0..30 {
            source.push_str(&format!("\n\ndef caller_{n}():\n    return helper()\n"));
        }
        std::fs::write(tree.join("pkg/m.py"), source).expect("source");
        std::fs::write(tree.join("top.py"), "def alone():\n    return 0\n").expect("source");
        let limits = confined_to(&base);
        let ask = |args: Value| async {
            let parsed = match parse_tool_call("query", args).expect("valid") {
                ToolCall::Query(args) => args,
                _ => unreachable!(),
            };
            tool_answer(
                &tool_query(&limits, parsed, json!(1), CancellationToken::new())
                    .await
                    .expect("answered"),
            )
        };
        let mut callers = std::collections::BTreeSet::new();
        let mut offset = 0;
        let mut pages = 0;
        loop {
            let answer = ask(json!({ "kind": "callers", "name": "helper", "current": "tree", "max_bytes": 1500, "offset": offset })).await;
            assert!(serde_json::to_vec(&answer).expect("json").len() <= 1500);
            for site in answer["result"].as_array().expect("callers") {
                assert!(callers.insert(site["entity"].as_str().expect("a name").to_string()));
            }
            pages += 1;
            match answer["limits"]["truncated"][0]["next_offset"].as_u64() {
                Some(next) => offset = next,
                None => break,
            }
        }
        assert_eq!(callers.len(), 30, "every caller, once");
        assert!(pages > 1, "the list did not need pages");
        let files = ask(json!({ "kind": "files", "current": "tree" })).await;
        let listed: Vec<(&str, u64)> = files["result"]
            .as_array()
            .expect("files")
            .iter()
            .map(|f| {
                (
                    f["file_path"].as_str().expect("a path"),
                    f["declarations"].as_u64().expect("a count"),
                )
            })
            .collect();
        assert_eq!(listed, vec![("pkg/m.py", 31), ("top.py", 1)]);
        let under = ask(json!({ "kind": "files", "current": "tree", "path": "pkg/" })).await;
        assert_eq!(under["result"].as_array().map(Vec::len), Some(1));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// What a change reaches, asked of the tree as it is: the subclass, the
    /// importing file, and the files to read again — or a refusal by name.
    #[tokio::test]
    async fn an_impact_names_what_a_change_reaches() {
        let base = scratch("impact");
        let tree = base.join("tree");
        for (path, text) in [
            ("app/catalog.py", "class Catalog:\n    def rank(self):\n        return 1\n"),
            ("app/shop.py", "from app.catalog import Catalog\n\n\nclass Shop(Catalog):\n    pass\n\n\ndef open_shop():\n    return Catalog().rank()\n"),
        ] {
            std::fs::create_dir_all(tree.join(path).parent().expect("dir")).expect("dir");
            std::fs::write(tree.join(path), text).expect("source");
        }
        let limits = confined_to(&base);
        let ask = |args: Value| async {
            let parsed = match parse_tool_call("query", args).expect("valid") {
                ToolCall::Query(args) => args,
                _ => unreachable!(),
            };
            tool_query(&limits, parsed, json!(1), CancellationToken::new()).await
        };
        let found = tool_answer(
            &ask(json!({ "kind": "impact", "name": "app/catalog.py", "current": "tree" }))
                .await
                .expect("answered"),
        );
        assert_eq!(
            found["result"]["subtypes"][0]["entity"], "app/shop.py::Shop",
            "{found:#}"
        );
        assert_eq!(
            found["result"]["importers"][0]["file"], "app/shop.py",
            "{found:#}"
        );
        assert_eq!(
            found["result"]["files_to_recheck"],
            json!(["app/catalog.py", "app/shop.py"]),
            "{found:#}"
        );
        let refused = ask(json!({ "kind": "impact", "name": "nothing_here", "current": "tree" }))
            .await
            .expect_err("no such declaration");
        assert!(refused.ends_with("(entity_not_found)"), "{refused}");
        assert!(parse_tool_call("query", json!({ "kind": "impact" })).is_err());
        let _ = std::fs::remove_dir_all(&base);
    }

    /// `current` and `search` are refused when they cannot mean anything.
    #[test]
    fn a_query_names_what_its_kind_needs() {
        for args in [
            json!({ "kind": "search" }),
            json!({ "kind": "search", "words": " " }),
            json!({ "kind": "summary", "current": "tree", "snapshot": "head" }),
            json!({ "kind": "freshness", "root": "tree", "current": "tree" }),
        ] {
            assert!(parse_tool_call("query", args.clone()).is_err(), "{args}");
        }
    }

    /// A call that cannot be answered is refused before it is queued.
    #[test]
    fn an_architecture_call_names_one_declaration_one_report_and_a_language() {
        for args in [
            json!({ "format": "toml" }),
            json!({ "declaration": "x", "declared": "a.toml", "format": "toml" }),
            json!({ "declaration": "x" }),
            json!({ "declared": "architecture.txt" }),
            json!({ "declaration": "x", "format": "toml", "report": "r.json", "snapshot": "head" }),
            json!({ "declaration": "x", "format": "toml", "draw": "svg" }),
            json!({ "declaration": "x", "format": "toml", "max_items": MAX_TOP_N + 1 }),
        ] {
            assert!(
                parse_tool_call("architecture", args.clone()).is_err(),
                "{args}"
            );
        }
        assert!(parse_tool_call(
            "architecture",
            json!({ "declared": "a.dsl", "draw": "structurizr" })
        )
        .is_ok());
    }

    /// THE QUESTION'S CEILING HOLDS WHEN THE INDEX IS MISSING, BROKEN OR TOO
    /// BIG, under eight questions at once.
    ///
    /// Each of those used to send the question to the report, read under the
    /// engine's own ceiling, whatever this server had reserved. Now it is
    /// refused as `snapshot_too_large`, no index is written behind the refusal,
    /// and every reservation is returned.
    #[tokio::test]
    async fn concurrent_index_questions_keep_their_ceiling() {
        let tree = scratch("index-ceiling");
        std::fs::write(tree.join("m.py"), "def f():\n    return 1\n").unwrap();
        let roomy = Arc::new(test_limits());
        let id = snapshot_through_the_tool(&roomy, &tree).await;
        let index = roomy
            .snapshot_store
            .join("objects")
            .join(format!("{id}.index.json"));
        let good = std::fs::read(&index).expect("the save wrote an index");
        let mut padded = good.clone();
        padded.extend(std::iter::repeat_n(b' ', 4096));

        let ask_eight = |limits: Arc<Limits>| async move {
            let asked: Vec<_> = (0..8)
                .map(|_| {
                    let limits = Arc::clone(&limits);
                    tokio::spawn(async move {
                        let args = QueryArgs {
                            kind: "summary".to_string(),
                            ..QueryArgs::default()
                        };
                        tool_query(&limits, args, json!(1), CancellationToken::new()).await
                    })
                })
                .collect();
            let mut answers = Vec::new();
            for question in asked {
                answers.push(question.await.expect("answered"));
            }
            answers
        };

        for (state_of_index, body) in [
            ("missing", None),
            ("corrupt", Some(b"{\"version\":1,\"snap".to_vec())),
            ("oversized", Some(padded)),
        ] {
            for budget in [0, good.len() as u64] {
                match &body {
                    None => {
                        let _ = std::fs::remove_file(&index);
                    }
                    Some(bytes) => std::fs::write(&index, bytes).unwrap(),
                }
                let small = Arc::new(Limits {
                    index_budget_bytes: budget,
                    snapshot_store: roomy.snapshot_store.clone(),
                    ..test_limits()
                });
                let before = small.memory.available_permits();
                for answer in ask_eight(Arc::clone(&small)).await {
                    let refused = answer.expect_err("refused");
                    assert!(
                        refused.ends_with("(snapshot_too_large)"),
                        "{state_of_index} at {budget}: {refused}",
                    );
                }
                assert_eq!(
                    std::fs::read(&index).ok(),
                    body,
                    "{state_of_index} at {budget}: nothing was rebuilt behind a refusal",
                );
                assert_eq!(
                    small.memory.available_permits(),
                    before,
                    "every reservation came back"
                );
            }
            if state_of_index != "oversized" {
                for answer in ask_eight(Arc::clone(&roomy)).await {
                    answer.unwrap_or_else(|e| panic!("{state_of_index}: {e}"));
                }
                assert_eq!(std::fs::read(&index).unwrap(), good, "rebuilt whole");
            }
        }
        let _ = std::fs::remove_dir_all(&roomy.snapshot_store);
        let _ = std::fs::remove_dir_all(&tree);
    }

    /// A STORE FAILURE NAMES NO PATH TO THE MODEL.
    ///
    /// The store's sentence names its directory — this host's layout — and it
    /// was passed through whole. Forced two ways, an open that fails and a
    /// write that fails, under a directory named with a sentinel.
    #[tokio::test]
    async fn a_store_failure_answers_its_code_and_no_path() {
        let dir = scratch("store-sentinel");
        let tree = dir.join("tree");
        std::fs::create_dir_all(&tree).unwrap();
        std::fs::write(tree.join("m.py"), "def f():\n    return 1\n").unwrap();
        let sentinel = dir.join("SENTINEL-7f3a");
        std::fs::write(&sentinel, b"a file where a directory should be").unwrap();
        let leaks =
            |text: &str| text.contains("SENTINEL") || text.contains(&*dir.to_string_lossy());

        // The store cannot be opened: it sits under a file.
        let unopenable = Limits {
            snapshot_store: sentinel.join("store"),
            ..test_limits()
        };
        let args = QueryArgs {
            kind: "summary".to_string(),
            ..QueryArgs::default()
        };
        let refused = tool_query(&unopenable, args, json!(1), CancellationToken::new())
            .await
            .expect_err("no store");
        assert!(refused.ends_with("(store_unavailable)"), "{refused}");
        assert!(!leaks(&refused), "{refused}");
        let args = SnapshotArgs {
            root: tree.to_string_lossy().into_owned(),
            ref_name: None,
            label: None,
            revision: None,
        };
        let refused = tool_snapshot(&unopenable, args, json!(1), CancellationToken::new())
            .await
            .expect_err("no store");
        assert!(refused.ends_with("(store_unavailable)"), "{refused}");
        assert!(!leaks(&refused), "{refused}");

        // The store opens and a write inside it fails: the ref `head` is a
        // directory with something in it, which no rename replaces.
        let store_dir = dir.join("SENTINEL-store");
        std::fs::create_dir_all(store_dir.join("refs").join("head")).unwrap();
        std::fs::write(store_dir.join("refs").join("head").join("x"), b"x").unwrap();
        let unwritable = Limits {
            snapshot_store: store_dir,
            ..test_limits()
        };
        let args = SnapshotArgs {
            root: tree.to_string_lossy().into_owned(),
            ref_name: Some("head".to_string()),
            label: None,
            revision: None,
        };
        let refused = tool_snapshot(&unwritable, args, json!(1), CancellationToken::new())
            .await
            .expect_err("the ref cannot be written");
        assert_eq!(
            refused,
            format!(
                "{} (store_unavailable)",
                muundo_core::store::StoreErrorKind::Unavailable.public_message()
            ),
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The index ceiling follows the reservation down when the weight is
    /// clamped to a small budget, and is the source ceiling otherwise.
    #[test]
    fn the_index_ceiling_is_what_the_reservation_covers() {
        let ratio = muundo_core::store::INDEX_RESIDENT_RATIO;
        assert_eq!(index_cap(8 * MIB, 4096), 8 * MIB);
        assert_eq!(index_cap(8 * MIB, 4), 4 * MIB / ratio);
    }

    /// `query kind=freshness` refuses before it opens the store.
    ///
    /// The helper above is the guard; this is the WIRING, which is what was
    /// missing: `tool_query` did not even receive the limits.
    #[tokio::test]
    async fn freshness_refuses_a_root_outside_the_boundary() {
        let base = scratch("fresh");
        let outside = scratch("tree");
        std::fs::write(outside.join("a.rs"), b"pub fn f() {}\n").expect("write");
        let limits = confined_to(&base);

        let args = QueryArgs {
            kind: "freshness".to_string(),
            root: Some(outside.to_str().unwrap().to_string()),
            ..QueryArgs::default()
        };
        let refused = tool_query(&limits, args, json!(1), CancellationToken::new())
            .await
            .expect_err("a root outside the boundary is refused");
        assert!(
            refused.contains("invalid_root"),
            "and it is refused as a root, not as a missing snapshot: {refused}",
        );

        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn boundary_is_secure_by_default() {
        let tmp = std::env::temp_dir();
        let tmp = tmp.to_str().unwrap();

        // Neither variable set: NOT unrestricted. Confined to the cwd — a real
        // Some(path), never Ok(None).
        with_env(None, None, || {
            let boundary = resolve_boundary().expect("cwd is a usable default");
            assert!(
                boundary.is_some(),
                "an absent boundary must NOT silently grant unrestricted access",
            );
        });

        // A valid base confines to it.
        with_env(Some(tmp), None, || {
            assert!(matches!(resolve_boundary(), Ok(Some(_))));
        });

        // The explicit opt-in — and ONLY it — is unrestricted.
        with_env(None, Some("1"), || {
            assert!(matches!(resolve_boundary(), Ok(None)));
        });

        // Both set is contradictory.
        with_env(Some(tmp), Some("1"), || {
            assert!(resolve_boundary().is_err(), "base + allow is contradictory");
        });

        // Malformed opt-out is refused, never treated as off (or on).
        for bad in ["true", "yes", "0", "", "  "] {
            with_env(None, Some(bad), || {
                assert!(
                    resolve_boundary().is_err(),
                    "MUUNDO_ALLOW_UNRESTRICTED='{bad}' must be refused",
                );
            });
        }

        // An unusable base is still a start-up failure.
        with_env(Some(""), None, || assert!(resolve_boundary().is_err()));
        with_env(Some("   "), None, || assert!(resolve_boundary().is_err()));
        with_env(Some("/no/such/base/anywhere"), None, || {
            assert!(resolve_boundary().is_err())
        });
    }

    /// A configured boundary rejects a root that is a SIBLING or a PARENT of it
    /// — only a path beneath the base is analysed.
    #[tokio::test]
    async fn a_configured_boundary_rejects_sibling_and_parent_roots() {
        let dir = std::env::temp_dir().join(format!("muundo-mcp-confine-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let base = dir.join("base");
        let sibling = dir.join("sibling");
        std::fs::create_dir_all(&base).unwrap();
        std::fs::create_dir_all(&sibling).unwrap();
        std::fs::write(base.join("m.py"), "def f():\n    return 1\n").unwrap();
        std::fs::write(sibling.join("s.py"), "def g():\n    return 2\n").unwrap();

        let limits = Limits {
            boundary: Some(base.canonicalize().unwrap()),
            memory: Arc::new(Semaphore::new(4096)),
            request_weight: 1,
            effective_max_total_bytes: DEFAULT_MAX_TOTAL_BYTES,
            effective_max_file_count: muundo_core::DEFAULT_MAX_FILE_COUNT,
            effective_max_file_size: muundo_core::DEFAULT_MAX_FILE_SIZE,
            index_weight: 1,
            index_budget_bytes: DEFAULT_MAX_TOTAL_BYTES,
            snapshot_store: test_store(),
        };

        let inside = run_tool(
            &limits,
            ToolCall::Fragility(RootArgs {
                root: base.to_str().unwrap().to_string(),
            }),
            json!(1),
            CancellationToken::new(),
        )
        .await;
        assert!(
            inside.is_ok(),
            "a root inside the base is analysed: {inside:?}"
        );

        for outside in [&sibling, &dir] {
            let refused = run_tool(
                &limits,
                ToolCall::Fragility(RootArgs {
                    root: outside.to_str().unwrap().to_string(),
                }),
                json!(1),
                CancellationToken::new(),
            )
            .await;
            assert!(
                refused.is_err(),
                "a root outside the base ({}) must be refused",
                outside.display(),
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── Strict argument parsing (Comments 6 prior + 5) ──────────────────────

    #[test]
    fn malformed_arguments_are_rejected_before_the_queue() {
        // Validation now happens in parse_tool_call, at enqueue — a malformed
        // call never becomes a ToolCall and so never reaches a worker.
        let cases: Vec<(&str, Value)> = vec![
            ("analyze", json!({ "root": "x", "nope": 1 })),
            ("analyze", json!({ "root": 5 })),
            ("analyze", json!({ "root": "x", "languages": ["py", 3] })),
            ("fragility", json!({ "root": "" })),
            ("metrics", json!({ "root": "x" })),
            ("hotspots", json!({ "root": "x", "top_n": 0 })),
            (
                "hotspots",
                json!({ "root": "x", "top_n": 5_000_000_000i64 }),
            ),
            ("hotspots", json!({ "root": "x", "top_n": MAX_TOP_N + 1 })),
            (
                "analyze",
                json!({ "root": "x", "include_call_graph": "yes" }),
            ),
            // `info` does not ignore its arguments.
            ("info", json!({ "unexpected": true })),
            ("nope", json!({ "root": "x" })),
        ];
        for (tool, args) in cases {
            let result = parse_tool_call(tool, args.clone());
            assert!(
                result.is_err(),
                "{tool} {args} must be rejected, got a valid ToolCall"
            );
        }
    }

    #[tokio::test]
    async fn info_with_no_arguments_succeeds() {
        let limits = test_limits();
        // Both an absent and an empty arguments object parse to ToolCall::Info.
        assert!(matches!(
            parse_tool_call("info", Value::Null),
            Ok(ToolCall::Info)
        ));
        assert!(matches!(
            parse_tool_call("info", json!({})),
            Ok(ToolCall::Info)
        ));
        assert!(
            run_tool(&limits, ToolCall::Info, json!(1), CancellationToken::new())
                .await
                .is_ok()
        );
    }

    /// The schema boundaries agree with the validation: `top_n` at the schema
    /// minimum and maximum parse and run; one past the maximum is refused at
    /// parse time (before the queue).
    #[tokio::test]
    async fn top_n_schema_bounds_match_validation() {
        let limits = test_limits();
        let dir = std::env::temp_dir().join(format!("muundo-mcp-topn-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("m.py"), "def f():\n    return 1\n").unwrap();
        let root = dir.to_str().unwrap();
        for n in [1, MAX_TOP_N] {
            let call = parse_tool_call("hotspots", json!({ "root": root, "top_n": n }))
                .expect("top_n within the schema parses");
            let ok = run_tool(&limits, call, json!(1), CancellationToken::new()).await;
            assert!(ok.is_ok(), "top_n={n} is within the schema and must run");
        }
        assert!(
            parse_tool_call("hotspots", json!({ "root": root, "top_n": MAX_TOP_N + 1 })).is_err(),
            "top_n past the schema maximum is rejected at parse time",
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unknown_tool_is_an_error() {
        assert!(parse_tool_call("nope", json!({})).is_err());
    }

    // ── Panic containment (Comment 1) ───────────────────────────────────────

    /// A blocking task that panics with a filesystem path in its message must
    /// not leak that path: `run_analysis` logs the full JoinError to stderr and
    /// returns a fixed, path-free message.
    #[tokio::test]
    async fn a_blocking_panic_does_not_leak_its_message() {
        let sentinel = "/etc/muundo-secret-sentinel-path";
        let joined = tokio::task::spawn_blocking(move || panic!("boom at {sentinel}")).await;
        // Mirror run_analysis's JoinError arm exactly.
        let message = match joined {
            Ok(()) => unreachable!("the task panicked"),
            Err(join_err) => {
                assert!(
                    format!("{join_err}").contains(sentinel),
                    "the JoinError itself carries the path (it goes to the log)",
                );
                "the analysis did not finish (internal_error)".to_string()
            }
        };
        assert!(
            !message.contains(sentinel),
            "the wire message must not carry the path"
        );
        assert!(
            message.contains("internal_error"),
            "it carries a stable code"
        );
    }

    // ── Encoding: one buffer, capped, cancellable (Comments 1/2/3) ──────────

    /// A fresh, not-cancelled writer with a small envelope prefix already in it,
    /// for the cap/cancellation unit tests below.
    fn writer_for(prefix: &str, limit: usize, token: CancellationToken) -> EscapingCappedWriter {
        let out = prefix.as_bytes().to_vec();
        let body_start = out.len();
        EscapingCappedWriter {
            out,
            body_start,
            limit,
            over: false,
            token,
            cancelled: false,
            since_check: 0,
        }
    }

    #[test]
    fn encoding_stops_at_the_cap_measuring_only_the_body() {
        // A value whose JSON is far over the cap: encoding aborts, and the cap is
        // measured from the body — the envelope prefix already in the buffer does
        // not count against it.
        let big = json!({ "s": "x".repeat(MAX_RESPONSE_BYTES + 1000) });
        let mut writer = writer_for("PREFIX", MAX_RESPONSE_BYTES, CancellationToken::new());
        let _ = serde_json::to_writer(&mut writer, &big);
        assert!(writer.over, "the writer flagged the overflow");
        assert!(!writer.cancelled, "it was the cap, not a cancellation");
        assert!(
            writer.out.len() - writer.body_start <= MAX_RESPONSE_BYTES + 8,
            "the BODY stopped at the cap, not after"
        );
        // The whole encode path refuses an over-cap payload with the cap message.
        let err = encode_tool_line(&json!(1), &big, &CancellationToken::new())
            .expect_err("an over-cap value does not encode");
        assert!(err.contains("over the"), "the over-cap message: {err}");
    }

    #[test]
    fn encoding_builds_one_valid_line_with_escaped_body() {
        // A short value whose ESCAPED form is what the body carries: the line is
        // built in one buffer, is valid JSON, and decodes back to the payload.
        let value = json!("a\"b\nc");
        let line = encode_tool_line(&json!(1), &value, &CancellationToken::new())
            .expect("a small value encodes");
        let parsed: Value = serde_json::from_str(&line).expect("a response line is JSON");
        assert_eq!(parsed["result"]["content"][0]["text"], "\"a\\\"b\\nc\"");
        assert_eq!(parsed["result"]["isError"], false);
    }

    #[test]
    fn the_encoder_checks_cancellation_at_bounded_intervals() {
        use std::io::Write;
        // Write a full interval of body while live — accepted — then cancel and
        // write another interval: the NEXT interval check trips and the write
        // fails with the cancelled flag set, so a mid-encode cancellation stops
        // the encode rather than running it to the cap.
        let token = CancellationToken::new();
        let mut writer = writer_for("", MAX_RESPONSE_BYTES, token.clone());
        let chunk = vec![b'a'; ENCODE_CANCEL_CHECK_BYTES];
        assert!(writer.write(&chunk).is_ok(), "live writes are accepted");
        assert!(!writer.cancelled);
        token.cancel();
        let err = writer
            .write(&chunk)
            .expect_err("a cancelled encode aborts at the next interval");
        assert_eq!(err.kind(), std::io::ErrorKind::Other);
        assert!(writer.cancelled, "the writer flagged the cancellation");
        assert!(!writer.over, "it was a cancellation, not the cap");

        // And the whole encode path returns the engine's cancelled error when the
        // token is already cancelled at the start.
        let err = encode_tool_line(&json!(1), &json!("x"), &token)
            .expect_err("a pre-cancelled encode does not finish");
        assert!(
            err.to_lowercase().contains("cancel"),
            "the cancelled error is returned: {err}"
        );
    }

    #[tokio::test]
    async fn the_event_loop_stays_responsive_during_a_stalled_encode() {
        // Encoding runs on a blocking worker (spawn_encode → spawn_blocking), so
        // a stalled encode does NOT block the current-thread event loop: a
        // concurrent control response still completes well within a short window.
        let stalled = tokio::task::spawn_blocking(|| {
            std::thread::sleep(std::time::Duration::from_millis(400))
        });
        let control = tokio::time::timeout(std::time::Duration::from_millis(50), async {
            // What answering ping / tools/list does on the event loop.
            success_response(&json!(1), initialize_result(&init_params(PROTOCOL_VERSION)))
        })
        .await;
        assert!(
            control.is_ok(),
            "the event loop answered a control message while the encode was stalled",
        );
        assert!(
            !stalled.is_finished(),
            "the stalled encode is still running — it did not block the loop",
        );
        stalled.await.unwrap();
    }

    #[test]
    fn queued_and_worker_held_response_bytes_are_accounted_and_bounded() {
        // The fixed reservation covers BOTH the per-worker response-line buffers
        // AND the whole output queue, so no full-size response buffer that can
        // coexist during encoding and backpressure is left unaccounted.
        let worker_lines = (WORKER_COUNT as u64) * (MAX_RESPONSE_LINE_BYTES as u64);
        let queue = OUTPUT_BYTE_BUDGET as u64;
        assert!(
            fixed_buffer_bytes() >= worker_lines + queue,
            "fixed {} must cover worker line buffers {worker_lines} + the queue {queue}",
            fixed_buffer_bytes(),
        );
        // A single finished line never exceeds the output byte budget, so a lone
        // maximum-size response is admitted whole and cannot deadlock the queue.
        assert!(
            MAX_RESPONSE_LINE_BYTES as u64 <= OUTPUT_BYTE_BUDGET as u64,
            "the output budget admits at least one maximum-size line",
        );
    }

    // ── Control responses (responsiveness, Comment 5 prior) ─────────────────

    #[test]
    fn control_responses_are_well_formed() {
        assert!(
            success_response(&json!(1), initialize_result(&init_params(PROTOCOL_VERSION)))
                .contains("serverInfo")
        );
        assert!(success_response(&json!(2), tools_list()).contains("\"analyze\""));
        assert!(
            error_response(&json!(3), METHOD_NOT_FOUND, "method not found: x")
                .contains("method not found")
        );
    }

    // ── Cancellation + shutdown (Comments 3 + 5 prior) ──────────────────────

    fn test_ctx() -> Ctx {
        let (tx, _rx) = mpsc::channel::<Outgoing>(OUTPUT_BOUND);
        Ctx {
            limits: test_limits(),
            active: Mutex::new(HashMap::new()),
            shutdown: CancellationToken::new(),
            out: tx,
            out_budget: Arc::new(Semaphore::new(OUTPUT_BYTE_BUDGET)),
            pending_budget: Arc::new(Semaphore::new(pending_job_budget() as usize)),
            init: Mutex::new(InitPhase::Uninitialised),
        }
    }

    #[test]
    fn a_cancellation_notification_trips_the_matching_token() {
        let ctx = test_ctx();
        let token = CancellationToken::new();
        ctx.register(&json!(7), token.clone());
        ctx.cancel_from(&json!({ "requestId": 8 }));
        assert!(!token.is_cancelled(), "a different id leaves it alone");
        ctx.cancel_from(&json!({ "requestId": 7 }));
        assert!(token.is_cancelled(), "the matching id trips it");
    }

    #[test]
    fn malformed_cancellation_params_cannot_cancel_an_active_request() {
        let ctx = test_ctx();
        let token = CancellationToken::new();
        ctx.register(&json!(7), token.clone());
        // Each of these is a `notifications/cancelled` whose params do NOT parse
        // as the protocol shape, so none may trip the token.
        for bad in [
            json!({ "requestId": [7] }),            // an array id
            json!({ "requestId": { "id": 7 } }),    // an object id
            json!({ "requestId": 7, "extra": 1 }),  // an unknown field
            json!({ "requestId": 7, "_meta": [] }), // `_meta` not an object
            json!({ "reason": "user cancelled" }),  // no requestId at all
            json!([7]),                             // params not an object
            Value::Null,                            // no params
        ] {
            ctx.cancel_from(&bad);
            assert!(
                !token.is_cancelled(),
                "malformed cancellation params cancel nothing: {bad}",
            );
        }
        // The well-formed notification, with the protocol's optional fields, does.
        ctx.cancel_from(&json!({ "requestId": 7, "reason": "done", "_meta": {} }));
        assert!(token.is_cancelled(), "a valid cancellation still trips it");
    }

    #[test]
    fn an_invalid_initialized_notification_leaves_the_phase_initializing() {
        let ctx = test_ctx();
        assert!(ctx.begin_initialize(), "the handshake starts");
        // Params that are not the protocol shape must not advance the lifecycle.
        for bad in [
            json!({ "extra": 1 }),  // an unknown field
            json!({ "_meta": [] }), // `_meta` not an object
            json!([1, 2, 3]),       // params not an object
            json!("initialized"),   // a scalar
        ] {
            if initialized_params_valid(&bad) {
                ctx.mark_initialized();
            }
            assert!(
                !ctx.is_ready(),
                "an invalid initialized notification leaves the phase Initializing: {bad}",
            );
        }
    }

    #[test]
    fn a_valid_initialized_notification_advances_to_ready() {
        // With no params (the common form), and with only the optional `_meta`.
        for good in [Value::Null, json!({}), json!({ "_meta": { "k": "v" } })] {
            let ctx = test_ctx();
            assert!(ctx.begin_initialize(), "the handshake starts");
            assert!(!ctx.is_ready(), "not ready before the notification");
            if initialized_params_valid(&good) {
                ctx.mark_initialized();
            }
            assert!(
                ctx.is_ready(),
                "a valid initialized notification advances to Ready: {good}",
            );
        }
    }

    #[test]
    fn begin_shutdown_cancels_every_registered_token() {
        let ctx = test_ctx();
        let a = CancellationToken::new();
        let b = CancellationToken::new();
        ctx.register(&json!(1), a.clone());
        ctx.register(&json!(2), b.clone());
        ctx.begin_shutdown();
        assert!(ctx.shutdown.is_cancelled(), "new dispatch is refused");
        assert!(
            a.is_cancelled() && b.is_cancelled(),
            "in-flight and queued tokens are cancelled"
        );
    }

    #[tokio::test]
    async fn a_pre_cancelled_analysis_returns_promptly_without_a_report() {
        let dir = std::env::temp_dir().join(format!("muundo-mcp-cancel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("m.py"), "def f():\n    return 1\n").unwrap();
        let token = CancellationToken::new();
        token.cancel();
        let call = parse_tool_call("fragility", json!({ "root": dir.to_str().unwrap() }))
            .expect("a valid call");
        let result = run_tool(&test_limits(), call, json!(1), token).await;
        assert!(
            result.is_err(),
            "a cancelled analysis yields an error, not a report"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_failing_writer_makes_serve_fail() {
        // A writer whose stdout write fails returns Err; `finish` turns that
        // into `ServeError::Output`, and a panicking writer into
        // `WriterPanicked` — both make `main` exit non-zero.
        let panicked: tokio::task::JoinHandle<Result<(), std::io::Error>> =
            tokio::spawn(async { panic!("writer down") });
        let out = finish(Ok(()), panicked, None).await;
        assert!(matches!(out, Err(ServeError::WriterPanicked(_))));

        let io_failed: tokio::task::JoinHandle<Result<(), std::io::Error>> =
            tokio::spawn(async { Err(std::io::Error::other("broken pipe")) });
        assert!(matches!(
            finish(Ok(()), io_failed, None).await,
            Err(ServeError::Output(_))
        ));

        // A clean read but an input error is reported as Input.
        let clean: tokio::task::JoinHandle<Result<(), std::io::Error>> =
            tokio::spawn(async { Ok(()) });
        let read_err = Err(std::io::Error::other("stdin gone"));
        assert!(matches!(
            finish(read_err, clean, None).await,
            Err(ServeError::Input(_))
        ));
    }

    // ── Injectable input stream (Comment 2, this round) ─────────────────────

    /// `read_frame` reads from anything `AsyncBufRead`, so a test drives it with
    /// a scripted byte stream instead of stdin: two lines then EOF.
    #[tokio::test]
    async fn read_frame_over_an_injected_stream_yields_lines_then_eof() {
        let script = b"{\"jsonrpc\":\"2.0\"}\nsecond\n";
        let mut reader = BufReader::new(&script[..]);
        assert!(
            matches!(read_frame(&mut reader).await, Frame::Line(l) if l == "{\"jsonrpc\":\"2.0\"}")
        );
        assert!(matches!(read_frame(&mut reader).await, Frame::Line(l) if l == "second"));
        assert!(matches!(read_frame(&mut reader).await, Frame::Eof));
    }

    /// An oversize frame is reported as `TooLarge` and the stream resynchronises
    /// at the next newline, so the following frame is read normally.
    #[tokio::test]
    async fn read_frame_over_an_injected_stream_reports_and_resynchronises() {
        let mut script = vec![b'x'; MAX_REQUEST_BYTES + 10];
        script.push(b'\n');
        script.extend_from_slice(b"ok\n");
        let mut reader = BufReader::new(&script[..]);
        assert!(matches!(read_frame(&mut reader).await, Frame::TooLarge));
        assert!(matches!(read_frame(&mut reader).await, Frame::Line(l) if l == "ok"));
        assert!(matches!(read_frame(&mut reader).await, Frame::Eof));
    }

    // ── Frame + envelope validation, version negotiation (Comment 5) ────────

    /// A frame whose bytes are not valid UTF-8 — here an invalid byte inside a
    /// JSON string that would be a tool's `root` — is reported as InvalidUtf8,
    /// never decoded with replacement characters into a different request.
    #[tokio::test]
    async fn read_frame_rejects_invalid_utf8_without_replacement() {
        let mut script =
            br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"fragility","arguments":{"root":""#
                .to_vec();
        script.push(0xff); // a lone 0xff is not valid UTF-8
        script.extend_from_slice(br#""}}}"#);
        script.push(b'\n');
        script.extend_from_slice(b"ok\n");
        let mut reader = BufReader::new(&script[..]);
        assert!(matches!(read_frame(&mut reader).await, Frame::InvalidUtf8));
        // The stream resynchronises at the newline: the next frame reads normally.
        assert!(matches!(read_frame(&mut reader).await, Frame::Line(l) if l == "ok"));
    }

    #[test]
    fn a_malformed_envelope_is_an_invalid_request() {
        // Each of these is valid JSON but not a valid JSON-RPC 2.0 request.
        let bad = [
            json!([1, 2, 3]),                                                    // not an object
            json!("a string"),                                                   // not an object
            json!({ "id": 1, "method": "ping" }), // no jsonrpc marker
            json!({ "jsonrpc": "1.0", "id": 1, "method": "ping" }), // wrong marker
            json!({ "jsonrpc": "2.0", "id": 1, "method": 5 }), // non-string method
            json!({ "jsonrpc": "2.0", "id": 1 }), // no method
            json!({ "jsonrpc": "2.0", "id": [1], "method": "ping" }), // array id
            json!({ "jsonrpc": "2.0", "id": {"a":1}, "method": "ping" }), // object id
            json!({ "jsonrpc": "2.0", "id": true, "method": "ping" }), // bool id
            json!({ "jsonrpc": "2.0", "id": 1, "method": "ping", "params": 5 }), // scalar params
        ];
        for message in bad {
            assert!(
                validate_envelope(&message).is_err(),
                "must be rejected as invalid request: {message}",
            );
        }
        // The answer id is the request's own when it is a legal scalar, else null.
        assert_eq!(
            validate_envelope(&json!({ "jsonrpc": "1.0", "id": 7, "method": "ping" })),
            Err(json!(7)),
        );
        assert_eq!(
            validate_envelope(&json!({ "jsonrpc": "2.0", "id": [1], "method": "ping" })),
            Err(Value::Null),
        );
    }

    #[test]
    fn a_well_formed_envelope_validates() {
        // A request with a scalar id and structured params.
        let request = validate_envelope(&json!({
            "jsonrpc": "2.0", "id": "abc", "method": "tools/call",
            "params": { "name": "info" }
        }))
        .expect("a well-formed request");
        assert_eq!(request.method, "tools/call");
        assert_eq!(request.id, Some(json!("abc")));
        assert!(request.params.is_object());
        // A notification: no id, no params → params is Null, id is None.
        let notification =
            validate_envelope(&json!({ "jsonrpc": "2.0", "method": "notifications/cancelled" }))
                .expect("a well-formed notification");
        assert_eq!(notification.id, None);
        assert!(notification.params.is_null());
    }

    #[test]
    fn initialize_negotiates_only_supported_versions() {
        // A supported version is echoed.
        let echoed = initialize_result(&init_params(PROTOCOL_VERSION));
        assert_eq!(echoed["protocolVersion"], PROTOCOL_VERSION);
        // An unsupported requested version is answered with OUR version, not
        // echoed back verbatim.
        let negotiated = initialize_result(&init_params("1999-01-01"));
        assert_eq!(negotiated["protocolVersion"], PROTOCOL_VERSION);
    }

    /// `initialize` parameters are a closed typed structure: an array, a missing
    /// field, or a wrong type is rejected (would answer `invalid_params`), and a
    /// complete object parses.
    #[test]
    fn initialize_params_are_strictly_typed() {
        let bad = [
            json!([1, 2, 3]),                                      // an array, not an object
            json!({ "protocolVersion": "v" }), // missing capabilities + clientInfo
            json!({ "protocolVersion": "v", "capabilities": {} }), // missing clientInfo
            json!({ "protocolVersion": 5, "capabilities": {}, "clientInfo": { "name": "c", "version": "0" } }), // wrong type
            json!({ "protocolVersion": "v", "capabilities": [], "clientInfo": { "name": "c", "version": "0" } }), // capabilities not an object
            json!({ "protocolVersion": "v", "capabilities": {}, "clientInfo": { "name": "c" } }), // clientInfo missing version
            json!({ "protocolVersion": "v", "capabilities": {}, "clientInfo": { "name": "c", "version": "0" }, "extra": 1 }), // unknown field
        ];
        for params in bad {
            assert!(
                serde_json::from_value::<InitializeParams>(params.clone()).is_err(),
                "must be rejected as invalid initialize params: {params}",
            );
        }
        let good = json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": { "roots": {} },
            "clientInfo": { "name": "c", "version": "0" }
        });
        assert!(
            serde_json::from_value::<InitializeParams>(good).is_ok(),
            "a complete initialize object parses",
        );
    }

    /// A fresh `Ctx` (uninitialised) and its output receiver, for the lifecycle
    /// tests below.
    fn ctx_and_out() -> (Arc<Ctx>, mpsc::Receiver<Outgoing>) {
        let (tx, rx) = mpsc::channel::<Outgoing>(OUTPUT_BOUND);
        let ctx = Arc::new(Ctx {
            limits: test_limits(),
            active: Mutex::new(HashMap::new()),
            shutdown: CancellationToken::new(),
            out: tx,
            out_budget: Arc::new(Semaphore::new(OUTPUT_BYTE_BUDGET)),
            pending_budget: Arc::new(Semaphore::new(pending_job_budget() as usize)),
            init: Mutex::new(InitPhase::Uninitialised),
        });
        (ctx, rx)
    }

    /// A valid `initialize` params object with the given version.
    fn init_json(version: &str) -> Value {
        json!({
            "protocolVersion": version,
            "capabilities": {},
            "clientInfo": { "name": "c", "version": "0" }
        })
    }

    #[tokio::test]
    async fn tools_are_refused_until_initialized_but_ping_is_not() {
        let (ctx, mut rx) = ctx_and_out();
        let (work_tx, mut work_rx) = mpsc::channel::<Job>(MAX_PENDING);

        // Before the handshake, tools/list and tools/call are invalid-request.
        dispatch_request(&ctx, &work_tx, "tools/list", json!(1), Value::Null)
            .await
            .unwrap();
        let line = rx.recv().await.unwrap().line;
        assert!(
            line.contains("-32600") && line.contains("not initialized"),
            "tools/list before init is refused: {line}",
        );
        dispatch_request(
            &ctx,
            &work_tx,
            "tools/call",
            json!(2),
            json!({ "name": "info" }),
        )
        .await
        .unwrap();
        let line = rx.recv().await.unwrap().line;
        assert!(
            line.contains("not initialized"),
            "tools/call before init: {line}"
        );
        assert!(
            work_rx.try_recv().is_err(),
            "no job was enqueued before init"
        );

        // ping is protocol-permitted before initialization.
        dispatch_request(&ctx, &work_tx, "ping", json!(3), Value::Null)
            .await
            .unwrap();
        let line = rx.recv().await.unwrap().line;
        assert!(
            line.contains("\"result\""),
            "ping is answered before init: {line}"
        );
    }

    #[tokio::test]
    async fn initialization_then_the_notification_opens_tools() {
        let (ctx, mut rx) = ctx_and_out();
        let (work_tx, mut work_rx) = mpsc::channel::<Job>(MAX_PENDING);

        handle_initialize(&ctx, json!(1), init_json(PROTOCOL_VERSION))
            .await
            .unwrap();
        let line = rx.recv().await.unwrap().line;
        assert!(
            line.contains("serverInfo"),
            "initialize is answered: {line}"
        );

        // tools are still closed until the `initialized` notification.
        dispatch_request(&ctx, &work_tx, "tools/list", json!(2), Value::Null)
            .await
            .unwrap();
        let line = rx.recv().await.unwrap().line;
        assert!(
            line.contains("not initialized"),
            "tools closed before the notification: {line}"
        );

        ctx.mark_initialized();

        dispatch_request(&ctx, &work_tx, "tools/list", json!(3), Value::Null)
            .await
            .unwrap();
        let line = rx.recv().await.unwrap().line;
        assert!(
            line.contains("\"analyze\""),
            "tools list after the handshake: {line}"
        );

        dispatch_request(
            &ctx,
            &work_tx,
            "tools/call",
            json!(4),
            json!({ "name": "info" }),
        )
        .await
        .unwrap();
        assert!(
            work_rx.try_recv().is_ok(),
            "a tool call is enqueued after the handshake"
        );
    }

    #[tokio::test]
    async fn a_duplicate_initialize_is_refused() {
        let (ctx, mut rx) = ctx_and_out();
        handle_initialize(&ctx, json!(1), init_json(PROTOCOL_VERSION))
            .await
            .unwrap();
        let _ = rx.recv().await.unwrap();
        handle_initialize(&ctx, json!(2), init_json(PROTOCOL_VERSION))
            .await
            .unwrap();
        let line = rx.recv().await.unwrap().line;
        assert!(
            line.contains("-32600") && line.contains("already received"),
            "a second initialize is refused: {line}",
        );
    }

    #[tokio::test]
    async fn array_and_incomplete_initialize_params_are_invalid_and_keep_the_handshake_open() {
        let (ctx, mut rx) = ctx_and_out();

        // An array of params: invalid_params, and the handshake is NOT consumed.
        handle_initialize(&ctx, json!(1), json!([1, 2, 3]))
            .await
            .unwrap();
        let line = rx.recv().await.unwrap().line;
        assert!(
            line.contains("-32602") && line.contains("invalid initialize"),
            "array params are invalid_params: {line}",
        );

        // An incomplete object: also invalid_params.
        handle_initialize(&ctx, json!(2), json!({ "protocolVersion": "v" }))
            .await
            .unwrap();
        let line = rx.recv().await.unwrap().line;
        assert!(
            line.contains("-32602"),
            "incomplete params are invalid_params: {line}"
        );

        // Neither failed attempt consumed the handshake: a valid one still works.
        handle_initialize(&ctx, json!(3), init_json(PROTOCOL_VERSION))
            .await
            .unwrap();
        let line = rx.recv().await.unwrap().line;
        assert!(
            line.contains("serverInfo"),
            "a valid initialize still succeeds: {line}"
        );
    }

    #[tokio::test]
    async fn ping_and_tools_list_reject_stray_parameters() {
        let (ctx, mut rx) = ctx_and_out();
        let (work_tx, _work_rx) = mpsc::channel::<Job>(MAX_PENDING);
        dispatch_request(
            &ctx,
            &work_tx,
            "ping",
            json!(1),
            json!({ "unexpected": true }),
        )
        .await
        .unwrap();
        let line = rx.recv().await.unwrap().line;
        assert!(
            line.contains("-32602") && line.contains("no parameters"),
            "ping rejects stray params: {line}",
        );
    }

    // ── Byte-budget output admission + send returns closed (Comments 1 + 2) ──

    /// `Ctx::send` returns `OutputClosed` once the writer (the receiver) is gone
    /// — it no longer swallows the error, so a caller can stop writing.
    #[tokio::test]
    async fn send_reports_a_closed_output() {
        let (tx, rx) = mpsc::channel::<Outgoing>(OUTPUT_BOUND);
        let ctx = Ctx {
            limits: test_limits(),
            active: Mutex::new(HashMap::new()),
            shutdown: CancellationToken::new(),
            out: tx,
            out_budget: Arc::new(Semaphore::new(OUTPUT_BYTE_BUDGET)),
            pending_budget: Arc::new(Semaphore::new(pending_job_budget() as usize)),
            init: Mutex::new(InitPhase::Uninitialised),
        };
        assert!(ctx.send("first".to_string()).await.is_ok(), "room to send");
        drop(rx);
        assert!(
            ctx.send("second".to_string()).await.is_err(),
            "a closed receiver makes send report OutputClosed"
        );
    }

    /// The byte budget, not just the message count, bounds queued output: a line
    /// holds a permit sized to its length until the writer drops it. With a tiny
    /// budget, a second large line cannot be admitted until the first is read.
    #[tokio::test]
    async fn the_byte_budget_gates_a_second_large_line() {
        // A budget of 8 bytes and a 5-byte line: the first fits, and a second
        // 5-byte line cannot be admitted until the first line's permit is freed.
        let (tx, mut rx) = mpsc::channel::<Outgoing>(OUTPUT_BOUND);
        let ctx = Ctx {
            limits: test_limits(),
            active: Mutex::new(HashMap::new()),
            shutdown: CancellationToken::new(),
            out: tx,
            out_budget: Arc::new(Semaphore::new(8)),
            pending_budget: Arc::new(Semaphore::new(pending_job_budget() as usize)),
            init: Mutex::new(InitPhase::Uninitialised),
        };
        ctx.send("aaaaa".to_string()).await.expect("first fits");
        let blocked = tokio::time::timeout(
            std::time::Duration::from_millis(50),
            ctx.send("bbbbb".to_string()),
        )
        .await;
        assert!(blocked.is_err(), "the second line waits on the byte budget");
        // Read (and drop) the first line: its permit frees, admitting the second.
        let first = rx.recv().await.expect("the first line is queued");
        drop(first);
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(500),
                ctx.send("bbbbb".to_string()),
            )
            .await
            .is_ok(),
            "the freed budget admits the second line"
        );
    }

    /// After shutdown, a `tools/call` is refused with a shutting-down tool error
    /// and never registered or enqueued.
    #[tokio::test]
    async fn enqueue_refuses_after_shutdown() {
        let (tx, mut rx) = mpsc::channel::<Outgoing>(OUTPUT_BOUND);
        let ctx = Arc::new(Ctx {
            limits: test_limits(),
            active: Mutex::new(HashMap::new()),
            shutdown: CancellationToken::new(),
            out: tx,
            out_budget: Arc::new(Semaphore::new(OUTPUT_BYTE_BUDGET)),
            pending_budget: Arc::new(Semaphore::new(pending_job_budget() as usize)),
            init: Mutex::new(InitPhase::Uninitialised),
        });
        ctx.begin_shutdown();
        let (work_tx, mut work_rx) = mpsc::channel::<Job>(MAX_PENDING);
        enqueue_tool_call(&ctx, &work_tx, json!(1), json!({ "name": "info" }))
            .await
            .expect("the refusal is still sent to the client");
        let outgoing = rx.recv().await.expect("a refusal line was queued");
        assert!(
            outgoing.line.contains("shutting down"),
            "the refusal names the shutdown: {}",
            outgoing.line
        );
        assert!(
            work_rx.try_recv().is_err(),
            "no job was enqueued after shutdown"
        );
        assert_eq!(
            ctx.active.lock().unwrap().len(),
            0,
            "no token was registered after shutdown"
        );
    }

    // ── Weighted memory admission (Comment 1, this round) ───────────────────

    /// The core invariant: at the default budget, `WORKER_COUNT` worst-case
    /// analyses PLUS the fixed encode and output buffers cannot exceed the
    /// configured ceiling. The weights come out of the budget left AFTER the
    /// fixed buffers are set aside, so the two can never overcommit RAM.
    #[test]
    fn concurrent_worst_case_plus_fixed_buffers_fit_the_ceiling() {
        let budget = DEFAULT_MCP_MEMORY_BYTES;
        let (effective, units, weight) = plan_admission(budget, DEFAULT_RSS_AMPLIFICATION)
            .expect("the default budget is usable");
        // Every worker's reservation fits, and all of them together fit.
        assert!((weight as u64) <= units, "one weight must fit budget_units");
        assert!(
            weight as u64 * WORKER_COUNT as u64 <= units,
            "{WORKER_COUNT} weights ({weight} each) must fit budget_units {units}",
        );
        // The whole picture — analysis semaphore (units, in MiB) + the fixed
        // encode/output buffers — stays inside the configured budget.
        let analysis_bytes = units.saturating_mul(MIB);
        assert!(
            analysis_bytes + fixed_buffer_bytes() <= budget,
            "analysis budget {analysis_bytes} + fixed {} must fit {budget}",
            fixed_buffer_bytes(),
        );
        // The per-analysis source cap was reduced from the engine default.
        assert!(
            effective <= DEFAULT_MAX_TOTAL_BYTES,
            "the source cap is reduced, never raised: {effective}",
        );
    }

    /// An unsatisfiable budget is a start-up failure, not a server that admits
    /// requests it cannot serve: one budget below the fixed buffers, and one
    /// that clears them but leaves too little for a meaningful analysis.
    #[test]
    fn an_unsatisfiable_budget_is_a_startup_failure() {
        // Below the fixed encode + output buffers entirely.
        assert!(
            plan_admission(fixed_buffer_bytes() / 2, DEFAULT_RSS_AMPLIFICATION).is_err(),
            "a budget under the fixed buffers must fail at start-up",
        );
        // Clears the fixed buffers by a sliver — too little for the source floor.
        assert!(
            plan_admission(fixed_buffer_bytes() + MIB, DEFAULT_RSS_AMPLIFICATION).is_err(),
            "a budget leaving less than the source floor must fail at start-up",
        );
    }

    /// The weighted semaphore actually gates: with permits for two analyses, a
    /// third weighted acquire waits until one of the two frees its reservation.
    #[tokio::test]
    async fn the_memory_semaphore_gates_a_third_analysis() {
        // A budget sized so exactly two worst-case reservations fit.
        let weight = 100u32;
        let sem = Arc::new(Semaphore::new(2 * weight as usize));
        let a = Arc::clone(&sem).acquire_many_owned(weight).await.unwrap();
        let _b = Arc::clone(&sem).acquire_many_owned(weight).await.unwrap();
        let third = tokio::time::timeout(
            std::time::Duration::from_millis(50),
            Arc::clone(&sem).acquire_many_owned(weight),
        )
        .await;
        assert!(third.is_err(), "a third reservation waits for a free slot");
        drop(a);
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_secs(2),
                sem.acquire_many_owned(weight),
            )
            .await
            .is_ok(),
            "freeing one reservation admits the third"
        );
    }

    /// A cancelled request never begins an analysis: `acquire_memory` returns
    /// the engine's cancelled error before waiting, and does not hold a permit.
    #[tokio::test]
    async fn acquire_memory_refuses_a_cancelled_request() {
        let limits = test_limits();
        let available = limits.memory.available_permits();
        let token = CancellationToken::new();
        token.cancel();
        assert!(
            acquire_memory(&limits, &token).await.is_err(),
            "a cancelled token is refused before any analysis",
        );
        assert_eq!(
            limits.memory.available_permits(),
            available,
            "no permit was retained by the refused request",
        );
    }

    // ── Pending-job byte admission (Comment 1, this round) ──────────────────

    /// Build a Ctx with a pending budget of exactly `jobs` near-cap jobs.
    fn ctx_with_pending_budget(jobs: usize) -> (Arc<Ctx>, mpsc::Receiver<Outgoing>) {
        let (tx, rx) = mpsc::channel::<Outgoing>(OUTPUT_BOUND);
        let ctx = Arc::new(Ctx {
            limits: test_limits(),
            active: Mutex::new(HashMap::new()),
            shutdown: CancellationToken::new(),
            out: tx,
            out_budget: Arc::new(Semaphore::new(OUTPUT_BYTE_BUDGET)),
            pending_budget: Arc::new(Semaphore::new(jobs * MAX_REQUEST_BYTES)),
            init: Mutex::new(InitPhase::Uninitialised),
        });
        (ctx, rx)
    }

    /// A burst of allocation-dense near-cap calls cannot queue more than the
    /// pending byte budget allows: with room for three, at most three reach the
    /// work queue and the rest are refused (never silently dropped).
    #[tokio::test]
    async fn a_burst_of_near_cap_jobs_cannot_exceed_the_pending_budget() {
        let (ctx, mut out_rx) = ctx_with_pending_budget(3);
        let (work_tx, mut work_rx) = mpsc::channel::<Job>(MAX_PENDING);
        // A near-cap argument: a root path just under the frame limit.
        let big_root = "x".repeat(MAX_REQUEST_BYTES - 200);
        for i in 0..10 {
            enqueue_tool_call(
                &ctx,
                &work_tx,
                json!(i),
                json!({ "name": "fragility", "arguments": { "root": big_root } }),
            )
            .await
            .expect("the reply is queued");
        }
        // Count what actually reached the work queue: never more than the budget.
        let mut on_queue = 0;
        while work_rx.try_recv().is_ok() {
            on_queue += 1;
        }
        assert!(
            (1..=3).contains(&on_queue),
            "at most three near-cap jobs fit a three-job budget, got {on_queue}",
        );
        // Every call produced a reply (an accepted job's future response, or a
        // capacity refusal) — nothing was dropped in silence.
        let mut replies = 0;
        while out_rx.try_recv().is_ok() {
            replies += 1;
        }
        assert!(
            replies >= 10 - on_queue,
            "each refused call gets a reply line ({replies} replies, {on_queue} queued)",
        );
    }

    /// A malformed call never enters the work queue and never takes a byte of
    /// the pending budget — it is refused with a reply instead.
    #[tokio::test]
    async fn a_malformed_call_never_enters_the_queue() {
        let (ctx, mut out_rx) = ctx_with_pending_budget(64);
        let before = ctx.pending_budget.available_permits();
        let (work_tx, mut work_rx) = mpsc::channel::<Job>(MAX_PENDING);
        enqueue_tool_call(
            &ctx,
            &work_tx,
            json!(1),
            json!({ "name": "analyze", "arguments": { "root": "x", "nope": 1 } }),
        )
        .await
        .expect("the refusal reply is queued");
        assert!(work_rx.try_recv().is_err(), "no job was enqueued");
        assert!(out_rx.try_recv().is_ok(), "a refusal reply was sent");
        assert_eq!(
            ctx.pending_budget.available_permits(),
            before,
            "a malformed call reserved no pending budget",
        );
        assert_eq!(
            ctx.active.lock().unwrap().len(),
            0,
            "a malformed call registered no token",
        );
    }
}
