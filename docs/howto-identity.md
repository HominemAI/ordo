# How to run the identity service

For the deployment owner. The identity service holds the people and
machines that run a deployment: who may sign in to the console, deploy,
and invite others. It signs short tokens that the deployment's door and
the console check with its public key. The design is
`plan-identity-service.md`; the console's side is
[`howto-console.md`](howto-console.md); every setting is in
[`settings.md`](settings.md).

Starting from nothing? [`first-deployment.md`](first-deployment.md) takes
you to a signed-in console first. This page is the reference after that.

Words used here:

- A **deployment person** runs the deployment. Every one is an `admin`
  for now. Their id looks like `p_…`.
- A **machine key** lets software, such as CI, do the same with nobody
  present. Its id looks like `m_…`.
- Your app's own users and tenants are a different realm. Nothing here
  changes how they sign in.

## 1. Where it runs

The one image runs it beside the console and the deployment, as unix user
65531, on port 8082 inside the container. Browsers reach it one of 2 ways:

| `ORDO_SUPERVISOR_IDENTITY_ADDRESS` | Address | You publish |
|---|---|---|
| `console-path` (the default) | the console's own origin, under `/identity`, for example `https://console.example.com/identity` | nothing new: the console passes `/identity` through |
| `own-port` | the console's origin with port 8082, for example `https://console.example.com:8082` | port 8082, through your TLS proxy |

Setting `ORDO_IDENTITY_ORIGIN` yourself also gives it its own address.
Its host must follow the rule in section 9.

The door and the console reach it inside the container at
`http://127.0.0.1:8082`. The supervisor sets that for them as
`ORDO_IDENTITY_URL`.

## 2. Give it a database

The service never makes a database on its own. Choose one of 2 ways
(owner, 2026-10-30):

1. **A database you name.** Set `ORDO_IDENTITY_DATABASE_URL_FILE` to a
   file holding its URL. `docker/compose.one.yml` does this: its
   `identity-db-setup` service makes the role `identity` and the database
   `ordo_identity` on the console's Postgres cluster, and
   `scripts/make-secrets.sh one` writes `identity-database-url`.
2. **The opt-in.** Set `ORDO_IDENTITY_SHARE_CONSOLE_DB_SERVER=true`. At
   first start the service makes `ordo_identity` on the console's Postgres
   server, with the console's role, and uses it. The boot log says
   ``made database `ordo_identity` beside the console's``. The console's
   role must be allowed to create a database; if it is not, the boot
   refuses and names `ORDO_IDENTITY_DATABASE_URL`.

Either way, the service refuses a URL that names the console's database or
the deployment's.

### With neither

Deployment people sign in here and nowhere else, so the one image refuses
to boot without this service. The refusal names both settings: set
`ORDO_IDENTITY_DATABASE_URL` (or `ORDO_IDENTITY_DATABASE_URL_FILE`), or
`ORDO_IDENTITY_SHARE_CONSOLE_DB_SERVER=true`, and restart.

Run outside the one image:

- The console refuses to boot until `ORDO_IDENTITY_URL` names a running
  service. An image whose `ORDO_IDENTITY_URL` names a service run elsewhere
  starts too.
- A deployment (`ordo-host`) on its own starts and serves its app. Its door
  refuses deployment people.

## 3. The first admin

On a new deployment with nobody in it, the service makes one invite link
at first start, once.

- It is in the log: `docker compose -f docker/compose.one.yml logs ordo |
  grep -i invite`.
- It is also in the file `first-invite` in the service's data folder
  (`/var/lib/ordo-identity`).
- It works once, within `ORDO_IDENTITY_INVITE_DAYS` (7 by default).

Open it, give your name, make a passkey, and save the 10 recovery codes it
shows. You are the first admin.

On Ordo Cloud the first admin comes from the provisioning service, through
`ORDO_IDENTITY_PROVISIONER_KEY`, which becomes the machine key
`provisioner` at first boot.

## 4. Invite people

Each invite is a single-use link for one new admin.

- In the console: **Deployment people**, "Invite an admin". It asks for
  your reauth, then shows the link once.
- From a terminal: `ordo people invite --label "Sam"`.
- On the host, with no sign-in at all: section 8.

Send the link to the person. They open it, make a passkey, and save their
own recovery codes. A link lives `ORDO_IDENTITY_INVITE_DAYS` days and can
be revoked from the same screen while it is open.

Add a second admin early, so one lost passkey never locks the deployment.

## 5. End someone's access

- In the console: **Deployment people**, "End access", type to confirm,
  and touch your passkey.
- From a terminal: `ordo people end p_…` (ids from `ordo people list`).

What happens:

- New sign-ins and renewals are refused at once. Their sessions end, their
  recovery codes stop working, and invites they made and nobody used are
  revoked.
- A token they already hold works until it expires: at most
  `ORDO_IDENTITY_TOKEN_SECS` (600 seconds by default). The door and the
  console do not ask the service on each call.
- The last admin cannot be ended. The refusal names the host commands of
  section 8.

## 6. Machine keys

A machine key signs CI in, to deploy with nobody present.

1. Make one: in the console, **Deployment people**, "Machine keys", or
   `ordo people machine-key add --name ci-main`. The secret,
   `ordo-mk-v1:…`, is shown once. A key your CI made itself can be
   registered instead with `--public-key <base64url>`.
