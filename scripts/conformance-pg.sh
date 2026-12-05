#!/usr/bin/env bash
# Throwaway PostgreSQL cluster for the conformance harness.
#
# Deliberately isolated: its own data directory, a non-default port, and a
# socket in /tmp (the socket path has a 103-byte limit, which a data directory
# under a long scratch path will exceed). It is not registered with
# `brew services` and needs no sudo, so `stop` really does remove it.
#
# The data directory is `~/.ordo-pg/default`, never the temp folder (owner,
# 2026-12-03). macOS deletes temp files untouched for about 3 days, and it
# took this cluster's PG_VERSION, postgresql.conf and postmaster.pid while it
# ran, most recently around 2026-12-01. A server keeps touching its socket in
# /tmp, so that survives.
set -euo pipefail

PGBIN="${ORDO_PGBIN:-/opt/homebrew/opt/postgresql@17/bin}"
PGDATA="${ORDO_PGDATA:-$HOME/.ordo-pg/default}"
SOCKET="${ORDO_PG_HOST:-/tmp/ordo-pg}"
PORT="${ORDO_PG_PORT:-55432}"
USER_NAME="${ORDO_PG_USER:-ordo}"
DB="${ORDO_PG_DB:-ordo_conformance}"

case "${1:-}" in
  start)
    mkdir -p "$SOCKET"
    mkdir -p "$(dirname "$PGDATA")"
    if [ ! -d "$PGDATA" ]; then
      "$PGBIN/initdb" -D "$PGDATA" -U "$USER_NAME" --auth=trust >/dev/null
    fi
    # **The stock `max_connections` is enough**, and the road to knowing
    # that is worth the comment. The workspace suite used to peak at 81
    # client backends against Postgres's default of 100, and
    # `tests/runtime.rs` alone reached 99, so this script briefly started
    # the cluster at 300. That treated the symptom. `PoolConfig::from_env`
    # was not reading `ORDO_PG_POOL_SIZE` at all, so every test that built
    # a pool directly dialled `min(cores, 8)` whatever the environment
    # said. With that fixed and `.cargo/config.toml` setting the variable
    # to 2, the whole workspace peaks at 25.
    "$PGBIN/pg_ctl" -D "$PGDATA" -o "-p $PORT -k $SOCKET -h ''" -l "$PGDATA/server.log" start
    until "$PGBIN/pg_isready" -h "$SOCKET" -p "$PORT" -q; do sleep 0.2; done
    "$PGBIN/createdb" -h "$SOCKET" -p "$PORT" -U "$USER_NAME" "$DB" 2>/dev/null || true
    echo "ready: psql -h $SOCKET -p $PORT -U $USER_NAME -d $DB"
    ;;
  stop)
    "$PGBIN/pg_ctl" -D "$PGDATA" stop || true
    ;;
  destroy)
    "$PGBIN/pg_ctl" -D "$PGDATA" stop || true
    rm -rf "$PGDATA"
    echo "removed $PGDATA"
    ;;
  reset)
    # Empty it: destroy and start again. A test run leaves its databases
    # behind (about 17 GB for one full run, measured 2026-12-04), and
    # nothing in them is kept. Refused while anything else is connected:
    # that is a test run, or an instance, still using it.
    if "$PGBIN/pg_isready" -h "$SOCKET" -p "$PORT" -q 2>/dev/null; then
      others=$("$PGBIN/psql" -h "$SOCKET" -p "$PORT" -U "$USER_NAME" -d postgres -Atc \
        "SELECT count(*) FROM pg_stat_activity WHERE backend_type = 'client backend' AND pid <> pg_backend_pid()" 2>/dev/null || echo 0)
      if [ "${others:-0}" != 0 ]; then
        echo "not reset: $others connection(s) are open on $PGDATA. Stop the test run or instance using it, then run this again." >&2
        exit 1
      fi
    fi
    before=$(du -sk "$PGDATA" 2>/dev/null | cut -f1 || echo 0)
    "$0" destroy >/dev/null 2>&1 || true
    "$0" start >/dev/null
    after=$(du -sk "$PGDATA" 2>/dev/null | cut -f1 || echo 0)
    awk -v b="$before" -v a="$after" 'BEGIN { printf "reset: the test cluster used %.1fG, now %.0fM\n", b/1048576, a/1024 }'
    ;;
  *)
    echo "usage: $0 {start|stop|destroy|reset}" >&2
    exit 2
    ;;
esac
