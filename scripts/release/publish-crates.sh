#!/usr/bin/env bash
# Publish every crate of a release to crates.io, in one run.
#
#     CARGO_REGISTRY_TOKEN=... bash scripts/release/publish-crates.sh
#     bash scripts/release/publish-crates.sh --list     # the order, publishing nothing
#
# Why a script and not `cargo publish --workspace`: crates.io lets an account
# publish a burst of new crates and then one more every ten minutes, and a
# first release is six new crates (three grammars, the core, the command, the
# client; the server and the MCP server ship in the release archives only). `cargo publish --workspace` stops at the first 429 and a rerun
# starts over. This publishes one crate at a time, in dependency order, and
#
#   - skips a crate already published at this version, so a rerun resumes;
#   - on a rate-limit answer waits until the time crates.io names (or ten
#     minutes) and tries the same crate again;
#   - gives up when MUUNDO_PUBLISH_BUDGET seconds (default 5400, ninety
#     minutes) have gone by, since a run that waits longer is stuck.
#
# Any other failure stops the run at once: a crate that fails for a reason
# other than the limit is not helped by waiting.
set -euo pipefail

cd "$(dirname "$0")/../.."
budget=${MUUNDO_PUBLISH_BUDGET:-5400}
started=$(date +%s)

# `name<TAB>version<TAB>manifest`, dependencies before their dependents. The
# workspace's packages that may be published, then the client, which has a
# manifest of its own.
plan() {
  {
    cargo metadata --format-version 1 --no-deps --locked
    cargo metadata --format-version 1 --no-deps --manifest-path sdks/rust/Cargo.toml
  } | python3 -c '
import json, sys
dec, text, packages, pos = json.JSONDecoder(), sys.stdin.read(), [], 0
while pos < len(text):
    doc, pos = dec.raw_decode(text, pos)
    packages += [p for p in doc["packages"] if p["publish"] != []]
    while pos < len(text) and text[pos].isspace():
        pos += 1
done, order = set(), []
def visit(p):
    if p["name"] in done:
        return
    done.add(p["name"])
    for d in p["dependencies"]:
        for q in packages:
            if q["name"] == d["name"]:
                visit(q)
    order.append(p)
for p in sorted(packages, key=lambda p: p["name"]):
    visit(p)
for p in order:
    print(p["name"], p["version"], p["manifest_path"], sep="\t")
'
}

# Whether crates.io already has this version (a 200), which a rerun skips.
published() {
  local code
  code=$(curl -s --max-time 30 -o /dev/null -w '%{http_code}' -A "muundo-release (security@kionowo.com)" \
    "https://crates.io/api/v1/crates/$1/$2")
  [ "$code" = 200 ]
}

# Seconds to wait, from cargo's "try again after Thu, 12 Dec 2024 10:00:00 GMT".
wait_for() {
  local when now secs
  when=$(sed -n 's/.*try again after \(.* GMT\).*/\1/p' <<<"$1" | head -1)
  now=$(date +%s)
  if [ -n "$when" ] && secs=$(date -d "$when" +%s 2>/dev/null); then
    echo $(( secs > now ? secs - now + 5 : 30 ))
  else
    echo 630
  fi
}

order=$(plan)
if [ "${1:-}" = --list ]; then
  echo "$order"
  exit 0
fi

while IFS=$'\t' read -r name version manifest; do
  if published "$name" "$version"; then
    echo "== $name $version is on crates.io already: skipped"
    continue
  fi
  while :; do
    echo "== publishing $name $version"
    if out=$(cargo publish --locked --manifest-path "$manifest" 2>&1); then
      echo "$out"
      break
    fi
    echo "$out"
    if grep -q "already exists on crates.io index\|already uploaded" <<<"$out"; then
      echo "== $name $version was published meanwhile: skipped"
      break
    fi
    # Only crates.io's own answer is a rate limit: a bare "429" also matches
    # a compile error at line 4290 of a file.
    if ! grep -qiE "status 429|too many requests|published too many new crates" <<<"$out"; then
      echo "::error::cargo publish failed for $name $version" >&2
      exit 1
    fi
    pause=$(wait_for "$out")
    spent=$(( $(date +%s) - started ))
    if [ $(( spent + pause )) -gt "$budget" ]; then
      echo "::error::crates.io is still rate-limiting after ${spent}s; rerun the workflow to resume at $name" >&2
      exit 1
    fi
    echo "== rate-limited: waiting ${pause}s before $name again (${spent}s of ${budget}s spent)"
    sleep "$pause"
  done
done <<<"$order"
