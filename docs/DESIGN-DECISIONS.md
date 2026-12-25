# Muundo — Design Decisions

Deliberate "no"s — things that look like missing features but are refusals on
purpose. Each one has a specific reason static analysis cannot do better
without either executing user code or building a full language-semantics
engine, which Muundo declines to add.

These are **not** TODOs or deferred work. Do not silently patch them with
heuristics. If a real project hits one and needs it fixed, open an issue with a
repro so we can implement the proper thing rather than a lossy approximation.

The figures of the current engine are in
[What has been measured](MEASUREMENTS.md).

## Import resolver — static-only limitations

`core/src/parser/import_resolver.rs` resolves imports per-language at a purely
static level. The following behaviors are out of scope by design, and none of
them is silent: each import edge says `outside` for what this analysis does not
follow, `unresolved` for a name this tree claims and nothing answers to, and
`in_tree` with the file for the rest.

### TypeScript / JavaScript

- **Wildcard collisions**: when several `paths` entries match one target, the
  most specific one decides — an exact pattern beats a wildcard, and among
  wildcards the longest literal prefix wins — and only that pattern's
  substitutions are tried. If none of them exists, resolution fails rather than
  falling back to a less specific pattern, which is what `tsc` does.
- **`node_modules` / third-party packages**: intentionally out of scope as
  ENTITIES. Structural rules reason about *user* code; resolving into
  `node_modules` would bloat the graph with tens of thousands of library
  entities for zero value to those rules. Call edges carry the raw callee name
  (`express.Router`, `hono.get`), which is sufficient for pattern-based rules.
  What a library DECLARES is read on request: `--python-env` and
  `--typescript-lib` read the types of what the project imports, to judge the
  project's own calls, and add no node.
- **`extends` packaged in node_modules** (e.g. `"extends": "@tsconfig/node18/tsconfig.json"`):
  only relative/absolute `extends` paths are followed. Package-resolved
  extends would require traversing node_modules, which is declined above.

### Python

- **Dynamic `__init__.py` re-exports** (`__all__` computed at runtime,
  `globals().update(...)`, star-imports from namespace packages): impossible
  to follow statically. `from pkg.submod import X` resolves directly to
  `pkg/submod.py`, which works for the vast majority of real code. Star-imports
  that rely on runtime package structure are not traced.
- **`.pth` files and editable installs**: not read. If a project puts its
  package root behind an editable install only, the resolver will miss it
  until a `pyproject.toml` / `setup.py` surfaces the layout.
- **Implicit relative imports (Python 2 style)**: not supported — Python 3
  mandates explicit relative (`from .foo import bar`), which is handled.

### Rust

- **`pub use` chain depth = 1**: one hop through `lib.rs` / `mod.rs` is
  followed. Deeper hub-chains (`mod.rs` re-exporting from another `mod.rs`) are
  not chased, to avoid runaway traversal on generated code.
- **Glob re-exports (`pub use foo::*`)**: not chased. The set of names is only
  knowable after resolving every item in `foo`, which inverts the resolver's
  direction. `pub use foo::Bar` is handled.

## What a call edge says

### A call edge names what the source decides; what may run is the graph's

A call edge names the target the written source decides, and nothing else.
Where several targets may run — the overrides of a method, the impls of a
trait, the method `getattr` picks, the callables each caller passes — the edge
does not list them. Every target named is an answer that is either right or
wrong, and a list of candidates is a guess presented as one.

What may run is the graph's, in `core/src/dispatch.rs`: a declared method
reaches its implementations, a class's constructors are inherited in the
source's order (Python's MRO), and an instance method reaches its class's
constructor. Reachability, impact and diff follow those links; `call_edges` and
the fans do not hold them, so a consumer counting edges sees fewer. Keeping the
fan-out in the edges and marking it was rejected: it is the same answer under
another name, and every reader of `call_edges` would have to know the mark.

A report is the same bytes for the same tree: `call_edges` is in one total
order.

### A callee is a name, and an expression is not one

The callee of a call is the name of what it reaches, cut to the segment after
its last top-level separator with type arguments dropped, and applied after
resolution — the resolver reads the receiver out of the written text, so
cutting first would take away what it works from. What cannot be read as a name
(an immediately-invoked closure) is handed back as written: a name invented
for it would put something in the graph that names nothing.

