#!/usr/bin/env bash
# Rebuilds the viewer embedded in `muundo view` from the Elili repository at a
# given tag or commit, and rewrites its checksum and its third-party notices.
#
# usage: scripts/release/vendor-elili.sh <tag-or-commit> [repository]
set -euo pipefail

ref=${1:?usage: vendor-elili.sh <tag-or-commit> [repository]}
repository=${2:-https://github.com/kionowo/elili.git}
assets="$(cd "$(dirname "$0")/../.." && pwd)/cli/assets/elili-view"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

git clone --quiet "$repository" "$work/elili"
git -C "$work/elili" checkout --quiet "$ref"
(cd "$work/elili" && npm ci --ignore-scripts --no-audit --no-fund && npm run build)

mkdir -p "$assets"
cp "$work/elili/packages/view/dist/elili-view.min.js" "$assets/"
(cd "$assets" && sha256sum elili-view.min.js >elili-view.min.js.sha256)
{
  echo "elili-view $(node -p "require('$work/elili/packages/view/package.json').version")"
  echo "commit $(git -C "$work/elili" rev-parse HEAD)"
} >"$assets/VERSION"

# The notices of exactly what the bundle holds, as the bundler reports it.
cat >"$work/notices.mjs" <<'JS'
import { build } from "esbuild";
import { existsSync, readdirSync, readFileSync } from "node:fs";
import { join } from "node:path";

const result = await build({ entryPoints: ["packages/view/src/standalone.ts"], bundle: true, write: false, metafile: true });
const packages = new Set();
for (const input of Object.keys(result.metafile.inputs)) {
  const match = input.match(/^(.*node_modules\/(?:@[^/]+\/)?[^/]+)\//);
  if (match) packages.add(match[1]);
}
console.log("# Third-party notices\n\nWhat `elili-view.min.js` holds, besides Elili itself (Apache-2.0).");
for (const folder of [...packages].sort()) {
  const manifest = JSON.parse(readFileSync(join(folder, "package.json"), "utf8"));
  if (manifest.name.startsWith("elili-")) continue;
  console.log(`\n## ${manifest.name} ${manifest.version} (${manifest.license})\n`);
  const file = readdirSync(folder).find((name) => /^licen[cs]e/i.test(name));
  const author = typeof manifest.author === "string" ? manifest.author : (manifest.author?.name ?? "its authors");
  console.log(file && existsSync(join(folder, file)) ? "```text\n" + readFileSync(join(folder, file), "utf8").trim() + "\n```" : `By ${author}; the package ships no licence file.`);
}
JS
cp "$work/notices.mjs" "$work/elili/notices.mjs"
(cd "$work/elili" && node notices.mjs) >"$assets/THIRD_PARTY.md"
echo "vendored: $(cat "$assets/VERSION" | tr '\n' ' ')"
