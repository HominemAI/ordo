#!/usr/bin/env bash
# Run the workspace's tests in shards with cargo-nextest (owner ruling
# 2026-11-01, board task `cut-test-time-by-building-and`).
#
#   scripts/ci-test-shard.sh unit           every crate's unit tests, and the
#                                           test files that need no database
#   scripts/ci-test-shard.sh unit --list    print the unit tier's tests only
#   scripts/ci-test-shard.sh doc            the doc tests (nextest runs none)
#   scripts/ci-test-shard.sh rest           every other test but ordo-host's
#   scripts/ci-test-shard.sh rest K N       the same, shard K of N (1-based);
#                                           CI runs `rest 1 3`, `rest 2 3`
#                                           and `rest 3 3`
#   scripts/ci-test-shard.sh rest K N --list    print shard K's tests only
#   scripts/ci-test-shard.sh host K N       ordo-host's other test files,
#                                           shard K of N (1-based)
#   scripts/ci-test-shard.sh host K N --list    print shard K's tests only
#   scripts/ci-test-shard.sh perf           the load and stress tests, alone
#   scripts/ci-test-shard.sh perf --list    print the perf tests only
#   scripts/ci-test-shard.sh run ARGS...    `nextest run ARGS` over every crate
#                                           but ordo-host, for the workflow's
#                                           named checks
#
# The tiers (owner ruling 2026-11-02, board task
# `test-in-proportion-to-the-change` asks 4 and 5): `unit` needs no
# database and no running instance, and CI runs it first. `rest` and
# `host` need Postgres. No test runs in two tiers: NO_DATABASE below is
# the one list of test files that move to `unit`, and DB_UNIT the one
# list of unit tests that stay out of it (found by running `unit` with
# no Postgres reachable). A file joins it only
# when reading it shows it touches no database, server or process; when
# unsure, it stays out.
#
# Each mode builds what it runs. One build shipped to every shard was
# tried and dropped (ask 5): its download took longer than the build.
#
# The `host` and `rest` shards split their tests by measured time
# (scripts/ci-shard-plan.mjs, .config/ci-host-timings.json), so each shard
# gets about the same test time. The plan is joined to the mode's own
# filter, so a whole binary in a plan never brings back a test the mode
# leaves out. Refresh the timings with
# `node scripts/ci-shard-plan.mjs refresh <run-id>` after a full run.
# Which tests must not run at once is in .config/nextest.toml. The tests
# that need the server to themselves run in a second pass, alone.
#
# Load and stress tests (owner ruling 2026-11-02, board task
# `time-sensitive-tests-fail-when-other-tests` ask 1) run in `perf` and in
# no other mode. PERF below is the one list of them. CI runs `perf` in a
# job of its own, on pull requests to `main`, nightly, by hand and with
# `ci: full`; a plain push to `bleeding` runs none of them. A test belongs
# there when its point is capacity or speed: a peak connection count, many
# people at once, a latency budget. A test that checks a feature works
# stays in its tier, even when it uses time.
#
# On a push to `bleeding`, scripts/ci-affected.mjs narrows each mode:
#
# - ORDO_CI_CRATES: the crates the change reaches, space separated. Each
#   mode builds only those. Unset or `all` means every crate.
# - ORDO_CI_FILTER: a nextest filterset of the tests it reaches (one test
#   file, or the files .config/ci-test-map.json maps an ordo-host source
#   file to). Joined to each mode's own filter. Unset or empty means every
#   test.
# - ORDO_CI_TESTS_ONLY: crates whose tests alone changed. Their doc tests
#   do not run.
#
# A narrowed shard may hold no test at all; that passes.
set -euo pipefail

# Test files that need no database and no running instance: each scans
# the workspace's source. `package::binary`, one per line.
NO_DATABASE="
ordo-api::door_refusal_scan
ordo-console::door_scan
ordo-door-client::one_door_client
ordo-host::auth_store_failure_scan
ordo-host::blob_error_text_scan
ordo-host::custody_error_text_scan
ordo-host::db_error_text_scan
ordo-host::edge_scan
ordo-host::mail_error_text_scan
ordo-host::provider_client_scan
ordo-host::stored_bytes_scan
"

# The load and stress tests, by name. `perf` runs them one at a time with
# the server to itself, ignored ones included; every other mode leaves
# them out.
PERF='(binary_id(ordo-exec::route_many_tenants) & test(=walking_many_tenants_at_boot_holds_only_a_few_connections))
  | (binary_id(ordo-host::notes_app) & test(=connections_thirty_people_sign_up_on_a_default_server))
  | (binary_id(ordo-host::routines) & test(=requests_beside_a_backlog_of_slow_runs))
  | (binary_id(ordo-host::store_pool_stress) & test(=the_store_pool_stays_free_under_the_e2e_shape))
  | binary_id(ordo-host::versions_memory)'

