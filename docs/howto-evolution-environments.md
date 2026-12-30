# How to try a version before your tenants get it

For an app developer. It covers 4 things: branch tenants, staging clones,
rehearsals of a plan, and tenant builds.

Every command here goes through a deployment's door. Give it `--host <h>` (or
`ORDO_HOST`), and `--token <t>` or a sign-in from `ordo login`. Versions,
pins, stored plans and the chain of environments are described in
`howto-operating.md`, "Changing the Schema" and "Versions and pins". Every
setting named here is in `settings.md`, except where this page says it is not.

## 1 · Branch tenants

A branch tenant is a tenant in dev that serves the version of one branch of
your code. You use it to try a change while the active version stays as it is.

### Commands

```
ordo apply ./notes --branch feature-tags --seed seed.jsonl --host https://dev.example.com
ordo branches list --host https://dev.example.com
ordo apply ./notes --branch feature-tags --host https://dev.example.com
ordo branches delete feature-tags --reason "merged" --host https://dev.example.com
```

- The first `apply` stores the version, not activated. It makes a tenant with a
  database of its own. You are its owner.
- The tenant is named `branch-` and then the branch name in lower case. Each
  run of `/`, `.`, `_` and `-` becomes one `-`.
- The deployment's own database is not read or changed.
- A later `apply` with the same name moves the branch tenant.
- `--seed` fills a new branch tenant. Each line is
  `{"op": "<name>", "params": {...}}`, run through the door as you. It does not
  run on a tenant that already exists.
- A deployment admin of dev can open a branch tenant.
- `ordo branches delete` is the only way a branch goes. It drops the tenant's
  database and destroys its keys.

### What is refused

| Refusal says | What to do |
|---|---|
| Branches live in dev, the first step of the chain | Apply with `--host` set to dev |
| This server gives no tenant a database | Run dev with tenant databases |
| The branch name maps to a tenant another branch holds | Delete the other branch, or rename yours |
| The tenant exists and is not a branch | Rename your branch |
| The name is not a branch name | Use 1 to 100 characters |
| No branch is named that | Run `ordo branches list` |

### Settings

| Setting | Meaning |
|---|---|
| `branch.idle_list_after` (`ORDO_BRANCH_IDLE_LIST_AFTER`) | A branch not applied to for this long is marked idle in the list. Default `30d`. Nothing is removed. Set it with `ordo branches set idle-list-after 14d --reason "..."`. `default` clears the stored value |

## 2 · Staging clones

A staging clone is a copy of one named production tenant on your staging
deployment. You use it to see a change run over data shaped like production's,
with values masked before they leave production.

### Set up, once

Staging and production are 2 deployments. Each declares its chain.

```
# on production
ordo environments register staging --reason "staging" --host https://app.example.com

# on staging
ordo environments register staging --reason "this is staging" --host https://staging.example.com
ordo environments set-own staging --reason "this is staging" --host https://staging.example.com
ordo environments door production https://app.example.com system --handle main \
  --reason "clones come from here" --host https://staging.example.com
ordo clones key --host https://staging.example.com

# on production, with the key staging printed
ordo clones set-key staging <key> --reason "staging clones" --host https://app.example.com
```

`system` is production's own space and `main` is its handle at the identity
service.

### Commands

```
ordo clones clone "Ada's notes" --name ada-qa --reason "test 0.3.5" --host https://staging.example.com
ordo clones list --host https://staging.example.com
ordo clones sink --host https://staging.example.com
```

`clone` takes a tenant id or name. You must be an admin in both deployments,
signed in through the same identity service.

### What a clone carries

- The tenant's rows, masked. Production masks them before export and seals the
  bundle to staging's key. Staging seals every value again under its own keys.
- With masking on: text becomes `masked-<tag>`, numbers 0, dates 2000-01-01.
  A JSON document keeps its shape. An optional field is empty. Refs keep their
  ids. Access rows are not masked.
- The members, without their names or sign-in links.
- The version the tenant is pinned to. If staging does not hold it, it comes
  down with the clone, through the promotion gate, stored and not activated.