2. In CI, set `ORDO_MACHINE_KEY` (or `ORDO_MACHINE_KEY_FILE`) to the
   secret and `ORDO_IDENTITY_URL` to the service's public address. `ordo
   apply` then signs in by itself.
3. List them with `ordo people machine-key list`. End one with `ordo
   people machine-key end m_…`. New sign-ins are refused at once; its
   tokens die within the token life.

A machine key is never asked for a reauth. It belongs to the
deployment, so it outlives the person who made it. Every act is recorded
under its id and name.

**Grants** (owner, 2026-11-05) say what a key may do. They are set when the
key is made, with `--grants`, and carried on its token:

| Grant | Lets the key | Default |
|---|---|---|
| `deployment` | call the platform ops in the deployment's own space: deploy, activate, quotas and the rest | on |
| `import` | run `std.space.import` into a tenant, from a bundle staged under that tenant's directory | off |

A key made without `--grants` holds `deployment`, as every key did before
grants. `--grants import` makes a key that only imports.

**A minting grant** (`--mints`) lets a key make keys itself, for the
developer's own system that hands keys out. It names the grants those keys
may carry, apart from what the minting key holds: a key with
`--grants "" --mints import` holds nothing itself and makes keys that
import. It is off by default. Only a person gives one, so a key a machine
made never mints. The one exception is the provisioner key made at first
boot from `ORDO_IDENTITY_PROVISIONER_KEY`: it mints `deployment` keys for CI. A key asked for more than its minting grant is refused
with `mint_refused`, naming the grant. The list shows who made each key.

The grants hold at the identity service too. A machine key needs
`deployment` to make an invite, revoke one, end a person or end a key.
A key without it is refused with `grant_needed`, naming the grant.

### Name an app's first owner

Some apps keep their data in the deployment's own space (`ORDO_SPACE`), such
as a shop with one tenant. That space needs an owner from among the app's
users. A deployment person or a machine key with the `deployment` grant
admits one:

1. The user signs up in the app. Their account id is `usr_...`.
2. Call the op with a token from the identity service:

   ```
   POST /op/std.space.admit
   Authorization: Bearer <token>
   X-Ordo-Space: <the deployment's own space>
   {"principal": "usr_...", "role": "owner"}
   ```

- No restart. A person who is already a member answers `duplicate`.
- The owner holds the app's data there and that space's own settings: its
  members, admission and shares. They hold none of the deployment's own ops.
- `examples/e2e-common/deployment-owner.mjs` does this with a machine key.
  `examples/shopfront/dev/serve.sh` shows it in use.
- An owner of a tenant of their own is named when it is made:
  `std.space.create {owner}`.

## 7. The command line

The `ordo` tool signs in through your browser.

```
ordo login https://console.example.com/identity
```

- It opens the browser at the service's page. You approve with your
  passkey, and the browser hands the session back to `ordo` on this
  computer.
- `--no-browser` prints the link instead, for a browser on another
  screen.
- With `ORDO_IDENTITY_URL` set to the same address, `ordo login` needs no
  argument.
- On `localhost` plain `http://` is allowed. Elsewhere it is refused
  unless `ORDO_IDENTITY_PLAIN_HTTP=on`.

The session is kept in `sessions.json` in your Ordo config folder (or
`ORDO_CONFIG_DIR`), mode 0600. It lasts `ORDO_IDENTITY_SESSION_IDLE_HOURS`
unused (168, 7 days) and `ORDO_IDENTITY_SESSION_MAX_HOURS` at most (720,
30 days).

A token lasts 10 minutes. `ordo` takes a new one from the session when the
stored one is about to end, or when a call refuses it because its key was
retired (`rotate-keys --now`). It then sends that call once more, and you
stay signed in. The refused call ran nothing. A call the door refuses with
`access_denied` also asks the identity service for a new token once, and
is sent again only if another key signed it. If the session has ended,
the refusal says to run `ordo login`.

| Command | What it does |
|---|---|
| `ordo login [<url>]` | signs this computer in |
| `ordo login --touch` | a reauth for writes, on the session you hold |
| `ordo whoami [<url>]` | who the next command acts as, from which credential, and until when |
| `ordo logout [<url>]` | ends the session at the service and deletes it here |
| `ordo people list` | everyone, and whose access has ended |
| `ordo people invite [--label <text>]` | a sign-up link for a new admin |
| `ordo people end <p_id>` | ends a person's access now |
| `ordo people machine-key add --name <name> [--public-key <base64url>] [--grants <list>] [--mints <list>]` | a key for CI; its secret is shown once. `--grants`: `deployment` (default), `import`. `--mints`: what the keys it makes may carry, none by default |
| `ordo people machine-key list` | every machine key |
| `ordo people machine-key end <m_id>` | ends a machine key now |

Every `ordo people` command takes `--identity <url>`.

Changes need a reauth in the last 5 minutes. At a terminal, `ordo`
runs the reauth by itself and sends the call again. In a script, the
refusal says to run `ordo login --touch`.

Which credential a command uses, first match wins:

1. `--token` or `ORDO_TOKEN`.
2. `ORDO_MACHINE_KEY` or `ORDO_MACHINE_KEY_FILE`, with `ORDO_IDENTITY_URL`.
3. The session from `ordo login`.

So `ordo apply ./notes --host https://door.example.com --space system`
works with no token once you have signed in.

## 8. Break-glass and recovery

To rotate a key or end access after a breach, see [Rotating credentials](howto-rotating-credentials.md).

### One lost passkey

Sign in on the service's page with "Lost your passkey? Use a recovery
code". A code works once. It lets you do one thing: make a new passkey on
this device. Then your old passkeys stop working and you get 10 new codes.

Make new codes any time on your account page (`<address>/account`),
"Make new recovery codes".

### Every admin locked out, or the page unreachable

Two host commands run inside the container. Neither adds power: whoever
can run them already holds the host. Each is written to the audit log
with the unix user and the time.

| Command | What it does |
|---|---|
| `ordo-identity-service invite [--label <text>]` | a new admin's invite link, valid `ORDO_IDENTITY_INVITE_DAYS` days. This is the recovery when every passkey is lost |
| `ordo-identity-service break-glass-token [--minutes <1..60>]` | one admin token, 15 minutes by default, for `ordo --token` when the page cannot be reached |

