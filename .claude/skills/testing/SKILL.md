---
name: testing
description: How Ordo's suites are run since 2026-09-15 - affected crates locally, the full workspace on GitHub Actions. Use before running cargo test, when a suite is slow, when deciding what to run for a change, or when reading a CI result.
---

# Running the suites

The full Rust workspace suite takes about **82 minutes locally** and about
**11.5 minutes on CI**. So the full suite runs on CI, and only the crates a
change can reach run on this machine.

## Why the local suite is slow

macOS `syspolicyd`/XProtect vets every freshly linked binary, and a test
binary is fresh on every build. That is roughly 20 seconds per binary and
about 50 of the 82 minutes. It is not the test code, and no amount of test
splitting removes it.

The fix is to add the terminal to Developer Tools, which exempts what it
launches from that vetting. **Adam runs it, not Claude** (it changes a macOS
security setting):

```
sudo spctl developer-mode enable-terminal
```

Then System Settings → Privacy & Security → Developer Tools → enable the
terminal app. **Done on 2026-09-17 and measured on 2026-09-18:** a cold
workspace test build takes 30s, fresh binaries launch in milliseconds, and
seven crates (846 tests) run in about 90s. If suites turn slow again, check
`syspolicyd` CPU first.

## Locally: the crates a change can reach

Run the crate you changed plus the crates that depend on it:

```
cargo test -p <crate>
cargo nextest run -p <crate>      # what CI runs; same tests, many files at once
```

CI runs cargo-nextest (since 2026-11-01). It is not installed by default:
`bash scripts/ci-install-nextest.sh` fetches the pinned release and prints
where it put it; copy `cargo-nextest` into `~/.cargo/bin`. `cargo install
cargo-nextest --locked` also works.

nextest runs each test in its own process, and tests from many test files
at once. So:

- A file-wide `static SERIAL: Mutex` no longer keeps a file's tests one at a
  time. Neither does a `static ONCE` that seeds a shared database "once per
  binary": it now seeds once per test, under the file's other tests.
- Such files are listed in `.config/nextest.toml`, in a test group with
  `max-threads = 1`. **A new test file with either pattern goes in that
  list**, or it races under nextest and passes under `cargo test`.
- Measured 2026-11-01: ordo-conformance without its group failed 49 of 359
  tests; with it, all pass.
- An in-process limit (a `Semaphore`, an `RwLock`) does not reach across
  processes either. notes_app's deployments are capped by the `notes-app`
  group (3), and the files that boot deployments one at a time by
  `serial-in-file` (1): 4 at once against a 100-connection server. CI runs
  at most 4 tests at once per shard (`test-threads` in the `ci` profile).
- **One shared instance per run for the app tests** (owner ruling
  2026-11-02, ask 6). notes_app and teamspace_app tests on default settings
  call `Deployment::on_shared`: the first to start boots `ordo-host`, the
  rest find its address in a file named for the nextest run
  (`tests/shared_instance/mod.rs`). A watchdog stops it and drops its
  databases when nextest exits. Each test signs up its own people. Under
  `cargo test`, or with `ORDO_SHARED_INSTANCE=0`, each boots its own. A
  test that restarts the server, changes settings, runs a replica,
  applies a program or counts connections keeps `Deployment::boot`.
  Shared-instance tests are in no test group.
- A test that counts the server's connections needs it to itself, which no
  group gives. notes_app's `connections_*` tests run in a second pass of the
  `host` shards, alone and one at a time.
- Load and stress tests run in `test (perf)` only (owner ruling 2026-11-02):
  on pull requests to `main`, nightly, by hand and with `ci: full`, never on
  a plain `bleeding` push. `PERF` in scripts/ci-test-shard.sh is the one list.
  A test goes there when its point is capacity or speed (a peak connection
  count, many people at once, a latency budget). A test that checks a
  feature works stays in its tier, even when it uses time.
  `bash scripts/ci-test-shard.sh perf --list` shows the list.

To run one CI shard here: `bash scripts/ci-test-shard.sh unit`, `rest` or
`host 1 4`. Each honours `ORDO_CI_CRATES` and `ORDO_CI_FILTER` (below). Add
`--list` after `unit` or `host K N` to see which tests it gets.

