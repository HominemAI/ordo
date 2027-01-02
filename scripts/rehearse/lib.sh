# shellcheck shell=bash
# What the rehearsals of the compose stack share (live-copy.sh, rotate.sh).
# Sourced. The caller defines `dc`, its docker compose command.

say() { printf '\n== %s\n' "$*"; }

# Every request to the stack. A caller that must pin an address replaces it.
curl_to() { curl -s "$@"; }

# Wait until the console and the door both answer ready: <console> <door> [seconds]
stack_ready() {
  for _ in $(seq 1 "${3:-180}"); do
    if curl_to -f "$1/health/ready" 2>/dev/null | grep -q '"deployment":"ready"' \
      && curl_to -f -o /dev/null "$2/health/ready" 2>/dev/null; then
      return 0
    fi
    sleep 1
  done
  return 1
}

# One value from a database of the stack: <service> <database> <query>
sql() {
  dc exec -T "$1" sh -c "psql -X -q -t -A -U \"\$POSTGRES_USER\" -d $2" <<<"$3" 2>/dev/null | head -1
}

# Remove the throwaway project, its volumes and its folder: <folder>
remove_stack() {
  dc down -v --remove-orphans >/dev/null 2>&1 || true
  rm -rf "$1" 2>/dev/null || sudo rm -rf "$1"
}