One more: `ordo-identity-service audit verify` checks the audit chain.

### Replace the signing key

The service signs every token with one key. It makes a new one every
`ORDO_IDENTITY_KEY_ROTATE_DAYS` days by itself. Two host commands do it
when you choose. Nothing needs a restart, and nobody has to sign in again:
sessions stay, and the next token each one gets has the new key.

| When | Command | What it does |
|---|---|---|
| A routine change | `ordo-identity-service rotate-keys` | The new key is published at once and signs 1 hour later. The old one is accepted until a day after its last token expires |
| A breach: someone may have the key | `ordo-identity-service rotate-keys --now` | The new key signs at once. Every other key is retired at once |

In the one image, use the full command of the next part, with
`rotate-keys --now` in place of `invite --label "recovery"`.

How long `--now` takes to reach everything:

- **Every running replica of the service: a second or 2.** The command
  notifies each replica through the database. One that missed the notice
  has them within 60 s: it reads the keys again every
  `ORDO_IDENTITY_KEY_REREAD_SECS` (30 s), and a slow read may take as long
  again before it is given up.
- **A replica that cannot read the keys: 90 s at most.** When its last good
  read is older than `ORDO_IDENTITY_KEY_MAX_AGE_SECS`, it stops signing and
  publishing. Its key set, its new tokens and `/health/ready` answer 503 and
  name the setting, until it reads the keys again. 0 turns this off: a
  replica cut off from its database then goes on with the retired keys, and
  the command prints no time.
- **Every door and console: up to 15 s more.** They ask every 10 s whether
  the key set changed (`ORDO_IDENTITY_KEY_CHECK_SECS` on the door,
  `ORDO_CONSOLE_IDENTITY_KEY_CHECK_SECS` on the console), and a call may take
  5 s. Until then they accept a token of the old key.
- **So with the defaults, a retired key is refused everywhere after about
  17 s, and after 105 s at the latest** if a replica is cut off from its
  database. The command prints these sums from its own settings, so give
  every replica and the command the same ones.

**Route the service on `/health/ready`.** Those times hold only if each door
and console reaches a replica that can read its database. So whatever stands
before 2 or more replicas must ask each one `GET /health/ready`, and send
nothing to one that answers 503. With sticky sessions and no such check, a door
kept on a replica that is cut off gets 503 at every check, and goes on
accepting a retired key with no limit.

**To see a door that is cut off**, look at `identity_keys` on its
`/health/deep`: `age_secs` is how long ago the service last confirmed the keys,
and `last_error` the class of the last failure. Past 60 s
(`ORDO_IDENTITY_KEY_AGE_WARN_SECS`) `warnings` says so; `status` stays as it
was. A door that has not reached the service since it started has no age:
`stored_copy_from` is when the copy it uses was written. Each replica of the
door answers for itself. The console shows its own keys on its Health screen
(`ORDO_CONSOLE_IDENTITY_KEY_AGE_WARN_SECS`). Neither leaves traffic for it:
they serve on with the keys they hold.

What the checks cost: 6 small calls a minute from each door and console. The
service answers 304 with no body and no query while nothing changed, so 100
doors are 10 calls a second. Each check comes up to a tenth of the period
early, at random, so that doors do not all ask at once. Each call opens its own
connection, with a TLS handshake where `ORDO_IDENTITY_URL` is `https://`.

A replica that is behind cannot take a door back to a retired key. Each answer
counts the changes the keys had (the header `ordo-key-set`). A door that gets a
lower count than it holds keeps its set and asks again after a moment (50 ms,
then twice as long each time), or after the `Retry-After` of a busy service,
within the 5 s. A sign-in that names an unknown key waits 250 ms between tries
at most, all together, and leaves a longer wait to the next check.

After you restore the service's database from a backup, the count may be lower
for good. A door takes the restored keys once the service
read them more than 60 s after the set the door holds
(`ORDO_IDENTITY_KEY_RESTORED_SECS` on the door,
`ORDO_CONSOLE_IDENTITY_KEY_RESTORED_SECS` on the console). With the defaults
that is 105 s after the restore at most: those 60, the 30 between two reads of
the service (`ORDO_IDENTITY_KEY_REREAD_SECS`), and the door's 15.

What adds to those times:

- **A door or a console from an older release.** It reads the key set every
  600 s and does not check between.
- **A replica of the service from an older release** sends no count, so while
  one runs beside newer ones a door may go back to its older set until the
  next check.
- **A proxy in front of the service** adds nothing while it obeys
  `Cache-Control`. One that strips `ETag` only makes each check read the
  whole set, under 2 KiB, and the door's log says so once. The key set is served with `no-cache`: a proxy may keep it
  and must ask the service before each use. Do not override that for
  `/.well-known/jwks.json`.
- **A door or a console that gets no key set** (the service is down, or
  answers 503) keeps the one it holds until a call works. It tries again at
  each check, and its log says when that began and ended.

**An app that signs people in through this service** decides for itself how
long it keeps the key set. `no-cache` tells its OIDC library to ask before
each use. One that obeys calls the service about once per sign-in and refuses
a retired key at once. One that keeps the set for a time of its own accepts
the key for that long. An Ordo app keeps it for 300 s, its shortest. To close
it sooner, restart the app.

With 2 or more replicas, the scheduled change makes 1 new key, and every
replica publishes it. Each replica holds 1 database connection beside its
pool to hear the notice. Behind a connection pooler that does not pass
`LISTEN` on, the periodic read does the work, within the same 60 s.

### Run a host command in the one image

In the one image the service's settings are filled in by the supervisor,
so a host command needs them given again. Run it as the service's unix
user, with its own copy of the database URL, and the same address and
relying party the running service has (its boot log prints each value it
filled). For the compose file on `localhost`:

```
docker compose -f docker/compose.one.yml exec -u 65531 \
  -e ORDO_IDENTITY_ORIGIN=http://localhost:8081 \
  -e ORDO_IDENTITY_BASE_PATH=/identity \
  -e ORDO_IDENTITY_RP_ID=localhost \
  -e ORDO_IDENTITY_DATABASE_URL_FILE=/run/ordo/identity/ORDO_IDENTITY_DATABASE_URL \
  ordo ordo-identity-service invite --label "recovery"
```

Behind a proxy, use your HTTPS console origin and its host instead. With
the opt-in of section 2, replace the database URL line with these 2, so the
command finds the database beside the console's:

```
  -e ORDO_IDENTITY_SHARE_CONSOLE_DB_SERVER=true \
  -e ORDO_CONSOLE_DATABASE_URL_FILE=/run/ordo/identity/ORDO_CONSOLE_DATABASE_URL \
```

Open the link it prints and make a passkey.

## 9. Keep the relying party the same

A passkey belongs to one relying party id (RP ID): a host name. A browser
offers it only on a page whose host is that id or under it. The ports do
not matter.

The service takes the console's RP ID: `ORDO_CONSOLE_RP_ID`, or the host
of `ORDO_CONSOLE_ORIGIN`. So that every passkey keeps working:

- Keep `ORDO_CONSOLE_ORIGIN` exactly as it was, and `ORDO_CONSOLE_RP_ID`
  too if you set it. Changing the host strands every passkey made under
  the old one.
- If the service gets its own address, its host must be the RP ID or a
  host under it. Under `console.example.com`,
  `https://console.example.com:8082` and `https://id.console.example.com`
  work; `https://id.example.com` does not, and the boot refuses it, naming
  both settings.
- On `localhost` the RP ID is `localhost` for every port, so the compose
  file's `http://localhost:8081` needs nothing more.

To move to another host on purpose, set `ORDO_IDENTITY_RP_ID` to it and
send every person a new invite. That is the one path that loses the old
passkeys, and the boot refusal says so.

## 10. Deploy the first program

On a new deployment:

1. Make the first admin on the server (section 3).
2. `ordo login https://console.example.com/identity` (section 7).
3. `ordo apply ./notes --host https://door.example.com --space system`.

CI uses a machine key instead of `ordo login` (section 6).

## 11. Back up

Back up together:

1. **Its database**, `ordo_identity`. In the compose file it is on the
   console's cluster, so the `console-db` volume or a `pg_dumpall` of that
   cluster holds it.
2. **Its data folder**, `ORDO_IDENTITY_DATA_DIR` (`/var/lib/ordo-identity`).
   It holds `identity.key` (`ORDO_IDENTITY_KEY_FILE`), the key its signing
   keys are sealed with, and `first-invite`.

Mount the data folder as a persistent named volume.
`docker/compose.one.yml` mounts `identity-data` there.

Without `identity.key` the database's signing keys cannot be opened. A
new key file opens none of them, so restore the one backed up with the
database. A database copy alone yields no private key, and the key file
alone opens nothing, so store them apart.

The deployment's own data and the console's are backed up as
`first-deployment.md` step 8 and `howto-custody.md` say.

## 12. When the server will not start

`ordo apply ./notes --as <you> --direct` applies a program straight to the
database. It is break-glass only, for when no server will boot. Each use is
recorded and reaches the security log at the next boot
(`deploying.md`, section 7).

## 13. Its settings

The ones a deployment owner sets most. Each refuses a bad value at boot,
naming the setting.

| Setting | Default | What it does |
|---|---|---|
| `ORDO_IDENTITY_DATABASE_URL_FILE` | none | A file with its database URL (section 2). `ORDO_IDENTITY_DATABASE_URL` holds the URL itself |
| `ORDO_IDENTITY_SHARE_CONSOLE_DB_SERVER` | `false` | `true` makes `ordo_identity` on the console's server (section 2) |
| `ORDO_SUPERVISOR_IDENTITY_ADDRESS` | `console-path` | Where browsers reach it (section 1) |
| `ORDO_IDENTITY_ORIGIN` | filled by the supervisor | Its public origin. Set it to give the service its own address |
| `ORDO_IDENTITY_BASE_PATH` | `/identity` in `console-path` mode | The path it is served under |
| `ORDO_IDENTITY_RP_ID` | the console's RP ID | The passkeys' relying party (section 9) |
| `ORDO_IDENTITY_DATA_DIR` | `/var/lib/ordo-identity` | Its volume |
| `ORDO_IDENTITY_KEY_FILE` | `identity.key` in the data folder | The sealing key; made at first boot |
| `ORDO_IDENTITY_INVITE_DAYS` | 7 | Invite life, 1 to 30 |
| `ORDO_IDENTITY_TOKEN_SECS` | 600 | Token life, 60 to 3600; how soon ending access takes effect |
| `ORDO_IDENTITY_SESSION_IDLE_HOURS` | 168 | A session ends after this long unused, 1 to 720 |
| `ORDO_IDENTITY_SESSION_MAX_HOURS` | 720 | A session's absolute end, 1 to 2160, never below the idle value |
| `ORDO_IDENTITY_KEY_ROTATE_DAYS` | 90 | Signing key rotation, 0 to 365; 0 turns it off |
| `ORDO_IDENTITY_KEY_REREAD_SECS` | 30 | How often each replica reads the signing keys again, 1 to 300; how soon one that missed the notice of a rotation follows (section 8) |
| `ORDO_IDENTITY_KEY_MAX_AGE_SECS` | 3 times the one above, at least 10 | How old a replica's last good read of the signing keys may be before it stops signing and publishing. At least twice the one above, up to 3600; 0 is no limit (section 8) |
| `ORDO_IDENTITY_GUESSES_PER_ADDRESS` | 30 | Tries per minute of one kind of code from one address |
| `ORDO_IDENTITY_GUESSES_SHARED` | 600 | Tries per minute of one kind from everyone together |
| `ORDO_IDENTITY_SIGN_UPS_PER_ADDRESS` | 10 | Open sign-up calls per minute from one address; 2 per new account |
| `ORDO_IDENTITY_PROVISIONER_KEY` | none | The provisioning service's Ed25519 public key (Ordo Cloud) |
| `ORDO_PROXY_HEADER`, `ORDO_PROXY_TRUSTED` | none | Read the visitor's address from a trusted proxy, as the door does |