### A call whose receiver and name this tree never declares has left it

`Console.WriteLine(text)` is `outside` where neither `Console` nor
`WriteLine` is declared in the tree. This applies only where the call writes a
receiver. A bare name may reach anything the language makes visible without
writing it down — a base class's member, a `use`d package, an overload set — so
an unknown bare name says only that this analysis did not find it, and stays
`undetermined`.

### A call left open says why

Every `undetermined` edge carries `open_reason`, one of thirteen published
codes naming the piece of evidence that was missing: `_unknown` where muundo
does not know a type, `_not_declared` where no file declares a name, and the
rest name a construct (`implicit_call`, `computed_name`, `eval`). It never
changes the resolution, and the codes will not be renamed.

A C or C++ call left open whose name is a function-like macro of the tree is
answered `macro`, naming the `#define`. A macro is a call the source writes and
no compiler sees: dropping them would leave "who uses this macro" with no
answer and nothing saying why.

### An edge says which rule placed it

`resolution` says what became of a callee (`in_tree`, `outside`, `unresolved`,
`undetermined`); `placed_by` says which family of rule decided it, as a stable
token. A consumer who needs certainty keeps the families measured at 1.000 on
its language and treats the rest as leads. A family's precision is a fact
about what was read, measured against a compiler; a confidence number would be
invented. A family is read over the population it answers on —
`nothing_declares_it` only ever says `outside`, so it is judged only where the
oracle sees the target leave the tree.

### A report says what the source wrote, where resolution replaced it

`CallEdge.wrote` holds the token the source wrote on the edges where
resolution replaced it (`express()` reaches `createApplication`), and is absent
on every other edge. Anything that reads a report back against the source needs
both the declaration reached and the token on the line.

### A language answers for some names

A bare call to a name the language itself answers for — Go's `len`, Kotlin's
`listOf`, a test runner's `describe`, ArkUI's `$r` — leaves the tree where the
tree declares no such name and the call writes no receiver. The lists are data,
in `core/data/builtins/`, one file per language, each naming the source and
version it follows.

## Report semantics

### Boundary contracts — the names are fixed at 0.1.0

`boundary_contracts[]` and its five fields — `kind`, `method`, `value`,
`file_path`, `line_number` — with the kinds `http_route` and `database_table`
are a published contract from 0.1.0: a migration checker pairs a Java tree
with its Kotlin port on them, and a rename would silently turn every pair
into two findings. `docs/REFERENCE.md` describes each field and kind, and
`the_boundary_contract_is_published` fails when a field or kind is not
described there. A new kind may be added; a consumer is told to skip one it
does not know.

### Entity identity — overloaded methods stay merged

`qualified_name` is `file::Scope::…::name`, built from purely syntactic facts.
It distinguishes entities by lexical scope, but two overloaded methods in one
class — same name, different signatures — share one `qualified_name` and are
merged into a single node (one metrics entry, one call-graph node).

Muundo is a syntactic extractor. Routing a call `foo(x)` to `foo(int)` rather
than `foo(String)` needs the static type of `x`, which is a per-language type
checker and lives in the consuming application. Making overload names distinct
inside muundo would break call-edge resolution (`by_name["foo"]` becomes
ambiguous) unless arity were threaded through the whole resolver, and it still
could not tell same-arity overloads apart. A consumer that cares groups the
methods with the same `qualified_name` and disambiguates them for its own
purpose.

### No `is_sanitizer` flag

Whether a function clears taint, and for which sink family (`html.escape`
neutralises an XSS context but not a SQL sink), is domain knowledge applied at
the call site, in the consumer's taint tracker. Muundo classifies definitions
by name and has no sink context, so a user `def clean` was indistinguishable
from `bleach.clean`, and a context-free bool read downstream suppresses
findings it cannot warrant. The field is gone: muundo emits syntactic facts
only. Same rule as overloads — muundo does not carry semantics it cannot
soundly compute.

### Field parity across languages

Every field of the model is filled by every extractor whose language HAS the
construct. An empty field means the language lacks the construct, not that the
extractor skipped it: Rust and Go have no exceptions, Go, Java and Ada have no
`async` keyword, Ada has no regex in its standard library. Those cells are not
gaps, and filling them would invent a meaning the language does not have.

