---
name: cleanup-rust-repo
description: Reclaim disk from Rust build artifacts (./clean-build-artifacts.sh, with --current to drop every copy the current build does not use), from the Postgres test clusters (scripts/clean-test-clusters.sh, scripts/conformance-pg.sh reset), from finished agent worktrees and merged branches (scripts/clean-worktrees.sh), and from Docker's images, volumes and build cache. Use when the disk is filling, when target/ has grown large, when tests fail on no space left on device, after parallel agents or a burst of merges finish, or when asked to clean up the repo or its worktrees.
---

# Reclaiming disk from `target/`

Cargo never garbage-collects. Every distinct hash of every test binary
stays in `target/debug/deps` forever, and the incremental cache grows with
each edit. On this workspace that reached **65G and 457,000 files in four
days**, with the disk at 90%.

`./clean-build-artifacts.sh` at the repo root does the reclaiming. Four
tiers, cheapest first.

## Which tier

| Run | Frees | Costs |
|---|---|---|
| `./clean-build-artifacts.sh` | the incremental cache, usually half the tree | one slower build of whatever you edit next |
| `./clean-build-artifacts.sh --stale` | that, plus artifacts older than 3 days (`--days N` to change) | a rebuild of whatever was swept |
| `./clean-build-artifacts.sh --current` | that, plus every copy the current build does not use | nothing: the next build, test build and lint are warm. The run itself takes 1 to 3 minutes |
| `./clean-build-artifacts.sh --deep` | everything, via `cargo clean`, and the builders' shared check folder | a **cold** rebuild, tens of minutes here, and one slow first check for the next builder |

`--dry-run` measures and deletes nothing. Start there when you are not
sure which tier is wanted.

**Default to the first tier unless asked otherwise.** It is the one that
cannot cost anybody anything they will notice, and on this workspace it
has returned 23G on its own.

**Reach for `--current` after a burst of work**: many merges, many agent
branches, a rebase. Each change gives an artifact a new hash and cargo
keeps the old copy. On 2026-12-05, after about 30 merges in 2 days,
`target/` held 66G in 14,806 files, and one copy of each was 14.4G.
`--stale` found almost none of it, because every copy was under 3 days
old. `--current` took it to 15.5G. How it decides:

- It runs the plain build, the test build and the lint (the same flags as
  `scripts/pre-push.sh`), and reads from cargo which files they produce.
- It deletes every other hashed file in `target/debug/deps`.
- It leaves `.fingerprint` alone. Sweeping that by the same set made
  cargo rebuild 153 live crates, because its names carry another hash.
- If any of the 3 cargo runs fails, it deletes nothing.
- It works on the checkout it is run from. Other worktrees get the
  first tier.

Checked when it was written: after a run, `cargo build --workspace`,
`cargo test --workspace --no-run` and the lint each rebuilt 0 crates.
Artifacts of another branch, another profile (`--release`) or another
feature set are not "current" and go; they come back on their next build.

**The builders' shared check folder** (owner, 2026-12-27) is
`~/.cache/ordo-check-target` (`ORDO_CHECK_TARGET` to move it). Builders in
agent worktrees run `cargo check` into it and nowhere else, so it sits
outside every worktree. Every run of the script measures and prints it.
Only `--deep` clears it. It holds compiled outside crates and nothing a
person made, so clearing it costs one slow first check.

**`--deep` is the user's call, not Claude's.** A cold rebuild here is tens
of minutes, and the person who asked for disk back may have a suite
queued behind it. Offer it; do not reach for it.

## Before running it

The script refuses while `cargo` or `rustc` is running, because deleting
`deps` or `.fingerprint` under a live build produces a corrupt-looking
tree and a confusing rebuild. If it refuses, something is compiling in
another pane. Wait rather than overriding it.

**Check for orphans first if the refusal is a surprise**: `ps aux | grep
-E "[r]ustc|[c]argo"`. A build that lost its parent can sit for hours, and
this repository has had one burn CPU for 29 hours.