The unit tier needs no Postgres: every crate's lib and bin tests, and the
source-scan test files in `NO_DATABASE` (scripts/ci-test-shard.sh). It ran
1,110 tests in 1.8 s locally on 2026-11-02, with no database reachable.
`DB_UNIT` there lists the 3 unit tests (ordo-cli `dev`, `dev_db`) that need
one; they run in `rest`. A new unit test that needs Postgres goes in
`DB_UNIT`. A new test file that needs none may go in `NO_DATABASE`, once
reading it shows it touches no database, server or process.

The dependencies worth knowing:

- `ordo-api` → `ordo-host`, `ordo-playground`
- `ordo-gen` → `ordo-cli`
- `ordo-syntax`, `ordo-schema`, `ordo-sema` → nearly everything, so a change
  there is a full-suite change and belongs on CI

The SDK is separate and fast, so it always runs in full:

```
cd clients/ordo-sdk && npm run check    # typecheck + vitest
```

## Before you push Rust: fmt and clippy, in that order

CI runs `cargo fmt --all -- --check` and then
`cargo clippy --workspace --all-targets -- -D warnings` **before** any test.
A formatting miss therefore fails the run with **zero tests executed**, which
reads like a catastrophe in the log and is usually one unwrapped line.

```
cargo fmt --all                                    # write
cargo fmt --all -- --check                         # prove
cargo clippy --workspace --all-targets -- -D warnings
```

This bit on 2026-09-16: three test functions written by script had lines
rustfmt wanted wrapped, and the run died at `Format` with `test result
lines: 0`. Tests had been run locally; fmt and clippy had not. Code inserted
by a script is the likeliest to need this, because nothing formatted it on
the way in.

## Before every push: scripts/pre-push.sh

Owner, 2026-12-02 (AGENTS.md rule 10). 7 of the 9 extra CI rounds on pull
requests 125 to 134 were catchable here. Commit, then:

```
bash scripts/pre-push.sh               # checks, clippy, the reached tests
bash scripts/pre-push.sh --e2e v3      # plus one notes Playwright project, --no-deps
bash scripts/pre-push.sh --no-tests    # checks and clippy only
```

It runs, against the merge-base with `origin/bleeding`:

- `ci-affected --diff`, as the pull request into `bleeding` will see it.
- `node scripts/ci-affected.test.mjs`: the CI filter and the ordo-host
  test map (a new `crates/ordo-host/src` file must be in it).
- Each new ordo-host test binary must be named in some list in
  `.config/ci-test-map.json`.
- `node scripts/web-coverage-inventory.mjs write`, then fails if the
  committed inventory changed: commit the rewrite.
- `node scripts/board-agrees.mjs`.
- `cargo fmt --check`, clippy on the reached crates, and `cargo nextest
  run` with the reached crates and filter. Tests that need Postgres read
  `ORDO_PG_*` (below).

## What CI runs, and when

Owner rulings 2026-11-01 and 2026-12-02. They hold for ci.yml, e2e.yml,
console-e2e.yml, identity-e2e.yml, federation-e2e.yml and examples-e2e.yml.

| Trigger | Rust, clients, examples | e2e | perf |
|---|---|---|---|
| Pull request into `bleeding` | What the branch reaches (merge-base) | None | No |
| Push to `bleeding` | What the push reaches | Notes evolution path, when reached; the federation e2e when the push touches peers | No |
| Push of docs alone | Nothing starts (`paths-ignore`) | None | No |
| Pull request to `main` | Everything. Every job is a required check | Every suite | Yes |
| Nightly on `main`, 09:00 UTC | Everything | Every suite | Yes |
| Run by hand (workflow_dispatch) | Everything | Every suite | Yes |
| `ci: full` trailer in a push or pull request | Everything | Every suite | Yes |

- A whole unit of work goes through without e2e. An e2e break is found on
  `bleeding` after the merge and fixed forward.
- The notes evolution path is `upgrade`, `v2`, `evolve`, `v3`, in
  Chromium: `E2E_PATH=evolution npx playwright test --project=v3`
  (examples/notes/e2e/playwright.config.ts drops `upgrade`'s wait for the
  browser projects).
- A push that changes only `PUSH_PATHS_IGNORE` (scripts/ci-affected.mjs:
  docs/, review/, security/, site-animations/, .claude/, root `*.md`,
  board.py, board-agrees.mjs) starts no workflow, so a board commit never
  cancels the merge's run. The next push that runs diffs back over those
  commits, so a doc a crate reads still gets its tests.
- refine_audit's whole matrix runs where perf does; elsewhere a 1 in 10
  sample.
- The nightly runs on `main`, the release branch (`schedule` always runs on
  the default branch). Unchanged on 2026-12-02.
