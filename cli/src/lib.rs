//! The `muundo` command line, as a library.
//!
//! `muundo` itself is [`run`]. Another binary built on the engine — one that
//! registers languages of its own, or adds a subcommand — is [`run_with`] a
//! [`Program`], and keeps every command, flag, exit code and refusal of
//! `muundo` by construction. A program may also accept a global argument of
//! its own, check every command before the engine runs, add to `info`, and
//! hide a subcommand; it names itself in every report it makes.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process;

use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use muundo_core::languages::LanguageModule;

mod bounded;
mod install;
mod memory_guard;
mod view;
use serde::{Deserialize, Serialize};
use serde_json::json;

use muundo_core::{
    analyze, AnalysisPlan, AnalysisReport, AnalyzeOptions, Language, TsStateflowStrategy,
};

/// The command line as parsed: one subcommand, or a JSON request through `--input`.
#[derive(Parser, Debug)]
#[command(name = "muundo")]
#[command(about = "Muundo code analysis CLI — tree-sitter parsing, graphs, and metrics")]
#[command(version = env!("CARGO_PKG_VERSION"))]
#[command(author = "Kionowo")]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,

    /// Verbosity level (-v for info, -vv for debug, -vvv for trace)
    #[arg(global = true, short, action = clap::ArgAction::Count)]
    verbose: u8,

    /// Read a JSON request from a file instead of using CLI flags.
    /// Use "-" for stdin.
    #[arg(global = true, long, value_name = "FILE")]
    input: Option<String>,

    /// Parse every file again instead of reading back what an earlier
    /// analysis of the same bytes produced.
    ///
    /// The report is the same either way: a file is read back only when its
    /// bytes, its name, the options and the engine build are all unchanged.
    /// The cache lives in `MUUNDO_PARSE_CACHE_DIR`, else
    /// `$XDG_CACHE_HOME/muundo/parse`, else `~/.cache/muundo/parse`.
    #[arg(global = true, long)]
    no_parse_cache: bool,
}

/// Whether `--no-parse-cache` was given, set once in `main`.
static NO_PARSE_CACHE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The parse cache this process analyses through, opened at its first
/// analysis — so a command that analyses nothing creates nothing.
static PARSE_CACHE: std::sync::OnceLock<Option<muundo_core::ParseCache>> =
    std::sync::OnceLock::new();

/// The parse cache, or `None` when it was turned off, has no private place to
/// live, or cannot be opened. A cache that cannot be opened costs time and
/// nothing else, so it is a warning and the analysis parses every file.
fn parse_cache() -> Option<&'static muundo_core::ParseCache> {
    PARSE_CACHE
        .get_or_init(|| {
            if NO_PARSE_CACHE.load(std::sync::atomic::Ordering::Relaxed) {
                return None;
            }
            let root = muundo_core::ParseCache::default_root()?;
            muundo_core::ParseCache::open(&root)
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

/// Run one analysis, through the parse cache when there is one.
fn analyze_with_cache(options: &AnalyzeOptions) -> muundo_core::error::Result<AnalysisReport> {
    let cache = parse_cache();
    memory_guard::warn_when_short(options, cache.is_some());
    let Some(cache) = cache else {
        return analyze(options);
    };
    let report = muundo_core::analyze_with_parse_cache(
        options,
        &muundo_core::CancellationToken::new(),
        Some(cache),
    );
    tracing::info!(
        "parse cache: {} files read back, {} parsed; reading took {} ms over all workers",
        cache.reused(),
        cache.parsed(),
        cache.reading().as_millis()
    );
    report
}

/// The questions `muundo` answers, one subcommand each.
#[derive(Subcommand, Debug)]
enum Commands {
    /// Run full analysis on a codebase
    Analyze(AnalyzeArgs),

    /// Get metrics for a specific entity
    Metrics(MetricsArgs),

    /// Compute the fragility score for a codebase.
    ///
    /// This is the FAST path: it reads the file dependency graph and doc
    /// coverage, and deliberately skips cyclomatic metrics. `risk_index` — the
    /// combined score that weighs complexity — therefore cannot be computed
    /// here and is absent. Run `analyze` for it.
    Fragility(FragilityArgs),

    /// List hotspots in a codebase
    Hotspots(HotspotsArgs),

    /// Show version and system information
    Info,

    /// See the code graph in a browser, level by level: units, files, entities.
    ///
    /// Serves it on 127.0.0.1 until Ctrl-C, or writes one self-contained page
    /// with `--out`. The budgets of `analyze --graph` apply.
    View(view::ViewArgs),

    /// Verify file integrity against a previously-generated AnalysisReport.
    Verify(VerifyArgs),

    /// Compare two reports: what changed, and what to look at again.
    Diff(DiffArgs),

    /// Check a report against a declared architecture: what is forbidden,
    /// and whether the code does it.
    Architecture(ArchitectureArgs),

    /// Keep an analysis between two questions.
    #[command(subcommand)]
    Snapshot(SnapshotCommand),

    /// Ask a stored snapshot one question, without reading the report.
    #[command(subcommand)]
    Query(QueryCommand),

    /// Tell an agent muundo is here: declare the MCP server where the agent
    /// reads its servers, and say what it answers in CLAUDE.md or AGENTS.md.
    /// No hook, nothing injected into a conversation.
    Install(InstallArgs),

    /// Remove exactly what `install` wrote.
    Uninstall(InstallArgs),
}

/// Arguments of `muundo install` and `muundo uninstall`.
#[derive(Parser, Debug)]
struct InstallArgs {
    /// `claude` (Claude Code: `.mcp.json` and `CLAUDE.md` in the repository)
    /// or `codex` (`config.toml` in the Codex home, `AGENTS.md` in the
    /// repository).
    #[arg(value_name = "AGENT")]
    agent: String,

    /// The repository.
    #[arg(long, default_value = ".", value_name = "DIR")]
    dir: PathBuf,

    /// Say what would change, and write nothing.
    #[arg(long)]
    dry_run: bool,
}

/// What `muundo query` can answer.
#[derive(clap::Subcommand, Debug)]
enum QueryCommand {
    /// What one declaration is, and where.
    Entity(QueryEntityArgs),
    /// Who calls it.
    Callers(QueryTraverseArgs),
    /// What it calls.
    Callees(QueryTraverseArgs),
    /// What a change to it reaches: callers, subtypes, importing files, what
    /// its files import, and the files to read again. NAME may be a file.
    Impact(QueryTraverseArgs),
    /// What a file declares, without the bodies.
    File(QueryFileArgs),
    /// Every file the snapshot read, with how many declarations each holds.
    Files(QueryFilesArgs),
    /// What the tree adds up to, and what sits at its centre.
    Summary(QuerySummaryArgs),
    /// Is the snapshot still the tree it describes?
    Freshness(QueryFreshnessArgs),
    /// Every declaration whose name holds every word given — not ranked,
    /// none left out.
    Search(QuerySearchArgs),
}

/// Which snapshot to ask. Every query names one.
#[derive(Parser, Debug, Clone)]
struct SnapshotRef {
    /// The snapshot: an id, an eight-character prefix, or a name. `@` is
    /// accepted and ignored, so `@base` and `base` are the same thing here.
    #[arg(long = "snapshot", default_value = "head", value_name = "ID_OR_NAME")]
    snapshot: String,

    /// Answer about the tree at DIR as it is now: the newest snapshot of
    /// DIR when every file still hashes the same, else a new analysis, kept.
    /// The answer says which with `refreshed`.
    #[arg(long, value_name = "DIR", conflicts_with = "snapshot")]
    current: Option<PathBuf>,

    /// Give each place in the answer the code there — read from the tree,
    /// and only from a file that still hashes as the snapshot recorded.
    #[arg(long)]
    excerpts: bool,

    /// `json` (the envelope, the default) or `text` — one line per place,
    /// the code under it, for a reader that does not want to parse JSON.
    #[arg(long, default_value = "json", value_name = "FORMAT")]
    format: String,

    /// Keep the answer within this many bytes, as written: each list is cut
    /// to the largest `--max-items` that fits, and the answer says which in
    /// `fitted_to_bytes`.
    #[arg(long, value_name = "BYTES")]
    max_bytes: Option<u64>,

    #[command(flatten)]
    store: StoreArg,
}

/// How much of an answer to compute.
#[derive(Parser, Debug, Clone)]
struct QueryBounds {
    /// How many hops to walk.
    #[arg(long, default_value_t = 1, value_name = "N")]
    depth: usize,

    /// Keep at most this many items. Every cut is declared.
    #[arg(long, value_name = "N")]
    max_items: Option<usize>,

    /// Pass over this many items first: the `next_offset` a cut declared,
    /// to read the next page.
    #[arg(long, default_value_t = 0, value_name = "N")]
    offset: usize,
}

/// Arguments of `muundo query entity`.
#[derive(Parser, Debug)]
struct QueryEntityArgs {
    /// Its qualified name, or a short name that only one declaration answers to.
    #[arg(value_name = "NAME")]
    name: String,

    #[command(flatten)]
    snapshot: SnapshotRef,
}

/// Arguments of `muundo query callers` and `callees`.
#[derive(Parser, Debug)]
struct QueryTraverseArgs {
    /// The entity to walk from.
    #[arg(value_name = "NAME")]
    name: String,

    #[command(flatten)]
    bounds: QueryBounds,

    #[command(flatten)]
    snapshot: SnapshotRef,
}

/// Arguments of `muundo query file`.
#[derive(Parser, Debug)]
struct QueryFileArgs {
    /// The file, as the report spells it — relative to the analysed root.
    #[arg(value_name = "PATH")]
    path: String,

    /// Keep at most this many declarations.
    #[arg(long, value_name = "N")]
    max_items: Option<usize>,

    /// Pass over this many declarations first: the next page of a cut list.
    #[arg(long, default_value_t = 0, value_name = "N")]
    offset: usize,

    #[command(flatten)]
    snapshot: SnapshotRef,
}

/// Arguments of `muundo query files`.
#[derive(Parser, Debug)]
struct QueryFilesArgs {
    /// Only the files whose path starts with this, e.g. `src/api/`.
    #[arg(long, default_value = "", value_name = "PREFIX")]
    under: String,

    /// Keep at most this many files.
    #[arg(long, value_name = "N")]
    max_items: Option<usize>,

    /// Pass over this many files first: the next page of a cut list.
    #[arg(long, default_value_t = 0, value_name = "N")]
    offset: usize,

    #[command(flatten)]
    snapshot: SnapshotRef,
}

/// Arguments of `muundo query summary`.
#[derive(Parser, Debug)]
struct QuerySummaryArgs {
    /// How many hubs and hotspots to name.
    #[arg(long, default_value_t = 10, value_name = "N")]
    top: usize,

    #[command(flatten)]
    snapshot: SnapshotRef,
}

/// Arguments of `muundo query search`.
#[derive(Parser, Debug)]
struct QuerySearchArgs {
    /// The words a name would hold: `load go mod`, `rank catalog`. Each must
    /// occur in the name, ignoring case, `_` and `-`.
    #[arg(value_name = "WORD", required = true, num_args = 1..)]
    words: Vec<String>,

    /// Keep at most this many declarations. The cut is declared.
    #[arg(long, value_name = "N")]
    max_items: Option<usize>,

    /// Pass over this many declarations first: the next page of a cut list.
    #[arg(long, default_value_t = 0, value_name = "N")]
    offset: usize,

    #[command(flatten)]
    snapshot: SnapshotRef,
}

/// Arguments of `muundo query freshness`.
#[derive(Parser, Debug)]
struct QueryFreshnessArgs {
    /// The tree to check the snapshot against.
    #[arg(long, default_value = ".", value_name = "DIR")]
    root: PathBuf,

    #[command(flatten)]
    snapshot: SnapshotRef,
}

/// What `muundo snapshot` can do.
#[derive(clap::Subcommand, Debug)]
enum SnapshotCommand {
    /// Analyse a tree and keep the report, or keep one already written.
    Save(SnapshotSaveArgs),
    /// What the store holds, newest analysis first.
    List(SnapshotListArgs),
    /// What is recorded about one snapshot.
    Show(SnapshotShowArgs),
    /// Point a name at a snapshot — a base is a decision, so it is named.
    Ref(SnapshotRefArgs),
    /// Keep the newest of each tree, and everything a name pins.
    Prune(SnapshotPruneArgs),
}

/// Where the store is. Absent means the one this machine uses.
#[derive(Parser, Debug, Clone)]
struct StoreArg {
    /// The snapshot store. Defaults to `MUUNDO_SNAPSHOT_DIR`, else
    /// `$XDG_CACHE_HOME/muundo/snapshots`. Never inside the analysed tree: a
    /// store under the root would be read by the next analysis.
    #[arg(long, value_name = "DIR", global = true)]
    store: Option<PathBuf>,
}

/// Arguments of `muundo snapshot save`.
#[derive(Parser, Debug)]
struct SnapshotSaveArgs {
    /// Root path of the codebase to analyse.
    #[arg(short, long, default_value = ".")]
    root: PathBuf,

    /// Keep this report instead of running an analysis (or `-` for stdin).
    #[arg(long, value_name = "FILE", conflicts_with = "languages")]
    report: Option<String>,

    /// Comma-separated list of languages to include. Empty means all.
    #[arg(short, long, default_value = "")]
    languages: String,

    /// A word for a person reading the list.
    #[arg(long, value_name = "TEXT")]
    label: Option<String>,

    /// The source revision this tree was at — a commit, a tag, a build number.
    /// Recorded as context; the identity is the snapshot id.
    #[arg(long, value_name = "REV")]
    revision: Option<String>,

    /// Also point this name at the snapshot.
    #[arg(long = "ref", value_name = "NAME")]
    ref_name: Option<String>,

    #[command(flatten)]
    store: StoreArg,
}

/// Arguments of `muundo snapshot list`.
#[derive(Parser, Debug)]
struct SnapshotListArgs {
    #[command(flatten)]
    store: StoreArg,
}

/// Arguments of `muundo snapshot show`.
#[derive(Parser, Debug)]
struct SnapshotShowArgs {
    /// A snapshot id, a prefix of one, or a name.
    #[arg(value_name = "ID_OR_NAME")]
    reference: String,

    #[command(flatten)]
    store: StoreArg,
}

/// Arguments of `muundo snapshot ref`.
#[derive(Parser, Debug)]
struct SnapshotRefArgs {
    /// The name to set.
    #[arg(value_name = "NAME")]
    name: String,

    /// The snapshot it points at.
    #[arg(value_name = "ID_OR_NAME")]
    reference: String,

    #[command(flatten)]
    store: StoreArg,
}

/// Arguments of `muundo snapshot prune`.
#[derive(Parser, Debug)]
struct SnapshotPruneArgs {
    /// How many snapshots of each tree to keep.
    #[arg(long, default_value_t = 5, value_name = "N")]
    keep: usize,

    /// Also drop anything older than this many days.
    #[arg(long, value_name = "DAYS")]
    max_age_days: Option<u64>,

    #[command(flatten)]
    store: StoreArg,
}

/// Arguments of `muundo architecture`.
#[derive(Parser, Debug)]
struct ArchitectureArgs {
    /// The report: a file, `-` for stdin, or `@<id-or-name>` for one the
    /// snapshot store holds. Analysed with `--boundary-contracts` when the
    /// declaration maps tables or routes.
    #[arg(long, value_name = "FILE_OR_@REF")]
    report: String,

    /// The declaration: TOML, JSON or JSON5, YAML, Structurizr DSL (`.dsl`),
    /// C4-PlantUML (`.puml`), Mermaid C4 (`.mmd`), or a Markdown document
    /// whose C4 diagrams declare it.
    #[arg(long, value_name = "FILE")]
    declared: String,

    /// The declaration's language, when its extension does not say: `toml`,
    /// `json`, `yaml`, `structurizr`, `plantuml`, `mermaid`, `markdown`.
    #[arg(long, value_name = "FORMAT")]
    format: Option<String>,

    /// List at most this many pieces of evidence per rule (default 20). The
    /// total is always given.
    #[arg(long, value_name = "N")]
    max_items: Option<usize>,

    /// Also draw the declared architecture beside the observed one, into
    /// this file: Mermaid C4 (`.mmd`), C4-PlantUML (`.puml`), Structurizr
    /// DSL (`.dsl`), or a Markdown document holding the Mermaid one (`.md`).
    /// The drawing reads back as the declaration.
    #[arg(long, value_name = "FILE")]
    draw: Option<PathBuf>,

    #[command(flatten)]
    store: StoreArg,
}

/// Arguments of `muundo diff`.
#[derive(Parser, Debug)]
struct DiffArgs {
    /// The earlier report: a file, `-` for stdin, or `@<id-or-name>` for one
    /// the snapshot store holds.
    #[arg(long, value_name = "FILE_OR_@REF")]
    before: String,

    /// The later report, in the same three shapes. With `--before -` too,
    /// standard input holds both reports, the earlier one first.
    #[arg(long, value_name = "FILE_OR_@REF")]
    after: String,

    /// How far back up the call graph to walk from a changed entity. `0` is
    /// the changed entities themselves; the default is one hop, which answers
    /// "who calls this".
    #[arg(long, default_value_t = 1, value_name = "N")]
    depth: usize,

    /// Keep at most this many items in each list. Every cut is declared.
    #[arg(long, value_name = "N")]
    max_items: Option<usize>,

    /// Keep the answer within this many bytes, as written: each list is cut
    /// to the largest `--max-items` that fits, and the answer says which in
    /// `fitted_to_bytes`.
    #[arg(long, value_name = "BYTES")]
    max_bytes: Option<u64>,

    /// An architecture declaration: the diff then also says which edges the
    /// change adds and takes away between its elements, and which verdicts
    /// it moves. Any format `muundo architecture` reads.
    #[arg(long, value_name = "FILE")]
    declared: Option<String>,

    /// The declaration's language, when its extension does not say.
    #[arg(long, value_name = "FORMAT", requires = "declared")]
    format: Option<String>,

    #[command(flatten)]
    store: StoreArg,
}

/// Arguments of `muundo verify`.
#[derive(Parser, Debug)]
struct VerifyArgs {
    /// Path to a previously-generated AnalysisReport JSON (or `-` for stdin).
    #[arg(long, value_name = "FILE")]
    report: String,

    /// Verification root: every file the report references must resolve
    /// INSIDE this directory, or it is reported as an error instead of being
    /// hashed. The report names the files to hash — an untrusted input —
    /// so without a boundary a crafted report turns `verify` into a hash
    /// oracle over anything readable. Defaults to the current directory.
    #[arg(long, value_name = "DIR", default_value = ".")]
    root: PathBuf,

    /// Containment boundary for reproducing a report that was produced with a
    /// boundary WIDER than its root (an HTTP-style report, where
    /// `containment_root_supplied` is true). The report never stores that
    /// absolute path, so it is re-supplied here: `--root` must be beneath it,
    /// and the re-analysis confines to it. Required for such a report; ignored
    /// for one whose boundary was its own root.
    #[arg(long, value_name = "DIR")]
    workspace_base: Option<PathBuf>,
}

/// Arguments of `muundo analyze`.
#[derive(Parser, Debug)]
struct AnalyzeArgs {
    /// Root path of the codebase to analyze
    #[arg(short, long, default_value = ".")]
    root: PathBuf,

    /// Comma-separated list of languages to include (py,js,ts,rs). Empty means all.
    #[arg(short, long, default_value = "")]
    languages: String,

    /// Output format: `json` or `pretty` (default, pretty-printed JSON), or
    /// `compact` / `compact-json` (single-line JSON). Any other value errors.
    #[arg(short, long, default_value = "json")]
    output: String,

    /// Emit a graph together with the complete report it projects.
    ///
    /// The graph is renderer-neutral; the report beside it retains the metrics,
    /// hotspots, reachability and per-entity evidence an inspector needs.
    /// Cannot be combined with --fields, which deliberately omits report
    /// families.
    #[arg(long, conflicts_with = "fields")]
    graph: bool,

    /// TypeScript state-flow extraction strategy: `evidence` (default, precise)
    /// or `inversion` (heuristic, surfaces broader findings in the advisory
    /// channel). Overrides `MUUNDO_TS_STATEFLOW_STRATEGY`.
    #[arg(long, value_name = "STRATEGY")]
    ts_stateflow_strategy: Option<String>,

    /// Ask a LANGUAGE SERVER about the calls this analysis cannot place —
    /// `--lsp rust-analyzer`, `--lsp clangd`.
    ///
    /// Off by default, because it needs what muundo otherwise does not: a
    /// project the server can open. It also CHANGES THE SNAPSHOT ID, through
    /// the server's identity in `analyzer_provenance.resolvers` — two runs
    /// under different toolchains are two different analyses. A report made
    /// this way cannot be replayed by `verify` on a machine without the same
    /// server, and the verdict says so rather than comparing against a weaker
    /// analysis.
    #[arg(long, value_name = "COMMAND")]
    lsp: Option<String>,

    /// How many calls the language server may be asked about. Default 2000.
    #[arg(long, value_name = "N", requires = "lsp")]
    lsp_budget: Option<usize>,

    /// How long to wait for the server to open the project, in seconds.
    /// Default 180.
    ///
    /// A server reads a build, and on a real project that can take minutes:
    /// OmniSharp restores NuGet packages before it answers anything, and the
    /// Kotlin server resolves a Gradle model. Three minutes is enough for
    /// rust-analyzer, clangd, gopls and pyright and is not enough for those
    /// two, which then look like servers that do not work.
    ///
    /// One deadline for the whole start: the answer to `initialize` and the
    /// wait for the server to go quiet once it has the project. A server
    /// still busy when it runs out is recorded as `unavailable` in the
    /// report's resolvers, and the analysis goes on without it.
    #[arg(long, value_name = "SECONDS", requires = "lsp")]
    lsp_start_timeout: Option<u64>,

    /// Bind `x.m()` to the only declaration named `m` in the tree.
    ///
    /// Where muundo cannot prove what a receiver holds, a call on it has no
    /// evidence of where it lands and stays `undetermined`. Where the tree
    /// declares that name EXACTLY ONCE there is nothing to choose between: on
    /// gson, 2 438 of the 11 314 calls that reach a declaration of the tree
    /// name something declared once, and the single candidate is the right
    /// target in 2 437 of them.
    ///
    /// Off by default, because it is a different KIND of answer. Every other
    /// `in_tree` edge is proved by evidence the source writes; this one is
    /// proved by the absence of an alternative, which a file added tomorrow
    /// can remove. The report's configuration records it, and the snapshot id
    /// changes with it.
    #[arg(long)]
    bind_unique_names: bool,

    /// Read the types the libraries of this Python environment declare — a
    /// virtualenv's root, `--python-env .venv`.
    ///
    /// `session.info.get(…)` where `session` is SQLAlchemy's `AsyncSession`
    /// stays open without it: whether `info` is a `dict` or holds the
    /// project's own object is written in SQLAlchemy, not in the project.
    /// Off by default, because it reads outside the analysed tree. The
    /// libraries read, with their versions, are recorded in
    /// `analyzer_provenance.resolvers`, and the snapshot id changes with
    /// them.
    #[arg(long, value_name = "DIR")]
    python_env: Option<PathBuf>,

    /// Read what the JavaScript platform declares from a TypeScript install's
    /// `lib` directory — `--typescript-lib node_modules/typescript/lib`.
    ///
    /// `response.headers.get(…)` where `response: Response` stays open
    /// without it: that `headers` is a `Headers` is written in `lib.dom.d.ts`,
    /// not in the project. Off by default and recorded like `--python-env`.
    #[arg(long, value_name = "DIR")]
    typescript_lib: Option<PathBuf>,

    /// Exit with a distinct code (4) when the analysis is incomplete — a file
    /// was skipped (too large, unreadable, outside the tree) or a file failed
    /// to parse. The report is still written to stdout. Off by default so the
    /// exit code is unchanged for everyone who does not ask; on, it lets a CI
    /// gate refuse a report that silently left code out.
    #[arg(long)]
    fail_on_incomplete: bool,

    /// Analyse even when nothing the last report of this tree was made from
    /// has moved. By default that report is served again, with the time it is
    /// served at: the same build, the same options, every file of the tree
    /// byte for byte, every configuration it read and every place it looked
    /// for one. Never served again with a language server, a Python
    /// environment or a TypeScript library, which read outside the tree, nor
    /// with `--no-parse-cache`, since the parse cache is where it is kept.
    #[arg(long)]
    no_report_reuse: bool,

    /// Also report the contracts each file names with the world outside it —
    /// HTTP routes (`http_route`) and database tables (`database_table`), in
    /// `boundary_contracts`. Off by default: most callers never read them, and
    /// a fact family nobody reads is payload everyone pays for. Asked for, it
    /// costs no extra pass; the tree is already being walked.
    ///
    /// A route is only reported when the call or annotation around the literal
    /// names an HTTP method, a table only from upper-case SQL, an `@Entity` or
    /// `@Table` declaration, or a name that says it is one — so nothing here
    /// is a guess. See "Boundary contracts" in docs/REFERENCE.md.
    #[arg(long)]
    boundary_contracts: bool,

    /// Answer with a VIEW of the report instead of the whole thing: a
    /// comma-separated list of field families (`entities`, `entity_bodies`,
    /// `dependencies`, `calls`, `metrics`, `scores`, `reachability`,
    /// `state_flow`, `contracts`, `manifest`, `metadata`).
    ///
    /// A view names the snapshot it was cut from, the families it carries and
    /// the ones it does not, so an absent field is never mistaken for an empty
    /// answer. What the analysis could not do — the skipped files and the
    /// partial stages — rides in every view whatever was selected.
    ///
    /// A full analysis of muundo's own `core/` is 10.1 MB; `--fields entities`
    /// is a fraction of that.
    #[arg(long, value_name = "FAMILIES")]
    fields: Option<String>,

    /// With `--fields`: keep at most this many items in each collection. Every
    /// cut is declared in the view, with what it kept and what there was.
    #[arg(long, value_name = "N")]
    max_items: Option<usize>,

    /// With `--fields`: keep the view within this many bytes, as written —
    /// each collection cut to the largest `--max-items` that fits, and the
    /// view says which in `fitted_to_bytes`.
    #[arg(long, value_name = "BYTES")]
    max_bytes: Option<u64>,
}

/// Accepted values for `--output`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutputFormat {
    Json,
    Compact,
}

impl OutputFormat {
    /// The form an answer written this way is kept under.
    fn name(self) -> &'static str {
        match self {
            OutputFormat::Json => "json",
            OutputFormat::Compact => "compact",
        }
    }
}

