#!/usr/bin/env bash
# Fail an end-to-end job whose Postgres reported a deadlock.
#
#   scripts/ci-pg-deadlocks.sh <postgres-container-id>
#
# In a workflow, after the tests, with `if: always()`:
#
#   run: bash scripts/ci-pg-deadlocks.sh "${{ job.services.postgres.id }}"
#
# The one check for every suite that runs 2 or more replicas. Postgres ends
# one side of a deadlock and Ordo retries much of its background work, so a
# suite passes over one: `deadlock detected` came 4 to 6 times in green jobs
# before anyone read the log (2026-12-27, security events). It reads the
# server's own log because every deadlock is there, whoever retried it. A log
# that cannot be read, or is empty, fails too: it would prove nothing.
set -euo pipefail

container=${1:?usage: ci-pg-deadlocks.sh <postgres-container-id>}
log=$(mktemp)
trap 'rm -f "$log"' EXIT

# Into a file once: under pipefail, `docker logs | grep -q` fails when grep
# stops at its match.
docker logs "$container" >"$log" 2>&1 || { cat "$log" >&2; echo "FAIL: the Postgres log could not be read" >&2; exit 1; }
[ -s "$log" ] || { echo "FAIL: the Postgres log is empty" >&2; exit 1; }

count=$(grep -c 'deadlock detected' "$log" || true)
if [ "$count" -gt 0 ]; then
  # The lines after it name both transactions and what each waited for.
  grep -A 7 'deadlock detected' "$log" | head -80
  echo "FAIL: Postgres reported $count deadlock(s) during this run" >&2
  exit 1
fi
echo "No deadlock in $(wc -l <"$log" | tr -d ' ') lines of the Postgres log"
