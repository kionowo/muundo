# Muundo documentation

**A typed code graph, computed rather than described.**

Muundo parses a source tree with tree-sitter and returns what is actually
there: entities, the calls between them, per-entity metrics, dependencies and
reachability. No language server, no build, no network — it reads the files.

## Start here

- **[Getting started](GETTING-STARTED.md)** — install it, analyse a tree from
  Python, then from the shell, and verify what the analysis read
- **[Explore the code graph](VIEW-GRAPH.md)** — navigate the real Muundo self-graph,
  or generate an interactive map of your own project
- **[Reference](REFERENCE.md)** — the fifteen grammars, every field of a
  report, every subcommand, the HTTP API and the limits that keep it safe
  to expose
- **[What has been measured](MEASUREMENTS.md)** — every figure against a
  compiler or a recorded run, and where Muundo is known short

## What it will not do

- **[Design decisions](DESIGN-DECISIONS.md)** — the deliberate "no"s. Each one
  is a thing that looks like a missing feature and is a refusal on purpose,
  because static analysis cannot do better without either executing your code
  or building a full language-semantics engine

## The claim worth checking

`skipped_files` lists every file that could not be read or parsed, and
`partial_analysis` every stage that stopped short of the whole tree. A graph
that quietly drops what it failed on produces confident numbers about a subset,
and nothing tells the reader which subset — so Muundo reports both and never
drops either. Read them, or `is_complete`, which is both empty, before quoting
a count from the rest.

An analysis also records the hash of every file it read, and `verify` re-reads
the tree to check them. That is what lets a finding be attributed to a specific
state of a tree rather than to "the code, at some point".

## Licence

Apache-2.0.

---

Questions and issues: <https://github.com/kionowo/muundo/issues>