/// Read `--output`, ignoring case. An unknown value is an error, never a quiet
/// fall back to pretty JSON.
fn parse_output_format(s: &str) -> Result<OutputFormat, String> {
    match s.to_ascii_lowercase().as_str() {
        "json" | "pretty" => Ok(OutputFormat::Json),
        "compact" | "compact-json" => Ok(OutputFormat::Compact),
        other => Err(format!(
            "unsupported --output value '{}'. Expected one of: json, compact",
            other
        )),
    }
}

/// Serialize `value` DIRECTLY to a locked, buffered stdout, then a trailing
/// newline — never materializing the whole document as a `String` first.
///
/// A large `AnalysisReport` can be tens of megabytes serialized; buffering that
/// into a `String` before printing doubled peak memory and defeated the very
/// bounds the analyzer enforces on report size. `serde_json::to_writer{,_pretty}`
/// streams the same bytes with only the writer's fixed buffer resident.
///
/// The report itself is already in memory and bounded by the analysis limits;
/// this only removes the SECOND full copy. Both JSON forms stream, so there is
/// no unbounded-format caveat to document.
fn emit_response<T: Serialize>(value: &T, format: OutputFormat) -> std::io::Result<()> {
    let stdout = std::io::stdout();
    // A report runs to tens of megabytes: in 8 KiB pieces, that is tens of
    // thousands of writes.
    let out = std::io::BufWriter::with_capacity(1 << 20, stdout.lock());
    write_response(out, value, format)
}

/// The streaming core, generic over the writer so it can be tested against an
/// instrumented sink. `serde_json::to_writer*` emits the document incrementally,
/// so no full encoded copy is ever built.
fn write_response<W: std::io::Write, T: Serialize>(
    mut out: W,
    value: &T,
    format: OutputFormat,
) -> std::io::Result<()> {
    match format {
        OutputFormat::Json => serde_json::to_writer_pretty(&mut out, value)?,
        OutputFormat::Compact => serde_json::to_writer(&mut out, value)?,
    }
    out.write_all(b"\n")?;
    out.flush()
}

/// Arguments of `muundo metrics`.
#[derive(Parser, Debug)]
struct MetricsArgs {
    /// Root path of the codebase
    #[arg(short, long, default_value = ".")]
    root: PathBuf,

    /// Entity name to get metrics for
    #[arg(short, long)]
    entity: String,
}

/// Arguments of `muundo fragility`.
#[derive(Parser, Debug)]
struct FragilityArgs {
    /// Root path of the codebase
    #[arg(short, long, default_value = ".")]
    root: PathBuf,
}

/// Arguments of `muundo hotspots`.
#[derive(Parser, Debug)]
struct HotspotsArgs {
    /// Root path of the codebase
    #[arg(short, long, default_value = ".")]
    root: PathBuf,

    /// Number of top hotspots to return
    #[arg(short = 'n', long, default_value = "10")]
    top_n: usize,
}

// ---------------------------------------------------------------------------
// JSON-in request schema (structured input via stdin or --input file)
// ---------------------------------------------------------------------------

/// Structured JSON request that can be passed via stdin or --input file.
/// Supports all subcommand operations in a single schema.
///
/// A field this schema does not know is a REFUSAL. Without
/// `deny_unknown_fields`, `{"command":"analyze","languages_":["rust"]}` parsed,
/// the typo was dropped, and the analysis ran over every language — a different
/// job from the one asked for, reported as a success. The caller had no way to
/// learn their setting never arrived.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct JsonRequest {
    /// The subcommand to run: "analyze", "metrics", "fragility", "hotspots", "info"
    command: String,
    /// Root path of the codebase (default: ".")
    #[serde(default = "default_root")]
    root: String,
    /// Languages to filter (default: all)
    #[serde(default)]
    languages: Vec<String>,
    /// Entity name (required for "metrics" command)
    #[serde(default)]
    entity: String,
    /// Number of top hotspots (default: 10)
    #[serde(default = "default_top_n")]
    top_n: usize,
    /// Whether to include call graph (default: true)
    #[serde(default = "default_true")]
    include_call_graph: bool,
    /// Whether to include doc coverage (default: true)
    #[serde(default = "default_true")]
    include_doc_coverage: bool,
    /// TypeScript state-flow strategy: "evidence" (default) or "inversion".
    #[serde(default)]
    ts_stateflow_strategy: Option<String>,
    /// Whether to report boundary contracts (default: false).
    #[serde(default)]
    boundary_contracts: bool,
}

/// Parse the TS state-flow strategy, rejecting unknown values (delegates to the
/// shared core parser) instead of silently coercing a typo to `Evidence`.
fn parse_ts_strategy(s: Option<&str>) -> Result<TsStateflowStrategy, String> {
    TsStateflowStrategy::parse_opt(s)
}

/// Which state-flow strategy a run uses, from the three places that can name
/// one. In order: the value the caller supplied for THIS run (the
/// `--ts-stateflow-strategy` flag, or the JSON request's field), then
/// `MUUNDO_TS_STATEFLOW_STRATEGY`, then `Evidence`.
///
/// ONE helper for both entry points, because they disagreed. The flag path read
/// the environment variable; the JSON path did not, so a request that simply
/// left the field out ran under `Evidence` on a machine configured for
/// `inversion` — the operator's setting silently reversed by the choice of
/// interface, with the report's own configuration block agreeing with the run
/// and nothing pointing at the cause.
///
/// A supplied value that is empty or blank counts as NOT supplied: `--flag ""`
/// and an absent flag then mean the same thing, which is what a reader expects
/// and what `TsStateflowStrategy::parse_opt` already does with an empty string.
///
/// FAIL-CLOSED on the environment: a present-but-invalid
/// `MUUNDO_TS_STATEFLOW_STRATEGY` is an error, never a quiet fall back to the
/// default — an operator who misspells their setting must be told, not served a
/// different analysis. (It is only read when the caller supplied nothing, so a
/// run that names its own strategy is unaffected by a typo in the environment.)
fn resolve_ts_strategy(explicit: Option<&str>) -> Result<TsStateflowStrategy, Failure> {
    match explicit.map(str::trim).filter(|v| !v.is_empty()) {
        // The caller wrote it: their request is wrong.
        Some(v) => {
            parse_ts_strategy(Some(v)).map_err(|e| Failure::refused(Refusal::InvalidRequest, e))
        }
        // The machine is set wrong: nobody's request is at fault, and every
        // run on this machine will hit it.
        None => parse_ts_strategy(
            std::env::var("MUUNDO_TS_STATEFLOW_STRATEGY")
                .ok()
                .as_deref(),
        )
        .map_err(configuration_refused),
    }
}

/// The log level each `-v` rung selects. A published contract — `-v` is
/// documented as info, `-vv` as debug — and a rung that falls through to the
/// catch-all turns a request for one line into a firehose of traces. Extracted
/// from `main`, which no test can call.
fn tracing_level(verbose: u8) -> &'static str {
    match verbose {
        0 => "warn",
        1 => "info",
        2 => "debug",
        _ => "trace",
    }
}

/// Serde default for `root`: the current directory.
fn default_root() -> String {
    ".".to_string()
}
/// Serde default for `top_n`: the ten highest-scoring hotspots.
fn default_top_n() -> usize {
    10
}
/// Serde default for the `include_*` switches: on unless the request turns it off.
fn default_true() -> bool {
    true
}

/// Standard JSON output envelope.
#[derive(Debug, Serialize)]
struct JsonResponse<T: Serialize> {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<T>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    /// The stable code beside the sentence, on every failure. `None` only on a
    /// SUCCESS envelope, where there is nothing to name.
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<&'static str>,
}

impl<T: Serialize> JsonResponse<T> {
    /// The envelope of a command that answered: `ok` and the data, with no
    /// error and no code.
    fn success(data: T) -> Self {
        Self {
            ok: true,
            data: Some(data),
            error: None,
            reason: None,
        }
    }
}

/// What a failure MEANS to whoever ran the command — and so, which exit code
/// they get.
///
/// Every failure used to exit `1`: "the tree changed since this report" and "I
/// could not read the report" left the same trace. A CI gate reading that has
/// to tell a real verdict from a broken check, and the only thing that told
/// them apart was an English sentence on stderr. These three do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    /// The command ran and the answer is NO — the tree changed, the entity is
    /// not there. A gate fails the build on this one.
    No,
    /// The command was asked for something it cannot do: a root that does not
    /// resolve, a field that is not a field, a limit set to nonsense. Nothing
    /// is wrong with the code under analysis; the invocation has to change.
    AskedWrongly,
    /// The command could not reach an answer at all. Nothing is proven either
    /// way — a gate must not read this as "unchanged".
    CouldNotAnswer,
    /// A program built on `muundo` refused the command with an exit code of
    /// its choosing — see [`Refused`].
    Chosen(i32),
}

impl Outcome {
    /// The process exit code. `2` matches what `clap` already answers for a
    /// misused command line, so "you asked wrongly" is one number whether the
    /// argument parser or this program noticed.
    const fn exit_code(self) -> i32 {
        match self {
            Self::No => 1,
            Self::AskedWrongly => 2,
            Self::CouldNotAnswer => 3,
            Self::Chosen(code) => code,
        }
    }
}

/// Every refusal this command line answers, as the stable code beside its
/// sentence — the same shape the HTTP surface answers, because a caller
/// driving muundo both ways must not learn two names for one refusal.
///
/// A code is never re-spelled once published; the prose may be reworded freely.
/// Codes for a failure that came from the ENGINE are not here: they come from
/// [`muundo_core::Error::code`], so the two front-ends cannot disagree about
/// them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refusal {
    /// The request — flags or JSON — asked for something that is not a thing.
    InvalidRequest,
    /// A subcommand is required and none was given.
    MissingSubcommand,
    /// The root does not resolve.
    InvalidRoot,
    /// A named input file cannot be read as one (a FIFO, a device, a symlink).
    InvalidInput,
    /// The JSON request is larger than `MUUNDO_MAX_INPUT_BYTES`.
    RequestTooLarge,
    /// The report is not a report: malformed JSON, a schema this build does
    /// not know, or claims its own manifest does not cover.
    InvalidReport,
    /// The report document is larger than `MUUNDO_MAX_REPORT_BYTES`.
    ReportTooLarge,
    /// A `MUUNDO_*` value is not a value.
    InvalidConfiguration,
    /// Verifying this report would cost more than the configured ceilings
    /// allow — file count or total bytes.
    VerificationWorkloadTooLarge,
    /// The named entity is not in the report.
    EntityNotFound,
    /// Several declarations answer to the name; the sentence names them.
    EntityAmbiguous,
    /// The architecture declaration cannot be read, or says two things.
    InvalidDeclaration,
    /// The declaration cannot be drawn in the language asked so that the
    /// drawing reads back as the same declaration.
    NotDrawable,
    /// The answer could not be written out (a closed pipe, a full disk).
    OutputFailed,
    /// Even with every list emptied, the answer is larger than `--max-bytes`.
    AnswerTooLarge,
}

/// The published code of each [`Refusal`], in the order the variants are
/// declared: a variant's discriminant is its index here. The length follows the
/// last variant, so a variant inserted before it without a line here stops the
/// build; one appended after it must extend the length as well.
const REFUSAL_CODES: [&str; Refusal::AnswerTooLarge as usize + 1] = [
    "invalid_request",                 // InvalidRequest
    "missing_subcommand",              // MissingSubcommand
    "invalid_root",                    // InvalidRoot
    "invalid_input",                   // InvalidInput
    "request_too_large",               // RequestTooLarge
    "invalid_report",                  // InvalidReport
    "report_too_large",                // ReportTooLarge
    "invalid_configuration",           // InvalidConfiguration
    "verification_workload_too_large", // VerificationWorkloadTooLarge
    "entity_not_found",                // EntityNotFound
    "entity_ambiguous",                // EntityAmbiguous
    "invalid_declaration",             // InvalidDeclaration
    "not_drawable",                    // NotDrawable
    "output_failed",                   // OutputFailed
    "answer_too_large",                // AnswerTooLarge
];

