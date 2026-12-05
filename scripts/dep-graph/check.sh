#!/usr/bin/env bash
# The ratchet on the file-level dependency cycles inside a crate
# (2026-12-05): fails when the largest cycle among a crate's src files grows
# past its limit in LIMITS. Lower a limit when a cut shrinks the cycle;
# never raise it (docs/plan-host-split.md, item 14). Reads text only,
# compiles nothing, a few seconds.
#
#   scripts/dep-graph/check.sh
#
# Run by scripts/pre-push.sh and by the `changes (ci)` job in ci.yml.
set -euo pipefail

# crate=largest cycle allowed. ordo-host: item 14, 67 files to 4.
# ordo-evolution 21 to 5, ordo-exec 8 to 3, ordo-signin 9 to 2 (2026-12-05).
LIMITS=(
  ordo-host=4
  ordo-evolution=5
  ordo-exec=3
  ordo-signin=2
  ordo-api=5
)

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
out=$(mktemp -d)
trap 'rm -rf "$out"' EXIT

python3 "$here/graph.py" "$root" "$out" >/dev/null
args=()
for l in "${LIMITS[@]}"; do args+=(--max "$l"); done
python3 "$here/cycles.py" "$out/graph.json" "${args[@]}"
