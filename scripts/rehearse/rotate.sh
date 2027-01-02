#!/usr/bin/env bash
# Rehearse the runbooks of docs/howto-rotating-credentials.md on a throwaway
# copy of the one-image stack (docker/compose.one.yml).
#
#   bash scripts/rehearse/rotate.sh [--only <runbook>] [--keep]
#
# The commands are read from the page (page.py) and run as it gives them,
# with values put in only where it has a placeholder. A runbook passes when
# every command in its code blocks ran and its check held: the old credential
# is refused and the new one works. scripts/rehearse/README.md says how to
# read the output and how to add a runbook.
#
#   --only <runbook>  one runbook, by the id the page's links use (token-key)
#   --keep            leave the stack and its folder for a look afterwards
#
# ORDO_IMAGE names the image; ordo:dev is built when it is not there.
# REHEARSE_LOGS is a folder the stack's logs are written to after a failure.
# Needs Linux, docker compose, sudo, OpenSSL 3, xxd, and python3 with
# `cryptography`. Ports 8080 and 8081 must be free.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../.." && pwd)
page=$repo/docs/howto-rotating-credentials.md
# shellcheck source=scripts/rehearse/lib.sh
. "$here/lib.sh"

only='' keep=0
while [ $# -gt 0 ]; do
  case "$1" in
    --only) only=${2:?--only needs a runbook}; shift 2 ;;
    --keep) keep=1; shift ;;
    *) sed -n '2,20p' "$0" | sed 's/^# \{0,1\}//'; exit 2 ;;
  esac
done

export ORDO_IMAGE=${ORDO_IMAGE:-ordo:dev}
export COMPOSE_PROJECT_NAME=ordo-rehearse-rotation
# Before the cleanup below is set, which would remove that stack.
if [ -n "$(docker ps -aq --filter "label=com.docker.compose.project=$COMPOSE_PROJECT_NAME")" ]; then
  echo "a stack from an earlier --keep is still up: docker compose -p $COMPOSE_PROJECT_NAME down -v" >&2
  exit 1
fi
console=http://localhost:8081
door=http://localhost:8080
work=$(mktemp -d "${TMPDIR:-/tmp}/ordo-rotate.XXXXXX")
mkdir -p "$work/docker" "$work/bin" "$work/people/app"
dc() { docker compose -f "$work/docker/compose.one.yml" "$@"; }

# Long runs with a letter and a digit are keys, tokens, hashes and links: cut.
redact() { perl -pe 's/(?<![\w-])(?!ordo-rehearse)(?=[\w-]*\d)(?=[\w-]*[A-Za-z])[\w-]{24,}/[cut]/g; s/\r$//'; }

