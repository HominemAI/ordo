#!/usr/bin/env bash
# A throwaway deployment of the real public marketing site.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../../.." && pwd)
state=${E2E_STATE:-"$here/.stack"}
ordo=${ORDO:-"$repo/target/debug/ordo"}
host=${ORDO_HOST_BIN:-"$repo/target/debug/ordo-host"}
web="$repo/examples/marketing-site/web"
door_port=${E2E_DOOR_PORT:-4850}
page_port=${E2E_PAGE_PORT:-5391}
door_b_port=${E2E_DOOR_B_PORT:-4851}
identity_bin=${E2E_IDENTITY_BIN:-"$repo/target/debug/ordo-identity-service"}
identity_port=${E2E_IDENTITY_PORT:-4852}
door_b="http://localhost:$door_b_port"
door="http://localhost:$door_port"
page="http://localhost:$page_port"
bootstrap_port=$(node -e 'const s=require("node:net").createServer();s.listen(0,"127.0.0.1",()=>{process.stdout.write(String(s.address().port));s.close()})')
bootstrap_page="http://localhost:$bootstrap_port"
for bin in "$ordo" "$host" "$identity_bin"; do
  [ -x "$bin" ] || { echo "Missing binary $bin" >&2; exit 1; }
done
for port in "$door_port" "$door_b_port" "$page_port" "$identity_port"; do
  if (exec 3<>"/dev/tcp/127.0.0.1/$port") 2>/dev/null; then
    echo "Port $port is in use; choose an E2E_*_PORT" >&2; exit 1
  fi
done
mkdir -p "$state"
: > "$state/host-pids"
db="marketing_e2e_$$_$RANDOM"
identity_db="${db}_owners"
source "$repo/examples/e2e-common/stack-lib.sh"
start_pg
"$psql_bin" -h "$pg_host" -p "$pg_port" -U "$pg_user" -d postgres -qc "alter database \"$db\" set log_statement='all'"
# The identity service, where the deployment owner signs in. No browser is
# there to accept an invite, so the owner here is a machine key.
owner_key="$state/deployment-owner.json"
rm -f "$owner_key"
"$psql_bin" -h "$pg_host" -p "$pg_port" -U "$pg_user" -d postgres -qc "create database \"$identity_db\""
identity_url="host=$pg_host port=$pg_port user=$pg_user dbname=$identity_db"
[ -z "${ORDO_PG_PASSWORD:-}" ] || identity_url="$identity_url password=$ORDO_PG_PASSWORD"
# shellcheck source=../../e2e-common/deployment-owner.sh
. "$repo/examples/e2e-common/deployment-owner.sh"
start_deployment_owner "$identity_bin" "$psql_bin" "$identity_url" "$identity_port" "$page" "$state"
pids="$pids $identity_pid"
export ORDO_SPACE=system
export ORDO_EXIT_BUNDLE_DIR="$state/exports" ORDO_IMPORT_BUNDLE_DIR="$state/imports"
mkdir -p "$ORDO_EXIT_BUNDLE_DIR" "$ORDO_IMPORT_BUNDLE_DIR"
export ORDO_BLOB_STORE="fs:$state/blobs" ORDO_DEV_UNSAFE_BLOB_STORE=1
export ORDO_KEY_PROVIDER=local ORDO_MASTER_KEY=marketing-e2e-master ORDO_DEV_UNSAFE_TEST_KEYS=1
export ORDO_TOKEN_KEY=1111111111111111111111111111111111111111111111111111111111111111
export ORDO_PAGE_KEY=2222222222222222222222222222222222222222222222222222222222222222
export ORDO_REPLICA_ID=marketing-a
# Exercise real metering and quota gates, including cross-replica refresh.
# The ledger reads 1, true or yes; `on` is ignored and the boot says "not set".
export ORDO_USAGE_LEDGER=1 ORDO_USAGE_FLUSH_SECS=2 ORDO_USAGE_ROLLUP_SECS=60
export ORDO_HOST_ADDR="127.0.0.1:$door_port"
export ORDO_AUTH_METHODS=passkey ORDO_AUTH_GUEST=on ORDO_APEX_DOMAIN=localhost
export ORDO_AUTH_TENANT_PROVIDERS=on
export ORDO_CORS_TENANT_ORIGINS_MAX=10
export ORDO_AUTH_ORIGINS="$page,$bootstrap_page" ORDO_CORS_ORIGINS="$page,$bootstrap_page"
# Tenant providers need an https callback address and the pages a sign-in may
# return to. The journey never completes a provider round trip, so the https
# address is not served.
export ORDO_PUBLIC_URL="https://localhost:$door_port" ORDO_AUTH_RETURN_URLS="$page,$bootstrap_page"
export ORDO_AUTH_PROVISIONING=auto-onboard ORDO_PROVISION_SELF_SERVE=on-signup
export ORDO_PUBLIC_HUMAN_CHECK=off ORDO_PUBLIC_WRITES_PER_HOUR=1000
export ORDO_PG_POOL_SIZE=3 ORDO_PG_IDLE_SECS=5
# A change made on one replica reaches the other on this period (default 30 s,
# longer than the tests' 20 s polls): tenant origins, membership, deletion.
export ORDO_ACCESS_REFRESH_SECS=5
for v in ORDO_PG_ROUTING ORDO_TENANT_CREDENTIALS ORDO_TENANT_CREDENTIALS_DIR; do unset "$v"; done
# The optional integration profile uses real S3 HTTP and per-tenant attachments.
# Local files remain the default, so the journey can verify old-store retention.
if [ -n "${E2E_S3_ENDPOINT:-}" ]; then
  mkdir -p "$state/credentials/journey-s3"
  printf '%s' 'ordo-ci-key' > "$state/credentials/journey-s3/access_key_id"
  printf '%s' 'ordo-ci-secret-not-a-secret' > "$state/credentials/journey-s3/secret_access_key"
  chmod 600 "$state/credentials/journey-s3/"*
  # The host refuses a group- or world-readable bucket directory at boot.
  chmod 700 "$state/credentials/journey-s3"
  export ORDO_TENANT_CREDENTIALS=dir ORDO_TENANT_CREDENTIALS_DIR="$state/credentials"
  export ORDO_BLOB_ROUTING=attached ORDO_DEV_UNSAFE_BUCKET_ENDPOINT=1
  export ORDO_TENANT_ATTACH_HOSTS=127.0.0.1
