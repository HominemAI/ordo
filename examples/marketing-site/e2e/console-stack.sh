#!/usr/bin/env bash
# The real console beside the real marketing hosts. No stand-in door.
#
# The real supervisor runs the identity service, a third host and the console,
# as the one image does. People sign in at the service, under /identity on the
# console's origin, and the console calls the host with their token.
#
# E2E_SIGN_IN=own runs only a console with no identity service, linked to host
# A by its key, for tests/browser/own-sign-in.spec.ts. That branch goes when
# the console key is removed.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../../.." && pwd)
state=${E2E_STATE:-"$here/.stack"}
console_bin=${ORDO_CONSOLE_BIN:-"$repo/target/debug/ordo-console"}
identity_bin=${E2E_IDENTITY_BIN:-"$repo/target/debug/ordo-identity-service"}
case "${E2E_SIGN_IN:-identity}" in
  identity) name=console port=${E2E_REAL_CONSOLE_PORT:-5392} ;;
  own) name=own-console port=${E2E_OWN_CONSOLE_PORT:-5396} ;;
  *) echo "E2E_SIGN_IN takes identity or own" >&2; exit 1 ;;
esac
identity_port=${E2E_REAL_IDENTITY_PORT:-5395}
for bin in "$console_bin" "$identity_bin"; do
  [ -x "$bin" ] || { echo "Missing $bin" >&2; exit 1; }
done
mkdir -p "$state/$name-data"
# The console has its own database, never the deployment's database.
node - "$state" "$port" "$name" <<'JS'
const fs = require('node:fs');
const [state, port, name] = process.argv.slice(2);
const runtimePort = process.env.E2E_RUNTIME_PORT || "5393";
const s = JSON.parse(fs.readFileSync(`${state}/stack.json`, 'utf8'));
const pg = s.pg;
const db = `${pg.db}_${name.replace('-', '_')}`;
const identityDb = `${pg.db}_identity`;
const url = new URL('postgresql://localhost');
url.username = pg.user;
url.password = process.env.ORDO_PG_PASSWORD || '';
url.hostname = pg.host.startsWith('/') ? 'localhost' : pg.host;
url.port = pg.port;
url.pathname = `/${db}`;
if (pg.host.startsWith('/')) url.searchParams.set('host', pg.host);
const databaseUrl = url.toString();
url.pathname = `/${identityDb}`;
fs.writeFileSync(`${state}/${name}.json`, JSON.stringify({ url: `http://localhost:${port}`, data: `${state}/${name}-data`, databaseUrl, identityDatabaseUrl: url.toString(), identityDb, identityData: `${state}/identity-data`, runtimeDoor: `http://localhost:${runtimePort}`, db, psql: s.psql, pg, door: s.door }), {mode: 0o600});
JS
# Read specific fields; never echo the connection secret.
value() { node -e 'process.stdout.write(String(JSON.parse(require("fs").readFileSync(process.argv[1],"utf8"))[process.argv[2]]))' "$state/$name.json" "$1"; }
psql=$(value psql)
pg_host=$(node -p 'JSON.parse(require("fs").readFileSync(process.argv[1],"utf8")).pg.host' "$state/$name.json")
pg_port=$(node -p 'JSON.parse(require("fs").readFileSync(process.argv[1],"utf8")).pg.port' "$state/$name.json")
pg_user=$(node -p 'JSON.parse(require("fs").readFileSync(process.argv[1],"utf8")).pg.user' "$state/$name.json")
console_db=$(value db)
[[ "$console_db" =~ ^[a-z][a-z0-9_]*$ ]] || exit 1
PGPASSWORD=${ORDO_PG_PASSWORD:-} "$psql" -h "$pg_host" -p "$pg_port" -U "$pg_user" -d postgres -qc "create database \"$console_db\""
(cd "$repo/clients/ordo-console-web" && npm run build -- --outDir "$state/$name-page") >"$state/$name-build.log" 2>&1
console_settings() {
  export ORDO_CONSOLE_DATABASE_URL="$(value databaseUrl)"
  export ORDO_CONSOLE_ORIGIN="$(value url)"
  export ORDO_CONSOLE_LISTEN="127.0.0.1:$port"
  export ORDO_CONSOLE_DATA_DIR="$state/$name-data"
  export ORDO_CONSOLE_PAGE_DIR="$state/$name-page"
  export ORDO_CONSOLE_DEPLOYMENT=main
  export ORDO_CONSOLE_DOOR_URL="$1"
  export ORDO_CONSOLE_DOOR_SPACE=system
}
if [ "$name" = own-console ]; then
  for v in $(compgen -e | grep '^ORDO_' || true); do unset "$v"; done
  console_settings "$(value door)"
  # The coverage report expects a profile from every process listed here.
  [ -z "${LLVM_PROFILE_FILE:-}" ] || printf '%s\n' "$$" >> "$state/host-pids"
  exec "$console_bin"
