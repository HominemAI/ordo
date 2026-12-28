#!/usr/bin/env bash
# Reclaim disk from `target/` without throwing away work you will want back.
#
# Cargo never garbage-collects: every distinct hash of every test binary
# stays in `target/debug/deps` forever, and the incremental cache grows
# with each edit. On this workspace that reached 65G and 457,000 files in
# four days, with the disk at 90%.
#
# **Every git worktree is visited**, not just this one. Agent worktrees
# under `.claude/worktrees/` are real checkouts and a build inside one
# grows its own `target/`, which is invisible from the root and therefore
# the kind of thing that is discovered when the disk is already full.
#
# Four tiers, cheapest first. The default is the one that costs nothing
# but a slightly slower next build.
#
#   ./clean-build-artifacts.sh              # incremental cache only
#   ./clean-build-artifacts.sh --stale      # ... plus artifacts older than N days
#   ./clean-build-artifacts.sh --current    # ... plus every copy the current build does not use
#   ./clean-build-artifacts.sh --deep       # cargo clean: everything, full rebuild,
#                                           # and the builders' shared check folder
#   ./clean-build-artifacts.sh --dry-run    # measure, delete nothing
#
#   --days N   how old an artifact must be for --stale (default 3)
#
# `--current` is the one for a tree that grew during a burst of work. Each
# change gives an artifact a new hash and the old copy stays: measured
# 2026-12-05, 66G in 14,806 files of which one copy of each was 14.4G. Age
# does not find those (they were all under 3 days old). It asks cargo which
# files the workspace's test and lint builds produce now, in this checkout,
# and deletes every other file in `deps`. Nothing the
# current build uses is touched, so the next build and lint are warm. It
# runs in this checkout only; other worktrees get the default tier.
#
# It never touches source, and it cannot: every path it deletes is under a
# `target/` directory, which is git-ignored and holds no tracked file.
set -euo pipefail

cd "$(dirname "$0")"

MODE=incremental
DRY=0
DAYS=3
while [ $# -gt 0 ]; do
  case "$1" in
    --stale)   MODE=stale ;;
    --current) MODE=current ;;
    --deep)    MODE=deep ;;
    --dry-run) DRY=1 ;;
    --days)    shift; DAYS="${1:?--days needs a number}" ;;
    -h|--help) awk 'NR>1 && /^#/ { sub(/^# ?/, ""); print; next } NR>1 { exit }' "$0"; exit 0 ;;
    *) echo "unknown option: $1 (try --help)" >&2; exit 2 ;;
  esac
  shift
done

# **Refuse while a build is running.** Deleting `deps` or `.fingerprint`
# under a live rustc gives you a corrupt-looking tree and a confusing
# rebuild, and the person who runs this is usually the person who just
# started a long test run in another pane.
if pgrep -x rustc >/dev/null 2>&1 || pgrep -x cargo >/dev/null 2>&1; then
  echo "a cargo or rustc process is running; refusing to delete underneath it" >&2
  echo "wait for it to finish, or stop it, then run this again" >&2
  exit 1
fi

# Sizes in KiB throughout, rendered once at the edge.
kib_of_dir() { du -sk "$1" 2>/dev/null | cut -f1 || echo 0; }
# The size of a matched set, summed from `find -ls` rather than by running
# `du` per file: 70,000 files is a lot of processes to fork.
kib_of_match() {
  find "$1" -mindepth 1 -mtime "+$DAYS" -type f -ls 2>/dev/null |
    awk '{ s += $7 } END { printf "%d\n", s/1024 }'
}
human() { awk -v k="${1:-0}" 'BEGIN { if (k >= 1048576) printf "%.1fG\n", k/1048576; else if (k >= 1024) printf "%.0fM\n", k/1024; else printf "%dK\n", k }'; }

# Every worktree, this one first. `git worktree list` is the authority
# rather than a glob, so a worktree somewhere unexpected is still visited
# and one that was pruned is not.
roots() {
  if git rev-parse --git-dir >/dev/null 2>&1; then
    git worktree list --porcelain 2>/dev/null | awk '/^worktree /{ print $2 }'
  else
    pwd
  fi
}