impl Refusal {
    /// The stable machine code printed beside the sentence, read from
    /// [`REFUSAL_CODES`].
    const fn code(self) -> &'static str {
        REFUSAL_CODES[self as usize]
    }

    /// What this refusal means to the caller, and so which exit code it gets.
    const fn outcome(self) -> Outcome {
        match self {
            // Two real verdicts: the command worked and the answer is no.
            Self::EntityNotFound => Outcome::No,
            // Everything else here is the invocation, not the code under it.
            Self::InvalidRequest
            | Self::MissingSubcommand
            | Self::InvalidRoot
            | Self::InvalidInput
            | Self::RequestTooLarge
            | Self::InvalidReport
            | Self::ReportTooLarge
            | Self::InvalidConfiguration
            | Self::VerificationWorkloadTooLarge
            | Self::InvalidDeclaration
            | Self::NotDrawable
            | Self::EntityAmbiguous
            | Self::AnswerTooLarge => Outcome::AskedWrongly,
            // The answer existed and never reached the caller.
            Self::OutputFailed => Outcome::CouldNotAnswer,
        }
    }

    /// Every code there is, for the guard that checks each one is published.
    /// The match is exhaustive on purpose: a variant added without a line in
    /// the list stops the build. Test-only — nothing at runtime enumerates it.
    #[cfg(test)]
    fn all() -> &'static [Refusal] {
        /// Never called. Its exhaustive match is what stops the build when a
        /// variant is added without a line in the list below.
        fn _every_variant_is_listed_below(r: Refusal) {
            match r {
                Refusal::InvalidRequest
                | Refusal::MissingSubcommand
                | Refusal::InvalidRoot
                | Refusal::InvalidInput
                | Refusal::RequestTooLarge
                | Refusal::InvalidReport
                | Refusal::ReportTooLarge
                | Refusal::InvalidConfiguration
                | Refusal::VerificationWorkloadTooLarge
                | Refusal::EntityNotFound
                | Refusal::EntityAmbiguous
                | Refusal::InvalidDeclaration
                | Refusal::NotDrawable
                | Refusal::OutputFailed
                | Refusal::AnswerTooLarge => (),
            }
        }
        &[
            Refusal::InvalidRequest,
            Refusal::MissingSubcommand,
            Refusal::InvalidRoot,
            Refusal::InvalidInput,
            Refusal::RequestTooLarge,
            Refusal::InvalidReport,
            Refusal::ReportTooLarge,
            Refusal::InvalidConfiguration,
            Refusal::VerificationWorkloadTooLarge,
            Refusal::EntityNotFound,
            Refusal::EntityAmbiguous,
            Refusal::InvalidDeclaration,
            Refusal::NotDrawable,
            Refusal::OutputFailed,
            Refusal::AnswerTooLarge,
        ]
    }
}

/// A refusal on its way out: what to print, what to name it, and what to exit
/// with. There is no constructor that leaves the code out.
#[derive(Debug)]
struct Failure {
    reason: &'static str,
    outcome: Outcome,
    message: String,
}

impl Failure {
    /// A refusal this command line decided.
    fn refused(refusal: Refusal, message: impl Into<String>) -> Self {
        Self {
            reason: refusal.code(),
            outcome: refusal.outcome(),
            message: message.into(),
        }
    }

    /// A failure the ENGINE returned. The code is the engine's own, so the
    /// same failure is called the same thing here and over HTTP; what belongs
    /// to this surface is only what it means for the caller's exit code.
    fn engine(error: &muundo_core::Error) -> Self {
        use muundo_core::Error;
        let outcome = match error {
            // The invocation: too big a tree for the limits in force, a
            // language that is not one, a root that is not inside the boundary.
            Error::LimitExceeded { .. }
            | Error::UnknownLanguageFilter(..)
            | Error::RootOutsideContainment => Outcome::AskedWrongly,
            // Everything else means muundo could not answer.
            _ => Outcome::CouldNotAnswer,
        };
        Self {
            reason: error.code(),
            outcome,
            message: error.to_string(),
        }
    }
}

impl From<muundo_core::Error> for Failure {
    /// An engine error keeps the engine's own code; see [`Failure::engine`].
    fn from(error: muundo_core::Error) -> Self {
        Failure::engine(&error)
    }
}

impl From<std::io::Error> for Failure {
    /// An I/O error at this layer is the answer failing to reach the caller,
    /// so it is `output_failed`.
    fn from(error: std::io::Error) -> Self {
        Failure::refused(Refusal::OutputFailed, error.to_string())
    }
}

/// A `MUUNDO_*` value that is not a value. One place, so every setting refuses
/// the same way.
fn configuration_refused(message: String) -> Failure {
    Failure::refused(Refusal::InvalidConfiguration, message)
}

/// The languages a `--languages` value names: none for an empty value, which
/// means every one.
///
/// Unrecognized language tokens are not silently ignored: the engine
/// validates each token against the known alias/extension set and returns
/// `Error::UnknownLanguageFilter` before the walk, so a typo surfaces as a
/// structured error instead of an empty report.
fn language_list(languages: &str) -> Vec<String> {
    if languages.is_empty() {
        Vec::new()
    } else {
        languages.split(',').map(|s| s.trim().to_string()).collect()
    }
}

/// Validate and canonicalize a root path to prevent path traversal attacks.
fn validate_root_path(root: &Path) -> Result<PathBuf, String> {
    let canonical = root
        .canonicalize()
        .map_err(|e| format!("Cannot resolve root path '{}': {}", root.display(), e))?;
    Ok(canonical)
}

/// A binary built on the `muundo` command line: its name and version, the
/// languages it registers, the subcommands it adds, and what it runs around
/// `muundo`'s own.
///
/// Every method adds to `muundo`; none takes anything away but
/// [`Program::hide`]. A program that calls none of them but [`Program::new`]
/// answers every command exactly as `muundo` does, and names itself in
/// `info` and in every report it makes.
#[non_exhaustive]
pub struct Program {
    name: &'static str,
    version: &'static str,
    languages: Vec<Box<dyn LanguageModule>>,
    commands: Vec<ExtraCommand>,
    global_args: Vec<clap::Arg>,
    before_run: Option<BeforeRun>,
    info: Option<InfoFields>,
    hidden: Vec<&'static str>,
    /// Whether reports name the program: every program but `muundo` itself.
    named_in_reports: bool,
}

/// A subcommand a [`Program`] adds, and what runs it. It returns the process's
/// exit code.
struct ExtraCommand {
    command: clap::Command,
    run: fn(&clap::ArgMatches) -> i32,
}

/// The check a [`Program`] runs before the engine — see
/// [`Program::before_run`].
pub type BeforeRun = fn(&mut Invocation<'_>) -> Result<(), Refused>;

/// What a [`Program`] adds to `info`'s answer — see [`Program::info`].
pub type InfoFields = fn(&clap::ArgMatches) -> serde_json::Map<String, serde_json::Value>;

impl Program {
    /// A program named `name`, at `version`, with nothing added yet.
    pub fn new(name: &'static str, version: &'static str) -> Self {
        Self {
            name,
            version,
            languages: Vec::new(),
            commands: Vec::new(),
            global_args: Vec::new(),
            before_run: None,
            info: None,
            hidden: Vec::new(),
            named_in_reports: true,
        }
    }

    /// Read one more language, defined by `module`.
    pub fn language(mut self, module: Box<dyn LanguageModule>) -> Self {
        self.languages.push(module);
        self
    }

    /// Add a subcommand beside `muundo`'s own. `run` receives its matches and
    /// returns the exit code.
    pub fn command(mut self, command: clap::Command, run: fn(&clap::ArgMatches) -> i32) -> Self {
        self.commands.push(ExtraCommand { command, run });
        self
    }

    /// Accept `arg` on every command — `muundo`'s and the program's own —
    /// as `-v` and `--input` are: `--licence <PATH>`.
    ///
    /// Its value reaches the program through the matches: an added command's
    /// `run`, a [`Program::before_run`] check (`Invocation::matches`) and a
    /// [`Program::info`] function read it by its id. The id must not be one
    /// of `muundo`'s own arguments.
    pub fn global_arg(mut self, arg: clap::Arg) -> Self {
        self.global_args.push(arg.global(true));
        self
    }

    /// Run `check` before every command, once the languages are registered
    /// and the command line is read, and before the engine reads anything.
    ///
    /// THIS is where a program looks at the tree it is about to analyse — a
    /// licence gate counting the files of a paid language. Called before
    /// `run_with`, `muundo_core::list_source_files` or an analysis reads the
    /// list of languages while none is registered, which fixes it empty: the
    /// gate sees none of the program's files, and `run_with` then refuses to
    /// start (`invalid_configuration`, naming this method).
    ///
    /// `check` sees the subcommand, the tree and the languages it names
    /// ([`Invocation`]) — a JSON request through `--input` included — and
    /// may record a detail every report of the run carries
    /// ([`Invocation::record`]). An `Err` stops the command before anything
    /// is read or written: the [`Refused`] is printed in `muundo`'s refusal
    /// envelope on stderr, and the process leaves with its exit code.
    pub fn before_run(mut self, check: BeforeRun) -> Self {
        self.before_run = Some(check);
        self
    }

    /// Add what `fields` answers to `info`'s `data`: `data.licence`. It is
    /// given the whole command line, so it reads the program's global
    /// arguments. A key `muundo` writes itself is kept as `muundo` wrote it.
    pub fn info(mut self, fields: InfoFields) -> Self {
        self.info = Some(fields);
        self
    }

    /// Take `muundo`'s subcommand `subcommand` out of this program: left out
    /// of `--help`, and refused as `clap` refuses a subcommand that does not
    /// exist (exit 2). A name that is no subcommand is ignored.
    pub fn hide(mut self, subcommand: &'static str) -> Self {
        self.hidden.push(subcommand);
        self
    }
}

/// A command about to run, as a [`Program::before_run`] check sees it: the
/// command line is read and the languages registered, and the engine has read
/// nothing.
#[non_exhaustive]
pub struct Invocation<'a> {
    /// The subcommand, its words joined by a space — `analyze`, `snapshot
    /// save`, `query callers`, or one the program added; for a JSON request
    /// through `--input`, the request's `command`.
    pub command: String,
    /// The tree the command reads, as written: `--root`, `--current`, or the
    /// request's `root`. `None` for a command that takes neither.
    pub root: Option<PathBuf>,
    /// The languages `--languages` or the request names; empty means every
    /// one.
    pub languages: Vec<String>,
    /// Whether the command came as a JSON request through `--input`.
    pub from_input: bool,
    /// The whole command line, where the program's global arguments are read.
    pub matches: &'a clap::ArgMatches,
    /// The subcommand's own arguments — `--report` of `verify` — or the whole
    /// command line for a JSON request.
    pub arguments: &'a clap::ArgMatches,
    /// What the check asked every report to carry.
    recorded: BTreeMap<String, String>,
}

impl Invocation<'_> {
    /// Record `value` under `key` in every report this run makes, in
    /// `analyzer_provenance.program.details`: the licensed application. It
    /// is not an input of the analysis, and not in the snapshot id.
    pub fn record(&mut self, key: impl Into<String>, value: impl Into<String>) {
        self.recorded.insert(key.into(), value.into());
    }
}

/// Why a [`Program::before_run`] check stopped a command. It is printed as
/// every refusal of `muundo` is, `{"ok": false, "error": message, "reason":
/// reason}` on stderr, and the process leaves with `exit_code`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Refused {
    /// The stable code a caller compares: `licence_missing`.
    pub reason: &'static str,
    /// The sentence for a person.
    pub message: String,
    /// The exit code: `2`, "fix the call", unless set otherwise.
    pub exit_code: i32,
}

impl Refused {
    /// A refusal coded `reason`, saying `message`, leaving with `2` — what
    /// `muundo` answers for a call to fix, not for code that fails.
    pub fn new(reason: &'static str, message: impl Into<String>) -> Self {
        Self {
            reason,
            message: message.into(),
            exit_code: Outcome::AskedWrongly.exit_code(),
        }
    }

    /// The same refusal, leaving with `exit_code`. `0` is not a refusal's
    /// and is read as `2`.
    #[must_use]
    pub fn with_exit_code(mut self, exit_code: i32) -> Self {
        self.exit_code = if exit_code == 0 {
            Outcome::AskedWrongly.exit_code()
        } else {
            exit_code
        };
        self
    }
}

impl Failure {
    /// A refusal a program's [`Program::before_run`] check decided, with its
    /// own code and exit code.
    fn of_program(refused: Refused) -> Self {
        Self {
            reason: refused.reason,
            outcome: Outcome::Chosen(refused.exit_code),
            message: refused.message,
        }
    }
}

/// The program that is running: what `info` names and adds, what runs before
/// the engine, and the command line it was given.
struct Running {
    name: &'static str,
    version: &'static str,
    before_run: Option<BeforeRun>,
    info: Option<InfoFields>,
    named_in_reports: bool,
    matches: clap::ArgMatches,
}

/// Set once by [`run_with`].
static RUNNING: std::sync::OnceLock<Running> = std::sync::OnceLock::new();

/// Run `muundo`: parse the command line, then answer a JSON request or run one
/// subcommand, leaving with the exit code the outcome calls for.
pub fn run() {
    let mut muundo = Program::new("muundo", env!("CARGO_PKG_VERSION"));
    muundo.named_in_reports = false;
    run_with(muundo);
}

/// Run `program`: register its languages, then parse the command line, with its
/// subcommands and global arguments beside `muundo`'s own, run its check, and
/// run the command named.
pub fn run_with(program: Program) {
    let Program {
        name,
        version,
        languages,
        commands,
        global_args,
        before_run,
        info,
        hidden,
        named_in_reports,
    } = program;
    if let Err(refused) = muundo_core::languages::register(languages) {
        fail(Failure::refused(
            Refusal::InvalidConfiguration,
            refused.to_string(),
        ));
    }
    let mut command = command_line(name, version, &commands, &global_args, &hidden);
    let matches = command.get_matches_mut();
    refuse_hidden(&mut command, &matches, &hidden);
    let running = RUNNING.get_or_init(|| Running {
        name,
        version,
        before_run,
        info,
        named_in_reports,
        matches,
    });
    let matches = &running.matches;
    if let Some((named, sub_matches)) = matches.subcommand() {
        if let Some(extra) = commands.iter().find(|c| c.command.get_name() == named) {
            if let Err(failure) = before_engine(invocation_of(matches)) {
                fail(failure);
            }
            process::exit((extra.run)(sub_matches));
        }
    }
    let cli = Cli::from_arg_matches(matches).unwrap_or_else(|e| e.exit());
    run_cli(cli, matches);
}

/// `muundo`'s command line under `name` and `version`, with `commands` beside
/// its own subcommands, `global_args` beside its own options, and the
/// subcommands `hidden` left out of its help.
fn command_line(
    name: &'static str,
    version: &'static str,
    commands: &[ExtraCommand],
    global_args: &[clap::Arg],
    hidden: &[&'static str],
) -> clap::Command {
    let mut command = Cli::command().name(name).bin_name(name).version(version);
    for extra in commands {
        command = command.subcommand(extra.command.clone());
    }
    for arg in global_args {
        command = command.arg(arg.clone());
    }
    for subcommand in hidden {
        if command.find_subcommand(subcommand).is_some() {
            command = command.mut_subcommand(subcommand, |c| c.hide(true));
        }
    }
    command
}

/// Refuse a subcommand the program hid, as `clap` refuses one that does not
/// exist: on stderr, with exit code 2.
fn refuse_hidden(command: &mut clap::Command, matches: &clap::ArgMatches, hidden: &[&str]) {
    if let Some(named) = matches.subcommand_name().filter(|n| hidden.contains(n)) {
        command
            .error(
                clap::error::ErrorKind::InvalidSubcommand,
                format!("unrecognized subcommand '{named}'"),
            )
            .exit();
    }
}

/// What a command line asks: its subcommand's words, the tree and the
/// languages its own arguments name.
fn invocation_of(matches: &clap::ArgMatches) -> Invocation<'_> {
    let mut words = Vec::new();
    let mut arguments = matches;
    while let Some((word, sub)) = arguments.subcommand() {
        words.push(word);
        arguments = sub;
    }
    let root = ["root", "current"]
        .into_iter()
        .find_map(|id| arguments.try_get_one::<PathBuf>(id).ok().flatten().cloned());
    let languages = arguments
        .try_get_one::<String>("languages")
        .ok()
        .flatten()
        .map_or_else(Vec::new, |named| language_list(named));
    Invocation {
        command: words.join(" "),
        root,
        languages,
        from_input: false,
        matches,
        arguments,
        recorded: BTreeMap::new(),
    }
}

/// What a JSON request asks, for the program's check.
fn request_invocation<'a>(req: &JsonRequest, matches: &'a clap::ArgMatches) -> Invocation<'a> {
    Invocation {
        command: req.command.clone(),
        root: (req.command != "info").then(|| PathBuf::from(&req.root)),
        languages: req.languages.clone(),
        from_input: true,
        matches,
        arguments: matches,
        recorded: BTreeMap::new(),
    }
}

/// Run the program's check before the engine reads anything, then record the
/// program — with what the check asked — in every report this run makes.
fn before_engine(mut invocation: Invocation<'_>) -> Result<(), Failure> {
    let Some(running) = RUNNING.get() else {
        return Ok(());
    };
    if let Some(check) = running.before_run {
        check(&mut invocation).map_err(Failure::of_program)?;
    }
    if running.named_in_reports {
        let mut program = muundo_core::ProgramIdentity::new(running.name, running.version);
        program.details = invocation.recorded;
        let _ = muundo_core::program::record(program);
    }
    Ok(())
}

/// Answer a JSON request or run one subcommand, leaving with the exit code the
/// outcome calls for.
fn run_cli(cli: Cli, matches: &clap::ArgMatches) {
    init_tracing(cli.verbose);
    NO_PARSE_CACHE.store(cli.no_parse_cache, std::sync::atomic::Ordering::Relaxed);

    // If --input is provided AND no explicit subcommand was given, handle
    // JSON-in mode. This avoids shadowing subcommand-level flags (e.g.
    // `verify --report ...`) when a subcommand is present.
    if cli.command.is_none() {
        if let Some(ref input_path) = cli.input {
            if let Err(failure) = handle_json_input(input_path, matches) {
                fail(failure);
            }
            return;
        }
    }

    // Otherwise, a subcommand is required.
    let command = match cli.command {
        Some(c) => c,
        None => fail(Failure::refused(
            Refusal::MissingSubcommand,
            "A subcommand is required when --input is not provided. \
             Run with --help to see available commands.",
        )),
    };

    // `--input` is a MODE, not a modifier: it runs the JSON request instead of
    // a subcommand. Given alongside one it was silently ignored — `analyze
    // --input req.json` ran an ANALYSIS OF THE CURRENT DIRECTORY and reported
    // success, the request file never read. Refuse the ambiguity rather than
    // pick one silently.
    if cli.input.is_some() {
        fail(Failure::refused(
            Refusal::InvalidRequest,
            "--input is a mode of its own and cannot be combined with a subcommand; \
             drop the subcommand to run the JSON request, or drop --input to run the subcommand.",
        ));
    }

    if let Err(failure) = before_engine(invocation_of(matches)).and_then(|()| run_command(command))
    {
        fail(failure);
    }
}

/// Send log lines to stderr at the level `-v` selects, unless the environment
/// sets a filter of its own.
fn init_tracing(verbose: u8) {
    // Configure tracing
    let level = tracing_level(verbose);
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(level)),
        )
        .with_target(false)
        .with_writer(std::io::stderr)
        .init();
}

/// Run the subcommand the caller named.
fn run_command(command: Commands) -> Result<(), Failure> {
    match command {
        Commands::Analyze(args) => handle_analyze(args),
        Commands::Metrics(args) => handle_metrics(args),
        Commands::Fragility(args) => handle_fragility(args),
        Commands::Hotspots(args) => handle_hotspots(args),
        Commands::Info => handle_info(),
        Commands::Verify(args) => handle_verify(args),
        Commands::Snapshot(command) => handle_snapshot(command),
        Commands::Query(command) => handle_query(command),
        other => compare_or_install(other),
    }
}

/// The commands that read reports made earlier and answer about them —
/// `diff` against another report, `architecture` against a declaration — the
/// two that tell an agent muundo is there, and the one that shows a graph.
fn compare_or_install(command: Commands) -> Result<(), Failure> {
    match command {
        Commands::Diff(args) => handle_diff(args),
        Commands::Architecture(args) => handle_architecture(args),
        Commands::Install(args) => handle_install(args, true),
        Commands::Uninstall(args) => handle_install(args, false),
        Commands::View(args) => handle_view(args),
        other => unreachable!("run_command dispatches {other:?} itself"),
    }
}

