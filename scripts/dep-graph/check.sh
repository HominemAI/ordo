#!/usr/bin/env bash
# The ratchet on ordo-host's dependency cycle (2026-12-05): fails when the
# largest cycle among crates/ordo-host/src files grows past MAX. Lower MAX
# when a cut shrinks the cycle; never raise it (docs/plan-host-split.md,
# item 14). Reads text only, compiles nothing, a few seconds.
#
#   scripts/dep-graph/check.sh
#
# Run by scripts/pre-push.sh and by the `changes (ci)` job in ci.yml.
set -euo pipefail

MAX=4

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
out=$(mktemp -d)
trap 'rm -rf "$out"' EXIT

python3 "$here/graph.py" "$root" "$out" >/dev/null
python3 "$here/cycles.py" "$out/graph.json" --max "$MAX"
