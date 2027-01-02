#!/usr/bin/env bash
# The two Postgres of docker/compose.one.yml, started as the file starts them:
# they come up healthy and take a login over TLS. For a CI runner: it writes
# placeholder secrets to docker/secrets, and refuses when that folder exists.
set -euo pipefail

cd "$(dirname "$0")/.."
file=docker/compose.one.yml
if [ -e docker/secrets ]; then
  echo "docker/secrets exists; this writes placeholders there, so it stops" >&2
  exit 1
fi
mkdir docker/secrets
for name in deployment-db-password console-db-password; do
  printf smoke >"docker/secrets/$name"
  chmod 0444 "docker/secrets/$name"
done

docker compose -f "$file" up -d --wait deployment-db console-db ||
  { docker compose -f "$file" logs; exit 1; }

check() { # service role database
  docker compose -f "$file" exec -T -e PGPASSWORD=smoke "$1" psql -X -Atc \
    'SELECT version FROM pg_stat_ssl WHERE pid = pg_backend_pid()' \
    "host=$1 user=$2 dbname=$3 sslmode=require" | grep -x TLSv1.3
}
check deployment-db ordo ordo
check console-db console ordo_console
docker compose -f "$file" down -v