- `main` moves only through a pull request from `bleeding`. Nothing runs on
  a push to `main` except images.yml and packages.yml.
- Each workflow's `changes (...)` job runs `scripts/ci-affected.mjs`. A
  push diffs against the previous `bleeding` head; on a force-push or a
  new branch, against where the branch left `origin/main`. A pull request
  into `bleeding` diffs against its merge-base with `bleeding`. With no
  base it runs everything. Its `e2e` output is the tier (`none`,
  `evolution`, `full`), and a skipped e2e job prints `e2e_note`.
- A job the change does not reach still runs. It says "Not reached by this
  change" and passes, so every check name exists on every run.
- To force a full run on `bleeding`, end a commit message with the line
  `ci: full`. Any commit in the push counts.
- To see what a change reaches before pushing:
  `node scripts/ci-affected.mjs --diff "$(git merge-base origin/bleeding HEAD)"`.
- The filter's tests: `node scripts/ci-affected.test.mjs`. CI runs them in
  the `audit` job. They also check `.config/ci-test-map.json` (below).

How the filter reads a path:

- Cargo.lock, the root Cargo.toml, rust-toolchain, `.github/`,
  `.cargo/config.toml`, `docker/`, `scripts/ci-*`, or a path it does not
  know: everything.
- A crate's code: that crate and every crate that depends on it. The
  tiers get the list in `ORDO_CI_CRATES`; the `host` shards run only when
  ordo-host is in it.
- A test file under `crates/<X>/tests/`: that test binary alone, and no
  unit or doc tests (owner, 2026-11-02, `test-in-proportion-to-the-change`
  ask 1). A helper there (`tests/mail_support/`, `tests/fixture/`): the
  binaries whose source names it; when none does, all of X's binaries.
- A file under `crates/ordo-host/src/`: the ordo-host test binaries
  `.config/ci-test-map.json` lists for it, plus ordo-host's unit and doc
  tests (ask 2). `"all"`, or a file not in the map, runs every one. Crates
  that depend on ordo-host still run whole.
- The narrowing reaches the shards as `ORDO_CI_FILTER`, a nextest
  filterset (the `test_filter` output). Empty means every test.
- The ordo-host tests that boot a whole example app (`e2e_tier` in
  `.config/ci-test-map.json`: notes_app, teamspace_app,
  marketing_site_app) are e2e in all but name (2026-12-02). A pull request
  into `bleeding` leaves them out of `test_filter`; a push to `bleeding`
  runs them when it reaches them; the release path always does.
- `test (rest)` and `test (rest 2)` split the other crates' tests by
  measured time (`rest 1 2`, `rest 2 2`), as the host shards do. `rest`
  runs the once-only gates, `rest 2` the S3 contract.
  `.config/ci-host-timings.json` holds both tiers' times.
- `clients/<pkg>/`: that client's job. ordo-sdk and ordo-react also run
  every example, the notes e2e and ordo-host's tests.
- `examples/<app>/`: that example's job. notes and notes-v2 also run the
  notes e2e.
- Docs and `*.md`: nothing, unless a crate's source names the file in a
  string (`include_str!`, a fixture path). Then that crate's tests run.
- Each e2e runs when a crate it builds is reached.

The test map (`.config/ci-test-map.json`):

- A new file under `crates/ordo-host/src/` must be added, or
  `node scripts/ci-affected.test.mjs` fails and says so. `"all"` is
  always safe.
- A list names test binaries (`tests/<name>.rs`). Err toward more: a test
  left off a list does not run on `bleeding` when that file changes. The
  pull request to `main` still runs it.
- Files every request goes through (lib.rs, runtime.rs, serve.rs, auth/,
  settings.rs and the like) are `"all"`.
- Changing the map runs everything.

Job names are unique across all workflows; required checks match by name.
Rename a job only together with the ruleset.

## The full suite: push and watch

CI (`.github/workflows/ci.yml`) runs on the self-hosted runner, each test
job against its own leased CI Postgres server:

- `test (unit)` runs first: the unit tier, no Postgres, no Node. The
  `test` shards and `upgrade` wait for it and fail when it fails.
- `test (rest)` runs fmt, clippy, every crate's tests but ordo-host's and
  the unit tier's, then the doc tests, the S3 contract, the C001 proof and
  the inventories.