## Always check all five places

A disk that is filling has five usual causes here. On 2026-09-29 the first
three were present at once, with 5.2G free; on 2026-11-04 Docker held 32G.

| Where | What grows | Seen |
|---|---|---|
| `target/` at the root | `deps` and the incremental cache | 89G (28G incremental) |
| an agent worktree's `target/` | the same, per worktree | 8 to 9G each |
| finished worktrees and branches | 38 worktrees and 323 local branches after one restructuring | little disk, but nobody can tell which matter |
| `~/.ordo-pg/<name>` | one Postgres test cluster per agent | 2 to 9G each, ten of them: 57G |
| Docker | image build cache, rehearsal volumes, pulled images | 32G: 14.6G cache, 9.5G volumes, 8.8G images |

Measure first, all at once:

```
df -h .
./clean-build-artifacts.sh --dry-run
scripts/clean-test-clusters.sh
scripts/clean-worktrees.sh
ps -axo pid,etime,command | grep -E "[c]argo|[r]ustc|[p]ostgres -D"
docker system df
```

`df -h /` shows the small system volume on macOS; `df -h .` from the repo
shows the data volume, which is the one that fills.

## Test clusters

Every agent that runs tests starts its own cluster
(`ORDO_PGDATA=$HOME/.ordo-pg/<name>` on its own port), so that parallel
agents never share test databases. A test run creates many databases, since
a tenant is a database, and **a finished agent leaves its cluster on disk,
sometimes still running**.

- `scripts/clean-test-clusters.sh` reports each cluster, its size, and
  whether it is running, plus any orphan postgres whose directory is gone.
- `scripts/clean-test-clusters.sh --remove` deletes the **stopped** ones
  under `~/.ordo-pg`. It never touches a running cluster or the default one.
