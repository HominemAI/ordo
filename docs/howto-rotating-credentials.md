# Rotating credentials

One runbook for each credential Ordo manages. It says what works today.

**The commands are checked against the CLI's source and not yet rehearsed on a running stack.**

- [Before you start](#before-you-start)
- [Start here after a breach](#start-here-after-a-breach)
- [Before you run anything](#before-you-run-anything)
- Sign-in and access: [token key](#token-key), [identity signing key](#identity-service-signing-key), [machine keys and CI](#machine-keys-and-ci), [provisioner key](#provisioner-key), [CLI and console sessions](#cli-and-console-sessions), [page key](#page-key), [API keys](#api-keys), [grantee key](#grantee-key)
- Data: [master key](#master-key), [tenant data keys](#tenant-data-keys), [space master key](#space-master-key)
- Databases and storage: [deployment database password](#deployment-database-password), [console and identity database passwords](#console-and-identity-database-passwords), [tenant database and bucket credentials](#tenant-database-and-bucket-credentials), [file storage key](#file-storage-key)
- Outside services: [app secrets](#app-secrets), [tenant sign-in provider secret](#tenant-sign-in-provider-secret), [deployment sign-in provider secrets](#deployment-sign-in-provider-secrets), [mail, human check and CDN secrets](#mail-human-check-and-cdn-secrets)
- Audit: [command log key](#command-log-checkpoint-key), [security log key](#security-log-key), [attestation webhook secret](#attestation-webhook-secret)
- [Keys with no rotation](#keys-with-no-rotation), [public keys others must update](#public-keys-others-must-update), [not yet covered](#not-yet-covered)

## Before you start

- Tools: `ordo`, `curl`, `xxd` and OpenSSL 3. The `openssl` that comes with macOS is LibreSSL, which is not enough.
- The compose commands assume `scripts/make-secrets.sh one` was run.
- Sign the CLI in. Use your console's address, then `/identity`:

```
export ORDO_IDENTITY_URL=http://localhost:8081/identity
ordo login
export H=http://localhost:8080
```

- Get `$TOKEN` where a command uses it. This prints an admin token for up to 60 minutes, and is written to the audit log:

```
TOKEN=$(docker compose -f docker/compose.one.yml exec -T -u 65531 \
  -e ORDO_IDENTITY_ORIGIN=http://localhost:8081 \
  -e ORDO_IDENTITY_BASE_PATH=/identity \
  -e ORDO_IDENTITY_RP_ID=localhost \
  -e ORDO_IDENTITY_DATABASE_URL_FILE=/run/ordo/identity/ORDO_IDENTITY_DATABASE_URL \
  ordo ordo-identity-service break-glass-token --minutes 60)
```

- Not on `localhost`: use your own addresses. See [howto-identity.md](howto-identity.md#run-a-host-command-in-the-one-image).

## Start here after a breach

1. Find what was exposed in the left column.
2. Run the runbooks in the order given.
3. Fix the way in first, or the new value leaks too.

| What was exposed | Run, in this order |
|---|---|
| A developer's laptop | [CLI and console sessions](#cli-and-console-sessions), then [machine keys](#machine-keys-and-ci) if one was stored there |
| CI variables or CI logs | [Machine keys and CI](#machine-keys-and-ci), then [API keys](#api-keys) and [app secrets](#app-secrets) that CI held |
| An API key | [API keys](#api-keys) |
| An outside service's key (OpenAI, mail, S3 and so on) | Its runbook under outside services or storage |
| The `docker/secrets` folder, or a replica's environment and files | [Deployment database password](#deployment-database-password), [console and identity database passwords](#console-and-identity-database-passwords), [master key](#master-key), [tenant data keys](#tenant-data-keys), [token key](#token-key), [page key](#page-key), then the outside service secrets |
| A copy of the deployment database, without keys | [Deployment database password](#deployment-database-password). Sealed fields need the master key to open. The [attestation webhook secrets](#attestation-webhook-secret) are in plain text there, so rotate those |
| A copy of the database and the master key | Treat sealed data in that copy as read. [Space master key](#space-master-key) explains what you cannot change |
| The identity service's volume or database | [Console and identity database passwords](#console-and-identity-database-passwords), [identity signing key](#identity-service-signing-key), [CLI and console sessions](#cli-and-console-sessions), [machine keys](#machine-keys-and-ci) |
| A whole host | Every runbook on this page. Move to a new host first. Read [Keys with no rotation](#keys-with-no-rotation) |

## Before you run anything

- Back up the databases and the key files.
- The commands below use `docker/compose.one.yml`. Run them from the repository root. With another setup, change the same settings your own way.
- "Restart every replica" in that compose file is `docker compose -f docker/compose.one.yml restart ordo`.
- Change a secret file in place, with `sudo tee`, as shown. A file you replace with `mv` is not seen until the container is made again.
- In the one image, change a setting in the console (**Runtime**). After the first boot, an edit to a setting in the compose file is ignored. Secret files are still read.
- A secret that you typed into the console lives there. Change it there. Applying it restarts the deployment.
- Rotating a key and upgrading Ordo are separate jobs. For upgrades, see [deploying.md, "Upgrading"](deploying.md#7b--upgrading-and-what-survives-it).
- `$H` is your deployment's public address. `$TOKEN` is a deployment owner's token. See [Before you start](#before-you-start).
- A command with `--host` goes through the deployment's public address. It works with compose and Kubernetes.
- A command with `--direct` opens the database. Run it inside a replica, because compose does not publish Postgres.
  - Compose: `docker compose -f docker/compose.one.yml exec -u 65533:65533 ordo ordo ...`. It sees the compose file's environment. It does not see settings changed in the console, so pass those with `-e`.
  - Kubernetes: `kubectl exec <replica> -- ordo ...`. It sees the pod's environment.
  - For a space with a database of its own, add `--db <its database> --control-db ordo`. `ordo` is the control database in the compose file.

## Token key

Restart every replica. Old and new do not work side by side.

- **What.** `ORDO_TOKEN_KEY` signs the tokens the deployment gives to app users, workers and shared windows.
- **Where.** `docker/secrets/token-key`.
- **Steps.**

```
openssl rand -hex 32 | sudo tee docker/secrets/token-key >/dev/null
docker compose -f docker/compose.one.yml restart ordo
```

- **Stops working.**
  - Every session token.
  - Every worker token and window token. Workers need to be approved again.
- **Keeps working.**
  - Remembered sign-ins. The browser gets a new token with no prompt. A stolen remember cookie still works.
  - Share links and API keys. The database holds their hashes.
- **To end a stolen sign-in.** The person signs out everywhere (`POST /auth/logout-all` with their token), or changes their password or removes the passkey. There is no command that ends every person's sign-in at once. While you deal with it, `ORDO_REMEMBER=off` stops remembered sign-ins from resuming.
- **Confirm.** A token copied before the restart is refused.

## Identity service signing key

No restart. With the default settings the old key is refused after about 17 s, and 105 s at the latest, on the conditions below.

- **What.** The key that signs tokens for deployment people and machine keys.
- **Where.** The identity service's database, sealed with `identity.key`.
- **Steps.**

```
docker compose -f docker/compose.one.yml exec -u 65531 \
  -e ORDO_IDENTITY_ORIGIN=http://localhost:8081 \
  -e ORDO_IDENTITY_BASE_PATH=/identity \
  -e ORDO_IDENTITY_RP_ID=localhost \
  -e ORDO_IDENTITY_DATABASE_URL_FILE=/run/ordo/identity/ORDO_IDENTITY_DATABASE_URL \
  ordo ordo-identity-service rotate-keys --now
```

- Use your own address and relying party. See [howto-identity.md, section 8](howto-identity.md#8-break-glass-and-recovery).
- Use `--now` after a breach. Without it the new key signs 1 hour later, and the old one retires on schedule.
- **How long `--now` takes.**
  - Identity service replicas: a second or 2. A replica that missed the notice reads the keys again within `ORDO_IDENTITY_KEY_REREAD_SECS` (30 s), or 60 s if that read is slow.
  - A replica that cannot read the keys: it stops signing and publishing after `ORDO_IDENTITY_KEY_MAX_AGE_SECS` (90 s). It answers 503 until it reads them again.
  - Doors and consoles: up to 15 s more. They ask every 10 s whether the key set changed (`ORDO_IDENTITY_KEY_CHECK_SECS` on the door, `ORDO_CONSOLE_IDENTITY_KEY_CHECK_SECS` on the console), and a call may take 5 s.
  - Apps that sign people in through this service: they are told not to cache the key set. One that ignores that keeps its own schedule.
- **The command prints the totals**: about 17 s, and 105 s at the latest if a replica is cut off from its database. They hold only if:
  - Every replica and the command have the same settings.
  - Every door and console has the default check period and reaches the service.
- **It does not hold when:**
  - A caching proxy sits in front of the service and ignores `no-cache`. Add its cache time.
  - A door or console gets no answer. It keeps the old key set until a check works.
  - `ORDO_IDENTITY_KEY_MAX_AGE_SECS` is 0. A replica cut off from its database keeps using the old key. Stop it.
- **Stops working.** Every token signed by the old key.
- **Browser sessions** carry on. Nobody signs in again there.
- **The CLI** may answer `token_refused` once. Run `ordo login`.
<!-- revisit when the CLI refreshes on token_refused -->
- **Keeps working.** Sign-in sessions at the identity service. See [CLI and console sessions](#cli-and-console-sessions).
- **Confirm.** `<identity address>/.well-known/jwks.json` lists only the new key.

## Machine keys and CI

No restart. Old and new work side by side until you end the old one.

- **What.** A machine key lets CI deploy. It is `ORDO_MACHINE_KEY` (or `ORDO_MACHINE_KEY_FILE`) in your CI.
- **Where.** Your CI's secret store. The identity service holds only the public half.
- **Steps.**

```
ordo people machine-key list
ordo people machine-key add --name ci-main-2
# put the printed secret in ORDO_MACHINE_KEY in CI, run one job
ordo people machine-key end m_...
```

- Give the new key the same `--grants` and `--mints` as the old one. See [howto-identity.md, section 6](howto-identity.md#6-machine-keys).
- A key that can mint may have made other keys. `list` shows who made each. End those too.
- If CI uses `ORDO_TOKEN` (a token and not a key), delete it from CI and use a machine key.
- **After a breach**, end the old key first, then add the new one.
- **Stops working.** New sign-ins with the old key, at once. Its tokens, within the token life (`ORDO_IDENTITY_TOKEN_SECS`).
- **Confirm.** `ordo people machine-key list` shows the old key as ended.

## Provisioner key

No restart. Changing `ORDO_IDENTITY_PROVISIONER_KEY` does nothing after the first boot.

- **What.** The machine key your provisioning system uses to make CI keys.
- **Where.** The private half is in your system. The identity service holds the public half.
- **Steps.** Make a new Ed25519 key pair in your system, then:

```
ordo people machine-key add --name provisioner-2 \
  --public-key <base64url> --grants deployment --mints deployment
ordo people machine-key end m_...
```

- A person must run this. A key cannot give the minting grant.
- **Stops working.** The old key. Keys it made stay. End them if you do not trust them.
- **Confirm.** Your system makes a key with the new one.

## CLI and console sessions

No restart.

- **What.** The sign-in of a deployment person.
- **Where.** `~/.config/ordo/sessions.json` for the CLI. The browser for the console.
- **Your own computer, still in your hands.** `ordo logout`, then `ordo login <console address>/identity`.
- **A lost or stolen computer.** There is no command that ends one other session. Another admin, [signed in](#before-you-start), runs:

```
ordo people end p_...
ordo people invite --label "<name>"
```

- **Stops working.** With `ordo people end`, everything that person holds. The invite makes them a new account.
- **Confirm.** `ordo people list`.

## Page key

Restart every replica. Old and new do not work side by side.

- **What.** `ORDO_PAGE_KEY` signs the cursor for "next page".
- **Where.** `docker/secrets/page-key`.
- **Steps.**

```
openssl rand -hex 32 | sudo tee docker/secrets/page-key >/dev/null
docker compose -f docker/compose.one.yml restart ordo
```

- **Stops working.** Cursors already given out. A list starts again at page 1.
- **Confirm.** An old cursor is refused.

## API keys

No restart. Old and new work side by side if the new one has a new name.

- **What.** A key an outside service uses, made under a `grant <name> as itself` block.
- **Where.** The outside service. Ordo holds a hash.
- **Steps.** In the deployment's own space:

```
curl -s $H/op/std.deployment.keys -H "Authorization: Bearer $TOKEN" -H 'X-Ordo-Space: system'

curl -s $H/op/std.deployment.issueKey -H "Authorization: Bearer $TOKEN" -H 'X-Ordo-Space: system' \
  -H 'Content-Type: application/json' -d '{"grant": "<grant>", "name": "key-billing-2"}'

curl -s $H/op/std.deployment.revokeKey -H "Authorization: Bearer $TOKEN" -H 'X-Ordo-Space: system' \
  -H 'Content-Type: application/json' -d '{"key": "<id of the old key>"}'
```

- `system` stands for your `ORDO_SPACE`.
- The new key is shown once.
- Give it the same `tenant`, `readOnly`, `ops` and `expires` as the old one.
- A tenant lets a key in by name. With a new name, each tenant owner must [let it in](howto-identity.md#let-an-api-key-in-to-a-tenant).
- To keep the name, revoke first, then issue. The service is cut off in between.
- A sign-in with a fresh reauth, or a machine key with the `deployment` grant, may issue and revoke.
- **After a breach**, revoke first.
- **Stops working.** The revoked key, at once on the replica that took the call, and on the others at their next access refresh (`ORDO_ACCESS_REFRESH_SECS`, 30 s).
- **Confirm.** `std.deployment.keys` shows the old key as revoked.

## Grantee key

No restart. Old and new work side by side for the overlap.

- **What.** The key your deployment signs with when it calls another deployment.
- **Where.** Derived inside the deployment. The identity service holds the public half.
- **Steps.**

```
ordo peers rotate-key --overlap-secs 0 --host $H --token $TOKEN --space system
ordo peers key --host $H --token $TOKEN --space system
```

- `--overlap-secs 0` is for a breach. Without it the old key is accepted for 3600 s more.
- If the key is lost or stolen and this command cannot run, an admin of the identity service [sets a new one](howto-identity.md#14-one-service-for-many-deployments) with `ordo-identity-service deployment grantee-key`.
- Every version of this key is derived from the [space master key](#space-master-key). If the master key and the database leaked, rotating this key does not help.
- **Stops working.** The old key, after the overlap. Other replicas take up the new one within `ORDO_PEER_KEY_SYNC_SECS` (15 s).
- **Confirm.** A call to the other deployment succeeds.

## Master key

Stop every replica, rewrap, then start them with the new key.

- **What.** The key that wraps every space master key.
- **Where.** `docker/secrets/master.key` and `docker/secrets/master-passphrase`.
- **Hazard.** A replica that still holds the old key can make a tenant after the rewrap. That tenant will not open after a restart, and no command repairs it. Keep every replica stopped.
- **What this does not fix.** The space master keys do not change. Anyone with the old master key and an old copy of the database still has them.
- **Steps.**

```
umask 077
mkdir docker/secrets/new
openssl rand -hex 32 > docker/secrets/new/master-passphrase
ordo keys seal-master --out docker/secrets/new/master.key \
  --passphrase-file docker/secrets/new/master-passphrase
sudo chgrp -R 65533 docker/secrets/new
sudo chmod 0750 docker/secrets/new
sudo chmod 0440 docker/secrets/new/*
```

Back up both new files off this host. Then:

```
docker compose -f docker/compose.one.yml stop ordo
docker compose -f docker/compose.one.yml run --rm --no-deps -u 65533:65533 \
  -v "$PWD/docker/secrets/new:/new:ro" --entrypoint ordo ordo \
  keys rewrap-master --direct --as ops:you --dry-run \
  --from /run/secrets/master-key --from-passphrase-file /run/secrets/master-passphrase \
  --to /new/master.key --to-passphrase-file /new/master-passphrase
```

- `--dry-run` changes nothing. When it passes, run the same command without `--dry-run`.
- Then put the new files in place and start:

```
sudo cat docker/secrets/new/master.key | sudo tee docker/secrets/master.key >/dev/null
sudo cat docker/secrets/new/master-passphrase | sudo tee docker/secrets/master-passphrase >/dev/null
docker compose -f docker/compose.one.yml start ordo
```

- **Side by side.** No.
- **Stops working.** The old key, for this database. A database backup taken before the rewrap still needs the old key to restore.
- **Confirm.** The boot succeeds and a sealed field reads. Then remove `docker/secrets/new`.

## Tenant data keys

No restart. Old and new work side by side until you destroy the old one.

- **What.** The keys that seal sensitive fields and files, one set for each space.
- **Where.** The control database, wrapped by the space master key.
- **Steps.** Do this for `system`, your `ORDO_SPACE`, and every tenant (`std.deployment.tenants` lists them).

```
K() {
  docker compose -f docker/compose.one.yml exec -u 65533:65533 ordo ordo keys "$@" \
    --direct --as ops:you \
    --master-key-file /run/secrets/master-key --passphrase-file /run/secrets/master-passphrase
}

K rotate --space <spc> --reason "breach <date>"
K status --space <spc>
# when status says the old epoch is destroyable:
K destroy --space <spc> --epoch <n>
# read the warning, then run it again with --confirm <spc>:<n>
```

- Details, blocked passes and what to back up first are in [howto-custody.md, "Key Rotation"](howto-custody.md#key-rotation-and-crypto-erasure).
- **Stops working.** Nothing, until `destroy`. After it, backups taken before the re-seal cannot open those sealed fields.
- **Does not change.** The space master key and blind-index keys.
- **Confirm.** `status` shows nothing under the old epoch.

## Space master key

Not possible today.

- **What.** One key for each space, above its data keys. Blind-index keys and grantee keys are derived from it.
- `ordo keys rotate` changes data keys. `ordo keys rewrap-master` changes the wrapping. Neither changes this key.
- **If the master key and a database copy leaked:**
  1. Rotate the [master key](#master-key) and the [database password](#deployment-database-password), so the leaked pair opens nothing new.
  2. Rotate and destroy [data keys](#tenant-data-keys).
  3. Treat everything in the leaked copy as read. Treat blind-index digests as open to guessing.
  4. Tell the people whose data it was.
- Anyone who later gets another copy of the database can still use the old space master key.

## Deployment database password

No restart, if the password is in a file (`ORDO_PG_PASSWORD_FILE`). A password given as `ORDO_PG_PASSWORD` needs a restart of every replica.

- **What.** The password of the deployment's Postgres role. Tenant databases under `$deployment` use it too.
- **Where.** `ORDO_PG_PASSWORD_FILE`, here `docker/secrets/deployment-db-password-app`.
- **Order.**
  1. Put the new password in the file.
  2. Wait until every server sees it. On Kubernetes, wait 5 minutes.
  3. `ALTER ROLE` in Postgres.
- **Steps.**

```
NEW=$(openssl rand -hex 24)
printf '%s' "$NEW" | sudo tee docker/secrets/deployment-db-password-app >/dev/null
printf '%s' "$NEW" | sudo tee docker/secrets/deployment-db-password >/dev/null
printf "ALTER ROLE ordo PASSWORD '%s';\n" "$NEW" | \
  docker compose -f docker/compose.one.yml exec -T deployment-db psql -U ordo -d ordo -v ON_ERROR_STOP=1
unset NEW
```

- A Kubernetes `subPath` mount never shows the new file.
- Keep the time between the file change and the Postgres change short. A replica that boots then reads the new password, is refused and does not boot. Start it again after step 3. Kubernetes restarts it by itself.
- A replica that still has the old file after the Postgres change is refused on new connections. It recovers when its file changes.
- If another database server uses the same password (tenant databases under `$deployment`), change it there at the same time.
- A read of the password file is given `ORDO_PG_PASSWORD_READ_TIMEOUT_MS` (2000). If it fails, Ordo keeps the password it has and logs that.
- The first requests after the change are slower. One may fail and can be sent again.
- **Side by side.** No. Postgres takes 1 password. Ordo reads the file again when the old one is refused.
- **Stops working.** The old password, for new connections. Open connections stay open.
- **After a leak, close them too:** `SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE usename = 'ordo' AND pid <> pg_backend_pid();` Statements running at that moment fail.
- **Confirm.** Each server logs 1 line saying it picked up the new password, once it makes a new connection.
- More in [deploying.md, "Changing the database password"](deploying.md#2e--changing-the-database-password-without-a-restart).

## Console and identity database passwords

In the one image, make the containers again. Old and new do not work side by side.

Outside the one image, there is no restart. If you run the console or the identity service yourself with `ORDO_CONSOLE_DATABASE_URL_FILE` or `ORDO_IDENTITY_DATABASE_URL_FILE`, no restart is needed. Put the new password in the file, then change it in Postgres.

- **What.** The roles `console` and `identity` on the console's Postgres.
- **Where.** `docker/secrets/console-db-password`, `console-database-url`, `identity-db-password`, `identity-database-url`.
- **Steps.**

```
C=$(openssl rand -hex 24); I=$(openssl rand -hex 24)
printf "ALTER ROLE console PASSWORD '%s';\n" "$C" | \
  docker compose -f docker/compose.one.yml exec -T console-db psql -U console -d ordo_console -v ON_ERROR_STOP=1
printf '%s' "$C" | sudo tee docker/secrets/console-db-password >/dev/null
printf 'postgres://console:%s@console-db:5432/ordo_console' "$C" | sudo tee docker/secrets/console-database-url >/dev/null
printf '%s' "$I" | sudo tee docker/secrets/identity-db-password >/dev/null
printf 'postgres://identity:%s@console-db:5432/ordo_identity' "$I" | sudo tee docker/secrets/identity-database-url >/dev/null
unset C I
docker compose -f docker/compose.one.yml up -d --force-recreate identity-db-setup ordo
```

- `identity-db-setup` sets the `identity` role's password from its file. It signs in with the console password, so both files must be right.
- **Stops working.** The old passwords. Nobody can sign in to the console until the containers are up.
- **Confirm.** Sign in to the console.

## Tenant database and bucket credentials

A database password: no restart. A bucket key pair: restart every replica.

- **What.** The password or S3 key pair behind a credential label.
- **Where.** `ORDO_TENANT_CREDENTIALS_DIR`.
- **A database password.**
  1. Write the new password into the file of the same label. Keep it readable by the owner only.
  2. Wait until every server sees the file.
  3. Change the password in Postgres.
- **A bucket key pair.**
  1. Make a second key pair at the storage service.
  2. Write it into the folder of the same label.
  3. Restart every replica.
  4. Delete the old key pair at the service.
- **Still needs a restart.** A new label, and a password file that was empty at boot.
- **Side by side.** Database: no. Bucket: yes, at the service.
- Do not remove a bucket label. That cuts off every old file written under it. See [howto-byo-custody.md](howto-byo-custody.md#credentials).
- **Confirm.** Read a row or a file of that tenant.

## File storage key

Restart every replica.

- **What.** `ORDO_BLOB_S3_ACCESS_KEY_ID` and `ORDO_BLOB_S3_SECRET_ACCESS_KEY` (or `_FILE`).
- **Steps.**
  1. Make a second key at the storage service.
  2. Set both settings to it.
  3. Restart every replica.
  4. Delete the old key at the service.
- **Side by side.** Yes, at the service, until step 4.
- **Confirm.** Upload and download a file.

## App secrets

No restart. Functions use the new value on their next call.

- **What.** A key your functions send to an outside service.
- **Where.** Sealed in the control database.
- **Steps.**
  1. Make a new key at the outside service.
  2. `ordo secret set <name> --host $H --token $TOKEN --space system < new-key.txt`
  3. Delete `new-key.txt`.
  4. Delete the old key at the outside service.
- **Side by side.** Ordo holds 1 value. The outside service decides whether the old key still works.
- **Confirm.** `ordo secret ls --host $H --token $TOKEN --space system` shows a higher version.

## Tenant sign-in provider secret

No restart. The tenant's owner does this.

- **Steps.**
  1. Make a new client secret at the provider.
  2. In the tenant's space, call `std.space.updateConnection` with `{"name": "<connection>", "clientSecret": "<new>"}`.
  3. Delete the old secret at the provider.
- **Side by side.** Only at the provider.
- **Confirm.** Sign in through the connection.

## Deployment sign-in provider secrets

Restart every replica.

- **What.** `ORDO_AUTH_<NAME>_CLIENT_SECRET_FILE`, for example Google or GitHub.
- **Steps.**
  1. Make a new client secret at the provider.
  2. Write it into the file.
  3. Restart every replica.
  4. Delete the old secret at the provider.
- **Side by side.** Only at the provider.
- **Confirm.** Sign in through that provider.

## Mail, human check and CDN secrets

Restart every replica.

| Secret | Setting |
|---|---|
| Mail API key (`resend`, `sendgrid`) | `ORDO_MAIL_KEY_FILE` |
| Mail login (`smtp`) | `ORDO_MAIL_CREDENTIALS_FILE` |
| Human check at sign-in | `ORDO_AUTH_HUMAN_CHECK_SECRET_FILE` |
| Human check for public writes | `ORDO_PUBLIC_HUMAN_SECRET_FILE` |
| CDN purge | `ORDO_PUBLIC_CDN_PURGE_SECRET_FILE` |

1. Make a new secret at the service.
2. Write it into the file, or set it in the console.
3. Restart every replica.
4. Delete the old secret at the service.

**Confirm.** Send a sign-in code, or submit the checked form.

## Command log checkpoint key

Restart every replica, twice. List the old public key in the first change.

- **What.** `ORDO_CHECKPOINT_KEY` with `ORDO_CHECKPOINT_KEY_ID`. It signs command log checkpoints and attestations.
- **Steps.**
  1. Note the old `ORDO_CHECKPOINT_KEY_ID` and `ORDO_CHECKPOINT_PUBKEY` from your settings. Store them for good. If no public key is set, derive it from the old seed (command below).
  2. Make a seed: `openssl rand -hex 32`.
  3. In 1 change, set:
     - `ORDO_CHECKPOINT_KEY` (or `_FILE`) to the new seed.
     - `ORDO_CHECKPOINT_KEY_ID` to a new id. Never reuse an id.
     - `ORDO_CHECKPOINT_PUBKEY` to the new public key.
     - `ORDO_CHECKPOINT_EARLIER_PUBKEYS` to `<old id>:<old public key hex>`. Separate several with commas.
  4. Restart every replica. The server then adds 1 entry to each log the old key signed. The entry names the old key's last checkpoint. It starts within a minute.
  5. `ordo checkpoint --keys --host $H --token $TOKEN --home system` lists logs that still need the old key. It exits 0 when there are none. `system` stands for your `ORDO_SPACE`.
  6. If the server holds no signing key, sign each space listed. Put the new seed in `$SEED`. The command is below.
  7. When step 5 is clean, remove the old key from `ORDO_CHECKPOINT_EARLIER_PUBKEYS` and restart.
  8. Give the new public key to every attestation receiver. Destroy the old seed.
- Step 6, with compose:

```
docker compose -f docker/compose.one.yml exec -u 65533:65533 \
  -e ORDO_CHECKPOINT_KEY="$SEED" \
  -e ORDO_CHECKPOINT_KEY_ID=<new id> \
  -e ORDO_CHECKPOINT_EARLIER_PUBKEYS="<old id>:<old hex>" \
  ordo ordo checkpoint --direct --space <id>
```

- Step 6, on Kubernetes with the new key in the pod's settings: `kubectl exec <replica> -- ordo checkpoint --direct --space <id>`.
- This prints the public key for a seed in `$SEED`. It needs OpenSSL 3. LibreSSL fails with `unsupported algorithm`. With Homebrew, use `$(brew --prefix openssl@3)/bin/openssl`.

```
printf '302e020100300506032b657004220420%s' "$SEED" | xxd -r -p | \
  openssl pkey -inform DER -pubout -outform DER | tail -c 32 | xxd -p -c 32
```

- **Nothing old is signed again.** Keep the old public key. Checking old history and exported proofs needs it, and so do some prunes.
- **A prune refused for the old key** deletes nothing. Wait for a newer checkpoint, or run this, and again on the next prune:

```
ordo prune --space <tenant> --host $H --token $TOKEN --home system \
  --key-id <old id> --public-key <old hex>
```

- **If the old seed leaked,** whoever has it and can write to the databases can make a checkpoint your deployment accepts, for as long as the old key is listed. Do steps 4 to 7 at once. Removing the key later does not undo what was accepted.
- **If you leave out the old key,** signing is refused for each log with a checkpoint. The error names the key and the setting.
- **Rolling restart.** A replica that has not restarted refuses to sign over the new key's checkpoint. It works again after its restart. Nothing is lost.
- **Confirm.** Step 5 is clean and this passes (compose shown):

```
docker compose -f docker/compose.one.yml exec -u 65533:65533 ordo ordo verify --direct --space <id> \
  --key-id <new id> --public-key <new hex> \
  --key-id <old id> --public-key <old hex>
```

- More in [howto-audit.md](howto-audit.md#changing-the-key-that-signs-checkpoints).

## Security log key

Restart every replica, twice. List the old public key in the first change.

- **What.** Signs the security log. Set by `ORDO_SECURITY_CHECKPOINT_KEY`, or made at first boot and kept sealed in the database.
- **Steps.**
  1. Note the old pair from `/health/deep`, under `security_stream.checkpoint_key`. A key made at first boot is in the boot log too. Store it for good.
  2. Make a seed: `openssl rand -hex 32`.
  3. In 1 change, set:
     - `ORDO_SECURITY_CHECKPOINT_KEY` (or `_FILE`) to the new seed. A set key wins over the stored one.
     - `ORDO_SECURITY_CHECKPOINT_KEY_ID` to a new id.
     - `ORDO_SECURITY_CHECKPOINT_PUBKEY` to the new public key, if you set it.
     - `ORDO_SECURITY_CHECKPOINT_EARLIER_PUBKEYS` to `<old id>:<old public key hex>`.
  4. Restart every replica. Each security log with a checkpoint signed by the old key gets 1 entry, `security-checkpoint-key-changed`. A log the old key never signed gets none.
  5. Run `ordo checkpoint --keys`, as for the [command log key](#command-log-checkpoint-key). Where the server holds no key, sign with the command below.
  6. When it is clean, remove the old key from the setting and restart.
- Signing for step 5, with compose. Use `--space <id>` for a space's log, or `--deployment` for the deployment's log:

```
docker compose -f docker/compose.one.yml exec -u 65533:65533 \
  -e ORDO_SECURITY_CHECKPOINT_KEY="$SEED" \
  -e ORDO_SECURITY_CHECKPOINT_KEY_ID=<new id> \
  -e ORDO_SECURITY_CHECKPOINT_EARLIER_PUBKEYS="<old id>:<old hex>" \
  ordo ordo checkpoint --direct --security --space <id>
```

- **Keep the old public key.** Nothing old is signed again.
- **If the old seed leaked,** the same warning applies as for the command log key. The security log has no second copy of its checkpoints, so do steps 4 to 6 at once.
- **Do not remove the old key before step 5 is clean.** A checkpoint above the last stored entry that cannot be checked is passed over, and removed entries then go unnoticed.
- **Check old history.** Give both pairs. Use `--space <id>` or `--deployment` (compose shown):

```
docker compose -f docker/compose.one.yml exec -u 65533:65533 ordo ordo verify --direct --deployment \
  --security-key-id <new id> --security-public-key <new hex> \
  --security-key-id <old id> --security-public-key <old hex>
```

- With `--space <id>`, `ordo verify` also checks the command log. If you changed the [command log key](#command-log-checkpoint-key), add `--key-id <new id> --public-key <new hex> --key-id <old id> --public-key <old hex>`.

- More in [howto-audit.md](howto-audit.md#rotating-the-security-key).
- **Confirm.** `/health/deep` shows the new key id, and step 5 is clean.

## Attestation webhook secret

No restart. The old secret is replaced at once. The tenant's owner does this.

- **What.** The secret that signs each delivery to a tenant's webhook.
- **Where.** In plain text in the control database, and at the receiver.
- **Steps.**
  1. Call `std.space.attestTo` again with the same destination and a signed consent. See [howto-audit.md](howto-audit.md#setting-a-destination).
  2. Put the new `secret` from the answer in the receiver. It is shown once.
- **Side by side.** No. Let the receiver accept both for the moment it takes.
- **Confirm.** The next delivery checks out with the new secret.

## Keys with no rotation

Not possible today.

| Key | Protects | What you can do |
|---|---|---|
| [Space master key](#space-master-key) | Every space's sealed data and blind indexes | See its section |
| Identity audit key | The identity service's audit log | Nothing. Keep copies of the log elsewhere |
| `identity.key` | The identity service's signing keys at rest | [Rotate the signing key](#identity-service-signing-key). The new one is still sealed with the same file |
| `console.key` | Secrets held by the console | Rotate each secret set in the console |
| `supervisor.key` | The deployment's live settings | Rotate each secret the deployment holds |
| Rehearsal and clone keys | Signed rehearsals and clones between environments | Nothing |

If one of these 3 key files leaked together with what it protects, a new host and new values for everything inside are the safe answer.

## Public keys others must update

| Key | Who holds the public half | What they do |
|---|---|---|
| Identity signing key | The deployment, the console, other deployments, your own verifiers | Ordo reads it again by itself. Your own verifier must fetch `/.well-known/jwks.json` again |
| Grantee key | The identity service | `ordo peers rotate-key` registers it |
| Command log key | `ordo verify`, attestation receivers | Give them the new key. Keep the old one |
| Security log key | Auditors | Give them both pairs |
| API keys and machine keys | Nobody. These are secrets | See their runbooks |

## Not yet covered

- Identity service invites, recovery codes and break-glass tokens.
- Making app users reset passwords, authenticator secrets and passkeys after a database copy.
- The first-owner claim code, `ORDO_AUTH_CLAIM_CODE`.
- The identity service's machine challenge key (each process makes its own).
- Old secret values kept in supervisor and console revisions.