### Two scores, because the first one measures mostly documentation

`fragility` weighs file fan-out and import cycles at 60 % and
`1 - doc_coverage` at 40 %, so on real code nearly all of its value is the
documentation term. It is a published field with consumers, and a score that
quietly starts meaning something else is worse than a score that is wrong in a
known way, so a second index was added rather than the first rebalanced.

`risk_index` weighs complexity 0.35, coupling 0.25, documentation 0.25 and
cycles 0.15, publishes all four components individually, and is re-derived
from published fields alone by `core/tests/suite/report_arithmetic.rs`. Its
normalisers are set from measured ranges: coupling saturates at a fan-out of 4,
cycles at 3, the worst function at complexity 40, and the share of functions
above complexity 10 at 5 %. It is `None`, never a fabricated number, when its
inputs were not measured (the `fragility` fast plan skips cyclomatic metrics,
and doc coverage can be switched off).

### Production scores beside whole-tree scores

Tests are most of a tree, and a test whose name is already a sentence carries
no doc comment, so the documentation term measures the tests more than the
code. The report therefore says which entities are not production code and
repeats the two scores without them. One rule decides "not production", the
one the entry-point classifier already used — tests, specs, fixtures and
examples by path, Rust inline tests by attribute — through one function,
`reachability::non_production_reason`, and the reason (`path` or
`test_attribute`) is published beside the verdict. The whole-tree fields keep
their meaning; coupling and cycles are not recomputed, because they are
measured between files and a cycle through a test file is still a cycle.

### What the analysis decided is published, not only what it scored

An answer this engine computes for its own arithmetic is published beside the
arithmetic: the import resolution (not only the raw specifier), the
documentation verdict per entity, the files that form each cycle. A score is a
summary of something, and a consumer who trusts the score will eventually need
the something. The counterpart is that a field nobody fills is removed rather
than kept as a promise.

### Complete, incomplete, or no answer

`completeness` carries `state` and each gap counted under the code a script
branches on, so a gate does not have to read both `skipped_files` and
`partial_analysis`. It is derived: `verify` refuses a report whose summary its
lists contradict. "Unable to answer" is not a third state of a report: an
analysis that could not answer returns no report, its refusal carries a
`reason`, and the command exits `3`.

### `impact`: a subtype is listed only on evidence

A source writes the name of what it extends, not its file. When one type of
the tree carries that name, that is the base; when several do, a subtype is
listed only if its file imports the base's file. Every other candidate is
counted in `ambiguous_subtypes`, as an unplaced call is counted in
`unresolved_candidates`, and an `unresolved` import spelled like a file asked
about is counted in `unresolved_imports`. Either count makes the answer
`complete: false`.

### The parse cache keeps a file's facts, never an answer built from them

What is kept is what one file says about itself: its entities, its calls as
written, its imports, its symbol table. Resolving a call against another file,
the graph and the metrics run again in full, because an edit to one file
changes what an unedited file resolves to. That is what lets the cache be on by
default: it cannot give a different report, and the test
`the_parse_cache_changes_nothing_but_time.rs` holds it to the same report cold,
filled, warm and after an edit. The cache key is a digest of muundo's own
source, the vendored grammars and `Cargo.lock`, not the version, so a changed
parser never reads yesterday's extraction. `MUUNDO_PARSE_CACHE=off` turns it
off; `verify` never reads through it. Resolver answers and whole reports are
kept too, each with the record of what it read, and served again only where
nothing it read has moved; see the Reference.

### A verification covers the configuration, or it is not a verification

`verify` answers "does this tree still match this report". The configuration
that resolved the imports (`tsconfig.json`, `jsconfig.json`, `go.mod`,
`composer.json`) is an input, hashed like source, because repointing one alias
changes every edge that crossed it while every source byte stays what it was.
A report also records, per directory of TypeScript or JavaScript source, the
places the walk looked and found nothing, and `verify` checks they are still
empty: a `tsconfig.json` dropped into a source directory becomes the nearest
one for everything under it.

