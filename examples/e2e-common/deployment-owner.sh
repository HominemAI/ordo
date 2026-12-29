# shellcheck shell=bash
# Give a stack on this machine its deployment owner: an identity service and
# one machine key at it, kept in <state dir>/deployment-owner.json. Sourced,
# with `repo` set, by the marketing site's e2e stack and by the examples'
# `dev/serve.sh`. `sh` runs it too.
#
#     start_deployment_owner <identity binary> <psql> <database url> <port> <client origin> <state dir>
#
# The database exists already. Sets `identity_pid`, for the caller to stop, and
# exports the settings that wire a host to the service.
# shellcheck source=../../clients/ordo-console-web/e2e/identity-service.sh
. "$repo/clients/ordo-console-web/e2e/identity-service.sh"

deployment_owner() { node "$repo/examples/e2e-common/deployment-owner.mjs" "$@"; }

start_deployment_owner() {
  local public key="$6/deployment-owner.json"
  public=$(deployment_owner key "$key" "http://localhost:$4") || return 1
  start_identity "$1" "$3" "$4" "$5" "$6" "$public" || return 1
  "$2" -d "$3" -Atqc "select id from machine_keys where name = 'provisioner'" | deployment_owner id "$key" || return 1
  export ORDO_IDENTITY_URL="http://127.0.0.1:$4" ORDO_IDENTITY_ORIGIN="http://localhost:$4"
  export ORDO_IDENTITY_DEPLOYMENT=main
}
