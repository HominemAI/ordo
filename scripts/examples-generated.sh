#!/usr/bin/env bash
# The example apps' generated clients (web/src/generated and
# web/src/interface.json) are committed. This writes each one again and fails
# when a file differs from the commit, so a changed `.ordo` file or generator
# never ships with an old client (board `small-defects-confirmed-2026-12-30`).
#
#   scripts/examples-generated.sh          build `ordo`, then check
#   ORDO=<binary> scripts/examples-generated.sh   check with that binary
#
# What it wrote stays in the tree: review it and commit it.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

if [ -z "${ORDO:-}" ]; then
  cargo build --quiet -p ordo-cli
  ORDO="${CARGO_TARGET_DIR:-$PWD/target}/debug/ordo"
fi
case "$ORDO" in /*) ;; *) ORDO="$PWD/$ORDO" ;; esac
export ORDO

stale=()
for gen in examples/*/web/gen.sh; do
  web=$(dirname "$gen")
  sh "$gen" >/dev/null
  changed=$(git status --porcelain --untracked-files=all -- "$web/src/generated" "$web/src/interface.json")
  if [ -n "$changed" ]; then
    stale+=("$web")
    printf '%s\n' "$changed"
    git --no-pager diff --stat -- "$web/src/generated" "$web/src/interface.json"
  fi
done

if [ ${#stale[@]} -gt 0 ]; then
  echo "FAIL: these generated clients are not what their .ordo file gives: ${stale[*]}"
  echo "Run scripts/examples-generated.sh, then review and commit what it wrote."
  exit 1
fi
echo "Every example's generated client is current."
