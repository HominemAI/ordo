# Operating an Ordo Deployment

An Ordo deployment is a stateless HTTP service fronting a Postgres database. Each node independently loads the program from the artifact registry, runs a load gate on it, and serves until a newer version arrives. Rolling back is a re-point to a prior version; the audit chain records every transition.

## Deploying a Program

`ordo apply <dir|file.ordo>` compiles a program, stores its artifact in Postgres under a content hash, and points the live deployment at it. Every node loads the new version, verifies its shapes against the database schema, and begins serving, or refuses and keeps serving the old one.

**Two ways to run it, and the difference is what the command holds.**

Against the deployment's **door**, which is the ordinary path once a
deployment is running:

```
export ORDO_TOKEN=…            # a sign-in token; see "Getting a token"
ordo apply ./myprogram.ordo --host ordo.inf.smg.icu --space ordo-system
```

Against the deployment's **database**, which is break-glass: for a recovery, or
a development host nobody signs in to. It is refused unless you name `--direct`:

```
ordo apply ./myprogram.ordo --direct --as my-service
```

`--direct` records its use in the database `--control-db <name>` names, else the
one `--db <name>` names; without either, ORDO_PG_HOST, ORDO_PG_PORT, ORDO_PG_USER
and ORDO_PG_DB do. Set those first. The next boot reads the control database only,
so a tenant's own database is refused there, naming the flag to add.

A program with a `peer` block calls another deployment. `--direct` checks it
against each granter's grant as the door does: an op the granter does not grant
is refused by name and nothing is stored; a granted program is stored and the
granter keeps no record of it. For that it reads the settings the host reads:
`ORDO_SPACE`, `ORDO_KEY_PROVIDER` and its master settings, `ORDO_IDENTITY_URL`,
`ORDO_IDENTITY_ORIGIN`, `ORDO_IDENTITY_DEPLOYMENT`, and each granter's
`ORDO_PEER_<NAME>_URL` and `ORDO_PEER_<NAME>_SPACE`. A missing one is refused by
name. `--direct` does not register the grantee key; `ordo peers register-key`
does, through the door. The first program of a grantee has no door to go
through, so its deployment owner runs `ordo peers key --direct` with the same
settings. It prints the key and the identity service command that registers
it, `ordo-identity-service deployment grantee-key <handle> <key>`, which the
service's admin runs once. The first `--direct` apply then passes. A program
with no `peer` block reads none of these.
`ordo rollback --direct` stores no version, so it runs no grant check and needs
none of them.

With neither `--host` nor `--direct`, `ordo apply` refuses and names both.
`--direct` is break-glass, for a host that will not boot. It is also how a
development host with no identity service gets its first program. Each use is recorded before it runs and written to the
security log at the next boot (`deploying.md`, "A first deployment, in order").
Every other command in this chapter, `versions`, `windows`, `fleet`, `quota`
and `plan`, goes through the door and has no `--direct`.

The door path needs no database credentials. It reaches
`std.deployment.apply` on the running deployment, which calls the same apply
the database path calls, and prints the same report, literally the same
text, because both render the same structured outcome.

**`--host`, `--token`, `--space`.** `--host` takes a bare hostname, which
gets `https`, or a spelled scheme. `http://` must be spelled, which is what
addressing a local `ordo dev` looks like (`--host http://127.0.0.1:4000`):
plaintext is never a default for a request carrying a token that can replace
the program. `--host` with an empty value selects the default deployment,
`ordo.inf.smg.icu`. The environment forms are `ORDO_HOST`, `ORDO_TOKEN` and
`ORDO_SPACE`. **With no `--host` and no `ORDO_HOST`, `ordo apply` refuses**
and names `--host` and `--direct`.

`--space` is the **deployment's own** space, the one the binary was
configured with (`ORDO_SPACE` on the server). Applying is the deployment's
act, so the op answers in that space and in no other: an owner of a tenant
space gets `not_found`, and no membership change inside a tenant will change
that.

**`--as` is refused with `--host`.** On the database path `--as` is an
assertion a deployment owner holding credentials makes about themselves. Over the
door the actor written into `$migrations` is the principal the token proved,
so there is nothing to assert. Taking the flag and ignoring it would put a
string in a command line that does not reach the record it looks like it is
writing.

> **Use a passkey for platform ops** (updated 2026-10-03). A password
> sign-in cannot produce presence, by design: `LocalPasswordProvider`'s own
> doc says *"every step-up op stays shut to a password-only session"*, and
> every platform op is step-up gated, `apply` included. Passkey sign-in is
> built and proves presence: set `ORDO_AUTH_METHODS=passkey` (or
> `password,passkey`) and `ORDO_AUTH_ORIGINS`, as `docs/deploying.md`
> describes. The password example below gets a token for ordinary ops only.

**Getting a token.** There is no deployment-owner credential and no API key. A
deployment owner signs in as a principal who is an **owner** of the deployment's own
space, and uses that session's bearer token:

```
curl -s https://ordo.inf.smg.icu/auth/begin \
  -H 'content-type: application/json' \
  -d '{"method":"password","identifier":"you@example.com"}'
curl -s https://ordo.inf.smg.icu/auth/complete \
  -H 'content-type: application/json' \
  -d '{"challenge":"…","password":"…"}'          # → {"token":"…"}
```

Two properties of that token decide what the door will accept, and both are
the platform's rather than the CLI's. It carries **presence** when
`ORDO_SECURITY_LEVEL=high`, or `ORDO_STEP_UP_REQUIRED_OPS` names
`std.deployment.apply`: then applying is step-up gated, and `/auth/refresh`
continues a session without a new sign-in. At the default level, standard,
deploying asks no reauth of a signed-in person (owner, 2026-11-05). And it can
never be a **capability token**: a platform change is closed to capability
grants and delegated tokens at every level, which is what makes applying a
schema structurally human-only: no third-party client and no delegated agent
can deploy, however its allowlist reads.

**Two applies at once queue.** They serialize on an advisory lock keyed by
the `$migrations` table, taken before the first read of the schema, so two
deploys that arrive together cannot both decide the target is empty. A second
apply waits up to thirty seconds and then refuses with `apply_in_progress`,
which is a retry the caller decides to make rather than one the platform
makes silently: the apply holding the lock may be changing the very schema
the waiter planned against.

**What the load gate checks (before any node serves a new version):**
- The artifact's ops compile to valid SQL.
- Every op's inferred shape matches what Postgres reports when asked.
- The database schema matches the artifact's DDL exactly.

If any check fails, the output names which ops failed and why. The node keeps serving the previous version.

**The schema, before the artifact.** `ordo apply` reads the database's state first and prints one `schema` line:

- `schema     created` on an empty database (none of the program's tables, nothing serving): the whole schema is created in one transaction, recorded in `$migrations`, and the apply goes on to store and activate. This is the first deployment.
- `schema     matches`: the database holds everything the program declares. Store and activate.
- `schema     behind`: the database lacks something the program declares, so no node could load it. The artifact is stored and activation is **refused**; the output names the changes and the command to run (`ordo evolve --run`, below). Run it, then `ordo apply` again.
- `REFUSED  serving_schema_drifted`: the registry names a serving version and none of its tables exist. Restore the database, or clear `$artifacts` and `$activations` if the registry is what is wrong. Nothing is created over a registry that disagrees with the catalog.

A refusal over the door carries the same class the database path prints,
under a wire code: `apply_refused` (the program or one of its ops does not
compile, and nothing was stored), `not_activated` (stored, and the load gate
would refuse it: run `ordo evolve --run`), `apply_in_progress`,
`schema_drift` (the registry names a serving version whose tables are gone).

**First deployment:**
```
ordo apply ./myprogram.ordo --direct --db prod --as my-service
schema     created  (12 table(s) on an empty target; `$migrations` #1; event recorded on the deployment stream)
stored     abc123def456…
activated  abc123def456…  (was nothing)
nodes      nudged on `ordo.deploy`
```

**Healthy result, later:**
```
schema     matches
stored     abc123def456…  (new)
activated  abc123def456…  (was xyz789…)
nodes      nudged on `ordo.deploy`
```

**Failure looks like:**
```
REFUSED  2 op(s) in this program do not compile, so no node could load the artifact:
  staleOrders [unbound_required_param] parameter $since is not a known field
  missingJoin [plan_error] no path from orderLine to shipment
```

## Changing the Schema

A program whose entities changed needs the database moved before the artifact can be activated. Every step goes through the door (ruled 2026-11-05). First the plan, then the stored plan:

1. `ordo plan ./myprogram.ordo --host <h>` asks the deployment what applying the program would do (`std.deployment.plan`) and prints the verdict and every change between the database and the program, classified (`A2`, `C1`, `B5`…), with what refuses it. Read-only. Exit code 1 means the apply would refuse, and the report says which. `--against <db>` is gone: the plan goes through the door.
2. Through the door, with stored plans (increment 8): `ordo apply ./myprogram.ordo --no-activate --host <h>` stores the version, then `ordo evolve ./myprogram --from <serving> --to <version> --host <h>` renders the step between the 2 stored versions, refuses it if any change cannot be made (naming the fix, such as `--places invoice.total=rescale`), and stores it in `$plans` with its digest. The receipt is written to `./myprogram/receipts/<from>-to-<to>.json` for the repository. `--run` runs the stored plan on the deployment's own database. `--digest <d>` refuses a deployment that renders another digest, so staging can check it runs what dev rendered. `ordo evolve --tenant <id>` replays the stored path on that tenant's database, one step at a time, then pins it. A step that rewrites data (a rename with `prev`, a field filled with `--fill`) moves the tenant with dual writes: it keeps writing, and every write keeps both shapes while the backfill runs (`--budget <chunks>`, `--chunk-rows <n>`; run again to resume) and through the soak after the switch (`--soak`, 7 days by default). `ordo evolve --tenant <id> --revert` moves it back inside the soak with every write kept; `--close-soak` ends the soak now, and the old columns are orphaned. The soak also closes by itself when its time passes. A tenant on the deployment's own database is refused: its move waits for rollouts (increment 11b). `ordo evolve --list` shows the stored plans. Each step checks the version the database records first and refuses a stale one. A field or entity a version stops declaring is orphaned: kept with what was written, never written again, and still reached by erasure and export. `ordo evolve --orphans` lists them with their drop dates. `ordo evolve --prune <entity.field>` removes one from every database when asked twice, `--confirm <entity.field>`, and in production `--confirm-deployment <domain>`. Pruning is off in production until `ordo environments set prune on --reason "..."`.
3. Before a step is stored, its pre-checks ask every database (the deployment's own and each tenant's) for rows the new shape would refuse, and list each with its fix. `--run` refuses while one is open. Fix the rows through the app, then run it again. Then `ordo apply ./myprogram.ordo --host <h>` activates the version.

**A field filled by a backend function** (`--fill <entity>.<field>=fn <name>`) moves the tenant the same way, with one short write hold at the switch (owner ruling 2026-12-02):

- The fill runs while the tenant keeps writing. No write waits for it.
- A row the old version writes during the move is emptied, and a catch-up fills it again before the switch.
- At the switch, the tenant's writes wait while a last catch-up fills the rows written since the one before. Then the tenant moves to the new version and the writes are released. So the new version never serves an empty required field.
- The hold lasts at most `backfill.switch_hold_max`: 10 seconds by default, 1 second to 10 minutes. Set it with `ordo versions set backfill.switch_hold_max 30s --reason "..."`.
- Past that bound the switch is abandoned. The writes are released, the tenant stays on the old version, and `ordo evolve --tenant` refuses with `switch_hold_exceeded`, naming the setting. Run it again; the next try has fewer rows to fill.
- A row the function fails on during the hold also releases it. The tenant stays, and the refusal is `backfill_rows_listed`, as for any listed row.
- Only that tenant's writes wait. Reads are never held, and other tenants are untouched.
- What a client sees: a write sent during the hold takes longer, then succeeds. A write made under the old version lands again under the new one. If its op changed between the versions, the client gets `server_busy` (HTTP 503) and its retry is checked against the new version.
- The bound must be under the database statement timeout (30 seconds by default, `ORDO_PG_STATEMENT_TIMEOUT_MS`), so a held write waits and never times out. A value at or above it is refused, naming both settings, when it is set and again at the move if the timeout was lowered since.
- `ordo evolve --tenant` reports how long the writes were held: `caught up at the switch, writes held <n> ms`.

**An entity that becomes a tree** moves the same way, with the same hold: a row the old version moves takes its whole subtree with it, so the last catch-up works every place out again. If the refusal is `tree_rows_broken`, it lists the rows that reach no root and why. Set their parent through the app and run the move again; the tenant stays on the old version meanwhile. `definition-language.md` ("An entity becomes a tree") has the rules.

**A tree made with `ordo evolve --run`**, before the version is activated:

- The old version still serves, and may move rows. It can no longer add rows to that entity: each needs a place, and it gives none. Activate soon after the run, or move tenants one at a time (`ordo evolve --tenant`, or a rollout), where the old version keeps adding.
- The places of moved rows are worked out again when a space moves to the new version: at an activation, a rollback onto it, a rollout's step, a pin, or the end of a tenant's catch-up.
- Every write in that database waits meanwhile, for at most `backfill.switch_hold_max` (10 seconds by default). Reads do not wait.
- A refusal moves no pin, releases the writes and leaves the old version serving. `tree_rows_broken` lists the rows to fix. `switch_hold_exceeded` names the setting to raise.
- A tenant on a revoked version does not move by itself in its maintenance window when its own database needs this (`tree_places_unheld`). Move it with `ordo evolve --tenant <id> --to <version>`.
- `ordo versions revoke <version> --move-to <tree version>` is refused while a space still writes the rows flat. Activate the tree version first (`ordo rollback --version <version>`), then revoke.

**An entity that gains `acl`** moves the same way, with the same hold. Before the move, the pre-check says per tenant how many rows go to the person who made them and how many only the tenant's owners will reach. After it, the receipt lists those rows, and `ordo evolve --failures` lists them again. An owner of the tenant shares them through the app. If the refusal is `creator_log_unread`, check that tenant's log with `ordo verify`, which also finds a cut tail by its signed checkpoints (the step does not); the tenant stays on the old version meanwhile and the others go on. After the soak has closed, a rollback leaves the access rows in place. Rows the old version adds after that, or between `ordo evolve --run` and the activation, are given out when the pin moves to the version with `acl`. That holds the writes and refuses as the tree above does, `tree_places_unheld` and the revoke included. A rollback over a field the newer version made optional holds the writes the same way, and a revoke of the newer version asks for `ordo rollback` first. `definition-language.md` ("`acl` is added to an entity that has rows") has the rules.

To try a version before your tenants get it (branch tenants, staging clones, rehearsals, tenant builds), see [howto-evolution-environments.md](howto-evolution-environments.md).

`ordo migrate --apply --direct` is removed (ruled 2026-11-05: every evolution command is a door op). Typed, it refuses and names `ordo evolve`.

**Healthy result** (`ordo evolve --from 0.3.0 --to 0.3.1 --run`):
```
plan       0.3.0 to 0.3.1
digest     sha256:9e8afbed088559cf577d0af933a7669f26c701f1e7fdb386f52a28eac80860bd
stored     already stored
  C1 [C] `notes.title` becomes unique
      reverse: ALTER TABLE "notes" DROP CONSTRAINT "notes$title$uq";
  forward: ALTER TABLE "notes" ADD CONSTRAINT "notes$title$uq" UNIQUE NULLS NOT DISTINCT ("$space", "title");
prechecks  2 database(s) asked, 0 issue(s)
ran        on the deployment's database: 1 statement(s)
```

**Bad data looks like** (the same step, before the rows were fixed):
```
prechecks  2 database(s) asked, 1 issue(s)
ISSUE      database `…/spc_269rpaydr3aphwaw6xr3acrdc0`: C1 duplicates over `notes`.`title`
             space `spc_269rpaydr3aphwaw6xr3acrdc0`  value twice  2 row(s)
  fix      make `notes`.`title` distinct in each space listed, through the app's own ops, or leave `unique` out of `0.3.1`. Ordo does not choose which row survives
```
`--run` then answers `REFUSED  [apply_refused] the plan was stored and not run: precheck_failed`, with the same lines.

The deployment keeps serving throughout: the serving artifact tolerates the extra column, and the new artifact reads it once activated.

**What it refuses, and what to do:**

- `not_class_a` on a required field over rows (`B2`, `B5`), and `fill_required` (`B1`): say what the rows get, in a stored plan (`ordo evolve --from <v> --to <v>`, step 2 above): `--fill <entity>.<field>=<expression>`, `today`, `now`, `newid` or `fn <name>`.
- `not_class_a` on a type change (`B3`): under one name only `text` to `json` and `json` to `text` convert. Give the field a new name with `prev(<old name>)` and state the conversion: `--fill <entity>.<new name>=int(<old name>)`.
- `rows_without_a_value`, or a rollback refused with "hold no value" (`B5` read backwards): a later version made a field optional, the version you go back to requires it, and some rows are empty. The refusal gives the tenant, the count and a query that lists the rows. Give each a value through the app's own ops, then go back again. `ordo rollback --dry-run` lists them first.
- `acl_needs_stored_plan` (`A6`): store the version with `ordo apply --no-activate`, then run the stored plan.
- `acl_with_rename` (`A6`): rename the entity in one version, and add `acl` in the next.
- `tree_parent_required`, `tree_needs_stored_plan` (`B9`): add the parent ref without `tree` in a version before, set it on the rows, then add `tree` and run the stored plan.
- `not_class_a` on a drop (`D1`, `D2`, `C6`…) and `artifact_first` on a dropped index: activate the artifact that no longer declares the object first. A dropped index's `DROP INDEX CONCURRENTLY` is printed for you to run after activation.
- `constraint_over_existing_rows`: a `unique` onto a table with rows. A unique has no `NOT VALID` form, so it would scan every row under the lock; the probe above it is clean and the statement is printed to run by hand after reading the probe. (A foreign key or a check onto rows is no longer refused: it is added `NOT VALID` and validated as its own step.)
- `validate_failed` in `$migrations`: a row that breaks a constraint was written between the probe and the add. The transaction committed, the constraint was dropped again, and the message names the constraint and the table. Fix the rows and apply again; the plan proposes the constraint afresh.
- `blind_index_backfill_required`: a `sealed indexed` field onto a populated table. Add it without `indexed`, give the rows their values, then add `indexed` in the next version: its stored plan computes every digest.
- `probe_not_empty`: the live rows violate the constraint the program declares. The report shows the offending values; which row survives is your decision.
- `serving_schema_drifted`: the database does not hold what the serving version declares (a column dropped by hand, a table missing). Repair or restore first; `ordo plan --host` lists the gap.

When any change is refused, nothing is sent. An apply that landed half its changes would leave a database that matches no version.

**If it fails part-way:** `FAILED` with the statement and the database's error. A failure inside the transaction rolls back and changes nothing. A failure on a concurrent index leaves the columns and constraints live and the index present by name and used by nothing; the output names the `DROP INDEX CONCURRENTLY` to run before applying again. Both are recorded in `$migrations` with the phase `failed` or `index_invalid`.

**Reading the record:** `SELECT seq, kind, phase, actor, to_version FROM "$migrations" ORDER BY seq` lists every apply, and the deployment's security stream carries a `schema-migration` entry per row.

## Rolling Back

`ordo rollback --version <name>` re-points the deployment at a version it has already stored and verified. Name it by its order number (`#3`) or by its name. Both appear in `ordo versions list`. `ordo deploys` shows the name.

**Command:**
```
ordo rollback --version '#3' --confirm-deployment notes --host ordo.inf.smg.icu --space ordo-system
ordo rollback --version '#3' --confirm-deployment notes --direct --as rollback-reason:incident-12345   # no host will boot
```

The command names the deployment it acts on. In production, `--confirm-deployment` types that name (the program's domain), as `ordo evolve --prune` asks. Without it nothing changes, and the refusal gives the name.

Through the door, the actor recorded is the principal your token proved, so `--as` is refused. With `--direct` it names you, and the use is recorded for the next boot's security log.

**Healthy result:**
```
deployment notes (production)
rolled back to abc123def456…  (was xyz789…)
nodes      nudged on `ordo.deploy`
```

**Seeing what is deployed:**

`ordo deploys` lists every stored version and the order in which they were activated.

```
ordo deploys --limit 30 --host https://ordo.example.com --space system
```

It goes through the door, from `std.deployment.versions`. `--limit` is how many activations to show, 1 to 200, 20 by default.

Output shows the artifact registry and the activation log in order, so you can see which version was serving at a given time.

**Naming, labelling and comparing versions:**

A version is named by its name or by its order number, `#4`. `ordo versions` reads them. Every `versions` command goes through the door: name the deployment with `--host <h>` (or `ORDO_HOST`), and `--token`, a machine key or `ordo login`. There is no `--db` form. `list` and `show` print what `std.deployment.versions` carries (order number, label, commit, tenants, revoke mark, activations); a version's builds and source fingerprint are not in that answer yet.

```
ordo versions list                          # each version, newest first
ordo versions show '#4'                     # one version in full
ordo versions label '#4' "launch day"       # give it a label
ordo versions label '#4' --clear            # remove the label
ordo versions diff '#3' '#4'                # what changed: schema, then source
ordo versions diff '#3' '#4' --schema       # the schema change only
ordo versions diff '#3' '#4' --source       # the source diff only
```

- `ordo apply --label "<text>"` stores a label with the version it applies. Applying the same version again with a new label replaces it.
- A label is one line of at most 80 characters. Anything else is refused, saying so.
- `ordo apply` records the git commit of the source: `git rev-parse HEAD` where the source lives, with `-dirty` when the applied files have changes not in it. Outside a git repository nothing is recorded. The first commit recorded for a version stays.
- The apply report, `ordo deploys`, `ordo versions list` and `show` print the label and the first 12 characters of the commit.
- `label` and `diff` go through the door only (`std.deployment.label`, `std.deployment.diff`): `--host --token --space`. Both answer only the deployment owner, in the deployment's own space.
- A name that is not stored is refused, naming every version that is.

**Revoking a version:**

Only the deployment owner marks a version revoked. Ordo never decides a version is flawed.

```
ordo versions revoke '#3' --reason "drops orders on retry"
ordo versions revoke '#4' --reason "bad migration" --move-to '#3'
ordo versions unrevoke '#3' --reason "fixed in the client"
ordo versions revoked                       # each revoked version and the tenants on it
```

- A revoked version is refused as an `ordo rollback` or activation target, as the version an apply activates, as `versions.new_tenant` and as any pin. The refusal names who revoked it, why, and the `ordo versions unrevoke` command.
- Revoking the active version is refused without `--move-to`. Ordo never picks where tenants go. With it, the activation to that version and the revoke happen in one change, and every tenant's pin moves as an activation moves it. The version moved to passes the same load gate as `ordo rollback`.
- A version that is not active is only marked. Its tenants stay on it until they move off it (below). `--move-to` on it names where they go; leave it out and they go to the active version. `--move-to` naming the version itself, or a revoked one, is refused.
- A revoke of the version `versions.new_tenant` names is refused, naming the setting. Set another (`ordo versions set new-tenant <version>`) or clear it (`--clear`), then revoke.
- A reason is 1 to 500 characters. Every revoke and unrevoke is kept with who, why and when; `ordo versions show` lists them.
- `ordo versions list` and `std.deployment.versions` show the mark and its reason.
- Each goes through the door only, `--host --token --space` (`std.deployment.revoke`, `std.deployment.unrevoke`, `std.deployment.revoked`), deployment owner only.
**Moving tenants off a revoked version** (ruled 2026-11-05):

```
ordo versions target spc_acme '#5'          # where this tenant goes; --clear to drop it
ordo versions move spc_acme                 # move it now
```

- There is no deadline. A tenant on a revoked version moves in its maintenance window, or on demand. With neither it stays.
- **In its window.** Every node checks on each pin reconcile tick (`ORDO_PINS_RECONCILE_SECS`, 30 s). A tenant whose window holds now, not skipped, moves. The pin change says `window` and names the window.
- **On demand.** `ordo versions move <tenant>`, or `std.deployment.moveOffRevoked` through the door. You, or your own system with a machine key, call it. No reauth is asked.
- **By the tenant.** Off by default. Name the tenant roles that may in `ORDO_VERSIONS_TENANT_MOVE_ROLES` (for example `owner`). They then call `std.space.moveOffRevoked` bound to their own tenant.
- **Where it goes**, in this order: the tenant's own target (`ordo versions target`, `std.deployment.setMoveTarget`), then the revoke's `--move-to`, then the active version. Ordo picks nothing else.
- A target that is revoked is refused and the tenant stays. The refusal names `ordo versions target <tenant> <version>`. A window move refused this way is logged on every tick until you name another.
- `ordo versions revoked` shows each revoked version's `--move-to`, and each tenant's own target and next window, or `no window`.

## Maintenance Windows

A maintenance window is a block of time you have agreed with a tenant. Ordo stores it and lists it. It changes nothing by itself; features that need it read it.

```
# Once, for two tenants.
ordo windows set --id upgrade --only spc_a,spc_b \
  --starts 2026-11-20T02:00Z --ends 2026-11-20T04:00Z --message "Upgrade. Back by 04:00."

# Sundays 02:00 to 04:00 UTC, for every tenant but one.
ordo windows set --id weekly --except spc_vip --cron "0 2 * * sun" --length 2h \
  --message "Weekly upkeep."

ordo windows skip weekly --id freeze --starts 2026-12-20T00:00Z --ends 2027-01-04T00:00Z \
  --reason "holiday freeze"
ordo windows unskip freeze
ordo windows list                           # every tenant
ordo windows list spc_a                     # the windows that cover spc_a
ordo windows delete upgrade
```

- **When:** a range (`--starts`, `--ends`), or a standard 5-field cron in UTC with a `--length` (`2h`, `90m`, `1h30m` or seconds). Times are written `2026-11-20T02:00Z`.
- **Who:** `--all` tenants, `--only` the tenants named, or `--except` the tenants named. The rule is stored, so a tenant created later is in `--all` and `--except` windows.
- **Message:** any text, markdown included, at most 2,000 characters (`windows.max_message_chars`). Ordo never renders it.
- **Id:** `--id` names the window, and setting it again replaces it. Without `--id` one is made (`win_...`).
- **Checks:** a range ends after it starts. A cron has 5 fields that parse and gives a time within 8 years. Its length is above 0 and shorter than the closest two of its times, so two never overlap. It gives at most 20,000 times (`windows.max_times_per_window`) in the 24 months the list covers, about once an hour. A window lists at most 1,000 tenants (`windows.max_tenants`). A skip's reason is at most 500 characters (`windows.max_reason_chars`), and an id 64 (`windows.max_id_chars`).
- **Skips** suppress a cron window's times that start inside the skip's range. A range window has none; delete or replace it.
- **The list** covers 12 months back to 12 months ahead (`windows.list_months`). A cron window is listed as each time it gives. A skipped time stays in the list, marked with the skip. The list holds at most 100,000 times (`windows.max_times`) and says when it was cut.
- **Every cap above is a setting** (owner, 2026-11-25). Each is stored in Ordo beside the version settings. Change one with `ordo versions set windows.<name> <n> --reason "..."`, or `--clear` for its default. `ordo versions settings` prints them under `WINDOWS`. A value out of range is refused, naming the setting and its range. A window refused by a cap names the cap.
- A tenant named that does not exist, or was reaped, is refused by name. Erasing a tenant removes it from every window that lists it. An `--only` window whose last tenant was erased covers nobody until you delete it.
- Each goes through the door only (`--host --token --space`), deployment owner only: `std.deployment.windows`, `setWindow`, `deleteWindow`, `skipWindow`, `deleteSkip`.

## Every tenant's database follows the program

With one database per tenant, an update has to reach each person's database as well as the deployment's own. It does, in three ways.

- **An apply through the door** (`ordo apply --host`, `std.deployment.apply`) applies the change to the deployment's own database and then to each tenant database, 8 at a time and 20 seconds each, before it activates. Safe additive changes land. Anything else is refused by name with nothing sent to that database. The answer carries a `tenants` line: how many were brought forward, how many were already there, and each database that was held with the reason. One database that is down or slow does not fail the apply and does not hold back the activation. A staged apply (`--no-activate`) touches no tenant.
- **A program applied to one database** (`ordo apply --direct`, which `examples/notes/dev/serve.sh` uses) reaches no tenant's database by itself. Each replica notices the swap and brings every tenant database forward within seconds.
- **A tenant that was down, or was created from the previous version,** is found by the same catch-up, once at boot and then on a tick (`ORDO_TENANT_CATCHUP_SECS`, default 15).

The catch-up brings a database to the **active** version. A tenant pinned to another version (see "Versions and pins" below) is not brought forward. Its database must already hold that version's shape, and each node checks it the first time it opens the tenant. A database that lacks something the version declares keeps that tenant closed. `/health/ready` names the first thing missing and the fix: pin it to a version its database serves, or activate that version so its database is brought forward.

Until its database has followed, a tenant is closed. The person who calls it is told: "space `...` is closed for a moment while its data is brought to the current version of the app." `/health/ready` lists the tenant under `quarantined` with the versions involved. The log says `tenant catch-up: ...` when one is moved or held.

**A field the program stopped declaring** is left in the tenant's database, as it is in the deployment's own: no column is deleted, and the database records that it is at the new version. **A change a tenant's data cannot take** (a `unique` over duplicate values, or a constraint over a table that holds rows) keeps only that tenant closed. `/health/ready` gives its reason, for example `Bringing it forward was refused: not_class_a: ...`, and it is not asked again until the next version or a restart. The deployment owner decides what to do, for example by changing the program.

## Hot Swap

When `ordo apply` or `ordo rollback` activates a new version, each node independently loads it, runs the load gate, and either begins serving or stays on the old one. There is no restart and no drain. Requests in flight keep running on the version they started with; new requests see the new version.

A swap must pass shape verification because the gate runs on every swap, not only at boot. If the database schema has drifted since the last deploy, the swap refuses and the node keeps serving the old version. This is not a failure. It is how you learn the database state and the serving program disagree.

A node can serve more than one version at once. The active version is the one an activation installs. Each tenant is served the version it is pinned to, which is the active one unless it was moved (next section). A version served beside the active one passes the same compile and gate. Its live check is made against each tenant's own database, not the deployment's.

## Versions and pins

- **A pin** is the version one tenant is served. `$spaces.version` holds it, in the control database, with an epoch that grows by 1 on every change. `$pins` keeps every change: from, to, epoch, who, why, when.
- **The active version** is where new tenants start (unless `versions.new_tenant` names another) and where an activation moves every tenant.
- **A new tenant gets its own version's tables.** With `versions.new_tenant` set, each node keeps that version loaded, and a new tenant's database is made in its shape. A beta that adds a table works for its tenants at once. A node still loading it refuses the create for a moment, nothing made, and the identical call lands once it has. The catch-up leaves such a database alone; it is on its pin, not behind.
- **An activation moves every tenant at once**, a tenant you pinned elsewhere included, unless `rollout.strategy` is set (next item).
- **Rollouts** (`plan-versions.md` §3.7). A rollout moves tenants to a stored version a batch at a time.
  - Start one: `ordo rollout start <version> [--strategy rolling|all|canary|group|query] [--batch-interval 5m] [--window 1h] [--failure-threshold 1] [--deployment-space first|last] [--batch-size <n>]`. With `rollout.strategy` set, `ordo apply` starts one itself and returns when it starts.
  - **A first stage, then the rest** (increment 10c). `canary` moves `--canary-count` tenants at random (default 1). `group` moves `--group a,b`. `query` moves the tenants `--query` selects, in `--order`, a batch at a time. The rest then roll once the first stage has been healthy for `--canary-wait` (default 1h).
  - **Healthy** means server faults (5xx answers) stay under `--health-error-rate` (default 1%) of the moved tenants' calls, counted by every node. An unhealthy first stage pauses the rollout. `resume` moves the rest anyway; `abort` stops it.
  - **A query** is an Ordo condition over the tenant facts: `tenant`, `name`, `version`, `createdAt`, `ageDays`, `members`, `requests`, `writes`, `personal`, `ownDatabase`, `paused`, and `rows.<entity>`. Example: `--query "members < 5 and not personal" --order "members asc"`. `--limit <n>` keeps the first n: `--query true --order "requests asc" --limit 5` moves the 5 least used first. It reads nothing else and writes nothing. A tenant's own database is read for its members and rows; one that cannot be read gives no value.
  - **Share partners** (`--share-partners`, or `rollout.share_partners on`): a tenant that holds an open grant to a member of another tenant moves in the same batch as it.
  - **Told**: every pause and the finish are on the deployment's stream. `--alert-channel mail:<address>` (or `rollout.alert_channel`) also mails that address.
  - Follow it: `ordo rollout status`. It names each tenant that waits, failed or was skipped, and why.
  - Control it: `resume`, `skip <tenant>`, `retry <tenant>`, `abort --reason "..."`, `finish`, `hold <tenant> --reason "..."` or `--clear`. Each is a door op, `std.deployment.rollout.*`, with no reauth, and one entry on the security stream.
  - One rollout runs at a time. A second, and an activation, are refused naming `ordo rollout status` and `ordo rollout abort`. One tenant may still move on its own (`ordo versions pin`), and the rollout then skips it.
  - The deployment's own space moves first, like a tenant, or last with `rollout.deployment_space` `last`. The active version changes only when the rollout finishes: sign-in and new tenants follow it then.
  - A rollout does not finish while the deployment's own database lacks tables or columns of the target. It stays open and `ordo rollout status` says why. `ordo evolve --from <active> --to <target> --run` brings the database there. `ordo rollout set rollout.end_when_behind warn --reason "..."` finishes it anyway, with a warning in its reason and on the alert channel.
  - A tenant outside its maintenance window waits, and so does a held one. A tenant whose database cannot be reached waits; it is never failed.
  - `rollout.failure_threshold` failed tenants pause the rollout. A failed tenant serves its old version. `retry` or `skip` it, then `resume`.
  - `abort` stops new moves. Moved tenants stay; `ordo rollback` moves them back.
  - `retry <tenant>` with no rollout reopens a tenant's refused move for the catch-up.
  - The settings are stored in Ordo beside the version settings: `ordo rollout settings`, `ordo rollout set <setting> <value> --reason "..."`. Every node runs the worker every `ORDO_ROLLOUT_TICK_SECS` seconds (default 5); one node leads each turn under a lock, and another goes on when it dies.
- **Move one tenant now:** `ordo versions pin <tenant> <version>`. A version is its name or `#n`. A revoked version is refused. Through the door it is `std.deployment.pin`, deployment owner only. It asks no reauth, of a person or of a machine key, so you can move many tenants at once and your own system may drive moves (owner, 2026-11-05). A pin ends the tenant's open move, if it has one. The command then prints `dropped    its open move from <version> to <version> (phase <phase>)`, and the door's answer carries it as `droppedMove` (`from`, `to`, `phase`), or null.
- **See one tenant's version:** `ordo versions list --tenant <id>` prints its version, its epoch and every pin change. Through the door: `std.deployment.tenantVersion`.
- `ordo versions list` says, per version, how many tenants it serves, and marks the active one `active (new tenants)`.
- **How a node learns of a pin.** Every pin change notifies the nodes in its own transaction. A node then reads `$pins` from the last row it read. It also reads every pin again every `ORDO_PINS_RECONCILE_SECS` seconds (`pins.reconcile_interval`, default 30), so a missed notice costs at most that long.
- **Loading.** A node loads every version a pin names at boot and when a pin first names it, one at a time (`versions.max_concurrent_loads`). A request never starts a load. A tenant whose version is still loading answers "closed for a moment" and the same request lands once it has.
- **Which versions stay loaded.** Each is a setting stored in Ordo, set with `ordo versions set <name> <value> --reason "..."` (owner, 2026-11-25: no number is hard coded).
  - `min-residency`, default `10m`: a version stays loaded this long after its last tenant moves off it, so a quick move back finds it loaded.
  - `idle-evict-after`, default `30m`, or `off`: a version beside the active one that served nothing this long is unloaded. The next signed-in request for one of its tenants loads it again and waits up to `wake-wait`, default `5s`. Past that it answers `server_busy` with `Retry-After`, which the SDK retries.
  - `max-loaded`, default `8`: the most versions one node holds, the active one included.
  - `at-capacity`, default `evict-idle`: at `max-loaded`, the least recently used version that has been loaded for `min-residency` is pushed out, and loads again when one of its tenants is asked for. The load is refused only when none can go. `refuse` always refuses the load; the version's tenants stay closed on that node until you raise `max-loaded` or move them.
  - `memory-budget`, default `512MB`: the memory a node gives per-tenant views across its loaded versions.
  - `max-concurrent-loads`, default `1`: versions one node compiles at once.
  - A refused value names the setting, its form and the command.
- **How long a move soaks.** `ordo versions set soak.length <length>`, default `7d`, `0` to close at the switch. A rollout's moves soak this long, and so does a move with no `--soak` of its own.
- **The pin fence.** Each tenant's own database records the newest epoch any node wrote under (`$pin_fence`). A node whose pin is older, or that has read none, has its write refused, reads the pin again and writes once more. The caller sees one answer. An upload is the exception: it answers "try again", because its bytes were spent, and the SDK sends it again.
  - An import and a clone write under the pin they began with, so a move fences them too. An import that is stopped says how many rows it wrote. When the move has ended, move the space back with the command the refusal names (`ordo versions pin <tenant> <version>`, or `ordo evolve` when the move converted amounts). Then send the same bundle under the same name. Sent before that, it is refused (`space_not_empty`) and no pin moves.
  - While a step converts amounts, a read on the version before is answered nothing (`503`, retried) and never a wrong amount. An export on that version is refused until the move ends. A list read page by page starts again after a move that converts amounts (`version_skew`).
  - A node that is refused reads the pin again once for that fence. After that the pin stream tells it, at the latest within `ORDO_PINS_RECONCILE_SECS`.
- **A tenant that stays closed after a stopped move.** A move that converts amounts closes the tenant until its version matches them. If the process dies or a later step is refused, run the same command again: `ordo evolve --tenant <id> --to <version>`. It ends the step that was cut off, its indexes included, and opens the tenant on the version its amounts are at, even when a later step stops again. The answer names what stopped it and the command.
- **Which moves wait for a maintenance window.** A move off a revoked version (above) and a rollout's move. An activation and a pin move a tenant at once, whatever its window says.
- **The version settings live in Ordo**, not the environment (owner, 2026-11-05). They are stored in the control database with who set each, when and why. Every node reads the one stored value.
  - Read them: `ordo versions settings` (or `std.deployment.versionSettings`, or the console's Deploys screen). It prints each and the recent changes.
  - Change one: `ordo versions set <served|minimum|new-tenant> <value> --reason "..."`, or `--clear` for the default. Through the door: `std.deployment.setVersionSetting`. You, or your own system with a machine key that has the `deployment` grant. No reauth is asked below `ORDO_SECURITY_LEVEL=high`.
  - A change is checked before it is kept. A refusal names the setting, the value and the command that fixes it.
  - A change reaches every node at once, on the same notice as a pin, and at the latest on the next reconcile tick.
- **Which versions stay served** is yours to set. `in-use`, the default, serves every version a tenant is pinned to. A list, such as `ordo versions set served '#4,#5'`, serves only those beside the active version: a pin or move target outside it is refused, naming the value to add. A list that leaves out a version tenants are on is refused the same way.
- **The oldest version a tenant may stay on:** `ordo versions set minimum '#4'`. Tenants below it move in their maintenance window, or on demand (`ordo versions move`), as off a revoked version. Nothing is pinned, activated or started below it. A minimum above the active version is refused.
- **The chain of environments** (dev, staging, production) is declared on each deployment. A deployment that registered nothing is production, with no action from you. Register one: `ordo environments register dev --reason "..."`. It goes before this deployment's own, or at `--position <n>`. Read the chain: `ordo environments list [<name>]`. Through the door: `std.deployment.environments` and `std.deployment.registerEnvironment`. A command that names an environment not registered is refused, and the refusal names `ordo environments register <name>`. Say which one a deployment is: `ordo environments set-own <name> --reason "..."`. Remove or rename one: `ordo environments remove <name>` and `rename <name> <new>`, each with `--reason`. The deployment's own cannot be removed, and neither can one a stored promotion names be removed or renamed.
- **Where the step before answers** is recorded on the next step: `ordo environments door dev https://dev.example.com system --handle dev --reason "..." --host <staging>`. The address is that deployment's door, `system` is its own space (its `ORDO_SPACE`), and `--handle` is its handle at the identity service (its `ORDO_IDENTITY_DEPLOYMENT`). Plain `http://` is taken only to loopback, unless `ORDO_PROMOTION_PLAIN_HTTP=on`. `--clear` forgets it.
- **Promoting a version** goes through the target: `ordo promote <version> --reason "..." --host <target>`. The target reads the version from the step before itself, as you: the CLI asks your `ordo login` sign-in for a token for the step before's handle (or takes `--from-token <t>`) and hands it to the target, which sends it there once and keeps nothing. Sign in to both through the same identity service, as an admin of both; no machine key is involved. The target refuses a version the step before has not activated, files that differ from what it recorded (naming the file), a step before that read someone else, and its own missing secrets, external entities and `reader` roles, before it stores anything. The promotion is recorded in `$promotions` and on the security stream. Every step after the first (staging and production) pins only versions that arrived this way; versions stored before the first environment was registered still count. `ordo environments set skip-staging on --reason "..."` makes a promotion past staging read from the step before it.
- **`ordo apply` goes to dev**, the first step of the chain. A deployment that registered nothing is its own first step, so it applies as before. On staging or production it is refused, naming dev's address and `ordo promote`. `ordo apply --env <name>` refuses a name that is not registered or not this deployment.
- **Where new tenants start:** `ordo versions set new-tenant <version>`, such as a beta. A version not stored, revoked, or outside the served list is refused.
- **Upgrading from the environment variables.** `ORDO_VERSIONS_SERVED`, `ORDO_VERSIONS_MINIMUM`, `ORDO_VERSIONS_NEW_TENANT`, and since 2026-11-25 `ORDO_VERSIONS_MAX_LOADED`, `ORDO_VERSIONS_MEMORY_BUDGET` and `ORDO_VERSIONS_MAX_CONCURRENT_LOADS`, are read once. On the first boot after the upgrade, a value set there is stored, if nothing is stored yet, and the log says the variable is now ignored and can be removed. Each later boot while it stays set logs that it is ignored. A value the checks refuse is not stored; the log says why, and the boot goes on.
- **A stored problem never stops a boot.** If a stored setting no longer fits what is applied, boot logs it, naming the setting, and serves on (owner, 2026-11-02: an upgrade never stops a running deployment).
- **Per-node health.** `/health/deploy`, read with the deployment owner's token, lists each node with `alsoServing` (versions served beside the active one), `newTenant` (`versions.new_tenant` as that node last read it), and `notLoaded`: each version a pin names that the node could not load, with why. Their tenants are closed on that node until it loads. `loading` lists the versions the node is loading now, apart from the ones it serves.

## Rotating Keys

Every credential has a runbook in [Rotating credentials](howto-rotating-credentials.md).

`ordo keys rotate` and `ordo keys destroy` need no restart. [How to Use Sealed Fields and Key Custody](howto-custody.md#key-rotation-and-crypto-erasure) has the commands.

- **How a server learns of it.** The change notifies every server as it commits. Each server also reads all wrapped keys again every `ORDO_KEYS_REFRESH_SECS` (30 s, from 1 to 3600), so a missed notice costs at most that long.
- **Values from another server.** A server that meets a value under an epoch it does not hold reads the keys again once before it refuses the value.
- **If the read fails.** The server goes on with the keys it holds, logs `keys: not read again`, and tries at the next refresh. Once its keys are older than `ORDO_KEYS_MAX_AGE_SECS` (300 s) it still opens what is stored, and refuses to seal with `server_busy` until a read works, and the same request can be sent again. Raise the setting, up to a day, to seal through a longer outage.
- **If the notice connection is lost.** The server opens it again, logs `notices: listening again`, and reads everything it may have missed: keys, deploys, tenants, pins and members. No restart is needed. What it could not read is tried again until it can. `ORDO_LISTEN_CHECK_SECS` (5 s) sets how soon a silent, dead connection is found, and `ORDO_LISTEN_RETRY_MAX_SECS` (30 s) the longest wait between tries.
- **`ordo keys destroy` is safe in a script.** It can run straight after a re-seal, with no pause of your own, because it makes these checks itself, in this order:
  1. It asks every server to read the keys again, and waits until each one says it has. A server that is starting reads the keys once more before it seals anything.
  2. For a tenant with its own database, it tells that database to refuse writes under the old epoch. If it then destroys nothing, it takes that back. After one that was killed, `ordo keys status` shows that it is still held, with the `ordo keys clear-fence` line that clears it.
  3. It waits for every transaction that was open at that moment to end, in the control database and in the tenant's.
  4. It locks the key, counts what is still sealed under it, and deletes it only if that is nothing.
- **When it refuses.** It exits 1, destroys nothing, and names the servers or the database processes in the way. It says what to do for each: restart or stop a server that answers, let a transaction finish, or give a longer wait with `--wait-secs <n>`. Then run it again. The wait is `ORDO_APPLY_WAIT_SECS` (300 s) unless you give one. `--no-wait` checks once.
- **After a server was killed.** Its row stays, and a new pod has a name of its own, so a restart does not clear it. The command waits until that server is sure to have stopped sealing: a heartbeat plus `ORDO_KEYS_MAX_AGE_SECS` (305 s) after its last sign of life, and `ORDO_KEYS_STOP_SLACK_PERCENT` (2) on top, because the clocks of 2 machines differ. That is 312 s at the defaults. The refusal says how many seconds are left. A machine that was suspended counts that time too, by its wall clock. One case is not covered: a virtual machine that was frozen and whose clock is not set right when it goes on. Do not resume one from before a `destroy`: stop it, and start a new server. A server that stopped in the ordinary way removes its row and is not waited for.
- **A server that cannot write its row.** `ordo keys destroy` finds servers by their row in `$nodes`. So a server seals only for as long as its last row says, even if it can still read the keys: one heartbeat plus `ORDO_KEYS_MAX_AGE_SECS` after it wrote that row. A server that has just started seals nothing before its first row. Without a row that is new enough:
  - Every write that seals a value answers `server_busy` and says why. The same request can be sent again. Reads and writes that seal nothing go on.
  - The metric `ordo_sealing_stopped` is 1. It is 1 too when the keys are too old. Set an alert on it.
  - The log says once that the row is not written and why, once that the server stopped sealing, and once that it seals again.
  - **What to do.** Look for `its row in $nodes was not written` in the log. Give the server's database role INSERT and UPDATE on `$nodes` in the control database, free its disk, or restore the connection. The next heartbeat (`ORDO_NODE_BEAT_SECS`, 5 s) ends it, with no restart.
- **Values sealed earlier.** An upload, a stored secret, an authenticator enrolment or a chunk of a backfill checks as it is stored that its key still exists. If the key was destroyed it stores nothing, and the same request can be sent again.
- **What Ordo keeps sealed for itself.** Stored secrets, authenticator secrets, tenants' sign-in connections and the deployment's own signing, rehearsal and clone keys are moved by the re-seal like any other value. `ordo keys status` counts them by table: the sign-in connections, which are in the tenant's own database, under `connections`, and the others under `own`. The authenticator secrets and the key that signs the security log are under the space `system`, so rotate that one too. `ordo keys destroy` refuses while any is left, and names the table. If one opens under no key at all, the pass moves the rest and ends `blocked`. `ordo keys status` names the row and says how to replace it. Then run `ordo keys reseal`. `ordo keys status` without `--space` names every space with a blocked pass.
- **What `ordo keys status` cannot count.** It prints `?` for the rows of a tenant whose own database does not answer, or whose version this deployment does not store. It says why, and never calls such an epoch `destroyable`. Keep every epoch of that tenant until its database can be read. It also names each column that the version of the rows does not declare and that holds values which look sealed under the epoch, such as one a change is still filling. The re-seal moves those that are sealed. If some stay, `ordo keys destroy` refuses until that change is finished or the column is pruned.
- **During an upgrade.** `ordo keys destroy` for a tenant with its own database refuses while a server of an older Ordo runs, and names it. An older Ordo cannot read a pass over these values. While one still runs, its `keys.reseal` job may fail and is tried again. Nothing is lost, and the job goes on once every server is new.
- **After `ordo keys rewrap-master`.** Running servers keep working with the master key they started with, and still follow rotations. Give them the new master before their next restart. A tenant made after the re-wrap opens on them only after that restart.

## Health Endpoints

**`/health/live`**: process liveness.
- Always returns `200 OK` with `{"status": "live"}`.
- Never consults a dependency. A health check that depends on the thing it probes causes one outage to become two.

**`/health/ready`**: readiness to *accept and run a deployment*, not
"is a program running" (owner-ruled 2026-09-20, 17t). A platform's job is
to receive programs, so a correctly configured deployment with **none
applied yet** answers `200`, the same as one serving traffic. Whether a
program is active is reported in the body, never in the status code.
Point a Kubernetes readiness probe at this endpoint (see
`docs/deploying.md`).
- Returns `200 OK` when every check below passes:
  - `database`: a pooled `SELECT 1` round trip.
  - `custody`: this deployment's own space opens under the configured
    key provider.
  - `config`: the *live* program's required configuration is present.
    Everything the binary refuses to boot without (token key, page key,
    master key, `ORDO_PG_*`) cannot be missing here; the one thing a
    **swap** can change after boot is whether the live program declares a
    non-inline `blob` field with no store attached, so that is what this
    asks.
  - `workers`: the 4 lists the door answers from are fresh: ended sessions,
    members, paused tenants and second-step levels. A list is stale past
    `ORDO_SESSIONS_STALE_SECS`, `ORDO_MEMBERS_STALE_SECS`,
    `ORDO_PAUSES_STALE_SECS` or `ORDO_SECOND_STEP_STALE_SECS` (300 s each by
    default), and from the start when the boot could not read it. A stale
    replica fails this check only while another replica serves: ready by
    every other check, with all 4 lists fresh. A process whose
    `ORDO_WORKERS` leaves one of the 4 refresh workers out never counts as
    one, nor does one with `ORDO_TAKES_TRAFFIC=off`. If no other serves, this one keeps serving and `/health/deep` says
    `degraded`. `ORDO_SERVE_WHEN_STALE=on` keeps it
    serving in every case. Any other failing worker is named here and fails
    nothing. A process with no supervisor passes.
  - `deploy_path`: the database role this deployment connects as can
    create tables (`has_database_privilege(..., 'CREATE')`), which is
    what a first `ordo apply` needs to do.
  - `continuity`: the **control plane's own** space accounts for its
    history. A tenant whose chain has moved backwards is quarantined and
    named in `quarantined` below without touching this check or the status
    code (17aa): a tenant's data state never decides whether the
    deployment is ready, because the deployment staying up is what lets
    you record the restore that lifts the quarantine. An in-memory read,
    no I/O.
- Returns `503` with `{"status": "not_ready", "failed": [...], "checks":
  {...}, "program_active": bool}` if any check fails. `checks` gives one
  line per check, in `/health/deep`'s style, enough for a deployment owner to
  see *why*, e.g. which `entity.field` has nowhere to put its bytes,
  without a credential's value, a host, or a port.
- `program_active` is always present, in both the ready and the not-ready
  case: whether the live registry has at least one op. It is a fact about
  the program, independent of readiness.
- `quarantined` is always present too, and is a fact in the same category:
  an array of `{"space": ..., "reason": ...}` naming the spaces this
  deployment is holding closed and what it found in each. An empty array is
  the ordinary answer. A non-empty one on a `ready` deployment means every
  other tenant is being served and the named ones are not. See **The
  restore procedure** for what to do about it. The reason is the continuity
  finding: which record the chain no longer reaches, and from which
  database.
- Named by check (`"database"`, `"custody"`, `"config"`, `"workers"`,
  `"deploy_path"`, `"continuity"`), never by host or port. This is all an unauthenticated
  caller learns beyond what the check itself is about; a load balancer
  gets the signal it needs without credentials.

**`/health/deep`**: per-dependency detail.
- Access-controlled: requires a bearer token with the `platform.health.deep` capability.
- Returns `200 OK` with:
  - The deployment's key provider type (e.g., `TestProvider`).
  - Whether the database and key provider are reachable.
  - `database.busy`: `null`, or since when the database has been busy for the background workers of this server, and which ones. It appears after `ORDO_WORKER_BUSY_RAISE_SECS` (60 s by default), with one line in the service log that starts `database busy:`. A second line says when it is over. `status` is `degraded` meanwhile. `/health/ready` has no such entry, and its own database check is unchanged.
  - `stale_lists`: each list the door answers from that is past its age, with `list`, `job`, `age_secs`, `limit_secs`, `setting` and `reason`. `age_secs` is `null` for a list that was never read since the boot. Empty is the ordinary answer. The deployment's security events have a `door-list` entry when a list goes stale and one when it recovers. Between the 2, that replica may have served somebody who was signed out or removed elsewhere.
  - `identity_keys`: the key set this replica verifies deployment tokens with, `null` with no identity service. `service`, `keys`, `changes` (the service's count of keys made and retired), `age_secs` (since the service last confirmed the set), `last_check_worked_at`, and `last_error` with its `class` and `at`. `store_last_error` is the same for the copy in the database, `null` once a write works; until then `warnings` has an entry. Until the first check after a start works, `age_secs` is `null` and `stored_copy_from` is when the copy in use was written. Past `ORDO_IDENTITY_KEY_AGE_WARN_SECS` (60 s by default), or with no check since the start, `warnings` has an entry. `status` and `/health/ready` are unchanged: the replica serves on with the keys it holds, and a key retired since is still accepted there.
  - `status` is `degraded` while a list is stale, or a worker is failing on this replica or on any other live one.
    - A worker is failing once it is `quarantined`, and for `ORDO_WORKER_SETTLE_SECS` (300 s by default) after it works again.
    - It is also failing while a tenant it set aside was refused more than once. One it has `given_up` on does not count: that is in the security events, and it is still tried slowly.
    - None of these takes a replica out of traffic.
  - `replicas`: each live replica, with `node`, `seen_secs_ago` and `jobs`. `jobs.leader` says which one leads, and `jobs.can_lead` which of the leader's workers each runs. `jobs.holds_off` is a replica that left the lead to the others, and `jobs.gave_away` the workers it did so over. `jobs.failing` lists its failing workers with `job`, `failing_since_secs`, `tenants` and `reason`. `jobs.all` has every worker it runs, as of its last beat: `state` (`running`, `waiting`, `standby` for a leader's worker on another replica, `retrying`, `quarantined` or `stopped`), `owed` when a pass that was due is still to be done, `last_success_secs`, `last_failure_secs`, `last_error`, `failed_in_a_row`, what the worker `does` and what stops `while_down`. So any replica tells you about all of them. `jobs` is `null` for a replica on an older version.
  - Each worker's own counts under `workers`. `busy` is how many of its passes a busy database turned away. Those are tried again, are not in `failures`, and never quarantine the worker. A pass that failed while the database was away or read-only is in `failures`, and does not count toward quarantine either.
    - `quarantined` is `true` for a worker that failed `ORDO_WORKER_QUARANTINE_AFTER` times in a row (10 by default). It keeps trying, each wait twice the one before, up to `ORDO_WORKER_RETRY_MAX_SECS` (900 s by default). `reason` is the last error, `failing_since_secs` when the failures began and `next_try_secs` when it tries next, both in Unix seconds. One pass that works clears all of it. The service log has a line for each slow try and one when it works again. **You need no restart.** Mend the cause and wait for the next try. With `ORDO_WORKER_RETRY_MAX_SECS=0` the worker stops instead, `enabled` is `false`, and only a restart starts it. The 4 workers that re-read the lists the door answers from never stop.
    - `not_done` lists the tenants a worker set aside because their own work fails: `space`, `since_secs`, `next_try_secs`, `reason` and `given_up`. The other tenants are served. Each is tried again up to every `ORDO_WORKER_TENANT_RETRY_MAX_SECS` (60 s by default). It is absent when there are none. A fault of the deployment's own database is not a tenant's: the worker itself fails, with the reason.
  - The current program version and op count.
  - Shape verification status: which ops were verified, which have no result shape (writes, deletes), which could not be posed to the database, and any live-schema drift.
- If drift is present, the deployment is serving but the database schema does not match what the program asserts. This happens if a deployment was pinned (booted directly without a registry) and later the database drifted, or if a schema change was applied after the program was deployed.

### A worker that keeps failing

- **On the console.** The Health page has a section "Background jobs". It lists first each job that keeps failing: on which replica, the cause, what has stopped, when it tries next and what to do. Below it is a table of every job for each replica. The jobs this deployment does not run are at the end, with the setting that turns each off.
- **On the leader.** Some workers run on one replica only, the leader. When such a worker is quarantined there, the leader gives the lead to another replica that runs the same workers, and stays out for up to `ORDO_LEADER_STEP_DOWN_SECS` (60 s by default). If no other replica takes the lead, it takes it back sooner. It does so once for each worker, and only a replica that really took the lead uses that up. When another replica is in the way, `supervisor.leadership.kept_because` in `/health/deep` names it: it does not run all of the leader's workers, or it is of an older version. The deployment's security events have `leadership-given-away to <replica> over <worker>`, or `leadership-not-taken over <worker>`. If the worker fails on every replica, the lead moves once from each and then stays. The worker then has `gave_lead_away` and `quarantined` on the leader, and is tried slowly until it works.
- **A pass on a schedule.** A daily or hourly pass that fails is tried again after a short wait, and not a period later. A replica that stops, or loses the lead, leaves the pass due for the next one.
- **A deleted tenant's database that cannot be dropped.** The deployment's security events have `deleted-tenant-database-not-dropped <tenant>` when it starts and `deleted-tenant-database-dropped <tenant>` when it is done. A change of leader meanwhile writes the first one again. The tenant is under `not_done` of `tenant.erased` meanwhile. A deleted tenant's attestation destination that is left is removed the same way, and is then in the events as `deleted-tenant-destination-removed <tenant>`.
- **A process that only runs jobs.** A stale replica leaves traffic when another replica is ready and holds the 4 lists fresh. It does not matter whether that one has had a request. So set `ORDO_TAKES_TRAFFIC=off` on a process that no request is routed to, unless its `ORDO_WORKERS` already leaves out one of the 4 refresh workers. Otherwise the only replica people reach may leave its traffic to it, and nobody is served. The replica that left names the one it left to in its log, in the security events (`left-traffic`) and in `/health/ready`.

### Scheduled runs that were missed

- A scheduled run that no server started within 300 s of its time (`ORDO_TRIGGERS_CLOCK_LATE_SECS`, 0 to 86400) is recorded as skipped and is not run late. Within that time it still begins.
- It is a row in `$routineskips` with a `count` and the reason `missed`, or `late` when the server was up and its clock came too late, kept 90 days (`ORDO_ROUTINE_SKIPS_RETENTION_DAYS`).
- `howto-routines.md`, "Missed runs", says how to see them and how to replay one.

## Metrics

`/metrics` returns Prometheus text exposition format. It is access-controlled: requires the `platform.metrics` capability.

**What is exposed:**
- `ordo_denials_total{space, principal, principal_kind, op}`: failed access checks by space and principal.
- `ordo_key_release_total{space, purpose}`: how many times data was unsealed by purpose (for audit).
- `ordo_shape_verification_failures_total`: times the load gate refused a registry.
- `ordo_invalidations_total{source}`: staleness signals published.
- `ordo_worker_runs_total{worker, outcome}`: passes of the background workers. `outcome` is `ok`, `error`, `panic`, or `busy` for a pass a busy database turned away.
- `ordo_worker_tenants_set_aside{worker}`: how many tenants a worker set aside because their own work fails.
- `ordo_worker_failing{worker}`: 1 while the worker counts as failing on this replica, else 0.
- `ordo_worker_database_busy_raised_total`: how many times a busy database was raised.
- `ordo_metrics_series_dropped_total`: series refused by cardinality cap (if principals or ops exceed the limit).
- Histograms: `ordo_chain_append_lock_wait_seconds` (time blocked on the per-space advisory lock), `ordo_chain_append_seconds` (time inside the append critical section), and `ordo_op_duration_seconds{op,outcome}` (per-op service latency), all on a shared bucket ladder.

**What is NOT exposed:**
- No traces. OpenTelemetry spans are documented but not emitted.
- No structured logs.
- No push, no exporter, no aggregation across replicas. Counters and histograms reset when the process restarts.

Per-replica counters are summed by the scraper for a deployment-wide rate. One alert rule exists: `ordo_denials_total` over a threshold (set via `ORDO_DENY_ALERT_THRESHOLD`).

## Usage Metering

Off unless `ORDO_USAGE_LEDGER=1`. On, two tables in the control database
answer "what did this deployment serve": `$usage_replica` (requests by
cost class, rows returned, worker runs, one row per space per period per
replica, written by every replica's own `usage.flush` worker) and `$usage`
(writes and rows written from the command log, bytes from
`$sealedpayload`, `$blobref` and the live schema, one row per space per
period, written once a period by the leader's `usage.rollup` worker).
`bytes_rows_estimated` is the one estimated column: it comes from
`pg_class` statistics (`pg_relation_size`/`reltuples`), not an exact `SUM`,
because counting every entity table's row bytes exactly would mean a full
table scan per space per rollup. Every other byte and count column is
exact.

The class counted is the effective class the request ran at (a refinement
on a costlier field raises it above the op's registered class), the same
one the observed-cost numbers record. The columns are unchanged. Rows
written before the owner's 2026-10-23 ruling used the declared (registered)
class instead.

`usage.flush`'s cadence (`ORDO_USAGE_FLUSH_SECS`, default 60 seconds) and
`usage.rollup`'s (`ORDO_USAGE_ROLLUP_SECS`, default one hour) are both
configuration, and both reject a malformed or zero value at boot rather
than silently falling back. `docs/deploying.md` §8c states the trade each
one makes: a shorter flush costs one write per replica per interval and
loses less of a crashed replica's counters; a shorter rollup gives fresher
quotas and dashboards at the cost of more `$usage` rows.

A space's usage over `[from, to)` is `ordo_exec::usage::between`, summing
`$usage` and `$usage_replica` rows in that window: the read a quota check
or a billing report uses. The `GET /usage` route below serves this read
to a caller allowed `platform.usage`, and nothing else exposes the two
tables.

## Quotas

17n M2. Off exactly when metering is off: `ApiState.quota` is `PgQuotas`
when `ORDO_USAGE_LEDGER=1` and `NoQuota` (always `Within`) otherwise, so
turning on the ledger is also what turns on quota enforcement. There is
no second switch to remember. A space with no configured limit is never
refused either way.

**Configure a limit with `ordo quota set`, not an environment variable.**
A limit is per-space and changes without a restart, which a variable
cannot do:

```
ordo quota set --space <s> --quantity <requests|rows_returned> \
  --limit <n> --grace <n> --period-secs <n> --host <h> --home <deployment space>
ordo quota show --space <s> --host <h> --home <deployment space>
```

Both go through the door (`std.deployment.setQuota`, `std.deployment.quotas`).
`--space` names the tenant, so the deployment's own space is `--home` (or
`ORDO_SPACE`).

v1 gates `requests` and `rows_returned` only. Both are counted at the
door as the request happens (M1a), so the quota is exact. `writes` is
counted from the command log at rollup (M1c) and a quota on it would
notice an overrun up to one rollup period late, which is a quota in name
only; it is 18i, on the post-deployment roadmap, per the owner's ruling
(`corpus-rulings.md`, `write-quota`, 2026-09-19). `ordo quota set` refuses
any other quantity by name, at exit code 2.

**A limit has a grace, and it is a soft limit by default.** Over the
limit alone warns (`ordo_quota_over_limit_total{space,quantity}`
increments) and the request still serves; over limit **plus** grace
refuses with `quota_exceeded` (429). A deployment that wants a hard stop
at the boundary sets `--grace 0`.

**The gate runs after the access check, and that ordering is load-bearing,
not incidental.** A quota refusal discloses that the space exists and is
over its plan; handing that to a caller with no membership in the space
would be the same enumeration the door's uniform `access_denied` exists
to prevent (§4.1 of `api-engine-design.md`). So `gate()` checks quotas
immediately after `check_access` and never before: a non-member of an
over-quota space is answered `access_denied`, identically to a non-member
of any other space.

**The check is synchronous and reads a snapshot, never the database on
the request path.** `quotas.refresh` reloads the snapshot as soon as
`usage.flush` has written this replica's own `$usage_replica` rows, and at
least every `ORDO_USAGE_FLUSH_SECS`. It builds the snapshot from `$quotas`
plus `SUM`s over `$usage_replica` for each configured `(space, quantity)`'s
own period, plus the live, not-yet-flushed counters `Metrics` is already
holding. A limit a replica's own traffic just crossed takes effect on its
very next request, not one flush interval later; a database outage cannot
become a door outage, the same trade `PgSessionRevocations` makes for the
deny list.

## Usage

17n M3, the read surface over M1's two tables. The command prints what the
route answers, one JSON record a line:

```
ordo usage --space <s> --from <secs> --to <secs> --host <h>
```

```
GET /usage?space=<s>&from=<secs>&to=<secs>
```

The route is access-controlled the way `/metrics` and `/security/alerts`
are: gated on the reserved op name `platform.usage`, checked against **the
deployment's own space**, never the `space` query parameter. `space=`
names whose usage to read, any tenant this process serves, and the
question "may this caller read usage at all" is answered once, for the
deployment, the same shape `/metrics` already has for principals and op
names.

Output is JSONL, one record per `(space, period_start)`: `schema` and
`method_version` (the counting method that produced the row, which can
predate a later change to what a column means), the `$usage` row's own
columns when the rollup has reached that period, `replicas` (one entry per
replica that flushed into it, with its own `requests`/`rows_returned`/
`worker_runs`/`state`), and `totals` summed across those replicas. A
period `usage.flush` wrote that `usage.rollup` has not reached yet still
gets a record: `replicas` and `totals` are there, the `$usage`-only
columns (`chain_from`, `writes`, the byte counts) are absent rather
than the period being dropped.

**Ordo meters. It does not invoice.** Pricing, plans, invoices, payment,
proration, credits, currency: none of that is here, and it is a boundary
rather than a backlog. This platform emits the facts a period actually
had; billing on top of them is a product somebody else builds, carrying
obligations (regulatory, financial) that no backend platform should absorb
on its users' behalf.

## Authentication

Off unless `ORDO_AUTH_METHODS` is set. Off is a legitimate shape: the
deployment verifies bearer tokens some other system minted, which is what
every Ordo deployment was until 2026-09-20. The startup census names the
four routes as unavailable and says which variable turns them on.

| variable | default | what it decides |
|---|---|---|
| `ORDO_AUTH_METHODS` | unset | comma-separated method names. `password` and `passkey` are served; any other name refuses the boot |
| `ORDO_SESSION_SECS` | `3600` | how long one token verifies |
| `ORDO_SESSION_MAX_SECS` | `43200` | the ceiling past which no refresh is granted, counted from the sign-in |
| `ORDO_AUTH_PROVISIONING` | `invite-only` | the **ceiling** on how open any tenant may make itself. `invite-only` allows the invitation way in and nothing wider. `auto-onboard` allows every way (open, provider, first-comer as well), and creates an account for an authenticator nobody invited. Each tenant then chooses within it, with `std.space.setAdmission` |
| `ORDO_AUTH_REGISTRATION_TTL_SECS` | `7776000` (90 days) | how long a sign-up is kept when no tenant admits the person, then removed with its links, passkeys and password. The startup log prints the value in use |
| `ORDO_AUTH_PASSWORD_PENDING_MAX` | `10000` | how many password challenges may wait unanswered at once, 10 to 1000000. Past it `/auth/begin` answers `429 too_many_attempts` naming this setting until some complete or expire (5 minutes). Each challenge id is 128 random bits |

Turning it on creates four tables in the control database at boot:
`$credential` (identifier, argon2id PHC string, `enrolled_at`,
`updated_at`), `$sessionrevocation` (session id, when it was revoked,
and the instant past which the row may be swept), `$principal` (id,
kind, display, `createdAt`) and `$authenticator` (authenticator id,
principal, `linked_at`). All four are safe in the database backup:
`$credential` holds no reversible secret, `$sessionrevocation` holds no
principal, no client and no behaviour, and `$principal`/`$authenticator`
hold the same directory a deployment owner could reconstruct from an invite
list.

**A store that cannot be opened refuses the boot.** There is no fallback
to the in-memory pair, because a deployment that authenticates people
until it restarts and then silently has no accounts is worse than one
that refused to start.

**The session length and the ceiling are a trade you own.** A shorter
token means a stale claim such as a presence stamp or a client id lives
less long, at the cost of a refresh round trip more often. A shorter ceiling
means a stolen token is worth less, at the cost of a ceremony more often.
A malformed or zero value refuses the boot rather than falling back, and
a ceiling below the token life refuses too, since it would make the
ceiling the real session length.

### What a logout costs, and what it does not

The door consults the deny list on **every** request: one lock read and
one set lookup, no I/O. The list is loaded when the process starts,
written through on every logout this process serves, and re-read on a
cadence. Nothing queries the database per request.

The consequence for more than one replica: a logout on one replica is
honoured by the others at their next refresh of the list, not instantly.
The window is bounded by that cadence and by the token's own expiry,
because a refresh reads the list on the way through, so a session cannot
be continued past the window whatever the door did in it. A
single-replica deployment sees a logout immediately.

`$sessionrevocation` is bounded by **logouts**, not by logins, and rows
are deleted at each session's ceiling. It is not a log and should not be
read as one: a row's absence means either "never logged out" or "logged
out long enough ago that every token was dead anyway".

### What is not built, and what a deployment owner should expect to hear about

There is no signup page, no email verification and no way to list a
principal's live sessions, by design: nothing records a session, only the
ones somebody ended. "Sign out everywhere" is `POST /auth/logout-all`, and
a person who has lost every passkey has the recovery paths in the next
section.

**The directory is durable (closed 2026-09-20).** Which authenticator
belongs to which principal is read from `$authenticator` on every login,
never cached, so a link or an onboarding is visible to the very next
request, including one served by a different replica. A principal id is
128 bits from the OS CSPRNG, never a counter, committed to `$principal`
with a uniqueness check rather than assumed unique: a colliding draw is
retried rather than minted. `ORDO_AUTH_UNSAFE_MEMORY_DIRECTORY` no
longer exists: there is nothing unsafe left in this path to gate.

### Reauths a tenant chooses

`ORDO_SECURITY_LEVEL` sets which situations ask a person for a reauth,
for every tenant. You may let each tenant change some of them for its own
space (owner, 2026-11-05). You choose which situations, and which way.
Nothing is exposed by default.

- **See what is exposed:** `ordo touches --host <h>`. It prints each
  situation, what the level asks, what tenants may change, and the recent
  changes with who made them and why. Through the door:
  `std.deployment.tenantTouches`. The console's Deploys screen shows the same.
- **Expose one:** `ordo touches expose membership raise --reason "..."`.
  - `raise`: a tenant may turn the reauth on where the level leaves it off.
  - `lower`: a tenant may turn it off where the level asks.
  - `both`: either way. `none` takes it back.
  - Through the door: `std.deployment.exposeTouch`. You, or your own system
    with a machine key that has the `deployment` grant. No reauth is
    asked below `ORDO_SECURITY_LEVEL=high`.
- **What can be exposed:** `export-import`, `membership`, `tenant-storage`,
  `approving-delegation` and `account-security` (a tenant's own sign-in
  providers and origins). Acts on the deployment, recovery, platform reads
  and a person's contact email never can; the refusal names them.
- **A tenant's owner sets it** with `std.space.setTouch {situation, touch}`,
  where `touch` is `on`, `off` or `default`. `std.space.touches` reads what
  is exposed, what the tenant chose and what is in force. A choice outside
  what you exposed is refused, naming the exposure. `ordo touches expose`
  changes it.
- **The order:** `ORDO_STEP_UP_EXEMPT_OPS` and `ORDO_STEP_UP_REQUIRED_OPS`
  first, then the tenant's choice, then the level. A tenant is not told which
  of them decided.
- **Taking an exposure back** leaves a tenant's choice stored and unused.
  Expose it again and the choice is back in force.
- A system is never asked, whatever a tenant chooses.
- A change reaches the node that made it at once, and every other node at
  its next door rebuild.

### What a tenant is not told

A tenant's owner reads the value in force, their own choice and the range they
may choose within. **Which layer set a value** goes to the deployment owner only
(owner, 2027-01-02): the deployment, the app or the tenant. A refusal gives a
tenant the range. It does not name the setting or the `std.deployment.*` op
behind it; `docs/settings.md` does.

The program's version is not hidden: it is the app's own. `std.space.version`
answers a tenant's managers its name, order number and label.

The deployment owner here is a person signed in through Ordo's identity service,
or a machine key with the `deployment` grant.

### First-password tickets that stop working

A first-password ticket tells its holder when an identifier is taken, 5 times
(`ORDO_PASSWORD_TICKET_TRIES`). All the tickets one person issued in one space
share a second count, 50 in any hour (`ORDO_PASSWORD_TICKET_ISSUER_TRIES`).

- Past it the issuer is paused: 1 taken identifier spends a ticket, where it
  took 5. A free identifier still works, so most people notice nothing.
- Whoever's ticket was spent is told so, and to ask for a new one.
- The security log has one `password-tickets-paused` entry with the issuer and
  `until`, the time a ticket has all its tries again. Nothing needs doing.
- `std.space.createPerson` and `std.space.resetCredential` still work, and answer
  `ticketsPausedUntil` while it lasts.
- Many people with taken identifiers at once: raise the setting, up to 1000.
- In `$ticket`, `exhausted_at` marks a ticket its tries spent. `redeemed_at`
  alone is one a person used.

## When a Person Loses Their Passkey

Ordo provides the mechanisms. The app developer decides what is enforced,
as settings with defaults, and nobody is required to follow one recovery
ritual. What follows says what each path proves, what it does, and what a
deployment owner runs.

### A second passkey, or a synced one

A person with two passkeys who loses one signs in with the other and
removes the lost one. Nothing weaker than a passkey was introduced, so this
path has no quarantine. A passkey that the platform syncs (iCloud Keychain,
Google Password Manager, a password manager) survives the loss of a device
without Ordo doing anything.

| route | body | answer |
|---|---|---|
| `GET /auth/authenticators` | a session's bearer | each authenticator with its `kind`, `state`, and for a passkey `backup_eligible`, `backed_up`, `registered_at`, `last_used_at`; `notices: ["single_authenticator"]` when the person holds one active way in |
| `POST /auth/authenticators/link/begin` | a session's bearer | `{"registration": <creation options>, "vouch": <request options>}` |
| `POST /auth/authenticators/link` | `{"registration": {…}, "vouch": {…}}` | `{"authenticator", "authenticators"}` |
| `POST /auth/authenticators/unlink` | `{"authenticator", "vouch": {…}, "end_sessions"?: bool}` | `{"removed", "sessions_ended"}`; `409 last_authenticator` for the last one |
| `POST /auth/logout-all` | a session's bearer | `204`; every session the person has ends, this one too |

The `vouch` in a link or an unlink is a fresh assertion from a passkey the
person holds, so a stolen session token alone adds nothing and removes
nothing. The audit event names the passkey that vouched. The challenge for
an unlink's vouch comes from `/auth/step-up/begin`. Removing a passkey
removes the link and the public key, and ends every session by default. The
sign-in answer says how many ways in a person holds and warns when it is
one. Nothing is enforced on the warning.

### Recovery codes

A person can hold a set of ten recovery codes on paper. Each is 24
characters from a 32-symbol alphabet (no `I`, `L`, `O` or `U`), shown as six
groups of four and 120 bits long. NIST SP 800-63B calls this a look-up
secret, and the rules it sets are followed: the codes come from the operating
system's random generator, each works once, and the table stores a hash and
never a code.

| route | body | answer |
|---|---|---|
| `POST /auth/recovery-codes` | a session's bearer, **with fresh presence** | `{"codes": [...10...], "count"}`, once, `Cache-Control: no-store`. The old set is void |
| `POST /auth/recover/code` | `{"code"}` | `{"case", "ticket", "ticket_expires_at", "remaining"}` |

Issuing needs a passkey assertion made in the last five minutes. A password
session, a stale session and a quarantined passkey are refused `403
presence_required`, so a stolen bearer token cannot mint a way back in. A
person who holds no passkey proves a first factor again instead (`/auth/complete
{"reauth": true}`, the handle in `x-reauth`). That stand-in is refused to
anyone who holds a passkey, a quarantined one included: they step up with a
passkey, and a passkey a recovery added counts once its quarantine ends. The
same rule covers the second-factor changes that take the handle. The
person is offered a set (the sign-in answer and the list say how many codes
they have, and the list warns at two or fewer). Nobody is required to hold
one.

**A code works at once.** Spending one opens a recovery case and returns the
recovery ticket in the same answer, so the person registers a new passkey
straight away. Everything that follows a recovery applies: the new passkey is
quarantined from step-up, every session ends, the passkeys they had can
contest, and the unused codes are voided (a new set is theirs to issue once
they have a passkey that carries presence). A contest voids every unused code
again, so codes the recovered passkey issued after its quarantine die with
it. A code alone signs nobody in.

A deployment that cannot accept a day of ordinary reads after a stolen code
sets `RecoveryPolicy::code_delay_secs`. The case then matures later and the
answer carries no ticket.

A deployment answers `429` to every redemption for the rest of a minute once
it has been sent 30 wrong codes in it. A wrong code names nobody, so the
throttle is the deployment's and not a person's. At 120 bits a guess is worth
nothing and the throttle only bounds the cost of being guessed at.

A recovery code is not a recovery phrase. The code proves identity to the
server, and the server holds only its hash. It restores an account and
unlocks no data in a space whose keys the deployment does not hold
(`docs/howto-custody.md`).

### The deployment owner, through the door

A tenant's owner who has lost their only passkey is restored by the
deployment owner, and by nobody inside the tenant (owner, 2026-09-29). A
tenant's manager cannot recover an owner, and neither can another owner of the
tenant: these ops answer only in the deployment's own space, which no tenant
member belongs to.

| op | params | what it does |
|---|---|---|
| `std.identity.recover` | `principal`, `evidence`, `reference`? | opens a case. Answers when it matures (a day by default) and no ticket |
| `std.identity.recoveryTicket` | `case` | collects the ticket once the case has matured, once |
| `std.identity.cancelRecovery` | `case`, `reason`? | ends a case that has not completed. `reason` is `opened-in-error`, `not-verified` or `person-withdrew` |
| `std.identity.closeContest` | `case`, `reason` | ends a completed recovery's contest window now. `reason` is `recovery-verified`, `recovery-disputed` or `opened-in-error`. Needs your presence |
| `std.space.succeedOwner` | `tenant`, `principal`, `evidence`, `reference`?; then `tenant`, `case` | makes an existing, active member the owner of a tenant whose owner is gone for good |

`evidence` is one of `vouched-by-members`, `verified-out-of-band`,
`contract-holder` and `host-break-glass`. `reference` is an opaque reference
into your own ticketing system: at most 120 characters from `A-Z a-z 0-9 . _ :
/ -`. **The platform records the class and does not check it.** It cannot tell
whether you verified somebody out of band, and the record says `checked=no`, so
an auditor can ask you for the evidence behind it.

During the day a case waits, any passkey the person still holds cancels it
(`POST /auth/recover/contest` with an assertion). When it matures you collect
the ticket and hand it to the person by whatever means you already reach them.

**What each stream says.** Your own stream names you (`by=<your principal>`), the
evidence class and the reference. Each tenant the person belongs to is told, in
its own stream, that the deployment owner acted, and never who, and never
another tenant. The tenant's owner reads that through `/security/events`. A
domain revert cannot rewrite it.

**What the person is told.** Every sign-in they make carries `recoveries` until
they acknowledge each one with `POST /auth/recover/ack {"case"}` from a session
with fresh presence. The acknowledgement is recorded. A person recovered a
minute ago has a passkey that carries no presence yet, so they cannot clear
the notice until the quarantine ends, and neither can somebody in their session.

**Owner succession.** When an owner has left or died, nothing needs a
credential: the act is a membership act. `std.space.succeedOwner` opens a case
with the tenant, the member, the evidence class and the reference, and answers
when it may be carried out (a day by default). Called again with the tenant
and the `case` after that, it makes the member an owner. It admits nobody,
touches no credential and ends no session. The departed owner stays a member
until the tenant's new owner removes them. It is recorded in your stream and
in the tenant's, the same two ways. The console does the same from the
Tenants screen, Owner succession: you type the tenant, the successor's id,
the id of each owner who has left, the evidence and your reference. It shows no list of the tenant's members.

**The tenant's managers are told, and may object.** While a succession is
open, and while a recovery through the door of one of a tenant's owners is
open, each manager of that tenant sees it in `owner_cases` at their next
sign-in or token refresh. A manager may object with
`std.space.objectToCase {case}` in the tenant. Nobody else in the tenant may.
An objection **pauses** the case: it does not mature, gives no ticket and
cannot be completed. You decide with `std.identity.resolveObjection {case,
decision, reason}`: `resume` (`evidence-rechecked`, `objector-withdrew`,
`objector-answered`) or `cancel` (`objection-upheld`, `opened-in-error`,
`not-verified`). `std.identity.openCases` lists every open case with each
objection and its resolution.

**Completing a succession ends the departed owner's delegations.** Opening
a succession needs `departed`: the ids of the owners who have left, each an
owner of the tenant at that moment, never the successor. Only they are
departed; any other owner keeps everything. By default, completing it ends
each named one's live delegations in the tenant and
the grant to the app that came with each. The record names every one, and
the new owner can grant again. To keep them, send `endGrants: false` with the
completing call (the console has a checkbox), or set
`ORDO_SUCCESSION_ENDS_GRANTS=off` for the deployment.

### A tenant owner, for the people the tenant created

| op | params | what it does |
|---|---|---|
| `std.space.recoverMember` | `member`; then `member`, `case` | opens a recovery for a member the tenant created. Returns the ticket at once, or when the case matures if a delay is set |
| `std.space.setRecoveryPolicy` | `hold` | turns hold on recovery on or off for this tenant |

A tenant owner may recover a member **only when the tenant created them
(`std.space.createPerson`), they belong to no other tenant, and they are not an
owner.** An owner is restored by the deployment owner, and by nobody inside the
tenant, another owner included. Every refusal is one sentence that says to refer
the person to the deployment owner. It does not say why, so an administrator
learns nothing about which other tenants a person belongs to. Which reason it was
is in the tenant's own security stream (`reason=not-managed-here` or
`reason=target-is-owner`). The moment a managed person is admitted to a second
tenant, the first tenant loses this power over them.

Whether a manager, and not only an owner, may do this is an open question for
the owner, and it is not built: only a tenant's owner can.

**Hold on recovery.** A credential belongs to the deployment and opens every
tenant its holder belongs to, so a recovered person's new passkey opens every
tenant they are in. A tenant that wants more turns hold on: when a recovery of
one of its members completes, their membership in that tenant is suspended and
stays suspended until an owner or manager reinstates them (`std.space.reinstate`,
which asks for presence). It is **off by default**, because it makes a person in
three tenants who loses a phone wait on three administrators. A tenant's only
active owner is never held, since nobody would be left to release it. That
person is the last-owner case, restored by the deployment owner.

### Checking that no link was written by hand

Nothing that can write the directory table can be stopped from writing a row, and
no recovery design changes that. Recovery makes it detectable. Every way a
link comes to exist (a sign-up, a ticket, a link ceremony, a recovery, a
password given) writes an event to the deployment's signed security stream, so a
link with no event behind it is one somebody wrote by hand:

```
ordo verify --direct --identity [--security-key-id <id> --security-public-key <hex>]
```

It verifies the deployment's stream, then reconciles every link in
`$authenticator` against it. A link no event explains is listed with its
principal and its time, and the command **exits 3**, the code for a record that
is wrong. A principal's onboarding explains one link of theirs, the first, and
not a passkey somebody attached afterwards. **A stream trimmed by retention shows
the links it covered as unexplained**, and the report says from which position it
is kept. It is a command and not a worker: run it on a schedule if you want the
detection to be timely.

### What can be tightened, and by whom

The deployment owner sets the floors with `ORDO_RECOVERY_*` (`docs/deploying.md`
has the table). A tenant owner then chooses within them with
`std.space.setRecoveryPolicy`, naming what changes:

| setting | what it does | limit |
|---|---|---|
| `hold` | a recovered person is suspended in this tenant when the recovery completes | off unless the tenant or `ORDO_RECOVERY_HOLD_DEFAULT` turns it on |
| `delaySecs` | a longer wait on a case for the tenant's own members | never below `ORDO_RECOVERY_TENANT_DELAY_SECS` |
| `approvals` | more of the tenant's owners must approve a case | never below `ORDO_RECOVERY_TENANT_APPROVALS`; 10 at most |
| `pathEnabled` | `false` switches off the tenant's administrators' recovery of its members | the deployment owner can still recover them |
| `codesEnabled` | `false` switches recovery codes off for the people the tenant created | the person is told codes are off |

A tenant can only tighten. A tenant loosening a floor would weaken a credential
other tenants rely on, so a lower delay or a lower approvals count is refused
with the deployment's floor in the sentence.

**Several people agreeing.** When approvals are required, the opener is the
first. `std.identity.approveRecovery {case}` is another deployment owner's, and
`std.space.approveMemberRecovery {member, case}` is another owner of the tenant's.
Neither the person the case is about nor somebody who has approved already may.
Until it has enough approvals a case yields no ticket, whatever the delay, and
each approval is recorded. One persuaded person is not enough.

### The deployment owner, from the host

When the deployment owner's own last passkey is gone, no path needs a person
who can sign in except this one:

```
ordo identity recover --direct --principal usr_… --as adam [--evidence host-break-glass] [--ref TICKET-12]
```

It needs the database credentials `ordo` already holds for its other
commands. It opens a recovery case for the person, with no delay, and prints
a recovery ticket once. The evidence class is one of `vouched-by-members`,
`verified-out-of-band`, `contract-holder` and `host-break-glass` (the
default), and `--ref` is an opaque reference into the deployment owner's own
ticketing system. No free text enters the security stream. The act is
recorded at deployment scope under the subject `platform cli`. It is not
mirrored into a tenant's stream from the host, because which tenants a person
belongs to is the running door's to answer.

The person spends the ticket with `POST /auth/recover/begin {"ticket"}` and
`POST /auth/recover/complete` (the ticket and a passkey registration). It
accepts nothing else: no route that takes a password asks for a recovery
ticket, so a recovery cannot end in a password. What completing does:

- registers a **new passkey**, which cannot satisfy step-up until its
  quarantine ends (one day by default, adjustable);
- **ends every session** the person had;
- **retires** the passkeys they had, and keeps them for the contest window
  (three days by default) instead of deleting them;
- removes every second factor they held, once the recovery completes;
- records the acts at deployment scope, mirrored into every tenant the person
  belongs to.

No token comes back. The person signs in with the new passkey, gets a session
that works for everything except step-up, and is told when step-up becomes
available (`presence_available_at`). Ordinary reads and writes work at once.
Export, import and delete ask for presence at the default
`ORDO_SECURITY_LEVEL`, and deploying does at `high`; the answer is a refusal
until the quarantine ends.

### Contesting a recovery

The person whose passkey was retired may not have asked for the recovery. The
retired passkey cannot sign in, cannot step up and cannot vouch. Its holder
who tries to sign in is told (`409 recovery_contestable`, with the case and
the end of the window) and can contest it with `POST /auth/recover/contest`
and an assertion. A contest removes what the recovery added, restores what it
retired, ends every session again and records who contested. A passkey that
is still active can cancel a recovery that has not completed yet the same
way.

Someone who really lost a phone never contests, and at the end of the window
the worker `auth.recovery.sweep` removes the retired passkeys and their
public keys and closes the case. A thief holding the lost device who can also
pass its user verification can contest a legitimate recovery. That denies
service and grants nothing: the person asks the deployment owner again.

A contest also voids every unused recovery code and ends every session and
renewal of the person, so whoever held the recovered passkey keeps nothing.
It removes every passkey, other sign-in and second factor (TOTP, security
key) enrolled since the case opened, so the owner is never asked for a step
only that person can give. Each one removed is recorded as
`recovery.contest-removed` with its kind and id, in the person's stream and
each tenant's. The owner keeps the passkey they contested with. Second
factors the owner had before the case were removed when the recovery
completed and do not come back: the owner enrols them again.

A contest also puts back the sign-in settings that person changed since the
case opened (owner, 2026-10-25): the second-step level (for example "ask for
a second step after a passkey too") and the contact email. Each goes back to
its value when the case opened, and one the owner never had is removed. Each
is recorded as `recovery.contest-reset` with the kind and the old and new
value; an address is never in the record, only `address(<source>)` or `none`.

A person has one live case at a time (open, matured, or inside its contest
window). A second is refused until the first is contested or has run its
course, or until you close the window early.

**Closing a contest window early.** `std.identity.closeContest {case,
reason}`, in the deployment's own space, with your presence. Use it in two
cases:

- `recovery-verified`: the recovery was the owner's, and a thief with the
  lost device keeps contesting it. After the close nothing the case retired
  can contest it.
- `recovery-disputed`: the recovery was a thief's (a stolen code, say) and the
  owner has no device left to contest with. After the close you may open a
  new case for them at once.

Either way the retired passkeys stop working for contests, and the sweep
removes them and their keys within a minute. It is recorded in your stream,
naming you, and in each tenant's as the deployment owner.

**A passkey a recovery added cannot cancel a later case** while that
recovery's contest window, as it was first given, has not ended. Closing the
window early does not shorten this, so closing a thief's case to open the
owner's does not give the thief a veto.

## Browser Pages on Another Origin (CORS)

By default the door answers only pages on its own origin. A page on another
origin, such as a Cloudflare Pages site using the deployment as its backend,
gets no `Access-Control-Allow-Origin` and its preflight `OPTIONS` is refused,
so the browser discards every answer. The only sign is in the browser
console.

Set the allowlist and restart:

```
ORDO_CORS_ORIGINS=https://app.example.com,http://localhost:5173
```

Entries are exact origins, with no path and no trailing slash. `*` is refused
at boot because every call carries a bearer token. To check it from a
terminal:

```
curl -si -X OPTIONS https://<door>/op/listReadings \
  -H 'Origin: https://app.example.com' \
  -H 'Access-Control-Request-Method: GET' \
  -H 'Access-Control-Request-Headers: authorization, x-ordo-space'
```

An allowed origin answers `204` with `Access-Control-Allow-Origin` echoing
it. Any other origin answers `403`. Changing the list needs a restart, and
the console cannot set it yet. See `deploying.md` §5b.

## Backup and Restore

A deployment needs two backups. They answer different questions, and
neither substitutes for the other.

| | Postgres PITR (base backup + WAL) | The export bundle (`ordo apply`'s sibling, `std.space.export`) |
|---|---|---|
| Unit | the deployment: the control database and every database `PoolResolver::targets` lists | one space |
| Answers | "the disk is gone" / "a bad migration ran at 14:03" | "give me my data" / "reconstruct this one tenant" |
| Granularity | any point in time, all spaces at once | the state at export, one space |
| Contains keys? | wrapped keys only: `$keycustody` holds SMKs and DEKs wrapped under the deployment master, and the master itself is never a row (see below) | no; an open export decrypts under the owner's authority, a ciphertext export leaves envelopes sealed |
| Verifiable standalone? | no, it is a database | yes: every command-log group carries `prev` and `hash`, and every bundle member carries a `sha256` in `manifest.json`, so a reader recomputes both with no platform |
| Restores to | this deployment, this shape | anywhere, including a different deployment |
| Cost | continuous | a scan per export |

**Take both. Neither is optional if the other is missing a job.** PITR is
the RPO/RTO instrument: it is continuous, and it is the only thing that can
answer "restore this deployment to 14:03", because a per-space bundle has no
notion of a point in time. The bundle is evidential and portable recovery:
it is the only artifact a third party, including a departing tenant, can
check without this platform's help. A deployment that runs only PITR cannot
hand a tenant their data or prove anything to anyone; a deployment that runs
only bundles cannot recover from a bad Tuesday.

**PITR must cover every database, including the one a deployment owner forgets.**
With per-space databases, `PoolResolver::targets` names every target the
routing layer knows about. A WAL archive over the control database alone
restores routing while leaving the space databases it points at exactly
where they were, which is a deployment that boots pointing at data it
never backed up.

**Bundles are cut on a cadence, and before two acts specifically**: a
destructive migration, and an epoch destruction (`plan-production-ops.md`
Track K, checklist 17i). Neither is reversible by PITR either, because the
first drops columns and the second destroys the key the backup's ciphertext
needs to open. **The ordering rule an epoch destruction owes:** destroy an
epoch only after a backup, of either kind, taken since the re-seal that
retired it completed. A restore from a backup older than a completed
destruction returns payloads under a destroyed epoch, which `std.E.history`
already renders as an explicit unresolvable marker rather than a wrong
answer, but the backup itself cannot be made to open them; the ordering
rule is what keeps that from happening to a backup a deployment owner actually
needs.

**The master key is never inside a backup.** `$keycustody`'s module doc
states the rule this deployment's boot enforces: *"wrapped keys in the
backup are the design; the master in the backup is the misconfiguration."*
`ordo-host` refuses to boot, and `ordo keys init` refuses to run, if any row
in `$keycustody` holds the master's raw bytes or the key derived from it,
naming the table and the remedy (remove the row, then `ordo keys
rewrap-master`). The master key itself, the sealed file plus its passphrase (or
`ORDO_MASTER_KEY` in development only), lives outside every backed-up database and
outside the Postgres data directory. A `pg_basebackup` of a data directory
that also holds the sealed-master file backs up a deployment's data next to
the one thing that must never travel with it.

### The restore procedure

A restore is four steps, and the platform refuses to serve **that space**
until the third of them is done. That refusal is the design: nothing can
stop somebody with `psql`, so what the platform does instead is decline to
serve a chain whose history has moved backwards without saying so.

The refusal is scoped to the space (17aa, 2026-09-21). The deployment
starts, serves every other tenant, and answers `/health/ready` as ready with
the affected space listed under `quarantined`. That is what makes step 3
possible at all: the door you record the restore through is up while the
space it names is closed. A deployment that died of one tenant's history was
a deployment you could not repair.

1. **Restore the database.** PITR to the moment you want, or re-import the
   space's export bundle. Nothing here is Ordo's; this is Postgres and your
   backup tooling.

2. **Start the deployment and read what reconciliation found.** The boot
   reads each space it holds a name for, the system space and
   `ORDO_SPACE`, compares each against the control database's record, and
   prints one line per space. A space it is holding closed gets the two
   lawful remedies under it:

   ```
   QUARANTINE  myspace: not served — the control database recorded a
               checkpoint at 1300 (head c07a…) that this space no longer
               reaches; the head is 999.
               run:  ordo restore --record --space myspace --as <you> --source …
               if this database was restored on purpose; otherwise restore
               the missing suffix.
               every other space is served, and this one is refused until
               the restore is recorded.
   ```

   A space on its own database is not read at boot and does not need to be:
   the same question is asked, by the same code, at the first request that
   names it, and it appears under `quarantined` in `/health/ready` from
   that moment. `curl -s localhost:8080/health/ready | jq .quarantined` is
   the check to run after any restore.

   **What reconciliation will settle on its own:** a difference somebody
   already wrote down. A recorded restore whose marker the chain reaches is
   explained, and the space serves. That is why step 3 works from a running
   deployment: the marker you write now is the marker the next boot reads.

   **What it will not do:** write a marker, guess one, or accept a rewound
   chain because it looks plausible. It repairs nothing in the database
   either: missing rows stay missing. A continuity read that *errors*
   holds the space closed as well, because "I could not check" is not "it
   checks out".

3. **Record the restore.**

   ```
   ordo restore --record --direct --space myspace --as ops@example.com \
     --source pitr --at 1757003600 \
     [--control-db <name>] [--pre-restore-head <idx>:<hex> | --unattested]
   ```

   `--source` is required: a restore from an unidentifiable source is
   refused. `--at` is **seconds** since the epoch, the unit the chain uses
   everywhere. For a bundle, `--source bundle --digest <hex>`, where the
   digest is the `manifest_sha256` that `std.space.export` reported when the
   bundle was cut.

   `--as` names the human who ran the restore. It is **asserted, not
   authenticated**: this tool holds database credentials and attributes,
   the same posture `ordo keys init --as` takes. There is no step-up here
   and there cannot be one, because the door is closed at exactly the moment
   the marker is needed. What ties the marker to an authenticated record is
   the correlation it shares with the `custody-action` written to the
   security-event stream by the same command.

   `--pre-restore-head` says what the chain reached before the restore.
   Leave it out and the command defaults it, in order: the newest checkpoint
   the control database witnessed, then the newest checkpoint the space's
   own table holds, then nothing. The output says which of the three it
   took. `--unattested` forces nothing, which is a legal and **disclosed**
   answer: it means nobody could say how long the chain was, never that
   nothing was lost.

   If ordinary writes landed between the restore and this command, pass
   `--restored-from <idx>` to name where history actually broke; the command
   prints the gap.

   A re-run is safe and is the repair for a half-recorded restore: if the
   marker is in the chain but the control database did not take its row, run
   the same command again and it completes the record. `--again` is only for
   a genuine second restore to the same point.

4. **Verify.**

   ```
   ordo verify --direct --space myspace --control-db <name> \
     [--attestation <file>]… --key-id <id> --public-key <hex>
   ```

   Exit 0 with one `restore` line per marker is a recorded restore, which is
   lawful history. The space is served again from the request after step 3,
   with no restart, and `quarantined` in `/health/ready` empties with it. `--control-db` compares against the heads the control
   database witnessed; without it the output says the witness was not read,
   rather than implying the records agreed. `--attestation` takes a document
   a receiver holds, repeatably, and compares it the same way.

**Which database holds the record, and the one case nothing does.** Every
signed checkpoint head is recorded in `$chainwitness` in the **control**
database, which a restore of a space's own database cannot roll back. In a
routed deployment that is a different database from the space's, so a PITR
of the space's target leaves the witness standing and the restore is caught.
In a single-database deployment there is no other database, so a PITR of the
whole thing rolls the witness back with the chain and reads as intact. That
case is caught by the receivers instead: a head you sent them that this
chain has moved away from, with no marker attesting a pre-restore head at or
above it, is a restore nobody recorded, whatever this deployment's own
records say about each other. That is what `ordo verify --attestation` is
for, and it is the reason to keep the attestation documents your receivers
send back.

**The drill.** `crates/ordo-host/tests/restore_drill.rs` runs all five steps
of `implementation.md`'s drill against a real Postgres on every test run: a
backup, writes after it, a restore, the quarantine, the record, verification
from both anchors, a schema-drift check, a row-for-row comparison against
the pre-backup snapshot, and the bundle re-hashed against its own manifest.
It prints its wall time and says in the line that the number is **not a
gate**: a laptop cluster's timing is not a release criterion, and your
deployment produces the number that is.


## Verifying the Audit Chain

`ordo verify --space <space-id>` recomputes a space's hash chain to detect tampering.

**Command:**
```
ordo verify --direct --space myspace
ordo verify --direct --space myspace --from-genesis
ordo verify --direct --space myspace --key-id my-key-id --public-key <hex> 
```

**Healthy result (exit code 0):**
```
space   myspace
anchor  genesis
VERIFIED 1247 groups · head index 1246 = abc123def456…
```

Or, if a checkpoint exists and the key is supplied:
```
space   myspace
anchor  checkpoint upto 1200 signed by my-key-id
VERIFIED 47 groups · head index 1246 = abc123def456…
```

**With entries a newer Ordo wrote (exit code 4):** the first word is `INTACT`
and an `UNREAD` line names how many and the first index. Every hash holds, and
those entries were not read. Upgrade this Ordo and verify again. See
[Entries a newer Ordo wrote](howto-audit.md#entries-a-newer-ordo-wrote).

**After a recorded restore (exit code 0):**
```
space   myspace
anchor  checkpoint upto=1000 at=1757000000 signed by `my-key-id` (signature verified)
VERIFIED 48 groups · head index 1047 = 9f2c… · 1 restore discontinuity at index 1000
restore   index 1000 · restored from 999 = 4b1e… · pitr at 1757003600 · deployment owner ops@example.com · pre-restore head 1299 = c07a…
orphaned  checkpoint upto 1300 head c07a…, explained by restore at index 1000, kept
```

A restore marker is a chain entry, attributed to `system:restore`, that
records that the space's database was restored and where its history
resumed. `verify` reports it and exits 0, because a recorded restore is
lawful history.

**A checkpoint counts when the stored chain agrees with its head.** That is
the rule the anchor and the orphan list both come from. A checkpoint at
position `upto` names a head; the chain holds a hash at `upto - 1`, or a
`prev` at `upto` after a prune cut exactly there. When the two match, the
checkpoint is current history and may anchor verification. When the chain
holds a different hash, the checkpoint was signed over history a restore
discarded: it is **orphaned**, it never anchors, and it is listed and kept.
Its row stays in `$checkpoints`; deleting it is what a dishonest deployment owner
would do. When both entries that could confirm it have been pruned the
chain has no opinion, and the checkpoint is neither anchored on nor listed.

Because the chain decides, a prune that removes a marker does not disturb
verification, and a restore does not stop a space anchoring: after it, the
checkpoint worker signs the new head at the position the orphan already
holds, and `$checkpoints` keeps both rows. The two are told apart by head,
which is why the table is keyed by space, position **and** head.

**An orphan has to be explained.** What explains one is a marker's
`pre-restore head`: a marker attesting a head at or above the orphan's
position says the restore is known to have discarded it. An orphan no
marker bounds is a restore nobody recorded, and it fails verification
(exit 3) naming the checkpoint, whether the chain is shorter than the
checkpoint says or has grown a different history at that position.
A marker whose `pre-restore head` is `unattested` explains nothing: absent
means nobody could say how long the chain was, not that nothing was lost.

Each restore gets its own `restore` line. `--from-genesis` still proves the
prefix below the restore.

Nothing in the tool writes a marker yet: `ordo restore --record` is
increment R2c of checklist 17j.

**Broken chain (exit code 3):**
```
space   myspace
anchor  genesis
FAILED  tamper at index 487: HashMismatch
```

Or:
```
space   myspace
anchor  genesis
FAILED  tamper at index 20: Unreadable (body cannot be decoded as a command group)
```

**Usage error (exit code 2):**
```
`--space` is required
```

**Exit codes:**
- `0`: the chain is clean from the anchor to the head (or the space has no history).
- `3`: the chain is broken. The message names the index and the tamper kind (`HashMismatch`, `Unreadable`, `LinkBroken`).  This is separate from exit code 1 deliberately: a verification failure pages the security team; a transient database error pages the ops team.
- `4`: every hash holds, and some entries are from a newer Ordo and were not read. Upgrade this Ordo and verify again. A checkpoint signed over such an entry does not change the answer. 3 wins over 4.
- `1`: the run failed or was refused, such as a database that could not be reached.
- `2`: usage error (missing flag, unknown flag, bad flag value).

By default, verification starts from the latest signed checkpoint if one exists and a verifying key is supplied. Use `--from-genesis` to check from the beginning. A checkpoint is signed with the deployment's Ed25519 key; the verifying key and key id must match exactly. Every receiver who has the published key can verify the checkpoint independently. If no checkpoint exists yet or no key is supplied, verification starts from genesis.

**To sign a checkpoint:**
```
ordo checkpoint --direct --space myspace
```

It opens the database, so it needs `--direct`. The signing key is kept apart from the server on purpose, and a door action would put it there (`deploying.md`, "Why `ordo checkpoint` is not on the door").

Output includes the signature and the public key to publish. Checkpoints are the only legal cut point for `ordo prune`.

## Retiring a Trigger Listener

Every trigger listener has a cursor in the space's consumer table. The cursor holds the command log's pruning floor. It is never evicted, because that is what at-least-once delivery means.

A deploy that renames or removes a listener leaves its cursor behind. The log then stops shrinking. `ordo prune --space <spc> --dry-run` names the cursor that holds the floor. `/health/deep` lists every such cursor under `supervisor.orphaned_listeners`.

The supervisor never removes one on its own. During a rolling deploy a replica on the old version may still serve the listener. Retiring a cursor is a deliberate act by the deployment owner, after the rollout is finished.

**To see the cursors:**
```
ordo triggers ls --space myspace --home system --host https://ordo.example.com
```

The `triggers` commands go through the door, as the deployment owner. `--space` names the tenant. `--home` (or `ORDO_SPACE`) names the deployment's own space.

Each line shows the consumer name, its kind, its position, how long since it moved, and its standing:

- `live`: the version serving the space declares the listener.
- `orphaned`: it does not.
- `unknown`: the replica that answered has not loaded that version.

**To retire an orphaned listener:**
```
ordo triggers deregister --space myspace --listener 'digest:*.tasks.created' \
  --home system --host https://ordo.example.com
```

The command refuses in three cases. Nothing is changed in any of them.

- The name is not registered. Run `ls` to see the names.
- The cursor is not a listener. Mirrors and archives have their own way out.
- The deployment still serves the listener, or its standing is `unknown`. Removing that cursor would reset the at-least-once guarantee for it. If you are sure the rollout is finished, add `--force`.

**The record.** The delete and the record commit in one transaction. The record is a `CustodyAction` in the space's security stream. Its op is `ordo.triggers.deregister` and its action reads `listener_deregistered position=<n> forced=<true|false> listener=<name>`. It carries the time, the space, the listener, the position the cursor held, and the person signed in at the door. `ordo verify` walks the record like any other entry.

After it runs, `ordo prune --space myspace --dry-run` shows the floor moving to the next holder.

## Looking a Routine Run Up

`ordo triggers show` answers whether a routine run committed. It reads the space's command log by the run's key.

```
ordo triggers show --space myspace --run 'clock-1766700000:sweep@4f1c2a' \
  --home system --host https://ordo.example.com
```

```
space   myspace
run     clock-1766700000:sweep@4f1c2a
group   run-3e6567521b6e501b05ca0c2e82ab6039
COMMITTED  at index 41, 2026-12-26 02:00:01Z, by routine:sweep@4f1c2a
```

| Answer | Means | Exit code |
|---|---|---|
| `COMMITTED` | The run's writes are in the log, at that index | 0 |
| `COMMITTED` and `REVERTED` | They are in the log, and a later entry took them back | 0 |
| `QUEUED` | It is waiting or running, and has not committed | 1 |
| `QUEUED` and `ROUNDS LOST` | The same, and it could not finish beside other writes of its space that many times. After `ORDO_TRIGGERS_MAX_ROUNDS` it is dead-lettered | 1 |
| `DEAD-LETTERED` | It gave up, with the time and the reason | 1 |
| `NOT FOUND` | No entry carries this run, and it is not waiting | 1 |
| `FUNCTION RAN` | A backend function's run, with its outcome. Each op it called has its own entry, and none carries the run's key. `std.deployment.functionRun` has its log | 5 |
| `CANNOT TELL` | The door or a database did not answer, the door refused, the log was pruned, or the key may name 2 runs | 5 |

- **A script that runs work again must do so on 1 only, never on 5.**
- Read `NOT FOUND` before you act on it: a run that changed nothing reads the same.

- The key is in the server's log lines about a run, and in `$triggerruns` and `$deadletters`.
- `group` is the correlation of the run's entry. `ordo revert --space <tenant> --group` takes it.
- A run that changed nothing, or was skipped or missed, has no entry and reads `NOT FOUND`. `$routineskips` has the skipped, missed and late ones. So does a run from a version before the key was in the log. In a log with pruned entries the answer is `CANNOT TELL`.
- An entry a newer Ordo wrote is found by its correlation. The answer is `COMMITTED` with the index. Its time and actor are not read.
- A function's run is told apart for as long as its record is kept (`ORDO_FN_RUN_RETENTION_DAYS`). After that it reads `NOT FOUND`.
- A function's run that reads `DEAD-LETTERED` keeps what its ops wrote before it failed.
- A key an older version made, `b-<listener>-<second>:...` with no uuid, can name 2 runs. Its entry does not carry it, and the answer is `CANNOT TELL`.
- The server finds the space's database, and the one its runs are queued in.
- The command reads only.

## Running a Dead-lettered Run Again

A run that gave up is a dead letter. It is not tried again by itself. Fix the cause, then replay it.

One run, by its key:
```
ordo triggers replay --space myspace --run 'clock-1766700000:sweep@4f1c2a' \
  --home system --host https://ordo.example.com
```

Every dead letter of one routine:
```
ordo triggers replay --space myspace --routine sweep \
  --home system --host https://ordo.example.com
```

- The run is queued at once and has all its attempts again. `ordo triggers show` says how it ended.
- It runs once, also when 2 people replay it at the same time. The second is told that there is no such dead letter.
- A run that gives up again is a dead letter again. Its count has the attempts from before the replay too. Its reason is the new one. The first reason is in the security record of the replay.
- **A replayed run can still be skipped.** If the space is paused, or moved to a version without the routine, after the run was queued and before it begins, the run is finished and not run. The dead letter and what the run carried are gone. `$routineskips` keeps its key.
- **A backend function is at least once.** What it did before it gave up is not taken back, and a replay does it again.
- One call queues at most `ORDO_TRIGGERS_REPLAY_ROWS` runs, 100 by default, the oldest first. The answer says how many are left. Run it again for those.

It is refused, and the dead letter stays, in these cases:

- The space is paused. Resume it first. A routine or function marked `nopause` runs in a paused space, so its dead letters are replayed there.
- The space's version does not declare the routine. The message names the version. Apply a version that has it, or leave the dead letter.
- The routine is there and its trigger has changed since. Nothing would wake it the old way.

**The record.** Each replay is `dead-letter-replayed` in the space's security stream and in the deployment's: who asked, when and the run's key. The deployment's also has the reason it had given up. A refused one is recorded too, with `result=refused`, or `result=failed` when a database did not answer. When the space is unknown or its database cannot be found, only the deployment's stream has it. Not recorded: a call the door refused, and one that names neither a run nor a routine, or both. Whether the run then committed is in the command log.

It needs the deployment owner and a reauth, as retiring a listener does. `/health/deep` has the newest dead letters of the deployment's own space under `supervisor.dead_letters`. A tenant's are in the service log, by key.
