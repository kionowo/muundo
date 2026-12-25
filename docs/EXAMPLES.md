# Examples

Six short recipes, each a command and what it answers. They run on
`examples/shop/` in the repository: three Python files, where `page.py` and
`checkout.py` both import `store.py`. The outputs below are real, cut with
`jq` to the fields that matter. A test (`cli/tests/suite/examples.rs`) reads
this page, runs its commands, and fails when the page shows what a command
does not answer. Recipes 1, 2, 4 and 5 run on the shop: every field and value
shown must be in the real answer, and every exit code stated must be the real
one; a field left out is not compared, and a value that ends in `…` — a hash,
an id — is elided, so only its presence is checked. Recipe 3 reads muundo's
own code, which changes with every commit, so only its form is checked: as
many entries as `--top-n` asks, the keys shown with their types, scores in
order from the floor the recipe states, reasons among the terms it names and
past their thresholds. Recipe 6 runs its steps on the shop in place of `.`:
each must exit `0`, and the state its `jq -e` step reads must be `complete`.

Every command answers one JSON object: `{"ok": true, "data": …}`, or
`{"ok": false, "error": …, "reason": …}` with a stable code. The exit code says
which kind of answer it is — see [Exit codes](REFERENCE.md#exit-codes).

## 1. Analyse a tree, and know whether it read all of it

```sh
muundo analyze --root examples/shop > report.json
jq '.data.completeness' report.json
```

```json
{ "state": "complete" }
```

`completeness` is the one field a script reads to know whether every file was
read and every stage ran to its end. When something was left out, it says
what, counted under a code — see the fourth recipe.

## 2. Check, later, that a report still describes the tree

```sh
muundo verify --report report.json --root examples/shop
```

```json
{ "verified": true, "checked": 3,
  "reproduction": { "state": "matched", "reason": "reproduced_exactly" },
  "divergent_fields": [] }
```

Exit `0`. `verify` re-hashes the three files AND analyses the tree again,
then compares every field the source decides. After `page.py` is edited:

<!-- after: echo "# moved" >> examples/shop/page.py -->

```json
{ "verified": false,
  "mismatches": [ { "file": "page.py", "expected": "8a676a29…", "actual": "69e60ea5…" } ],
  "reproduction": { "state": "not_attempted", "reason": "claims_already_failed" } }
```

Exit `1`: the answer is no, and the report says which file and that the
re-analysis was not worth running once a hash had failed.

## 3. Find what to look at first

```sh
muundo hotspots --root core --top-n 3
```

```json
[ { "entity": "src/analyzer.rs::resolve_call_edges", "score": 35.45, "reasons": ["high fan-out (91)"] },
  { "entity": "src/analyzer.rs::analyze_the_tree", "score": 33.85, "reasons": ["high fan-out (81)", "deep call depth (6)"] },
  { "entity": "src/parser/mod.rs::a_language_that_names_its_imports", "score": 29.65, "reasons": ["high fan-out (64)", "deep call depth (13)"] } ]
```

Run here on muundo's own `core/`: the shop is too small to have one. A score
is `fan_out × 0.35 + cyclomatic × 0.40 + depth × 0.25`, listed from `3.00`; an entry
names the terms past a fixed threshold — fan-out above 10, complexity above
10, depth above 5 — and none when no term passes one. The recipe is in
[the reference](REFERENCE.md#every-number-in-the-report-can-be-recomputed-from-the-report).

## 4. Fail a build when the analysis left code out

```sh
MUUNDO_MAX_FILE_SIZE=300 muundo analyze --root examples/shop --fail-on-incomplete > report.json
echo $?   # 4
jq -c '.data.completeness' report.json
```

```json
{"state":"incomplete","skipped_files":{"file_too_large":2}}
```

Two of the three files are over the 300-byte ceiling set for the example, so
they were not read. Without `--fail-on-incomplete` the exit code is `0` and
only the report says so; with it, the report is still written and the exit
code is `4`, so a CI step keeps the evidence and fails anyway.

## 5. Before a change: what does it reach?

```sh
muundo snapshot save --root examples/shop --ref base
muundo query impact store.py::price_of --snapshot base --depth 2 --format text
```

```text
snapshot fbc89a2cd148… · complete
checkout.py:10  checkout.py::total  [in_tree]
page.py:8  page.py::show  [in_tree]
page.py:16  page.py::index  [in_tree]
checkout.py  imports store.py as `store`
page.py  imports store.py as `store`
files to re-check:
  checkout.py
  page.py
  store.py
```

Who calls `price_of`, two hops out, which files import its file, and the files
to read again. `complete` means nothing could be missing: no call left
unplaced that is spelled like it, no import of its file left unresolved. When
something could be, the first line says how many and of what.

## 6. The same in a CI job

```yaml
# .github/workflows/evidence.yml
on: pull_request
jobs:
  evidence:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - run: muundo analyze --root . --fail-on-incomplete > report.json
      - run: jq -e '.data.completeness.state == "complete"' report.json
      - run: muundo verify --report report.json --root .
      - uses: actions/upload-artifact@v4
        with: { name: muundo-report, path: report.json }
```

Each step fails on a code, never on a sentence: exit `4` for code left out,
`jq -e` on the state, exit `1` from `verify` when the tree and the report
disagree. The report is kept as the build's evidence either way.
