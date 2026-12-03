#!/usr/bin/env bash
# One command: build what the stack needs, then run every end-to-end test.
#
#     bash examples/notes/e2e/run.sh                   # all use cases
#     bash examples/notes/e2e/run.sh --project=api     # request level only, no browser
#     bash examples/notes/e2e/run.sh -g "shared note"  # one use case by name
#     bash examples/notes/e2e/run.sh --groups          # every group at once (groups.mjs)
#     bash examples/notes/e2e/run.sh --groups seal     # one group, on its own stack
#
# Arguments go to `playwright test`. Playwright starts the throwaway stack
# (stack.sh) before the first test and stops it after the last. The report
# is in examples/notes/e2e/report/html, failures' traces in test-results/.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../../.." && pwd)

if [ "${E2E_SKIP_BUILD:-0}" != 1 ]; then
  (cd "$repo" && cargo build -p ordo-cli -p ordo-host -p ordo-identity-service)
fi
[ -d "$repo/examples/notes/web/node_modules" ] || (cd "$repo/examples/notes/web" && npm ci)
[ -d "$here/node_modules" ] || (cd "$here" && npm ci)
(cd "$here" && npx playwright install chromium webkit firefox >/dev/null)

cd "$here"
status=0
# `--groups [name...]`: each group of groups.mjs (or the ones named) on a
# stack of its own, all at once, as CI runs them. Each writes
# report-<group>/ and group-<group>.log; the run fails if any group does.
if [ "${1:-}" = --groups ]; then
  shift
  names=("$@")
  [ ${#names[@]} -gt 0 ] || read -r -a names <<<"$(node -e "import('./groups.mjs').then((m) => console.log(m.GROUPS.map((g) => g.name).join(' ')))")"
  pids=()
  for g in "${names[@]}"; do
    E2E_GROUP=$g npx playwright test --reporter=list >"group-$g.log" 2>&1 &
    pids+=("$!")
  done
  for i in "${!names[@]}"; do
    if wait "${pids[$i]}"; then echo "group ${names[$i]}: passed"; else echo "group ${names[$i]}: FAILED (group-${names[$i]}.log)"; status=1; fi
  done
  exit "$status"
fi
npx playwright test "$@" || status=$?
node summary.mjs || true
exit "$status"
