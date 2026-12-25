#!/usr/bin/env bash
# Run the conformance scenario of every SDK — or of the ones named — against a
# muundo-server started here, on a two-file tree written here. Each SDK whose
# toolchain is missing is skipped and said so — or, with
# MUUNDO_CONFORMANCE_STRICT=1 (CI), counted as a failure; the exit code is 1
# when one answers something other than the scenario expects.
#
# Usage: sdks/conformance/run.sh [python] [typescript] [rust] [go] [csharp] [java]
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
sdks=$(cd "$here/.." && pwd)
server=${MUUNDO_SERVER:-$sdks/../target/release/muundo-server}
[ -x "$server" ] || { echo "build it first: cargo build --release -p muundo-server" >&2; exit 1; }
wanted=${*:-python typescript rust go csharp java}

work=$(mktemp -d "${TMPDIR:-/tmp}/muundo-conformance.XXXXXX")
mkdir -p "$work/ws/tree/web" "$work/ws/tree/db" "$work/store"
printf 'from db.store import load\n\n\ndef show():\n    return load()\n' > "$work/ws/tree/web/page.py"
printf 'def load():\n    return 1\n' > "$work/ws/tree/db/store.py"
port=$((20000 + RANDOM % 20000))
PORT=$port MUUNDO_API_KEY=secret MUUNDO_WORKSPACE_BASE="$work/ws" MUUNDO_SNAPSHOT_DIR="$work/store" \
  "$server" > "$work/server.log" 2>&1 &
pid=$!
trap 'kill $pid 2>/dev/null; rm -rf "$work"' EXIT
for _ in $(seq 1 50); do curl -fs "http://127.0.0.1:$port/health" >/dev/null && break; sleep 0.2; done

export MUUNDO_URL="http://127.0.0.1:$port"
export MUUNDO_DECLARATION='version = 1
[[container]]
name = "web"
paths = ["web/**"]
[[container]]
name = "db"
paths = ["db/**"]
[[rule]]
from = "web"
to = "db"
allowed = false
'
failed=0
has() { command -v "$1" >/dev/null 2>&1; }
skip() {
  echo "$1: skipped ($2 not found)"
  if [ "${MUUNDO_CONFORMANCE_STRICT:-}" = 1 ]; then failed=1; fi
}
run() { "$@" || failed=1; }

for sdk in $wanted; do
  case $sdk in
    python) if has python3; then run python3 "$here/scenario.py"; else skip python python3; fi ;;
    typescript)
      if has npx; then
        if (cd "$sdks/typescript" && npx tsc -p . >/dev/null); then run node "$here/scenario.mjs"; else failed=1; fi
      else skip typescript npx; fi ;;
    rust)
      if has cargo; then run cargo run -q --manifest-path "$sdks/rust/Cargo.toml" --example conformance
      else skip rust cargo; fi ;;
    go) if has go; then (cd "$here/go" && go run .) || failed=1; else skip go go; fi ;;
    csharp)
      if has dotnet; then run dotnet run --project "$here/csharp" -v q
      else skip csharp dotnet; fi ;;
    java)
      if ! has javac; then skip java javac; continue; fi
      if [ -z "${JACKSON_DIR:-}" ]; then
        if has mvn; then JACKSON_DIR="$work/jackson"
          mvn -q dependency:copy-dependencies -f "$sdks/java/pom.xml" -DoutputDirectory="$JACKSON_DIR" -Dmdep.stripVersion=true
        else skip java "JACKSON_DIR or mvn"; continue; fi
      fi
      cp="$JACKSON_DIR/jackson-databind.jar:$JACKSON_DIR/jackson-core.jar:$JACKSON_DIR/jackson-annotations.jar"
      mapfile -t sources < <(find "$sdks/java/src" -name '*.java')
      if javac --release 11 -Xlint:all -Werror -cp "$cp" -d "$work/java" \
        "${sources[@]}" "$here/java/Conformance.java"; then
        run java -cp "$work/java:$cp" Conformance
      else failed=1; fi ;;
    *) echo "unknown SDK: $sdk" >&2; failed=1 ;;
  esac
done
exit $failed
