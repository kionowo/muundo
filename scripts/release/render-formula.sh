#!/usr/bin/env bash
# Print the Homebrew formula for one release on stdout.
#
#     bash scripts/release/render-formula.sh 0.1.0 \
#         <sha macOS arm64> <sha macOS x86_64> <sha Linux arm64> <sha Linux x86_64>
#
# Each SHA-256 is the one in the `.sha256` beside the archive
# (scripts/release/archive.py). Used by .github/workflows/homebrew.yml, which
# commits the result to kionowo/homebrew-muundo; nothing else writes that file.
set -euo pipefail

[ $# -eq 5 ] || { echo "usage: $0 VERSION MAC_ARM_SHA MAC_INTEL_SHA LINUX_ARM_SHA LINUX_INTEL_SHA" >&2; exit 2; }
version=$1
shift
for sha in "$@"; do
  [[ $sha =~ ^[0-9a-f]{64}$ ]] || { echo "not a SHA-256: $sha" >&2; exit 2; }
done
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+([-+][0-9A-Za-z.+-]+)?$ ]] || { echo "not a version: $version" >&2; exit 2; }
mac_arm=$1 mac_intel=$2 linux_arm=$3 linux_intel=$4

cat <<RUBY
# Rendered by .github/workflows/homebrew.yml in kionowo/muundo on every
# release: the version and the four SHA-256s below are overwritten, so a
# change made here by hand is lost. Edit scripts/release/render-formula.sh in
# kionowo/muundo instead.
class Muundo < Formula
  desc "Typed code graph computed from source: entities, calls, metrics, dependencies"
  homepage "https://docs.muundo.dev/"
  version "$version"
  license "Apache-2.0"

  on_macos do
    on_arm do
      url "https://github.com/kionowo/muundo/releases/download/v#{version}/muundo-#{version}-aarch64-apple-darwin.tar.gz"
      sha256 "$mac_arm"
    end
    on_intel do
      url "https://github.com/kionowo/muundo/releases/download/v#{version}/muundo-#{version}-x86_64-apple-darwin.tar.gz"
      sha256 "$mac_intel"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/kionowo/muundo/releases/download/v#{version}/muundo-#{version}-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "$linux_arm"
    end
    on_intel do
      url "https://github.com/kionowo/muundo/releases/download/v#{version}/muundo-#{version}-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "$linux_intel"
    end
  end

  def install
    bin.install "muundo", "muundo-server", "muundo-mcp"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/muundo --version")
    assert_match "Muundo", shell_output("#{bin}/muundo info")
  end
end
RUBY