/// Print a refusal and leave, with the exit code its answer calls for.
///
/// ONE place, so the envelope and the exit code cannot disagree — and so a
/// refusal added later cannot forget either of them.
fn fail(failure: Failure) -> ! {
    let resp = JsonResponse::<()> {
        ok: false,
        data: None,
        error: Some(failure.message),
        reason: Some(failure.reason),
    };
    eprintln!("{}", serde_json::to_string_pretty(&resp).unwrap());
    process::exit(failure.outcome.exit_code());
}

// ---------------------------------------------------------------------------
// Bounded input reading
// ---------------------------------------------------------------------------

/// Default cap on a structured JSON REQUEST (`--input`). Requests are small
/// control payloads; 8 MiB is generous. Override via `MUUNDO_MAX_INPUT_BYTES`.
const DEFAULT_MAX_INPUT_BYTES: u64 = 8 * 1024 * 1024;
/// Default cap on a verification REPORT (`verify --report`). A report can be
/// large (the JSON serialisation of a whole-repo analysis), so this is much
/// higher. Override via `MUUNDO_MAX_REPORT_BYTES`.
const DEFAULT_MAX_REPORT_BYTES: u64 = 512 * 1024 * 1024;

// Explicit minimums, one per knob. They exist to reject NONSENSE, not
// strictness: a deliberately tiny cap is a legitimate operator choice and each
// of these knobs has a test that relies on one. What none of them can mean is
// "zero bytes", which does not bound a limit — it disables the feature while
// looking like a limit.
//
/// A zero-byte request cap accepts nothing at all, including a well-formed one.
const MIN_MAX_INPUT_BYTES: u64 = 1;
/// Same for the report cap.
const MIN_MAX_REPORT_BYTES: u64 = 1;
/// A zero hashing budget verifies nothing, so it cannot be a verification bound.
const MIN_MAX_VERIFY_TOTAL_BYTES: u64 = 1;
/// Zero IS meaningful here, and deliberately allowed: it means "refuse any
/// report that references a file", which is a real (if severe) policy — unlike
/// a zero byte-count, it bounds rather than disables. An existing test pins
/// that behaviour.
const MIN_MAX_VERIFY_FILE_COUNT: usize = 0;

/// Strict `u64` env parse for an ANALYSIS resource limit: unset (or non-UTF-8)
/// yields `default`, but a PRESENT value that is malformed or below `min` is a
/// hard error — never silently coerced to the default. Mirrors the server's
/// `read_u64_env`, so the CLI and the server honour the documented
/// `MUUNDO_MAX_*` knobs identically.
fn strict_env_u64(key: &str, default: u64, min: u64) -> Result<u64, String> {
    match std::env::var(key) {
        Err(_) => Ok(default),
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

/// `usize` counterpart of [`strict_env_u64`]: rejects a present value that
/// overflows this platform's `usize` instead of falling back to the default.
fn strict_env_usize(key: &str, default: usize, min: usize) -> Result<usize, String> {
    let v = strict_env_u64(key, default as u64, min as u64)?;
    usize::try_from(v).map_err(|_| format!("{key}={v} overflows this platform's usize"))
}

/// The four documented analysis resource limits, resolved ONCE from the
/// environment and applied to every `AnalyzeOptions` the CLI builds (both the
/// flag path via [`build_options`] and the JSON path via [`handle_json_input`]).
/// Each unset knob keeps the engine default; a present-but-invalid knob aborts
/// the whole command with a structured error.
struct ResourceLimits {
    max_file_size: u64,
    max_total_bytes: u64,
    max_file_count: usize,
    max_call_text_bytes: u64,
}

impl ResourceLimits {
    /// Read the four limits; the first one set to an invalid value is the error.
    fn from_env() -> Result<Self, String> {
        Ok(Self {
            max_file_size: strict_env_u64(
                "MUUNDO_MAX_FILE_SIZE",
                muundo_core::DEFAULT_MAX_FILE_SIZE,
                1,
            )?,
            max_total_bytes: strict_env_u64(
                "MUUNDO_MAX_TOTAL_BYTES",
                muundo_core::DEFAULT_MAX_TOTAL_BYTES,
                1,
            )?,
            max_file_count: strict_env_usize(
                "MUUNDO_MAX_FILE_COUNT",
                muundo_core::DEFAULT_MAX_FILE_COUNT,
                1,
            )?,
            max_call_text_bytes: strict_env_u64(
                "MUUNDO_MAX_CALL_TEXT_BYTES",
                muundo_core::DEFAULT_MAX_CALL_TEXT_BYTES,
                1,
            )?,
        })
    }

    /// Overwrite the resource-limit fields on `opts` (which otherwise carry the
    /// `AnalyzeOptions::default()` values) with the resolved limits.
    fn apply(&self, opts: &mut AnalyzeOptions) {
        opts.max_file_size = self.max_file_size;
        opts.max_total_bytes = self.max_total_bytes;
        opts.max_file_count = self.max_file_count;
        opts.max_call_text_bytes = self.max_call_text_bytes;
    }
}

/// Floor for `MUUNDO_MAX_REPORT_NODES`. Below a few thousand units nothing but
/// an empty report can be read, which would refuse every real one.
const MIN_MAX_REPORT_NODES: u64 = 4096;

/// Open a NAMED CLI input (`--input FILE`, `verify --report FILE`) without
/// ever blocking or following a final symlink: pre-open type check (clear
/// errors for FIFOs/devices/directories), then `O_NOFOLLOW | O_NONBLOCK` and
/// an fstat on the LIVE handle so a swap between check and open cannot
/// reintroduce the hang. Streaming callers use `-` (stdin) instead.
fn open_named_input(source: &str, what: &str) -> Result<std::fs::File, String> {
    let pre = std::fs::symlink_metadata(source)
        .map_err(|e| format!("cannot stat {what} file {source}: {e}"))?;
    let ft = pre.file_type();
    if ft.is_symlink() {
        return Err(format!(
            "refusing symlink {what} file {source}: pass the target path directly"
        ));
    }
    if !ft.is_file() {
        return Err(format!(
            "{what} file {source} is not a regular file (FIFO/device/directory); \
             use `-` to stream from stdin"
        ));
    }
    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            // `O_NOFOLLOW` here is likewise the second half of a
            // check-then-act pair: the symlink check above catches every link
            // a test can create, so mutating this flag survives the suite. It
            // is what holds when a link is dropped in AFTER that check — the
            // case a test cannot stage and an attacker can.
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(source)
            .map_err(|e| format!("cannot open {what} file {source}: {e}"))?
    };
    #[cfg(not(unix))]
    let file = std::fs::File::open(source)
        .map_err(|e| format!("cannot open {what} file {source}: {e}"))?;
    // Authoritative: the HANDLE is a regular file (closes the check→open race).
    let live = file
        .metadata()
        .map_err(|e| format!("cannot stat {what} file {source}: {e}"))?;
    if !live.is_file() {
        return Err(format!(
            "{what} file {source} is not a regular file (post-open handle check)"
        ));
    }
    Ok(file)
}

/// Read at most `max_bytes` from `reader` into `buf`, reporting whether the
/// source FIT. Both callers below share this: a stream whose size is unknown
/// and a file whose size was already checked are read under the same rule.
///
/// The read is bounded by `max_bytes + 1`. That one extra byte is the whole
/// mechanism: reading it proves the source is over the cap without buffering
/// what is over it. Reading only `max_bytes` cannot tell a source that fits
/// exactly from one that is larger, so an oversized input would be silently
/// truncated and analysed as if complete.
///
/// A source of exactly `max_bytes` FITS. The published limit is the largest
/// input that works, not the smallest that fails.
///
/// `max_bytes + 1` OVERFLOWS at `u64::MAX`, which is the one value an operator
/// would set to mean "no limit at all". It wrapped to 0, `take(0)` read nothing,
/// and the check then said an empty buffer fit — so the largest limit
/// expressible produced the emptiest possible read. `saturating_add` keeps it at
/// `u64::MAX`: there is no byte beyond that to prove a source is over the cap
/// with, and none is needed, because no source can exceed it.
fn read_capped_stream(
    reader: impl Read,
    max_bytes: u64,
    buf: &mut Vec<u8>,
) -> std::io::Result<bool> {
    let n = reader.take(max_bytes.saturating_add(1)).read_to_end(buf)?;
    Ok(n as u64 <= max_bytes)
}

/// A reader that refuses to yield more than `max_bytes`, and says so.
///
/// `read_capped_input` materialises the whole source as a `String` before
/// anything parses it. For a request that is fine — it is small. For a REPORT
/// it is not: a 512 MiB report became a 512 MiB `String`, and then serde built
/// the whole structure on top of it, so the peak was the document twice over
/// before a single claim had been looked at.
///
/// Streaming into `serde_json::from_reader` removes the first copy. The cap has
/// to move with it: `from_reader` has no size limit of its own, so this wrapper
/// carries the one the operator configured and turns crossing it into an error
/// serde surfaces where the parse stops — which is also the point at which no
/// more of the document has been read.
struct CappedReader<R> {
    inner: R,
    remaining: u64,
    limit: u64,
}

impl<R: Read> CappedReader<R> {
    /// Wrap `inner` so it yields at most `limit` bytes.
    fn new(inner: R, limit: u64) -> Self {
        Self {
            inner,
            remaining: limit,
            limit,
        }
    }
}

/// How many bytes the next read may take: the smaller of the caller's buffer
/// and what is left of the allowance.
///
/// Compared in `u64`, converted only once the result is known to fit. Writing
/// it as `buf.len().min(remaining as usize)` truncates on a 32-bit target — an
/// allowance of exactly 4 GiB, or any multiple of it, becomes 0 there, the read
/// takes nothing, and the caller sees an empty input instead of the one it
/// configured. The result is at most `buf_len`, which is already a `usize`, so
/// the conversion after the `min` cannot lose anything on any target.
///
/// A free function so the rule is testable without a 32-bit host: the values
/// that break the wrong version are just numbers.
fn take_window(buf_len: usize, remaining: u64) -> usize {
    (buf_len as u64).min(remaining) as usize
}

impl<R: Read> Read for CappedReader<R> {
    /// Read within what is left of the allowance. Once it is spent, one probe
    /// byte tells a source that fit exactly from one that is over the cap.
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.remaining == 0 {
            // One more byte would exist only if the source is over the cap: a
            // source of exactly `limit` bytes has already been delivered in
            // full, and the parse ends before asking again.
            let mut probe = [0u8; 1];
            return match self.inner.read(&mut probe)? {
                0 => Ok(0),
                _ => Err(std::io::Error::other(format!(
                    "input exceeds the {}-byte limit (raise MUUNDO_MAX_REPORT_BYTES)",
                    self.limit,
                ))),
            };
        }
        let want = take_window(buf.len(), self.remaining);
        let n = self.inner.read(&mut buf[..want])?;
        self.remaining -= n as u64;
        Ok(n)
    }
}

/// Read a `-`-or-path input into a String, rejecting anything larger than
/// `max_bytes` BEFORE buffering the whole thing in memory.
///
/// - A regular file is rejected via its metadata *before* the read, so an
///   oversized file never gets buffered.
/// - The actual read — file OR stdin — is ALSO bounded by `take(max_bytes + 1)`:
///   reading that one extra byte proves the source is over the cap, covering a
///   stream (stdin, pipe, growing/special file) whose size metadata is unknown
///   or lies. Mirrors the core engine's "checkpoint precedes allocation" rule.
fn read_capped_input(source: &str, max_bytes: u64, what: &str) -> Result<String, Failure> {
    let mut buf = Vec::new();
    if source == "-" {
        if !read_capped_stream(std::io::stdin(), max_bytes, &mut buf)
            .map_err(|e| Failure::refused(Refusal::InvalidInput, e.to_string()))?
        {
            return Err(Failure::refused(
                Refusal::RequestTooLarge,
                format!(
                    "{what} from stdin exceeds the {max_bytes}-byte limit \
                     (raise MUUNDO_MAX_INPUT_BYTES)"
                ),
            ));
        }
    } else {
        // NAMED input: refuse anything that is not a regular file BEFORE the
        // open (a writer-less FIFO blocks a plain open(2) forever), then open
        // no-follow / non-blocking and re-check the LIVE handle so a swap
        // between the metadata check and the open cannot reintroduce the
        // hang or a symlink redirect. `-` above stays the one supported
        // streaming input.
        let file = open_named_input(source, what)
            .map_err(|e| Failure::refused(Refusal::InvalidInput, e))?;
        let meta = file.metadata().map_err(|e| {
            Failure::refused(
                Refusal::InvalidInput,
                format!("cannot stat {what} file {source}: {e}"),
            )
        })?;
        if meta.len() > max_bytes {
            return Err(Failure::refused(
                Refusal::RequestTooLarge,
                format!(
                    "{what} file {source} is {} bytes, exceeding the {max_bytes}-byte limit \
                     (raise MUUNDO_MAX_INPUT_BYTES)",
                    meta.len()
                ),
            ));
        }
        if !read_capped_stream(file, max_bytes, &mut buf)
            .map_err(|e| Failure::refused(Refusal::InvalidInput, e.to_string()))?
        {
            return Err(Failure::refused(
                Refusal::RequestTooLarge,
                format!(
                    "{what} file {source} exceeds the {max_bytes}-byte limit \
                     (raise MUUNDO_MAX_INPUT_BYTES)"
                ),
            ));
        }
    }
    String::from_utf8(buf).map_err(|e| {
        Failure::refused(
            Refusal::InvalidRequest,
            format!("{what} is not valid UTF-8: {e}"),
        )
    })
}

// ---------------------------------------------------------------------------
// JSON-in handler
// ---------------------------------------------------------------------------

/// Query plan for a JSON-input command. `fragility` only reads the fragility
/// verdict, so it takes the fast plan that skips call-edge/state-flow/
/// cyclomatic/hotspot/reachability stages; every other command needs the full
/// report. Kept as a pure helper so tests can assert the dispatch directly.
fn json_request_plan(command: &str) -> AnalysisPlan {
    if command == "fragility" {
        AnalysisPlan::Fragility
    } else {
        AnalysisPlan::Full
    }
}

/// The options a JSON request maps to. Every field here answers something the
/// caller asked for; a field left out falls back to `AnalyzeOptions::default()`
/// and silently reverses that answer — a request that says "no call graph"
/// gets one, a `fragility` request runs the full pipeline. Kept as a pure
/// helper, like `json_request_plan`, so the mapping can be asserted directly.
fn json_analyze_options(
    req: &JsonRequest,
    validated_root: std::path::PathBuf,
) -> Result<AnalyzeOptions, Failure> {
    Ok(AnalyzeOptions {
        root: validated_root,
        languages: req.languages.clone(),
        include_call_graph: req.include_call_graph,
        include_doc_coverage: req.include_doc_coverage,
        extract_boundary_contracts: req.boundary_contracts,
        // Same precedence as the flag path — request field, then
        // `MUUNDO_TS_STATEFLOW_STRATEGY`, then the default. An omitted field
        // used to skip the environment entirely.
        ts_stateflow_strategy: resolve_ts_strategy(req.ts_stateflow_strategy.as_deref())?,
        // No external sandbox base for the CLI; the engine defaults the
        // containment boundary to the canonical root, which still rejects
        // symlinks escaping the analyzed tree.
        containment_root: None,
        // Same plan dispatch as the flag-based handlers: a fragility request
        // takes the fast path, everything else runs the full pipeline.
        plan: json_request_plan(&req.command),
        ..AnalyzeOptions::default()
    })
}

/// Answer a structured JSON request (`--input FILE`, or `-` for stdin): read it
/// under `MUUNDO_MAX_INPUT_BYTES`, validate it, run one analysis, and print the
/// answer its command asks for.
fn handle_json_input(input_path: &str, matches: &clap::ArgMatches) -> Result<(), Failure> {
    // Resolved BEFORE the input is opened or buffered: a malformed limit must
    // abort the command, not silently restore the permissive default while the
    // operator believes their bound is in force.
    let max_input_bytes = strict_env_u64(
        "MUUNDO_MAX_INPUT_BYTES",
        DEFAULT_MAX_INPUT_BYTES,
        MIN_MAX_INPUT_BYTES,
    )
    .map_err(configuration_refused)?;
    let json_str = read_capped_input(input_path, max_input_bytes, "JSON request")?;

    let req: JsonRequest = serde_json::from_str(&json_str).map_err(|e| {
        Failure::refused(
            Refusal::InvalidRequest,
            format!("Invalid JSON request: {}", e),
        )
    })?;

    judge_request(&req)?;
    before_engine(request_invocation(&req, matches))?;
    // `info` does not analyze a path — dispatch it BEFORE canonicalizing root,
    // so an info request succeeds without a valid/existing root.
    if req.command == "info" {
        return handle_info();
    }

    let validated_root = validate_root_path(Path::new(&req.root))
        .map_err(|e| Failure::refused(Refusal::InvalidRoot, e))?;

    let mut options = json_analyze_options(&req, validated_root)?;
    // Same MUUNDO_MAX_* resolution as the flag path — parity between
    // flag-based and JSON-input commands (default when unset; reject invalid).
    ResourceLimits::from_env()
        .map_err(configuration_refused)?
        .apply(&mut options);

    // Run analysis once and reuse the result for all commands
    let report = analyze_with_cache(&options)?;
    emit_json_answer(&req, report)
}

/// Refuse a request that is not one, whatever the root it names.
///
/// The REQUEST is judged before the path it names. An unknown command, or a
/// metrics lookup without an entity, is `invalid_request` whatever the root
/// is; checked after the root, the same malformed request was `invalid_root`
/// on a machine where its root happened not to exist (`/tmp` on Windows) and
/// `invalid_request` everywhere else.
fn judge_request(req: &JsonRequest) -> Result<(), Failure> {
    if !matches!(
        req.command.as_str(),
        "analyze" | "metrics" | "fragility" | "hotspots" | "info"
    ) {
        return Err(Failure::refused(
            Refusal::InvalidRequest,
            format!(
                "Unknown command: '{}'. Expected one of: analyze, metrics, fragility, hotspots, info",
                req.command
            ),
        ));
    }
    if req.command == "metrics" && req.entity.is_empty() {
        return Err(Failure::refused(
            Refusal::InvalidRequest,
            "\"entity\" field is required for metrics command",
        ));
    }
    Ok(())
}

