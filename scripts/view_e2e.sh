#!/usr/bin/env bash
# The end-to-end test of `muundo view` (scripts/view_e2e.cjs), killed from
# outside after 240 seconds. It is not part of `cargo test`: it needs Node,
# playwright-core and a Chromium. CI runs it in rust-tests.yml, job `view-browser`.
#
# usage: PLAYWRIGHT_CORE=<dir> [CHROMIUM=<exe>] [MUUNDO=<bin>] scripts/view_e2e.sh
set -euo pipefail
exec timeout --signal=KILL 240 node "$(dirname "$0")/view_e2e.cjs" "$@"
