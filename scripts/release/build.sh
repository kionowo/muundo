#!/usr/bin/env bash
# Build `muundo`, `muundo-server` and `muundo-mcp` for one target, the way the
# release does, so that two builds of one commit are the same bytes:
#
#   RUST_TOOLCHAIN=1.99.1 bash scripts/release/build.sh <target>
#
# Run from the workspace root. On Linux the release runs this inside
# manylinux_2_28 through scripts/release/linux.sh; call that instead there.
#
# - The toolchain is exactly RUST_TOOLCHAIN (release.yml's `RUST_TOOLCHAIN`).
# - No absolute path reaches a binary: the workspace and the cargo home are
#   remapped, in Rust code (`--remap-path-prefix`) and in the grammars' C
#   (`-ffile-prefix-map`, `__FILE__` in their asserts), to /muundo and /cargo.
# - `--locked`: the crates are the ones Cargo.lock names, nothing newer.
# - SOURCE_DATE_EPOCH is the commit's time, for anything that stamps a date.
set -euo pipefail

target=${1:?usage: build.sh <target>}
: "${RUST_TOOLCHAIN:?set RUST_TOOLCHAIN to the release toolchain (release.yml)}"
export RUSTUP_TOOLCHAIN=$RUST_TOOLCHAIN
export SOURCE_DATE_EPOCH=${SOURCE_DATE_EPOCH:-$(git log -1 --format=%ct)}

# The paths the compilers see are Windows paths on Windows (Git Bash).
native() {
  if command -v cygpath > /dev/null 2>&1; then cygpath -w "$1"; else printf '%s\n' "$1"; fi
}
workspace=$(native "$(pwd -P)")
CARGO_HOME=$(native "${CARGO_HOME:-$HOME/.cargo}")
export CARGO_HOME

remap="--remap-path-prefix=$workspace=/muundo --remap-path-prefix=$CARGO_HOME=/cargo"
case $target in
  *-windows-msvc)
    # /Brepro: the linker writes a content hash where the PE timestamp goes.
    export RUSTFLAGS="$remap -Clink-arg=/Brepro"
    export CFLAGS="/Brepro /d1trimfile:$workspace\\ /d1trimfile:$CARGO_HOME\\"
    ;;
  *)
    export RUSTFLAGS="$remap"
    export CFLAGS="-ffile-prefix-map=$workspace=/muundo -ffile-prefix-map=$CARGO_HOME=/cargo"
    ;;
esac
export CXXFLAGS=$CFLAGS

rustc --version
cargo --version
echo "SOURCE_DATE_EPOCH=$SOURCE_DATE_EPOCH RUSTFLAGS=$RUSTFLAGS CFLAGS=$CFLAGS"
cargo build --release --locked --target "$target" -p muundo-cli -p muundo-server -p muundo-mcp