# ordo-host test files with no test outside PERF: the `host` shards do not
# build them. Keep in step with PERF above.
PERF_ONLY_HOST="store_pool_stress versions_memory"

# Unit tests that need Postgres. They run in `rest`, beside the test files
# that need it too, and never in `unit`.
DB_UNIT='binary_id(ordo-cli) & (
    test(=dev::tests::dev_honours_cors_and_passkey_settings_when_set_and_ignores_them_when_not)
  | test(=dev::tests::the_printed_token_calls_a_real_op_over_real_http)
  | test(=dev_db::tests::a_foreign_table_survives_a_reset_and_ordos_own_are_reset))'

mode="${1:?usage: ci-test-shard.sh unit | doc | rest [K N [--list]] | host K N [--list] | perf [--list] | run ARGS}"
crates="${ORDO_CI_CRATES:-all}"
reach="${ORDO_CI_FILTER:-}"
tests_only=" ${ORDO_CI_TESTS_ONLY:-} "
all=0
[ "${crates// /}" = all ] && all=1

no_db=""
for b in $NO_DATABASE; do no_db="${no_db:+$no_db | }binary_id($b)"; done

# Whether this change reaches crate $1.
reached() { [ "$all" = 1 ] || [[ " $crates " == *" $1 "* ]]; }

# A mode's own filter, narrowed to what the change reaches.
narrow() {
  if [ -n "$reach" ]; then echo "($1) & ($reach)"; else echo "$1"; fi
}