/// Print what a JSON request's command asks for, taken from the one report it
/// ran. A metrics lookup that finds no such entity exits here with the "no"
/// code. The command was validated before the analysis ran, so the catch-all
/// arm cannot be reached.
fn emit_json_answer(req: &JsonRequest, report: AnalysisReport) -> Result<(), Failure> {
    match req.command.as_str() {
        "analyze" => {
            let resp = JsonResponse::success(&report);
            emit_response(&resp, OutputFormat::Json)?;
        }
        "metrics" => {
            if let Some(metrics) = report.metrics_by_entity.get(&req.entity) {
                let output = json!({ "entity": req.entity, "metrics": metrics });
                let resp = JsonResponse::success(&output);
                emit_response(&resp, OutputFormat::Json)?;
            } else {
                // A missing entity is a FAILED lookup, refused like every other
                // one: through `fail`, on stderr, with its exit code.
                return Err(Failure::refused(
                    Refusal::EntityNotFound,
                    format!("Entity '{}' not found", req.entity),
                ));
            }
        }
        "fragility" => {
            let resp = JsonResponse::success(&report.fragility);
            emit_response(&resp, OutputFormat::Json)?;
        }
        "hotspots" => {
            let hotspots: Vec<_> = report.hotspots.into_iter().take(req.top_n).collect();
            let resp = JsonResponse::success(&hotspots);
            emit_response(&resp, OutputFormat::Json)?;
        }
        _ => unreachable!(), // Already validated above
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Flag-based handlers (human-facing, also JSON output)
// ---------------------------------------------------------------------------

/// Which language server to ask, when the caller asked for one at all.
#[derive(Clone, Default)]
struct ResolverChoice {
    /// The server's command — `rust-analyzer`, `clangd`. `None` asks nobody.
    command: Option<String>,
    /// How many calls it may be asked about; the engine's default when absent.
    budget: Option<usize>,
    /// How long to wait for it to open the project; the engine's default when
    /// absent.
    start_seconds: Option<u64>,
    /// Whether `x.m()` may bind to the only declaration of that name.
    bind_unique_names: bool,
    /// The Python environment whose libraries' types are read, if any.
    python_env: Option<PathBuf>,
    /// The TypeScript `lib` directory the platform's types are read from.
    typescript_lib: Option<PathBuf>,
}

/// The options a flag-based command runs with: the languages it named, the
/// strategy from the flag or the environment, and the `MUUNDO_MAX_*` limits.
fn build_options(
    root: PathBuf,
    languages: &str,
    cli_strategy: Option<&str>,
    plan: AnalysisPlan,
    boundary_contracts: bool,
    resolver: &ResolverChoice,
) -> Result<AnalyzeOptions, Failure> {
    let langs = language_list(languages);

    let mut options = AnalyzeOptions {
        root,
        languages: langs,
        include_call_graph: true,
        include_doc_coverage: true,
        extract_boundary_contracts: boundary_contracts,
        // Resolution order: the flag, then `MUUNDO_TS_STATEFLOW_STRATEGY`,
        // then the default — shared with the JSON path (see
        // `resolve_ts_strategy`).
        ts_stateflow_strategy: resolve_ts_strategy(cli_strategy)?,
        bind_unique_names: resolver.bind_unique_names,
        python_env: resolver.python_env.clone(),
        typescript_lib: resolver.typescript_lib.clone(),
        language_server: resolver.command.clone(),
        language_server_budget: resolver
            .budget
            .unwrap_or(muundo_core::analyzer::DEFAULT_LSP_BUDGET),
        language_server_start_seconds: resolver
            .start_seconds
            .unwrap_or(muundo_core::analyzer::DEFAULT_LSP_START_SECONDS),
        // CLI has no separate sandbox base; the engine uses the canonical root
        // as the containment boundary.
        containment_root: None,
        // Select the query plan: fragility uses the fast path that skips
        // call-edge/state-flow/cyclomatic/hotspot/reachability stages the
        // fragility score never reads.
        plan,
        ..AnalyzeOptions::default()
    };
    // Honour the documented MUUNDO_MAX_* analysis limits (default when unset;
    // a present-but-invalid value is rejected, not silently ignored).
    ResourceLimits::from_env()
        .map_err(configuration_refused)?
        .apply(&mut options);
    Ok(options)
}

/// Resolve the root, build the options, and run one analysis for a flag-based
/// command.
fn run_analysis(
    root: PathBuf,
    languages: &str,
    cli_strategy: Option<&str>,
    plan: AnalysisPlan,
    boundary_contracts: bool,
    resolver: &ResolverChoice,
) -> Result<AnalysisReport, Failure> {
    let options = analysis_options(
        root,
        languages,
        cli_strategy,
        plan,
        boundary_contracts,
        resolver,
    )?;
    Ok(analyze_with_cache(&options)?)
}

/// The options of one analysis, from the flags that ask for it.
fn analysis_options(
    root: PathBuf,
    languages: &str,
    cli_strategy: Option<&str>,
    plan: AnalysisPlan,
    boundary_contracts: bool,
    resolver: &ResolverChoice,
) -> Result<AnalyzeOptions, Failure> {
    let validated_root =
        validate_root_path(&root).map_err(|e| Failure::refused(Refusal::InvalidRoot, e))?;
    // The options carry two different kinds of refusal: a flag the caller got
    // wrong, and a `MUUNDO_*` value the machine has wrong. They are told apart
    // where they are made, not here — see `build_options`.
    build_options(
        validated_root,
        languages,
        cli_strategy,
        plan,
        boundary_contracts,
        resolver,
    )
}

/// What became of the last answer of a tree.
enum LastAnswer {
    /// Nothing it was made from had moved: it was written out again.
    Given,
    /// The analysis runs; its answer is kept as it is written out, when
    /// this holds what keeps it.
    Kept(Option<muundo_core::ReportReuse>),
}

/// THE LAST ANSWER, when nothing it was made from has moved: the whole
/// report, written as it was, and only the time it was made changed. A view
/// and a graph payload are written fresh each time.
fn the_last_answer(
    args: &AnalyzeArgs,
    options: &AnalyzeOptions,
    whole: bool,
    format: OutputFormat,
) -> Result<LastAnswer, Failure> {
    let asked = whole && !args.graph && !args.no_report_reuse;
    let reuse = asked
        .then(|| {
            parse_cache()
                .and_then(|cache| muundo_core::ReportReuse::begin(options, cache, format.name()))
        })
        .flatten();
    let Some(given) = reuse
        .as_ref()
        .and_then(muundo_core::ReportReuse::given_again)
    else {
        return Ok(LastAnswer::Kept(reuse));
    };
    write_out(&given.bytes)?;
    if args.fail_on_incomplete && !given.complete {
        process::exit(EXIT_ANALYSIS_INCOMPLETE);
    }
    Ok(LastAnswer::Given)
}

/// Write the whole report out, and keep what was written for the next
/// analysis of the tree beside writing it, when `reuse` asks.
fn emit_the_report(
    report: &AnalysisReport,
    format: OutputFormat,
    reuse: Option<muundo_core::ReportReuse>,
) -> Result<(), Failure> {
    let Some(reuse) = reuse else {
        return Ok(emit_response(&JsonResponse::success(report), format)?);
    };
    let stdout = std::io::stdout();
    // ONE BUFFER before both: the serializer writes a token at a time, and
    // each destination then takes a megabyte at a time.
    let mut both = std::io::BufWriter::with_capacity(
        1 << 20,
        Both {
            out: stdout.lock(),
            keeping: reuse.finish(report).writer(),
        },
    );
    write_response(&mut both, &JsonResponse::success(report), format)?;
    let both = both.into_inner().map_err(|e| e.into_error())?;
    both.keeping.finish();
    Ok(())
}

/// The answer written out and, beside it, written to be kept.
struct Both<W: std::io::Write> {
    out: W,
    keeping: muundo_core::KeepingWriter,
}

impl<W: std::io::Write> std::io::Write for Both<W> {
    /// Write `bytes` out, then hand them to be kept.
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let written = self.out.write(bytes)?;
        self.keeping.write_all(&bytes[..written])?;
        Ok(written)
    }

    /// Flush what is written out; what is kept waits for its end.
    fn flush(&mut self) -> std::io::Result<()> {
        self.out.flush()
    }
}

/// A regenerable graph payload: the graph for drawing and the report for
/// inspecting evidence that does not belong in a graph edge or node.
#[derive(Serialize)]
struct GraphOutput<'a> {
    graph: muundo_core::viz::graph::Graph,
    report: &'a AnalysisReport,
}

/// The budgets of `analyze --graph`: the defaults of the projection, each one
/// replaced by its variable where that is set, and the tree the units are found
/// in. `None` when no graph was asked for, and then no variable is read.
///
/// A variable that is not a positive integer is refused, as
/// `MUUNDO_MAX_FILE_SIZE` is: a zero would cut the picture to nothing.
fn graph_options_when_asked(
    graph: bool,
    root: &std::path::Path,
) -> Result<Option<muundo_core::viz::graph::ProjectionOptions>, Failure> {
    if !graph {
        return Ok(None);
    }
    let defaults = muundo_core::viz::graph::ProjectionOptions::default();
    let budget = |key: &str, default: usize| {
        strict_env_usize(key, default, 1).map_err(configuration_refused)
    };
    Ok(Some(muundo_core::viz::graph::ProjectionOptions {
        max_entities: budget("MUUNDO_GRAPH_MAX_ENTITIES", defaults.max_entities)?,
        max_call_edges: budget("MUUNDO_GRAPH_MAX_CALLS", defaults.max_call_edges)?,
        max_boundary_contracts: budget(
            "MUUNDO_GRAPH_MAX_CONTRACTS",
            defaults.max_boundary_contracts,
        )?,
        root: Some(root.to_path_buf()),
    }))
}

/// Run `muundo view`: analyse as `analyze` does, then show the graph.
fn handle_view(args: view::ViewArgs) -> Result<(), Failure> {
    let options = analysis_options(
        args.root,
        &args.languages,
        None,
        AnalysisPlan::Full,
        false,
        &ResolverChoice::default(),
    )?;
    let graph_options = graph_options_when_asked(true, &options.root)?.unwrap_or_default();
    let report = analyze_with_cache(&options)?;
    view::show(&report, &graph_options, args.out.as_deref())
}

/// Run `muundo analyze` and write what the caller asked for.
///
/// Every flag is validated before the walk starts: a misspelled output format
/// or field family must not cost the caller a ten-second analysis first.
fn handle_analyze(args: AnalyzeArgs) -> Result<(), Failure> {
    // Validate the output-format flag before any expensive work so that a
    // bad --output value fails fast with a structured error.
    let output_format = parse_output_format(&args.output)
        .map_err(|e| Failure::refused(Refusal::InvalidRequest, e))?;
    // AND THE VIEW SPEC, BEFORE THE ANALYSIS. A misspelled family found after
    // a ten-second walk is a refusal the caller paid for.
    let view_spec = match &args.fields {
        Some(fields) => Some(
            muundo_core::view::ViewSpec::parse(fields, args.max_items)
                .map_err(|e| Failure::refused(Refusal::InvalidRequest, e))?,
        ),
        None => {
            if args.max_items.is_some() || args.max_bytes.is_some() {
                return Err(Failure::refused(
                    Refusal::InvalidRequest,
                    "--max-items and --max-bytes cut the collections of a view: name \
                     the families with --fields"
                        .to_string(),
                ));
            }
            None
        }
    };
    let options = analysis_options(
        args.root.clone(),
        &args.languages,
        args.ts_stateflow_strategy.as_deref(),
        AnalysisPlan::Full,
        args.boundary_contracts,
        &ResolverChoice {
            command: args.lsp.clone(),
            budget: args.lsp_budget,
            start_seconds: args.lsp_start_timeout,
            bind_unique_names: args.bind_unique_names,
            python_env: args.python_env.clone(),
            typescript_lib: args.typescript_lib.clone(),
        },
    )?;
    // The graph's budgets are read before the walk for the same reason: a
    // variable that is not a number must not cost the caller an analysis.
    let graph_options = graph_options_when_asked(args.graph, &options.root)?;
    let LastAnswer::Kept(reuse) =
        the_last_answer(&args, &options, view_spec.is_none(), output_format)?
    else {
        return Ok(());
    };
    let report = analyze_with_cache(&options)?;
    let complete = report.is_complete();
    if let Some(graph_options) = &graph_options {
        let projection = muundo_core::viz::graph::project_with_options(&report, graph_options);
        let output = GraphOutput {
            graph: projection,
            report: &report,
        };
        emit_response(&JsonResponse::success(&output), output_format)?;
    } else {
        match &view_spec {
            // The whole report: what a verifier reads.
            None => emit_the_report(&report, output_format, reuse)?,
            // A view: bounded, and it says what it left out.
            Some(spec) => {
                let out = fitted(args.max_bytes, spec.max_items, |max_items, fit| {
                    let cut = muundo_core::view::ViewSpec {
                        max_items,
                        ..spec.clone()
                    };
                    let view = muundo_core::view::project(report.clone(), &cut);
                    rendered(&with_fit(&view, fit)?, output_format)
                })?;
                write_out(&out)?;
            }
        }
    }
    // The report is out; only now does the exit code get decided. `--fail-on-
    // incomplete` turns "answered, but code was left out" into a signal a gate
    // can read, without changing the exit code for anyone who did not ask.
    // `process::exit` after the flush matches how the other subcommands leave.
    if args.fail_on_incomplete && !complete {
        process::exit(EXIT_ANALYSIS_INCOMPLETE);
    }
    // The process ends here: freeing the report entry by entry would only
    // delay the exit, by a tenth of a second on a large tree.
    std::mem::forget(report);
    Ok(())
}

/// The exit code for `analyze --fail-on-incomplete` when the report left code
/// out. Distinct from the three `Outcome` codes (0 success, 1 no, 2 asked
/// wrongly, 3 could-not-answer): the analysis DID answer and the answer is on
/// stdout, but it is not a complete reading of the tree.
const EXIT_ANALYSIS_INCOMPLETE: i32 = 4;

/// `muundo metrics`: one entity's metrics, or exit 1 when the report has no
/// such entity.
fn handle_metrics(args: MetricsArgs) -> Result<(), Failure> {
    let report = run_analysis(
        args.root,
        "",
        None,
        AnalysisPlan::Full,
        false,
        &ResolverChoice::default(),
    )?;

    if let Some(metrics) = report.metrics_by_entity.get(&args.entity) {
        let output = json!({ "entity": args.entity, "metrics": metrics });
        let resp = JsonResponse::success(&output);
        emit_response(&resp, OutputFormat::Json)?;
    } else {
        // A missing entity is a FAILED lookup, refused like every other one.
        return Err(Failure::refused(
            Refusal::EntityNotFound,
            format!("Entity '{}' not found", args.entity),
        ));
    }

    Ok(())
}

/// `muundo fragility`: the fragility score, computed on the fast plan.
fn handle_fragility(args: FragilityArgs) -> Result<(), Failure> {
    // Fragility only reads the file-level dependency graph, doc-coverage and
    // analyzable-content flags — it never touches call edges, state flow,
    // cyclomatic metrics, hotspots or reachability. Select the fast plan so
    // those stages are skipped entirely.
    let report = run_analysis(
        args.root,
        "",
        None,
        AnalysisPlan::Fragility,
        false,
        &ResolverChoice::default(),
    )?;
    let resp = JsonResponse::success(&report.fragility);
    emit_response(&resp, OutputFormat::Json)?;
    Ok(())
}

/// `muundo hotspots`: the top `--top-n` hotspots of a full analysis.
fn handle_hotspots(args: HotspotsArgs) -> Result<(), Failure> {
    let report = run_analysis(
        args.root,
        "",
        None,
        AnalysisPlan::Full,
        false,
        &ResolverChoice::default(),
    )?;
    let hotspots: Vec<_> = report.hotspots.into_iter().take(args.top_n).collect();
    let resp = JsonResponse::success(&hotspots);
    emit_response(&resp, OutputFormat::Json)?;
    Ok(())
}

/// `muundo verify`: re-read every file and configuration a report rests on, and
/// exit 1 when the tree no longer matches it.
/// A report named on the command line: a file, stdin, or a stored snapshot.
///
/// `@` IS THE WHOLE RULE, and it is deliberate. A fallback — try the file,
/// then try the store — would make `--before base.json` mean one thing when
/// the file exists and another when somebody deleted it. The prefix says which
/// one was meant.
fn read_report_argument(
    argument: &str,
    store: &StoreArg,
    limits: &VerifyLimits,
) -> Result<AnalysisReport, Failure> {
    match argument.strip_prefix('@') {
        Some(reference) => Ok(open_store(store)?.load(reference)?),
        None => read_verification_report(argument, limits),
    }
}

/// `muundo query`: one question, answered from the index beside a snapshot.
///
/// NOT FROM THE REPORT. The document is 11 MB for muundo's own `core/` and
/// 30.8 MB for a 259 000-line tree; the index is the declarations, the edges
/// and the totals without the bodies. Every answer names the snapshot it came
/// from and says where it stops.
fn handle_query(command: QueryCommand) -> Result<(), Failure> {
    match command {
        QueryCommand::Entity(args) => query_entity(args),
        QueryCommand::Callers(args) => query_traverse(args, muundo_core::index::Direction::In),
        QueryCommand::Callees(args) => query_traverse(args, muundo_core::index::Direction::Out),
        QueryCommand::Impact(args) => query_impact(args),
        QueryCommand::File(args) => query_file(args),
        QueryCommand::Files(args) => query_files(args),
        QueryCommand::Summary(args) => query_summary(args),
        QueryCommand::Freshness(args) => query_freshness(args),
        QueryCommand::Search(args) => query_search(args),
    }
}

/// The snapshot a query reads, and where its tree is for excerpts.
struct Opened {
    index: muundo_core::index::SnapshotIndex,
    /// The tree the snapshot was taken of, when excerpts were asked for.
    root: Option<PathBuf>,
    /// Whether `--current` analysed the tree again for this answer.
    refreshed: Option<bool>,
}

/// The index a query reads: the snapshot it names, or, with `--current`, the
/// snapshot of the tree as it is now.
fn open_index(reference: &SnapshotRef) -> Result<Opened, Failure> {
    if !matches!(reference.format.as_str(), "json" | "text") {
        return Err(Failure::refused(
            Refusal::InvalidRequest,
            format!("--format is json or text, not `{}`", reference.format),
        ));
    }
    let store = open_store(&reference.store)?;
    let (id, root, refreshed) = match &reference.current {
        Some(dir) => {
            let root =
                validate_root_path(dir).map_err(|e| Failure::refused(Refusal::InvalidRoot, e))?;
            let options = build_options(
                root.clone(),
                "",
                None,
                AnalysisPlan::Full,
                false,
                &ResolverChoice::default(),
            )?;
            let limits = VerifyLimits::from_env()?;
            let found = store
                .current(
                    &root,
                    &options,
                    limits.engine,
                    &muundo_core::CancellationToken::new(),
                    || analyze_with_cache(&options),
                )
                .map_err(current_refused)?;
            (found.id, Some(root), Some(found.refreshed))
        }
        None => {
            let id = store.resolve(&reference.snapshot)?;
            let root = match reference.excerpts {
                true => Some(PathBuf::from(store.meta(&id)?.root)),
                false => None,
            };
            (id, root, None)
        }
    };
    Ok(Opened {
        index: store.load_index(&id)?,
        root,
        refreshed,
    })
}

/// Why `--current` could not answer, with the code each part publishes.
fn current_refused(error: muundo_core::store::CurrentError) -> Failure {
    use muundo_core::store::CurrentError;
    match error {
        CurrentError::Store(e) => e.into(),
        CurrentError::Verify(r) => r.into(),
        CurrentError::Analysis(e) => e.into(),
    }
}

/// The qualified name a query starts from, or the refusal that says why
/// there is none — nothing of that name, or several.
fn qualified_name(
    index: &muundo_core::index::SnapshotIndex,
    name: &str,
) -> Result<String, Failure> {
    muundo_core::index::resolve_name(index, name).map_err(|e| name_refusal(name, e))
}

/// The refusal for a name that answers to no single declaration.
fn name_refusal(name: &str, error: muundo_core::index::NameError) -> Failure {
    use muundo_core::index::NameError;
    match error {
        NameError::NotFound => no_such_entity(name),
        NameError::Ambiguous(shown, total) => Failure::refused(
            Refusal::EntityAmbiguous,
            format!(
                "{total} declarations answer to `{name}`: {}{}; write more of the name \
                 (`Class.method`, or the qualified name)",
                shown.join(", "),
                if total > shown.len() { ", …" } else { "" }
            ),
        ),
    }
}

/// Print a query's answer: JSON in the envelope, or text, with excerpts when
/// asked, within `--max-bytes`.
fn emit_answer(
    answer: &impl Serialize,
    opened: &Opened,
    reference: &SnapshotRef,
) -> Result<(), Failure> {
    emit_cut_answer(opened, reference, None, |_| Ok(answer))
}

