#!/usr/bin/env bash
# The end-to-end bench (`scripts/e2e_calls.py`), run inside a sandbox such as
# gVisor, with no network.
#
# The sandbox is a command you name in MUUNDO_SANDBOX. It is called as
#   $MUUNDO_SANDBOX run -t 3 -w <root> [-c <capability> …] --timeout <s> "<command>"
# and runs the one command string (split on spaces) with `-c exec`, `-c
# fs:read:<path>` and `-c fs:write:<path>` capabilities granted and no
# egress. A thin wrapper around any sandbox with that shape will do.
#
# Every oracle compiles or runs code fetched from the network — a build
# script, a test suite, an annotation processor — so it runs here, with the
# corpora and the output writable, the toolchains readable, and no network.
# muundo itself only reads the trees, and `muundo analyze` is safe outside.
#
# Usage: scripts/e2e_in_sandbox.sh [--stress] <muundo binary> <out.json> [<corpus> …]
#   `--stress` measures the corpora marked `"stress": true` instead.
#   With no corpus, every corpus the manifest marks `"e2e": true`.
#   The JSON is e2e_calls.py's `--json`; one line per corpus on stdout.
#
# What each oracle needs in a sandbox, all set below:
#   Go          a build cache it can write (`GOCACHE`), no cgo, no proxy
#   TypeScript  the checker on `NODE_PATH`: `npm install typescript@5`
#               somewhere, and NODE_PATH pointing at its node_modules;
#               unset, <root>/.tools/tsc/node_modules when it is there
#   C#          `DOTNET_ROOT`, and the checker built beforehand:
#               (cd scripts/csharp_callgraph && dotnet build -c Release \
#                 -o <root>/.tools/csgraph)
#               (MUUNDO_CSHARP_CHECKER names another build)
#   Kotlin      the jars a corpus names, fetched beforehand: a corpus whose
#               jars are not there yet fails, since the sandbox has no network
#   C++         CMake and clang, both found on PATH; a pip-installed cmake
#               is run as the binary it launches
#   Rust        `RUSTUP_HOME` and `CARGO_HOME` passed in, and cargo offline:
#               the crates a corpus needs are fetched beforehand
#   Python      a corpus judged by its test run needs `<tree>-venv`, made
#               beforehand by scripts/py_test_env.py, which runs none of its code
set -euo pipefail

stress=
if [ "${1:-}" = --stress ]; then stress=--stress; shift; fi
[ $# -ge 2 ] || { echo "usage: $0 [--stress] <muundo binary> <out.json> [<corpus> …]" >&2; exit 1; }
here=$(cd "$(dirname "$0")" && pwd)
bin=$(realpath "$1")
out=$(realpath -m "$2")
shift 2
root=$(realpath -m "${MUUNDO_CORPUS_ROOT:-$(python3 -c "import json,os,sys; print(os.path.expanduser(json.load(open(sys.argv[1]))['root']))" "$here/corpora.json")}")
sandbox=${MUUNDO_SANDBOX:-}
[ -n "$sandbox" ] && command -v "$sandbox" >/dev/null || { echo "no sandbox: set MUUNDO_SANDBOX to its command" >&2; exit 1; }
mkdir -p "$(dirname "$out")"
[ -z "${NODE_PATH:-}" ] && [ -d "$root/.tools/tsc/node_modules" ] && export NODE_PATH=$root/.tools/tsc/node_modules

# A path under the root is already granted with it, and granted again on its own
# the sandbox refuses it — the root is writable, so the run could swap one of its
# directories for a link: `<root>/.tools/tsc` is read through the root's grant.
under_root() { case $1/ in "$root"/*) return 0 ;; esac; return 1; }
caps=(-c exec -c fs:read:workspace -c "fs:write:$root")
under_root "$(dirname "$out")" || caps+=(-c "fs:write:$(dirname "$out")")
# Readable: the repository, the binary, and for each toolchain the directory
# its command is found in and where it is installed — two levels above the
# binary the command resolves to, through any link.
read_dir() {
  for dir; do
    [ -e "$dir" ] || continue
    dir=$(realpath "$dir")
    under_root "$dir" || caps+=(-c "fs:read:$dir")
  done
  return 0
}
read_dir "$(dirname "$here")" "$(dirname "$bin")"
for tool in python3 javac kotlinc go callgraph dotnet node cargo rustc gnatmake fpc php cmake clang clang++; do
  path=$(command -v "$tool" 2>/dev/null) || continue
  read_dir "$(dirname "$path")" "$(dirname "$(dirname "$(realpath "$path")")")"
done
read_dir /etc/php /usr/share/zoneinfo \
  "${HOME}/.nuget" "${HOME}/.cargo" "${HOME}/.rustup" "${CARGO_HOME:-}" "${RUSTUP_HOME:-}"
command -v go >/dev/null && read_dir "$(go env GOMODCACHE)"
for dir in ${NODE_PATH:+${NODE_PATH//:/ }}; do read_dir "$dir"; done

dotnet_root=${DOTNET_ROOT:-}
if [ -z "$dotnet_root" ] && command -v dotnet >/dev/null; then
  dotnet_root=$(dirname "$(realpath "$(command -v dotnet)")")
fi
modcache=$(command -v go >/dev/null && go env GOMODCACHE || true)
# A `cmake` pip installed is a Python launcher, and the sandbox's Python does
# not see the package it launches: the binary CMake itself names goes first.
cmake_dir=
if command -v cmake >/dev/null; then
  probe="$(dirname "$out")/.cmake-command.cmake"
  echo 'message("${CMAKE_COMMAND}")' > "$probe"
  cmake_dir=$(dirname "$(cmake -P "$probe" 2>&1)")
  rm -f "$probe"
  read_dir "$cmake_dir" "$(dirname "$cmake_dir")/share"
fi

# The sandbox runs the command as one string, split on spaces: the PATH passed in
# keeps only directories that exist, hold no space and are not Windows' (/mnt/).
sandbox_path=
IFS=: read -ra entries <<< "${cmake_dir:+$cmake_dir:}$PATH"
for dir in "${entries[@]}"; do
  case $dir in *' '*|/mnt/*|'') continue ;; esac
  [ -d "$dir" ] && sandbox_path=${sandbox_path:+$sandbox_path:}$dir
done
for var in NODE_PATH DOTNET_ROOT RUSTUP_HOME CARGO_HOME; do
  case ${!var:-} in *' '*) echo "$var holds a space: the sandbox would split it" >&2; exit 1 ;; esac
done
case $dotnet_root$root$here$bin$out in *' '*) echo "a path holds a space: the sandbox would split it" >&2; exit 1 ;; esac

"$sandbox" run -t 3 -w "$root" "${caps[@]}" --timeout "${MUUNDO_E2E_TIMEOUT:-7100}" \
  "env PATH=$sandbox_path RAYON_NUM_THREADS=${RAYON_NUM_THREADS:-2} GOCACHE=$root/.gocache GOMODCACHE=$modcache \
GOPROXY=off CGO_ENABLED=0 GOFLAGS=-mod=mod NODE_PATH=${NODE_PATH:-} DOTNET_ROOT=$dotnet_root ${MUUNDO_CSHARP_CHECKER:+MUUNDO_CSHARP_CHECKER=$MUUNDO_CSHARP_CHECKER} \
${RUSTUP_HOME:+RUSTUP_HOME=$RUSTUP_HOME} ${CARGO_HOME:+CARGO_HOME=$CARGO_HOME} CARGO_NET_OFFLINE=true \
python3 $here/e2e_calls.py $stress --bin $bin --root $root --json $out ${*:+--only $*}"