The supervisor also fills `ORDO_IDENTITY_CLIENT_ORIGINS` (the console's
origin) when you leave it unset. A value you set always wins, and the boot
log names each value it filled.

## 14. One service for many deployments

One identity service can serve several deployments, so a person signs in
once for all of them. Hominem runs one at `https://auth.hominem.ai`.
Human Agent Link (`hal`) and the `ordo` test instance sign in there.

How it works:

- The service has its own handle, `ORDO_IDENTITY_DEPLOYMENT`, called its
  home. Its people are accounts: one passkey and one session each.
- Each other deployment is registered with a handle, its console's
  origin, and the addresses sign-in may send a browser back to.
- A person gets a deployment's token only while they are its member. The
  token names the deployment in `aud`, so `hal`'s door refuses a token
  for `ordo`.
- A deployment's console sees and invites its own members only. Machine
  keys, the audit log and the list of deployments stay with the home.

### Run the service on its own

Run the `ordo-identity-service` binary from the image as its own
container, with no supervisor. It needs:

| Setting | Example |
|---|---|
| `ORDO_IDENTITY_DATABASE_URL_FILE` | a file holding `postgres://ordo_identity@db:5432/ordo_identity` |
| `ORDO_IDENTITY_ORIGIN` | `https://auth.hominem.ai` |
| `ORDO_IDENTITY_RP_ID` | `hominem.ai`, so consoles under it can run reauth in their own page |
| `ORDO_IDENTITY_LISTEN` | `0.0.0.0:8082` |
| `ORDO_IDENTITY_DATA_DIR` | `/var/lib/ordo-identity`, a persistent volume |
| `ORDO_IDENTITY_DEPLOYMENT` | `hominem`, its home handle |

`ORDO_IDENTITY_CLIENT_ORIGINS` is optional: the home's own clients, if
any. Put a TLS proxy in front and send `auth.hominem.ai` to port 8082.
If the proxy names the visitor in a header, set `ORDO_PROXY_HEADER` and
`ORDO_PROXY_TRUSTED`. The first start prints the first admin's invite, as
in section 3.

### Register a deployment

On the service's host, once per deployment:

```
ordo-identity-service deployment add hal --origin https://hal.hominem.ai
ordo-identity-service people
ordo-identity-service member add hal p_…
```

`member add` puts a person on the deployment's sign-in list. It does not
let the deployment call another deployment for them. That needs the
person's own sign-in to the deployment, once per membership. Until then
the identity service refuses such a call with `invalid_grant`, and the
audit log says "never signed in to the grantee on this membership". The
fix is for the person to sign in to the deployment.

`--origin` is the console's origin; give it again for each console page
that asks for tokens. A client origin is trusted: its page may call the
service with the person's session cookie, and may run the reauth. List
consoles only, never an app's page. `--return <url>` limits where sign-in
sends the browser back to; by default it is anywhere under each origin. A
return URL may sit on any origin and makes that origin no caller. A
running service picks up the change within a minute.

The same over HTTP, with a token of the home (a fresh reauth) or the
provisioner's machine key:

```
POST /deployments  {"handle": "hal", "clientOrigins": ["https://hal.hominem.ai"]}
POST /deployments/hal/members  {"person": "p_…"}
```

New people for one deployment: `ordo-identity-service invite --deployment
hal`, or Invite in that deployment's console. They become members of
`hal` only.

To change a deployment's client origins or return URLs, keep its
members:

```
ordo-identity-service deployment set hal --origin https://hal.hominem.ai
ordo-identity-service deployment set notes --no-origins
ordo-identity-service deployment set notes --return https://api.notes.example.com/auth/callback/accounts
```

Each flag given replaces that list; a list not given stays.
`--no-origins` leaves none. Over HTTP: `POST
/deployments/hal/addresses {"clientOrigins": [..], "returnUrls": [..]}`,
either key alone. A running service reads it at once.

`deployment end hal` ends the deployment and every membership with it. A
running service stops new tokens within a minute; tokens already issued
work until they expire.

### Point a deployment at it

On the deployment's container, set:

| Setting | Value |
|---|---|
| `ORDO_IDENTITY_URL` | `https://auth.hominem.ai` |
| `ORDO_IDENTITY_ORIGIN` | `https://auth.hominem.ai` |
| `ORDO_IDENTITY_DEPLOYMENT` | `hal`, the handle it was registered with |

Leave the identity database settings unset. When `ORDO_IDENTITY_URL` is
not a loopback address, the supervisor starts no identity service and
passes these 3 to the door and the console. The boot log says so.
`ORDO_SUPERVISOR_IDENTITY_ADDRESS=external` says the same for a service
on a loopback address. The console keeps its own handle,
`ORDO_CONSOLE_DEPLOYMENT`, which may differ.

Reauth runs in the console's page. That works only when the console's
host is under the service's `ORDO_IDENTITY_RP_ID`. A console on another
domain signs in, but cannot reauth yet.

Moving a deployment that ran its own service to a shared one is a new
relying party: each person signs up again by invite.

### Open sign-up for an app

Each registered deployment has a sign-up mode. `invite` is the default:
people come in by invite or `member add`. `open` lets anyone make an
account with a passkey and join it, with no invite. An app such as the
example notes app uses this. Invites still work beside it.

Set it when you register, or change it later:

