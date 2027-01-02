#!/usr/bin/env bash
# The upgrade to TLS of docker/compose.one.yml, with the image under test:
#
#   1. its two Postgres start as they did before, without TLS, and hold data;
#   2. the file as it is now starts over those volumes: the data is there,
#      each Postgres serves TLS, and Ordo is ready with ORDO_PG_SSLMODE unset;
#   3. the certificates outlive their containers, and Ordo is ready again when
#      it checks them (`verify-full`).
#
# For a CI runner: it makes docker/secrets, and refuses when that exists.
#
#   scripts/ci-compose-pg-tls.sh <ordo image>
set -euo pipefail

cd "$(dirname "$0")/.."
export ORDO_IMAGE=${1:?the ordo image to run}
if [ -e docker/secrets ]; then
  echo "docker/secrets exists; this makes a new one, so it stops" >&2
  exit 1
fi
work=$(mktemp -d)

cat >"$work/ordo" <<'SH'
#!/bin/sh
exec docker run --rm -u "$(id -u):$(id -g)" -v "$PWD:$PWD" -w "$PWD" \
  --entrypoint /usr/local/bin/ordo "$ORDO_IMAGE" "$@"
SH
chmod +x "$work/ordo"
ORDO="$work/ordo" scripts/make-secrets.sh one

# The image's own start, which is what the file had before.
cat >"$work/before.yml" <<'YML'
services:
  deployment-db: { entrypoint: [docker-entrypoint.sh], command: [postgres] }
  console-db: { entrypoint: [docker-entrypoint.sh], command: [postgres] }
YML

one() { docker compose -f docker/compose.one.yml "$@"; }
fail() {
  echo "FAIL: $1" >&2
  one logs --tail 80 >&2
  exit 1
}
sql() { # service, statement; as the image's own superuser, on its socket
  one exec -T "$1" sh -c 'psql -X -At -v ON_ERROR_STOP=1 -U "$POSTGRES_USER" -d "$POSTGRES_DB" -c "$1"' sh "$2"
}
certificate() { one exec -T "$1" openssl x509 -in /var/lib/postgresql/tls/server.crt -noout -fingerprint; }
is() { # what, got, wanted
  [ "$2" = "$3" ] || fail "$1: got '$2', wanted '$3'"
  echo "ok: $1"
}
ordo_is_ready() { # when
  for _ in $(seq 1 120); do
    ready=$(curl -s http://127.0.0.1:8081/health/ready || true)
    case "$ready" in
      *'"consoleDatabase":"ok"'*)
        case "$ready" in *'"deployment":"ready"'*) echo "ok: Ordo is ready $1"; return ;; esac ;;
    esac
    sleep 1
  done
  fail "Ordo was not ready $1: $ready"
}

one -f "$work/before.yml" up -d --wait deployment-db console-db || fail "no start without TLS"
for db in deployment-db console-db; do
  is "$db has no TLS before" "$(sql "$db" 'SHOW ssl')" off
  sql "$db" 'CREATE TABLE kept_by_the_upgrade AS SELECT 7 AS n' >/dev/null
done
one -f "$work/before.yml" down

one up -d || fail "the file did not start over the old volumes"
ordo_is_ready "with nothing set"
for db in deployment-db console-db; do
  is "$db has TLS" "$(sql "$db" 'SHOW ssl')" on
  is "$db kept its data" "$(sql "$db" 'SELECT n FROM kept_by_the_upgrade')" 7
  is "$db has connections over the network, all over TLS" "$(sql "$db" \
    'SELECT count(*) > 0 AND bool_and(s.ssl) FROM pg_stat_ssl s JOIN pg_stat_activity a USING (pid) WHERE a.client_addr IS NOT NULL')" t
done

before="$(certificate deployment-db) $(certificate console-db)"
one down
cat >"$work/checked.yml" <<YML
services:
  ordo:
    environment:
      ORDO_PG_SSLMODE: verify-full
      ORDO_PG_SSLROOTCERT: /etc/ordo-databases.pem
    volumes: ["$work/databases.pem:/etc/ordo-databases.pem:ro"]
YML
one up -d --wait deployment-db console-db || fail "no start from the kept certificates"
is "the certificates outlive their containers" \
  "$(certificate deployment-db) $(certificate console-db)" "$before"
for db in deployment-db console-db; do
  one exec -T "$db" cat /var/lib/postgresql/tls/server.crt
done >"$work/databases.pem"
chmod 0755 "$work"
chmod 0444 "$work/databases.pem"
one -f "$work/checked.yml" up -d || fail "no start with verify-full"
ordo_is_ready "under verify-full"
one -f "$work/checked.yml" down -v
