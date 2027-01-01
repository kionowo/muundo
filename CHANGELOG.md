# Changelog

Every release, newest first. A version is one tag, `vX.Y.Z`, and the same
number on every package of muundo's own. The three grammars it patches keep
their upstream version with a `-muundo.N` suffix, and are published from the
same tag.

## 0.2.1 — Unreleased

### Added

- Registered language modules can opt in to case-insensitive file-stem imports
  and to imports resolved against declared module names. Unique local source
  declarations take precedence over known external names; ambiguous or
  unproven targets remain unresolved. Explicit file paths are matched exactly.
- Dependency edges can retain structured, bounded extractor metadata. Reports
  without metadata remain readable; older strict readers may reject new
  nonempty metadata. Empty metadata keeps the existing output shape.
- Registered language modules can opt in to inheritance resolution through
  qualified type references and uniquely resolved explicit imports. An edge
  is resolved only when the target type is proven; unresolved or ambiguous
  references remain unresolved.

- External language modules may explicitly normalize invalid UTF-8 bytes
  in proven non-semantic regions before parsing. The engine allows only
  replacement of invalid bytes by spaces, preserves every valid byte and
  position, and retains the original file digest. Built-in readers remain
  strict UTF-8.

### Fixed

- A registered reader's explicit, conservative ambiguity verdict is
  preserved through generic inference and warm resolution caches; it does
  not become a guessed in-tree target.
- A proven registered-language call placement survives generic post-processing
  when the target is still the same declaration.
- Cyclomatic decisions represented by multiple sibling syntax nodes are counted
  without double-counting nested callable bodies.

- `muundo view`: on a machine without WebGL, a search no longer replaces the
  message that says so. The viewer is Elili 0.1.1.

## 0.2.0 — 2026-12-30

### Added

`analyze --graph` now says what the entities belong to. `graph.levels` adds a
`unit` level (a directory with a build manifest: a Cargo, npm or Go package, a
Python project; else the first path segment) and a `file` level, both whole, with
the calls between groups counted in each edge's `weight`; the `entity` level is
the `nodes` and `edges` it has always had, and says how much of the report it
shows. Each entity node gains `parentId`, the file node that holds it, and
`provenance.attributes.levels` lists the levels. `muundo/graph@1` only grows:
nothing a reader had is changed. The three caps of the entity level are now set
by `MUUNDO_GRAPH_MAX_ENTITIES` (500), `MUUNDO_GRAPH_MAX_CALLS` (2 000) and
`MUUNDO_GRAPH_MAX_CONTRACTS` (500); a value that is not a positive integer is
refused with exit `2`. `muundo-core` gains `viz::slice::project_entity_slice`
(one unit, with the entities across its edge marked), `viz::describe::describe`
(evidence for an entity, a file, a unit, a call or an aggregated edge, read from
the report) and `viz::describe::Describer`, which indexes the report to describe
many elements.