/// Print the answer `answer(max_items)` computes, cut to the largest
/// `max_items` that fits `--max-bytes` when the one asked does not.
fn emit_cut_answer<T: Serialize>(
    opened: &Opened,
    reference: &SnapshotRef,
    max_items: Option<usize>,
    mut answer: impl FnMut(Option<usize>) -> Result<T, Failure>,
) -> Result<(), Failure> {
    let out = fitted(reference.max_bytes, max_items, |max_items, fit| {
        let mut value = with_fit(&answer(max_items)?, fit)?;
        if let (Some(refreshed), Some(fields)) = (opened.refreshed, value.as_object_mut()) {
            fields.insert("refreshed".to_string(), json!(refreshed));
        }
        if let (true, Some(root)) = (reference.excerpts, &opened.root) {
            muundo_core::excerpt::attach(
                &mut value,
                root,
                &opened.index.file_hashes,
                muundo_core::excerpt::EXCERPT_LINES,
            );
        }
        if reference.format == "text" {
            return Ok(render_text(&value).into_bytes());
        }
        rendered(&value, OutputFormat::Json)
    })?;
    write_out(&out)
}

/// An answer as text: one line saying which snapshot and how complete, then
/// one line per place — `file:line  name` — with its code under it.
fn render_text(value: &serde_json::Value) -> String {
    let mut out = head_line(value);
    let mut places = Vec::new();
    collect_places(&value["result"], &mut places);
    if places.is_empty() && value["result"]["files_to_recheck"].is_null() {
        out.push_str(&serde_json::to_string_pretty(&value["result"]).unwrap_or_default());
        out.push('\n');
    }
    for place in places {
        out.push_str(&place_line(place));
    }
    for importer in value["result"]["importers"]
        .as_array()
        .into_iter()
        .flatten()
    {
        let writes: Vec<&str> = importer["writes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(serde_json::Value::as_str)
            .collect();
        out.push_str(&format!(
            "{}  imports {} as `{}`\n",
            importer["file"].as_str().unwrap_or(""),
            importer["imports"].as_str().unwrap_or(""),
            writes.join("`, `"),
        ));
    }
    if let Some(files) = value["result"]["files_to_recheck"].as_array() {
        out.push_str("files to re-check:\n");
        for file in files {
            out.push_str(&format!("  {}\n", file.as_str().unwrap_or("")));
        }
    }
    out
}

/// What only `impact` counts, as the text head says it.
fn impact_gaps(limits: &serde_json::Value) -> String {
    let mut out = String::new();
    if let Some(n) = limits["unresolved_imports"].as_u64().filter(|n| *n > 0) {
        out.push_str(&format!(", {n} unresolved import(s) could name its files"));
    }
    if let Some(n) = limits["ambiguous_subtypes"].as_u64().filter(|n| *n > 0) {
        out.push_str(&format!(
            ", {n} subtype(s) extend a name several types carry"
        ));
    }
    out
}

/// The first line of a text answer: which snapshot, and how complete.
fn head_line(value: &serde_json::Value) -> String {
    let of = value["of"].as_str().unwrap_or("");
    let limits = &value["limits"];
    let mut head = format!("snapshot {}", of.get(..12).unwrap_or(of));
    if value["refreshed"].as_bool() == Some(true) {
        head.push_str(" (analysed now)");
    }
    match limits["complete"].as_bool() {
        Some(true) => head.push_str(" · complete"),
        Some(false) => head.push_str(&format!(
            " · NOT complete: {} unplaced call(s) could belong here{}{}{}",
            limits["unresolved_candidates"].as_u64().unwrap_or(0),
            impact_gaps(limits),
            if limits["snapshot_incomplete"].as_bool() == Some(true) {
                ", the analysis skipped files"
            } else {
                ""
            },
            if limits["truncated"]
                .as_array()
                .is_some_and(|t| !t.is_empty())
            {
                ", the list was cut"
            } else {
                ""
            },
        )),
        None => {}
    }
    head.push('\n');
    head
}

/// Every object of the answer that names a file and a line, in order.
fn collect_places<'v>(value: &'v serde_json::Value, out: &mut Vec<&'v serde_json::Value>) {
    match value {
        serde_json::Value::Array(items) => items.iter().for_each(|v| collect_places(v, out)),
        serde_json::Value::Object(fields) => {
            if fields.contains_key("file_path") && fields.contains_key("line_number") {
                out.push(value);
            } else {
                fields.values().for_each(|v| collect_places(v, out));
            }
        }
        _ => {}
    }
}

/// One place as text, and its excerpt under it.
fn place_line(place: &serde_json::Value) -> String {
    let file = place["file_path"].as_str().unwrap_or("");
    let line = place["line_number"].as_u64().unwrap_or(0);
    let name = ["qualified_name", "entity", "callee"]
        .iter()
        .find_map(|k| place[*k].as_str())
        .unwrap_or("");
    let mut out = format!("{file}:{line}  {name}");
    if let Some(resolution) = place["resolution"].as_str() {
        out.push_str(&format!("  [{resolution}]"));
    }
    if let (Some(relation), Some(base)) = (place["relation"].as_str(), place["base"].as_str()) {
        out.push_str(&format!("  {relation} {base}"));
    }
    out.push('\n');
    let excerpt = &place["excerpt"];
    if let (Some(from), Some(text)) = (excerpt["from"].as_u64(), excerpt["text"].as_str()) {
        for (at, code) in text.lines().enumerate() {
            out.push_str(&format!("{:>6} | {code}\n", from + at as u64));
        }
    } else if let Some(why) = excerpt["unavailable"].as_str() {
        out.push_str(&format!("       (no excerpt: {why})\n"));
    }
    out
}

/// The refusal for a name no declaration answers to.
fn no_such_entity(name: &str) -> Failure {
    Failure::refused(
        Refusal::EntityNotFound,
        format!("no declaration is named `{name}` in this snapshot; `muundo query search` lists the ones a word finds"),
    )
}

/// `muundo query entity`: what one declaration is, and where.
fn query_entity(args: QueryEntityArgs) -> Result<(), Failure> {
    let opened = open_index(&args.snapshot)?;
    let qualified = qualified_name(&opened.index, &args.name)?;
    let answer = muundo_core::index::entity(&opened.index, &qualified)
        .ok_or_else(|| no_such_entity(&args.name))?;
    emit_answer(&answer, &opened, &args.snapshot)
}

/// `muundo query callers` / `callees`: the graph around one declaration.
fn query_traverse(
    args: QueryTraverseArgs,
    direction: muundo_core::index::Direction,
) -> Result<(), Failure> {
    let opened = open_index(&args.snapshot)?;
    let qualified = qualified_name(&opened.index, &args.name)?;
    emit_cut_answer(
        &opened,
        &args.snapshot,
        args.bounds.max_items,
        |max_items| {
            let spec = muundo_core::index::QuerySpec {
                depth: args.bounds.depth,
                max_items,
                offset: args.bounds.offset,
            };
            muundo_core::index::traverse(&opened.index, &qualified, direction, &spec)
                .ok_or_else(|| no_such_entity(&args.name))
        },
    )
}

/// `muundo query impact`: what a change to a declaration or a file reaches.
fn query_impact(args: QueryTraverseArgs) -> Result<(), Failure> {
    let opened = open_index(&args.snapshot)?;
    emit_cut_answer(
        &opened,
        &args.snapshot,
        args.bounds.max_items,
        |max_items| {
            let spec = muundo_core::index::QuerySpec {
                depth: args.bounds.depth,
                max_items,
                offset: args.bounds.offset,
            };
            muundo_core::impact::impact(&opened.index, &args.name, &spec)
                .map_err(|e| name_refusal(&args.name, e))
        },
    )
}

/// `muundo query file`: what a file declares.
fn query_file(args: QueryFileArgs) -> Result<(), Failure> {
    let opened = open_index(&args.snapshot)?;
    emit_cut_answer(&opened, &args.snapshot, args.max_items, |max_items| {
        let spec = muundo_core::index::QuerySpec {
            depth: 1,
            max_items,
            offset: args.offset,
        };
        Ok(muundo_core::index::file_api(
            &opened.index,
            &args.path,
            &spec,
        ))
    })
}

/// `muundo query files`: every file the snapshot read, the walk of a tree too
/// large to ask for whole.
fn query_files(args: QueryFilesArgs) -> Result<(), Failure> {
    let opened = open_index(&args.snapshot)?;
    emit_cut_answer(&opened, &args.snapshot, args.max_items, |max_items| {
        let spec = muundo_core::index::QuerySpec {
            depth: 1,
            max_items,
            offset: args.offset,
        };
        Ok(muundo_core::index::files(&opened.index, &args.under, &spec))
    })
}

/// `muundo query summary`: the tree from above.
fn query_summary(args: QuerySummaryArgs) -> Result<(), Failure> {
    let opened = open_index(&args.snapshot)?;
    let answer = muundo_core::index::summary(&opened.index, args.top);
    emit_answer(&answer, &opened, &args.snapshot)
}

/// `muundo query search`: every declaration whose name holds every word.
fn query_search(args: QuerySearchArgs) -> Result<(), Failure> {
    let opened = open_index(&args.snapshot)?;
    emit_cut_answer(&opened, &args.snapshot, args.max_items, |max_items| {
        let spec = muundo_core::index::QuerySpec {
            depth: 1,
            max_items,
            offset: args.offset,
        };
        Ok(muundo_core::index::search(
            &opened.index,
            &args.words,
            &spec,
        ))
    })
}

/// `muundo query freshness`: is this snapshot still the tree it describes?
///
/// The cheap half of a verification, and it says so in every answer: only the
/// files the snapshot listed are re-read, so a file added since is invisible
/// here. `verify` is what answers the whole question.
fn query_freshness(args: QueryFreshnessArgs) -> Result<(), Failure> {
    let index = open_index(&args.snapshot)?.index;
    let limits = VerifyLimits::from_env()?;
    // The command line has no caller to disconnect and no timeout, so the token
    // is one that never trips. It exists so the engine has ONE hashing loop.
    let found = muundo_core::verify::freshness(
        &index.file_hashes,
        &args.root,
        limits.engine,
        &muundo_core::CancellationToken::new(),
    )?;
    let stale = !found.fresh;
    let out = json!({
        "of": index.snapshot_id,
        "repository_name": index.repository_name,
        "fresh": found.fresh,
        "checked": found.checked,
        "changed": found.changed,
        "missing": found.missing,
        "errors": found.errors,
        "caveat": found.caveat,
    });
    emit_response(&JsonResponse::success(&out), OutputFormat::Json)?;
    if stale {
        // A VERDICT, not a failure: the snapshot no longer describes the tree,
        // and a gate reads that from the exit code without parsing the answer.
        // No refusal code: the answer is `ok`, and it is no.
        process::exit(Outcome::No.exit_code());
    }
    Ok(())
}

/// `muundo snapshot`: keep an analysis, find it again, name it, prune it.
///
/// THE COST IS THE TREE, NOT THE ANSWER. Measured 2026-09-20: a bounded view
/// of a 259 000-line tree is 1 600x smaller than the report and takes the same
/// 3.9 seconds, because every question re-analyses. Reading a stored report
/// back is 0.14 s for 11 MB. This is what makes the second question cheap.
fn handle_snapshot(command: SnapshotCommand) -> Result<(), Failure> {
    match command {
        SnapshotCommand::Save(args) => snapshot_save(args),
        SnapshotCommand::List(args) => snapshot_list(args),
        SnapshotCommand::Show(args) => snapshot_show(args),
        SnapshotCommand::Ref(args) => snapshot_ref(args),
        SnapshotCommand::Prune(args) => snapshot_prune(args),
    }
}

/// Open the store a command names, or the one this machine uses.
fn open_store(arg: &StoreArg) -> Result<muundo_core::store::Store, Failure> {
    let dir = arg
        .store
        .clone()
        .unwrap_or_else(muundo_core::store::Store::default_dir);
    Ok(muundo_core::store::Store::open(dir)?)
}

/// A store failure, under the STORE's own code — the one HTTP and MCP answer
/// too, so a script reads the same token whatever it called. What belongs to
/// this surface is only what the failure means for the exit code.
///
/// Until 2026-10-19 the command line renamed them: a snapshot nobody stored
/// was `entity_not_found` and an unreadable store `output_failed`, where the
/// server said `snapshot_not_found` and `store_unavailable` for the same
/// thing.
impl From<muundo_core::store::StoreError> for Failure {
    /// Same code, command-line exit.
    fn from(error: muundo_core::store::StoreError) -> Self {
        use muundo_core::store::StoreErrorKind;
        let outcome = match error.kind() {
            // The answer is no: nothing is stored under that name.
            StoreErrorKind::NotFound => Outcome::No,
            // The reference, or the document, is the caller's to fix.
            StoreErrorKind::Ambiguous
            | StoreErrorKind::InvalidName
            | StoreErrorKind::InvalidReport
            | StoreErrorKind::TooLarge => Outcome::AskedWrongly,
            // The store could not be read or written.
            StoreErrorKind::Unavailable => Outcome::CouldNotAnswer,
        };
        Self {
            reason: error.code(),
            outcome,
            message: error.message().to_string(),
        }
    }
}

/// `muundo snapshot save`: analyse a tree (or take a report) and keep it.
fn snapshot_save(args: SnapshotSaveArgs) -> Result<(), Failure> {
    let store = open_store(&args.store)?;
    let report = match &args.report {
        Some(path) => {
            let limits = VerifyLimits::from_env()?;
            read_verification_report(path, &limits)?
        }
        None => run_analysis(
            args.root.clone(),
            &args.languages,
            None,
            AnalysisPlan::Full,
            false,
            &ResolverChoice::default(),
        )?,
    };
    let saved = store.save(&report, &args.root, args.label, args.revision)?;
    let named = match &args.ref_name {
        Some(name) => Some(store.set_ref(name, &saved.id).map(|_| name.clone())?),
        None => None,
    };
    let out = json!({
        "id": saved.id,
        // A snapshot already in the store was not written again: the same
        // inputs and the same engine give the same id and the same bytes.
        "reused": saved.reused,
        "path": saved.path.display().to_string(),
        "ref": named,
        "complete": report.is_complete(),
    });
    emit_response(&JsonResponse::success(&out), OutputFormat::Json)?;
    Ok(())
}

/// `muundo snapshot list`: what the store holds, and what points where.
fn snapshot_list(args: SnapshotListArgs) -> Result<(), Failure> {
    let store = open_store(&args.store)?;
    let refs: std::collections::BTreeMap<String, Vec<String>> =
        store
            .refs()?
            .into_iter()
            .fold(std::collections::BTreeMap::new(), |mut acc, (name, id)| {
                acc.entry(id).or_default().push(name);
                acc
            });
    let snapshots: Vec<serde_json::Value> = store
        .list()?
        .into_iter()
        .map(|meta| {
            json!({
                "id": meta.id,
                "root": meta.root,
                "created_at": meta.created_at,
                "engine": meta.engine,
                "label": meta.label,
                "revision": meta.revision,
                "bytes": meta.bytes,
                "refs": refs.get(&meta.id).cloned().unwrap_or_default(),
            })
        })
        .collect();
    let out = json!({ "store": store.dir().display().to_string(), "snapshots": snapshots });
    emit_response(&JsonResponse::success(&out), OutputFormat::Json)?;
    Ok(())
}

/// `muundo snapshot show`: what is recorded about one snapshot.
fn snapshot_show(args: SnapshotShowArgs) -> Result<(), Failure> {
    let store = open_store(&args.store)?;
    let meta = store.meta(&args.reference)?;
    emit_response(&JsonResponse::success(&meta), OutputFormat::Json)?;
    Ok(())
}

/// `muundo snapshot ref`: point a name at a snapshot.
fn snapshot_ref(args: SnapshotRefArgs) -> Result<(), Failure> {
    let store = open_store(&args.store)?;
    let id = store.set_ref(&args.name, &args.reference)?;
    let out = json!({ "ref": args.name, "id": id });
    emit_response(&JsonResponse::success(&out), OutputFormat::Json)?;
    Ok(())
}

/// `muundo snapshot prune`: keep the newest of each tree, and every base.
fn snapshot_prune(args: SnapshotPruneArgs) -> Result<(), Failure> {
    let store = open_store(&args.store)?;
    let pruned = store.prune(args.keep, args.max_age_days)?;
    let out = json!({
        "removed": pruned.removed,
        "freed_bytes": pruned.freed_bytes,
        // A name pins a snapshot against every policy: a comparison that works
        // today must not stop working because the tree was analysed again.
        "kept_pinned": pruned.kept_pinned,
    });
    emit_response(&JsonResponse::success(&out), OutputFormat::Json)?;
    Ok(())
}

/// `muundo diff`: what changed between two reports, and what to re-check.
///
/// It does NOT verify either document — `verify` does that, against a tree.
/// This compares what it is given, which is why both ids travel in the answer:
/// a claim here is only worth what the two snapshots behind it are worth.
fn handle_diff(args: DiffArgs) -> Result<(), Failure> {
    let declaration = match &args.declared {
        Some(declared) => Some(read_declaration(declared, args.format.as_deref())?),
        None => None,
    };
    let limits = VerifyLimits::from_env()?;
    let (before, after) = read_the_two_reports(&args, &limits)?;
    // ONE comparison, cut as many times as `--max-bytes` needs.
    let whole = muundo_core::diff::diff(
        &before,
        &after,
        &muundo_core::diff::DiffSpec {
            depth: args.depth,
            max_items: None,
        },
    );
    let out = fitted(args.max_bytes, args.max_items, |max_items, fit| {
        let mut report = match max_items {
            Some(max) => whole.cut_to(max),
            None => whole.clone(),
        };
        if let Some(declaration) = &declaration {
            let kept = max_items.unwrap_or(muundo_core::architecture::check::KEPT);
            report.architecture = Some(
                muundo_core::architecture::change::compare(&before, &after, declaration, kept)
                    .map_err(declaration_refused)?,
            );
        }
        rendered(&with_fit(&report, fit)?, OutputFormat::Json)
    })?;
    write_out(&out)?;
    Ok(())
}

/// The two reports a diff compares. `--before - --after -` reads both from
/// standard input, the earlier first, so a caller holding both in memory
/// writes neither to disk.
fn read_the_two_reports(
    args: &DiffArgs,
    limits: &VerifyLimits,
) -> Result<(AnalysisReport, AnalysisReport), Failure> {
    if args.before != "-" || args.after != "-" {
        let before = read_report_argument(&args.before, &args.store, limits)?;
        let after = read_report_argument(&args.after, &args.store, limits)?;
        return Ok((before, after));
    }
    let mut input = std::io::BufReader::new(std::io::stdin().lock());
    let mut one = |which: &str| {
        read_report_stream(bounded::OneDocument::new(&mut input), limits).map_err(|f| Failure {
            message: format!("{which} report on standard input: {}", f.message),
            ..f
        })
    };
    let before = one("the earlier")?;
    let after = one("the later")?;
    if bounded::more_than_whitespace(&mut input).map_err(|e| {
        Failure::refused(
            Refusal::InvalidInput,
            format!("cannot read standard input: {e}"),
        )
    })? {
        return Err(Failure::refused(
            Refusal::InvalidRequest,
            "standard input holds more than the two reports `--before -` and `--after -` \
             name"
                .to_string(),
        ));
    }
    Ok((before, after))
}

/// The largest answer `render` makes within `max_bytes`, or a refusal saying
/// that even an answer with every list emptied is larger.
fn fitted(
    max_bytes: Option<u64>,
    max_items: Option<usize>,
    render: impl FnMut(Option<usize>, Option<muundo_core::bounded::Fitted>) -> Result<Vec<u8>, Failure>,
) -> Result<Vec<u8>, Failure> {
    muundo_core::bounded::largest_within(max_bytes, max_items, render).map_err(|failure| {
        failure.unwrap_or_else(|| {
            Failure::refused(
                Refusal::AnswerTooLarge,
                format!(
                    "even with every list emptied the answer is larger than {} bytes",
                    max_bytes.unwrap_or_default()
                ),
            )
        })
    })
}