```
ordo-identity-service deployment add notes --return https://notes.example.com/ --sign-up open
ordo-identity-service deployment sign-up notes invite
```

Over HTTP, with the same token as registering:

```
POST /deployments  {"handle": "notes", "returnUrls": ["https://notes.example.com/"], "signUp": "open"}
POST /deployments/notes/sign-up  {"signUp": "open"}
```

`deployment list` and `GET /deployments` show each mode. A change counts
at once. The service's own deployment always takes people by invite.

Send people to the service's page:

```
https://auth.example.com/sign-up?deployment=notes&return=https://notes.example.com/
```

`return` must be one of the deployment's return URLs, as for sign-in.
A new person types a name, makes a passkey and saves 10 recovery codes.
A person already signed in joins with the account they hold, so one
passkey joins several apps. Then the browser goes back to `return`.

What an open member holds:

- An account, with no access to the service's own deployment.
- A membership of that deployment, shown as role `member`.
- No token for the deployment. Its tokens are admin tokens, so `POST
  /token` answers `app_member_only`. `member add`, or an invite, makes
  them an admin.

An open member signs in to the app itself through the service, as the
next section sets up.

Each sign-up and join is in the audit log (`sign-up.open`,
`sign-up.joined`). Sign-up calls are limited per address by
`ORDO_IDENTITY_SIGN_UPS_PER_ADDRESS`. A deployment in `invite` mode
answers `invite_only`.

### Connect an app to the identity service

The service is an OIDC provider. An Ordo app signs its users in through
it with Ordo's own OIDC client, under one connection name. Each person
has one subject, their id at the service, in every app that connects. So
two apps that read each other through `peer` see one person as one
person, whatever each calls the connection.

At the service, register the app by its callback,
`<ORDO_PUBLIC_URL>/auth/callback/<name>`, with no `--origin`. Its handle
is the app's client id:

```
ordo-identity-service deployment add notes \
  --return https://api.notes.example.com/auth/callback/accounts \
  --sign-up open
```

The app sends that address as `redirect_uri`, and the service takes it
only when it is exactly a return URL: the same scheme, host, port and
path, with no query. Do not list the app's pages with `--origin`. A client
origin may spend the person's session cookie at the service, which only a
console should.

`--sign-up open` lets anyone make an account from the app's sign-in. With
`invite`, only members sign in.

An app registered before this change listed its pages with `--origin`.
`deployment list` warns about each such origin, and so does the service's
boot log. Drop them, keeping the callback:

```
ordo-identity-service deployment set notes --no-origins
```

On the app, 4 settings, with `accounts` as the connection name:

```
ORDO_AUTH_METHODS=accounts
ORDO_AUTH_ACCOUNTS_KIND=oidc
ORDO_AUTH_ACCOUNTS_ISSUER=https://auth.example.com
ORDO_AUTH_ACCOUNTS_CLIENT_ID=notes
ORDO_AUTH_ACCOUNTS_CLIENT_AUTH=none
```

Add `accounts` to `ORDO_AUTH_METHODS` beside any other methods.
`ORDO_AUTH_RETURN_URLS` is required, as for every outside provider. The
issuer is where the service is served: its `ORDO_IDENTITY_ORIGIN`, plus
its `ORDO_IDENTITY_BASE_PATH` when it has one. `deployment add` prints it.
There is no client secret: the service takes public clients, and PKCE
proves each exchange. `ORDO_AUTH_ACCOUNTS_ALGS=EdDSA` is optional; the
service signs with nothing else.

When the service sits under a base path, such as `/identity` on the
console's origin, the issuer is
`https://console.example.com/identity`. Discovery is at
`<issuer>/.well-known/openid-configuration`, so the app needs no pinned
endpoints. Deployment tokens keep the origin alone as their `iss`, so
doors and consoles change nothing. An app set up before this change with
the origin as its issuer and 3 pinned endpoints must set its issuer to
the one with the path, and may drop the pinned endpoints. Its sign-ins
then refuse the old issuer, and the app's boot refuses a changed issuer
under the same connection name, so give the connection a new name or
start its people again.

What a sign-in does:

1. The app sends the browser to the service's `/oidc/authorize`.
2. A person not signed in there goes to the service's sign-in page. For
   an open app, the page links to making an account.
3. A member gets a code that works once, for 60 seconds. A person signed
   in who is not a member joins an open app on the sign-up page, or is
   sent back with `access_denied` from an invite-only one.
4. The app's server exchanges the code with its PKCE verifier for an ID
   token. It holds `sub`, the person's name (`profile` scope), `nonce`,
   `auth_time` and the times. Ending a membership stops new ID tokens at
   once.
5. The app links the person as `oidc:accounts:<sub>`.

An unknown client id, or a callback the app is not registered for, shows
a refusal on the service's page and never sends the browser on. Each
exchange is in the audit log (`oidc.token`). A browser session gets at
most `ORDO_IDENTITY_AUTHORIZE_PER_SESSION` codes a minute, 20 by default;
past it the app is sent `temporarily_unavailable`. Spent and expired
codes are deleted each minute. An ID token is not a deployment token: the
door, the console and the service's admin routes refuse it.

### Let one deployment call another

One Ordo deployment, the grantee, may call another's door, the granter
(`plan-federation-grants.md`). The service says who is calling. The
granter's own grant decides what they may do. A program that is not an
Ordo deployment can call the same way (next section).

The grantee proves itself with its **grantee key**. It is Ed25519,
derived from the grantee's master key and its handle, so nobody makes
or stores a private key. Register only its public half, 43 base64url
characters:

```
ordo-identity-service deployment grantee-key notes <public key>
```

