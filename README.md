# Muundo

A typed code graph, computed rather than described.

*Muundo* ("structure" in Swahili) parses a source tree with tree-sitter and
returns what is actually there: entities, the calls between them, per-entity
metrics, dependencies, and reachability. No language server, no build, no
network — it reads the files.

## Install

| You want | Run |
|---|---|
| The `muundo` command, the HTTP server and the MCP server | download the archive for your platform from the [releases](https://github.com/kionowo/muundo/releases), `brew install kionowo/muundo/muundo` (macOS, Linux), or `cargo install muundo-cli` for the `muundo` command alone |
| The Python module | `pip install muundo` (Python 3.10 or later) |
| The Rust library | `cargo add muundo-core` |
| A client for `muundo-server` | `pip install muundo-client`, `npm install @muundo/client`, `cargo add muundo-client`, `go get github.com/kionowo/muundo/sdks/go`, `dotnet add package Muundo.Client`, or Maven `dev.muundo:muundo-client` — see [sdks/](sdks/README.md) |

The archives hold the three commands for Linux (x86-64, ARM64), macOS (Intel,
Apple silicon) and Windows (x86-64), each with a `.sha256` beside it.

## Languages

Fifteen tree-sitter grammars over fourteen languages: C, C++, C#, Ada, Rust,
Go, Java, Kotlin, Python, JavaScript, TypeScript, TSX, ArkTS, PHP, YAML.
`typescript` and `tsx` are separate grammars for the same language, which is
why the two counts differ. `muundo info` prints what your build accepts.

ArkTS is the language of HarmonyOS applications — TypeScript plus nine node
kinds, of which ArkUI's `struct` is the one that carries meaning here: it is a
screen, and it is reported as a class so that it can be compared with whatever
the application was ported from. `.ets` files.

## Use it from Python

```python
import muundo

report = muundo.MuundoAnalyzer("./src", ["c", "cpp"]).analyze()

for entity in report.entities:
    metrics = report.metrics_by_entity.get(entity.qualified_name)
    print(entity.qualified_name, metrics.cyclomatic_complexity)

for edge in report.call_edges:
    print(edge.caller, "->", edge.callee)
```

The analysis is expensive — a full tree-sitter parse of every file — so it runs
once per `MuundoAnalyzer` and is cached for the instance's lifetime. Construct a
new one for a fresh analysis; the options are fixed at construction, which makes
cache invalidation trivial.

**A report is complete only when `skipped_files` AND `partial_analysis` are
both empty.** They mean different things: `skipped_files` lists whole files that
were never read, `partial_analysis` lists stages that stopped early on files
that were. Either one on its own makes every count in the report a count over a
subset. `report.is_complete` checks both.

```python
if not report.is_complete:
    print("not read:", report.skipped_files)
    print("stopped early:", report.partial_analysis)
```

In the JSON, the same answer is one field a script reads, with each gap
counted under its code:

```sh
jq -e '.data.completeness.state == "complete"' report.json
```

The full report — every field, and why you should read those two before quoting
a count — is in **[docs/REFERENCE.md](docs/REFERENCE.md)**, and six short
recipes on a three-file tree are in **[docs/EXAMPLES.md](docs/EXAMPLES.md)**.

## Check that a report still describes the tree

```sh
muundo analyze --root ./src > report.json
muundo verify --report report.json --root ./src
```

`verify` re-reads what the analysis read — every source file, and the
`tsconfig.json` / `jsconfig.json` files that decided how its imports resolved —
and checks that the places a nearer configuration could have appeared are still
empty. That last part is what makes the first mean something a week later: drop
a `tsconfig.json` into a source directory and every alias under it points
somewhere else, with every recorded byte untouched.

The exit code says which answer it is: `0` unchanged, `1` the tree changed, `2`
the invocation or the report is wrong, `3` muundo could not answer — a gate must
not read the last two as "unchanged".

## Ask the code a question

```sh
muundo query search load catalog --current . --format text --excerpts
muundo query callers Catalog.load --current . --format text
muundo query impact src/catalog.py --current . --format text
```

`search` lists every declaration whose name holds the words, with the code
there. `impact` answers what a change to a declaration or a file reaches: its
callers, its subtypes, the files that import it, and the files to read again. `--current .` answers about the tree as it is now: muundo keeps the
analysis and redoes it only when a file has changed. `muundo install claude`
(or `codex`) tells your agent the muundo MCP server is there.

## See the code graph

```bash
muundo view --root .                  # in a browser, until Ctrl-C
muundo view --root . --out view.html  # one self-contained page
```

Units first, then files, then functions, with a search and the evidence of each
element. See [`muundo view`](docs/REFERENCE.md#muundo-view).

## Check the code against the architecture you declared

```sh
muundo analyze --root . --boundary-contracts > report.json
muundo architecture --report report.json --declared architecture.toml --draw architecture.md
```

The declaration says which parts of the code are which C4 element, which
dependencies between them are forbidden and which are required. It can be
TOML, JSON, YAML, Structurizr DSL, C4-PlantUML, Mermaid C4 or the diagrams of
a Markdown document. Each rule is `violated` with the file and line that break
it, `held`, or `not_excluded` with what could hide an edge. Exit `1` means a
rule is broken, and exit `3` that none is but one is `not_excluded` — nothing is
proven either way. `--draw` writes the declared architecture beside the one the
code has, with what breaks it in red. `muundo diff --declared` says which
dependencies a change adds.

## Use it from Rust

```toml
[dependencies]
muundo-core = "0.1"
```

The workspace also ships the `muundo` command (built by the `muundo-cli`
crate), `muundo-server` (HTTP) and `muundo-mcp` (MCP).

## Documentation

**New here? → [Getting started](docs/GETTING-STARTED.md)** — install it and
compute your first graph.

- [Reference](docs/REFERENCE.md) — the grammars, the report, every
  subcommand, the HTTP API and its limits
- [Design decisions](docs/DESIGN-DECISIONS.md) — the deliberate "no"s

Everything published, as a site: <https://docs.muundo.dev>

## Reporting a problem

Open an issue at <https://github.com/kionowo/muundo/issues>, with the
command or the tool call, what it answered, and the `reason` code when there
is one. muundo is free and comes without support: an issue is read and may
be fixed, with no promise of a reply or a date.

## Licence

Apache-2.0.