The evidence is derived, not trusted: which directories must carry a record
follows from the source the report lists, and a record that is missing,
duplicated or shortened is refused as unverifiable. Where the containment
boundary is wider than the analysed root (as in the HTTP server), the governing
configuration can sit above the root and the report cannot name it, so `verify`
refuses rather than answer a narrower question than the one asked. Such a
report is verifiable from the root that contains the configuration.

### Where precision is counted

The bench's precision is one strict rate over muundo's answers: of the distinct
in-tree targets muundo placed at the sites the oracle judged, the share the
oracle confirms there. There is no second "candidate edges" rate and no
leniency for an answer that names several targets. The method is in
[What has been measured](MEASUREMENTS.md).

### The report schema is 0.1.0

The first published schema is `0.1.0`. A published muundo-core pins the
tree-sitter runtime and every grammar to an exact version (`=x.y.z`), so the
versions a report gives in `grammar_versions`, the snapshot id and the parse
cache digest are the same whatever the consumer's lock.

## Containment and refusals

### Containment — the root is proven, the traversal is not handle-pinned

Two acts, and only the first is atomic.

The analysis root is canonicalized and proven to sit inside the containment
boundary before anything is opened, and its filesystem identity — `(device,
inode)` on Unix, the volume serial and file index on Windows — is captured then
and compared again immediately before the walk. A root that was replaced between
those two moments is refused.

The walk itself takes a PATH. `ignore::WalkBuilder`, and `walkdir` beneath it,
accept no directory handle to anchor traversal to, so the instant between the
last comparison and the first `openat` is not covered. Closing it would mean
writing the traversal ourselves against a pinned handle — `openat`-relative on
Unix, a handle plus `NtQueryDirectoryFile` on Windows. That is a different
traversal, not a stricter check, and it would replace a well-tested dependency
with our own directory walker for a window that the next paragraph already
makes harmless to the OUTPUT.

**What is guaranteed regardless: every file the walk yields is canonicalized and
re-checked against the boundary before it is admitted.** A replacement mid-walk
changes which files are offered; it cannot change which are accepted. No file
outside the boundary is read, hashed, or named in a report.

So the precondition is stated rather than assumed: **the root must stay put for
the duration of the walk.** A root on storage a third party can mutate while the
analysis runs is outside what the traversal half can promise. The engine records
the precondition in `resolve_and_contain_root`, the published reference repeats
it, and a test fails the build if the two ever stop saying the same thing —
because a guarantee that exists only in the code is one a reader cannot rely on,
and one that exists only in the documentation is worse.

### A nested mount stops the walk, and the report says so

A mount inside the analysed tree is storage the caller did not name. On a
network mount the traversal precondition above does not hold at all, so
descending into it would analyse a tree nobody asked for under a guarantee that
does not cover it. Discovery therefore stops at the boundary by default.

**Stopping is the safe half; stopping silently is not.** `ignore`'s own
`same_file_system` prunes without a word, and a report that describes a subset
of the tree while claiming to describe the tree is worse than one that admits
the gap — a consumer branching on `is_complete()` would have been told nothing.
So the pruning is done with `filter_entry`, which prunes AND records: each
boundary reaches `skipped_files` under its root-relative path, raises a
`file_discovery` note, and makes `is_complete()` answer false.

`AnalyzeOptions::cross_filesystem` analyses through, for a project deliberately
spread across mounts. `muundo-server` sets it exactly when
`MUUNDO_ALLOW_SHARED_WORKSPACE` accepts the storage — a deployment that has
accepted a boundary it cannot vouch for has, by the same act, accepted the ones
nested inside it.

Per-file containment is untouched in both modes: every file is resolved and
checked against the boundary before it is read.

### Only a proven containment event is a containment event

A guarded open can fail for many reasons, and only a policy firing is a
containment refusal. `ELOOP` from an `O_NOFOLLOW` open keeps its code; on
Windows the guard returns a typed error, because a reparse point, an
out-of-root handle and an ordinary ACL denial are all `PermissionDenied`. A
path that no longer resolves is `unresolvable_path`, one this process may not
read is `unreadable`, and neither is a security event: the file is missing from
the report, the report says so, and the analysis carries on. A configuration
candidate that exists and cannot be used (a symlink to nothing) is a
degradation named in `partial_analysis`, not an empty place.