/// An answer as JSON, with what `--max-bytes` chose beside its fields.
fn with_fit(
    answer: &impl Serialize,
    fit: Option<muundo_core::bounded::Fitted>,
) -> Result<serde_json::Value, Failure> {
    let mut value = serde_json::to_value(answer).map_err(|e| {
        Failure::refused(
            Refusal::OutputFailed,
            format!("cannot encode the answer: {e}"),
        )
    })?;
    muundo_core::bounded::declare_the_fit(&mut value, fit);
    Ok(value)
}

/// The bytes the success envelope of `data` is written as.
fn rendered(data: &serde_json::Value, format: OutputFormat) -> Result<Vec<u8>, Failure> {
    let mut out = Vec::new();
    write_response(&mut out, &JsonResponse::success(data), format)?;
    Ok(out)
}

/// Write an answer already rendered.
fn write_out(bytes: &[u8]) -> Result<(), Failure> {
    use std::io::Write;
    let mut stdout = std::io::stdout().lock();
    stdout.write_all(bytes)?;
    stdout.flush()?;
    Ok(())
}

/// Read an architecture declaration, in the format `format` names or its
/// extension says.
fn read_declaration(
    declared: &str,
    format: Option<&str>,
) -> Result<muundo_core::architecture::Declaration, Failure> {
    use muundo_core::architecture::{self, Format};
    let format = match format {
        Some(name) => Format::named(name),
        None => Format::of_path(Path::new(declared)),
    }
    .ok_or_else(|| {
        Failure::refused(
            Refusal::InvalidRequest,
            format!(
                "`{}` names no declaration format; pass --format, one of {}",
                format.unwrap_or(declared),
                Format::names().join(", ")
            ),
        )
    })?;
    let max_input_bytes = strict_env_u64(
        "MUUNDO_MAX_INPUT_BYTES",
        DEFAULT_MAX_INPUT_BYTES,
        MIN_MAX_INPUT_BYTES,
    )
    .map_err(configuration_refused)?;
    let text = read_capped_input(declared, max_input_bytes, "architecture declaration")?;
    architecture::read(&text, format).map_err(declaration_refused)
}

/// `muundo architecture`: check a report against a declared architecture.
/// Exit 1 when a rule is violated, 3 when none is but one is not excluded —
/// "nothing is proven either way" — and 0 when every rule holds.
fn handle_architecture(args: ArchitectureArgs) -> Result<(), Failure> {
    use muundo_core::architecture::check;
    let declaration = read_declaration(&args.declared, args.format.as_deref())?;
    let limits = VerifyLimits::from_env()?;
    let report = read_report_argument(&args.report, &args.store, &limits)?;
    let max_items = args.max_items.unwrap_or(check::KEPT);
    let verdict =
        check::check_listing(&report, &declaration, max_items).map_err(declaration_refused)?;
    if let Some(path) = &args.draw {
        draw_architecture(path, &args.declared, &declaration, &verdict)?;
    }
    emit_response(&JsonResponse::success(&verdict), OutputFormat::Json)?;
    // A VERDICT, not a failure, as `verify`'s is: the envelope above is the
    // answer, and the exit code is what a gate keys on.
    match verdict.verdict {
        check::Outcome::Held => Ok(()),
        check::Outcome::Violated => process::exit(Outcome::No.exit_code()),
        check::Outcome::NotExcluded => process::exit(Outcome::CouldNotAnswer.exit_code()),
    }
}

/// Write the drawing `--draw` asked for. Never over the declaration itself:
/// a drawing reads back as it, and replacing a file a person wrote with one
/// muundo wrote is not what a flag beside a check should do.
fn draw_architecture(
    path: &Path,
    declared: &str,
    declaration: &muundo_core::architecture::Declaration,
    verdict: &muundo_core::architecture::check::Verdict,
) -> Result<(), Failure> {
    use muundo_core::architecture::{draw, Format};
    let format = Format::of_path(path)
        .filter(|f| {
            matches!(
                f,
                Format::Mermaid | Format::PlantUml | Format::Structurizr | Format::Markdown
            )
        })
        .ok_or_else(|| {
            Failure::refused(
                Refusal::InvalidRequest,
                "--draw writes a .mmd, .puml, .dsl or .md file",
            )
        })?;
    let same = |a: &Path, b: &Path| matches!((a.canonicalize(), b.canonicalize()), (Ok(x), Ok(y)) if x == y);
    if same(path, Path::new(declared)) {
        return Err(Failure::refused(
            Refusal::InvalidRequest,
            "--draw names the declaration itself; draw into another file",
        ));
    }
    let diagram = draw::draw(declaration, verdict, format).map_err(|problems| {
        let each: Vec<String> = problems.iter().map(ToString::to_string).collect();
        Failure::refused(Refusal::NotDrawable, each.join("; "))
    })?;
    std::fs::write(path, diagram).map_err(|e| {
        Failure::refused(
            Refusal::OutputFailed,
            format!("cannot write the drawing to {}: {e}", path.display()),
        )
    })
}

/// A declaration refused, every problem in the sentence with its own code.
fn declaration_refused(problems: Vec<muundo_core::architecture::Problem>) -> Failure {
    let each: Vec<String> = problems.iter().map(ToString::to_string).collect();
    Failure::refused(Refusal::InvalidDeclaration, each.join("; "))
}

/// `muundo install` / `uninstall`: what was written or removed, file by file.
fn handle_install(args: InstallArgs, present: bool) -> Result<(), Failure> {
    let agent = install::Agent::named(&args.agent).ok_or_else(|| {
        Failure::refused(
            Refusal::InvalidRequest,
            format!(
                "`{}` is no agent muundo installs into: claude or codex",
                args.agent
            ),
        )
    })?;
    if !args.dir.is_dir() {
        return Err(Failure::refused(
            Refusal::InvalidRoot,
            format!("{} is not a directory", args.dir.display()),
        ));
    }
    let done = if present {
        install::install(agent, &args.dir, args.dry_run)
    } else {
        install::uninstall(agent, &args.dir, args.dry_run)
    }
    .map_err(|e| Failure::refused(Refusal::InvalidRequest, e))?;
    let out = json!({ "dry_run": args.dry_run, "touched": done });
    emit_response(&JsonResponse::success(&out), OutputFormat::Json)?;
    Ok(())
}

/// `muundo verify`: check a report against a tree, and exit 1 when the answer
/// is no.
fn handle_verify(args: VerifyArgs) -> Result<(), Failure> {
    let limits = VerifyLimits::from_env()?;
    let report = read_verification_report(&args.report, &limits)?;

    // THE SAME ENGINE EVERY SURFACE RUNS. What is left here is what belongs to
    // a command line: where the document came from, what the operator's
    // environment allows, how a verdict is printed, and which exit code it
    // leaves.
    let verdict = muundo_core::verify::verify(
        &report,
        &args.root,
        args.workspace_base.as_deref(),
        limits.engine,
        // Nothing cancels a command line: it runs until it answers.
        &muundo_core::CancellationToken::new(),
    )?;

    emit_verification_verdict(&verdict)
}

/// A refusal from the verification engine, in the command line's own clothes.
///
/// The CODE does not change — `invalid_report`, `invalid_root` and
/// `verification_workload_too_large` are what `verify` has always answered, and
/// a script comparing them keeps working. Only the mapping moved.
impl From<muundo_core::verify::VerifyRefusal> for Failure {
    /// Same code, command-line clothes.
    fn from(refusal: muundo_core::verify::VerifyRefusal) -> Self {
        use muundo_core::verify::VerifyRefusalKind;
        let kind = match refusal.kind() {
            VerifyRefusalKind::InvalidReport => Refusal::InvalidReport,
            VerifyRefusalKind::InvalidRoot => Refusal::InvalidRoot,
            VerifyRefusalKind::WorkloadTooLarge => Refusal::VerificationWorkloadTooLarge,
            // A CANCELLATION IS THE ENGINE'S OWN CODE, not one of this surface's.
            // `cancelled` and exit 3 are what an interrupted ANALYSIS already
            // answers, and a caller must not learn two names for one event. A
            // command line has nobody to disconnect and no timeout, so it is only
            // reachable on the server and MCP surfaces — mapped here rather than
            // left to a wildcard, so a future kind cannot arrive unnoticed.
            VerifyRefusalKind::Cancelled => return Failure::engine(&muundo_core::Error::Cancelled),
        };
        Failure::refused(kind, refusal.message().to_string())
    }
}

/// The ceilings `verify` enforces, resolved from the environment BEFORE the
/// report is opened.
struct VerifyLimits {
    /// `MUUNDO_MAX_REPORT_BYTES`: how long the report document may be.
    max_report_bytes: u64,
    /// `MUUNDO_MAX_REPORT_NODES`: what the report may expand into while it is
    /// built.
    max_report_nodes: u64,
    /// What the engine enforces once the document is in hand:
    /// `MUUNDO_MAX_VERIFY_FILE_COUNT` and `MUUNDO_MAX_VERIFY_TOTAL_BYTES`.
    /// Two ceilings bound READING the document, two bound CHECKING it, and
    /// they belong to different layers — a server reads a body and hands the
    /// engine the same two the command line does.
    engine: muundo_core::verify::VerifyLimits,
}

impl VerifyLimits {
    /// Read the four limits, in this order; the first invalid one is the error.
    fn from_env() -> Result<Self, Failure> {
        // All three verification bounds are resolved BEFORE the report is opened.
        // These limits exist to bound work an UNTRUSTED report can demand; a
        // malformed value that quietly reverts to the default defeats exactly the
        // configuration an operator set to contain that report.
        let max_report_bytes = strict_env_u64(
            "MUUNDO_MAX_REPORT_BYTES",
            DEFAULT_MAX_REPORT_BYTES,
            MIN_MAX_REPORT_BYTES,
        )
        .map_err(configuration_refused)?;
        let max_files = strict_env_usize(
            "MUUNDO_MAX_VERIFY_FILE_COUNT",
            muundo_core::verify::DEFAULT_MAX_VERIFY_FILE_COUNT,
            MIN_MAX_VERIFY_FILE_COUNT,
        )
        .map_err(configuration_refused)?;
        let max_verify_total_bytes = strict_env_u64(
            "MUUNDO_MAX_VERIFY_TOTAL_BYTES",
            muundo_core::verify::DEFAULT_MAX_VERIFY_TOTAL_BYTES,
            MIN_MAX_VERIFY_TOTAL_BYTES,
        )
        .map_err(configuration_refused)?;
        // What the whole report may cost to BUILD, charged per node and per byte
        // while it is built. `MUUNDO_MAX_REPORT_BYTES` bounds the document; this
        // bounds what the document expands into, which is a different number and
        // the one an attacker controls.
        let max_report_nodes = strict_env_u64(
            "MUUNDO_MAX_REPORT_NODES",
            muundo_core::MAX_REPORT_NODE_BUDGET,
            MIN_MAX_REPORT_NODES,
        )
        .map_err(configuration_refused)?;
        Ok(Self {
            max_report_bytes,
            max_report_nodes,
            engine: muundo_core::verify::VerifyLimits {
                max_files,
                max_verify_total_bytes,
                // The COMMAND LINE replays under the same two numbers it hashes
                // under, which is what the verifier did before the replay had
                // limits of its own. A server reserves memory per request and
                // sets these from that reservation; a person running `verify`
                // has the whole machine.
                max_replay_total_bytes: max_verify_total_bytes,
                max_replay_file_count: max_files,
                max_replay_file_size: max_verify_total_bytes,
            },
        })
    }
}

/// Read the report `verify` checks, from `-` (stdin) or a named file, under
/// both the document-size and the structural limits.
fn read_verification_report(
    source: &str,
    limits: &VerifyLimits,
) -> Result<AnalysisReport, Failure> {
    let max_report_bytes = limits.max_report_bytes;
    let max_report_nodes = limits.max_report_nodes;
    // STREAMED, not materialised. `read_capped_input` would build the whole
    // report as a `String` first, and serde would then build the structure on
    // top of it: peak memory was the document twice over before a single claim
    // had been looked at. `CappedReader` carries the operator's limit into the
    // parse, so an oversized report stops the parse instead of being read
    // whole and rejected afterwards.
    // `AnalysisReport::from_reader`, not `serde_json::from_reader`: it installs
    // the cumulative structural budget, so a document that is inside every
    // per-collection cap and still enormous underneath one of them stops the
    // parse rather than finishing.
    if source == "-" {
        return read_report_stream(std::io::stdin(), limits);
    }
    {
        // Same no-follow / regular-file / live-handle checks as any other named
        // input; only the reading changes.
        let file = open_named_input(source, "AnalysisReport")
            .map_err(|e| Failure::refused(Refusal::InvalidInput, e))?;
        let meta = file.metadata().map_err(|e| {
            Failure::refused(
                Refusal::InvalidInput,
                format!("cannot stat AnalysisReport file {}: {e}", source),
            )
        })?;
        if meta.len() > max_report_bytes {
            return Err(Failure::refused(
                Refusal::ReportTooLarge,
                format!(
                    "AnalysisReport file {} is {} bytes, exceeding the {max_report_bytes}-byte \
                     limit (raise MUUNDO_MAX_REPORT_BYTES)",
                    source,
                    meta.len(),
                ),
            ));
        }
        // EITHER SHAPE. `analyze` writes the CLI envelope and the server
        // answers a bare report; both are things a user has on disk, and the
        // published quick start pipes the first straight into here.
        AnalysisReport::from_any_reader_with_limits(
            CappedReader::new(file, max_report_bytes),
            max_report_bytes,
            max_report_nodes,
        )
    }
    .map_err(|e| {
        Failure::refused(
            Refusal::InvalidReport,
            format!("Invalid AnalysisReport JSON: {}", e),
        )
    })
}

/// Read one report from a stream, under both limits.
///
/// TWO limits, because they bound two different things: how long the document
/// may be, and what it may expand into. They used to be one number — the
/// structural allowance capped the raw input too — so the smaller of the two
/// governed both and `MUUNDO_MAX_REPORT_BYTES` did nothing. A report muundo had
/// just written could be refused by it: the CLI's own output is indented, and
/// whitespace is document without being structure.
fn read_report_stream(stream: impl Read, limits: &VerifyLimits) -> Result<AnalysisReport, Failure> {
    AnalysisReport::from_any_reader_with_limits(
        CappedReader::new(stream, limits.max_report_bytes),
        limits.max_report_bytes,
        limits.max_report_nodes,
    )
    .map_err(|e| {
        Failure::refused(
            Refusal::InvalidReport,
            format!("Invalid AnalysisReport JSON: {}", e),
        )
    })
}

/// Print the verdict, and exit 1 when the answer is no.
fn emit_verification_verdict(verdict: &muundo_core::verify::Verdict) -> Result<(), Failure> {
    let resp = JsonResponse::success(verdict);
    emit_response(&resp, OutputFormat::Json)?;
    if !verdict.verified {
        // A VERDICT, not a failure: the command worked and the answer is no.
        // Its exit code is the one a gate fails the build on, and it is
        // deliberately NOT the code a broken check leaves — that one says
        // nothing was proven either way.
        process::exit(Outcome::No.exit_code());
    }
    Ok(())
}

/// `muundo info`: name, version, supported languages, and the host's OS and
/// architecture — and what the running program adds.
fn handle_info() -> Result<(), Failure> {
    let running = RUNNING.get();
    let (name, version) = running.map_or(("muundo", env!("CARGO_PKG_VERSION")), |r| {
        (r.name, r.version)
    });
    let mut info = json!({
        "name": name,
        "version": version,
        "description": "Muundo — a typed code graph, computed from the source",
        "supported_languages": Language::supported_names(),
        "language_modules": muundo_core::languages::registered_versions(),
        "system": {
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
        },
    });
    if let (Some(running), Some(data)) = (running, info.as_object_mut()) {
        add_program_info(running, data);
    }
    let resp = JsonResponse::success(&info);
    emit_response(&resp, OutputFormat::Json)?;
    Ok(())
}