failed=0
cleanup() {
  if [ "$failed" = 1 ] && [ -n "${REHEARSE_LOGS:-}" ]; then
    mkdir -p "$REHEARSE_LOGS"
    dc logs --no-color --timestamps 2>&1 | redact > "$REHEARSE_LOGS/compose.log" || true
    dc ps -a > "$REHEARSE_LOGS/ps.txt" 2>&1 || true
  fi
  if [ "$keep" = 1 ]; then
    echo "kept: COMPOSE_PROJECT_NAME=$COMPOSE_PROJECT_NAME, files in $work"
    return
  fi
  remove_stack "$work"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

# ── what a runbook is written with ───────────────────────────────────────

bad() { echo "CHECK: $*"; exit 1; }
ok() { echo "  checked: $*"; }

# Run a command of the page, in the folder that stands for the repository
# root. What it prints is in $out after. TOKEN, H and ORDO_IDENTITY_URL are
# kept from one command to the next, as in a terminal.
#   page_runs [--terminal] block|line <runbook> <text in it> [placeholder=value]...
# --terminal: for a command that asks for a passkey, which needs a terminal.
# AND_FLAGS and WITHOUT_FLAG change a command where the page says to in words.
out=$work/out
page_runs() {
  local terminal=0 rc=0
  if [ "$1" = --terminal ]; then terminal=1; shift; fi
  local form=$1; shift
  REHEARSE_LEDGER=$work/ledger python3 "$here/page.py" "$form" "$page" "$@" > "$work/step" \
    || bad "the page's command could not be read: see above"
  if [ -n "${AND_FLAGS:-}" ]; then printf '%s %s\n' "$(cat "$work/step")" "$AND_FLAGS" > "$work/step"; fi
  if [ -n "${WITHOUT_FLAG:-}" ]; then
    grep -q -- " $WITHOUT_FLAG " "$work/step" || bad "the page's command has no $WITHOUT_FLAG"
    sed -i "s/ $WITHOUT_FLAG / /" "$work/step"
  fi
  sed 's/^/  $ /' "$work/step" | redact
  {
    echo 'set -eo pipefail'
    echo "cd '$work'; [ ! -f env ] || . ./env"
    echo 'trap '\''rc=$?; for v in TOKEN H ORDO_IDENTITY_URL; do [ -z "${!v-}" ] || printf "export %s=%q\n" "$v" "${!v}"; done > '"'$work/env.new'"'; exit $rc'\'' EXIT'
    cat "$work/step"
  } > "$work/step.sh"
  if [ "$terminal" = 1 ]; then
    python3 -c 'import os, pty, sys; sys.exit(os.waitstatus_to_exitcode(pty.spawn(["bash", sys.argv[1]])))' \
      "$work/step.sh" < /dev/null > "$out" 2>&1 || rc=$?
  else
    bash "$work/step.sh" < /dev/null > "$out" 2>&1 || rc=$?
  fi
  sed -i 's/\r$//' "$out"
  redact < "$out" | sed 's/^/  | /'
  [ ! -f "$work/env.new" ] || mv "$work/env.new" "$work/env"
  [ "$rc" = 0 ] || echo "  (exit $rc)"
  return "$rc"
}

# A command of this script's own, as <person> at their own computer.
as() { # person command...
  local person=$1; shift
  (
    # shellcheck source=/dev/null
    . "$work/env"
    PERSON=$person ORDO_CONFIG_DIR="$work/people/$person/cli" "$@"
  )
}
# From here to the end of the runbook the page's commands are <person>'s.
be() { export PERSON=$1 ORDO_CONFIG_DIR="$work/people/$1/cli"; }
browser() { # act person [argument]...
  local act=$1 person=$2; shift 2
  python3 "$here/browser.py" "$act" "$work/people/$person" "$@"
}

ready() { stack_ready "$console" "$door" 300 || bad "the console or the door did not answer ready ($1)"; }
owner_token() { page_runs block before-you-start break-glass-token; }
token() { ( . "$work/env"; printf %s "$TOKEN" ); }
code() { curl -s -o "$work/answer" -w '%{http_code}' "$@"; }
# What the door answers to a token on <op>, in the deployment's own space.
op_code() { # token op [curl argument]...
  local t=$1 op=$2; shift 2
  code "$door/op/$op" -H "Authorization: Bearer $t" -H 'X-Ordo-Space: system' "$@"
}
# A few tries: after a restart or a changed password one call may fail.
op_works() { # token op what [curl argument]...
  local t=$1 op=$2 what=$3 got=''; shift 3
  for _ in $(seq 1 30); do
    got=$(op_code "$t" "$op" "$@")
    [ "$got" = 200 ] && { ok "$what"; return 0; }
    sleep 2
  done
  bad "$what: $op answered $got: $(redact < "$work/answer" | head -c 400)"
}
# The door treats a token it refuses as no token, and answers 403. The same
# token got 200 before, so this is its key and not what it may do.
op_refused() { # token op what
  local got
  got=$(op_code "$1" "$2")
  [ "$got" = 403 ] || bad "$3: $2 answered $got, not 403"
  ok "$3 (403)"
}
# The deployment's process, so a check can say that nothing restarted.
door_process() {
  docker inspect -f '{{.State.StartedAt}}' "$(dc ps -q ordo)"
  docker top "$(dc ps -q ordo)" -eo pid,comm | awk '$2 == "ordo-host" { print $1 }'
}
# Postgres over the network, where a password is asked for.
db_login() { # service user database password
  PGPASSWORD=$4 dc exec -T -e PGPASSWORD "$1" psql -X -h "$1" -U "$2" -d "$3" -tAc 'select 1' < /dev/null 2>&1
}
password_changed() { # service user database old new
  local said
  said=$(db_login "$1" "$2" "$3" "$4") && bad "Postgres still takes $2's old password"
  grep -q 'password authentication failed' <<<"$said" || bad "$2's old password failed another way: $said"
  [ "$(db_login "$1" "$2" "$3" "$5")" = 1 ] || bad "Postgres does not take $2's new password"
  ok "Postgres refuses $2's old password and takes the new one"
}
secret_file() { sudo cat "$work/docker/secrets/$1"; }
settings() { # the change, as JSON: what the console's Runtime screen sends
  browser console ana POST runtime/apply <<<"$1" > "$out" 2>&1 \
    || bad "the console did not apply the settings: $(redact < "$out" | head -c 600)"
  ok "the console applied: $(json diff < "$out" | redact | head -c 400)"
  ready "after the settings changed"
}
json() { python3 -c 'import json, sys; v = json.load(sys.stdin)
for k in sys.argv[1:]: v = v[int(k) if k.isdigit() else k]
print(v)' "$@"; }
sealed_field_reads() {
  op_works "$(cat "$work/people/app/token")" recentPatients "a read of sealed fields answers"
  grep -q 'sealed-name-' "$work/answer" || bad "the sealed name did not open: $(head -c 300 "$work/answer")"
  ok "the sealed name opens"
}

# ── the stack ────────────────────────────────────────────────────────────

set_up() {
  # The page's commands run from a folder that stands for the repository
  # root: the real compose file, secrets made by the real script.
  cp "$repo/docker/compose.one.yml" "$work/docker/"
  # Settings of a deployment whose app has sign-in and whose command log is
  # signed, as its deployment owner writes them before the first boot.
  python3 - "$work/docker/compose.one.yml" "$1" "$2" <<'PY'
import sys
path, seed, public = sys.argv[1:]
text = open(path).read()
last = "      ORDO_PAGE_KEY_FILE: /run/secrets/page-key\n"
assert text.count(last) == 1, "compose.one.yml has no ORDO_PAGE_KEY_FILE line to write after"
more = {"ORDO_AUTH_METHODS": "passkey", "ORDO_APEX_DOMAIN": "localhost",
        "ORDO_AUTH_ORIGINS": "http://localhost:8080", "ORDO_CORS_ORIGINS": "http://localhost:8080",
        "ORDO_AUTH_PROVISIONING": "auto-onboard", "ORDO_CHECKPOINT_KEY": seed,
        "ORDO_CHECKPOINT_KEY_ID": "log-1", "ORDO_CHECKPOINT_PUBKEY": public}
open(path, "w").write(text.replace(last, last + "".join(f'      {k}: "{v}"\n' for k, v in more.items())))
PY
  ORDO=$work/bin/ordo bash "$repo/scripts/make-secrets.sh" one --dir "$work/docker/secrets" | redact
  dc up -d 2>&1 | tail -3
  ready "first boot"

  # The first admin: the invite in the log, a passkey, `ordo login`.
  local link
  link=$(dc logs --no-color ordo | grep -oE "$console/identity/join#[A-Za-z0-9_-]+" | head -1)
  [ -n "$link" ] || bad "the log has no first invite"
  browser join ana Ana "$link"
  be ana
  page_runs block before-you-start 'ordo login' || bad "the page's sign-in did not work"
  owner_token || bad "the page's token command did not work"

  # A program with a sealed field and more rows than a page holds, and a
  # person of the app who owns the space.
  as ana ordo apply "$repo/examples/concepts/03-sealed-fields-and-custody.ordo" \
    --host "$door" --token "$(token)" --space system
  browser app-join app Patient-Desk > "$work/people/app/token"
  local person
  person=$(python3 -c 'import base64, sys
p = sys.stdin.read().split(".")[0]
print(base64.urlsafe_b64decode(p + "=" * (-len(p) % 4)).decode().split("|")[1])' < "$work/people/app/token")
  echo "$person" > "$work/app-person"
  op_works "$(token)" std.space.admit "the app person owns the space" \
    -H 'Content-Type: application/json' -d "{\"principal\": \"$person\", \"role\": \"owner\"}"
  op_works "$(cat "$work/people/app/token")" recentPatients "the app person reads"
  for n in $(seq 1 60); do
    [ "$(op_code "$(cat "$work/people/app/token")" upsertPatient -H 'Content-Type: application/json' \
      -H "Idempotency-Key: rehearse-$n" \
      -d "{\"ward\": \"w1\", \"admitted\": \"2027-01-01\", \"name\": \"sealed-name-$n\", \"email\": \"p$n@example.com\", \"diagnosis\": \"d\"}")" = 200 ] || bad "row $n was refused: $(head -c 400 "$work/answer")"
  done
  ok "60 rows"
  sealed_field_reads
}

# ── the runbooks ─────────────────────────────────────────────────────────
# One function each: rehearse_<id with _ for ->. Its last words, when it
# fails, are the reason in the table.

rehearse_token_key() {
  local old
  old=$(browser app-sign-in app)
  op_works "$old" wardOf "a saved token works before" -G -d email=p1@example.com
  page_runs block token-key 'restart ordo' || bad "the page's commands failed"
  ready "after the restart"
  op_refused "$old" recentPatients "the saved token is refused"
  browser app-sign-in app > "$work/people/app/token"
  op_works "$(cat "$work/people/app/token")" recentPatients "a new sign-in's token works"
}

# The token `ordo login` keeps for Ana, and the id of the key that signed one.
stored_token() {
  python3 -c 'import json, sys
def found(v):
    if isinstance(v, dict):
        return [v["token"]] if isinstance(v.get("token"), str) else sum(map(found, v.values()), [])
    return []
print(found(json.load(open(sys.argv[1])))[0])' "$work/people/ana/cli/sessions.json"
}
key_of() {
  python3 -c 'import base64, json, sys
h = sys.argv[1].split(".")[0]
print(json.loads(base64.urlsafe_b64decode(h + "=" * (-len(h) % 4)))["kid"])' "$1"
}
# Read from the database, so that counting is not a call to the door.
tenant_count() { sql deployment-db ordo 'SELECT count(*) FROM "$spaces"'; }

rehearse_identity_service_signing_key() {
  local old old_console before after told latest start took='' stored tenants
  owner_token || bad "no token"
  old=$(token)
  old_console=$(browser token ana)
  op_works "$old" std.deployment.tenants "the door takes a token of the old key"
  [ "$(code "$console/d/main/api/session" -H "Authorization: Bearer $old_console")" = 200 ] \
    || bad "the console does not take a token of the old key: $(redact < "$work/answer" | head -c 300)"
  # The CLI's own sign-in, with a fresh reauth (making a tenant needs one)
  # and a stored token of the old key that is far from its end.
  reauth
  as ana ordo people list > /dev/null 2>&1 || bad "the CLI is not signed in before the change"
  stored=$(stored_token)
  [ -n "$stored" ] || bad "the CLI stored no token"
  op_works "$stored" std.deployment.tenants "the door takes the CLI's stored token"
  tenants=$(tenant_count)
  before=$(curl_to "$console/identity/.well-known/jwks.json")
  page_runs line identity-service-signing-key 'rotate-keys --now' || bad "the page's command failed"
  start=$(date +%s)
  told=$(grep -oE 'every replica told, it is [0-9]+' "$out" | grep -oE '[0-9]+$') || bad "the command prints no time"
  latest=$(grep -oE 'is accepted [0-9]+ seconds from now' "$out" | grep -oE '[0-9]+') || bad "the command prints no latest time"
  # The CLI's write is the first call the door gets after the change. It
  # waits for the time the command prints, so the door refuses the old key.
  sleep "$told"
  as ana ordo space create --host "$door" --space system --name rehearsed --owner "$(cat "$work/app-person")" \
    --idempotency-key rehearse-after-rotation > "$out" 2>&1 \
    || bad "the CLI's write failed after the change: $(redact < "$out" | head -3)"
  redact < "$out" | sed 's/^/  | /'
  [ "$(op_code "$stored" std.deployment.tenants)" = 403 ] \
    || bad "the door still took the CLI's old token after $told s, so its write proves nothing"
  [ "$(key_of "$(stored_token)")" != "$(key_of "$stored")" ] || bad "the CLI still stores a token of the old key"
  ok "ordo space create works with no new sign-in: the CLI's old token is refused, and it has one of the new key"
  [ "$(tenant_count)" = $((tenants + 1)) ] || bad "there were $tenants tenants, and now $(tenant_count), not 1 more"
  ok "exactly 1 tenant was made"
  while [ $(($(date +%s) - start)) -le "$latest" ]; do
    if [ "$(op_code "$old" std.deployment.tenants)" = 403 ] \
      && [ "$(code "$console/d/main/api/session" -H "Authorization: Bearer $old_console")" = 401 ]; then
      took=$(($(date +%s) - start)); break
    fi
    sleep 1
  done
  [ -n "$took" ] || bad "after $latest s the old key's token still works: the door answers $(op_code "$old" std.deployment.tenants), the console $(code "$console/d/main/api/session" -H "Authorization: Bearer $old_console")"
  ok "the door and the console refuse the old key's tokens, asked after $took s (the command says $told s, $latest s at the latest)"
  owner_token || bad "no token"
  op_works "$(token)" std.deployment.tenants "a token of the new key works"
  after=$(curl_to "$console/identity/.well-known/jwks.json")
  python3 - "$before" "$after" <<'PY' || bad "the key set is not the new key alone: $after"
import json, sys
old, new = ({k["kid"] for k in json.loads(a)["keys"]} for a in sys.argv[1:])
sys.exit(0 if len(new) == 1 and not new & old else 1)
PY
  ok "the key set lists 1 key, a new one"
  as ana ordo people list > "$out" 2>&1 \
    || bad "the CLI must sign in again: $(redact < "$out" | head -1)"
  ok "the CLI goes on with no new sign-in"
}

# This script's own `ordo people` calls run with no terminal, so the reauth
# they need comes first.
reauth() { as ana ordo login --touch > "$out" 2>&1 || bad "ordo login --touch failed: $(redact < "$out" | tail -3)"; }
# A machine key signs in: its token is read by a deployment op.
machine_key_works() { # key
  as ana env ORDO_MACHINE_KEY="$1" ordo secret ls --host "$door" --space system > "$work/machine" 2>&1
}
made_key() { grep -oE 'ordo-mk-v1:[^ ]+' "$out" | head -1; }
made_id() { grep -oE '\bm_[A-Za-z0-9_-]+' "$out" | head -1; }

rehearse_machine_keys_and_ci() {
  local old old_id new
  be ana
  reauth
  as ana ordo people machine-key add --name ci-main > "$out"
  old=$(made_key) old_id=$(made_id)
  machine_key_works "$old" || bad "the old key did not work before: $(redact < "$work/machine" | head -3)"
  page_runs --terminal line machine-keys-and-ci 'machine-key add --name ci-main-2' || bad "the page's add failed"
  new=$(made_key)
  [ -n "$new" ] || bad "the page's add printed no key"
  machine_key_works "$new" || bad "the new key does not work: $(redact < "$work/machine" | head -3)"
  ok "the new key works beside the old one"
  page_runs --terminal line machine-keys-and-ci 'machine-key end' "m_...=$old_id" || bad "the page's end failed"
  machine_key_works "$old" && bad "the old key still signs in"
  grep -qi 'machine\|key' "$work/machine" || bad "the old key failed another way: $(redact < "$work/machine" | head -3)"
  ok "the old key is refused: $(redact < "$work/machine" | head -1)"
  machine_key_works "$new" || bad "the new key stopped working"
  page_runs line machine-keys-and-ci 'machine-key list' || bad "the page's list failed"
  grep "$old_id" "$out" | grep -q ended || bad "the list does not show the old key as ended"
  ok "the list shows the old key as ended"
}

# An Ed25519 pair made outside Ordo: its public half, and its seed in $1.
key_pair() {
  python3 - "$1" <<'PY'
import base64, sys
from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey
b64 = lambda b: base64.urlsafe_b64encode(b).rstrip(b"=").decode()
key = Ed25519PrivateKey.generate()
open(sys.argv[1], "w").write(b64(key.private_bytes_raw()))
print(b64(key.public_key().public_bytes_raw()))
PY
}
provisions() { # key name
  as ana env ORDO_MACHINE_KEY="$1" ordo people machine-key add --name "$2" > "$work/machine" 2>&1
}

rehearse_provisioner_key() {
  local old old_id new
  be ana
  reauth
  as ana ordo people machine-key add --name provisioner-1 --public-key "$(key_pair "$work/old-seed")" \
    --grants deployment --mints deployment > "$out"
  old_id=$(made_id)
  old="ordo-mk-v1:$old_id:$(cat "$work/old-seed")"
  provisions "$old" ci-by-old || bad "the old provisioner made no key before: $(redact < "$work/machine" | head -3)"
  page_runs --terminal line provisioner-key 'machine-key add --name provisioner-2' \
    "<base64url>=$(key_pair "$work/new-seed")" || bad "the page's add failed"
  new="ordo-mk-v1:$(made_id):$(cat "$work/new-seed")"
  page_runs --terminal line provisioner-key 'machine-key end' "m_...=$old_id" || bad "the page's end failed"
  provisions "$new" ci-by-new || bad "the new provisioner makes no key: $(redact < "$work/machine" | head -3)"
  ok "the new key makes a CI key"
  provisions "$old" ci-by-old-again && bad "the old provisioner still makes keys"
  ok "the old key is refused: $(redact < "$work/machine" | head -1)"
}

rehearse_cli_and_console_sessions() {
  local ben link
  # Ben joins by an invite from the page's own command, and signs in.
  be ana
  page_runs --terminal line cli-and-console-sessions 'ordo people invite' '<name>=Ben' || bad "the page's invite failed"
  link=$(grep -oE "$console/identity/join#[A-Za-z0-9_-]+" "$out" | head -1)
  ben=$(browser join ben Ben "$link")
  as ben ordo login > /dev/null 2>&1 || bad "Ben could not sign in"
  be ben
  page_runs line cli-and-console-sessions 'ordo logout' || bad "the page's logout failed"
  as ben ordo people list > /dev/null 2>&1 && bad "Ben's CLI is still signed in after the page's logout"
  page_runs line cli-and-console-sessions 'ordo login' "<console address>=$console" || bad "the page's login failed"
  as ben ordo people list > /dev/null 2>&1 || bad "Ben's CLI is not signed in after the page's login"
  ok "logout and login work on your own computer"
  be ana
  page_runs --terminal block cli-and-console-sessions 'ordo people end' "p_...=$ben" '<name>=Ben' \
    || bad "the page's commands failed"
  link=$(grep -oE "$console/identity/join#[A-Za-z0-9_-]+" "$out" | head -1)
  browser token ben > "$work/refused" 2>&1 && bad "Ben's browser session still gives tokens"
  ok "his browser session is refused: $(redact < "$work/refused" | head -c 160)"
  browser sign-in ben > "$work/refused" 2>&1 && bad "Ben's passkey still signs in"
  ok "his passkey is refused: $(redact < "$work/refused" | head -c 160)"
  # The CLI may hold a token it was given before. It dies within the token
  # life, so the session itself is asked: with that token taken out.
  python3 - "$work/people/ben/cli/sessions.json" <<'PY'
import json, sys
def strip(v):
    if isinstance(v, dict):
        gone = {"token": None, "token_exp": 0, "tokenExp": 0}
        return {k: gone.get(k, strip(x)) for k, x in v.items()}
    return [strip(x) for x in v] if isinstance(v, list) else v
held = strip(json.load(open(sys.argv[1])))
json.dump(held, open(sys.argv[1], "w"))
PY
  as ben ordo people list > "$work/refused" 2>&1 && bad "Ben's CLI session still works"
  ok "his CLI session is refused: $(redact < "$work/refused" | head -1)"
  page_lists_ended "$ben"
  browser join ben2 Ben "$link" > /dev/null && ok "the invite makes him a new account"
}
page_lists_ended() {
  page_runs line cli-and-console-sessions 'ordo people list' || bad "the page's list failed"
  grep "$1" "$out" | grep -q ended || bad "the list does not show the person as ended"
  ok "the list shows him as ended"
}

rehearse_page_key() {
  local t cursor got
  t=$(browser app-sign-in app)
  op_works "$t" std.patients.list "page 1 answers"
  cursor=$(json next < "$work/answer") || bad "page 1 of 60 rows gave no cursor: $(head -c 300 "$work/answer")"
  op_works "$t" std.patients.list "the cursor gives page 2" -H "X-Ordo-Page: $cursor"
  page_runs block page-key 'restart ordo' || bad "the page's commands failed"
  ready "after the restart"
  got=$(op_code "$t" std.patients.list -H "X-Ordo-Page: $cursor")
  [ "$got" = 400 ] && grep -q cursor "$work/answer" \
    || bad "the old cursor answered $got: $(redact < "$work/answer" | head -c 300)"
  ok "the old cursor is refused: $(redact < "$work/answer" | head -c 160)"
  op_works "$t" std.patients.list "page 1 answers again"
  cursor=$(json next < "$work/answer")
  op_works "$t" std.patients.list "a new cursor works" -H "X-Ordo-Page: $cursor"
}

rehearse_master_key() {
  local old
  old=$(secret_file master.key | sha256sum)
  page_runs block master-key 'seal-master' || bad "the page's commands to make the key failed"
  page_runs line master-key 'stop ordo' || bad "the page's stop failed"
  page_runs line master-key 'rewrap-master' || bad "the page's dry run failed"
  WITHOUT_FLAG=--dry-run page_runs line master-key 'rewrap-master' || bad "the rewrap failed"
  page_runs block master-key 'start ordo' || bad "the page's commands to put the key in place failed"
  sudo rm -r "$work/docker/secrets/new"
  ready "on the new master key"
  [ "$(secret_file master.key | sha256sum)" != "$old" ] || bad "the master key file did not change"
  ok "the stack boots on the new master key"
  browser app-sign-in app > "$work/people/app/token"
  sealed_field_reads
}

rehearse_tenant_data_keys() {
  local old done=0
  page_runs line tenant-data-keys 'K status' '<spc>=system' || bad "the page's status failed"
  old=$(awk '$1 == "current" { print $3 }' "$out")
  page_runs line tenant-data-keys 'K rotate' '<spc>=system' '<date>=2027-01-01' || bad "the page's rotate failed"
  for _ in $(seq 1 60); do
    page_runs line tenant-data-keys 'K status' '<spc>=system' > "$work/status" || { cat "$work/status"; bad "the page's status failed"; }
    if awk -v e="$old" '$1 == e' "$out" | grep -q destroyable; then done=1; break; fi
    sleep 3
  done
  cat "$work/status"
  [ "$done" = 1 ] || bad "epoch $old was not destroyable after 3 minutes"
  ok "status shows nothing under epoch $old"
  # Without --confirm it prints the warning and exits 1.
  page_runs line tenant-data-keys 'K destroy' '<spc>=system' "<n>=$old" && bad "destroy did not ask to confirm"
  grep -q -- "--confirm system:$old" "$out" || bad "destroy did not say how to confirm"
  AND_FLAGS="--confirm system:$old" page_runs line tenant-data-keys 'K destroy' '<spc>=system' "<n>=$old" \
    || bad "the confirmed destroy failed"
  page_runs line tenant-data-keys 'K status' '<spc>=system' || bad "the page's status failed"
  [ "$(sed -n 's/^epochs *//p' "$out")" = $((old + 1)) ] || bad "epoch $old is still there"
  ok "epoch $old is gone"
  sealed_field_reads
}

rehearse_deployment_database_password() {
  local old process since
  owner_token || bad "no token"
  old=$(secret_file deployment-db-password-app)
  process=$(door_process)
  since=$(date -u +%Y-%m-%dT%H:%M:%SZ)
  page_runs block deployment-database-password 'ALTER ROLE ordo' || bad "the page's commands failed"
  password_changed deployment-db ordo ordo "$old" "$(secret_file deployment-db-password-app)"
  # The page's "after a leak" statement, which also makes the deployment
  # open every connection again.
  local was left connections='SELECT coalesce(string_agg(pid::text, $$,$$), $$0$$) FROM pg_stat_activity WHERE usename = $$ordo$$ AND pid <> pg_backend_pid()'
  was=$(sql deployment-db ordo "$connections")
  python3 "$here/page.py" line "$page" deployment-database-password pg_terminate_backend | tee "$work/step" | sed 's/^/  $ /'
  dc exec -T deployment-db psql -X -U ordo -d ordo -f - < "$work/step" 2>&1 | sed 's/^/  | /' || true
  left=$(sql deployment-db ordo "$connections AND pid IN ($was)")
  echo "  connections before: $was; of those, still open after: $left"
  if [ "$left" != 0 ]; then
    # Close them, so the rest is still checked, and fail at the end.
    sql deployment-db ordo "SELECT count(pg_terminate_backend(pid)) FROM pg_stat_activity WHERE pid IN ($left)" > /dev/null
  fi
  op_works "$(token)" std.deployment.tenants "a request through Ordo works on new connections"
  sealed_field_reads
  [ "$(door_process)" = "$process" ] || bad "the deployment was restarted"
  ok "nothing restarted"
  dc logs --no-color --since "$since" ordo > "$work/log" 2>&1
  grep -q 'took the new one in' "$work/log" || bad "no log line says the new password was picked up"
  ok "the log says the new password was picked up"
  [ "$left" = 0 ] || bad "the page's pg_terminate_backend statement left connections open that the old password opened"
}

rehearse_console_and_identity_database_passwords() {
  local old_console old_identity
  old_console=$(secret_file console-db-password)
  old_identity=$(secret_file identity-db-password)
  page_runs block console-and-identity-database-passwords 'ALTER ROLE console' || bad "the page's commands failed"
  ready "after the containers were made again"
  password_changed console-db console ordo_console "$old_console" "$(secret_file console-db-password)"
  password_changed console-db identity ordo_identity "$old_identity" "$(secret_file identity-db-password)"
  browser sign-in ana > /dev/null
  browser console ana GET session > /dev/null || bad "the console refused the sign-in"
  ok "signing in to the console works"
}

rehearse_app_secrets() {
  local before after
  secret_version() { sed -n 's/^rehearsedKey  version \([0-9]*\) .*/\1/p' "$out"; }
  owner_token || bad "no token"
  echo "value-one" > "$work/new-key.txt"
  page_runs line app-secrets 'ordo secret set' '<name>=rehearsedKey' || bad "the page's set failed"
  page_runs line app-secrets 'ordo secret ls' || bad "the page's list failed"
  before=$(secret_version)
  echo "value-two" > "$work/new-key.txt"
  page_runs line app-secrets 'ordo secret set' '<name>=rehearsedKey' || bad "the page's set failed"
  page_runs line app-secrets 'ordo secret ls' || bad "the page's list failed"
  after=$(secret_version)
  rm "$work/new-key.txt"
  [ "${after:-0}" -gt "${before:-0}" ] || bad "the version went from $before to $after"
  ok "the version rose from $before to $after"
}

# The page's step "ordo checkpoint --keys", until it exits 0.
no_log_needs_the_old_key() {
  for _ in $(seq 1 30); do
    if page_runs line command-log-checkpoint-key 'ordo checkpoint --keys' > "$work/keys"; then
      cat "$work/keys"; ok "no log needs an earlier key"; return 0
    fi
    sleep 5
  done
  cat "$work/keys"
  bad "after 150 s a log still needs the earlier key"
}
public_half() { # of the seed in $SEED, by the page's own command
  page_runs line command-log-checkpoint-key 'openssl pkey' || bad "the page's public key command failed"
  hex=$(tail -1 "$out")
  [ ${#hex} = 64 ] || bad "the page's command printed no public key"
}
new_seed() {
  page_runs line command-log-checkpoint-key 'openssl rand -hex 32' || bad "no seed"
  SEED=$(tail -1 "$out"); export SEED
}

rehearse_command_log_checkpoint_key() {
  local old_hex hex
  owner_token || bad "no token"
  # The old key signs the log as it is, as it has for a deployment of some age.
  dc exec -T -u 65533:65533 ordo ordo checkpoint --direct --space system < /dev/null | redact
  old_hex=$(sed -n 's/.*ORDO_CHECKPOINT_PUBKEY: "\(.*\)"/\1/p' "$work/docker/compose.one.yml")
  new_seed
  public_half
  settings "{\"set\": {\"ORDO_CHECKPOINT_KEY_ID\": \"log-2\", \"ORDO_CHECKPOINT_PUBKEY\": \"$hex\",
    \"ORDO_CHECKPOINT_EARLIER_PUBKEYS\": \"log-1:$old_hex\"},
    \"secrets\": {\"ORDO_CHECKPOINT_KEY\": {\"value\": \"$SEED\"}}, \"reason\": \"rehearsal: a new command log key\"}"
  no_log_needs_the_old_key
  page_runs line command-log-checkpoint-key 'ordo checkpoint --direct --space' '<new id>=log-2' \
    "<old id>=log-1" "<old hex>=$old_hex" '<id>=system' || bad "the page's signing command failed"
  printf '%s\n' '<new id>=log-2' "<new hex>=$hex" '<old id>=log-1' "<old hex>=$old_hex" > "$work/log-keys"
  settings '{"unset": ["ORDO_CHECKPOINT_EARLIER_PUBKEYS"], "reason": "rehearsal: the earlier key leaves"}'
  no_log_needs_the_old_key
  page_runs line command-log-checkpoint-key 'ordo verify --direct' '<new id>=log-2' "<new hex>=$hex" \
    '<old id>=log-1' "<old hex>=$old_hex" '<id>=system' || bad "the page's verify failed"
  ok "verify passes with both keys"
}

# One change of the security log's key, by the page, to the id in $1.
change_security_key() {
  local new_id=$1 old_id old_hex hex
  code "$door/health/deep" -H "Authorization: Bearer $(token)" > /dev/null
  old_id=$(json security_stream checkpoint_key key_id < "$work/answer") || bad "/health/deep shows no key"
  old_hex=$(json security_stream checkpoint_key public_key < "$work/answer")
  echo "  from $old_id to $new_id"
  new_seed
  public_half
  settings "{\"set\": {\"ORDO_SECURITY_CHECKPOINT_KEY_ID\": \"$new_id\", \"ORDO_SECURITY_CHECKPOINT_PUBKEY\": \"$hex\",
    \"ORDO_SECURITY_CHECKPOINT_EARLIER_PUBKEYS\": \"$old_id:$old_hex\"},
    \"secrets\": {\"ORDO_SECURITY_CHECKPOINT_KEY\": {\"value\": \"$SEED\"}}, \"reason\": \"rehearsal: a new security log key\"}"
  no_log_needs_the_old_key
  changes=$(sql deployment-db ordo "SELECT count(*) FROM \"\$secevents\" e WHERE e::text LIKE '%security-checkpoint-key-changed%'")
  echo "  security-checkpoint-key-changed entries: $changes"
  # Both of the page's forms: the space's log, and the deployment's.
  page_runs line security-log-key 'checkpoint --direct --security' "<new id>=$new_id" "<old id>=$old_id" \
    "<old hex>=$old_hex" '<id>=system' || bad "the page's signing command failed for the space's log"
  page_runs line security-log-key 'checkpoint --direct --security' "<new id>=$new_id" "<old id>=$old_id" \
    "<old hex>=$old_hex" '--space <id>=--deployment' || bad "the page's signing command failed for the deployment's log"
  settings '{"unset": ["ORDO_SECURITY_CHECKPOINT_EARLIER_PUBKEYS"], "reason": "rehearsal: the earlier key leaves"}'
  no_log_needs_the_old_key
  page_runs line security-log-key 'ordo verify --direct' "<new id>=$new_id" "<new hex>=$hex" \
    "<old id>=$old_id" "<old hex>=$old_hex" || bad "the page's verify failed for the deployment's log"
  # `--space` checks the command log too. When that key was changed, the page
  # says which flags to add.
  local flags='' given=()
  if [ -f "$work/log-keys" ]; then
    mapfile -t given < "$work/log-keys"
    flags=$(python3 "$here/page.py" line "$page" security-log-key '--key-id <new id>' "${given[@]}") \
      || bad "the page's flags for the command log could not be read"
  fi
  AND_FLAGS=$flags page_runs line security-log-key 'ordo verify --direct' \
    "<new id>=$new_id" "<new hex>=$hex" "<old id>=$old_id" "<old hex>=$old_hex" '--deployment=--space system' \
    || bad "the page's verify failed for the space's log"
  ok "verify passes with both keys, for the deployment's log and the space's"
  code "$door/health/deep" -H "Authorization: Bearer $(token)" > /dev/null
  [ "$(json security_stream checkpoint_key key_id < "$work/answer")" = "$new_id" ] \
    || bad "/health/deep does not show the new key id"
  ok "/health/deep shows the new key id"
}

rehearse_security_log_key() {
  owner_token || bad "no token"
  # Twice. The key of the first boot may have signed nothing yet: it signs
  # once an hour. The second change is from a key that has signed both logs.
  change_security_key sec-2
  change_security_key sec-3
  [ "$changes" -ge 2 ] || bad "the 2 logs sec-2 signed have $changes entries for the change"
  ok "each log the old key signed has an entry for the change"
}

# ── what is not rehearsed, and why ───────────────────────────────────────

not_yet() {
  case "$1" in
    api-keys) echo "step 2: needs a program with a grant" ;;
    grantee-key) echo "step 3: needs a second deployment" ;;
    tenant-database-and-bucket-credentials | file-storage-key) echo "step 2: needs a storage service" ;;
    tenant-sign-in-provider-secret | deployment-sign-in-provider-secrets) echo "step 3: needs a sign-in provider" ;;
    mail-human-check-and-cdn-secrets) echo "step 3: needs a mail service" ;;
    attestation-webhook-secret) echo "step 3: needs a webhook receiver" ;;
    space-master-key) echo "nothing to run" ;;
    *) return 1 ;;
  esac
}
# Commands in a rehearsed runbook's blocks that are not run.
not_run() {
  case "$1" in
    command-log-checkpoint-key) echo 'ordo prune' ;; # only after a prune was refused for the old key
  esac
}

