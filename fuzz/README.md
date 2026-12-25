# muundo fuzzing

Coverage-guided fuzzing for muundo's two **untrusted-input** surfaces.

Unlike a reviewer reading code, a fuzzer explores inputs no one thinks to
write — byte ranges landing mid-UTF-8-codepoint, truncated constructs, absurd
nesting, hostile JSON — which is precisely the class of defect that reaches
production as a panic (a denial of service for the server, a crashed run for
the CLI).

## Targets

| Target | Surface | Why it matters |
|---|---|---|
| `parse_file` | Source code in any of the 13 supported languages | Every extractor slices the source by tree-sitter byte ranges and indexes children. muundo parses whatever repository a caller points it at — this is the real attack surface. Drives the REAL `parse_file_with_options` entry point through a temp file, so UTF-8 validation, size caps and the containment read path are exercised too. The first input byte selects the language, so one corpus covers every grammar. |
| `verify_report` | `AnalysisReport` JSON | `verify --report` and any consumer re-reading a stored report parse JSON that may be stale, hand-edited or hostile. Exercises the `EntityWire` back-compat twin's custom `From` impls, plus a re-serialization round-trip. |

A parse/deserialize **error** is a fine outcome. A **panic** is the bug.

## Running

Requires nightly (sanitizer support):

```bash
rustup toolchain install nightly --profile minimal
cargo install cargo-fuzz

# Build only
CARGO_TARGET_DIR=/tmp/muundo-fuzz-target cargo +nightly fuzz build parse_file

# Run (time-boxed; drop -max_total_time to run until stopped)
CARGO_TARGET_DIR=/tmp/muundo-fuzz-target \
  cargo +nightly fuzz run parse_file -- -max_total_time=300 -rss_limit_mb=4096
```

`CARGO_TARGET_DIR` outside the repo is mandatory in the devcontainer — the
workspace is a 9p mount where build artifacts are 10-50x slower.

The `fuzz/` crate is `exclude`d from the workspace, so a plain stable
`cargo build` / `cargo test` at the root never tries to compile it.

## Reproducing a crash

`cargo-fuzz` writes the offending input to `fuzz/artifacts/<target>/`:

```bash
CARGO_TARGET_DIR=/tmp/muundo-fuzz-target \
  cargo +nightly fuzz run parse_file fuzz/artifacts/parse_file/crash-<hash>
```

Once the underlying bug is fixed, promote the artifact to
`fuzz/seeds/<target>/` — those inputs ARE versioned and CI copies them into the
corpus before every run, so the regression is covered permanently. The
generated `corpus/` and `artifacts/` directories are gitignored (a run produces
thousands of files; they carry no value the seeds do not).

## Campaign results so far

| Target | Executions | New coverage units | Peak RSS | Crashes |
|---|---|---|---|---|
| `parse_file` | 79 721 + 61 268 | 1 428 + 779 | 479 MB | **0** |
| `verify_report` | 593 399 | 6 279 | 433 MB | **0** |

~814 000 executions across both surfaces, no panic, no OOM, no timeout.

Note on throughput: `parse_file` runs at ~150-190 exec/s versus ~3 200 for
`verify_report`. That gap is inherent — each parse execution writes a file and
runs a full tree-sitter parse plus every extractor, whereas the JSON target is
pure in-memory deserialization. Reusing one temp dir across executions removed
the mkdir/rmdir syscalls, but the measured rate did not rise because the corpus
had meanwhile grown from 7 to ~2 300 entries and libFuzzer replays it at
startup with progressively larger inputs. Coverage per unit time is what
matters here, not raw rate.

## Why this exists

It is the one instrument here with a **decidable stopping condition**. A
generative code reviewer always returns a non-empty list, so "the reviewer had
no comments" is not a reachable state and cannot measure robustness. "The
fuzzer ran N hours over the parse path with no new crash" is a real,
falsifiable statement about the code.

## Known limitation of the campaigns run so far

The `parse_file` corpus reached **all 13 grammars** (py 16.5%, ts 16.9%,
cpp 12.7%, js 11.5%, rs 8.9%, java 7.4%, go 7.2%, c 6.6%, cs 5.3%, adb 2.7%,
yaml 2.7%, kt 1.3%, tsx 0.3%) — but every retained input is **1-85 bytes**
(mean 52). The campaigns therefore explored the SHALLOW layer of each parser
(token-level edge cases, truncated constructs) and never reached deep nesting,
large expressions, or extractor interactions on a realistic file.

That is a limitation of the CONFIGURATION, not a property of muundo: the
seeds were ~50 bytes and `-max_len` was left at its default, so libFuzzer grew
inputs slowly from a small base.

To run a campaign that actually probes depth (hours, not minutes):

```bash
# Seed with REAL source files from the repo, then let inputs grow large.
mkdir -p fuzz/corpus/parse_file
for f in core/src/parser/*.rs; do printf '\x04' | cat - "$f" > "fuzz/corpus/parse_file/seed_$(basename $f)"; done
CARGO_TARGET_DIR=/tmp/muundo-fuzz-target \
  cargo +nightly fuzz run parse_file -- -max_len=65536 -max_total_time=28800 -rss_limit_mb=4096
```

Until that has run, the honest claim is: **no panic reachable by a short
malformed input, on any of the 13 grammars** — not "the parser is robust".
