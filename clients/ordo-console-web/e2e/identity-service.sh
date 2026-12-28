# shellcheck shell=bash
# Start the real `ordo-identity-service` for a stack. Sourced by stack.sh,
# stack-identity.sh and examples/teamspace/e2e/stack.sh, so each starts it
# the same way.
#
#     start_identity <binary> <database url> <port> <client origin> <state dir>
#
# The relying party is `localhost`, the client origin is listed as a client, and
# the data folder is <state dir>/id-data, where the first start writes the
# first invite. Returns once /health/ready answers. Sets `identity_pid`, for
# the caller to stop. Every ORDO_* variable of the caller is cleared first.
start_identity() {
  local bin=$1 db=$2 port=$3 client=$4 dir=$5 tries=0
  mkdir -p "$dir/id-data"
  (
    for v in $(compgen -e | grep '^ORDO_' || true); do unset "$v"; done
    export ORDO_IDENTITY_DATABASE_URL="$db"
    export ORDO_IDENTITY_ORIGIN="http://localhost:$port"
    export ORDO_IDENTITY_LISTEN="127.0.0.1:$port"
    export ORDO_IDENTITY_DATA_DIR="$dir/id-data"
    export ORDO_IDENTITY_CLIENT_ORIGINS="$client"
    export ORDO_IDENTITY_DEPLOYMENT=main
    exec "$bin"
  ) >"$dir/identity.log" 2>&1 &
  identity_pid=$!
  until curl -fsS "http://localhost:$port/health/ready" >/dev/null 2>&1; do
    tries=$((tries + 1))
    if [ "$tries" -ge 600 ] || ! kill -0 "$identity_pid" 2>/dev/null; then
      cat "$dir/identity.log" >&2
      echo "the identity service did not answer on port $port" >&2
      return 1
    fi
    sleep 0.2
  done
}
