# Syntax additions: public data, prev, orphans, settings, external entities

Status: **ruled, 2026-10-03 and 2026-10-04** (`syntax-additions`, all 15
asks). `prev` lives in the source; `ordo evolve` renders and stores plans,
and `ordo apply` offers to remove landed `prev` lines. Nothing here
is built (checklist 27ah). Per-op settings (§7, ask 13) wait for 18ac's
build.

Companions: `definition-language.md` (the language), `plan-public-data.md`,
`plan-evolution-plans.md`, `plan-external-entities.md`, `settings.md`,
`audit-settings-wiring.md`. Checklist: 18ac, 24a to 24f, 27i, 27n, 27o, 27x,
27y, 27ad.

---

## 0 · How to read this

Nine additions, one language. Each section gives:

1. what it is, in one line, and the ruling it comes from;
2. the proposed spelling, with an example;
3. the CDK equivalent (`clients/ordo-cdk`);
4. what the compiler checks, and the error the developer sees;
5. alternatives considered;
6. interactions with the other additions.

The owner's rule for all of it (`forward-gaps`, 2026-10-01): *"Keep
reasoning stupid simple, do as much provable magic under the hood as
possible, and work at producing keywords that have a low probability of
hallucination."* So the additions reuse the positions the language already
has, and add 6 reserved words in total.

### The positions the language already has

| Position | Today | Added here |
|---|---|---|
| Field tail: `name: type` then modifiers | `sealed indexed unique normalize(lower) refinable` | `public`, `prev(old)` |
| Entity line: one word inside the braces | `acl (…)`, `std sealed`, `access read …` | `public`, `public*`, `deployment` |
| Entity header paren | `(key: proj)` | `(prev: old)` |
| Op flag: between the params and `=` | `unbounded unguarded reproducible` | `public` |
| Reserved parameter | `$caller` | `$tenant` |
| Top-level block | `domain`, `entity`, `op` | `settings { }`, `external … { }`. `apikey … { }` is proposed for withdrawal (§4, 2026-12-27) |

### One form for every layered value

Settings and live pacing share one line shape, used inside `settings { }`.
Until 2026-12-27 this said API key quotas used it inside `apikey { }`; a
key's quota is now a runtime row (§4):

```
<name> = <value>  [tenant [bounds]]  [person [bounds]]
```

The value is the app developer's choice. `tenant` and `person` hand the
choice down a layer. Bounds (`<= v`, `>= v`, or both) say how far the lower
layer may move it. Section 7 defines it in full.

---

## 1 · `public` and `public*`