A clone never carries files, the command log, passkeys, sessions, invites,
database or bucket credentials, or external (foreign) tables. Staging needs its
own copy of each external table and its own peer settings.

A staging deployment admin opens a clone as its founding owner. So does a
person named in `clone.readers`. A cloned member cannot sign in.

In staging, a routine's notice and a function's `fetch` send nothing. Each is
recorded, and `ordo clones sink` reads it. A sunk `fetch` gets `200`, `{}` and
`x-ordo-sink: recorded`. Sign-in mail is still sent.

### What is refused

| Refusal says | What to do |
|---|---|
| No clone key recorded for `staging` | `ordo clones key` on staging, then `ordo clones set-key` on production |
| It does not know where `production` answers | Record it with `ordo environments door`, as above. The refusal prints a `--space` form. The command takes the space as its third word |
| The environment is this deployment's own | Run `clone` on staging, with `--from production` |
| No tenant here by that id or name | Check the id or name on production |
| The tenant is not pinned | `ordo versions pin <tenant> <version> --reason "..."` on production |
| Production served you as another person | Sign in to both through the same identity service |
| The clone is over `clone.max_size` | `ordo clones set max-size <n>MiB --reason "..."` on staging, or clone a smaller tenant |
| The tenant's version was refused on its way down | Fix what the refusal names. For a missing secret: `ordo secret set <name>` on staging |

A clone on staging's shared database never changes that database. If it lacks
the version's tables, the clone is refused and names `ordo promote` and
`ordo evolve`.

### Settings

Set each with `ordo clones set <mask|readers|sinks|max-size> <value> --reason "..."`.

| Setting | Read on | Meaning |
|---|---|---|
| `clone.mask` | production | `deny` (default) masks every field. A list of `entity.field` keeps those. `off` carries the data |
| `clone.readers` | staging | People besides deployment admins who open a clone and may rehearse. Default `none` |
| `clone.sinks` | staging | `on` (default): every staging tenant and every clone. `clones`: clones only. Not yet listed in `settings.md` |
| `clone.max_size` | staging | Default `64MiB`, 1 to 1024 |

The deployment settings `ORDO_PROMOTION_CLONE_TIMEOUT_SECS` (300) and
`ORDO_PROMOTION_PLAIN_HTTP` (off) also apply.

## 3 · Rehearsals of a plan

A rehearsal runs a stored plan on clones in staging, and staging signs the
result. Production with staging before it in its chain runs a stored plan only
after it accepted that signed result.

### Commands

The step here is `0.3.4` to `0.3.5`. Set up staging and its clone as in section
2, then let production read staging:

```
ordo environments door staging https://staging.example.com system --handle staging \
  --reason "rehearsals are read from here" --host https://app.example.com
```

On staging:

```
ordo apply ./notes --no-activate --host https://staging.example.com
ordo evolve --from 0.3.4 --to 0.3.5 --host https://staging.example.com
ordo rehearsals rehearse --from 0.3.4 --to 0.3.5 --clone ada-qa \
  --reason "before release" --host https://staging.example.com
```

On production:

```
ordo promote 0.3.5 --no-activate --reason "release" --host https://app.example.com
ordo rehearsals accept --from 0.3.4 --to 0.3.5 --host https://app.example.com
ordo evolve --from 0.3.4 --to 0.3.5 --run --host https://app.example.com
ordo rehearsals list --host https://app.example.com
```

- Each clone named must be pinned to the `--from` version. A green run pins it
  to the `--to` version.
- Staging makes its signing key on first use. Production records it the first
  time.
- `accept` renders the plan itself and compares the digest. Then it stores the
  plan.
- An `apply` on such a production does not make a rename. A rename is a stored
  step.
- A clone on staging's shared database moves that database for every staging
  tenant on it.
- A backfill function that declares secrets or hosts is listed as not
  reproducible, and `accept` warns about it.

When staging is down, the deployment owner can let one stored plan run without
a rehearsal:

```
ordo rehearsals break-glass --from 0.3.4 --to 0.3.5 --reason "staging is down" --host https://app.example.com
```

It asks for a reauth at every security level. It lasts 1 hour by default, and
`ordo rehearsals list` shows it.

