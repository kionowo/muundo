#!/usr/bin/env bash
# What each shape of question costs today, in seconds and in bytes.
#
# Not a benchmark of the parser: a benchmark of the WORKFLOWS a user actually
# performs — analyse a tree, ask it one small question, check a report, compare
# two of them. The numbers decide what to build next, so they are taken on real
# trees rather than on a fixture, and each one is run three times with the
# median kept.
#
# Usage: scripts/bench_workflows.sh <tree> [<tree> …]
# Output: one markdown table on stdout. Results are not committed here —
# they are this machine on this day.
set -euo pipefail

BIN=${BIN:-./target/release/muundo}
# Every column is a cold analysis: three runs through the parse cache would
# time the first and read the other two back. scripts/bench_parse_cache.sh
# measures what the cache saves.
COLD=--no-parse-cache
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT

[ -x "$BIN" ] || { echo "build it first: cargo build --release -p muundo-cli" >&2; exit 1; }
[ $# -ge 1 ] || { echo "usage: $0 <tree> [<tree> …]" >&2; exit 1; }

# Median of three wall-clock runs, in seconds, to two decimals.
median3() {
  local a b c
  for _ in 1 2 3; do
    local start end
    start=$(date +%s%N)
    "$@" > "$WORK/out" 2>/dev/null || true
    end=$(date +%s%N)
    echo $(( (end - start) / 1000000 ))
  done | sort -n | sed -n 2p
}

# Lines of code, over the extensions muundo reads here.
loc() {
  find "$1" -type f \( -name '*.rs' -o -name '*.py' -o -name '*.ts' -o -name '*.tsx' \
    -o -name '*.js' -o -name '*.go' -o -name '*.java' -o -name '*.kt' -o -name '*.cs' \
    -o -name '*.c' -o -name '*.h' -o -name '*.cpp' -o -name '*.ads' -o -name '*.adb' \) \
    -exec cat {} + 2>/dev/null | wc -l
}

printf '| tree | files | lines | analyze | report | view (entities, 50) | verify | diff |\n'
printf '|---|---|---|---|---|---|---|---|\n'

for tree in "$@"; do
  # The last two components, so two trees both called `src` stay apart.
  name=$(echo "$tree" | rev | cut -d/ -f1-2 | rev)
  files=$($BIN $COLD analyze -r "$tree" --fields manifest -o compact 2>/dev/null \
    | python3 -c 'import sys,json; print(len(json.load(sys.stdin)["data"]["file_hashes"]))')
  lines=$(loc "$tree")

  analyze_ms=$(median3 "$BIN" $COLD analyze -r "$tree" -o compact)
  "$BIN" $COLD analyze -r "$tree" -o compact > "$WORK/before.json" 2>/dev/null
  report_bytes=$(stat -c%s "$WORK/before.json")

  view_ms=$(median3 "$BIN" $COLD analyze -r "$tree" --fields entities --max-items 50 -o compact)
  "$BIN" $COLD analyze -r "$tree" --fields entities --max-items 50 -o compact > "$WORK/view.json" 2>/dev/null
  view_bytes=$(stat -c%s "$WORK/view.json")

  python3 -c "
import json,sys
d=json.load(open('$WORK/before.json'))
json.dump(d['data'], open('$WORK/report.json','w'))
"
  verify_ms=$(median3 "$BIN" verify --report "$WORK/report.json" --root "$tree")

  cp "$WORK/before.json" "$WORK/after.json"
  diff_ms=$(median3 "$BIN" diff --before "$WORK/before.json" --after "$WORK/after.json")

  printf '| `%s` | %s | %s | %s s | %s MB | %s s (%s KB) | %s s | %s s |\n' \
    "$name" "$files" "$lines" \
    "$(awk "BEGIN{printf \"%.2f\", $analyze_ms/1000}")" \
    "$(awk "BEGIN{printf \"%.1f\", $report_bytes/1000000}")" \
    "$(awk "BEGIN{printf \"%.2f\", $view_ms/1000}")" \
    "$(awk "BEGIN{printf \"%.0f\", $view_bytes/1000}")" \
    "$(awk "BEGIN{printf \"%.2f\", $verify_ms/1000}")" \
    "$(awk "BEGIN{printf \"%.2f\", $diff_ms/1000}")"
done