### A refusal says which refusal, and never where the server keeps its files

Every refusal carries a stable code beside its sentence (`invalid_root`,
`workload_too_large`, `containment_escape`), so a caller never matches English
prose. The codes for what the engine refuses come from the engine, so one
failure is called one thing on the command line, over HTTP and inside a report.
The sentence is path-free by construction: each engine failure has a fixed
public sentence, and the interpolated one goes to the log. The command line
splits its exit code three ways: `1` the answer is no, `2` the invocation is
wrong, `3` muundo could not answer; a build gate must not read the last two as
the first.

### `.h` belongs to the language its content says

C and C++ share the extension and the extension table gives it C. Discovery
therefore admits a `.h` file under either filter, the content settles the
language during the parse, and the filter is applied again to the answer.
Naming either language never means "and some of the other one".

## Resource limits

### Analysis resource budgets — bounded by default, env-overridable

Analysis caps its workload on purpose so a hostile or accidentally huge tree
cannot exhaust memory. `collect_source_files()` checks file metadata **before**
reading/parsing: a file larger than `max_file_size` is skipped (recorded in
`skipped_files` with an explicit reason and the walk continues), while breaching
`max_total_bytes` or `max_file_count` is a hard `Error::LimitExceeded` — the
server maps it to **413 Payload Too Large**. The limits live on `AnalyzeOptions`
with named-const defaults in `core/src/analyzer.rs`; the server reads the env
overrides at startup.

The Python `MuundoAnalyzer` constructor takes the limits as optional keyword
arguments — `MuundoAnalyzer(root, languages=…, ts_stateflow_strategy=…,
max_total_bytes=…, max_file_count=…, max_file_size=…, max_call_text_bytes=…)` —
each defaulting to the engine const. A byte or file-count breach stays a hard
`LimitExceeded` on this path too: a **global** resource ceiling truncates to a
non-deterministic surviving subset, so it is refused (fail-closed), never
served as a partial report. Only **localized, bounded** partiality (state-flow
pairs truncation, doc-coverage degeneracy, a malformed `tsconfig`, a
filesystem walk error) degrades with a note.

| Env var | Default const | Default value |
|---|---|---|
| `MUUNDO_MAX_FILE_SIZE` | `DEFAULT_MAX_FILE_SIZE` | 2 MiB |
| `MUUNDO_MAX_TOTAL_BYTES` | `DEFAULT_MAX_TOTAL_BYTES` | 512 MiB |
| `MUUNDO_MAX_FILE_COUNT` | `DEFAULT_MAX_FILE_COUNT` | 50 000 |
| `MUUNDO_MAX_CALL_TEXT_BYTES` | `DEFAULT_MAX_CALL_TEXT_BYTES` | 64 MiB (per file) |
| `MUUNDO_ANALYZE_MAX_CONCURRENT` | — | 4 (concurrent `/analyze` requests) |
| `MUUNDO_ANALYZE_TIMEOUT_SECS` | — | 60 (per-request deadline) |
| `MUUNDO_MAX_SERVER_BYTES` | `DEFAULT_MAX_SERVER_BYTES` | 4 GiB (server-wide memory budget) |
| `MUUNDO_RSS_AMPLIFICATION` | `DEFAULT_RSS_AMPLIFICATION` | 160 (retained bytes / source byte) |

`MUUNDO_MAX_REPORT_BYTES` is how long a report document may be;
`MUUNDO_MAX_REPORT_NODES` is what it may expand into, charged per node and per
byte of every string kept. They bound two different things and are two limits:
whitespace is document without being structure.

### Code built to be slow — bounded by levels and bytes, never by time

A file well under `max_file_size` can still be built so that reading it never
ends. Three shapes are bounded:

- **Nesting.** A file whose syntax tree goes deeper than 10 000 levels
  (`MAX_NESTING`) is skipped after parsing, before any extraction, as
  `nested_too_deep`. Code inside a Rust macro counts once muundo reads it as
  code.
- **Call chains.** Each call records the text of what it calls, and in
  `x.a().b().c()` that text is the whole chain before the call, so the text a
  file keeps grows with the square of the chain. Each file has a budget,
  `max_call_text_bytes`: a call past it keeps only its own name behind `<cut>`,
  and the file is named in `partial_analysis` as `call_text_budget`.