# ── the run ──────────────────────────────────────────────────────────────

table=$work/table
: > "$table"
row() { printf '%-8s %-42s %s\n' "$1" "$2" "$3" | tee -a "$table"; }

# Run <function> and keep its output. Called on its own, never in a
# condition, so that `set -e` holds inside.
attempt() {
  set +e
  ( set -e; "$@" ) 2>&1 | tee "$work/said"
  rc=${PIPESTATUS[0]}
  set -e
}

mapfile -t runbooks < <(python3 "$here/page.py" runbooks "$page" \
  | sed -n '/^before-you-run-anything$/,/^keys-with-no-rotation$/p' | sed '1d;$d')
[ ${#runbooks[@]} -gt 0 ] || { echo "no runbook was found on the page" >&2; exit 1; }
if [ -n "$only" ] && ! printf '%s\n' "${runbooks[@]}" | grep -qx -- "$only"; then
  printf 'no runbook `%s`. The page has:\n' "$only" >&2
  printf '  %s\n' "${runbooks[@]}" >&2
  exit 2
fi

docker image inspect "$ORDO_IMAGE" > /dev/null 2>&1 || {
  [ "$ORDO_IMAGE" = ordo:dev ] || docker pull "$ORDO_IMAGE"
  [ "$ORDO_IMAGE" != ordo:dev ] || docker build -f "$repo/docker/Dockerfile" -t ordo:dev "$repo"
}
# The `ordo` tool of the image under test, and a browser that opens what
# `ordo login` asks it to, and approves as $PERSON.
made=$(docker create "$ORDO_IMAGE")
docker cp -q "$made:/usr/local/bin/ordo" "$work/bin/ordo"
docker rm "$made" > /dev/null
cat > "$work/bin/xdg-open" <<SH
#!/bin/sh
exec python3 '$here/browser.py' approve "$work/people/\$PERSON" "\$1" >> '$work/browser.log' 2>&1
SH
chmod +x "$work/bin/xdg-open"
export PATH=$work/bin:$PATH

say "the stack, on $ORDO_IMAGE"
: > "$work/ledger"
seed=$(openssl rand -hex 32)
public=$(SEED=$seed bash -c "$(python3 "$here/page.py" line "$page" command-log-checkpoint-key 'openssl pkey')")
attempt set_up "$seed" "$public"
if [ "$rc" != 0 ]; then
  failed=1
  echo "FAIL: the stack was not set up"
  [ ! -s "$work/browser.log" ] || redact < "$work/browser.log"
  dc logs --no-color ordo 2>&1 | redact | tail -60
  exit 1
fi

be ana
for id in "${runbooks[@]}"; do
  [ -z "$only" ] || [ "$id" = "$only" ] || continue
  if why=$(not_yet "$id"); then
    row SKIPPED "$id" "$why"
    continue
  fi
  say "$id"
  if ! declare -F "rehearse_${id//-/_}" > /dev/null; then
    failed=1
    row FAIL "$id" "the page has this runbook and rotate.sh has no rehearsal for it"
    continue
  fi
  : > "$work/ledger"
  begun=$(date +%s)
  attempt "rehearse_${id//-/_}"
  if [ "$rc" = 0 ]; then
    left=$(python3 "$here/page.py" left "$page" "$id" "$work/ledger" "$(not_run "$id")")
    if [ -n "$left" ]; then
      rc=1
      echo "CHECK: not run: $(head -1 <<<"$left")" | tee "$work/said"
    fi
  fi
  if [ "$rc" = 0 ]; then
    row PASS "$id" "$(($(date +%s) - begun)) s"
  else
    failed=1
    why=$(grep '^CHECK: ' "$work/said" | tail -1 | cut -c8- || true)
    row FAIL "$id" "${why:-stopped on an error of the rehearsal itself: see its output}"
  fi
done

say "the runbooks of docs/howto-rotating-credentials.md"
cat "$table"
if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then
  { echo '### Rotation runbooks'; echo '```'; cat "$table"; echo '```'; } >> "$GITHUB_STEP_SUMMARY"
fi
exit "$failed"