**What it is.** A declared mark that makes an entity, a field, or an op
readable by anyone, signed in or not. Ruled 2026-10-03 (`public-data` ask
16; `plan-public-data.md` §3, §5a, §7a; `corpus-rulings.md`, "Public data,
the model").

### Spelling

```
entity plans {
  name:    text    public
  price:   money   public
  margin:  money                   # private: never leaves the deployment
  notes:   text    sealed          # `public` here is refused
  deployment                       # rows live in the deployment's space (§3)
}

entity pages {
  slug:  text unique
  body:  text
  deployment
  public*                          # this entity and its owned children
}

entity pageImages {
  page  -> pages owned
  image: blob?                     # follows its row: public through `public*`
}

op pricing public =                # a public op: cached, unaudited, no guard walk
  plans(price > 0)[name, price]
```

Three places, one word:

| Where | Means |
|---|---|
| Field tail | this field may be served by a public op |
| Entity line `public` | every field of this entity is public, except as refused below |
| Entity line `public*` | `public`, and every entity owned by this one, transitively (the same path G6 inherits guards along) |
| Op flag | this op runs on the public path: anonymous caller, cache layer, no per-call audit, no guard walk |

`public*` lexes as `public` then `*`; no new token. It cascades through
`owned` refs only, never through plain refs, exactly as guard inheritance
does. A child that declares its own `public` or `public*` replaces the
inherited one (the G8 rule, reused).

**Files follow their row** (ruled): a `blob` field on a public row is served
by the blob door with no credential when the row's entity is public and the
field is public. `blob private` is refused under `public` (the platform holds
no key to serve).

### CDK

```ts
const plans = entity('plans', {
  name:   t.text().public(),
  price:  t.money().public(),
  margin: t.money(),
}).deployment();

const pages = entity('pages', { slug: t.text().unique(), body: t.text() })
  .deployment()
  .publicAll();                           // `public*`

const pricing = op('pricing', {}, (b) =>
  b.source(src(plans).where(f.price.gt(lit(0))).pick('name', 'price')),
).public();
```

`public()` joins `sealed()` and `indexed()` on `TypeSpec`; `public()` and
`publicAll()` join `acl()` on `Entity`; `public()` joins `unbounded()` on
`Op`. `FieldNode`, `EntityNode` and `OpFlagsNode` in `core/ir.ts` each gain
a boolean. The printer emits `public` after `sealed indexed` on a field, and
the entity line after `acl`.

### Compiler checks

| Class | Refused | Message |
|---|---|---|
| `public_sealed` | `public` on a `sealed` field, directly or through `public`/`public*` on the entity | `notes` is sealed, so it cannot be public: a sealed value never leaves its tenant in the clear. Mark the fields you mean. |
| `public_private` | `public` on a `blob private` field | `scan` is client-sealed; the platform cannot serve it. |
| `public_tenant_entity` | `public` on an entity, or a field of one, that has no `deployment` line | public data lives in the deployment's space; add `deployment` to `plans`, or remove `public`. |
| `public_reads_private` | a `public` op whose body reads, filters, sorts or groups by a field that is not public, on any source, through any composition | `pricing` is public and reads `plans.margin`, which is not. A public op reads public fields only. |
| `public_caller` | `$caller` or `$tenant` in a `public` op | a public op has no caller; drop the condition or remove `public`. |
| `public_guarded` | `public` on a field of an entity that declares `access read <walk>` or `acl` | `tasks` is guarded, so `title` cannot be public: the two lines disagree about who reads the row. Put public rows in an unguarded entity, or select them in the op body. |
| `public_composes_private` | a `public` read composing an op that is not public | `pricing` is public and sources `internalPlans`, which is not. |
| `public_write_mode` | a `public` write op with a statement that is not CREATE mode | see §2. |

Why `public_reads_private` covers conditions and sort keys, not only
projections: a condition on a private field is an oracle. `plans(margin >
100)[name]` discloses the margin one bit per call.

The check is static and whole-program, which is what lets the runtime skip
the guard walk and the audit row on the public path (ruled, §5a of the
plan). A `public` op is therefore also exempt from G2 and G14: it carries no
`unguarded` flag because it has no guards to bypass; its safety is the field
check.

**Rows.** Every row of a public entity's public fields is public. An entity
whose rows are public one at a time (a draft, then published) selects them
in the public op's body: `op posts public = posts(published)[title, body]`.
The condition is on `published`, which must itself be `public`
(`public_reads_private` otherwise). Visibility shaping lives in the op, as
`$caller` shaping does today.

### Alternatives considered

- **`public` as a contextual word**, like `refinable`. Rejected: it would
  appear in 3 positions (field tail, entity line, op flag), and inside
  braces the lexer emits no newline, so the entity line would need
  one-token lookahead to tell `public` from a field named `public`. A word
  that heads a clause is reserved (the G3 rule for `acl`, `access`). Cost:
  a field can no longer be named `public`; `isPublic` or `visibility` does.
  Draft ask 2.
- **A `public` block listing entities**, like `domain` lists shapes.
  Rejected: the mark would be far from the field it applies to, and a
  half-public row needs per-field marks.
- **Public by op only, no entity marks.** Rejected: the compiler could not
  refuse `public` on sealed fields at the declaration, and a reviewer would
  have to read every public op's body to know what is public. The field
  mark is what makes "nothing is public unless declared" a grep.

### Interactions

- **With `sealed`**: refused (`public_sealed`). With `std sealed`: a public
  op may not be a derived std op over a sealed-inclusive manifest; std ops
  are never public (they are not declared `public`).
- **With `deployment` (§3)**: required. Public rows are the deployment's.
- **With external entities (§8)**: not settled. An external entity has no
  `sealed` fields, but the 2026-11-15 plan gates it by the access profile
  and does not mention `public`.
- **With settings (§7)**: the cache and the rate limit of the public path
  are settings (`public.cacheLife`, `public.readRate`), not syntax.
- **With API keys (§4)**: a `grant` block a key is issued under may list a
  public op; that is harmless (2026-12-27).
- **With grants from tenants** (`public-data` ask 7): a tenant's listing
  reaches the public face as a feed copy into the deployment's space, then
  a public op over the copied entity. No syntax; the feed is the mechanism.

---

## 2 · Public writes into a private entity, write-only

**What it is.** A contact form or a waitlist: anyone may write a row, nobody
reads it back publicly. Ruled 2026-10-03 (`public-data` ask 17): an op the
developer opens, and also a grant the deployment holds, such as a form or
an upload.

### Spelling: the op the developer opens

```
entity contacts {
  name:    text
  email:   text  sealed
  message: text  sealed
  received: datetime
  deployment
}

op contact($name: text(120), $email: text(254), $message: text(4000),
           $received: datetime filled) public =
  set contacts { name: $name, email: $email, message: $message, received: $received }
```

Same flag as a public read. The entity is private: no `public` anywhere on
it, so no public op can read it (`public_reads_private`). The write is an
ordinary write: checked, logged, attributed to the anonymous principal
(`plan-public-data.md` §5a).

### Spelling: the grant the deployment holds

Nothing in the program. The op is declared without `public`:

```
op submitEntry($title: text(200), $photo: blob?) =
  set entries { title: $title, photo: $photo, status: "new" }
```

and the deployment owner, or a tenant owner for a tenant entity, mints a
**form grant** at runtime: `std.deployment.formLink($op, $expires, $label)`
on the pattern of `std.space.shareLink` (`plan-sharing.md` §4.2), **write
ops only**, create mode only. The link's seat is the caller; the grant is
revocable and expires. An upload rides the same grant: the blob door accepts
a put against a row the grant's op created, and nothing else.

Two paths, one rule: a `public` flag is permanent and in the program; a form
grant is runtime state, revocable, and never in a file (the IaC boundary,
DL §9).

### CDK

```ts
const contact = op('contact', {
  name: t.text(120), email: t.text(254), message: t.text(4000),
  received: t.datetime().filled(),
}, (b, p) => b.set(contacts, { name: p.name, email: p.email, message: p.message, received: p.received }))
  .public();
```

### Compiler checks

| Class | Refused | Message |
|---|---|---|
| `public_write_mode` | a statement in a `public` write op whose derived mode is CONVERGE, CAS, CONVERGE-OR-CREATE or BULK; or a `del` | `contact` is public and its `set` addresses a row by `email`. A public write only creates: an anonymous caller may not change what exists. |
| `public_caller` | `$caller` in the body | as §1 |
| `public_unbounded_text` | a `text` parameter with no bound in a `public` write op | `$message: text` has no length. A public write states every bound, so the door can refuse before the row is planned. |

Why create-only: a converge-or-create addressed by a unique key lets a
stranger overwrite a row they guessed the key of. A form only ever makes a
new row. The mode label the compiler prints is `creates`, and it is in the
deploy diff.

Rate: `public.writeRate` is a setting (§7), default unlimited (the owner's
rule for ceilings), applied at the public read layer per address.

### Alternatives considered

- **A separate word, `submit` or `inbox`.** Rejected: the flag already says
  "anyone may call this", and the body's first word already says write.
  Two words for one fact is the drift the closed grammar forbids.
- **Public writes that may converge**, for an "edit your submission" form.
  Rejected for this round: the edit path is a form grant or a share link
  minted for the row, which gives the stranger a credential for that row
  and no other.

### Interactions

- **With `sealed`**: a public write may fill sealed fields. Sealing is about
  reading. The row is sealed on the way in like any other.
- **With `deployment` (§3)**: the entity may be a deployment entity (the
  app's inbox) or a tenant entity (a tenant's own form, through a form
  grant minted by that tenant). A `public` op over a tenant entity is
  refused (`public_tenant_entity`): the public path binds to the
  deployment's space only.
- **With settings (§7)**: `public.writeRate`, `door.bodyLimit` per op.

---

## 3 · The three levels of reading the deployment's space

**What it is.** A tenant reads the deployment's space at one of three
levels, every one decided by the app developer: public, any signed-in
person (the default), or narrowed by a guard. Ruled 2026-10-03
(`public-data` ask 23; `plan-public-data.md` §7a).

### What the guard context carries today

Checked in the code, 2026-10-03. **A guard cannot see the caller's tenant
today.**

| Fact | Where |
|---|---|
| `$caller` binds to the caller's `members.id` in the tenant the request is bound to | `crates/ordo-host/src/lib.rs:1619-1652`; `crates/ordo-sema/src/lib.rs:1575-1620` (`bind_as` inserts `"caller"` into the `ParamEnv`) |
| The only caller state the binder holds is `enum Caller { Slot, Anonymous }` | `crates/ordo-sema/src/lib.rs:437, 522` |
| The guard grammar admits `$caller` and literals; any other `$param` is refused: "guards compare against `$caller` or literals, not `$other`" | `crates/ordo-syntax/src/declparse.rs:777-795`; `GuardAtom::Cmp` at `crates/ordo-syntax/src/decl.rs:226-244` |
| `$space` is bound at the door and carried to the executor as its own argument; an op may not declare it | `crates/ordo-sema/src/lib.rs:132-165` (`check_reserved_params`) |
| The platform entities are `members` and `groupMembers` only; `members` has `role` but no tenant or plan field | `crates/ordo-schema/src/lib.rs:495, 546-553, 588` |
| Role, profile and allowlists are the door layer and never enter the binder (DL G18) | `crates/ordo-identity/src/access.rs:398-445` |
| The system space exists as a constant; its universal read window is not built | `crates/ordo-exec/src/erase.rs:338-362`; `crates/ordo-host/src/provision.rs:128-143`; `docs/roadmap-checklist.md:7962-7965` |
| Anonymous is "no caller": every guard lowers to `false` | `crates/ordo-sema/src/lib.rs:2087-2096` (G15) |

So a guard can reach the caller's **role** today only through data: a walk
that lands on a members row can test `owner.role == "manager"`, but only
when the guarded row refs that member. It cannot reach the caller's tenant
at all, and in the deployment's space the caller usually has no members row,
so every `$caller` guard there is false.

### Spelling

Three things, each small.

**3a. `deployment`: an entity line.** Says this entity's rows live in the
deployment's space only. Tenants have no rows of it.

```
entity announcements {
  title: text
  body:  text
  deployment                      # level 2 by default: any signed-in person reads it
}
```

**3b. `$tenant`: a second reserved parameter.** The row, in the platform
entity `tenants`, of the tenant the request is bound to. `tenants` is
platform-provided, per deployment, undeclarable (the status `members` has),
one row per tenant: `id` (`spc_…`), `name`, `status`, `created`. An app
attaches facts to a tenant by ref, in a deployment entity:

```
entity subscriptions {
  tenant -> tenants unique
  plan:   text                    # "free" / "pro"
  deployment
}
```

`$tenant` is legal where `$caller` is: guards, op bodies, write RHS. Bound
by the runtime from the request's tenant, never suppliable. In a call bound
to the deployment's space itself, or with no tenant, `$tenant` binds nothing
and every guard that names it is false (the G15 rule, extended).

**3c. Caller-side atoms in a guard (G1a).** A guard may test the caller's
own row and the caller's tenant:

```
entity betaNotes {
  title: text
  body:  text
  deployment
  access read   subscriptions(tenant == $tenant and plan == "pro")
                or $caller.role == "owner"
  access write  open
}

entity regionalPrices {
  region: text
  price:  money
  deployment
  access read   region == $tenant.region      # a row field against a caller constant
  access write  open
}
```

The new atom shapes, added to G1's closed list:

| Atom | Means | Compiles to |
|---|---|---|
| `== $tenant` as a comparison RHS | the row's ref points at the caller's tenant | an indexed equality, as `== $caller` |
| `$caller.<path> == <literal>`, `$tenant.<path> == <literal>`, or a bare bool at either | a fact about the caller or their tenant | one constant per call, evaluated at the door before planning; false removes every row |
| `<row path> == $caller.<path>` / `== $tenant.<path>` | a row field against a caller fact | an equality against a per-call constant |

`<path>` is forward hops only, through declared refs from `members` or
`tenants`, plaintext skeleton only (G3 holds: a sealed field anywhere on
either side is `guard_on_sealed`). G2 is widened by one word: a disjunct
references the caller when it names `$caller` or `$tenant`.

The example reads: a note is visible to callers whose tenant holds a `pro`
subscription, or to a tenant owner. The first disjunct is a reverse step
into `subscriptions`, which refs the tenant, so it is a walk G1 already
admits once `$tenant` exists. The second is new.

**How a tenant reaches a deployment entity.** The request is bound to the
tenant as today (`X-Ordo-Space`). The op's sources are deployment entities,
so the planner reads the deployment's partition; `$caller` is the caller's
members row in the tenant, `$tenant` the tenant's row. No window, no second
connection: the universal read window is this rule, built. An op that mixes
a tenant entity and a deployment entity in one pipeline is refused
(`cross_space_join`), because under one database per tenant (ruled
2026-09-25) they are two databases; the join is done on the device or
through a feed.

### The three levels, written

| Level | Who reads | Spelling |
|---|---|---|
| Public | anyone | `public` on the fields, `public` on the op (§1) |
| Signed in | any person signed in, through their tenant | `deployment` on the entity, no `access` clause |
| Narrowed | callers a guard admits | `deployment` and `access read <walk>`, with `$tenant` and caller-side atoms |

### CDK

```ts
const betaNotes = entity('betaNotes', { title: t.text(), body: t.text() })
  .deployment()
  .accessRead(g.walk(g.any(
    g.step('subscriptions', g.all(g.eq('tenant', g.TENANT), g.eq('plan', lit('pro')))),
    g.callerIs('role', lit('owner')),
  )))
  .accessWrite(g.OPEN);
```

`g.TENANT` joins `g.CALLER`; `g.callerIs(path, lit)` and `g.tenantIs(path,
lit)` are the caller-side atoms; `g.eq(path, g.tenantField('region'))` is
the row-against-constant form. `GuardAtomNode` gains `{ k: 'callerSide';
root: 'caller' | 'tenant'; path; lit }`, and the `cmp` atom's `caller:
boolean` becomes `rhs: 'caller' | 'tenant' | { root, path } | null`. The
`p.` namespace gains `p.tenant` beside `p.caller`.

### Compiler checks

| Class | Refused | Message |
|---|---|---|
| `cross_space_join` | a pipeline listing a tenant entity and a deployment entity, directly or through composition | `orders` is a tenant entity and `plans` is the deployment's. They are not one database; read them in two ops, or feed one into the other. |
| `deployment_ref_from_tenant` | a tenant entity with a ref to a deployment entity, or the reverse | a ref cannot cross the partition; store the id in an `id` field and look it up in a second op. (Lifted later if a stable cross-partition lookup is built.) |
| `tenant_in_public` | `$tenant` in a `public` op | as `public_caller` |
| `invalid_guard_walk` | a caller-side path through a sealed field, or a hop that is not a declared ref | unchanged class, new case |
| `caller_side_in_default` | `$tenant` in a shape default | as `caller_in_default` |

### Alternatives considered

- **An op flag instead of an entity line** (`op pricing deployment =`).
  Rejected: the compiler could not refuse a cross-partition join, because
  the partition would be a property of the op and not of the sources. The
  2026-09-12 ruling said the system space needs no placement syntax, which
  was true before any entity had to be served to the public and joined
  against nothing else.
- **Only data-side walks, no caller-side atoms**: write an `audience` link
  entity per deployment entity and test `audience(tenant == $tenant)`.
  Kept as legal, and it is the right shape when visibility is per row. It
  cannot say "every pro tenant reads all rows" without a row per tenant per
  row, which is why the caller-side atom exists.
- **`$caller.role` as sugar for a members walk.** No walk exists to
  abbreviate: the caller's members row is reachable from a deployment row
  by no ref, so the per-call constant is the only compilation.

### Interactions

- **With `public` (§1)**: `public` requires `deployment`.
- **With external entities (§8)**: an external entity has no `$space` and
  is declared `shared`. The access profile decides which tenants may call
  its ops (2026-11-15). Whether the three levels apply is not settled.
- **With settings (§7)**: a developer who wants a tenant to opt in to a
  feed from the deployment's space exposes a setting, and the guard tests
  it through `subscriptions`-style data the setting op writes.
- **With API keys (§4)**: a deployment owner's key calls as itself, as a
  grantee deployment does. In a tenant that let it in, `$tenant` is that
  tenant. A key made inside a tenant acts as its maker or as a service
  account, and `$tenant` is the tenant it was made in (2026-12-27).

---

## 4 · API keys: no new syntax (rewritten 2026-12-27)

**What it is.** A key that a non-Ordo app holds to call this deployment's
door. Ruled 2026-10-03 (`public-data` asks 13, 21). The runtime design is
`design-public-path.md` §7, rewritten 2026-12-27 on the owner's direction:
*"API Key should be an extension of a deployment grant, and should function
as the deployment - similar to a peer."*

**The `grant` block defines a type of key** (owner, 2026-12-27: *"You
define the type of key and then it exists to distribute, and generate with
limited scopes as needed. The ordo defines the max size of that scope."*).
It is built (`definition-language.md`, "`grant`";
`crates/ordo-peer/src/grantee_grants.rs`). The file says the largest scope
any key of that type can have. A key is runtime data: it picks 1 type and
narrows it, and it never widens. The same block defines a deployment
owner's key and a key made inside a tenant.

```
grant billing as itself {
  std.invoices.list
  markPaid
}
```

- A key is issued only under a grant marked `as itself`.
- The op lines, patterns and `!` lines mean what they mean for a grantee
  deployment. A pattern, `*` included, never opens a platform op.
- A deployment owner who wants a key to reach every op of the program
  writes `*` in the block. That is the opt-in to the wide reach.
- **The file never names a key**, who has it, a tenant, a person, a role
  or a service account. Those are runtime data (owner, 2026-11-30).
- **A key's own narrowing uses the same pattern syntax** as the block's op
  lines (owner, 2026-12-27: *"Make sure the same wildcard/regex syntax we
  had for the peer grant definitions."*). It is given when the key is made,
  not written in the file.
- **Who may make a key inside a tenant is not syntax.** Making a key is an
  ordinary op. The app developer exposes it, by tenant. The tenant's own
  profile and per-member overrides say which roles and people have it
  (`glossary.md`, "profile / role / override"). No line on the grant block
  names roles.
- A quota is not written in the block. The block holds op lines only. A
  key's quota is a row set at runtime, default unlimited (ruled, ask 21).

Runtime, in `design-public-path.md` §7:

```
std.deployment.issueKey($grant, $name, $label?, $tenant?, $readOnly?, $ops?, $expires?, $metadata?)   # built (K1)
std.deployment.keys                                             # built (K1)
std.deployment.rotateKey($key: id)                              # K5
std.deployment.revokeKey($key: id)                              # built (K1)
std.space.setGrantee($grantee: text, $from: text, $on: bool)    # exists: a tenant lets a deployment owner's key in
std.space.issueKey($grant, $label, $for?, $readOnly?, $ops?, $expires?, $metadata?)   # K7: a key made inside a tenant
std.space.keys, std.space.rotateKey($key), std.space.revokeKey($key), std.space.revokeKeys   # K7, K10
std.deployment.revokeKeys($space)                                                    # K7: the app ends a tenant's keys
std.space.addServiceAccount($name, $role), serviceAccounts, removeServiceAccount     # K11
```

Issuing, rotating and revoking ask a reauth by default, and a documented
setting turns it off (owner, 2026-12-27).

### CDK

Nothing to add (AGENTS.md rule 13). The form exists in
`clients/ordo-cdk/src/core/build.ts`:

```ts
const billing = grant('billing', [listInvoices, markPaid], { asItself: true });
```

### Compiler checks

None new. The `grant` block's own checks apply (`grant_block`,
`grant_matches_nothing`, `grant_pattern_invalid`,
`grant_line_changes_nothing`). At issue time the door refuses a grant that
is not in the serving version or is not marked `as itself`, by name.

### What was here before, and why it went

The 2026-10-04 text proposed a top-level `apikey <name> { ops …; quota.* }`
block, an `apikey()` CDK declaration, `rate()` for its quota line, 5
compile classes (`apikey_platform_op`, `apikey_unknown_op`,
`apikey_step_up_op`, `apikey_empty`, `unknown_setting`) and
`std.space.issueKey` making a members row `key_<id>` with pinned manifest
hashes. None of it is built. It is proposed for withdrawal because:

- the `grant` block, built since, already lists the ops an outside caller
  may reach, with patterns and a plan that shows every change;
- a key is now a caller under a deployment grant, with no members row of
  its own and no capability pins. A key made inside a tenant acts as a
  member who has a row: its maker, or a service account;
- a second block would say the same thing twice (AGENTS.md rule 11).

The ruling that stands: keys are issued at runtime against a declaration in
the program (`syntax-additions` ask 8, *"correct"*). The declaration is the
`grant` block. The owner ruled on 2026-12-27 that a grant block defines a
type of key (*"ok that works."*), so no `apikey` block is built.

### Decisions (ruled 2026-12-27)

The full list, with the runtime ones and what is still open, is in
`design-public-path.md` §7. The 2 that touch the language are ruled:

1. The `grant <name> as itself` block is the only declaration a key needs.
   It defines a type of key, and each key is narrowed when made.
2. Keys are made inside a tenant too, with the same grant block. Both
   kinds stay: a personal key acts as its maker, a service key acts as a
   service account. Increments K7, K10 and K11.

Nothing open touches the language. The 5 runtime choices the plan found
were ruled the same day (`design-public-path.md` §7, "Decided for keys
inside a tenant").

### Interactions

- **With settings (§7)**: a key's quota is a runtime row, not a settings
  line in the file. The key numbers (default life, rotation overlap, keys
  per grant) are deployment settings.
- **With `$tenant` (§3)**: a deployment owner's key calls as itself and
  has no members row. In a tenant that let it in, `$tenant` is that tenant.
  A key made inside a tenant acts as a member of it, and `$caller` is that
  member.
- **With `public` (§1)**: a grant may list a public op; the call is then
  counted in the space it runs in.
- **With external entities (§8)**: a grant may list an op over an external
  entity.

---

## 5 · `prev`: renames and correspondence across versions

**Built 2026-11-23** (`plan-versions.md` increment 15): the spelling below,
the 3 compile checks, the plan checks, the CDK, and the offer to remove a
landed mark. Added in the build: `prev_sealed` (a sealed field cannot be
copied under a new name) and `prev_mapping_required` (a merge or a move,
refused until the plan offers a mapping). An entity rename is built
2026-11-24 (`plan-versions.md` increment 15). See
`definition-language.md`, "`prev`".

**Splits and merges built 2026-11-25** (`plan-versions.md` increment 15b),
as the spelling below says: two fields each `prev(name)` is a split,
`prev(first, last)` a merge. The mapping is the stored plan's: `--fill` for
each new field and `--reverse` for each old one, or `--one-way`. The
compile check `prev_duplicate` no longer refuses a split.

**Type casts and entity splits built 2026-11-25** (`plan-versions.md`
increment 15c). A rename whose type changes is a one-to-one map, converted
by the plan's `--fill` (`int(count)`, `text(qty)`, `bool(t)`). An entity
`(prev: whole)` while `whole` stays declared is a part split off it, with
the rule `--correspond <part>.<link>`: one part row per whole row.

**Moves and entity merges built 2026-11-25** (`plan-versions.md`
increment 15d). `prev(other.field)` moves a field, with the rule
`--correspond <other>.<link>`: each `other` row gives its values to the
row its `owned unique` link names. With `other` removed and every field
moved it is an entity merge, which keeps both shapes and reverts; with
`other` kept it is one way (`--one-way`).

**Moves through a link that is not unique built 2026-11-25**
(`plan-versions.md` increment 15e, `forward-gaps` ask 7). The rule names
its rows: `--correspond "<entity>.<link> first|latest|all [by <field>]
[where <condition>]"`, rules separated by `;` and tried in order. Into the
one side, `first` or `latest` by a field gives the value; into the many
side, `all`, or the first or latest, takes it. The condition is in Ordo's
own expression language. Rows that meet no rule are listed and the move
waits. Such a move is one way.

**What it is.** A declaration that a renamed entity or field is the same
thing as a name in the previous version, so the plan renders a rename and
never a drop-and-add. Ruled 2026-10-01 (`forward-gaps` asks 6, 8, 18;
checklist 27x), with the owner's spelling `entity derpderp (prev blabla)
{}`, `field macaroni (prev c)`. Where it lives, source or plan, was deferred
to this design (2026-10-03).

### Spelling, in source

```
entity customers (key: cust, prev: clients) {       # was `clients` in the previous version
  fullName:  text  prev(name)                       # was `name`
  email:     text  sealed indexed unique normalize(lower)
  note:      text? prev(orders.shippingNote)        # moved here from a related entity
}
```

- **Entity**: `prev: <oldName>` in the header paren, beside `key:`. The
  paren is the header's option slot already (`(key: proj)`), and its
  entries are `word: value`.
- **Field**: `prev(<old>)` in the modifier tail, the shape `normalize(lower)`
  has. `<old>` is a field of this entity in the previous version, or
  `entity.field` for a move.
- **Reach**: one version back only (ruled). A `prev` names something in
  the version serving now.
- **Splits and merges** build on it: two fields each `prev(name)` is a
  split; `prev(first, last)` is a merge. The mapping expression for either
  is a plan option (`forward-gaps` 7, 15), rendered when the plan sees two
  targets or two sources and refused with the options if none is chosen.

### Spelling, in the plan

The alternative, given in full because the owner asked for both.

`ordo plan` diffs the versions and finds a dropped `clients` and an added
`customers` with the same fields. It renders the options (`rename clients to
customers`, `drop and add`) and refuses until one is chosen:

```
ordo plan . --against prod --choose clients=customers --choose customers.name=fullName
```

The choice lands in the stored plan and in the receipt file beside the
`.ordo` sources. The `.ordo` carries nothing about the rename.

### Recommendation: source, and the receipt repeats it

- A rename is a fact about the program. The reader who meets `customers`
  wants to know it was `clients` where the new name is, in the diff of the
  file they are reviewing.
- Agents write Ordo. A grammar that cannot say "this is the old X" makes
  the agent say it in a command-line flag the next run forgets.
- The receipt still records the step (ruled: "a receipt that can be
  committed"), so reversibility is kept: the reverse of a rename is the
  rename read backwards, generated with the forward one.
- The cost is one line that goes stale after the step lands. Stale is a
  warning, never a refusal, so housekeeping never blocks a deploy.

The tension with the 2026-10-01 ruling (choices live in the plan) is real
and stated: `prev` moves one kind of choice into the source. The owner
flagged it (ask 23) and deferred to this design. Draft ask 1.

### CDK

```ts
const customers = entity('customers', {
  fullName: t.text().prev('name'),
  email:    t.text().sealed().indexed().unique().normalize('lower'),
  note:     t.text().optional().prev('orders.shippingNote'),
}, { key: 'cust', prev: 'clients' });
```

`prev()` on `TypeSpec` (refused on a parameter, like `sealed`);
`EntityOptions.prev`; `FieldNode.prev: string[] | null` (a merge has two);
`EntityNode.prev: string | null`.

### Compiler and plan checks

The compiler never sees a database, so `prev` is checked twice: shape at
compile time, correspondence at plan time.

| Class | When | Refused | Message |
|---|---|---|---|
| `prev_self` | compile | `prev` naming the field's or entity's own name | `fullName prev(fullName)` says nothing. |
| `prev_still_declared` | compile | `prev(name)` while `name` is still a field of the entity | `name` still exists, so `fullName` is not its rename. Remove one. |
| `prev_duplicate` | compile | two fields of one entity with the same `prev` target | both `first` and `fullName` claim `name`. A split needs the plan's mapping; name the split in one of them. |
| `prev_type` | plan | a rename whose types differ with no cast option chosen | `clients.name` was `text` and `customers.fullName` is `text(80)`. Options: cast, with the 3 rows that would truncate listed; refuse. |
| `prev_unresolved` | plan | the named previous thing is not in the served version | the version serving now has no `clients`. `prev` reaches one version back only. |
| `prev_stale` | plan, warning | the rename already landed in the served version | `customers (prev: clients)` is done; remove the mark. |

A `prev` on an entity makes the plan render **rename** (copy, swap, drop)
with reverse statements, in place of the drop-and-add the diff would
otherwise propose and refuse. Under dual writes (ruled 2026-10-01) both
columns stay current through the soak, so the reverse is a switch.

### Alternatives considered

- **The owner's exact spelling in both places, `(prev x)` with no colon.**
  Not taken, because the header paren's one existing entry is `key: proj`,
  and a slot with two entry shapes is two spellings of one thing. If the
  owner prefers `(prev clients)`, `key:` should lose its colon too, in the
  same change.
- **A `renames { clients -> customers }` block.** Rejected: far from the
  declaration, and `->` already means a ref.
- **Inferring renames from field similarity.** Rejected: that is the
  non-deterministic area the owner named; a guess that is wrong moves data.

### Interactions

- **With orphans (§6)**: a field that is removed and has no `prev` pointing
  at it is orphaned. A field with a `prev` pointing at it is renamed, and
  nothing is orphaned.
- **With external entities (§8)**: settled 2026-11-15 (`external-entities`
  ask 7; review 2026-11-23). `prev` on an external's field is refused as
  `external_unsupported`. A breaking change to the
  foreign table stops every op reading the entity until a regenerated
  translation is applied (`plan-external-entities.md` §7).
- **With settings (§7)**: a renamed setting is a catalogue matter, not a
  program one; the catalogue keeps old names as aliases for one release.

---

## 6 · Orphan instead of drop

**What it is.** A field or entity the program stops declaring is kept,
unserved, reported, and never dropped by default; dropping is an explicit
step. Ruled 2026-10-01 (`forward-gaps` ask 20; checklist 27y).

### Spelling: the default needs no words

Removing a declaration orphans it. The program says nothing, and the plan
says:

```
orphaned (kept, unserved):
  customers.fax          since v12   text?    1,204 rows hold a value
  legacyNotes            since v9    entity   388 rows
```

The column or table stays. The new version never reads or writes it. New
rows have no value for an orphaned column, so an orphaned NOT NULL column
has its NOT NULL lifted in the same expand step (class A, additive).
Reverting to a version that declared it is a switch (ruled): the data was
never gone.

### Spelling: pruning is a plan choice, never a source line

Ruled 2026-10-03 (ask 11): *"yes - but maybe prune is better with an extra
confirmation."* The word is **prune**, and it takes a second confirmation.

```
ordo plan . --against prod --prune customers.fax --prune legacyNotes
```

The choice lands in the stored plan and the receipt, runs under the
destructive-change confirmation DL §9 already requires (explicit
confirmation, the apply is a command with an actor, a BYO-DB tenant's owner
confirms), and the plan prints the row counts it will destroy. Then a second
confirmation at apply time names each pruned field or entity and its row
count, typed back by whoever applies it.

`ordo prune` is already a command: it trims the command log. The plan flag
`--prune` lives under `ordo plan`, so the two never share a command line.

Review 2026-11-23: `ordo evolve` was ruled on 2026-10-04 as the command that
renders and stores a plan. So the flag is `ordo evolve --prune <field>`.
Build order: `plan-versions.md` §4, increment 14.

Why not a source spelling (`drop customers.fax`): a drop is an act on one
deployment's data, with an actor and a confirmation. It can differ between
dev and production, and it happens once. Source carries facts about the
program. The same reason `prev` belongs in source puts `drop` in the plan.

### Reclaiming an orphan

A later version that declares `customers.fax` again, with the same type,
reattaches it: the plan says `reclaimed: customers.fax (orphaned since v12)`.
A different type is a class B change and renders its options.

### CDK

Nothing. The CDK emits the program, and the program has no words for this.

### Compiler and plan checks

| Class | When | Refused | Message |
|---|---|---|---|
| `orphan_name_reused` | plan | a new declaration whose name matches an orphan of a different kind (a field where an entity was) | `legacyNotes` is an orphaned entity; a field cannot take its name until it is pruned. |
| `prune_unknown` | plan | `--prune` naming something that is not orphaned | `customers.fax` is still declared. Remove it from the program first. |
| `orphan_prev` | compile | a `prev` pointing at a name the program still declares (see §5) | as `prev_still_declared` |

### Alternatives considered

- **`orphan` as an explicit source mark** (`fax: text? orphan`). Rejected:
  the ruled default is orphan, so the mark would say what omission already
  says, and a field that is still declared is not orphaned.
- **Drop after N versions automatically.** Rejected: "pruning is an
  explicit step", ruled.

### Interactions

- **With `prev` (§5)**: a `prev` turns a would-be orphan into a rename.
- **With external entities (§8)**: an external entity cannot be orphaned or
  dropped by Ordo, because the table is not Ordo's. The schema planner never
  sees it. Removing its declaration simply stops serving it; the plan lists
  the table under "present, not Ordo's" (27j).
- **With `public` (§1)**: an orphaned public field stops being served at
  once, and the public cache drops every result that read it (the exact
  invalidation the plan already requires).

---

## 7 · Settings in the program and the CDK

**What it is.** Every setting an app developer may own gets a spelling in
the program and a function in the CDK, with the layers the developer
exposes declared there. Ruled 2026-09-29 (checklist 18ac, 24a to 24f;
`settings.md`, `audit-settings-wiring.md`). The principle, in the owner's
words: limits and choices are layered, a tenant or person can change a
setting when the app developer exposes it, never one hardcoded system
value.

### The four layers, and where each is written

| Layer | Who | Where it is written |
|---|---|---|
| Deployment default | Ordo ships it; the deployment owner may change it by environment or console | the settings catalogue; `ORDO_*` |
| App developer | the program | `settings { }` |
| Tenant | a tenant owner or manager | `std.space.setSetting`, only where the program says `tenant` |
| Person | one person, for themselves | `std.person.setSetting`, only where the program says `person` |
| The individual act | an op parameter (`$expires` on a share link) | checked at the door against the effective value |

The effective value is resolved top down: the deployment's default, then the
program's value if set, then the tenant's if exposed and set, then the
person's if exposed and set, then the act's parameter, each checked against
the bounds the layer above declared.

### Spelling

```
settings {
  session.life            = 12h     tenant <= 12h   person <= 12h
  share.linkLife          = 7d      tenant <= 30d
  commandlog.undoHorizon  = 90d     tenant >= 90d           # a tenant may lengthen, never shorten
  admission.defaultRole   = "viewer"
  live.refetchPace        = 250ms                           # §9
  door.pageSize           = 50
  public.cacheLife        = 60s
  public.writeRate        = 60 per 1h
  stepUp.freshness        = 300s    tenant <= 300s
}
```

One line per setting:

```
<name> = <value>  [tenant [<= v] [>= v]]  [person [<= v] [>= v]]
```

- **`<name>`** comes from the settings catalogue, a closed table the
  compiler holds: `settings.md`'s inventory, section by section, each with
  its type, Ordo's default and which layers it may be exposed to. Dotted,
  lowerCamel, from a closed list. An unknown name is refused with the
  nearest names.
- **`= <value>`** is the app developer's value. Omitting the line keeps
  Ordo's default. The type is the catalogue's; it is not written again.
- **`tenant`** exposes the setting to tenant owners and managers; **`person`**
  to each person for themselves. Omitted, the layer cannot change it.
- **Bounds** after a layer word say how far that layer may move it. `<= v`
  is a ceiling, `>= v` a floor, both may be given. No bound: any value of
  the type. Bounds are checked at the door when the layer sets, and the
  compiler checks the developer's own value lies within any bound it
  wrote.
- **Values**: the literal grammar the language has, plus `<int> per
  <duration>` for rates. No expressions.

Where it goes: one `settings` block per program, top level, anywhere.
Two blocks are `duplicate_settings`.

### Per-op settings

`door.pageSize` and `door.bodyLimit` are per op in `settings.md`. This round
sets them program-wide. The per-op form, filed for 18ac's build and not
decided here: a header entry `op listProducts settings(door.pageSize = 100)
=`. Draft ask 13.

### Runtime

```
std.space.setSetting($name: text, $value: …)      # owner or manager; checked against the program's bounds
std.space.settings                                 # every exposed setting with its effective value and who set it
std.person.setSetting($name: text, $value: …)
std.person.settings
```

One store in the control database, keyed by setting name and tenant (or
principal); one resolver; recording to the deployment stream and the
tenant's own (`audit-settings-wiring.md`, "Shared machinery", the four
pieces 24a names). Values read on every request are cached per replica
and announced on change, as membership changes are.

### CDK

```ts
settings(
  s.session.life(dur(12, 'h')).tenant({ max: dur(12, 'h') }).person({ max: dur(12, 'h') }),
  s.share.linkLife(dur(7, 'd')).tenant({ max: dur(30, 'd') }),
  s.commandlog.undoHorizon(dur(90, 'd')).tenant({ min: dur(90, 'd') }),
  s.admission.defaultRole(lit('viewer')),
  s.live.refetchPace(dur(250, 'ms')),
  s.public.writeRate(rate(60, dur(1, 'h'))),
);
```

`s.*` is **vocabulary**: generated from the catalogue by `ordo gen ts`, one
typed function per setting, so an unknown name is a TypeScript error before
it is a compile error. `.tenant()` / `.person()` with optional `{ min, max
}` are **skeleton**. `SettingLineNode { name; value; tenant: Bounds | null;
person: Bounds | null }` and `SettingsNode { kind: 'settings'; lines }` join
`core/ir.ts`.

### Compiler checks

| Class | Refused | Message |
|---|---|---|
| `unknown_setting` | a name not in the catalogue | `sessions.life` is not a setting. Did you mean `session.life`? |
| `setting_type` | a value of the wrong type | `session.life` is a duration; `12` is an int. |
| `setting_not_exposable` | `tenant` or `person` on a setting the catalogue keeps at the deployment layer | `passkey.ceremonyLife` is the deployment's; a tenant cannot set it. |
| `setting_out_of_bounds` | the developer's value outside a bound they wrote | `share.linkLife = 60d` is above its own `tenant <= 30d`. |
| `setting_bounds_empty` | `>= v` above `<= v` | the floor is above the ceiling. |
| `duplicate_setting` | one name twice | `session.life` is set twice. |
| `duplicate_settings` | two `settings` blocks | one block per program. |
| `setting_rate_only` | `per` on a setting that is not a rate | `door.pageSize` is a count, not a rate. |

Changing a setting's value is a class A change: no migration, applies on
activation. Adding `tenant` is additive. Removing `tenant` from a setting
tenants have set is refused with the options: keep their values as frozen,
or reset them to the program's value.

### Alternatives considered

- **Keep the `policy` blocks** (`policy commandlog { undoHorizon 90d }`).
  Rejected: they never parsed (2026-09-16), they group by subsystem rather
  than by what a reader is looking for, and they have no place for the
  layer words. `policy` stays reserved until 18g retires it. Draft ask 6.
- **A type on every line** (`session.life: duration = 12h`). Rejected: the
  catalogue holds the type; a second statement of it can only drift.
- **App-defined settings** readable in op bodies (`$settings.maxSeats`).
  Deferred: a value in expressions is a different feature with its own
  determinism questions. Draft ask 7.
- **Bounds as a range literal** (`tenant 1d..30d`). Rejected: the language
  has no range form and `<=` already means a bound on parameters.

### Interactions

- **With API keys (§4)**: none in the file since 2026-12-27. A key's quota
  is a runtime row.
- **With live pacing (§9)**: `live.refetchPace` is a settings line.
- **With `public` (§1, §2)**: the public path's cache life and write rate
  are settings.
- **With external entities (§8)**: `external.checkEvery` (how often the
  foreign table is compared with its translation) is a setting.
- **With `$tenant` (§3)**: a tenant's choice of an exposed setting is data
  a guard may test, through a deployment entity the setting op maintains.
  `std.space.settings` is the read.

---

## 8 · External entities

**What it is.** A generated, read-only translation of a table Ordo does not
own, kept in the schema as its own kind (`schema.externals`) and served to
ops, guards and the SDK as an entity. Ruled 2026-10-01, reshaped 2026-11-15
(`external-entities`; checklist 27i). **`plan-external-entities.md` is the
single source.** This section only places the syntax among the others.

### Spelling

```
external customers from crm.customers shared {
  id      <- customer_id
  name    : text    <- full_name
  email   : text?   <- email
  account -> accounts <- account_id
}
```

- **`external`** opens the block. **`from`** is contextual, legal only here,
  and names the schema and table. **`shared`** is required (2026-11-15):
  every space reads every row and the access profile decides which tenants
  may call the ops.
- **`<-`** maps a field to a column. A new two-character token, the mirror
  of `->`: data comes in. Elsewhere it is a parse error (`x <- 1` no longer
  lexes as less-than-minus; write `x < -1`).
- **`id <- col`** is required: one unique, not null column. Ids reach the SDK
  as prefixed text over the raw key (`cust_42`).
- Every field states its Ordo type, so ops type-check without the foreign
  catalogue.
- A ref may point at another external entity only. A ref from an external
  entity to a native one is refused.
- An external entity has no `$space`. The schema planner, DDL, dev reset and
  erase never see it.
- It is read-only. Only derived `get` and `list` exist. Writes reach a
  non-Ordo system through its own API.

The block is **generated** by `ordo introspect --external` and regenerated
when the foreign table changes (`plan-external-entities.md` §7, §11).

### Compiler checks

The classes and messages are in `plan-external-entities.md` §2:
`external_read_only`, `external_owned`, `external_acl`, `external_sealed`,
`external_unsupported`, `external_inherited_guard`, `external_not_live`,
`external_ref_to_native`, `external_composite_key`, `external_no_key` and
`external_needs_shared`.

### Alternatives considered

- **`from` as a reserved word.** Rejected: `from` is a plausible field name
  (`messages.from`) and `declparse.rs` already refuses it as a borrowed SQL
  spelling in source position with a hint. Contextual, in one position,
  keeps both.
- **`=` for the mapping** (`name: text = col`). Rejected: `=` is a
  default.
- **No type on the field, inferred from the column.** Rejected: ops would
  type-check against a catalogue the compiler never reads (compiling never
  looks at a database).

### Interactions

- **With `public` (§1)**: not settled by the 2026-11-15 plan, which gates an
  external entity by the access profile. Open.
- **With `$tenant` (§3)**: `shared` is slice 1. A tenant-column map comes
  later.
- **With `prev` (§5)**: not settled by the plan. Open.
- **With orphans (§6)**: never orphaned or dropped by Ordo; stops being
  served when undeclared.
- **With settings (§7)**: `external.checkEvery`.
- **With API keys (§4)**: a `grant` block may list an op over an external
  entity, and a key under it then calls that op.

---

## 9 · Interface details: sort order and live pacing

### 9a · A read states its sort order (27o)

**What it is.** The interface descriptor states each read's order, so the
device copy returns rows in it. Ruled 2026-10-01 (`react-live-device`),
*"as long as the language allows it"*: a read whose order the language
cannot state keeps id order and says so.

**No new syntax.** `sort` already states the order in the body; the typed id
is always the final key (DL, Determinism). The addition is in the
interface: per read op,

```json
"order": { "keys": [{ "path": "placed", "desc": true }, { "path": "id", "desc": false }],
           "stated": true }
```

- `stated: false` when the op ends in `group` or `reduce` with no `sort`
  (bucket order is the planner's), or when a sort key is an expression the
  device cannot evaluate (`cond`, `lower`, a sealed field). Then `keys` is
  `[{ "path": "id" }]`.
- `cursor` (`stable` / `drifting`) rides beside it, as today.

Compiler check: none new. The CDK already has `.sort()`; the SDK reads
`order` and sorts the device copy with the same codepoint rule the server
uses (`COLLATE "C"`).

### 9b · Live refetch pacing is a setting (27n)

**What it is.** Group bursts and wait at least a quarter second between
refetches, as a setting. Ruled 2026-10-01.

```
settings {
  live.refetchPace = 250ms   person >= 100ms
}
```

The deployment default is Ordo's 250ms; the program may change it; a person
may lengthen it on their own devices when exposed. The individual act is
the hook's option (`useLive(op, { pace })`), checked against the effective
value by the client: a hook may slow down, never speed up past the floor.
The React client reads the value from the interface, where the resolved
settings for the caller ride with the descriptor.

Interaction with §7: this is the smallest complete example of the layering
rule, and the one to build first.

---

## 10 · Summary table

| Addition | Keyword or form | Attaches to | Compiler check (main class) | CDK form |
|---|---|---|---|---|
| Public field | `public` | field tail | `public_sealed`, `public_tenant_entity`, `public_guarded` | `t.text().public()` |
| Public entity, cascading | `public`, `public*` | entity line | as above, per field | `.public()`, `.publicAll()` |
| Public op | `public` | op flag | `public_reads_private`, `public_caller`, `public_composes_private` | `.public()` |
| Public write | `public` on a write op | op flag | `public_write_mode`, `public_unbounded_text` | `.public()` |
| Form grant | none | runtime: `std.deployment.formLink` | door: write ops, create mode | none |
| Deployment entity | `deployment` | entity line | `cross_space_join`, `deployment_ref_from_tenant` | `.deployment()` |
| Caller's tenant | `$tenant` | reserved parameter | `tenant_in_public`, G15 extension | `p.tenant`, `g.TENANT` |
| Caller-side guard atoms | `$caller.<path>`, `$tenant.<path>` | guard walk (G1a) | `invalid_guard_walk`, `guard_on_sealed` | `g.callerIs`, `g.tenantIs`, `g.tenantField` |
| API key declaration (2026-12-27) | none new: the built `grant name as itself { ops }` block | top-level block | the `grant` block's own (`grant_block`, `grant_matches_nothing`) | `grant(name, lines, { asItself: true })`, exists |
| Rename, entity | `(prev: old)` | entity header paren | `prev_still_declared`, plan `prev_unresolved` | `{ prev: 'old' }` |
| Rename, field | `prev(old)`, `prev(entity.old)` | field tail | `prev_self`, `prev_duplicate`, plan `prev_type` | `.prev('old')` |
| Orphan | omission | the plan reports | plan `orphan_name_reused` | none |
| Prune | `ordo plan --prune` | the plan and receipt | plan `prune_unknown`, two confirmations | none |
| Settings | `settings { name = value [tenant [bounds]] [person [bounds]] }` | top-level block | `unknown_setting`, `setting_not_exposable`, `setting_out_of_bounds` | `settings(s.a.b(v).tenant({ max }))` |
| Rate value | `<int> per <duration>` | setting value | `setting_rate_only` | `rate(n, dur)` |
| External entity | `external name from s.t shared { f: type <- col }` | top-level block | `external_read_only`, `external_unsupported`, `external_no_key`, `external_needs_shared` (full list in `plan-external-entities.md` §2) | not specified |
| Sort order stated | none | interface `order` | none | none |
| Refetch pacing | `live.refetchPace` | settings line | as settings | `s.live.refetchPace(dur)` |

### New reserved words

Six reserved words, two contextual words, one token, one reserved
parameter:

| Kind | Words |
|---|---|
| Reserved (head a clause or a declaration) | `public`, `deployment`, `prev`, `settings`, `external`. `apikey` is proposed for withdrawal (§4, 2026-12-27), which makes 5 |
| Contextual (one position each, never reserved) | `from` (after an external entity's name), `per` (after an int in a setting value); `tenant` and `person` (after a setting value) are also contextual |
| Token | `<-` |
| Reserved parameter | `$tenant` |

`prev` is reserved rather than contextual because it appears in two
positions (header paren, field tail); `key` stays contextual because it has
one.

**The keyword table that must change, and the gates behind it:**

1. `crates/ordo-syntax/src/token.rs`, the `Keyword` enum and its `parse`
   table (lines 73 to 142). This is the lexer's table;
   `crates/ordo-syntax/src/lexer.rs` only calls `Keyword::parse`.
2. `crates/ordo-gen/src/spell.rs` matches `Keyword` exhaustively with no
   wildcard; `cargo build` fails until each new word has a spelling or a
   stated reason for none. `crates/ordo-gen/tests/ratchet.rs` guards that.
3. `clients/ordo-cdk/src/generated/vocabulary.ts` is regenerated by `ordo
   gen ts`; `test/vocabulary.test.ts` asserts every offered name resolves.
4. The lexer test `fully_reserved_words_lex_as_keywords`
   (`crates/ordo-syntax/src/lexer.rs:759`) and a conformance reject case
   per word (`entity x { public: int }` must fail).
5. `docs/definition-language.md` §2, the reserved-word list.

**A finding for the lead.** The list in `definition-language.md` §2 and the
`Keyword` enum disagree today. The document lists `read write open route
std`, which the enum does not reserve (`read` lexes as an identifier, by the
lexer's own test at line 881). The enum reserves `space auth compliance
cond`, which the document's list omits. The document says the list is
"mechanically regenerated from the grammar"; nothing regenerates it. One of
the two should be made the source and the other derived, in the same change
that adds these words.

### Draft board asks, in order

Each ask is one question of at most 160 characters. Each suggestion starts
with the answer in bold, then one sentence of why, at most 260 characters.

1. **ask:** Should `prev` be written in the .ordo source, with the plan's receipt repeating it, rather than chosen on the plan's command line?
   **suggest:** **Source.** A rename is a fact about the program; the reader and the agent meet it beside the new name, and the receipt still records the step for reversibility.

2. **ask:** Should `public` be a reserved word, so no field or entity may be named `public`?
   **suggest:** **Yes.** It heads an entity line and an op flag, and a word that is contextual in 3 positions is the kind of rule an agent gets wrong; `isPublic` serves the field.

3. **ask:** Should an entity whose rows live only in the deployment's space say so with a `deployment` line, required before any `public` mark?
   **suggest:** **Yes.** The compiler then knows which reads cross the tenant boundary and refuses a tenant-and-deployment join, which two databases cannot serve.

4. **ask:** Should `public` be refused on a field of an entity that has a read guard or an `acl`?
   **suggest:** **Yes.** The two lines disagree about who reads the row; public rows go in an unguarded entity, or the public op selects them in its body.

5. **ask:** May a guard test the caller's own row and tenant (`$caller.role`, `$tenant.plan`), compiled to one constant per call?
   **suggest:** **Yes.** It is the only way to write "every pro tenant reads this" without a link row per tenant per row, and it costs no join.

6. **ask:** Should one `settings { }` block replace the unparsed `policy` blocks as the single spelling for settings?
   **suggest:** **Yes.** One form carries every layered value and its exposure; `policy` never parsed, so nothing built changes.

7. **ask:** Should setting names come only from Ordo's closed catalogue this round, with app-defined settings deferred?
   **suggest:** **Yes, for now.** An app value readable in op bodies is a different feature with its own determinism rules, and 18ac is about Ordo's settings.

8. **ask:** Should API keys be issued at runtime against an `apikey` profile the program declares, naming the ops a key may ever reach and the quota default?
   **suggest:** **Yes.** The program sets the ceiling and the quota, a tenant issues keys inside it, and no grant ever lives in a file.

9. **ask:** Should a tenant owner or manager be able to issue API keys for the tenant's own customers by default, through `std.space.issueKey`?
   **suggest:** **Yes.** The app's customer is usually a tenant, and the profile already bounds what a key reaches; the deployment owner keeps `std.deployment.issueKey`.

10. **ask:** Should a `public` write op be limited to create mode, with no addressing, converge or delete?
    **suggest:** **Yes.** An anonymous converge-or-create could overwrite a row by a guessed key; a form only ever makes a new row.

11. **ask:** Should dropping an orphaned field or entity be a plan choice (`ordo plan --drop`) and never a line in the source?
    **suggest:** **Yes.** A drop is an act on one deployment's data with an actor and a confirmation, and can differ between dev and production.

12. **ask:** Is `<-` the right mark for a column mapping in an external entity, as the mirror of `->`?
    **suggest:** **Yes.** It says the data comes in, and a stray `<-` in an expression fails to parse instead of silently meaning less-than-minus.

13. **ask:** Should per-op settings such as page size wait for 18ac's build, spelled then as `op x settings(door.pageSize = 100) =`?
    **suggest:** **Later.** The block covers the app layer now, and the per-op form is best decided with the resolver that reads it.

14. **ask:** Should external entities be read at the same three levels as the deployment's space (public, signed in, narrowed by a guard)?
    **suggest:** **Reshaped 2026-11-15.** `shared` is required and the access profile decides which tenants may call the ops (`plan-external-entities.md` §5).

15. **ask:** Should the reserved-word list in definition-language.md §2 be generated from the `Keyword` enum, ending today's disagreement between them?
    **suggest:** **Yes.** The document claims it is regenerated and nothing does it; the enum is what the lexer reads, so it is the source.
