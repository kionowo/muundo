#!/usr/bin/env bash
# Compare each target's two release builds byte for byte.
#
#   REPRODUCIBLE="<target> ..." bash scripts/release/compare.sh <dir>
#
# <dir> holds the artifacts binaries-<target> (the build) and rebuilt-<target>
# (the same commit built from another directory with another cargo home).
# Prints the hash of every file of both archives. A target named in
# REPRODUCIBLE whose two archives differ fails; any other is a warning.
set -euo pipefail

dir=${1:?usage: compare.sh <dir>}
gated=" ${REPRODUCIBLE:-} "
status=0
work=$(mktemp -d)
for first in "$dir"/binaries-*; do
  target=${first##*/binaries-}
  second=$dir/rebuilt-$target
  for archive in "$first"/muundo-*.tar.gz "$first"/muundo-*.zip; do
    [ -e "$archive" ] && break
  done
  archive=${archive##*/}
  echo "== $target ($archive)"
  for side in "$first" "$second"; do
    out=$work/$target/$(basename "$side")
    mkdir -p "$out"
    case $archive in
      *.zip) unzip -q "$side/$archive" -d "$out" ;;
      *) tar xzf "$side/$archive" -C "$out" ;;
    esac
    (cd "$out" && find . -type f | sort | xargs sha256sum | sed "s|^|  $(basename "$side"): |")
  done
  a=$(sha256sum < "$first/$archive" | cut -d' ' -f1)
  b=$(sha256sum < "$second/$archive" | cut -d' ' -f1)
  echo "  archive: build $a, rebuild $b"
  if [ "$a" = "$b" ]; then
    echo "::notice::$target is byte-reproducible: $archive $a"
  elif [[ $gated == *" $target "* ]]; then
    echo "::error::$target is not reproducible: $archive is $a, rebuilt $b"
    status=1
  else
    echo "::warning::$target is not byte-reproducible (not gated): $archive is $a, rebuilt $b"
  fi
done
exit $status
