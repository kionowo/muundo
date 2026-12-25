#!/usr/bin/env bash
# Hand every drawing of the reference declarations to the tool that owns its
# language, which is the witness that a drawing muundo writes is one a team's
# own renderer accepts — muundo reading it back proves only that muundo can.
#
#   structurizr-cli `validate`  for each .dsl
#   PlantUML `-checkonly`       for each .puml (C4-PlantUML from its stdlib)
#   Mermaid's own `parse`       for each .mmd (in Node, over jsdom)
#
# Usage: scripts/check_drawings.sh <scratch dir>
#   STRUCTURIZR=…/structurizr.sh   PLANTUML=…/plantuml.jar
#   MERMAID_MODULES=<a directory where `npm i mermaid@11.4.1 jsdom@25.0.1` ran>
# A tool that is not given is skipped and said so; the exit code is 1 when a
# tool rejects a drawing.
set -euo pipefail

[ $# -eq 1 ] || { echo "usage: $0 <scratch dir>" >&2; exit 1; }
out=$(cd "$1" && pwd)
here=$(cd "$(dirname "$0")/.." && pwd)
(cd "$here" && MUUNDO_DRAWINGS_DIR="$out" cargo test -q -p muundo-core -j 2 \
    --test suite every_drawing >/dev/null)
failed=0

if [ -n "${STRUCTURIZR:-}" ]; then
  for f in "$out"/*.dsl; do
    said=$(bash "$STRUCTURIZR" validate -workspace "$f" 2>&1 || true)
    if [ -n "$said" ]; then echo "structurizr rejects $f: $said"; failed=1; else echo "structurizr ok  $(basename "$f")"; fi
  done
else echo "structurizr: skipped (set STRUCTURIZR)"; fi

if [ -n "${PLANTUML:-}" ]; then
  for f in "$out"/*.puml; do
    if java -Djava.awt.headless=true -jar "$PLANTUML" -checkonly "$f" >/dev/null 2>&1; then
      echo "plantuml ok     $(basename "$f")"
    else echo "plantuml rejects $f"; failed=1; fi
  done
else echo "plantuml: skipped (set PLANTUML)"; fi

if [ -n "${MERMAID_MODULES:-}" ]; then
  cat > "$MERMAID_MODULES/check-drawings.mjs" <<'JS'
import { JSDOM } from 'jsdom';
import fs from 'fs';
const dom = new JSDOM('<!doctype html><html><body></body></html>');
Object.assign(globalThis, { window: dom.window, document: dom.window.document,
  DOMParser: dom.window.DOMParser, Element: dom.window.Element });
const { default: mermaid } = await import('mermaid');
mermaid.initialize({ startOnLoad: false });
for (const f of process.argv.slice(2)) {
  try { await mermaid.parse(fs.readFileSync(f, 'utf8')); console.log('mermaid ok     ', f.split('/').pop()); }
  catch (e) { console.log('mermaid rejects', f, String(e.message || e)); process.exitCode = 1; }
}
JS
  node "$MERMAID_MODULES/check-drawings.mjs" "$out"/*.mmd || failed=1
else echo "mermaid: skipped (set MERMAID_MODULES)"; fi

exit $failed
