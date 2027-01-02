#!/usr/bin/env bash
# Turn TLS on in a running `postgres` service container, so what runs against
# it runs with Ordo's default, ORDO_PG_SSLMODE=require. `ssl` is read again on
# a reload, so there is no restart. The certificate lives for the job only.
#
#   scripts/ci-pg-service-tls.sh <container id>
set -euo pipefail

pg=${1:?the container of the postgres service}

docker exec -i -u postgres "$pg" bash -eu <<'INSIDE'
cd /var/lib/postgresql
openssl req -x509 -newkey rsa:2048 -nodes -days 2 -subj /CN=localhost \
  -keyout server.key -out server.crt 2>/dev/null
chmod 0600 server.key
psql -X -q -v ON_ERROR_STOP=1 -U ordo -d postgres <<'SQL'
ALTER SYSTEM SET ssl_cert_file = '/var/lib/postgresql/server.crt';
ALTER SYSTEM SET ssl_key_file = '/var/lib/postgresql/server.key';
ALTER SYSTEM SET ssl = on;
SELECT pg_reload_conf();
SQL
INSIDE

for _ in $(seq 1 20); do
  if docker exec -e PGPASSWORD=ordo "$pg" psql -X -Atc 'SHOW ssl' \
    "host=127.0.0.1 user=ordo dbname=postgres sslmode=require"; then
    exit 0
  fi
  sleep 1
done
docker logs "$pg"
echo "the service never served TLS" >&2
exit 1