### What is refused

| Refusal says | What to do |
|---|---|
| `plan_not_rehearsed` | Rehearse on staging, then `accept` on production |
| This deployment is not staging | Run on staging, or `ordo environments set-own staging --reason "..."` |
| No staging comes before this deployment | No rehearsal is needed. To require one, `ordo environments register staging --reason "..."` |
| Name at least one clone, or the tenant is not a clone | `ordo clones clone` first. `ordo clones list` names clones |
| The clone is on another version | Clone the production tenant again |
| The step failed on a clone | Nothing was signed. Fix the cause and rehearse again |
| A backfill stopped at `backfill.budget` | Run `rehearse` again. It resumes |
| Staging signed no rehearsal of this step | Rehearse it first |
| The signature does not verify | Rehearse and accept again |
| Staging signs with a new key | If staging lost its database or master key, accept with `--trust-key <key>` |
| Another Ordo release | Rehearse again, or `ordo environments set release-mismatch warn --reason "..."` |
| The rehearsal is too old | Rehearse again, or `ordo environments set attestation-max-age 14d --reason "..."` |
| The plan renders to another digest | Render on staging with the same options, rehearse, accept |
| `break_glass_staging_answers` | Staging is up. Rehearse there |
| `break_glass_no_plan` | `ordo evolve --from <v> --to <v>` first |

### Settings

| Setting | Meaning |
|---|---|
| `promotion.skip_staging` | `on` removes the rehearsal rule and lets a promotion pass staging. Default off. `ordo environments set skip-staging on --reason "..."` |
| `promotion.release_mismatch` | `refuse` (default) or `warn` |
| `promotion.attestation_max_age` | Default 7 days |
| `evolve.break_glass_secs` | Default 3600, 60 to 86400. `ordo versions set evolve.break_glass_secs <n> --reason "..."` |
| `clone.readers` | People who may rehearse besides staging deployment admins |

## 4 · Tenant builds

A tenant build is a name and a stored version that you give to tenants you
pick, such as a beta. Those tenants stay on it while the others follow the
active version.

### Commands

```
ordo apply ./notes --no-activate --host https://app.example.com
ordo tenant-builds set beta 0.6.0 --reason "beta" --host https://app.example.com
ordo tenant-builds join beta spc_269rpaydr3aphwaw6xr3acrdc0 --host https://app.example.com
ordo tenant-builds list --host https://app.example.com
ordo tenant-builds leave spc_269rpaydr3aphwaw6xr3acrdc0 --host https://app.example.com
ordo tenant-builds remove beta --reason "shipped" --host https://app.example.com
```

The example applies to a deployment with no staging before it. Past the first
step of a chain, use `ordo promote` in place of `ordo apply`.

- `join` takes the tenant's space id. It pins the tenant to the build's version.
- `set` with another version moves every tenant in the build.
- `leave` pins the tenant to the active version.
- Activations, rollbacks, rollouts and the revoked-version move leave these
  tenants where they are.
- A tenant is in 1 build at a time. Tenants are named 1 by 1.

### What is refused

| Refusal says | What to do |
|---|---|
| `in_tenant_build` | `ordo tenant-builds leave <tenant>` first. This also answers `ordo versions pin` |
| `no_such_build` | Make it with `ordo tenant-builds set` |
| `not_in_a_build` | `ordo tenant-builds list` shows who is in one |
| `build_has_tenants` | Take each tenant out, then `remove` |
| `deployment_behind` | `ordo apply <dir> --no-activate` brings the deployment's own database to the version |
| `tenant_behind` | If the database could not be reached, try again. Otherwise `ordo evolve --tenant <tenant> --to <version>` |
| `busy` | An apply is running. Try again when it is done |
| The version is not stored, revoked, not served or not promoted | Store or promote it, or add it to `versions.served` |

### Settings

| Setting | Meaning |
|---|---|
| `limits.build_name_chars` | Longest build name. Default 40. Names use lower case letters, digits and `-`, and start with a letter |
| `versions.served` | Which versions a tenant may be pinned to. `ordo versions set served <value> --reason "..."` |