`muundo view` shows that graph in a browser, level by level (units, files,
entities), with the evidence of each node and edge. Without `--out` it serves
it on `127.0.0.1` behind a token drawn for the run, until Ctrl-C; with
`--out FILE` it writes one self-contained page, which holds excerpts of the
source. It takes `--root` and `--languages` as `analyze` does, the
`MUUNDO_GRAPH_*` budgets apply, and `MUUNDO_NO_BROWSER` keeps it from opening a
browser. The page browses the files of a unit folder by folder, filters and
colours them, separates what a selection calls from what calls it, and lists
what the drawing leaves out. The viewer is
[Elili](https://github.com/kionowo/elili) 0.1.0, embedded in the binary.

### Fixed

- A graph no longer holds two nodes of one identifier when a file defines a
  name twice: it is one node, counted once, and
  `provenance.attributes.repeatedEntityCount` says how many were folded.

## 0.1.2 — 2026-12-28

The first analysis of a tree no longer holds every call's answer until the end
to keep it for the next one: the answers are written as they are worked out, and
a large store is put in a file beside the final one. On the 3 043 Rust files of
one package this takes the peak from 4.5 GiB to 2.2 GiB, against 1.9 GiB with
`--no-parse-cache`. `muundo` also warns, once and on stderr, when the source it
is about to read times `MUUNDO_RSS_AMPLIFICATION` is more than the memory
available; it does not refuse to run.

## 0.1.1 — 2026-12-26

TypeScript imports through workspace package exports now resolve to source files
across packages in a monorepo. Calls through these imports can be attributed
to their in-tree targets instead of being reported as outside or unresolved.
Exports with exact paths, wildcard subpaths and conditional targets are supported.
Unexported subpaths remain unresolved.

## 0.1.0 — 2026-12-24

The first public release.

**What it reads.** Fifteen tree-sitter grammars over fourteen languages: C,
C++, C#, Ada, Rust, Go, Java, Kotlin, Python, JavaScript, TypeScript, TSX,
ArkTS, PHP and YAML. It parses the files and nothing else: no build, no
language server, no network, and none of the code it reads is run.

**What it answers.** Entities with their spans, the call edges between them —
each with how it was placed, or why it was not — dependencies and imports,
per-entity metrics, fragility and hotspots, reachability and impact. A call
edge names only what the source decides; where several targets may run, the
graph says so beside the edges. A report says whether it is complete, and
which files or stages it is not complete over, and `verify` says whether it
still describes its tree.

**The commands.**

- `muundo` — `analyze`, `metrics`, `fragility`, `hotspots`, `info`, `verify`,
  `diff`, `architecture` (checks the code against a declared C4 architecture),
  `snapshot` and `query` (keep an analysis, answer one question at a time),
  `install` (registers the MCP server with Claude Code or Codex).
- `muundo-server` — the same over HTTP, with an API key, memory admission and
  containment of the analysed path.
- `muundo-mcp` — the same as tools an AI agent calls, over stdio.
- `muundo-core` and `muundo_cli::run_with` — the engine and the command line
  as libraries, so a binary can add languages of its own and keep every
  command, flag and exit code.

**The packages.**

| Registry | Name |
|---|---|
| GitHub releases | `muundo`, `muundo-server`, `muundo-mcp` for Linux x86-64 and ARM64, macOS Intel and Apple silicon, Windows x86-64: one archive per platform holding the three, with `LICENSE` and `THIRD-PARTY-LICENSES.md` |
| crates.io | `muundo-core`, `muundo-cli`, the three patched grammars (`muundo-tree-sitter-typescript`, `muundo-tree-sitter-kotlin-ng`, `muundo-tree-sitter-arkts`), and `muundo-client`, the Rust client; `muundo-server` and `muundo-mcp` are in the GitHub release archives only |
| Homebrew | `kionowo/muundo/muundo` (tap `kionowo/homebrew-muundo`), macOS and Linux: the three commands |
| PyPI | `muundo` (the engine, Python 3.10 or later), `muundo-client` |
| npm | `@muundo/client` |
| NuGet | `Muundo.Client` |
| Maven Central | `dev.muundo:muundo-client` |
| Go | `github.com/kionowo/muundo/sdks/go` |

The six clients speak to `muundo-server` and share one error contract. The
release binaries are reproducible: each can be rebuilt from its tag to the same
bytes.

**How well it does.** Measured against compilers and recorded test runs, corpus
by corpus, in [docs/MEASUREMENTS.md](docs/MEASUREMENTS.md): **45 of the 50
corpora hold the bar** (coverage 90 %, precision 0.995, no false `outside`),
and none of the 50 has a false `outside`. The five that do not, each for a
cause written there: fmt (C++), similar (Rust), jinja and tomlkit (Python),
PHP-Parser (PHP).

**For consumers of the report.** The report schema is `0.1.0`, documented field
by field in [docs/REFERENCE.md](docs/REFERENCE.md). A report is the same bytes
for the same tree. The parse cache's format is v23 and the snapshot index's
version 3: a cache or an index another version wrote is rebuilt.