- **Long runs of invalid code.** Recovery from a long run of invalid code is
  linear in the tree-sitter runtime muundo pins (0.27), not quadratic as in
  0.25, so the runtime was upgraded rather than bounded.

**Why not a timeout.** A timeout gives a different report on a slow machine
and a fast one, and `verify` re-runs the analysis to check a report: it would
find differences that only measure the machine. Levels and bytes give the same
answer everywhere. The budget is recorded in the report's configuration when it
is not the default, and `verify` replays with it — bounded by the verifier's
own byte allowance, so a report cannot ask a replay for unbounded text.

### Server memory admission — weighted, not just a request count

`max_total_bytes` bounds one request's *source* bytes, but tree-sitter trees plus
the extracted tables retain about 155 times that on dense input
(`core/benches/peak_rss.rs`). A fixed request-count semaphore alone is
therefore unsafe: four concurrent 512 MiB inputs would retain about 4 × 80 GiB.
The server adds **weighted memory admission** (`server/src/main.rs`): a
semaphore holding `MUUNDO_MAX_SERVER_BYTES` worth of MiB permits, from which each
request reserves `ceil(max_total_bytes × MUUNDO_RSS_AMPLIFICATION / MiB)`. The
permit is moved into the blocking closure, so a detached (timed-out) analysis
keeps holding its share until it winds down. This bounds the **sum** of
concurrent retained footprints to the global budget regardless of the count cap.

The permit covers analysis **and** JSON serialization and is released at
blocking-thread exit; it does not extend through transmission, because the
spooled report no longer occupies analysis memory. The spooled bytes are
guarded by the separate aggregate spool budget below.

The per-request `max_total_bytes` is reduced at startup to
`MUUNDO_MAX_SERVER_BYTES / amplification / max_concurrent` when the configured
cap exceeds it (logged as a warning). **Safe defaults** — 4 GiB budget, 160×
amplification, 4-way concurrency — yield an effective source cap of ≈ 6.4 MiB,
so four concurrent worst-case analyses fit ~4 GiB.

**Why divide by the concurrency.** Each request reserves its worst case,
because the server learns a tree's real size only inside the engine, after
admission. With a fixed reservation, the largest request and the number that
run at once are one choice; muundo chose predictable capacity — N worst-case
analyses at once, always — over the largest request an idle server could take.
An operator who wants larger single requests lowers
`MUUNDO_ANALYZE_MAX_CONCURRENT` or raises `MUUNDO_MAX_SERVER_BYTES`; one who has
*measured* a gentler amplification on their corpus lowers
`MUUNDO_RSS_AMPLIFICATION`.

### One byte budget per analysis — source and configuration together

`MUUNDO_MAX_TOTAL_BYTES` is what the weighted semaphore prices a request by, so
configuration reads (`tsconfig.json`, `jsconfig.json` and their `extends`
targets) are charged to the same budget as source:
`source + configuration ≤ max_total_bytes` holds by construction. A
configuration that does not fit is **skipped**, as an oversized one is: the
analysis continues with weaker import resolution rather than failing, and the
resolver's skipped-config count says so.

### Spool admission — aggregate temporary-disk budget for streamed responses

Each `/analyze` response is serialized incrementally to a private temp file
(the spool) and streamed from it in bounded chunks.
`MUUNDO_MAX_ENCODED_REPORT_BYTES` caps one response; the **server-wide spool
budget** (`MUUNDO_MAX_SPOOL_BYTES`, default half the server memory budget) is a
byte pool from which each response reserves as the encoder grows the file, and
releases in full when the response is dropped — fully sent, timed out, client
disconnected, or failed. Exhaustion aborts the serialization with a retryable
**503** ("report spool capacity unavailable"), never a partial spool.

The spool must not silently defeat the memory ceiling, because the temp
filesystem is often tmpfs, which is RAM the analysis semaphore does not
account for. `resolve_spool_budget` resolves it at startup: the default is a
fraction of the server budget (`SPOOL_BUDGET_SERVER_DIVISOR`, half); on a
memory-backed TMPDIR the spool is capped at half the budget and **subtracted**
from the analysis budget, so `analysis_RAM + spool_RAM ≤ MUUNDO_MAX_SERVER_BYTES`
holds by construction; and the value is clamped to the temp filesystem's real
free space (80 % headroom). Clamps only lower the value and are logged with the
reason.

