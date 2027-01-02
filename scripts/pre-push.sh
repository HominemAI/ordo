#!/usr/bin/env bash
# Run before every push (AGENTS.md, owner ask 2026-12-02). It runs here what
# cost extra CI rounds on pull requests 125 to 134: a source file missing
# from .config/ci-test-map.json, a stale coverage inventory, fmt and clippy,
# the tests a change reaches, and the board and checklist disagreeing.
#
#   scripts/pre-push.sh                 the checks and the reached tests
#   scripts/pre-push.sh --e2e v3        also one notes Playwright project,
#                                       alone (--no-deps)
#   scripts/pre-push.sh --no-tests      the checks, no cargo tests
#   scripts/pre-push.sh --base <ref>    diff against <ref> (default
#                                       origin/bleeding)
#
# ORDO_PREPUSH_MIN_FREE_GB (default 30): the tests are refused, and the
# run fails, with less free disk than this.
#
# It checks the committed branch: commit first. The tests that need
# Postgres read ORDO_PG_* as CI does (.claude/skills/testing/SKILL.md);
# the notes e2e needs the binaries built and Postgres as docs/howto-e2e.md
# says. Never run it while another cargo build or suite runs.
set -euo pipefail

base=origin/bleeding
e2e=""
tests=1
while [ $# -gt 0 ]; do
  case "$1" in
    --base) base="${2:?--base needs a ref}"; shift 2 ;;
    --e2e) e2e="${2:?--e2e needs a notes Playwright project, e.g. v3}"; shift 2 ;;
    --no-tests) tests=0; shift ;;
    -h|--help) sed -n '2,20p' "$0"; exit 0 ;;
    *) echo "unknown argument: $1 (see --help)" >&2; exit 2 ;;
  esac
done

root=$(git rev-parse --show-toplevel)
cd "$root"
failed=()
step() { printf '\n== %s\n' "$*"; }
fail() { echo "FAIL: $*"; failed+=("$1"); }

if [ -n "$(git status --porcelain --untracked-files=no)" ]; then
  echo "Uncommitted changes: this checks the committed branch. Commit them first to check them too."
fi

git fetch -q origin bleeding 2>/dev/null || echo "Could not fetch origin/bleeding; using the local ref."
mb=$(git merge-base "$base" HEAD)

step "What this branch reaches against $base (merge-base ${mb:0:12}), as its pull request into bleeding"
out=$(EVENT=pull_request BASE_REF=bleeding node scripts/ci-affected.mjs --diff "$mb")
val() { printf '%s\n' "$out" | sed -n "s/^$1=//p"; }
printf '%s\n' "$out" | grep -E '^(reason|full|crates|test_filter|host|upgrade|generated|authz|clients|examples)='
crates=$(val crates)
filter=$(val test_filter)

step "The CI filter's own tests and the ordo-host test map"
log=$(mktemp)
node scripts/ci-affected.test.mjs >"$log" 2>&1 || { grep -E '^FAIL' "$log" || tail -20 "$log"; fail ci-affected.test; }
rm -f "$log"