# The hashes of every artifact the current build names, one per line.
# Three cargo runs, all warm on a built tree: the plain build, the test
# build (libraries, binaries, test programs) and the lint build (its
# metadata has its own hashes). A run that fails, or a set too small to be the workspace,
# prints nothing, and the caller then deletes nothing.
live_hashes() {
  local root="$1" out
  out=$(mktemp)
  (
    cd "$root"
    # A binary is reported under its plain name (`target/debug/ordo-host`),
    # a copy of `deps/ordo_host-<hash>`, and the plain build and the test
    # build each leave their own. After each run, name the copies in
    # `deps` with a plain binary's name and size.
    plain() {
      node -e '
        const fs = require("fs"), path = require("path"), top = "target/debug", deps = top + "/deps";
        const sizes = new Map();
        for (const e of fs.readdirSync(top)) {
          const s = fs.lstatSync(path.join(top, e));
          if (s.isFile() && !e.includes(".")) sizes.set(e.replace(/-/g, "_"), s.size);
        }
        for (const e of fs.readdirSync(deps)) {
          const h = /^(.+)-([0-9a-f]{16})$/.exec(e);
          if (h && sizes.get(h[1]) === fs.lstatSync(path.join(deps, e)).size)
            console.log(JSON.stringify({ reason: "plain-binary", hash: h[2] }));
        }'
    }
    cargo build --workspace --message-format=json 2>/dev/null && plain
    cargo test --workspace --no-run --message-format=json 2>/dev/null && plain
    cargo clippy --workspace --all-targets --message-format=json -- -D warnings 2>/dev/null
  ) >"$out" || { rm -f "$out"; return 1; }
  node -e '
    const fs = require("fs"); const live = new Set(); let ok = 0;
    for (const line of fs.readFileSync(process.argv[1], "utf8").split("\n")) {
      if (!line.startsWith("{")) continue;
      let m; try { m = JSON.parse(line); } catch { continue; }
      if (m.reason === "build-finished" && m.success) ok++;
      if (m.reason === "plain-binary") live.add(m.hash);
      if (m.reason !== "compiler-artifact") continue;
      for (const f of [...(m.filenames || []), m.executable].filter(Boolean)) {
        const h = /-([0-9a-f]{16})(\.|$)/.exec(f.split("/").pop());
        if (h) live.add(h[1]);
      }
    }
    if (ok < 3 || live.size < 300) process.exit(1);
    console.log([...live].join("\n"));
  ' "$out"
  local rc=$?
  rm -f "$out"
  return $rc
}

# Delete, under `deps`, every entry that carries a hash and whose hash the
# current build does not name. Prints what it found.
sweep_not_current() {
  local root="$1" hashes
  hashes=$(mktemp)
  echo "    asking cargo what the current build uses (builds anything stale first)"
  if ! live_hashes "$root" >"$hashes" || [ ! -s "$hashes" ]; then
    echo "    cargo did not finish its 3 builds cleanly: nothing deleted" >&2
    rm -f "$hashes"; return 0
  fi
  echo "    the current build names $(wc -l <"$hashes" | tr -d ' ') artifacts"
  # `deps` only. `.fingerprint` is left alone: its directory names carry
  # a different hash from the file names in some units, and sweeping it by
  # this set made cargo rebuild 153 live crates (2026-12-05). It is about
  # 100M; `--stale` ages it out.
  for d in "$root/target/debug/deps"; do
    [ -d "$d" ] || continue
    DRY="$DRY" node -e '
      const fs = require("fs"), path = require("path");
      const live = new Set(fs.readFileSync(process.argv[1], "utf8").split("\n").filter(Boolean));
      const dir = process.argv[2]; let n = 0, kib = 0;
      const size = (p) => { const s = fs.lstatSync(p); if (!s.isDirectory()) return s.blocks / 2;
        return fs.readdirSync(p).reduce((a, e) => a + size(path.join(p, e)), 0); };
      for (const e of fs.readdirSync(dir)) {
        const h = /-([0-9a-f]{16})(\.|$)/.exec(e);
        if (!h || live.has(h[1])) continue;
        const p = path.join(dir, e); n++; kib += size(p);
        if (process.env.DRY !== "1") fs.rmSync(p, { recursive: true, force: true });
      }
      const human = kib >= 1048576 ? (kib / 1048576).toFixed(1) + "G" : Math.round(kib / 1024) + "M";
      console.log(`    ${path.basename(path.dirname(dir))}/${path.basename(dir)}: ${n} entries the current build does not use, ${human}`);
    ' "$hashes" "$d"
  done
  rm -f "$hashes"
}

TOTAL_BEFORE=0
TOTAL_AFTER=0
VISITED=0
WITH_TARGET=0

