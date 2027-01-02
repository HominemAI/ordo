#!/usr/bin/env bash
# Start a Postgres that serves TLS, for crates/ordo-pool/tests/postgres_tls.rs.
#
# Postgres 18, whose OpenSSL (3.5, Debian trixie) has the post-quantum hybrid
# group. `ssl_groups` allows that group alone, so a connection over TLS proves
# the hybrid was agreed. The certificate names localhost and is issued by a CA
# made here. Both live for the job only.
#
# Writes ORDO_TEST_PG_TLS_HOST, _PORT and _ROOT to $GITHUB_ENV.
set -euo pipefail

dir=${RUNNER_TEMP:-${TMPDIR:-/tmp}}/ordo-pg-tls
port=5433
mkdir -p "$dir"
cd "$dir"

openssl req -x509 -newkey rsa:2048 -nodes -days 2 -subj '/CN=Ordo CI database CA' \
  -addext 'basicConstraints=critical,CA:TRUE' -keyout ca.key -out ca.pem 2>/dev/null
openssl req -newkey rsa:2048 -nodes -subj '/CN=localhost' \
  -keyout server.key -out server.csr 2>/dev/null
printf 'subjectAltName=DNS:localhost\nbasicConstraints=CA:FALSE\n' >server.ext
openssl x509 -req -in server.csr -CA ca.pem -CAkey ca.key -CAcreateserial \
  -days 2 -extfile server.ext -out server.pem 2>/dev/null

docker rm -f ordo-pg-tls >/dev/null 2>&1 || true
# Postgres refuses a key that is not its own, so the files are copied in and
# given to it before the image's own entrypoint runs.
docker create --name ordo-pg-tls -p "127.0.0.1:$port:5432" \
  -e POSTGRES_USER=ordo -e POSTGRES_PASSWORD=ordo \
  --entrypoint bash postgres:18-trixie -c '
    install -o postgres -m 600 /server.key /server.pem /tmp/ &&
    exec docker-entrypoint.sh postgres -c ssl=on \
      -c ssl_cert_file=/tmp/server.pem -c ssl_key_file=/tmp/server.key \
      -c ssl_groups=X25519MLKEM768' >/dev/null
docker cp server.key ordo-pg-tls:/server.key
docker cp server.pem ordo-pg-tls:/server.pem
docker start ordo-pg-tls >/dev/null

up=''
for _ in $(seq 1 60); do
  # The image starts a server on its socket first, to make the role.
  if PGHOST=127.0.0.1 PGPORT=$port pg_isready -q -U ordo; then up=1; break; fi
  sleep 1
done
[ -n "$up" ] || { docker logs ordo-pg-tls; exit 1; }

{
  echo "ORDO_TEST_PG_TLS_HOST=localhost"
  echo "ORDO_TEST_PG_TLS_PORT=$port"
  echo "ORDO_TEST_PG_TLS_ROOT=$dir/ca.pem"
} >>"${GITHUB_ENV:-/dev/stdout}"