step "New ordo-host test files are named in .config/ci-test-map.json"
for f in $(git diff --name-only --diff-filter=A "$mb" HEAD -- 'crates/ordo-host/tests/*.rs' 'crates/ordo-host/tests/*/main.rs'); do
  bin=$(basename "$f" .rs)
  [ "$bin" = main ] && bin=$(basename "$(dirname "$f")")
  # A helper module under tests/ is not a binary.
  case "$f" in crates/ordo-host/tests/*/*) [ "$(basename "$f")" = main.rs ] || continue ;; esac
  if ! node -e 'const m=require("./.config/ci-test-map.json").files; process.exit(Object.values(m).some(v=>Array.isArray(v)&&v.includes(process.argv[1]))?0:1)' "$bin"; then
    fail "ci-test-map: $bin"
    echo "  $f is a new test binary that no list in .config/ci-test-map.json names."
    echo "  Add \"$bin\" to the list of each crates/ordo-host/src file it tests, or the push to bleeding"
    echo "  runs it only when an \"all\" file changes."
  fi
done

step "Coverage inventory (coverage/web-inventory.json)"
node scripts/web-coverage-inventory.mjs write >/dev/null
if ! git diff --quiet -- coverage/web-inventory.json; then
  fail web-inventory
  echo "  coverage/web-inventory.json was stale and is now rewritten: review it and commit it."
fi
node --test scripts/web-coverage.test.mjs >/dev/null 2>&1 || fail "web-coverage.test (node --test scripts/web-coverage.test.mjs)"

step "The board and the roadmap checklist agree"
node scripts/board-agrees.mjs || fail board-agrees
python3 scripts/board_test.py >/dev/null 2>&1 || fail "board_test (python3 scripts/board_test.py)"

step "Layers: each crate states its layer, none reaches up, unit cycles only shrink"
node scripts/layers.mjs || fail "layers (node scripts/layers.mjs; AGENTS.md rule 12)"

step "One cryptographic library: ring is not compiled"
{ node --test scripts/no-ring.test.mjs >/dev/null && node scripts/no-ring.mjs; } ||
  fail "no-ring (node scripts/no-ring.mjs)"

step "Settings: each is read by ordo-env, the list of the rest only shrinks"
{ node --test scripts/settings-reader.test.mjs >/dev/null && node scripts/settings-reader.mjs; } ||
  fail "settings-reader (node scripts/settings-reader.mjs; AGENTS.md rule 9)"

step "Host dependency cycle: the largest cycle in ordo-host only shrinks"
bash scripts/dep-graph/check.sh || fail "host-cycle (scripts/dep-graph/check.sh; docs/plan-host-split.md item 14)"

if [ "$(val generated)" = true ]; then
  step "The examples' generated clients are current"
  { node --test scripts/examples-generated.test.mjs >/dev/null && bash scripts/examples-generated.sh; } || fail "examples-generated (scripts/examples-generated.sh; commit what it wrote)"
fi

if [ "$crates" != "" ]; then
  step "cargo fmt"
  cargo fmt --all -- --check >/dev/null || fail "fmt (run cargo fmt --all)"

  pkgs=()
  if [ "$crates" = all ]; then pkgs=(--workspace); else for c in $crates; do pkgs+=(-p "$c"); done; fi
  step "cargo clippy on ${crates}"
  cargo clippy "${pkgs[@]}" --all-targets -- -D warnings || fail clippy

  # A full run leaves about 17 GB of test databases (measured 2026-12-04),
  # and a full disk fails tests in 0.1 s each with "No space left on
  # device". Start from an empty default cluster, then refuse a run the
  # disk cannot hold. A cluster named by ORDO_PGDATA is the caller's and is
  # left alone.
  reset_cluster() {
    [ -z "${ORDO_PGDATA:-}" ] || return 0
    scripts/conformance-pg.sh reset 2>&1 | sed 's/^/  /' || true
  }
  if [ "$tests" = 1 ]; then
    step "The default test cluster starts empty"
    reset_cluster
    need=${ORDO_PREPUSH_MIN_FREE_GB:-30}
    free=$(df -Pk "$root" | awk 'NR==2 {print int($4/1048576)}')
    if [ "$free" -lt "$need" ]; then
      step "Free disk"
      fail "disk: ${free} GB free, the tests need ${need}"
      echo "  A test run leaves about 17 GB of test databases, and the build grows too."
      echo "  Empty the throwaway test cluster: scripts/conformance-pg.sh destroy && scripts/conformance-pg.sh start"
      echo "  Clear the incremental build cache: ./clean-build-artifacts.sh"
      echo "  Or lower the floor: ORDO_PREPUSH_MIN_FREE_GB=<GB> scripts/pre-push.sh, or run --no-tests."
      tests=0
    fi
  fi

  if [ "$tests" = 1 ]; then
    step "The tests this branch reaches (nextest, filter: ${filter:-every test})"
    args=(--no-fail-fast --no-tests warn)
    [ -n "$filter" ] && args+=(-E "$filter")
    if cargo nextest run "${pkgs[@]}" "${args[@]}"; then
      # Passed: nothing in the databases is wanted. A failed run keeps
      # them, to be looked at.
      reset_cluster
    else
      fail tests
    fi
  fi
else
  step "No crate reached: no cargo"
fi

if [ -n "$e2e" ]; then
  step "notes e2e: --project=$e2e --no-deps"
  (cd examples/notes/e2e && npx playwright test --project="$e2e" --no-deps) || fail "e2e $e2e"
fi

echo
if [ ${#failed[@]} -gt 0 ]; then
  echo "pre-push: ${#failed[@]} failed: ${failed[*]}"
  exit 1
fi
echo "pre-push: all passed. The pull request into bleeding runs these plus the tests no local Postgres reaches; e2e runs after the merge."