fi
start_door
"$ordo" apply "$repo/examples/marketing-site" --as marketing-e2e --direct >"$state/apply.log" 2>&1 || { cat "$state/apply.log" >&2; exit 1; }
# Sign up through the real door. The deployment owner then admits these people
# as owners of the deployment's own space, where the site's data is. The seed
# script resumes the first of them. No tokens go in logs.
(cd "$web" && VITE_ORDO_URL="$door" npm run build -- --outDir "$state/web") >"$state/build.log" 2>&1 || { cat "$state/build.log" >&2; exit 1; }
(cd "$web" && exec node node_modules/vite/bin/vite.js preview --outDir "$state/web" --host localhost --port "$bootstrap_port" --strictPort) >"$state/bootstrap-page.log" 2>&1 &
page_pid=$!
pids="$pids $page_pid"
wait_for bootstrap-page "$bootstrap_page/" "$page_pid"
node "$here/bootstrap-owner.mjs" "$door" "$bootstrap_page" "$state"
kill -TERM "$page_pid"
wait "$page_pid" || true
owners="owner cache-owner"
[ "${E2E_NO_BROWSER:-}" = 1 ] || owners="$owners browser-owner"
for name in $owners; do
  deployment_owner admit "$owner_key" "$door" system "$(cat "$state/$name-principal")"
done
ORDO_URL="$door" SITE_DEV_PAGE="$page" SITE_DEV_DIR="$state" \
  sh "$repo/examples/marketing-site/dev/seed" >"$state/seed.log" 2>&1 || { cat "$state/seed.log" >&2; exit 1; }
# A second replica of the same deployment. Keep its log and profile separate.
ORDO_HOST_ADDR="127.0.0.1:$door_b_port" ORDO_REPLICA_ID=marketing-b "$host" >"$state/door-b.log" 2>&1 &
last=$!
pids="$pids $last"
printf '%s\n' "$last" >> "$state/host-pids"
wait_for replica "$door_b/health/live" "$last"
wait_for catalogue "$door_b/op/catalogue" "$last"
node - "$door" "$door_b" "$page" "$ordo" "$psql_bin" "$repo/examples/marketing-site/site.ordo" "$state" <<'JS'
const fs = require('node:fs');
const [door, doorB, page, ordo, psql, program, state] = process.argv.slice(2);
const pg = Object.fromEntries(['host', 'port', 'user', 'db'].map(key => [key, process.env[`ORDO_PG_${key.toUpperCase()}`]]));
fs.writeFileSync(`${state}/stack.json`, JSON.stringify({ door, doorB, page, ordo, psql, program, pg }));
fs.writeFileSync(`${state}/host-env.json`, JSON.stringify(Object.fromEntries(Object.entries(process.env).filter(([k]) => k.startsWith('ORDO_')))), { mode: 0o600 });
JS
(cd "$web" && exec node node_modules/vite/bin/vite.js preview --outDir "$state/web" --host localhost --port "$page_port" --strictPort) >"$state/page.log" 2>&1 &
last=$!
pids="$pids $last"
wait_for page "$page/" "$last"
echo "stack: marketing site at $page; door $door"
# shellcheck disable=SC2086 # Wait for every child pid in the list.
wait $pids
