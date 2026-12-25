#!/usr/bin/env bash
# The Linux release binaries, built and checked inside manylinux_2_28
# (AlmaLinux 8, glibc 2.28), so that they run on RHEL 8 and anything newer.
#
#   RUST_TOOLCHAIN=1.99.1 bash scripts/release/linux.sh build <target>
#   bash scripts/release/linux.sh check <target>
#
# Run from the workspace root, with docker. `build` runs scripts/release/build.sh
# in the image, which is pinned by digest: the same image, toolchain and commit
# give the same bytes. `check` fails when a binary needs a glibc symbol newer
# than the floor, then runs `muundo analyze` in that image, on glibc 2.28.
#
# MOUNT (default /muundo) and CONTAINER_CARGO_HOME (default /tmp/cargo) move
# the build elsewhere inside the container; the release's second build does,
# to prove no path reaches the binaries.
set -euo pipefail

cmd=${1:?usage: linux.sh build|check <target>}
target=${2:?usage: linux.sh build|check <target>}
floor=2.28
case $target in
  # quay.io/pypa/manylinux_2_28_*:2026.10.24-1
  x86_64-unknown-linux-gnu) image=quay.io/pypa/manylinux_2_28_x86_64@sha256:a57da7c5fcbdc2df58c0f95f10a6fd676e5ea98097d93e70d20db52c926db2b0 ;;
  aarch64-unknown-linux-gnu) image=quay.io/pypa/manylinux_2_28_aarch64@sha256:98f9eacf40f95fa2f890c646147c413c3dc93c130611bb18f9ee9e7c4be802a5 ;;
  *) echo "linux.sh: $target is not a Linux release target" >&2; exit 2 ;;
esac

case $cmd in
  build)
    : "${RUST_TOOLCHAIN:?set RUST_TOOLCHAIN to the release toolchain (release.yml)}"
    SOURCE_DATE_EPOCH=${SOURCE_DATE_EPOCH:-$(git log -1 --format=%ct)}
    export RUST_TOOLCHAIN SOURCE_DATE_EPOCH
    mount=${MOUNT:-/muundo}
    docker run --rm -u "$(id -u):$(id -g)" -v "$PWD:$mount" -w "$mount" \
      -e HOME=/tmp/home -e RUSTUP_HOME=/tmp/rustup -e CARGO_HOME="${CONTAINER_CARGO_HOME:-/tmp/cargo}" \
      -e RUST_TOOLCHAIN -e SOURCE_DATE_EPOCH -e TARGET="$target" \
      "$image" bash -euo pipefail -c '
        mkdir -p "$HOME"
        curl -sSf https://sh.rustup.rs | sh -s -- -y -q --no-modify-path --profile minimal --default-toolchain "$RUST_TOOLCHAIN"
        export PATH="$CARGO_HOME/bin:$PATH"
        gcc --version | sed -n 1p
        bash scripts/release/build.sh "$TARGET"'
    ;;
  check)
    bin=target/$target/release
    for b in muundo muundo-server muundo-mcp; do
      newest=$(objdump -T "$bin/$b" | grep -o 'GLIBC_[0-9][0-9.]*' | sed 's/^GLIBC_//' | sort -Vu | tail -1)
      echo "$b: newest glibc symbol GLIBC_$newest (floor $floor); needs: $(readelf -d "$bin/$b" | sed -n 's/.*NEEDED.*\[\(.*\)\]/\1/p' | tr '\n' ' ')"
      if [ "$(printf '%s\n%s\n' "$newest" "$floor" | sort -V | tail -1)" != "$floor" ]; then
        echo "::error::$b needs GLIBC_$newest, newer than the $floor floor (RHEL 8)"
        exit 1
      fi
    done
    docker run --rm -v "$PWD:/w:ro" -w /w "$image" bash -euo pipefail -c \
      "ldd --version | sed -n 1p >&2;$bin/muundo analyze --root examples --output compact" > report-glibc-floor.json
    python3 -c "import json; d = json.load(open('report-glibc-floor.json'))['data']; assert d['entities'], 'no entity'; print('on glibc $floor:', len(d['entities']), 'entities')"
    ;;
  *) echo "linux.sh: unknown command $cmd" >&2; exit 2 ;;
esac