# `nextest MODE BUILD... -- RUN...`: cargo nextest MODE with both lists.
nextest() {
  local sub=$1 build=()
  shift
  while [ $# -gt 0 ] && [ "$1" != -- ]; do build+=("$1"); shift; done
  shift
  cargo nextest "$sub" ${build[@]+"${build[@]}"} "$@"
}

case "$mode" in
  unit)
    # Each reached crate's lib and bins, and its NO_DATABASE files.
    build=()
    if [ "$all" = 1 ]; then
      build=(--workspace)
    else
      for c in $crates; do build+=(-p "$c"); done
    fi
    if [ ${#build[@]} -eq 0 ]; then
      echo "No crate to test."
      exit 0
    fi
    build+=(--lib --bins)
    for b in $NO_DATABASE; do
      if reached "${b%%::*}"; then build+=(--test "${b#*::}"); fi
    done
    filter=$(narrow "(kind(lib) | kind(bin) | $no_db) & not ($DB_UNIT) & not ($PERF)")
    if [ "${2:-}" = "--list" ]; then
      nextest list "${build[@]}" -- -E "$filter"
      exit 0
    fi
    nextest run "${build[@]}" -- --no-fail-fast --no-tests warn -E "$filter"
    ;;
  doc)
    # --no-fail-fast: one failing crate must not hide the rest.
    if [ "$all" = 1 ]; then
      cargo test --workspace --doc --no-fail-fast
    else
      pkgs=()
      for c in $crates; do
        [[ "$tests_only" == *" $c "* ]] || pkgs+=(-p "$c")
      done
      if [ ${#pkgs[@]} -gt 0 ]; then
        cargo test "${pkgs[@]}" --doc --no-fail-fast
      else
        echo "No reached crate's code changed: no doc tests."
      fi
    fi
    ;;
  rest)
    # Shard K of N (owner ask 2026-12-02: no Rust job over about 12
    # minutes); with no K, every test of the tier.
    k="${2:-1}"
    n="${3:-1}"
    # These run after the rest, one at a time, with nothing beside them,
    # in shard 1 only. route_many_tenants counts the server's connections
    # (its peak count is in PERF). group(timing-alone) is the tests that
    # wait on real time and cannot use a test clock, each with its reason
    # in .config/nextest.toml. pool_idle runs on a test clock now and needs
    # no pass of its own.
    alone='binary_id(ordo-exec::route_many_tenants) | group(timing-alone)'
    filter=$(narrow "not package(ordo-host) & ((not (kind(lib) | kind(bin)) & not ($no_db)) | ($DB_UNIT)) & not ($alone) & not ($PERF)")
    alone=$(narrow "not package(ordo-host) & ($alone) & not ($PERF)")
    if [ "$all" = 1 ]; then
      build=(--workspace --exclude ordo-host)
    else
      echo "Testing the crates this change reaches: $crates"
      build=()
      for c in $crates; do
        [ "$c" = ordo-host ] || build+=(-p "$c")
      done
      if [ ${#build[@]} -eq 0 ]; then
        echo "No crate to test in this tier."
        exit 0
      fi
    fi
    main_run=(-E "$filter")
    if [ "$n" -gt 1 ]; then
      if listed=$(nextest list "${build[@]}" -- -E "$filter" --message-format json) \
        && mine=$(printf '%s' "$listed" | node "$(dirname "$0")/ci-shard-plan.mjs" plan "$k" "$n"); then
        main_run=(-E "($filter) & ($mine)")
      else
        echo "No time-balanced plan; taking every ${n}th test instead." >&2
        main_run=(-E "$filter" --partition "slice:$k/$n")
      fi
    fi
    if [ "${4:-}" = "--list" ]; then
      nextest list "${build[@]}" -- "${main_run[@]}"
      [ "$k" = 1 ] && nextest list "${build[@]}" -- -E "$alone"
      exit 0
    fi
    # A reached crate may have no tests here at all; that is not a failure.
    status=0
    nextest run "${build[@]}" -- --no-fail-fast --no-tests warn "${main_run[@]}" || status=$?
    if [ "$k" = 1 ]; then
      nextest run "${build[@]}" -- --no-fail-fast --no-tests warn --test-threads 1 \
        -E "$alone" || status=$?
    fi
    exit "$status"
    ;;
  host)
    k="${2:?shard number}"
    n="${3:?shard count}"
    part=(--partition "slice:$k/$n")
    # notes_app's `connections_*` tests count the server's connections, so
    # they run after the rest, one at a time, with nothing beside them. The
    # thirty-people sign-up among them is in PERF.
    alone='(binary_id(ordo-host::notes_app) & test(/^connections_/)) | group(timing-alone)'
    main=$(narrow "package(ordo-host) & kind(test) & not ($alone) & not ($no_db) & not ($PERF)")
    alone=$(narrow "($alone) & not ($PERF)")
    # The host's tests are split by test FILE, by measured time
    # (.config/ci-host-timings.json, scripts/ci-shard-plan.mjs files), and
    # a shard builds only its own files. Split by test, every shard built
    # all 200 test programs to run a quarter of the tests: 3m19s of each
    # shard's 9m38s (2026-12-04). The files that need no database run in
    # `unit` and are not built here.
    build=(-p ordo-host)
    mine=""
    # Every test target of the crate: tests/<name>.rs and tests/<name>/main.rs.
    # (No `[[test]]` entry names another path; one would have to be added here.)
    files=$(cd "$(dirname "$0")/../crates/ordo-host/tests" && {
      for f in ./*.rs; do if [ -e "$f" ]; then basename "$f" .rs; fi; done
      for f in ./*/main.rs; do if [ -e "$f" ]; then basename "$(dirname "$f")"; fi; done
    })
    for b in $NO_DATABASE; do
      if [ "${b%%::*}" = ordo-host ]; then files=$(printf '%s\n' "$files" | grep -vx "${b#*::}" || true); fi
    done
    # Files whose every test is in PERF run in `perf` alone.
    for f in $PERF_ONLY_HOST; do files=$(printf '%s\n' "$files" | grep -vx "$f" || true); done
    # shellcheck disable=SC2086
    if mine=$(node "$(dirname "$0")/ci-shard-plan.mjs" files "$k" "$n" $files); then
      # The plan is over the files this change reaches (ORDO_CI_FILTER);
      # a shard with none of them has nothing to build or run.
      if [ -z "$mine" ]; then
        echo "No test file this change reaches falls on shard $k of $n."
        exit 0
      fi
      for f in $mine; do build+=(--test "$f"); done
      main_run=(-E "$main")
      alone_run=(-E "$alone")
    else
      # No plan: build every file and take every Nth test, as before.
      echo "No plan by file; building every test file and taking every ${n}th test." >&2
      main_run=(-E "$main" "${part[@]}")
      alone_run=(-E "$alone" "${part[@]}")
    fi
    if [ "${4:-}" = "--list" ]; then
      nextest list "${build[@]}" -- "${main_run[@]}"
      nextest list "${build[@]}" -- "${alone_run[@]}"
      exit 0
    fi
    status=0
    nextest run "${build[@]}" -- --no-fail-fast --no-tests warn "${main_run[@]}" || status=$?
    nextest run "${build[@]}" -- --no-fail-fast --no-tests warn --test-threads 1 \
      "${alone_run[@]}" || status=$?
    exit "$status"
    ;;
  perf)
    # Never narrowed: CI runs this job only when it runs everything.
    # Only the 4 files PERF names are built, not every test program.
    build=(-p ordo-exec -p ordo-host --test route_many_tenants --test notes_app
      --test store_pool_stress --test versions_memory)
    if [ "${2:-}" = "--list" ]; then
      nextest list "${build[@]}" -- --run-ignored all -E "$PERF"
      exit 0
    fi
    nextest run "${build[@]}" -- --no-fail-fast --no-tests fail --test-threads 1 \
      --run-ignored all -E "$PERF"
    ;;
  run)
    # The workflow's named checks after `rest`: the build `rest` made
    # (every crate but ordo-host), so nothing is compiled again. With
    # --workspace each one built ordo-host's tests first, about 2 minutes.
    shift
    nextest run --workspace --exclude ordo-host -- "$@"
    ;;
  *)
    echo "unknown mode: $mode (unit | doc | rest [K N] | host K N | perf | run)" >&2
    exit 2
    ;;
esac