/// Add what the running program answers to `info`'s `data`, after
/// `muundo`'s own keys and never in place of one.
fn add_program_info(running: &Running, data: &mut serde_json::Map<String, serde_json::Value>) {
    let Some(fields) = running.info else {
        return;
    };
    for (key, value) in fields(&running.matches) {
        data.entry(key).or_insert(value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_program_adds_its_subcommands_beside_every_one_of_muundo() {
        let program =
            Program::new("my-analyzer", "9.9.9").command(clap::Command::new("licence"), |_| 0);
        let command = command_line(
            program.name,
            program.version,
            &program.commands,
            &program.global_args,
            &program.hidden,
        );
        let names: Vec<&str> = command.get_subcommands().map(|c| c.get_name()).collect();
        for expected in [
            "licence",
            "analyze",
            "verify",
            "diff",
            "architecture",
            "info",
        ] {
            assert!(names.contains(&expected), "{expected} in {names:?}");
        }
        assert_eq!(command.get_name(), "my-analyzer");
        let matches = command
            .try_get_matches_from(["my-analyzer", "analyze", "--root", "."])
            .expect("muundo's own flags still parse");
        assert!(Cli::from_arg_matches(&matches).is_ok());
    }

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
        // rows out of order would still compile and print one refusal's code
        // for another. Every code is its variant's name in snake_case, so the
        // names check the order.
        for refusal in [
            Refusal::InvalidRequest,
            Refusal::MissingSubcommand,
            Refusal::InvalidRoot,
            Refusal::InvalidInput,
            Refusal::RequestTooLarge,
            Refusal::InvalidReport,
            Refusal::ReportTooLarge,
            Refusal::InvalidConfiguration,
            Refusal::VerificationWorkloadTooLarge,
            Refusal::EntityNotFound,
            Refusal::EntityAmbiguous,
            Refusal::InvalidDeclaration,
            Refusal::NotDrawable,
            Refusal::OutputFailed,
        ] {
            assert_eq!(
                refusal.code(),
                snake_case(&format!("{refusal:?}")),
                "{refusal:?}"
            );
        }
    }

    /// Every refusal this command line can answer is explained in the
    /// published reference, and no two are spelled the same.
    ///
    /// A code is a promise to whoever scripts around muundo: they compare it,
    /// branch on it, gate on it. One that comes out of the binary and appears
    /// nowhere in the documentation is a promise nobody can keep.
    #[test]
    fn every_refusal_code_is_in_the_published_reference() {
        let reference = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../docs/REFERENCE.md"),
        )
        .expect("the published reference is beside this crate");
        // Flattened: a phrase that wraps across two lines is one phrase to a
        // reader and two to a naive `contains`.
        let flat = reference.split_whitespace().collect::<Vec<_>>().join(" ");

        let mut seen = std::collections::HashSet::new();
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
            assert!(
                seen.insert(refusal.code()),
                "two refusals spell themselves `{}`",
                refusal.code(),
            );
        }
    }

    /// The exit codes are the published ones, and the two that a gate reads
    /// differently are different numbers.
    #[test]
    fn an_answer_of_no_is_not_the_same_number_as_could_not_answer() {
        assert_eq!(Outcome::No.exit_code(), 1);
        assert_eq!(Outcome::AskedWrongly.exit_code(), 2);
        assert_eq!(Outcome::CouldNotAnswer.exit_code(), 3);
        assert_eq!(
            Refusal::InvalidReport.outcome(),
            Outcome::AskedWrongly,
            "a report that will not parse proves nothing about the tree",
        );
        assert_ne!(
            Outcome::No.exit_code(),
            Refusal::InvalidReport.outcome().exit_code(),
            "both used to be 1, and a gate could not tell them apart",
        );
    }

    /// An engine failure keeps the ENGINE's code, and this surface decides only
    /// what it means for the caller's exit code.
    #[test]
    fn an_engine_failure_is_named_by_the_engine() {
        use muundo_core::Error;

        let too_big = Failure::engine(&Error::LimitExceeded {
            kind: muundo_core::LimitKind::TotalBytes,
            detail: "x".into(),
        });
        assert_eq!(too_big.reason, "workload_too_large");
        assert_eq!(
            too_big.outcome,
            Outcome::AskedWrongly,
            "the tree you pointed at is too big for the limits in force",
        );

        let outside = Failure::engine(&Error::RootOutsideContainment);
        assert_eq!(outside.reason, "root_outside_boundary");
        assert_eq!(outside.outcome, Outcome::AskedWrongly);

        let filter = Failure::engine(&Error::UnknownLanguageFilter("x".into(), "y".into()));
        assert_eq!(filter.reason, "unknown_language_filter");
        assert_eq!(filter.outcome, Outcome::AskedWrongly);

        // Anything else means muundo could not reach an answer — a gate must
        // not read it as "unchanged".
        for engine_error in [
            Error::VersionMismatch("x".into()),
            Error::IoError(std::io::Error::other("x")),
            Error::Cancelled,
            Error::GraphError("x".into()),
        ] {
            let failure = Failure::engine(&engine_error);
            assert_eq!(
                failure.outcome,
                Outcome::CouldNotAnswer,
                "{} must not look like a verdict",
                failure.reason,
            );
        }
    }

    /// The clamp, at the values that break the truncating version.
    ///
    /// Written as `buf.len().min(remaining as usize)`, a `remaining` of exactly
    /// 4 GiB truncates to 0 on a 32-bit target and the read takes nothing.
    /// These are numbers, so the rule is checkable on any host — a 64-bit
    /// machine cannot reproduce the truncation, and waiting for a 32-bit runner
    /// to notice is waiting for the defect to ship.
    #[test]
    fn the_take_window_never_truncates_a_large_allowance() {
        const FOUR_GIB: u64 = 1 << 32;

        // What the truncating version did, reproduced explicitly: these are the
        // allowances whose low 32 bits are zero.
        for allowance in [FOUR_GIB, FOUR_GIB * 2, FOUR_GIB * 7] {
            assert_eq!(
                (allowance as u32),
                0,
                "the fixture must be an allowance that truncates to zero",
            );
            assert_eq!(
                take_window(8192, allowance),
                8192,
                "a buffer must be filled whole when the allowance dwarfs it",
            );
        }

        // Above u32::MAX but not aligned — the same answer.
        assert_eq!(take_window(4096, u64::MAX), 4096);
        assert_eq!(take_window(4096, (u32::MAX as u64) + 1), 4096);

        // And the allowance still wins when it is the smaller of the two.
        assert_eq!(take_window(8192, 100), 100);
        assert_eq!(take_window(8192, 0), 0);
        assert_eq!(take_window(0, u64::MAX), 0);
    }

    /// The reader itself, with an allowance no 32-bit `usize` can hold.
    #[test]
    fn a_capped_reader_with_a_huge_allowance_still_reads() {
        let mut out = Vec::new();
        let mut reader = CappedReader::new(&b"content"[..], (u32::MAX as u64) + 1);
        std::io::Read::read_to_end(&mut reader, &mut out).expect("reads");
        assert_eq!(
            out, b"content",
            "an allowance above u32::MAX must not clamp the read to nothing",
        );
    }

    #[allow(
        unsafe_code,
        reason = "mkfifo(3) has no safe wrapper and is the only way to create the node this test refuses. The path is a `CString` that outlives the call, and the return code is checked."
    )]
    #[cfg(unix)]
    #[test]
    fn a_named_input_is_never_followed_through_a_symlink() {
        use std::io::Write;
        // `--input FILE` and `verify --report FILE` name a file the operator
        // chose. Opening it must not follow a final symlink: a link dropped in
        // a shared or world-writable directory would otherwise make the CLI
        // read whatever it points at, under the operator's own credentials.
        // The refusal has to come from the OPEN, not from a check before it —
        // a check-then-open can be raced.
        let dir = std::env::temp_dir().join(format!(
            "muundo-cli-nofollow-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let real = dir.join("real.json");
        let mut f = std::fs::File::create(&real).unwrap();
        f.write_all(b"{}").unwrap();
        drop(f);

        // A plain file opens.
        assert!(
            open_named_input(real.to_str().unwrap(), "request").is_ok(),
            "a regular file is what this is for",
        );

        // A symlink to that same file does NOT.
        let link = dir.join("link.json");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let err = open_named_input(link.to_str().unwrap(), "request")
            .expect_err("a symlinked input must be refused");
        assert!(
            !err.is_empty(),
            "and the refusal says which file it was about: {err}",
        );

        // A FIFO does not either: opening one blocks until a writer appears,
        // which is a hang the operator cannot tell from a slow analysis.
        let fifo = dir.join("pipe.json");
        let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        unsafe { libc::mkfifo(c.as_ptr(), 0o600) };
        assert!(
            open_named_input(fifo.to_str().unwrap(), "request").is_err(),
            "a FIFO named as an input must be refused, not waited on",
        );

        // A directory is not an input file.
        assert!(open_named_input(dir.to_str().unwrap(), "request").is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_published_input_caps_are_the_documented_sizes() {
        // These two numbers are the operator-facing contract: how big a
        // request and a report may be before the CLI refuses. They are
        // arithmetic, so an operator precedence slip turns 8 MiB into 9 KiB —
        // small enough to reject every real report — with nothing to show for
        // it but a refusal that looks like the file's fault.
        assert_eq!(
            DEFAULT_MAX_INPUT_BYTES,
            8 * 1024 * 1024,
            "8 MiB for a request"
        );
        assert_eq!(
            DEFAULT_MAX_REPORT_BYTES,
            512 * 1024 * 1024,
            "512 MiB for a whole-repo report",
        );
        // Deliberately an assertion between two CONSTANTS, which clippy flags
        // as always-true: that is the point. It fails the build the day
        // someone swaps the two values, and it says so next to the numbers
        // rather than in a comment nobody reads.
        #[allow(clippy::assertions_on_constants)]
        {
            assert!(
                DEFAULT_MAX_REPORT_BYTES > DEFAULT_MAX_INPUT_BYTES,
                "a report is the big one; swapping them refuses every real report",
            );
        }
    }

    #[test]
    fn json_request_plan_dispatches_fragility_to_the_fast_path() {
        assert_eq!(json_request_plan("fragility"), AnalysisPlan::Fragility);
        // Every command that reads full-plan collections stays on Full.
        for cmd in ["analyze", "metrics", "hotspots", "info", "anything-else"] {
            assert_eq!(json_request_plan(cmd), AnalysisPlan::Full, "{cmd}");
        }
    }

    #[test]
    fn json_fragility_plan_matches_full_verdict_and_skips_full_only_collections() {
        // Drive the SAME dispatch helper the JSON path uses, through the real
        // engine: the fragility plan must produce the identical verdict while
        // leaving the full-plan-only collections empty.
        let dir = std::env::temp_dir().join(format!(
            "muundo-json-frag-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("a.py"),
            "import b\n\ndef f(x):\n    if x:\n        return b.g()\n    return 0\n",
        )
        .unwrap();
        std::fs::write(dir.join("b.py"), "def g():\n    return 1\n").unwrap();

        let opts_for = |cmd: &str| AnalyzeOptions {
            root: dir.clone(),
            plan: json_request_plan(cmd),
            ..AnalyzeOptions::default()
        };
        let full = analyze(&opts_for("analyze")).unwrap();
        let fast = analyze(&opts_for("fragility")).unwrap();

        assert_eq!(full.fragility.score, fast.fragility.score);
        assert_eq!(full.fragility.level, fast.fragility.level);
        assert_eq!(full.fragility.risk_factors, fast.fragility.risk_factors);
        assert!(
            fast.call_edges.is_empty(),
            "fragility plan skips call edges"
        );
        assert!(fast.hotspots.is_empty(), "fragility plan skips hotspots");
        assert!(
            fast.metrics_by_entity.is_empty(),
            "fragility plan skips metrics"
        );
        assert!(
            fast.reachable_from_entry.is_empty(),
            "fragility plan skips reachability",
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_parse_ts_strategy_variants() {
        assert_eq!(
            parse_ts_strategy(Some("inversion")).unwrap(),
            TsStateflowStrategy::Inversion
        );
        assert_eq!(
            parse_ts_strategy(Some("INVERSION")).unwrap(),
            TsStateflowStrategy::Inversion
        );
        assert_eq!(
            parse_ts_strategy(Some("evidence")).unwrap(),
            TsStateflowStrategy::Evidence
        );
        assert_eq!(
            parse_ts_strategy(None).unwrap(),
            TsStateflowStrategy::Evidence
        );
        assert_eq!(
            parse_ts_strategy(Some("")).unwrap(),
            TsStateflowStrategy::Evidence
        );
        // A typo is REJECTED, not silently coerced to Evidence.
        let err = parse_ts_strategy(Some("bogus")).unwrap_err();
        assert!(err.contains("bogus"), "error must name the offending value");
    }

    #[test]
    fn test_parse_output_format_accepts_known_values() {
        assert_eq!(parse_output_format("json").unwrap(), OutputFormat::Json);
        assert_eq!(parse_output_format("JSON").unwrap(), OutputFormat::Json);
        assert_eq!(parse_output_format("pretty").unwrap(), OutputFormat::Json);
        assert_eq!(
            parse_output_format("compact").unwrap(),
            OutputFormat::Compact
        );
        assert_eq!(
            parse_output_format("compact-json").unwrap(),
            OutputFormat::Compact
        );
    }

    #[test]
    fn test_parse_output_format_rejects_unknown_values() {
        let err = parse_output_format("yaml").unwrap_err();
        assert!(err.contains("unsupported --output value"));
        assert!(err.contains("yaml"));
        assert!(parse_output_format("").is_err());
    }

    /// A writer that records the LARGEST single `write()` it receives and the
    /// total bytes, so a test can prove serialization streams in bounded chunks
    /// rather than one giant buffer.
    struct ChunkTracker {
        total: usize,
        max_chunk: usize,
    }
    impl std::io::Write for ChunkTracker {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.total += buf.len();
            self.max_chunk = self.max_chunk.max(buf.len());
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn large_report_streams_in_bounded_chunks_never_one_giant_buffer() {
        // A synthetic "report" far larger than any per-write chunk: 50k rows.
        let big: Vec<serde_json::Value> = (0..50_000)
            .map(|i| serde_json::json!({ "entity": format!("mod::fn_{i}"), "fan_out": i }))
            .collect();
        let resp = JsonResponse::success(&big);

        let mut tracker = ChunkTracker {
            total: 0,
            max_chunk: 0,
        };
        write_response(&mut tracker, &resp, OutputFormat::Json).unwrap();

        // The whole document is large…
        assert!(
            tracker.total > 1_000_000,
            "the encoded report is genuinely large: {}",
            tracker.total
        );
        // …yet no single write() carried anything close to it: serde streams
        // field-by-field. A `to_string`-then-print path would hand the sink the
        // ENTIRE document in one write.
        assert!(
            tracker.max_chunk < 64 * 1024,
            "serialization must stream in bounded chunks, largest write was {} bytes",
            tracker.max_chunk,
        );
    }

    #[test]
    fn test_serialize_with_compact_is_single_line() {
        let value = serde_json::json!({"a": 1, "b": [2, 3]});
        // Re-derive the same bytes emit_response streams, for the format assertions.
        let compact = serde_json::to_string(&value).unwrap();
        let pretty = serde_json::to_string_pretty(&value).unwrap();
        assert!(!compact.contains('\n'), "compact output must be one line");
        assert!(
            pretty.contains('\n'),
            "json/pretty output must be multi-line"
        );
    }

    /// The `-v` ladder is documented: none is warn, `-v` info, `-vv` debug,
    /// `-vvv` and beyond trace. A rung that falls through to the catch-all
    /// turns a request for one line into a firehose.
    #[test]
    fn each_verbosity_rung_selects_its_own_level() {
        assert_eq!(tracing_level(0), "warn");
        assert_eq!(tracing_level(1), "info");
        assert_eq!(tracing_level(2), "debug");
        assert_eq!(tracing_level(3), "trace");
        assert_eq!(tracing_level(255), "trace", "beyond the ladder stays trace");
    }

    /// The published defaults of a JSON request. A caller who omits `root` gets
    /// the current directory, and one who omits `top_n` gets ten hotspots —
    /// both documented, both invisible to a test that always sets them.
    #[test]
    fn the_json_request_defaults_are_the_documented_ones() {
        assert_eq!(default_root(), ".");
        assert_eq!(default_top_n(), 10);
        let req: JsonRequest =
            serde_json::from_str(r#"{"command":"analyze"}"#).expect("a minimal request parses");
        assert_eq!(req.root, ".");
        assert_eq!(req.top_n, 10);
        assert!(req.include_call_graph);
        assert!(req.include_doc_coverage);
    }

    /// The verification caps are a CONTRACT: they are documented as the
    /// defaults an operator overrides with MUUNDO_MAX_VERIFY_*. An arithmetic
    /// slip turning 8 GiB into 8 MiB refuses honest reports, and one turning
    /// 64 KiB into 65 bytes makes every hash crawl — neither shows up as a
    /// failure, only as behaviour nobody can explain.
    #[test]
    fn the_published_verification_caps_are_the_documented_values() {
        // The engine owns the two the operator raises; the table below is what
        // the operator reads, and it is published from this crate.
        assert_eq!(
            muundo_core::verify::VERIFY_HASH_BUF_BYTES,
            65_536,
            "64 KiB streaming buffer"
        );
        assert_eq!(
            muundo_core::verify::DEFAULT_MAX_VERIFY_TOTAL_BYTES,
            8_589_934_592,
            "8 GiB"
        );
        assert_eq!(muundo_core::verify::DEFAULT_MAX_VERIFY_FILE_COUNT, 200_000);

        // AND THE NUMBER A READER IS GIVEN IS THIS NUMBER. Pinning a constant
        // to itself proves it did not change by accident; it says nothing
        // about the table an operator actually reads, which is where the value
        // has to be right. One of them was published as 100 000 against a
        // 200 000 constant, in a table that was not even rendering as a table.
        let reference = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../docs/REFERENCE.md"),
        )
        .expect("the published reference is beside this crate");
        let flat = reference.split_whitespace().collect::<Vec<_>>().join(" ");
        for (variable, published) in [
            ("MUUNDO_MAX_REPORT_BYTES", "512 MiB"),
            ("MUUNDO_MAX_REPORT_NODES", "64 Mi"),
            ("MUUNDO_MAX_VERIFY_FILE_COUNT", "200 000"),
            ("MUUNDO_MAX_VERIFY_TOTAL_BYTES", "8 GiB"),
        ] {
            assert!(
                flat.contains(&format!("`{variable}` | {published} |")),
                "the reference does not publish {variable} as {published}",
            );
        }
        // The values above, as the constants spell them.
        assert_eq!(DEFAULT_MAX_REPORT_BYTES, 512 * 1024 * 1024);
        assert_eq!(muundo_core::MAX_REPORT_NODE_BUDGET, 64 * 1024 * 1024);
    }

    /// A source of EXACTLY the cap fits: the published limit is the largest
    /// input that works, not the smallest that fails. And the one extra byte
    /// the read is allowed is what tells "fits exactly" from "is larger" —
    /// without it an oversized input is truncated and analysed as complete.
    #[test]
    fn an_input_of_exactly_the_cap_fits_and_one_byte_more_does_not() {
        let mut buf = Vec::new();
        assert!(
            read_capped_stream(&b"0123456789"[..], 10, &mut buf).unwrap(),
            "ten bytes under a ten-byte cap fits",
        );
        assert_eq!(buf, b"0123456789", "and every byte of it is read");

        let mut buf = Vec::new();
        assert!(
            !read_capped_stream(&b"01234567890"[..], 10, &mut buf).unwrap(),
            "eleven bytes under a ten-byte cap does not fit",
        );

        // The empty source and a cap of zero are the degenerate ends.
        let mut buf = Vec::new();
        assert!(read_capped_stream(&b""[..], 0, &mut buf).unwrap());
        let mut buf = Vec::new();
        assert!(!read_capped_stream(&b"x"[..], 0, &mut buf).unwrap());

        // The other end. `u64::MAX + 1` wraps to 0, `take(0)` reads nothing,
        // and `0 <= u64::MAX` then reports that an empty buffer fit: the
        // largest limit expressible gave the emptiest possible read.
        let mut buf = Vec::new();
        assert!(
            read_capped_stream(&b"content"[..], u64::MAX, &mut buf).unwrap(),
            "an unlimited cap must accept the input",
        );
        assert_eq!(
            buf, b"content",
            "and must actually READ it, not wrap to a zero-length take",
        );
    }

    /// A JSON request answers questions, and every answer must survive the
    /// mapping into engine options. A field that falls back to the default
    /// reverses the caller: "no call graph" gets one, and `fragility` runs the
    /// whole pipeline it exists to skip.
    #[test]
    fn a_json_request_maps_every_answer_it_gave() {
        let req: JsonRequest = serde_json::from_str(
            r#"{"command":"fragility","include_call_graph":false,"include_doc_coverage":false,
                "languages":["rust"]}"#,
        )
        .expect("the request parses");
        let opts = json_analyze_options(&req, std::path::PathBuf::from("."))
            .expect("the mapping succeeds");
        assert!(
            !opts.include_call_graph,
            "the caller refused the call graph"
        );
        assert!(
            !opts.include_doc_coverage,
            "the caller refused doc coverage"
        );
        assert_eq!(opts.languages, vec!["rust".to_string()]);
        assert!(
            matches!(opts.plan, AnalysisPlan::Fragility),
            "a fragility request takes the fast plan it exists for",
        );

        // And the opposite request keeps the opposite answers.
        let full: JsonRequest = serde_json::from_str(r#"{"command":"analyze"}"#).expect("parses");
        let opts = json_analyze_options(&full, std::path::PathBuf::from(".")).unwrap();
        assert!(opts.include_call_graph);
        assert!(matches!(opts.plan, AnalysisPlan::Full));
    }

    #[allow(
        unsafe_code,
        reason = "fcntl(2) with F_GETFL/F_GETFD only READS the flags of a descriptor this test owns; it writes nothing and cannot invalidate the handle."
    )]
    /// The flags on a named input handle ARE the guard: `O_NONBLOCK` so a FIFO
    /// swapped in after the stat cannot park the process forever on the open,
    /// `O_CLOEXEC` so the handle does not leak into a child. (`O_NOFOLLOW` is
    /// an open-time flag and leaves no trace on the handle, so it cannot be
    /// asserted here — the symlink refusal above it can.)
    #[cfg(unix)]
    #[test]
    fn a_named_input_handle_carries_the_flags_that_are_its_guard() {
        use std::os::unix::io::AsRawFd;
        let dir =
            std::env::temp_dir().join(format!("muundo_named_input_flags-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create the dir");
        let path = dir.join("input.json");
        std::fs::write(&path, b"{}").expect("write the file");

        let f = open_named_input(path.to_str().unwrap(), "report").expect("a regular file opens");
        let fd = f.as_raw_fd();

        let status = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        assert!(status >= 0, "F_GETFL on the handle");
        assert!(
            status & libc::O_NONBLOCK != 0,
            "O_NONBLOCK: without it a FIFO swapped in after the stat parks the process forever",
        );

        let descriptor = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        assert!(descriptor >= 0, "F_GETFD on the handle");
        assert!(
            descriptor & libc::FD_CLOEXEC != 0,
            "FD_CLOEXEC: without it the handle leaks into every child process",
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