Or give it at registration, `deployment add notes ... --grantee-key
<public key>`, or `"granteeKey"` in `POST /deployments`. Registering a
deployment again keeps the key it held. An admin of the deployment may set
its first key with the deployment token they hold, `POST
/deployments/notes/grantee-key` with `{"granteeKey": "<public key>"}`,
while the service holds none. That token never replaces or removes a key
(`consumer_key_held`; the code keeps the earlier word). An admin of the
service's own deployment does both: setting a new key replaces it,
`--none`, or `null`, removes it, and the deployment can then call no one.
`deployment list` shows which have one.

"Consumer" was the earlier word for grantee (renamed 2026-12-12). The
earlier names still work, so a deployment on an older release keeps
registering and rotating its key: the command `deployment consumer-key`,
the flag `--consumer-key`, the path `/deployments/<handle>/consumer-key`,
the field and claim `consumerKey`, and the setting
`ORDO_IDENTITY_CONSUMER_KEY_OVERLAP_SECS`. Answers carry each key under
both names.

A deployment rotates its key with no token: `POST
/deployments/notes/grantee-key` with `{"rotation": "<statement>"}`. The
statement is an EdDSA JWT, header `typ` `ordo-key-rotation+jwt`, with `iss`
and `sub` the handle, `aud` the issuer, a `jti` used once, an `exp` at most
`ORDO_IDENTITY_CLIENT_ASSERTION_SECS` away, the new public key in
`granteeKey` and optionally `overlapSecs`. It is signed with the key
registered now; the key a rotation replaced is refused
(`key_rotation_refused`). A deployment running Ordo does all this with
`ordo apply` and `ordo peers rotate-key`. A rotation keeps the key it
replaces accepted for an overlap,
`ORDO_IDENTITY_GRANTEE_KEY_OVERLAP_SECS`, 3600 by default. The body may
carry `"overlapSecs": <n>` for a shorter one, 0 for none. The answer names
`previousGranteeKey` and `previousGranteeKeyUntil` while one is kept.
A home admin's reset, by the command line above or by this route with the
service's own token, is the act for a lost or stolen key, so the key it
replaces stops at once. `--overlap-secs <n>` on the command, or
`overlapSecs` in the body, keeps it for a lost one (owner, 2026-11-30).

At `POST /oidc/token`, with a client assertion
(`client_assertion_type=urn:ietf:params:oauth:client-assertion-type:jwt-bearer`,
an EdDSA JWT with `iss` and `sub` the handle, `aud` the token endpoint, a
`jti` used once, and an `exp` at most
`ORDO_IDENTITY_CLIENT_ASSERTION_SECS` away, 120 by default, with the
header `typ` `ordo-client-assertion+jwt`):

- **On behalf of a person.**
  `grant_type=urn:ietf:params:oauth:grant-type:token-exchange`, the
  person's ID token the service issued to the grantee as
  `subject_token`, `subject_token_type=urn:ietf:params:oauth:token-type:id_token`,
  and `audience=<granter handle>`. The token says `sub` the person, `aud`
  `ordo-peer:<granter>`, `act.sub` the grantee.
- **As itself.** `grant_type=client_credentials` and `audience`. The
  token says `sub` the grantee and `kind` `client`. Its `typ`,
  `ordo-client+jwt`, is not a person's.

Both carry `chain`, the deployments the call passed through (the grantee's
`ordo_chain`, the grantee added last). Both carry `from` when the grantee
sends `ordo_space`: the space in the grantee deployment the call is made
from. The grantee's host sends the space it executes the call in; app
code cannot set it. A value that is not a space id is refused with
`bad_request`, naming `ordo_space`. With none sent, the token has no
`from`, and a call as itself reaches no tenant of the granter.

Both live `ORDO_IDENTITY_PEER_TOKEN_SECS`, 300 by default. A token on
behalf of a person never outlives the person's ID token. Each try by a
grantee that proved itself is in the audit log, `oidc.exchange` or
`oidc.client-token`.

| Refusal | Means | Fix |
|---|---|---|
| `invalid_client` | no assertion, or not signed by the registered key, expired, used before, for another endpoint, with another header `typ`, or no key registered | register the key; set `typ` to `ordo-client-assertion+jwt`; sign a fresh assertion for each request |
| `invalid_target` | `audience` is not a live registered deployment, or is the grantee | name the granter by its handle (`deployment list`) |
| `invalid_grant` | the person's token is expired, foreign, not an ID token, issued to another app, or the person left the grantee | sign the person in again |

### Let an external service call an op

An external service is a caller that is not an Ordo deployment and only
calls. A script, a scheduled job or another party's software can call a
deployment's ops this way, as itself. It needs a key of its own and no web
address. It needs
this identity service, and the granter must use the same one.

What it reaches:

- The ops the granter's `grant` block lists, and no other.
- The granter deployment's own space.
- A tenant's space only once an owner of that tenant lets it in (step 5).

No person can sign in to it, and no browser page is trusted for it.

**1. Make a key.** It is an Ed25519 key. The program keeps the private
half. This writes it to `key.pem` and prints the public half, 43
characters:

```
node -e '
const c = require("crypto"), fs = require("fs");
const { privateKey, publicKey } = c.generateKeyPairSync("ed25519");
fs.writeFileSync("key.pem", privateKey.export({ type: "pkcs8", format: "pem" }), { mode: 0o600, flag: "wx" });
console.log(publicKey.export({ format: "jwk" }).x);'
```

**2. Register it**, on the identity service's host:

```
ordo-identity-service deployment add nightly-report --grantee-key <public key>
```

Or over HTTP, with a token of the home (a fresh reauth) or the
provisioner's machine key:

```
curl -s https://auth.example.com/deployments \
  -H "Authorization: Bearer $HOME_TOKEN" -H 'Content-Type: application/json' \
  -d '{"handle": "nightly-report", "granteeKey": "<public key>"}'
```

`deployment list` shows it as `external service`. `GET /deployments` shows empty
`clientOrigins` and `returnUrls`, and its `granteeKey`.