- A running cluster may belong to an agent still working. Check the agents
  before stopping one; a cluster whose agent has reported back can be
  stopped with its own variables (see the script's header) and then removed.
- It is not blocked by a running build, unlike `clean-build-artifacts.sh`,
  so it works while agents compile.

**When launching test-running agents, tell each to stop its cluster when it
finishes.** Most did on 2026-09-29; one left its cluster running.

### The default cluster after a test run

One full local test run leaves about 17G in `~/.ordo-pg/default`: 1,905
databases after 2,570 tests, from an empty cluster (measured 2026-12-04).
Tests create a database each and do not drop it. Two runs filled the disk
three times that day, and the sign is many tests failing in about 0.1 s
with "No space left on device".

- `scripts/conformance-pg.sh reset` empties it: destroy, then start. It
  prints what the cluster used. It refuses while anything else is
  connected, since that is a test run or an instance still using it.
- `scripts/pre-push.sh` resets the default cluster before its tests, and
  again after them when they pass. A failed run keeps its databases, to be
  looked at. A cluster named by `ORDO_PGDATA` is the caller's and is left
  alone.
- `scripts/pre-push.sh` refuses the tests under `ORDO_PREPUSH_MIN_FREE_GB`
  of free disk (default 30) and names the commands that free space.
- To count the cluster's databases, ask it on its own port and socket
  (`psql -h /tmp/ordo-pg -p 55432 -U ordo -d ordo_conformance`). Port 5432
  is another server, and counting there once gave a wrong cause.

## Docker

Ordo's image builds, upgrade rehearsals (`scripts/rehearse/`) and the
token benchmark's Supabase stack all use Docker, and none of them clean up.
On 2026-11-04 it held 32G with no container running:

- **Build cache, 14.6G.** Release builds of `ordo-host`, the console, the
  supervisor and the identity service, layer by layer.
- **Volumes, 9.5G.** 52 unnamed Postgres 17 data volumes left by
  rehearsals. The largest held 904 databases, one per test tenant.
- **Images, 8.8G.** Playwright, the Supabase images, `rust`, `postgres:17`,
  Caddy, and `ordo:step7`-style rehearsal tags.

Docker Desktop is often not running. `docker system df` then fails with
"Cannot connect to the Docker daemon", and the space shows only as
`~/Library/Containers/com.docker.docker/Data/vms/0/data/Docker.raw`.
Start it with `open -a Docker` to see inside.

**To reclaim it**, with no container running that anyone needs:

```
docker system prune -a --volumes -f
docker builder prune -a -f
```

**It is the user's call, like `--deep`.** It costs a cold Docker build of
Ordo (10 to 15 minutes), images pulled again on first use, and every
unnamed volume, which may be a rehearsal someone is still reading. A volume
in use by a container, running or stopped, is kept; check `docker ps -a`
first. `Docker.raw` shrinks to match over a few minutes.

Stop Docker afterwards if it was not running before, with
`docker desktop stop`. Never `osascript -e 'quit app "Docker"'`: on
2026-11-04 that stopped the VM under the backend, and Docker reported "the
Docker Desktop VM stopped unexpectedly" and relaunched itself.

## Finished worktrees

`scripts/clean-worktrees.sh` reports every worktree: merged or not, clean
or not. `--remove` takes the ones that are both. Adding `--branches`
deletes merged local branches too.

A worktree is removed only when both hold:

- its HEAD is an ancestor of `origin/bleeding` (`--base REF` to change),
  so every commit in it is merged;
- `git status` in it is empty. A `target/` is ignored by git and goes with
  the worktree, which is the cheapest way to free 8 to 9G per agent.

Everything else is kept and named with its reason: unmerged commits, or
uncommitted files. **That is work in flight, and it is never removed
here.** Salvage it by committing in place and merging.

- A lock left by a finished agent is lifted first. Check that no agent is
  still running before `--remove`.
- `--force` is never used, and branches go with `git branch -d`, so git
  refuses anything the check got wrong.
- A plain `rm -rf` of a worktree's `target/` may be refused by the
  permission system. `git worktree remove`, which this script uses, is the
  way that works.

On 2026-12-05 it removed 36 of 38 and kept `fed-g8-move-over` (11 commits
not merged, pull request 117).

## What it will not touch

`clean-build-artifacts.sh` does not touch source, `.git`, Docker, worktrees
or the Postgres test clusters. The clusters are
`scripts/clean-test-clusters.sh`'s and `conformance-pg.sh reset`'s, the
worktrees are `scripts/clean-worktrees.sh`'s, and Docker is pruned by
hand, all above. The default cluster lives in
`~/.ordo-pg/default` (out of `$TMPDIR` since 2026-12-03, where macOS deleted
its files); `scripts/clean-test-clusters.sh` reports it and never removes it.

## It walks every worktree

`git worktree list` is the authority, not a glob over
`.claude/worktrees/`. An agent worktree is a real checkout, and a build
inside one grows its own `target/` that is invisible from the root, which
is the kind of thing found when the disk is already full. The script
reports how many worktrees it visited and how many had a `target/`, so a
run that says `19 worktree(s) visited, 1 with a target/` has told you
both that it looked and that it found nothing hiding.

**It does not delete worktrees.** `scripts/clean-worktrees.sh` does, and
only the merged and clean ones: a dead agent worktree can hold uncommitted
work, and the rule for those is to commit in place and merge rather than
discard.

## Reporting back

Quote the script's own numbers rather than describing them. It prints,
per item, **how much that item uses** before deleting it, then **how much
was freed**, then the totals and `df`. So a report should carry:

- what each item used (`target/debug/deps: 72066 entries older than 3d
  use 12.2G`),
- the total before and after,
- what was freed, and
- where the disk landed.

The point of the exercise is the number, so give it.

## After a `--stale`, `--current` or `--deep` run

Run `cargo build --workspace` once before reporting success. After
`--current` it should compile 0 crates; if it compiles any, the tier
deleted something live, and that is a defect in the script to report. A sweep that
deleted something cargo still wanted costs a rebuild rather than
correctness, and confirming the rebuild works is what turns "I deleted
12G" into "I deleted 12G and the tree still builds".
