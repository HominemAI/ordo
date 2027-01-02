#!/usr/bin/env bash
# A throwaway shopfront: the door, its three pages, the shop's owner and the
# seeded catalogue, set up as ../dev/serve.sh sets them up.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../../.." && pwd)
state=${E2E_STATE:-"$here/.stack"}
ordo=${ORDO:-"$repo/target/debug/ordo"}
host=${ORDO_HOST_BIN:-"$repo/target/debug/ordo-host"}
identity_bin=${E2E_IDENTITY_BIN:-"$repo/target/debug/ordo-identity-service"}
web="$repo/examples/shopfront/web"
seed="$repo/examples/shopfront/dev/seed.mjs"
door_port=${E2E_DOOR_PORT:-4860}
identity_port=${E2E_IDENTITY_PORT:-4864}
login_port=${E2E_LOGIN_PORT:-5400}
shop_port=${E2E_SHOP_PORT:-5401}
admin_port=${E2E_ADMIN_PORT:-5402}
door="http://localhost:$door_port"
login="http://localhost:$login_port"
shop="http://localhost:$shop_port"
admin="http://localhost:$admin_port"
space=shopfront
for bin in "$ordo" "$host" "$identity_bin"; do
  [ -x "$bin" ] || { echo "Missing binary $bin" >&2; exit 1; }
done
for port in "$door_port" "$identity_port" "$login_port" "$shop_port" "$admin_port"; do
  if (exec 3<>"/dev/tcp/127.0.0.1/$port") 2>/dev/null; then
    echo "Port $port is in use; choose an E2E_*_PORT" >&2; exit 1
  fi
done
# The people of an earlier run belong to a database that is gone.
rm -rf "$state/seed" "$state/id-data" "$state/deployment-owner.json"
mkdir -p "$state/seed"
: > "$state/host-pids"
# Unique databases avoid dropping another stack's data on shared Postgres.
db="shopfront_e2e_$$_$RANDOM"
source "$repo/examples/e2e-common/stack-lib.sh"
start_pg
"$psql_bin" -h "$pg_host" -p "$pg_port" -U "$pg_user" -d postgres -qc "create database \"${db}_owners\""
owners="host=$pg_host port=$pg_port user=$pg_user dbname=${db}_owners"
[ -z "${ORDO_PG_PASSWORD:-}" ] || owners="$owners password=$ORDO_PG_PASSWORD"
# shellcheck source=../../e2e-common/deployment-owner.sh
. "$repo/examples/e2e-common/deployment-owner.sh"
start_deployment_owner "$identity_bin" "$psql_bin" "$owners" "$identity_port" "$admin" "$state"
pids="$pids $identity_pid"

export ORDO_SPACE="$space"
export ORDO_KEY_PROVIDER=local ORDO_MASTER_KEY=shopfront-e2e-master ORDO_DEV_UNSAFE_TEST_KEYS=1
export ORDO_TOKEN_KEY=5555555555555555555555555555555555555555555555555555555555555555
export ORDO_PAGE_KEY=6666666666666666666666666666666666666666666666666666666666666666
export ORDO_HOST_ADDR="127.0.0.1:$door_port"
export ORDO_AUTH_METHODS=passkey ORDO_APEX_DOMAIN=localhost
export ORDO_AUTH_ORIGINS="$login,$shop,$admin" ORDO_CORS_ORIGINS="$login,$shop,$admin"
export ORDO_AUTH_RETURN_URLS="$shop,$admin"
export ORDO_AUTH_PROVISIONING=auto-onboard ORDO_PROVISION_SELF_SERVE=off
for v in ORDO_PG_ROUTING ORDO_TENANT_CREDENTIALS ORDO_TENANT_CREDENTIALS_DIR; do unset "$v"; done
logged() { # logged <name> <command…>: its output is kept, and shown if it fails
  local log="$state/$1.log"; shift
  "$@" >"$log" 2>&1 || { cat "$log" >&2; exit 1; }
}
logged keys "$ordo" keys init --space "$space" --as shopfront-e2e --direct
start_door
logged apply "$ordo" apply "$repo/examples/shopfront" --as shopfront-e2e --direct
# The door's environment, for a test that runs `ordo` against its database
# (tests/api/external.spec.ts). Test values.
env >"$state/door.env"

export SHOPFRONT_DOOR="$door" SHOPFRONT_SPACE="$space" SHOPFRONT_LOGIN_PAGE="$login" SHOPFRONT_DATA="$state/seed"
logged owner node "$seed" owner
logged admit node "$repo/examples/e2e-common/deployment-owner.mjs" admit \
  "$state/deployment-owner.json" "$door" "$space" "$(cat "$state/seed/owner")"
logged seed node "$seed"

export VITE_ORDO_URL="$door" VITE_LOGIN_URL="$login" VITE_SHOP_URL="$shop" VITE_ADMIN_URL="$admin"
(cd "$web" && logged build npm run build -- --outDir "$state/web")
cat >"$state/stack.json" <<JSON
{"door":"$door","login":"$login","shop":"$shop","admin":"$admin","space":"$space","data":"$state/seed"}
JSON
# One build at three origins. The shop is last: Playwright waits for it.
for port in "$login_port" "$admin_port" "$shop_port"; do
  (cd "$web" && exec node node_modules/vite/bin/vite.js preview --outDir "$state/web" --host localhost --port "$port" --strictPort) >"$state/page-$port.log" 2>&1 &
  last=$!
  pids="$pids $last"
  wait_for "page $port" "http://localhost:$port/" "$last"
done
echo "stack: shopfront at $shop; door $door"
# shellcheck disable=SC2086 # Wait for every child pid in the list.
wait $pids