**3. Grant it ops**, in the granter's file, then apply:

```
grant billing as itself {
  std.notes.list
}
```

On the granter, set `ORDO_GRANTEE_BILLING_CLIENT=nightly-report`. The name
in the setting is the grant's, in capitals.

**4. Call.** Save this as `assertion.mjs`. It needs Node and no package:

```js
import { createPrivateKey, randomUUID, sign } from "node:crypto";
import { readFileSync } from "node:fs";

const [handle, endpoint] = process.argv.slice(2);
const key = createPrivateKey(readFileSync("key.pem"));
const part = (v) => Buffer.from(JSON.stringify(v)).toString("base64url");
const now = Math.floor(Date.now() / 1000);
const input = [
  part({ alg: "EdDSA", typ: "ordo-client-assertion+jwt" }),
  part({ iss: handle, sub: handle, aud: endpoint, iat: now, exp: now + 60, jti: randomUUID() }),
].join(".");
console.log(`${input}.${sign(null, Buffer.from(input), key).toString("base64url")}`);
```

Trade the assertion for a token, then call the op. `audience` is the
granter's handle:

```
ENDPOINT=https://auth.example.com/oidc/token
TOKEN=$(curl -s "$ENDPOINT" \
  -d grant_type=client_credentials \
  -d client_assertion_type=urn:ietf:params:oauth:client-assertion-type:jwt-bearer \
  --data-urlencode "client_assertion=$(node assertion.mjs nightly-report "$ENDPOINT")" \
  -d audience=notes | node -p 'JSON.parse(require("fs").readFileSync(0)).access_token')

curl -s https://notes.example.com/op/std.notes.list \
  -H "Authorization: Bearer $TOKEN" -H 'X-Ordo-Space: <space>'
```

`<space>` is the granter deployment's own space, its `ORDO_SPACE`. Every
call names one; without it the door answers `missing_space`.
A read is a `GET`. A write is a `POST` with its parameters as a JSON body.
The token works for `ORDO_IDENTITY_PEER_TOKEN_SECS`, 300 by default. Ask
again with a new assertion; each works once. When the service has a base
path, it is part of the endpoint.

**Using an OAuth library.** Choose `private_key_jwt` with EdDSA, and set
the assertion's header `typ` to `ordo-client-assertion+jwt`. Most
libraries write `JWT`, which is refused as `invalid_client`. The `typ` is
what keeps an assertion apart from a key rotation statement: the program
signs both with one key, and their `iss`, `sub` and `aud` can be the same.

**5. Reach a tenant.** Add `-d ordo_space=main` to the token request. The
value is a name the program picks for where it calls from: letters,
digits, `_` or `-`. An owner of the tenant lets that name in, signed in at
the granter:

```
POST /op/std.space.setGrantee  {"grantee": "nightly-report", "from": "main", "on": true}
```

Then name the tenant's space in the call: `-H 'X-Ordo-Space: <tenant>'`.
The owner turns it off with `"on": false`.

**6. Rotate the key.** Make the new key beside the old one and sign a key
rotation statement with the old one. It is made as the assertion is, with
these 3 differences:

- the header `typ` is `ordo-key-rotation+jwt`;
- `aud` is the service's issuer, `https://auth.example.com`, with its base
  path when it has one;
- it has one more claim, `granteeKey`, the new public half.

```
curl -s https://auth.example.com/deployments/nightly-report/grantee-key \
  -H 'Content-Type: application/json' -d '{"rotation": "<statement>"}'
```

It needs no token. The old key still gets tokens for the overlap,
`ORDO_IDENTITY_GRANTEE_KEY_OVERLAP_SECS`. For a lost or stolen key, an
admin sets a new one, and the old one stops at once:
`ordo-identity-service deployment grantee-key nightly-report <new public key>`.

**7. End it**: `ordo-identity-service deployment end nightly-report`, or
`POST /deployments/nightly-report/end` with a token of the home. It gets
no new token. One it already holds works until it expires.

### Let an API key in to a tenant

A deployment owner can also give an external service an API key, made under
a `grant <name> as itself` block with `std.deployment.issueKey`. It needs no
identity service. It reaches a tenant only once an owner of that tenant lets
it in.

**Let it in**, signed in as an owner of the tenant, in the tenant's space:

```
curl -s https://notes.example.com/op/std.space.setGrantee \
  -H "Authorization: Bearer $OWNER_TOKEN" -H 'X-Ordo-Space: <tenant>' \
  -H 'Content-Type: application/json' \
  -d '{"grantee": "key-billing", "from": "key", "on": true}'
```

- `grantee` is the key's name. The deployment owner tells you it. Never ask
  for the key itself.
- `from` is always the word `key`.

**What it can then do** in your tenant: the ops its grant names, less what the
key was narrowed to. An op that asks a reauth is refused to it unless the
deployment owner set `ORDO_GRANT_KEYS_PASS_REAUTH=on`.

**See who is in**: `GET /op/std.space.grantees`, or the console's Grantees
screen. A manager can read the list too.

**Take it out**: the same call with `"on": false`, or Turn off on the Grantees
screen. It is refused at its next call on the server that took the change, and
on the others at their next access refresh.

The row is for the name. If the deployment owner ends the key and issues
another with the same name, the new one is in as well. Take the row out if you
do not want that.

## What it does not do

- Roles beyond `admin`, and `member` for open sign-up, which holds no
  token.
- Refresh tokens, a userinfo endpoint, or signing out of every app at
  once. An app keeps its own session after sign-in. So a grantee acts
  on behalf of a person only while it holds their ID token, which lives
  `ORDO_IDENTITY_TOKEN_SECS`.
- Sign-in through outside providers for deployment people.
- Sending invite links by mail. You send the link.
- More than one copy of the service.
- Machine keys for a registered deployment. Machine keys belong to the
  service's home.
