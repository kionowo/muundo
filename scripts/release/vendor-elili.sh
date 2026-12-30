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

# Elili's build writes the notices of exactly what the bundle holds.
cp "$work/elili/packages/view/THIRD_PARTY.md" "$assets/"
echo "vendored: $(cat "$assets/VERSION" | tr '\n' ' ')"