fi
identity_db=$(value identityDb)
[[ "$identity_db" =~ ^[a-z][a-z0-9_]*$ ]] || exit 1
PGPASSWORD=${ORDO_PG_PASSWORD:-} "$psql" -h "$pg_host" -p "$pg_port" -U "$pg_user" -d postgres -qc "create database \"$identity_db\""
# Restore exactly the fixture host settings, without printing secrets.
while IFS= read -r -d '' assignment; do export "$assignment"; done < <(
  node -e 'for (const [k,v] of Object.entries(JSON.parse(require("fs").readFileSync(process.argv[1],"utf8")))) process.stdout.write(`${k}=${v}\0`)' "$state/host-env.json"
)
# The console calls the host the supervisor runs: the one wired to the
# identity service. Hosts A and B keep ORDO_DEPLOYMENT_OWNERS for the other
# journeys; a host with the identity service ignores it.
console_settings "$(value runtimeDoor)"
unset ORDO_CONSOLE_SUPERVISOR_SOCKET ORDO_IDENTITY_URL ORDO_DEPLOYMENT_OWNERS
mkdir -p "$state/identity-data"
export ORDO_IDENTITY_DATABASE_URL="$(value identityDatabaseUrl)"
export ORDO_IDENTITY_DATA_DIR="$state/identity-data"
export ORDO_IDENTITY_LISTEN="127.0.0.1:$identity_port"
export ORDO_SUPERVISOR_IDENTITY_BIN="$identity_bin"
# A third real host is owned by the real supervisor. Restart tests affect
# this process only; the public-site replicas continue serving their journeys.
export ORDO_HOST_ADDR="127.0.0.1:${E2E_RUNTIME_PORT:-5393}" ORDO_REPLICA_ID=marketing-console
export ORDO_SUPERVISOR_HOST_BIN="${ORDO_HOST_BIN:-$repo/target/debug/ordo-host}"
export ORDO_SUPERVISOR_CONSOLE_BIN="$console_bin"
# The supervisor intentionally clears unregistered environment variables.
# Coverage-only launchers restore the LLVM destination and record every real
# child PID, including restarts. They exec the production binary unchanged.
if [ -n "${LLVM_PROFILE_FILE:-}" ]; then
  python3 - "$state" "$ORDO_SUPERVISOR_HOST_BIN" "$ORDO_SUPERVISOR_CONSOLE_BIN" "$ORDO_SUPERVISOR_IDENTITY_BIN" "$LLVM_PROFILE_FILE" <<'PYWRAP'
import os, shlex, sys
state, host, console, identity, profile = sys.argv[1:]
for kind, binary in [('host', host), ('console', console), ('identity', identity)]:
    path = os.path.join(state, f'profile-{kind}')
    with open(path, 'w') as out:
        out.write('#!/bin/sh\n')
        out.write(f'export LLVM_PROFILE_FILE={shlex.quote(profile)}\n')
        out.write(f'printf "%s\\n" "$$" >> {shlex.quote(os.path.join(state, "host-pids"))}\n')
        out.write(f'exec {shlex.quote(binary)} "$@"\n')
    os.chmod(path, 0o700)
PYWRAP
  export ORDO_SUPERVISOR_HOST_BIN="$state/profile-host"
  export ORDO_SUPERVISOR_CONSOLE_BIN="$state/profile-console"
  export ORDO_SUPERVISOR_IDENTITY_BIN="$state/profile-identity"
fi
export ORDO_SUPERVISOR_STATE_DIR="$state/supervisor" ORDO_SUPERVISOR_RUN_DIR="$state/run"
export ORDO_SUPERVISOR_LISTEN="127.0.0.1:${E2E_SUPERVISOR_PORT:-5394}"
export ORDO_SUPERVISOR_GRACE_SECS=10 ORDO_SUPERVISOR_READY_SECS=120
exec "${ORDO_SUPERVISOR_BIN:-$repo/target/debug/ordo-supervisor}"
