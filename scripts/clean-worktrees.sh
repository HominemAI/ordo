#!/usr/bin/env bash
# Report, and on request remove, the git worktrees agents leave behind.
#
#   scripts/clean-worktrees.sh             # report every worktree: merged or not, clean or not
#   scripts/clean-worktrees.sh --remove    # remove the ones that are merged AND clean
#   scripts/clean-worktrees.sh --branches  # with --remove: also delete merged local branches
#   scripts/clean-worktrees.sh --base REF  # what "merged" is measured against (default origin/bleeding)
#
# Each agent works in its own worktree under `.claude/worktrees/`. A
# finished one stays registered, with its branch, and with a `target/` if
# it built anything. On 2026-12-05 there were 38, of which 36 were merged.
#
# A worktree is removed only when both hold:
# - its HEAD is an ancestor of the base, so every commit in it is merged;
# - `git status` is empty, so nothing in it is uncommitted or untracked
#   (a `target/` is ignored by git and goes with the worktree).
#
# Everything else is kept and named with the reason: unmerged commits, or
# uncommitted files. That is work in flight. Salvage it by committing in
# place and merging, never by copying files out.
#
# A lock left by a finished agent is lifted before the removal. `--force`
# is never used, so git itself refuses anything this check got wrong.
# `--branches` uses `git branch -d`, which refuses an unmerged branch.
set -euo pipefail

REMOVE=0
BRANCHES=0
BASE=origin/bleeding
while [ $# -gt 0 ]; do
  case "$1" in
    --remove)   REMOVE=1 ;;
    --branches) BRANCHES=1 ;;
    --base)     shift; BASE="${1:?--base needs a ref}" ;;
    -h|--help)  awk 'NR>1 && /^#/ { sub(/^# ?/, ""); print; next } NR>1 { exit }' "$0"; exit 0 ;;
    *) echo "unknown option: $1 (try --help)" >&2; exit 2 ;;
  esac
  shift
done

root=$(git rev-parse --show-toplevel)
cd "$root"
git fetch -q origin 2>/dev/null || echo "could not fetch origin; using the local $BASE"
git rev-parse --verify -q "$BASE" >/dev/null || { echo "no such ref: $BASE" >&2; exit 2; }

removed=0
kept=0
total=0
while IFS=$'\t' read -r path branch head; do
  [ "$path" = "$root" ] && continue
  total=$((total + 1))
  name=${path##*/}
  branch=${branch#refs/heads/}
  if [ ! -d "$path" ]; then
    echo "  gone      $name  (its folder is missing; \`git worktree prune\` clears it)"
    continue
  fi
  dirty=$(git -C "$path" status --porcelain 2>/dev/null | wc -l | tr -d ' ')
  ahead=$(git rev-list --count "$BASE..$head" 2>/dev/null || echo "?")
  if [ "$ahead" != 0 ]; then
    kept=$((kept + 1))
    echo "  KEPT      $name  [$branch]  $ahead commit(s) not in $BASE"
    continue
  fi
  if [ "$dirty" != 0 ]; then
    kept=$((kept + 1))
    echo "  KEPT      $name  [$branch]  $dirty uncommitted or untracked file(s)"
    continue
  fi
  if [ "$REMOVE" = 1 ]; then
    git worktree unlock "$path" 2>/dev/null || true
    if git worktree remove "$path" 2>/dev/null; then
      removed=$((removed + 1))
      echo "  removed   $name  [$branch]"
      [ "$BRANCHES" = 1 ] && [ -n "$branch" ] && git branch -d "$branch" >/dev/null 2>&1 || true
    else
      kept=$((kept + 1))
      echo "  KEPT      $name  [$branch]  git refused to remove it"
    fi
  else
    echo "  merged    $name  [$branch]  clean; --remove takes it"
  fi
done < <(git worktree list --porcelain | awk '
  /^worktree /{ w=$2 } /^branch /{ b=$2 } /^HEAD /{ h=$2 }
  /^$/{ print w "\t" b "\t" h; w=""; b=""; h="" }
  END{ if (w) print w "\t" b "\t" h }')

git worktree prune
echo "$total worktree(s) beside this one; $kept kept"
[ "$REMOVE" = 1 ] && echo "removed $removed"

if [ "$BRANCHES" = 1 ] && [ "$REMOVE" = 1 ]; then
  # Every other local branch that is fully merged. `-d` refuses the rest.
  n=0
  cur=$(git rev-parse --abbrev-ref HEAD)
  for b in $(git for-each-ref --format='%(refname:short)' refs/heads --merged "$BASE"); do
    case "$b" in "$cur"|main|bleeding) continue ;; esac
    git worktree list --porcelain | grep -qx "branch refs/heads/$b" && continue
    git branch -d "$b" >/dev/null 2>&1 && n=$((n + 1))
  done
  echo "deleted $n merged local branch(es); $(git for-each-ref refs/heads | wc -l | tr -d ' ') left"
fi
df -h . | tail -1
