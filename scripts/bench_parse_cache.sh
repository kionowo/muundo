#!/usr/bin/env bash
# What the parse cache saves: a cold analysis, the run that fills the cache,
# a warm run with nothing changed, and a run after a one-file edit — four
# numbers kept apart, because a single "with cache" figure hides which of
# them a reader will meet.
#
# Each tree is COPIED first: the edit is made to the copy, never to a
# repository. Every timing is the median of three wall-clock runs; the
# filling run starts from an empty cache each time, and each edited run
# writes a line the cache has never seen. A warm report is checked against
# the cold one, timestamps aside, so a fast wrong answer cannot pass.
#
# Usage: scripts/bench_parse_cache.sh <tree> [<tree> …]
# Output: one markdown table on stdout. Results are not committed here —
# they are this machine on this day.
set -euo pipefail

BIN=${BIN:-./target/release/muundo}
[ -x "$BIN" ] || { echo "build it first: cargo build --release -p muundo-cli" >&2; exit 1; }
[ $# -ge 1 ] || { echo "usage: $0 <tree> [<tree> …]" >&2; exit 1; }
BIN=$(realpath "$BIN")

WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
export MUUNDO_PARSE_CACHE_DIR="$WORK/cache"

# Wall-clock milliseconds of one command, its output discarded.
ms() {
  local start end
  start=$(date +%s%N)
  "$@" > /dev/null 2>&1 || true
  end=$(date +%s%N)
  echo $(( (end - start) / 1000000 ))
}

median() { sort -n | sed -n 2p; }
secs() { awk "BEGIN{printf \"%.2f\", $1/1000}"; }

# The report with the clock taken out: the only thing two runs may differ by.
stable() {
  python3 -c '
import json, sys
d = json.load(sys.stdin)["data"]
d["extracted_at"] = None
d.get("analyzer_provenance", {})["analyzed_at"] = None
print(json.dumps(d, sort_keys=True))'
}

printf '| tree | files | cold | filling | warm | one file edited | warm = cold |\n'
printf '|---|---|---|---|---|---|---|\n'

for tree in "$@"; do
  name=$(echo "$tree" | rev | cut -d/ -f1-2 | rev)
  copy="$WORK/tree"
  rm -rf "$copy" && mkdir -p "$copy"
  tar -C "$tree" --exclude=.git --exclude=target --exclude=node_modules -cf - . \
    | tar -C "$copy" -xf -
  analyze=("$BIN" analyze -r "$copy" -o compact)

  files=$("$BIN" --no-parse-cache analyze -r "$copy" --fields manifest -o compact 2>/dev/null \
    | python3 -c 'import sys,json; print(len(json.load(sys.stdin)["data"]["file_hashes"]))')

  cold=$(for _ in 1 2 3; do ms "$BIN" --no-parse-cache analyze -r "$copy" -o compact; done | median)
  filling=$(for _ in 1 2 3; do rm -rf "$MUUNDO_PARSE_CACHE_DIR"; ms "${analyze[@]}"; done | median)
  warm=$(for _ in 1 2 3; do ms "${analyze[@]}"; done | median)

  # The first file a comment can be appended to, in the report's own order.
  edited=$("$BIN" --no-parse-cache analyze -r "$copy" --fields manifest -o compact 2>/dev/null \
    | python3 -c '
import sys, json
for f in sorted(json.load(sys.stdin)["data"]["file_hashes"]):
    if f.endswith((".py", ".rs", ".ts", ".tsx", ".js", ".go", ".java", ".kt", ".cs", ".c", ".h", ".cpp")):
        print(f); break')
  case "$edited" in *.py) mark='#' ;; *) mark='//' ;; esac
  edit=$(for i in 1 2 3; do
    printf '\n%s bench edit %s %s\n' "$mark" "$i" "$RANDOM" >> "$copy/$edited"
    ms "${analyze[@]}"
  done | median)

  "$BIN" --no-parse-cache analyze -r "$copy" -o compact 2>/dev/null | stable > "$WORK/cold.json"
  "${analyze[@]}" 2>/dev/null | stable > "$WORK/warm.json"
  same=$(cmp -s "$WORK/cold.json" "$WORK/warm.json" && echo yes || echo NO)

  printf '| `%s` | %s | %s s | %s s | %s s | %s s | %s |\n' \
    "$name" "$files" "$(secs "$cold")" "$(secs "$filling")" "$(secs "$warm")" "$(secs "$edit")" "$same"
done