### Streaming-buffer admission

Reading the spool back allocates, and streaming is not bounded by the analysis
semaphore: a slow or stalled client holds its response buffers for as long as it
likes. The read buffers are a third byte pool, resolved at startup by
`resolve_buffer_budget`, with no environment variable of its own: it follows
from `MUUNDO_ANALYZE_MAX_CONCURRENT` and `MUUNDO_MAX_SERVER_BYTES`, so an
operator cannot set it in contradiction with the concurrency it serves. It is
always subtracted from the analysis budget (there is no disk these bytes could
live on), and a server budget that cannot cover one reader fails startup
rather than accepting requests it will refuse. A reader takes a permit before
each batch and halves the batch under pressure rather than waiting. The permit
travels with the bytes, not the reader: each chunk's share is returned when the
last clone of that frame is dropped, wherever that happens.

The invariant is `analysis + buffers + spool ≤ MUUNDO_MAX_SERVER_BYTES`.

## Languages

### Kotlin grammar — depending on `tree-sitter-kotlin-ng`

There is no official Kotlin tree-sitter grammar (JetBrains ships none), so
`core/src/parser/kotlin.rs` depends on `tree-sitter-kotlin-ng`, maintained by
`amaanq` under the `tree-sitter-grammars` org, MIT. It is a vendored copy,
`grammars/tree-sitter-kotlin-ng/` (upstream 1.1.0, version `1.1.0+muundo.2`, so
a report says it was parsed by the patched copy), with two scanner patches
described in the copy's `README.md`: a primary-constructor header after a nested
class's name no longer ends the class body, and a class body closed on its last
member's own line gets its zero-width member terminator.

**Accepted risk (low–moderate):** single-maintainer/community governance, and a
future grammar major could rename node kinds and break `core/src/parser/kotlin.rs`.

**Containment:** the version is pinned in `Cargo.toml` and lock-verified at
build (`MUUNDO_LOCK_TS_KOTLIN` + `verify_versions`), so upgrades are
deliberate. Kotlin extraction is isolated behind muundo's own node-kind
handling; if the grammar breaks or stalls, it can be disabled by dropping the
`Language::Kotlin` dispatch arm without touching any other language. Unparseable
`.kt` constructs yield `ERROR` nodes (fewer entities); no crash, no
cross-language impact.

### Languages from another crate

A binary built on the engine can read a language the engine does not ship by
registering a `LanguageModule`, at compile time and never from a shared
library, once per process. The contract is in the
[Reference](REFERENCE.md#languages-defined-in-another-crate).

## Where muundo is known short

Five of the 50 corpora the bench holds to a bar stay under it. Each is a limit
muundo keeps on purpose, because closing it would mean naming a target the
source does not decide, and naming a candidate it cannot tell from the others
trades precision for coverage. The current figures are in
[What has been measured](MEASUREMENTS.md#the-e2e-bar-every-corpus).

- **fmt (C++).** It chooses among function templates of one name by the types of
  the arguments, and calls members on a receiver whose type is a template
  parameter, which only an instantiation decides. Muundo infers no argument
  types. Where one function is defined in several `#if` branches it names none:
  which branch a build compiles is the platform's, not the source's. A compiler
  at hand closes much of it (`--lsp "clangd …"`).
- **similar (Rust).** `old[i]` on a generic `Index<usize>`: the impl is the
  caller's type argument's, and several in-tree types implement it.
- **jinja (Python).** `getattr(self, f"visit_{type(node).__name__}")`: the method
  is chosen by the node's type at run time.
- **tomlkit (Python).** Callables each caller passes, called through a parameter:
  the target is the caller's, not the line's.
- **PHP-Parser.** 604 calls at one line, `$callback($this, $stackPos)`, which
  runs one of 963 generated closures chosen by a rule number only the run
  knows. Naming them all would add hundreds of targets the run never started;
  the corpus cannot pass 88.6 % without them.

None of these is a site the source decides. Each closes only with the caller's
types followed into the call, which is the graph's work, not the edge's.