- `test (host K 4)` each run a quarter of ordo-host's integration tests
  by measured time: `scripts/ci-shard-plan.mjs` puts the longest first on
  the least loaded shard, from `.config/ci-host-timings.json`. A new test
  counts as the median. When the shards drift apart, refresh it from a
  full run (a pull request to `main`):
  `node scripts/ci-shard-plan.mjs refresh <run-id>`, and commit the file.
  The `alone` pass still takes every 4th test.
- Each `test` job builds what it runs from the warm `rust-gates` cache.
  One shared build was tried on 2026-11-01 and dropped: its 1.74 GB took
  4.5 min per job to download, against about 1 min to build.

A push to `bleeding` runs only the reached crates; open the pull request to
`main` for the full suite, or push with `ci: full`.

```
git push
gh run list --limit 3
gh run watch <run-id>
```

`scripts/watch-ci.sh <sha>` waits for the run for a commit, watches it, and
then prints step timings, the pass and fail totals, and the failure lines.

Reading a result:

- Judge a run by the **result count and the failures**, not by the pass total
  alone. A run that covers half the workspace can still print a large number.
- nextest prints one `PASS`/`FAIL` line per test and a `Summary` line per
  shard (`N tests run: N passed`), not cargo's `test result:` lines.
- `gh run list --commit <short sha>` returns nothing; match the `headSha`
  prefix in the JSON instead.
- BSD `sed` does not treat `\t` as a tab. Parse logs with Python.

## What CI needs, and what broke it before

Three things were wrong when the workflow was repaired on 2026-09-15, and all
three are easy to reintroduce:

1. **`ORDO_PG_PASSWORD`** is what the Rust pool reads; `PGPASSWORD` is only
   for `psql`. Tests that dial Postgres use
   `PgRoute::as_configured(label)`, which takes the password when that
   variable is set and goes passwordless when it is not. A test that hardcodes
   `passwordless` passes locally and fails on CI. The same holds for a
   credential file a test writes: put `ORDO_PG_PASSWORD` in it when set,
   nothing when not. A label made of a word like `local` also matches the
   host `localhost` in a printed label, so give a test credential a name that
   appears nowhere else.

   **Run CI's setup locally before pushing a suite that dials tenants.** A
   trust-auth socket cluster admits everything, so a missing password shows
   only over TCP. Start a scram cluster on your own port:

   ```
   echo ordo > $TMPDIR/pw
   initdb -D $D -U ordo --auth=scram-sha-256 --pwfile=$TMPDIR/pw
   pg_ctl -D $D -o "-p 55463 -c listen_addresses=localhost -k $D" -l $D/log start
   PGPASSWORD=ordo createdb -h localhost -p 55463 -U ordo ordo_conformance
   export ORDO_PG_HOST=localhost ORDO_PG_PORT=55463 ORDO_PG_USER=ordo \
     ORDO_PG_SSLMODE=prefer \
     ORDO_PG_DB=ordo_conformance ORDO_PG_PASSWORD=ordo PGPASSWORD=ordo ORDO_PSQL=psql
   ```

   Leave `max_connections` at 100 as CI does. Stop it and delete `$D` after.
   A door or recovery test that fails once in a while on CI and not here is
   usually a clock: a frozen test clock and a live one meet in the same
   second.
2. **`--no-fail-fast`**, or one failing crate hides the rest of the workspace
   and the run looks smaller than it is. nextest stops at the first failure
   by default; CI's `ci` profile (`NEXTEST_PROFILE=ci`) and the shard script
   both turn that off.
3. **Disk.** The runner fills up and Postgres dies with
   `PANIC ... No space left on device`. Each heavy job runs
   `.github/actions/free-disk`, which removes the preinstalled SDKs only
   when `/` has less than `ORDO_MIN_FREE_GB` (50, set at the top of each
   workflow). A fresh hosted runner had about 85G free on 2026-12-01 and
   the suite peaks at 15 to 38G, so it usually removes nothing and saves
   about 2 minutes a job. `test` prints `df -h /` after the suite. The
   builds use `CARGO_PROFILE_DEV_DEBUG=0` and `CARGO_INCREMENTAL=0`.
   images.yml still frees unconditionally.

When a database error is unclear, `ordo_exec::described` appends the source
chain; `e.to_string()` on a `tokio_postgres::Error` prints only the kind and
hides the cause.

## Keep the test databases

The local Postgres test databases stay ("we'll keep the DB now for testing").
Do not propose replacing them with fakes.

## Before a push

Never start a cargo build while a background suite is running; they fight over
the same target directory. Check for a running suite first.