[ "$DRY" = 1 ] && echo "dry run: measuring only, nothing will be deleted" && echo

for root in $(roots); do
  VISITED=$((VISITED + 1))
  [ -d "$root/target" ] || continue
  WITH_TARGET=$((WITH_TARGET + 1))

  before=$(kib_of_dir "$root/target")
  TOTAL_BEFORE=$((TOTAL_BEFORE + before))
  echo "$root"
  echo "  target/ uses $(human "$before")"

  case "$MODE" in
    incremental|stale|current)
      for d in "$root/target/debug/incremental" "$root/target/release/incremental"; do
        [ -d "$d" ] || continue
        echo "    incremental cache uses $(human "$(kib_of_dir "$d")")"
        [ "$DRY" = 1 ] || rm -rf "$d"
      done
      if [ "$MODE" = current ] && [ "$root" = "$(pwd)" ]; then
        sweep_not_current "$root"
      fi
      if [ "$MODE" = stale ]; then
        # `cargo-sweep` knows which artifacts the current toolchain still
        # considers live, so prefer it when it is installed.
        if cargo sweep --version >/dev/null 2>&1; then
          echo "    stale artifacts: cargo sweep --time $DAYS"
          [ "$DRY" = 1 ] || ( cd "$root" && cargo sweep --time "$DAYS" >/dev/null )
        else
          # Fallback: age. This can delete something cargo still considered
          # fresh, which costs a rebuild of that crate and nothing more.
          for d in "$root/target/debug/deps" "$root/target/debug/.fingerprint" \
                   "$root/target/release/deps" "$root/target/release/.fingerprint"; do
            [ -d "$d" ] || continue
            n=$(find "$d" -mindepth 1 -mtime "+$DAYS" 2>/dev/null | wc -l | tr -d ' ')
            [ "$n" = 0 ] && continue
            echo "    ${d#"$root"/}: $n entries older than ${DAYS}d use $(human "$(kib_of_match "$d")")"
            [ "$DRY" = 1 ] || find "$d" -mindepth 1 -mtime "+$DAYS" -delete 2>/dev/null || true
          done
        fi
      fi
      ;;
    deep)
      # Everything. Correct, and the next build is cold: on this workspace
      # that is tens of minutes.
      echo "    cargo clean: all $(human "$before"), next build is cold"
      [ "$DRY" = 1 ] || ( cd "$root" && cargo clean )
      ;;
  esac

  after=$(kib_of_dir "$root/target")
  TOTAL_AFTER=$((TOTAL_AFTER + after))
  [ "$DRY" = 0 ] && echo "  target/ now uses $(human "$after"), freed $(human "$((before - after))")"
  echo
done

# The builders' shared check folder (owner, 2026-12-27). Builders in agent
# worktrees type-check into this one folder, outside every worktree, so the
# loop above never sees it. It is always measured, and removed by `--deep`
# alone: losing it costs one slow first check, nothing else.
CHECK_DIR="${ORDO_CHECK_TARGET:-$HOME/.cache/ordo-check-target}"
if [ -d "$CHECK_DIR" ]; then
  check_before=$(kib_of_dir "$CHECK_DIR")
  TOTAL_BEFORE=$((TOTAL_BEFORE + check_before))
  echo "$CHECK_DIR"
  echo "  the builders' shared check folder uses $(human "$check_before")"
  if [ "$MODE" = deep ]; then
    echo "    removing its contents: the next check compiles the outside crates again"
    [ "$DRY" = 1 ] || find "$CHECK_DIR" -mindepth 1 -maxdepth 1 -exec rm -rf {} +
  else
    echo "    left alone: only --deep clears it"
  fi
  check_after=$(kib_of_dir "$CHECK_DIR")
  TOTAL_AFTER=$((TOTAL_AFTER + check_after))
  [ "$DRY" = 0 ] && [ "$MODE" = deep ] && echo "  now uses $(human "$check_after"), freed $(human "$((check_before - check_after))")"
  echo
fi

echo "$VISITED worktree(s) visited, $WITH_TARGET with a target/"
echo "build artifacts used $(human "$TOTAL_BEFORE")"
if [ "$DRY" = 0 ]; then
  echo "build artifacts now use $(human "$TOTAL_AFTER")"
  echo "freed $(human "$((TOTAL_BEFORE - TOTAL_AFTER))")"
fi
df -h . | tail -1
