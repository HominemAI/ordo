# The public path at runtime: anonymous reads, the cache, API keys

Status: **ruled 2026-10-03; phase 1 (steps 1, 3, 4) built 2026-10-10**
(`public-path-design`, all 12 asks). Steps 1, 3, 4, 7 and 9 are built; 2, 5, 6, 8 and 10 are not, and 11 is optional (audit 2026-11-06). **2026-12-27:** §7 (API keys) and step 8 of §11 were rewritten against today's code; step 8 is built as increments K1 to K12. K1 (PR 251), K1a and K2 (PR 259) and K3 (PR 265) are built. The same day the owner ruled on keys inside a tenant; §7 "Keys inside a tenant" and increments K3, K7, K8 and K10 to K12 follow those rulings. The
departures are listed under §11. The human check: Turnstile, reCAPTCHA and hCaptcha, verified by the
server, off until a key is set. It follows `plan-public-data.md` and designs what
happens when a request arrives. The spelling of
the declarations is `plan-syntax-additions.md`, written beside this. This
document assumes those declarations exist: an op or field marked `public`, a
site label. API keys (§7) were rewritten on 2026-12-27: a key is issued under
a `grant <name> as itself` block, which exists, and step 8 is now increments
K1 to K12 (§11).

Every limit named here is a setting with a shipped default (§9). People are
the deployment owner, the app developer, a tenant's owner, and a visitor.

---

## 0 · In one screen

- **A request with no token** becomes a call by the reserved anonymous
  principal, allowed only on ops the compiler marked public, in the
  deployment's space and nowhere else (§1).
- **A public read** skips the per-call audit row, the guard walk and the
  membership lookup. It still binds its parameters, checks method, version,
  site and rate (§2).
- **Results are cached** by op, arguments and program version, and dropped
  the moment an entity the op reads commits a change. The signal is the
  `ordo.invalidate` notify the write path already sends (§3).
- **A read layer** serves the cache from the same binary in a mode. It
  holds one LISTEN connection per database and no request pool. Misses go
  upstream once, shared by every visitor waiting on the same key (§4).
- **Public writes** run the ordinary checked, logged pipeline, behind an
  hourly cap per op and a human check the provider confirms (§5). Built in
  phase 2.
- **API keys**: a `grant <name> as itself` block defines a type of key. A
  key is runtime data that picks 1 type and narrows it. The peer door
  checks it. A deployment owner's key acts as the external service itself. A
  key made inside a tenant acts as its maker or as a service account. The
  key record is built (K1), and the door admits a key in the deployment's
  own space (K2, §7).
- **CORS** becomes three layered lists. Public reads carry no credential, so
  they answer `*` and need no preflight (§8).

---

## 1 · The anonymous principal at the door

**Lead:** the door keeps its one rule, every call carries a credential. For a
tokenless request to a public op, the door supplies the credential itself: the
reserved anonymous principal, bound to the deployment's space.

### Today

- `check_access` refuses a request with no bearer before anything else runs:
  `None => Err(door_denial(&op.name, None))`
  (`crates/ordo-api/src/router.rs:800` to `:815`, message "missing bearer
  token"). Nothing is recorded; the stream and the metrics see no entry.
- The file door is the same shape: `blob_gate`
  (`crates/ordo-api/src/router.rs:199`) refuses a tokenless `GET /blob/{handle}`.
- With a token, `IdentityAccess::check` (`crates/ordo-host/src/lib.rs:1538`)
  verifies the MAC (`ordo_identity::verify`, `crates/ordo-identity/src/token.rs:192`),
  consults the revocation list, then runs `AccessEngine::check`
  (`crates/ordo-identity/src/access.rs:742`): suspension, delegation,
  capability pins or membership. Every denial is recorded to the security
  stream and counted in `ordo_denials_total`.
- The space is bound from `X-Ordo-Space` or `$space` before the check
  (`gate`, `router.rs:621`), and `Gate::approved_space` refuses to execute
  against a space other than the one authorized.

### The design

A tokenless request takes a short branch inside `check_access`, before the
token path, and nowhere else:

1. **Is the op public?** `OpSpec` gains `public: PublicMode` beside
   `live_capable` (`crates/ordo-api/src/spec.rs:358`), set by the compiler
   from the declaration. `None` is every op today. A tokenless request to an
   op that is not public gets today's `door_denial`, byte for byte, so a probe
   learns nothing about which ops exist.
2. **Which space?** The deployment's own space, always
   (`ordo_exec::erase::SYSTEM_SPACE`, `crates/ordo-exec/src/erase.rs:354`).
   A public request names no space. If it names one anyway, and it is not the
   deployment's space, the answer is the same `access_denied`. A tenant's
   space is never reachable without a token, which is what keeps tenants
   non-enumerable (§10).
3. **Who is the caller?** The reserved id `$anonymous`. The `$` is the
   character the platform reserves for names a caller cannot produce
   (`SYSTEM_SPACE_PREFIX`, `erase.rs:337`), so no directory entry, members
   row or token can ever carry it. One principal per deployment, since public
   data lives in one space. `access-model-explained.html` §3 proposed one per
   space before the model placed public data in the deployment's space; one is
   now enough.
4. **Which site?** If the deployment has registered site labels, the request
   carries one as the `site` query parameter (a parameter, not a header, so a
   public GET stays a simple request with no preflight, §8). A label that is
   unknown or switched off is refused with the same `access_denied`; the
   reason goes to the deployment stream and to the `site` label on the public
   counters. A deployment with no sites registered ignores the parameter.
   The label is for telling sites apart and switching one off. It secures
   nothing, and the design never treats it as a secret (ruled 2026-10-03).

The branch returns `Gate { principal: "$anonymous", space: SYSTEM_SPACE, .. }`
and the rest of the pipeline runs on it. `$caller` is bound to `$anonymous`
exactly as it is for a member (`run_call`, `router.rs:839`), so an executor
that ever met the anonymous caller would evaluate every guard false (DL G15).
The public path does not reach guards (§2), so this is a backstop, not the
mechanism.

### What the anonymous principal may do

| Request | Answer |
|---|---|
| `GET /op/{public read}` | served, through the cache (§2, §3) |
| `GET /op/{public read}?live=1` | served, as a shared stream (§4) |
| `POST /op/{public write}` | ordinary write pipeline, with limits (§5) |
| `GET /blob/{handle}` for a file of a public row | served through the cache; files follow their row (ruled) |
| anything else | `access_denied`, the door's one answer |

No platform op (`std.space.*`, `std.deployment.*`) is ever public. The
compiler refuses the qualifier on them, and the door checks it again from
the spec because the two are cheap and the failure is expensive.

### Blob reads

`blob_gate` takes the same branch: a tokenless `GET /blob/{handle}` is served
when the handle's row belongs to a public entity and the field is public. The
check uses the pseudo-op `std.$blob.get` with the entity, which already exists
for share links (`crates/ordo-host/src/share_links.rs:68`). Bytes are served
with the same cache headers as results (§3).

A public file's URL needs no token, so it is served under the same rules as
any file (`docs/howto-files.md`, "How a file is served"): the sandbox policy,
`nosniff`, and `attachment` as `application/octet-stream` unless its type is
on the default list of types shown inline.

---

## 2 · The public read path

**Lead:** the per-call checks a member's read pays exist to decide who may see
which rows. For a public op the compiler has already decided: everyone, every
public field. So those checks are not run. What remains are the checks that
guard the server, not the data.

### Skipped, and why each is safe to skip

| Skipped | Why it is safe |
|---|---|
| Per-call audit row to the security stream | Ruled 2026-10-03 (ask 10): public pulls are not logged. Counts live on the web layer as metrics (§2, counters). |
| Guard walk | A public op may read only public fields. A public field is readable by everyone, so a guard's answer is known in advance: yes. |
| Membership lookup | `$anonymous` has no members row and the op's plan never consults one. A public read op may not mention `$caller` (compile-time rule, §2 below), so there is nothing to look up. |
| `AccessEngine::check` | There are no pins and no role to compare. The one question, "is this op public", is a field on the spec. |
| Quota gate against a tenant | The request is in the deployment's space. Load is bounded by the cache and the rate limits instead (§3, §9). |

**The compile-time rule that makes this hold.** The field-scope manifest
(`op_scope`, `crates/ordo-plan/src/artifact.rs:216`, DL 9l) lists every field
of every entity an op reaches, flattened through composition, so a callee's
field is in the caller's scope. The compiler refuses a `public` op whose scope
contains a field that is not public. That covers:

- an output field that is not public;
- a join or ref hop into a non-public entity to read a field;
- a field read only in a condition. A condition over a secret field leaks it by
  bisection, which is the argument `aggregate_only` already makes
  (`crates/ordo-api/src/spec.rs:367`). If the manifest ever excludes condition
  fields, this check must widen to include them;
- `$caller` anywhere in a public read op. The result of a public read is the
  same for every visitor. That is what makes it cacheable, and it is checked,
  not hoped.

### Still checked at runtime, and why

| Check | Where | Why it stays |
|---|---|---|
| Method matches kind (GET for reads) | `gate`, `router.rs:621` | A write cannot be addressed as a read. |
| Op is public in the **active** artifact | `check_access` | Public is per program version. An op that was public in version 7 and is not in version 8 stops the moment 8 activates. |
| Parameters bind to the declared types | `bind::bind_params` | Visitor input is attacker input. Typed, bounded, refused loudly. |
| `$refine` | refused on the public path in v1 (`invalid_refinement`) | Each distinct refinement is a distinct cache key. Unbounded keys are a starvation surface (§10). A setting can open it later. |
| `$page` | allowed | Cursors are minted per `(space, op, principal)`. Every visitor shares `$anonymous`, which is safe here because every visitor sees the same rows. |
| Site label known and on | `check_access` | The one switch a deployment has for a site. |
| Per-address and per-site rate | read layer, §4 | Protects the database and the other tenants. |
| Cache lookup | read layer | The database is reached on a miss only. |

### Counters

The web layer counts, the stream does not. New series, with the existing
label cap (`crates/ordo-host/src/metrics.rs:94`):

- `ordo_public_requests_total{op,site,outcome}` with outcome `hit`, `miss`,
  `refused`, `limited`.
- `ordo_public_cache_entries` and `ordo_public_cache_bytes`.
- `ordo_public_streams` for open live streams.

A tokenless request to a non-public op is counted as `refused` and recorded to
the deployment stream as `Subject::Unverified`, once per address per window,
not once per request. The deployment stream, never a tenant's: the property
quoted at `crates/ordo-host/src/lib.rs:1567` stays true because the anonymous
principal has no relationship with any tenant.

---

## 3 · The cache and exact invalidation

**Lead:** a public result is stored under its op, its arguments and its
program version. It is dropped when any entity the op reads commits a change.
Ordo already knows that set and already sends that signal.

### The key

```
(program version, op name, canonical bound params, page token)
```

- **Program version** is the active artifact's version
  (`ordo_plan::artifact::program_version`, `crates/ordo-plan/src/artifact.rs:195`,
  stored as `Artifact.version`, `crates/ordo-exec/src/registry.rs:90`). The
  space is not in the key because it is always the deployment's space.
- **Canonical params**: the bound parameter map serialised with sorted keys.
  The same request spelled two ways is one entry.
- **The key leaves the site label out**, because the label does not change
  the answer. The label appears on the counters.

### The entry

The success envelope as bytes, its `ETag` (SHA-256 of the bytes), the list
of entities the op subscribes to, the time stored. Bounded by
`public.cache.bytes` with least-recently-used eviction.

### Where invalidation comes from

The write path already does the hard half. Inside the write transaction,
for every entity the write touched, `ordo-exec` sends
`tx.notify("ordo.invalidate", entity)` (`crates/ordo-exec/src/lib.rs:1796`;
the undo path at `crates/ordo-exec/src/undo.rs:2294`). It rides the
transaction, so it is delivered at commit and discarded on rollback.

`PgInvalidationBus` (`crates/ordo-host/src/invalidation.rs:213`) is the
LISTEN side. It holds one connection per database and an index from entity
name to the read ops that entity can change (`entity_index`,
`invalidation.rs:64`), built from each op's sources, its callees' sources and
every entity reached by a guard walk (`subscribed_entities`,
`invalidation.rs:83`, DL G16). It errs toward over-invalidation.

The cache subscribes to the same bus, as `?live=1` does
(`subscribe_in`, `router.rs:1348`). On an event for op X, every entry whose
op is X is dropped, all argument variants at once. There is no per-row
invalidation: the signal carries an entity name and nothing else, by design
(`invalidation.rs:27`), and the cache follows that.

**Nothing is learned from the signal.** The payload is an entity name the
op's manifest already lists. The cache refetches through the op itself, so
it holds only what the op would answer anyone.

**Guard entities over-invalidate here, harmlessly.** A public op has no guard
walk to subscribe, but `entity_index` adds the entities of guards on the
entities it reads. A membership write would then drop a public entry that did
not change. The cost is one refetch. A later refinement builds the public
index without the guard set; it is listed in §11 as optional.

### Deploy

On `ordo.deploy` (`DEPLOY_CHANNEL`, `crates/ordo-exec/src/registry.rs:88`,
notified inside `activate`'s transaction at `registry.rs:263`, heard by
`listen_for_changes`, `crates/ordo-host/src/deploy.rs:942`), the whole public
cache is dropped and the entity index is rebuilt from the new artifact. The
version is in the key, so an old entry could never be served anyway; dropping
frees the memory and keeps one rule. A deploy may also move rows
(`schema_apply::bring_forward`), which is the second reason not to keep
entries across one.

### Writes that bypass the executor

`ordo apply --db` and a manual SQL change send no notify. They are the
deployment owner's acts against the database and sit outside the platform's
promises. The read layer exposes `POST /public/_drop` (internal, token
required) for that case, and the CLI gets `ordo public drop [op]`.

### A lost listener

If the LISTEN connection drops, the cache cannot know what it missed. On
reconnect it drops everything (`PgInvalidationBus::unheard` already names the
databases it is not hearing, `invalidation.rs:513`). While disconnected it
serves with `max-age=0, s-maxage=0` so nothing downstream extends the window.

### CDN headers

Every public response carries:

```
Cache-Control: public, max-age=0, s-maxage=<public.cdn.s_maxage>
CDN-Cache-Control: max-age=<public.cdn.s_maxage>, stale-while-revalidate=<public.cdn.swr>
ETag: "<sha256 of the body>"
Cache-Tag: op:<name>, entity:<e1>, entity:<e2>, ...
Vary: Accept
```

- `max-age=0` keeps the browser honest; a shared cache may hold it for
  `s-maxage`.
- `Cache-Tag` (Cloudflare) and `Surrogate-Key` (Fastly) carry the op and the
  entities. One purge by tag drops every variant.
- `If-None-Match` answers `304` from the stored `ETag` with no body.

### Telling caches to drop erased content

Ruled: Ordo stops serving at once and tells caches; copies already taken are
out of reach. The mechanism:

1. Unpublishing is a write (`public` flag flipped, row deleted, tenant erased
   and its rows pruned from the index, §6). The write notifies
   `ordo.invalidate`. The cache drops the entry at once.
2. The read layer calls the purge hook with the tags it just dropped:
   `public.cdn.purge_url` and `public.cdn.purge_secret`, a POST per batch of
   tags, through `ordo-egress` so the destination is vetted. Unset means no
   CDN, and the hook is skipped.
3. A CDN without a purge hook is stale for at most `s-maxage`. That bound is
   the reason the default is short (§9, ask 2).

`std.space.delete` (`crates/ordo-host/src/exit_ops.rs`) is the erasure. It
prunes the index rows (§6), which is a write, which notifies. No new path.

### Multi-replica

Each node listens for itself. There is no local shortcut and no gossip: a
write on node A goes out through `pg_notify` and comes back to every node
through its own listener, including A (`invalidation.rs:19`). Two nodes
with caches of their own are consistent to within notification latency,
which is milliseconds inside one Postgres.

Nothing is shared between nodes in v1. A shared store (one key-value service
holding the entries) is a later increment; the key and entry shapes above
are what it would hold.

---

## 4 · The read layer

**Lead:** the same binary, available out of the box. Ruled 2026-10-03 (ask
5): *"it being there should not be a separate mode unless there would be
meaningfully extra overhead. It should just be available to use out of the
box no extra configuration steps."* Every node serves public requests from
its cache, with no flag and no setup. A node can still be started without a
request pool (`ordo serve --public-read`) when a deployment wants a tier of
its own, but nothing requires it. A visitor never costs a database
connection on a cache hit.

### Why the same binary

The read layer needs the compiled artifact (which ops are public, their
parameters, their entity sets), the bus, the cache module, the CORS layer and
the metrics. All of that is `ordo-api` and `ordo-host` code. A second service
would carry a second copy of the registry loader, and the one that only runs
in production is the one that rots (the argument at `invalidation.rs:24`).

A deployment with one node runs the cache inside its API node, from the same
module, and needs no read layer. The read layer is what a deployment adds
when public load is the biggest load.

### What a read node holds

| Held | From | Refreshed |
|---|---|---|
| The active artifact: specs, public flags, entity index | `$artifacts` and `$activations` at boot | on `ordo.deploy` |
| The result cache | misses, §3 | dropped by `ordo.invalidate` and deploy |
| Site labels and their on/off state | the settings store (24a) | on its notify |
| Rate limit windows per address and per site | memory | rolls with time |
| Open live streams | visitors | §4, streams |
| One LISTEN connection per database that holds public entities | `PgInvalidationBus` | reconnect on loss |

It holds **no request pool**, no token key, no credential store and no
tenant database connection. A compromised read node yields public data and
nothing else.

### A miss

1. The read node looks up the key. Miss.
2. If another request for the same key is already upstream, this one waits
   for that answer. One fetch per key, however many visitors arrive at once.
   This is the single-flight rule, and it is what stops a cache stampede
   after an invalidation on a popular op.
3. The fetch is an ordinary `GET /op/{name}` to an API node, with the
   `site` parameter and no token. The API node runs §2 and answers. The read
   node stores the entry with the entities the API node lists in a response
   header, `X-Ordo-Entities`, which is the op's subscribed set.
4. The answer goes to every waiter.

The API node is the only thing that talks to the database. Its own in-process
cache answers a read node's miss when it has the entry, so two read nodes
missing the same key cost the database one query.

### How it learns of invalidations

By LISTEN, the same path as an API node. A read node outside the database's
network uses the relay instead: `GET /public/_invalidations?live=1` on an API
node, an internal SSE stream of `(op)` events with the same semantics as
`?live=1`. Both end in the same `InvalidationBus` on the read node.

### Live public pages share one stream

Today each `?live=1` subscriber holds one bus receiver and one executor read
(`live_inner`, `router.rs:1294`). N visitors on one public page would be N
reads per invalidation.

On the read layer, a live public request joins a **channel per cache key**:

1. The first visitor on a key creates the channel. The channel subscribes to
   the bus for the op once and fetches the result once.
2. Every visitor on the key receives the same frames. Fan-out is one buffer
   written to N sockets.
3. On an invalidation the channel refetches once (single-flight, §4) and
   sends the fresh envelope to every visitor as the event. Today's protocol
   sends an empty `invalidate` and the client refetches; a public result is
   the same for everyone, so sending it saves N round trips (ask 9).
4. The last visitor leaving closes the channel after `public.stream.linger`.

Heartbeat and lag behave as today (`HEARTBEAT`, `router.rs:1343`). A lagged
visitor gets the next frame and nothing is lost that a refetch would not
recover. `public.stream.max_per_node` bounds open sockets; past it, a new
stream is refused with `429` and the page falls back to polling.

---

## 5 · Public writes

**Lead:** a contact form or a waitlist is a public op that writes into a
private entity. It runs the ordinary write pipeline, checked and logged
(ruled). What is added in front is an hourly cap per op (built as ruled in ask 25),
and a human check.

### The pipeline

`POST /op/{public write}` with no token takes §1's branch, then the ordinary
stages: envelope split, bind, idempotency, execute, command log. Nothing is
skipped. The write runs in the deployment's space as `$anonymous`.

**Write-only, enforced by the compiler.** The op's output is the id or
nothing. A public write that returned fields of the row it wrote would be a
public read in disguise. The compiler refuses output fields that are not
public, which is §2's rule applied to the write's output.

**Attribution in the command log.** The group's actor is `$anonymous`, with
the site label in the command's metadata. The caller's address is **not**
written to the chain. The chain is per-space, append-only and exported with
the space; a visitor's address in it is a behavioural log nobody asked for,
retained forever. The address lives in the rate limiter's window only.

**Idempotency.** `ReplayKey` is `(space, principal, op, key)` with a payload
fingerprint (`crates/ordo-api/src/idempotency.rs`). Every visitor is
`$anonymous`, so two visitors who send the same `Idempotency-Key` share an
entry. The fingerprint makes a different payload a `409 idempotency_mismatch`
and never the other visitor's response; an identical payload under an
identical key is one submission replayed, which is what the key means. The
explainer's concern (`access-model-explained.html` §3, "shared namespace")
applies to reads of private rows, which a public write does not return.

### Grants for forms and uploads (ask 17)

The owner widened the ruling: the deployment may hold a grant, a form or an
upload, that lets a public write land in a tenant's space (an enquiry into a
vendor's inbox). Sketch:

- The tenant's owner grants the deployment's space a capability over one
  write op, with pins, through the ordinary consent page. It is recorded in
  the grant registry like any grant (`GrantRegistry::record`,
  `crates/ordo-identity/src/grants.rs:130`).
- The public write op in the deployment's space names the grant. At run time
  the executor performs the tenant-side write as the deployment's service
  principal under the grant's pins, in the tenant's chain, with
  `submitted_by: $anonymous` and the site label in the command metadata.
- Revoking the grant stops the form. A revoked grant is one row.

Uploads go through `PUT /blob/{entity}/{field}/{id}` with the same branch in
`blob_gate`. `public.upload.max_bytes` bounds the body. Whether a public
upload is accepted at all is the app developer's declaration, off unless
declared.

### Rate limits

Two windows, both settings (§9), both checked **before** the human check so a
flood costs no verification calls:

| Window | Key | Default | Where |
|---|---|---|---|
| per address | the caller's address, from `Peer` (`crates/ordo-host/src/auth/signup.rs:28`) | unlimited (ruled, ask 4) | read layer or API node, whichever is first |
| per tenant | the space the write lands in | unlimited | API node, from the quota gate |

**The address behind a proxy.** `Peer` is the socket's peer, and its own
comment says a trusted-proxy header is not built (`signup.rs:26`). A read
layer sits behind a load balancer or a CDN almost always, so every visitor
would share one address and one window. `public.trusted_proxies` lists the
proxy addresses whose `X-Forwarded-For` is believed; from any other peer the
header is ignored. The share link and recovery windows gain the same input.

The per-address window follows the shape `share_links::Misses` already uses
(`crates/ordo-host/src/share_links.rs:363`): a deque of timestamps per
address, pruned on read. It becomes one `AddressWindow` type shared by share
links, recovery codes (`recovery_codes.rs:40`) and the public path.

**Unlimited by default** (ask 4): *"this logic can be complex and things
like turnstile can stop it. There could be valid reasons for many writes."*
The window exists as a setting for the app developer or tenant to turn on.

Counters are per node in v1. A limit of 10 a minute set on 3 nodes admits up
to 30 a minute from one address in the worst case. A shared window through
`PgSync` (`crates/ordo-host/src/pgsync.rs`) is on the post-deploy roadmap
(ask 12; board `shared-rate-windows`, checklist 18ae).

A limited request answers `429 quota_exceeded`, the code `POST /auth/link`
already uses for an address (`crates/ordo-host/src/auth/link.rs:40`).

### The human check

Ruled: rate limits **and** a human check. A public write op declares that it
requires one (the spelling is the syntax plan's). The request carries the
proof in `X-Ordo-Human`. The door verifies it before executing:

| Provider | Verification | Needs |
|---|---|---|
| `pow` (built in) | the proof solves a challenge the read layer issued at `GET /public/_challenge`, at `public.human.pow_bits` difficulty, within `public.human.challenge_secs` | nothing outside Ordo |
| `turnstile`, `hcaptcha`, `recaptcha` | a POST to the provider's verify URL with `public.human.secret`, through `ordo-egress` | an account with the provider |
| `off` | none | a developer who has decided the rate limit is enough |

Failure answers `403 human_check_failed`. The default provider is ask 3. A
public write that requires the check and gets no header is refused the same
way.

Because the check runs on `POST`, the preflight question of §8 applies: the
header makes the request non-simple and the browser preflights it. The CORS
layer must list `X-Ordo-Human` in `ALLOW_HEADERS` (`crates/ordo-api/src/cors.rs:62`).

---

## 6 · The derived public index

**Lead:** posts stay in their authors' spaces. The public reaches them through
an index in the deployment's space that is rebuilt from what each tenant
consents to expose, never authoritative, and pruned on erasure. Sketch only.

### Shape

One entity in the deployment's space, declared by the app developer, holding
a **projection**: author space, source entity, source id, the public fields
copied, `published_at`, `withdrawn_at`. Its rows are written only by the
index builder. Public ops read it like any public entity, so §2 and §3 apply
unchanged: a public feed op over the index is cached and invalidated by the
index entity's own `ordo.invalidate`.

### Feeding it

- A tenant consents by a setting the app developer exposes (24a), off unless
  set. Consent is the whole of the disclosure decision.
- The source is a **feed** from the tenant's space: the tenant's public
  projection op, consumed as a sync (`GET /op/{name}?live=1&sync=1`,
  `crates/ordo-api/src/sync.rs`). A sync already sends `load` then `change`
  frames with `upserts` and `deletes` keyed by the anchor's id, and already
  invalidates on guard changes. The index builder is a worker that holds one
  such sync per consenting tenant and writes the frames into the index.
- Because the copy lands in the deployment's space, every public read is
  local and joinable, and the routing inversion of 2026-09-12 (a window is a
  second database under routing) is avoided.

### Pruning

- A `delete` frame removes the row.
- Withdrawn consent stops the sync and removes every row from that space.
- `std.space.delete` of a tenant removes every row from that space before
  the erasure completes. The removal is a write, so it notifies, so the
  caches drop, so the purge hook fires (§3).

### Rebuilding

The index is a projection. `ordo public reindex` drops it and replays every
consenting tenant's sync from a fresh load. Correctness never depends on the
index having been kept; it is a cache with rows.

### What it needs from feeds

1. A server-side consumer of a sync stream, running as a worker in the
   deployment with a service credential for each consenting tenant's space.
   Today's consumer is a device.
2. The projection op in the tenant's space must be `public` so the compiler
   proves it exposes only public fields. Its consent-gated exposure to the
   deployment is the feed; its public marking is what makes the index's rows
   safe to serve.
3. A tombstone for "consent withdrawn" distinct from "row deleted", so the
   builder can remove a whole space's rows in one act.
4. Search is a Postgres full-text index over the projection in v1. An
   external search service is a later increment and reads the same rows.

---

## 7 · API keys: a key under a deployment grant

**Rewritten 2026-12-27** against today's code, on the owner's direction of
that day: *"API Key should be an extension of a deployment grant, and should
function as the deployment - similar to a peer."* and *"whatever the work,
there should be a huge overlap with what we already have. If we're
following solid, this should be a very clean addition."* The mechanics of
the 2026-10-03 design (a `$apikey` table, a capability grant per key, a
door branch before `verify`) are withdrawn. Its 2 kinds of key inside a
tenant, personal and service, stay (ruled 2026-10-03, confirmed
2026-12-27). What went and why is under "What changed from the 2026-10-03
design". Increment K1 is built and merged (PR 251): the key record and the
ops to issue, list and revoke. K2 is built (PR 259): the door admits a key. K3
is built (PR 265): a tenant lets a key in. The
owner's answers of that day are under "Decisions".

**Lead:** a key is a credential the granter issues under one
`grant <name> as itself` block. A caller with a key stands where a grantee
deployment stands. The door checks it with the peer door's checks, and the
grant decides what it may read and write.

### One model (ruled 2026-12-27)

- **The grant block defines a type of key.** It is the largest scope any
  key of that type can have. The owner: *"You define the type of key and
  then it exists to distribute, and generate with limited scopes as needed.
  The ordo defines the max size of that scope."*
- **A key is runtime data.** It picks 1 type and narrows it: ops by the
  grant block's own pattern syntax, read only, 1 tenant, an expiry,
  metadata. It never widens.
- **The same block defines both** a deployment owner's key and a key made
  inside a tenant.
- **2 facts describe a key:** what its type may do (the grant block), and
  who it acts as (its subject).

| Key | Made by | Acts as | Reaches |
|---|---|---|---|
| A deployment owner's key | the deployment owner | the external service itself, `grantee:<name>` | its type, narrowed, in the deployment's own space and each tenant that lets it in |
| A tenant's personal key | a member of the tenant | the person who made it | its type, narrowed, and no more than that person can reach. It stops when they leave |
| A tenant's service key | a member of the tenant | a service account of that tenant | its type, narrowed, and no more than the service account's role and overrides allow |

The first row is K1 to K6 and K9. The other 2 rows are "Keys inside a
tenant" below, K7, K10 and K11.

**The use case designed for first:** a non-Ordo app that the app developer
also runs (a script, a backend, another product of the same company) reads
and writes an Ordo app's data through the door with a key, never through
the database (owner, 2026-10-01: *"Direct DB access is discouraged."*).

### What exists, and what a key reuses

| What a peer has today | Where | A key |
|---|---|---|
| The grant: op lines, patterns, `!`, expanded at apply, stored per version, shown in the plan | `crates/ordo-peer/src/grantee_grants.rs` (`expand`, `store`, `stored`, `$granteegrant`) | reuses, unchanged. The grant is the key's whole reach |
| The header `as itself`: calls with no person | `ordo-syntax`, `grantee_grants::Expanded::as_itself` | reuses, unchanged. A key is issued only under such a grant |
| The decision on every call, pure and in memory | `PeerDoor::decide` in `crates/ordo-host/src/peer_door.rs`; `PeerDecision::AsItself`, `LetIn`, `Refused` | reuses, unchanged |
| The door's branch, the record of each call, the principal `grantee:<id>` | `IdentityAccess::check_peer`, `peer_decision` in `crates/ordo-host/src/access.rs`; `peer_door::agent` | reuses, unchanged |
| Refusals by name through one edge | `AccessChecker::peer_refused` in `crates/ordo-api/src/spec.rs` | reuses, unchanged |
| The remembered admission per token, bounded | `PeerDoor::remember`, `remembered`, `ORDO_PEER_DOOR_MAX_TOKENS` | not used. A key is proved in memory on every call: a remembered admission would outlive a revocation |
| A tenant's list of who it let in, its op, its record, its in-memory copy | `crates/ordo-peer/src/space_grantees.rs` (`$spacegrantees`, `std.space.setGrantee`, `std.space.grantees`, `LetIn`) | reuses, unchanged (one wart, seam 3) |
| The console's Grantees screen for a tenant | `clients/ordo-console-web/src/screens/Grantees.tsx`, `grantees.ts` | reuses, unchanged |
| The grantee's own view of its grant | `std.peer.grant` (`crates/ordo-host/src/peer_ops.rs`) | reuses: a script may ask what it may call |
| The CDK form | `grant(name, lines, { asItself: true })` in `clients/ordo-cdk/src/core/build.ts` | reuses, unchanged |
| A secret of 256 random bits, only its SHA-256 stored, answered once | `crates/ordo-host/src/share_links.rs` | reuses the minting and hashing |
| Ops that ask a reauth by default, which a setting takes off | `crates/ordo-signin/src/security_level.rs` (`Situation`), `ORDO_STEP_UP_EXEMPT_OPS` | its own situation, `api-keys`: asked at `standard` and `high`. Not in `NEVER_EXEMPT` (owner, 2026-12-27) |
| Quotas and usage per space | `crates/ordo-host/src/quotas.rs` (`PgQuotas`), `crates/ordo-pool/src/usage.rs` | a key's calls count in the space they run in, as a peer's do |

What is new: the key record and its 4 ops, a second way for the token gate
to learn who is calling, a CLI command, a console screen, and a per-key
quota row. Each increment's reuse and additions are in §11.

### What differs from a grantee deployment

From the code. "Fits" means the peer path needs no change.

| A grantee deployment | A non-Ordo app with a key | The peer path today |
|---|---|---|
| Registered at the identity service, which signs for who it is (`crates/ordo-identity-service/src/exchange.rs`, `client_credentials`) | Not registered anywhere. The granter made the key, so the granter knows who holds it | **Does not fit. Seam 1** |
| Proves itself with an Ed25519 key derived from its master key (`peer_token::grantee_key`) | Has no master key. It holds a secret the granter showed once | **Seam 1** |
| The granter's door needs a sign-in connection to the identity service, or it takes no peer calls (`PeerSettings::from_vars`) | Must work in a deployment with no identity service | **Seam 1** |
| Tied to its grant by a setting, `ORDO_GRANTEE_<NAME>_CLIENT`, one per grant (`grantee_grants::tied_client`) | Tied to its grant by the key's own row. Many keys per grant | **Does not fit. Seam 2** |
| Calls from one of its own spaces, the token's `from` | Has no spaces | **Fits with a wart. Seam 3** |
| Has a door of its own | Has none | Fits. A granter never calls a grantee back, and keeps nothing about its grantees (owner, 2026-11-30) |
| Has a program with a `peer` block, checked at its apply | Has no program and no apply | Fits. That check runs in the grantee. The granter's plan already names what a change stops granting |
| Has a release the granter's answer is compared with (`std.peer.grant`, `ordo release-check`) | Has none | Fits. The comparison is the grantee's |
| May call for a signed-in person (token exchange) | Has no people. Always as itself | Fits. `decide` already refuses the 2 person-only platform ops for a call as itself, by name |
| Can be part of a call chain, and a loop is refused | A chain of 1 | Fits |

### The 3 seams, said plainly

Seams 1 and 2 are built (K2). Seam 3 stays.

Each is a change to an existing function, not an addition behind an
interface that exists. Each is small. Together they make a key and a
grantee deployment 2 implementations of one thing: **a proof of who is
calling**.

1. **Seam 1: one proof is built into the token gate.** `PeerDoor::admit`
   verifies an identity service token and nothing else, and refuses
   everything when `PeerSettings` is missing. The change: `admit` asks a
   proof for the caller and gets back what it already keeps
   (`Admission::Caller` with `PeerClaims`: the grantee id, as itself, the
   calling space, an end, an id for the record). 2 proofs: the identity
   service token (today's code, moved, not rewritten) and the key (a hash
   lookup in memory). Everything after the proof stays as it is. The 2
   places in `access.rs` that ask `peer_token::is_peer_shape` ask a
   predicate that also knows a key. Size **S**.
2. **Seam 2: the tie from a grant to its caller is a setting only.**
   `PeerDoor::grants_of` matches a grant when `ORDO_GRANTEE_<NAME>_CLIENT`
   equals the caller. The change: the proof says which grant its caller is
   tied to. For a deployment that is still the setting. For a key it is the
   `grant` column of its row. One closure in `grants_of`. Size **S**.
3. **Seam 3: a tenant lets in a calling space, and a key has none.**
   `$spacegrantees` is keyed by `(space, grantee, from)`, and
   `std.space.setGrantee` checks `$grantee` as a handle and `$from` as a
   space id. No change is needed if a key's name is a handle and its
   `from` is one fixed reserved value, `key`. The wart: a column named for
   a calling space then holds a constant for every key. The clean fix lets
   `from` be absent for a caller with no spaces: the table's key,
   `LetIn::admits`, the op's check and the Grantees screen change. Size
   **M**. The plan takes the wart and names the fix as increment K8,
   optional.

One more rule keeps the 2 kinds of caller apart: a key's name begins
`key-`, and a setting `ORDO_GRANTEE_<NAME>_CLIENT` that begins `key-` is
refused in the plan and at boot, naming the handle and the fix. A token from
such a deployment is refused by name too, whatever the settings say. Without
this a deployment registered under a key's name would share that key's rows in
a tenant's list. A deployment that was registered under such a handle before
keys existed registers under another one, and the setting then names that.

### What a key is

A row at the granter, in `$grantkeys`, in the control database:

| Column | Holds |
|---|---|
| `key_id` | primary key, visible, 16 characters |
| `credential` | which kind of proof the row holds: `secret-sha256` or `ed25519`. K1 issues the first only; the second is room for a signed key |
| `material` | the SHA-256 of the secret, or the Ed25519 public key. Unique |
| `name` | the caller's id, a handle beginning `key-`. Recorded as `grantee:<name>` |
| `grant` | the name of the `grant` block it is under |
| `label` | what its issuer called it |
| `tenant` | the one tenant it reaches, or none for no such limit |
| `read_only` | whether it reaches only the grant's reads |
| `ops` | the ops of the grant it reaches, or none for all of them. A list of grant block lines: exact names, `/regex/`, `*` and `!` (K1a) |
| `metadata` | a JSON object the app keeps. Ordo never reads it |
| `created_by`, `created_at` | who issued it and when |
| `expires_at` | its end, or none |
| `revoked_at`, `revoked_by` | its revocation |
| `rotated_from`, `retire_at` | rotation, below. Not built: they come with K5 |
| `last_used_day` | one date, never a time, so the table is no usage log. Not built: it comes with a later increment |
| `space` | the tenant a key was made in, or none for a deployment owner's key. Not built: K7 |
| `subject` | who the key acts as: none for the external service itself, a person's member id for a personal key, a service account's member id for a service key. Not built: K7 |

**Narrowed when made, never widened** (owner, 2026-12-27). The grant
defines a type of key. A key under it may be given less: `tenant`,
`read_only`, `ops` and an end. An op outside the grant is refused at issue,
by name. The owner on the op narrowing: *"Make sure the same wildcard/regex
syntax we had for the peer grant definitions."* So `ops` takes the grant
block's patterns and `!` lines (`GrantPattern`,
`crates/ordo-syntax/src/decl.rs:100`; `Matcher`,
`crates/ordo-schema/src/grant_reach.rs:15`), matched within the type. The narrowing is stored with the key, and nothing changes it later.
K2 applies it at the door, against the grant as it stands at the call.

**A name stays with its grant.** A live key's name is refused to a second
key. Once that key has ended, the name is free again under the same grant
only. A tenant that let `key-billing` in chose that grant's ops, so the name
must not move to another grant.

- **Bound to** one grant by name, one caller name, and an optional end. A
  deployment owner's key is bound to no person. Which tenants it reaches is
  each tenant's own list, as for a peer. A key made inside a tenant is
  bound to that tenant and to its subject ("Keys inside a tenant").
- **Its form** is `ordo-key-v1:<key id>:<secret>`, after the machine key's
  `ordo-mk-v1:` (`crates/ordo-identity-service/src/machine.rs`). The id is
  visible, so a leaked key is named in a revocation and a record without
  its secret.
- **Never in the definition.** The file names the grant. A key, its name
  and who has it are runtime data (owner, 2026-11-30).

### Made, listed, rotated, revoked

4 platform ops in the deployment's own space, for a deployment owner. Each
write asks a reauth by default. A documented setting turns it off:
`ORDO_STEP_UP_EXEMPT_OPS` names the ops, and `ORDO_SECURITY_LEVEL=low` does
it for all (owner, 2026-12-27: *"On by default, can be toggled off -
document it."*). All but `rotateKey` are built. The ops a tenant's member
calls are under "Keys inside a tenant".

| Op | Does |
|---|---|
| `std.deployment.issueKey($grant, $name, $label?, $tenant?, $readOnly?, $ops?, $expires?, $metadata?)` | checks the grant is in the serving version and marked `as itself`, and the narrowing is within it. `$ops` is grant block lines, one per line or separated by commas, held to `ORDO_GRANT_KEY_OPS_MAX_LINES` and `ORDO_GRANT_KEY_OPS_MAX_BYTES`. `$expires` is a duration like `30d`, or `0` for no end. Answers the key **once**, so it refuses an `Idempotency-Key` header: the header would keep a copy of the answer |
| `std.deployment.keys` | every key: id, name, grant, label, kind of proof, narrowing, metadata, who, when, end, state. Never a secret or a hash |
| `std.deployment.rotateKey($key)` | a new id and secret with the same name and grant. The old key ends after the overlap setting. Answers the new key once |
| `std.deployment.revokeKey($key)` | ends it now. Idempotent |

- **CLI:** `ordo grant-keys issue <grant> --name key-billing`, `list`,
  `rotate <id>`, `revoke <id>`. The deployment owner makes a key from the
  CLI (owner, 2026-12-27: *"it should be possible that a deployment owner
  could generate a key via the cli as well."*). One new file in
  `crates/ordo-cli/src/deployment/`, through the CLI's one door client
  (`door.rs`). The secret is printed once. `ordo keys` is taken: it is the
  custody key ceremony (`crates/ordo-cli/src/keys.rs`).
- **Console:** a Keys screen under the deployment, beside Grantees. It
  lists, issues, rotates and revokes through the console server's one
  client to the door. The secret is shown once.
- **A tenant lets a deployment owner's key in** with the op it already
  has: `std.space.setGrantee("key-billing", "key", true)`, its owner only.
  The Grantees screen shows the row. Turning the row off ends the key's
  reach into that tenant. A key made inside a tenant needs no such row: its
  subject's seat is its admission. Built (K3). For a key's name the op takes
  `$from` `key` and no other: another would let nothing in, and is refused,
  naming the value to send. The row is on the key's name, so a later key of
  that name, which is always under the same grant, is let in too.

### At the door

1. The app sends `Authorization: Bearer ordo-key-v1:…` and `X-Ordo-Space`
   on every call (ruled 2026-10-03, `public-path-design` ask 7: the key is
   the bearer, resolved in memory). No exchange, no SDK.
2. **The token gate** (`PeerDoor::admit`, host layer) proves the caller.
   The key proof splits the id and secret, finds the id in the in-memory
   copy of the keys, and compares hashes in constant time. It answers
   the same `Admission::Caller` a client token gives: the name, as itself,
   `from` `key`, the key id for the record. A revoked or an expired key is
   refused by name; an unknown one gets the uniform denial.
3. **`PeerDoor::decide_call`** proves the key once and asks both questions
   of that one key. First its narrowing: the tenant, reads only, `ops`.
   Then the decision a grantee deployment gets: the op must be in a grant
   marked `as itself` that the caller is tied to; the deployment's own space
   is reached; a tenant only where its list has let `(name, key)` in. Whether
   an op reads is the tenant's version's to say, so it is asked only of a
   space that let the key in: the refusal would else show an outsider that a
   tenant is there, on another version.
4. **`IdentityAccess::peer_decision`**: an erased space gets the one
   not-let-in answer. An op that asks a reauth is refused to a key by
   default, naming the op, in the deployment's own space and in a tenant.
   That is the owner's rule for a tenant's key (2026-12-27), applied to a
   deployment owner's key too. `ORDO_GRANT_KEYS_PASS_REAUTH=on` lets it through. A
   grantee deployment's token is as it was: refused in a tenant, and not
   asked in the deployment's own space.
5. The op runs as `grantee:<name>`. The access engine is not asked, as for
   any call as itself: there is no person.

**Beside the ops.** `/download` is a person's own data, so it is refused to a
key and to a grantee deployment's token, and no setting opens it. Files
(`/blob`) and functions (`/fn`) are reached only as the grant names them. A
key opens no shared stream (`/live`). A live read of one op works, and ends
when the key is revoked. `std.peer.grant` answers a key what it may call, a
read-only key its reads alone; an op that asks a reauth is listed and still
refused. `std.peer.recordUse` is refused to a key.

**From a browser.** A request with an `Origin` or a `Sec-Fetch-Site` header
that carries a live key is refused, naming `ORDO_GRANT_KEYS_FROM_BROWSERS`.
The check is advisory: it finds a key shipped in a page by mistake, and a
program may send any header. The log says it once per
`ORDO_SECLOG_COLLAPSE_SECS`, with a count.

**No database read on the request path.** Each replica holds the keys
in memory, as `LetIn` holds a tenant's rows: read with the memberships
when `ordo.members` is announced and on the access refresh tick, and at
once on the replica that wrote. A revoked key stops on the next call there
and within the tick elsewhere. A read that began before a revocation is
older than it, and is read again, so it brings no key back. A tenant's list is
held the same way (K3): a row turned off stops the key at once on the replica
that wrote it, and within the tick elsewhere.

**When the keys cannot be read.** A failure that passes (a full pool, a
restart) is waited out for `ORDO_DOOR_STALE_GRACE_SECS`, the setting a
space's member list follows. Then no key is admitted: the caller is answered
`server_busy`, and the log names the setting. A failure that does not pass
has no grace. The grants a key is under, and the tenants' lists, follow the
same rule. So a key
revoked on another replica is served for one refresh period and the grace,
at the most.

**Ended keys stay in memory**, so whoever sends one is told it is revoked or
expired. Such a row is a few hundred bytes and its `ops` lines are not read.

This replaces the 2026-10-03 design's own
notify channel and its `apikey.refresh_secs`.

### What a deployment owner's key can never do

A key made inside a tenant differs on the second point only: it acts as its
subject, who has a members row ("Keys inside a tenant").

- Call an op its grant does not name. A pattern, `*` included, never opens
  a platform op (`grantee_grants`), so no `std.deployment.*` and no
  `std.space.*`.
- Act for a person, reach a person's own space as that person, or match a
  `$caller` guard as a member. It has no members row.
- Pass a reauth. An op that asks one is refused, naming the op and
  `ORDO_GRANT_KEYS_PASS_REAUTH`, which the deployment owner may turn on.
- Reach a tenant that has not let it in.
- Sign in, open a session, call any `/auth/*` route, or accept a share.
- Issue, rotate or revoke a key.
- Outlive its grant: a version that drops the grant ends every key under
  it, by name, until a version declares it again.

### A wide grant: the deployment's full reach as an opt-in

A deployment owner who wants a key to do everything the program can do
writes it, with no second mechanism:

```
grant ops_backend as itself {
  *
}
```

From how `expand` reads `*` today, that grant **includes** every op of the
program and every derived `std.<entity>.get` and `std.<entity>.list`, in
the deployment's own space, and in each tenant that lets the key in. It
**does not include** any platform op, any op that asks a reauth in a
tenant, any tenant that has not let the key in, or acting as a person. The
plan shows the expanded list and every op a later version adds to it.

The grant a tenant gives a deployment is, in the code, one row of
`$spacegrantees`: this tenant lets this caller in. It carries no op list;
the ops are the deployment's `grant` block. A key in a tenant's list is
that same row, so the 2 are one type already.

The deployment's own platform ops with nobody present are a different
credential, and it exists: a machine key at the identity service
(`machine.rs`, grants `deployment` and `import`). A key under a grant does
not replace it.

### A signed key or a pasted secret

A deployment owner's caller proves itself in 1 of 2 ways. Both end at the
same `PeerDoor::decide`.

| | A signed key | A pasted secret |
|---|---|---|
| The caller has | its own Ed25519 key. The private half never leaves it | a secret the granter showed once |
| Registered at | the identity service, by handle and public key | the granter, in `$grantkeys` |
| Sends | a short token it fetched with a signed statement | the secret, as the bearer |
| Tied to its grant by | `ORDO_GRANTEE_<NAME>_CLIENT` | the key's row |
| Needs an identity service | yes | no |
| State | **proven by test, no door change** (PR 251) | **built** (K1, K1a, K2) |

- **Proven** (PR 251): an external service (not an Ordo deployment)
  registers its own Ed25519 key at the identity service, gets a token as
  itself, and
  calls a granted op. The door did not change. The tests are
  `a_program_that_is_no_ordo_deployment_registers_its_own_key_and_gets_a_token_as_itself`
  (`crates/ordo-identity-service/tests/federation_exchange.rs:1687`) and
  `a_program_that_is_no_ordo_deployment_calls_a_granted_op_as_itself_and_no_other`
  (`crates/ordo-host/tests/peer_door.rs:820`).
- **What the tests found rough**, and increment K12 smooths:
  - Registration refuses an external service with no web address: *"a deployment
    needs at least 1 client origin"*
    (`crates/ordo-identity-service/src/deployments.rs:315`). The test
    passes `https://nightly-report.invalid`. The owner, 2026-12-27:
    *"We don't control how a service functions. Having a non public system
    calling ordo ops behind closed doors is valid."* So an external service
    that has no web address registers with none.
  - The signed statement must carry Ordo's own label,
    `typ: ordo-client-assertion+jwt`
    (`crates/ordo-identity/src/peer_token.rs:47`,
    `crates/ordo-identity-service/src/exchange.rs:300`). The label a JWT
    library writes by default, `JWT`, is refused. K12 accepts the standard
    label too.
  - The program appears in the list of deployments
    (`deployments::list`, `crates/ordo-identity-service/src/deployments.rs:468`).
    K12 lists it apart, as a program with a key.
  - No page says how. K12 adds the recipe.
- **The custody (KMS) work does not apply.** The program keeps its own
  private key. Ordo stores a public key only.
- **What the docs lead with** (owner, 2026-12-27: *"in terms of leading i
  guess the signed key but the easy one should also be there/highlighted
  and cli."*):
  1. The signed key leads.
  2. The pasted secret is shown prominently beside it, as the easy path.
  3. The CLI command that makes a key is on the same page.

### Keys inside a tenant (ruled 2026-12-27)

**No key made inside a tenant is built.** This is the design K7, K10 and
K11 build.

The rulings, each for the question it answered:

- Both kinds stay, personal and service, as ruled 2026-10-03: *"yes"*. The
  suggestion made earlier that day to drop them is withdrawn.
- A tenant's key is defined by the same grant block as any other key:
  *"i believe i answered yes above. Yes (double ask?)"*.
- Keys for a tenant: *"Tenant users should have the capacity if added, to
  create their own keys with their own scopes according to the app dev's
  decisions."*
- A service account is a member of a tenant that is not a person, with a
  role: *"yes but should be distinguishable as a SA. It interacts
  programatically obviously not via the UI so no reauth as you mentioned
  but similar to how a deployment can manage permissions for their users
  within the boundaries, the SA should be accountable to the same system."*
- Who may make keys, in order: *"paywall is just an example. There may be
  other reasons why a tenant owner may generate in some spaces, but an
  editor also can in others. I just can't think of them."*; *"like that
  really belongs to the tenant as to who can generate those right, like
  permissions within the boudnary belong at that level. If theyre setting
  up permissions for the roles within their boundary"*; *"I guess but
  ceiling is maybe not how I would look at it, more like the app dev
  decides what is exposed, and I suppose a paywall or some feature set
  could make it visible or not."*

#### The 2 kinds

| | Personal key | Service key |
|---|---|---|
| Acts as | the person who made it | a service account of the tenant |
| Reaches | its type, narrowed, and no more than its maker can reach | its type, narrowed, and no more than the service account's role and overrides allow |
| `$caller` | its maker's member id | the service account's member id |
| Stops when | its maker leaves or is suspended, it is revoked, or it ends | the service account is removed or suspended, it is revoked, or it ends |
| Recorded as | the person, with the key id as the agent | the service account, with the key id as the agent |

- A key made inside a tenant reaches that tenant only. Its row names the
  tenant in `space` and its subject in `subject`.
- It needs no row in `$spacegrantees`. Its subject's seat is its admission.
- Its type is a `grant <name> as itself` block, as for every key.

#### A service account

- A member of a tenant that is not a person. It has a role.
- **Marked as a service account** wherever members are listed or recorded:
  the members list, the profile's list of who reaches an op, the security
  record, the command log, the console's People screen.
- **Never asked for a reauth.** It calls from a program.
- **Governed by the same permission system as people:** the tenant's
  profile, its groups, and per-member overrides (`docs/glossary.md`,
  "profile / role / override"). Suspending it stops it on the next call.
- It signs in nowhere, holds no passkey and no session. A key is its only
  way in.

#### Who may make keys in a tenant

Making a key is an ordinary op. 2 layers decide who has it.

| Who | Decides | Through |
|---|---|---|
| The app developer | whether making a key is exposed to a tenant. It can differ by tenant. A paid plan or a feature set are examples. Also the default roles | exposure, found missing in code (finding a) and built in K7; `ORDO_ACCESS_TEMPLATE` for the default roles |
| The tenant | which of its roles and people have it, where it is exposed. The owner only, until the app developer or the tenant says otherwise | its own profile and per-member overrides, as for any op |

- No new syntax.
- No line on the grant block naming roles. That proposal is withdrawn.
- No separate per-tenant switch for keys. That proposal is withdrawn.

#### Found in code, 2026-12-27 (read only)

**a. Can an app developer expose or hide 1 op for 1 tenant today? No.**

- The app developer's default per op is `ORDO_ACCESS_TEMPLATE`. It is 1
  setting for the whole deployment, read once at boot
  (`crates/ordo-signin/src/access_template.rs:44`, `:124`). It has no
  tenant in it.
- A tenant's profile is the tenant's own. Its manager or owner sets it
  (`std.space.setOpAccess`, `setMemberAccess`,
  `crates/ordo-host/src/signin_ops/profile_ops.rs:11`). The app developer
  has no op that sets or closes 1 op in 1 tenant.
- `std.deployment.exposeTouch` exposes a reauth situation for every tenant
  at once. `$touchexposure` has no space column
  (`crates/ordo-host/src/tenant_touches.rs:264`, `:397`).
- The 4 ops the app developer may open or close are closed or opened for
  every tenant at once (`TEMPLATE_GOVERNED`,
  `crates/ordo-signin/src/session_policy.rs:59`; the refusal text at
  `profile_ops.rs:327`).
- A second gap: a tenant's profile cannot list a platform op. `listable`
  refuses every `std.space.*` op by name (`profile_ops.rs:334`), and the
  engine gives each platform op fixed roles
  (`platform_ops::default_roles`, `crates/ordo-host/src/engine.rs:833`,
  `crates/ordo-host/src/platform_ops/gates.rs:168`). So a tenant cannot
  today hand `std.space.issueKey` to its editors.
- **The smallest addition** has 2 parts, both in K7:
  1. **Exposure of 1 of Ordo's own tenant ops to 1 tenant.** 1 table in the control database
     beside `$touchexposure`: the op, the tenant or every tenant, on or
     off, who, when and why. 1 deployment owner's op writes it, 1 reads it.
     The door reads it at every rebuild, as it reads `DoorTouches`.
     Nothing is exposed by default. It lives in `ordo-host` (host), beside
     `tenant_touches.rs`, with its op names in `ordo-signin` (service).
  2. **A profile may list one of Ordo's own tenant ops when it is exposed
     to that tenant.** The key ops are the first. `listable` admits one
     when it is exposed to that tenant. The engine takes its roles from the tenant's profile. The
     manager's limit (`ProfileOps::limit`, `profile_ops.rs:355`) holds
     unchanged: a manager hands out only what a manager has.
- Part 1 serves any of Ordo's own tenant ops, not the key ops alone
  (ruled, "Decided for keys inside a tenant", 1).

**b. How does the access engine treat a member that is not a person? By
its membership only. It never reads the kind.**

- `PrincipalKind` has 6 values and none is a service account: `Human`,
  `Routine`, `Worker`, `Agent`, `Source`, `Client`
  (`crates/ordo-identity/src/principal.rs:93`). It is a fact about a
  principal in the directory. The only rule that reads it is the one that
  keeps a person's last way in (`crates/ordo-identity/src/directory.rs:1205`).
- `AccessEngine::check` decides from the principal id, its membership, the
  profile and the overrides (`crates/ordo-identity/src/access.rs:1159` to
  `:1275`). A member with a role is decided as any member is. This is what
  the ruling asks: the same system.
- `$caller` is the door's principal, bound by the router
  (`crates/ordo-api/src/router.rs:1393`). A rule such as `== $caller`
  matches a service account's own rows through its member id, as it does a
  person's.
- The members table marks a row `principal` or `group` in `kind`. The door
  skips only `group` rows as memberships
  (`crates/ordo-host/src/engine/members_sql.rs:26`,
  `crates/ordo-host/src/engine.rs:431`). About 30 queries mean "a person's
  seat" by `"kind" = 'principal'`: the member count
  (`crates/ordo-host/src/signin_ops/member_ops.rs:191`), the last owner
  (`:298`), release (`crates/ordo-host/src/tenant_ops/release_ops.rs:355`),
  account removal (`crates/ordo-host/src/account_removal.rs:205`),
  registrations (`crates/ordo-signin/src/registrations.rs:103`).
- The door already has the path for a caller that acts as a member with no
  session: `PeerDecision::OnBehalf` hands the engine `TokenClaims` with the
  member as principal and no reauth, and records the grantee as the agent
  (`crates/ordo-host/src/peer_door.rs:104`,
  `crates/ordo-host/src/access.rs:756` to `:790`).
- **What must change for a service account:**
  - A third value of `kind`, `service`. The door then loads it as a
    membership with no change, and every people-only query passes over it
    with no change.
  - Ops that add, list and remove one, calling the membership store
    (`ordo_write::membership`, `MemberOps`). Each is a command in the
    tenant's chain.
  - The members list, the profile's answer, the security record and the
    console show the mark.
  - `OnBehalf`'s field `person` is renamed for what it is: a member.
- **What must not change:**
  - `AccessEngine::check`, the profile, groups and overrides. One system
    governs people and service accounts.
  - The step-up gate (`access.rs:1279`). A caller with no reauth is
    refused an op that asks one, by default, and a setting lets a
    tenant's key through (ruled, "Decided for keys inside a tenant", 2).
  - The people-only rules: the last owner, the member count, release,
    account removal, sign-in. A service account never counts as a person.
  - `PrincipalKind` and the identity service's directory. A service
    account is the tenant's data at the granter, so a deployment with no
    identity service has them.

**c. Is a tenant letting a caller in the same as giving a service account
a seat? No. They are 2 different things.**

- A row of `$spacegrantees` says: this tenant lets this outside caller in.
  It holds `(space, grantee, from, on)` and no role
  (`crates/ordo-peer/src/space_grantees.rs:45`, `LetIn::admits`, `:112`).
- A caller let in runs as `grantee:<name>`. The access engine is not
  asked (`crates/ordo-host/src/access.rs:749` to `:755`). Its reach is the
  deployment's grant block, whole. The tenant's profile, groups and
  overrides do not apply, and it matches no `$caller` rule.
- A seat is a members row with a role. The engine decides every call.
- **Recommended: a service account gets a seat.** The ruling says it is
  *"accountable to the same system"* as people. Letting in cannot do that:
  it has no role and the engine never sees the call. Adding roles to
  `$spacegrantees` would build a second permission system beside the first.
- Letting in stays what it is, for callers from outside the tenant: a
  grantee deployment, and a deployment owner's key (K3). It is not
  designed for service accounts.

#### At the door, for a key made inside a tenant

1. The key proof (K2) finds the key. Its row has a `space` and a
   `subject`.
2. A call that names another space gets the one not-let-in answer.
3. `PeerDoor::decide` checks the op against the key's type and its
   narrowing, as for every key.
4. It answers `PeerDecision::OnBehalf` with the subject. The access engine
   decides as that member: role, groups, overrides, suspension. So the
   reach is what the type allows and the subject can do, both.
5. The op runs with `$caller` the subject's member id. The record names
   the member and the key.

No new decision code: steps 3 and 4 are the path a grantee deployment's
call for a person takes today.

#### The ops

| Op | Does |
|---|---|
| `std.space.issueKey($grant, $label, $for?, $readOnly?, $ops?, $expires?, $metadata?)` | makes a key in this tenant. With no `$for` it is personal and acts as the caller. `$for` names a service account. Answers the key once. Reauth by default; a documented setting turns it off |
| `std.space.keys` | the tenant's keys, each with its kind and its subject. Never a secret or a hash |
| `std.space.rotateKey($key)`, `std.space.revokeKey($key)` | as the deployment's ops. Reauth by default; a documented setting turns it off |
| `std.space.revokeKeys` | ends every key made in this tenant. The tenant's owner has it always, exposed or not. Reauth by default; a documented setting turns it off |
| `std.deployment.revokeKey($key)`, `std.deployment.revokeKeys($space)` | the app's side: 1 key of a tenant, or all of them. The first is built (K1) and takes any key id. The second is new. The app's backend calls them with nobody present |
| `std.space.addServiceAccount($name, $role)`, `serviceAccounts`, `removeServiceAccount($member)` | K11. A role is set and changed with the ops members already have |

All call the K1 store (`GrantKeys`), which the deployment's ops call. They
own no checks of their own (AGENTS.md rule 11).

#### What exists beside it

| Thing | Issued by | Bound to | State |
|---|---|---|---|
| Share link (`std.space.shareLink`, `crates/ordo-host/src/share_links.rs`) | a tenant's manager or owner | one tenant, read ops, rows through acl rows | built. Stays as it is |
| Console key (`crates/ordo-signin/src/console_keys.rs`) | a deployment owner | that owner, the deployment's own space | removed 2026-12-28: the owner reversed "console key stays", as the key depended on the deployment it managed |
| Machine key (`crates/ordo-identity-service/src/machine.rs`) | a deployment owner | the deployment's platform ops, `import` | built. At the identity service only |
| `ordo keys` (`crates/ordo-cli/src/keys.rs`) | a deployment owner | a space's encryption keys | built. Custody, not a caller's credential |
| Tenant database and bucket credentials (`crates/ordo-exec/src/creds.rs`) | a deployment owner | a tenant's own database or bucket | built. Ordo's credential to storage |
| `std.space.resetCredential`, `setTemporaryPassword` | a tenant's owner | a person's sign-in | built. A person's, not a program's |

A share link reads rows through a seat and acl rows under the access
engine. Moving it onto the grant model would drop its row-level reach, so
it is not proposed.

### Rate, quota and usage

- A key's calls count in the space they run in: the door's request and row
  counters (`ordo_metrics::UsageCounters`) and that space's quota
  (`PgQuotas`). Nothing new.
- **Per key, default unlimited** (ruled 2026-10-03, `public-data` ask 21).
  `$quotas` is keyed `(space, quantity)` today. It gains a `subject`
  column: `*` for the space, or a key's name. The gate takes the worse of
  the space's row and the key's row. This changes `PgQuotas`; it is
  increment K6 and nothing before it needs it.
- **Usage per key** is a counter `ordo_grant_key_requests_total{grant}`,
  by grant and never by key id, so guessing cannot make series, and
  `last_used_day` on the row.
- No rate window per key is planned. The quota is the limit. No
  per-caller rate window was found in the door to reuse.

### What is recorded

On the security event stream, through the recorder the peer door uses:

- `grant-key-issued`, `grant-key-rotated`, `grant-key-revoked` on the
  deployment's stream: the key id, name, grant, and who. Never the secret.
- Each allowed call: an `Authenticated` observation, subject
  `grantee:<name>`, with `TokenFacts` kind `peer-key`, the grant and the
  key id, as `peer-client` is recorded today.
- Each named refusal: the decision `GranteeNotGranted` or the reauth
  decision, with the same subject.
- An unknown id or a wrong secret: `Subject::Unverified`, decision
  `PeerTokenRefused`, one metric bucket, on the deployment's stream.
- `grantee-let-in` and `grantee-turned-off` for a tenant's row, unchanged.
- The command log names `grantee:<name>` as the actor of each write.

### Browsers and CORS

A key is a server-side credential. It belongs in a backend, a script or a
CI secret, never in a page. The door's CORS lists are for people's
sessions and say nothing about keys. How the door treats a call that
carries both a key and an `Origin` header is decision 7.

### Rotation and expiry

- `rotateKey` leaves both keys admitted until the old key's `retire_at`.
  The identity service does the same for a grantee key
  (`deployments::set_grantee_key`, `overlap_secs`).
- An expired key and a revoked key are refused from memory.

### Refusals

One uniform `access_denied` for an unknown id and a wrong secret: nobody
has proved anything. Every other refusal is to a caller who holds a real
key, is named, and says what to change. They leave through
`AccessChecker::peer_refused`.

| Class | When | Says |
|---|---|---|
| `access_denied` | unknown id, wrong secret, malformed | nothing more |
| `peer_refused` | revoked | key `<id>` was revoked on `<day>`. Fix: issue a new one (`ordo grant-keys issue <grant>`) |
| `peer_refused` | expired | key `<id>` ended on `<day>`. Fix: rotate it (`ordo grant-keys rotate <id>`) |
| `peer_refused` | the serving version has no such grant | no grant `<grant>` in the serving version. Fix: add `grant <grant> as itself { … }` and apply |
| `peer_refused` | op not granted | today's text: `grant <grant> as itself` does not grant it. Fix: add the line `<op>` and apply |
| `peer_refused` | tenant has not let it in | today's one answer (`not_let_in`), naming `std.space.setGrantee` |
| `access_denied` | op asks a reauth | API key `<name>`, op `<op>`: a key has no person to reauth. Fix: a signed-in person calls it, or `ORDO_GRANT_KEYS_PASS_REAUTH=on` |
| `access_denied` | sent from a browser | Fix: call from your server, or `ORDO_GRANT_KEYS_FROM_BROWSERS=on` |
| `server_busy` | the keys were not read for longer than the grace | the log names `ORDO_DOOR_STALE_GRACE_SECS` |
| `invalid_request`, at issue | grant not marked `as itself` | Fix: mark it `grant <grant> as itself` and apply |
| `invalid_request`, at issue | name does not begin `key-`, or is in use | names the rule |
| `invalid_request`, at issue | too many live keys under the grant | names `ORDO_GRANT_KEYS_MAX_PER_GRANT` and its value |

### Settings

The new numbers are in §9, each with its default, floor and cap. Each is
an `ordo_env::Number`, declared beside the code that reads it in
`crates/ordo-peer/src/grant_keys.rs` and listed in `NUMBERS`
(`crates/ordo-host/src/settings_declared.rs`), so a value out of range
refuses the boot by name.

### Tests

- **Built with K1**: `crates/ordo-host/tests/grant_keys.rs` runs the 3 ops
  through the door, and the unit tests are in
  `crates/ordo-peer/src/grant_keys.rs`.
- **Built with K2**: `crates/ordo-host/tests/peer_keys.rs` runs a key through
  the door, `/blob`, `/download`, `/fn` and `/live`.
- **Built with K3**: the same file, in a tenant: let in and taken out, on 2
  replicas; narrowed to it and to another space; read only in a tenant on
  another version; revoked, expired and guessed; the reauth rule and its
  setting.
- **Unit**, `ordo-peer`: the key form parses and refuses; the hash compare;
  issue, list, rotate with overlap, revoke, expiry; the in-memory copy
  after a reload; the name rule.
- **Door**, `crates/ordo-host/tests/peer_keys.rs`, on `peer_support`: a key
  calls a granted op in the own space and is refused another by name; the
  secret appears in the issue answer and nowhere else (the listing, the
  stream, the log); revoke refuses on the next call; rotate admits both
  during the overlap and 1 after; a tenant not let in gives the one
  answer; let in, the call runs; turned off, it stops; an op that asks a
  reauth is refused by name; a wrong secret and an unknown id give the
  same bytes; a deployment with no identity service admits a key; a
  grantee deployment's calls are unchanged (the existing peer suites).
- **Platform ops**: only a deployment owner issues; each write asks a
  reauth by default, and none once the setting names it; a grant without
  `as itself` is refused by name.
- **Inside a tenant** (K7, K10, K11): the tests are listed with each
  increment in §11.
- **E2E through an example**: `examples/notes-v3` already declares
  `grant note_viewer as itself`. The federation e2e stack
  (`examples/note-viewer/e2e`) gains a key under it and one small Node
  script with `fetch` and no Ordo package: it lists notes, adds one, reads
  it back, is refused an op the grant lacks, and is refused after a
  revoke. The new paths join `PEER_PATHS` in `scripts/ci-affected.mjs`.

### What changed from the 2026-10-03 design

Removed, because today's code or the 2026-12-27 direction contradicts it:

- A key as a capability grant with per-op pins, made by
  `AccessEngine::grant_for` and listed by `callersOf`. A key is a caller
  under a deployment grant.
- A members row for each key and a principal kind `key`. A key acts as its
  subject, who has the row. The 2 kinds themselves stay (decision 4).
- A branch in `IdentityAccess::check` before `verify` that builds
  `TokenClaims`. The peer branch is used.
- `$apikey`, `ordo-host/src/apikeys.rs`, a `pg_notify('ordo.apikeys')`
  channel and `apikey.refresh_secs`.
- `std.space.issueApiKey`, `revokeApiKey`, `rotateApiKey`,
  `setApiKeyQuota`. The tenant's ops are `std.space.issueKey`, `keys`,
  `rotateKey` and `revokeKey` on the K1 store (decision 5).
- File and line references into `share_links.rs`, `access.rs`, `lib.rs`
  and `quotas.rs` that the December host split moved.

Kept: the key is the bearer on every call, resolved in memory; 256 random
bits, SHA-256 stored, shown once; a visible id; quotas default unlimited;
rotation with an overlap; personal and service keys inside a tenant, and a
personal key reaching no more than its maker.

### Decisions

The owner answered on 2026-12-27. The words are in `docs/corpus-rulings.md`.

| # | Ruled |
|---|---|
| 1 | Narrow by default, a `*` grant as the opt-in: *"Yes"* |
| 2 | The granter holds and checks its own keys: *"Yes"* |
| 3 | A grant block defines a type of key, narrowed when made: *"ok that works. Make sure the same wildcard/regex syntax we had for the peer grant definitions."* The `apikey` block is not built |
| 4 | **Both kinds stay**, personal and service: *"yes"*. The recommendation below to drop them is withdrawn |
| 5 | Keys for a tenant: *"Tenant users should have the capacity if added, to create their own keys with their own scopes according to the app dev's decisions."* Who may make one is "Who may make keys in a tenant" above |
| 6 | 90 days by default, 0 for never: as recommended |
| 7 | A key sent from a browser is refused by default, with a setting to allow it: *"ok"* |
| 8 | **Reauth on issue, rotate and revoke: on by default, and a documented setting turns it off**: *"On by default, can be toggled off - document it."* The recommendation below, no setting, was rejected |

Ruled the same day, on questions put after this list:

- A tenant's key uses the same grant block as any other key.
- A service account is a member of a tenant that is not a person, with a
  role, marked as a service account.
- Making a key in a tenant is an ordinary op. The app developer exposes it;
  the tenant's profile assigns it.
- The 5 choices the plan found: "Decided for keys inside a tenant" below.
- The signed key path is smoothed (K12), with no web address required.
- The docs lead with the signed key, show the pasted secret prominently,
  and the deployment owner can make a key from the CLI.
- The console key stays. (Reversed: removed 2026-12-28.)

### Decided for keys inside a tenant (ruled 2026-12-27)

The plan put 5 choices to the owner. All 5 are ruled. Nothing is open.

1. **Exposure is general.** The app developer can expose any of Ordo's own
   tenant ops to 1 tenant's profile. It is built as one exposure, and not
   for key ops alone: *"Yes"*.
   - The key ops are its first use, in K7.
   - K7 wires the key ops into a profile. Another of Ordo's own tenant ops
     is wired when it is first exposed, with the same 2 changes.
   - The ruling was not asked about the ops kept to a tenant's owner
     (`platform_ops::owner_only`: deleting, export, custody). They stay as
     they are until that is asked.
2. **A tenant's key that calls an op asking for a reauth is refused by
   default**, naming the op, with a setting to let it through: *"ok"*.
   - The refusal names the op and the setting.
   - Proposed setting: `ORDO_TENANT_KEYS_PASS_REAUTH`, off by default. K2
     built `ORDO_GRANT_KEYS_PASS_REAUTH` for a deployment owner's key. K10
     decides whether a tenant's key takes that one or its own.
   - This holds for a personal key and a service key. A service account is
     never asked.
3. **Default roles when key making is first exposed:** *"Whatever the dev
   decides are the defaults - if not defined through whatever means, just
   the owner should be the default."*
   - The app developer's default is an entry in `ORDO_ACCESS_TEMPLATE`,
     the means that exists.
   - With no entry, the tenant's owner only.
   - The tenant then changes it in its own profile.
4. **Keys already made keep working when exposure is withdrawn:** *"yes,
   but a revocation mechanism needs to be added."*
   - Hiding the op stops new keys. It ends none.
   - K7 carries revoking a tenant's keys, 1 key and all of them.
   - The tenant's owner can call it. So can the app: the deployment owner,
     or the app's own backend with nobody present.
   - The tenant's owner reaches it whether or not key making is exposed.
   - K1 has revoke for a deployment owner's key only.
5. **A service account as owner:** *"not by default"*. A setting allows it.
   - By default a service account is a manager at most, and the refusal
     names the setting.
   - Proposed setting: `ORDO_SERVICE_ACCOUNT_OWNER`, off by default.
   - The last-owner rule counts people only, with the setting on too
     (finding b).

The questions as they were put, with the recommendations of that
morning. Where a ruling differs, the table above holds:

1. Should a key be narrow by default, doing only what its grant names,
   with a grant that names everything (`*`) as the opt-in, or should every
   key always act with the deployment's full authority?
   **Recommend: narrow by default, wide by opt-in.** A script that needs 2
   ops then holds 2 ops, and the wide grant costs the deployment owner 1
   line.
2. Should the granter itself hold and check the keys it issues, or should
   a non-Ordo app register at the identity service and fetch a client
   token as a grantee deployment does?
   **Recommend: the granter holds them.** A deployment with no identity
   service can then issue keys, and a script sends 1 header and signs
   nothing.
3. Should the `grant <name> as itself` block be the only declaration a key
   needs, withdrawing the `apikey` block ruled on 2026-10-04
   (`syntax-additions` ask 8)?
   **Recommend: yes, withdraw `apikey`.** The grant block already names
   the ops a key may ever reach, so a second block would say the same
   thing twice.
4. Should the personal and service key kinds ruled on 2026-10-03
   (`public-path-design` ask 6) be dropped, so that a key always calls as
   itself?
   **Recommend: yes, drop both.** Acting for a person is the consent
   ceremony that is built, and a key that borrows a person's reach is not
   similar to a peer.
5. Should a tenant's owner be able to issue keys for the tenant's own
   space (ruled yes on 2026-10-04, `syntax-additions` ask 9), as the same
   key type under the deployment's grant, built after the deployment
   owner's keys?
   **Recommend: yes, as increment K7.** Letting a deployment's key in is
   built and covers the first use case, and the tenant's own key is then 1
   column and 4 thin ops on the same store.
6. Should a key issued with no end date last 90 days by default, with 0
   meaning it never ends, or never end by default?
   **Recommend: 90 days, 0 for never.** A forgotten key then stops on its
   own, and the looser value is 1 setting.
7. Should a call that carries a key and a browser's `Origin` header be
   refused by default, with a setting that allows it?
   **Recommend: refuse by default, `ORDO_GRANT_KEYS_FROM_BROWSERS=on` to
   allow.** A key in a page is readable by every visitor, and the refusal
   names the setting.
8. Should issuing, rotating and revoking a key each ask a reauth that no
   setting can exempt, as adding a console key does?
   **Recommend: yes.** Issuing a key hands out standing access, and the
   console key ops set the precedent.

---

## 8 · Per-tenant CORS origins

**Lead:** one deployment-wide list becomes three layered lists. The preflight
answers the union, the actual response answers the one list that matches
the request's space. Public reads carry no credential and answer `*`.

### Today

`ORDO_CORS_ORIGINS` is parsed at boot (`RuntimeConfig::cors_from_env`,
`crates/ordo-host/src/runtime.rs:574`; `CorsPolicy::parse`,
`crates/ordo-api/src/cors.rs:81`). `apply` wraps the finished router
(`cors.rs:141`), so the preflight is answered **before routing** and before
the space is known. `*` is refused because every call carries a bearer
(`cors.rs:25`).

### The constraint a preflight imposes

A browser's `OPTIONS` carries `Origin` and the **names** of the headers the
real request will send, not their values. So the preflight cannot know which
tenant the real request is for. Two answers:

1. **Preflight answers the union** of the deployment list, the developer
   list and every tenant's list. Allowing a preflight only lets the browser
   send the request. It discloses nothing, because the origin that asks is the
   one being told about itself.
2. **The actual response answers the exact list** for the request's space,
   once `X-Ordo-Space` is read. An origin not on that space's list gets no
   `Access-Control-Allow-Origin`, and the page cannot read the answer. This is
   the enforcement, and it is per tenant.

A deployment that routes tenants by host (`tenant.app.example`) resolves the
space at preflight from the host and answers the exact list there too.

### The layers

| Layer | Who | Where | Default |
|---|---|---|---|
| deployment | deployment owner | `ORDO_CORS_ORIGINS`, unchanged | none |
| app developer | the program | a settings declaration (24a) | none |
| tenant | its owner, only when the developer exposes it | `std.space.setOrigins`, stored with the tenant's settings (today's pattern is `$admissionpolicy`, `crates/ordo-host/src/admission.rs:233`) | none |

Effective list for a space = deployment ∪ developer ∪ that tenant's own.
Each entry is still an exact origin; `*` is still refused on every layer,
for the reason `cors.rs` gives. The lists live in memory on every node and
refresh on their notify, like the other door inputs.

### Public requests

A public GET carries no `Authorization`, no `X-Ordo-Space` and no custom
header, so the browser sends it with no preflight at all. The response
carries `Access-Control-Allow-Origin: *`, which is correct and safe: there is
no credential a foreign page could spend, and the data is public. This is the
one place the wildcard is right, and the layer sends it only on §1's branch.

A public write with `X-Ordo-Human` is preflighted. The preflight for a public
op answers `*` as well, with `X-Ordo-Human` and `Idempotency-Key` allowed.

---

## 9 · Settings

**Lead:** every number here is a layered setting with a shipped default and
no ceiling of Ordo's own (owner, 2026-09-29, `settings-layers`). Each lands
in the 24a mechanism when it exists and as an environment variable until then.
Nothing is a fixed rule.

| Setting | Layer | Default | What it bounds |
|---|---|---|---|
| `public.cache.bytes` | deployment | 256 MiB | the result cache per node |
| `public.cache.min_fresh_ms` | developer, per op | 0 (exact) | the shortest time an entry survives an invalidation; 0 is the ruled behaviour |
| `public.cdn.s_maxage` | developer | 60 s (ask 2) | how long a shared cache may hold a public answer |
| `public.cdn.swr` | developer | 300 s | how long stale may be served while refetching |
| `public.cdn.purge_url`, `public.cdn.purge_secret` | deployment | unset | the purge hook |
| `public.refine` | developer | off | whether `$refine` is accepted on public reads |
| `public.read.per_address_per_minute` | developer, tenant when exposed | 600 | public reads from one address |
| `public.write.per_address_per_minute` | developer, tenant when exposed | 10 (ask 4) | public writes from one address |
| `public.write.per_tenant_per_minute` | deployment, developer | unlimited | public writes landing in one space |
| `public.upload.max_bytes` | developer | 10 MiB | a public upload body |
| `public.trusted_proxies` | deployment | none (the socket peer is the address) | which peers' `X-Forwarded-For` names the visitor |
| `public.human.provider` | developer | `pow` (ask 3) | which human check |
| `public.human.pow_bits`, `public.human.challenge_secs` | developer | 18, 300 | the built-in check's cost and life |
| `public.human.secret` | deployment | unset | a provider's secret |
| `public.stream.max_per_node`, `public.stream.linger` | deployment | 10,000, 30 s | open live streams; how long an empty channel waits |
| `public.sites` | developer | none | the registered site labels and their on/off state |
| `ORDO_GRANT_KEY_DEFAULT_DAYS` (2026-12-27) | deployment | 90; floor 0 (never ends), cap 3,650 | a key's life when its issuer gives no end |
| `ORDO_GRANT_KEY_ROTATION_OVERLAP_SECS` (2026-12-27) | deployment | 86,400; floor 0, cap 2,592,000 (30 days) | how long the old key is admitted after a rotation |
| `ORDO_GRANT_KEYS_MAX_PER_GRANT` (2026-12-27) | deployment | 20; floor 1, cap 1,000 | live keys under one grant |
| `ORDO_GRANT_KEY_OPS_MAX_LINES` (2026-12-27) | deployment | 100; floor 1, cap 1,000 | the lines `$ops` takes |
| `ORDO_GRANT_KEY_OPS_MAX_BYTES` (2026-12-27) | deployment | 8,192; floor 256, cap 65,536 | the bytes in those lines together |
| `ORDO_GRANT_KEYS_PASS_REAUTH` (2026-12-27) | deployment | off | whether a key may call an op that asks a reauth |
| `ORDO_GRANT_KEYS_FROM_BROWSERS` (2026-12-27) | deployment | off | whether a key sent from a browser is admitted |
| `ORDO_DOOR_STALE_GRACE_SECS` (exists) | deployment | 60; floor 0, cap 86,400 | how long keys are served when they cannot be read again |
| `ORDO_PEER_DOOR_MAX_TOKENS` (exists) | deployment | 4,096 | remembered admissions at the peer door. No key is remembered |
| a key's quota row (2026-12-27, increment K6) | deployment | unlimited (ruled) | requests and rows returned per period, per key |
| `cors.origins` | deployment, developer, tenant when exposed | none | the three lists of §8 |

Defaults follow 24c's rule: a value that behaves like today where today has a
value, and the smallest safe value where it does not. The owner decides the
ones marked with an ask.

---

## 10 · Threats

| Attack | What is gained | What stops it |
|---|---|---|
| **Cache poisoning**: a visitor gets a bad answer stored under a key others read | every visitor served the attacker's content | The cache stores only what the executor answered. Visitor input reaches the key as typed, bound parameters and never as content. There is no write into the cache from outside; `_drop` only removes. |
| **Key starvation**: a crawler asks a public op with endless distinct arguments | every request a miss; the database does the work | `$refine` is off on the public path. Declared parameters are typed and bounded by the compiler. Per-address read limits. Single-flight stops a stampede on any one key. |
| **A crawler starving other tenants** | tenants' requests queue behind public load | Public load is served by the read layer from the cache and never holds a request pool. The database sees misses only, one per key per invalidation. `pool_space_capped` already guards the pool per space (`metrics.rs:211`). |
| **A public op reads a non-public field through a join** | a private field served to everyone | The field-scope manifest flattens composition and refs; the compiler refuses any non-public field in scope, including in a condition (§2). The runtime relies on that proof and does not re-derive it. |
| **Bisection through a condition** on a secret field | the secret, to the dollar | The same manifest rule; it is the `aggregate_only` argument at `spec.rs:367`. If condition fields ever leave the manifest, the check must follow them. |
| **Enumeration of tenants** by asking public ops with `X-Ordo-Space` | which spaces exist | A tokenless request that names any space but the deployment's answers `access_denied`, the same bytes as an unknown op. The anonymous principal is bound to one space. |
| **A tokenless request to a non-public op** probes which ops exist | the op list | `door_denial` is identical for unknown and non-public. |
| **API key leaked** in a repository | the ops of the key's grant, where the key is let in | Only the hash is stored, so a database copy yields no key. The visible id names the key in a revocation. Revocation is one row, immediate on the replica that wrote it and within the access refresh tick elsewhere. The key reaches only what its grant names, never a platform op, and no tenant that has not let it in (§7, 2026-12-27). |
| **API key brute force** | a key by guessing | 256 random bits. One uniform answer for an unknown id and a wrong secret. Counted in one bucket so series cannot be minted by guessing. |
| **A revoked key still works on another replica** | a window of calls | Each replica reads the live keys again when `ordo.members` is announced and on the access refresh tick, as it reads a tenant's list of grantees. When that read fails, `ORDO_DOOR_STALE_GRACE_SECS` bounds it (§7, 2026-12-27). |
| **A key's name collides with a grantee deployment's handle** (2026-12-27) | that deployment's rows in a tenant's list | A key's name begins `key-`, and `ORDO_GRANTEE_<NAME>_CLIENT` refuses a value beginning `key-` at boot. |
| **A site key used as a secret** by a developer who misreads it | nothing, by design | The label unlocks only public ops, which need no label. The docs and the setting's name say "label". |
| **Spoofed `X-Forwarded-For`** to dodge the per-address window | a fresh window per request | The header is read only from peers in `public.trusted_proxies`; from anyone else the socket peer is the address. |
| **Form flood** | a tenant's inbox filled, the chain grown | per-address limit first, human check second, both before execution. The write lands in a private entity nobody reads publicly. |
| **A stranger grows a tenant's audit spine** | noise in a tenant's stream | Anonymous denials go to the deployment stream, never a tenant's, once per address per window (§2). |
| **Stale erased content at a CDN** | content after erasure | The purge hook fires on the invalidation; without a hook the window is `s-maxage`. Copies already taken are out of reach (ruled). |
| **Preflight union leaks a tenant's origins** | one origin learns it is allowed somewhere | The preflight tells an origin about itself only. The actual response enforces the exact list. |
| **Public write replay across visitors** | one visitor's response shown to another | The replay entry is bound to the payload fingerprint; a public write returns no private fields. |

---

## 11 · Build order

Each increment is independently testable and deployable with the rest unbuilt.

| # | Increment | Touches | Tests that prove it |
|---|---|---|---|
| 1 | **Built (phase 1, 706020ab, 5c6f2fa4, bb615bac).** **`public` on the spec, and the anonymous door.** `OpSpec.public`; the branch in `check_access` and `blob_gate`; `$anonymous`; the deployment's space bound; `$refine` refused; the uniform refusal. No cache. | `ordo-api/src/spec.rs`, `router.rs`, `ordo-host/src/lib.rs`, the artifact loader | tokenless public read is served; tokenless non-public op answers byte-identical `access_denied`; a space other than the deployment's is refused identically; a public write runs as `$anonymous` and is in the command log; a public op's file is served and a private row's file is not. |
| 2 | **Site labels.** The `sites` setting, the `site` parameter, on/off, counters. | `ordo-host` settings, `router.rs`, `metrics.rs` | a switched-off site is refused and counted; an unknown label is refused; no label is accepted when none are registered. |
| 3 | **Built (phase 1, 706020ab, 5c6f2fa4, bb615bac).** **The in-process result cache with exact invalidation.** Key, entry, bus subscription, drop on deploy, `ETag`/`304`. | new `ordo-api/src/public.rs`, `ordo-host/src/invalidation.rs` | second identical read is a hit; a write to a read entity makes the next read a miss and fresh; a write to an unrelated entity leaves the hit; a deploy drops everything; a lost listener drops everything on reconnect. |
| 4 | **Built (phase 1, 706020ab, 5c6f2fa4, bb615bac).** **CDN headers and the purge hook.** `Cache-Control`, `Cache-Tag`, the egress call. | `public.rs`, `ordo-egress` | headers carry the settings; a drop posts the dropped tags once; an unset hook posts nothing. |
| 5 | **The read layer mode.** `ordo serve --public-read`, single-flight, upstream fetch with `X-Ordo-Entities`, the relay stream. | `ordo-host/src/serve.rs`, `public.rs` | 100 concurrent misses on one key reach upstream once; an invalidation heard by LISTEN drops the read node's entry; the relay delivers the same event; the read node opens no request pool. |
| 6 | **Shared live public streams.** Channel per key, push of the fresh envelope, linger, the per-node cap. | `public.rs`, `router.rs` live path | N subscribers cause one refetch per invalidation; all N receive the frame; the cap refuses the N+1th with `429`. |
| 7 | **Built (phase 2, 2026-10-11).** **Public write limits and the human check.** `AddressWindow`, per-tenant window, `pow` and the provider hook, `X-Ordo-Human` in CORS. | `ordo-host` auth, `cors.rs`, `ordo-egress` | the 11th write from one address in a minute is `429`; a write without proof is `403 human_check_failed`; a solved challenge passes; the address is absent from the command log. |
| 8 | **API keys.** Rewritten 2026-12-27 as increments K1 to K12, under this table. A `grant <name> as itself` block defines a type of key, and the peer door checks each key (§7). | see K1 to K12 | see §7 "Tests" |
| 9 | **Built (phase 2, 2026-10-11).** **Per-tenant CORS.** The three lists, the union preflight, the exact actual answer, `*` on the public branch. | `cors.rs`, tenant settings | a tenant's origin passes preflight and reads the answer for its space and not another's; a public GET from any origin reads the answer with no preflight; `*` is refused as a list entry on every layer. |
| 10 | **The derived index.** The index entity, the sync consumer worker, consent on and off, pruning on `std.space.delete`, `reindex`. | `ordo-host/src/workers.rs`, new builder | a consenting tenant's post appears in the public feed; withdrawing consent removes every row; erasing the tenant removes them and invalidates the feed op; `reindex` from empty equals the live index. |
| 11 | *Optional.* A public entity index without guard entities; a shared cache store across nodes; shared rate windows through `PgSync`. | `invalidation.rs`, `public.rs`, `pgsync.rs` | fewer spurious drops under membership writes; one miss across two read nodes; one count across replicas. |

### Step 8 in increments: API keys (written 2026-12-27)

Row 8 above is replaced by these. The design is §7. Sizes are in agent
sessions (AGENTS.md "Sizing work"); a CI round is about 12 minutes. The
owner's test for each: a large overlap with what exists, a short added
list, and any change to an existing type or check said plainly.

| # | Size | Increment | Crates and layer | Reuses, unchanged | Adds | Changes to what exists |
|---|---|---|---|---|---|---|
| K1 | M, 1 to 2 CI rounds | **The key record and its ops.** | `ordo-peer` (service), `ordo-host` (host) | secret minting and SHA-256 as `share_links.rs` does; the platform op table, owner-only gate and reauth gate (`crates/ordo-host/src/platform_ops/`); `ordo_secevent::Recorder`; `grantee_grants::serving` to check the grant; `ordo_env::Number` and `NUMBERS` | `crates/ordo-peer/src/grant_keys.rs`: `$grantkeys`, one store with one typed fault, issue, list, revoke; `std.deployment.issueKey`, `keys`, `revokeKey`; 3 stream acts; 2 settings | none. **Built** (2026-12-27), with the narrowing, the `credential` column and the default life setting. `$grantkeys` records 2 acts; the third comes with K5. `share_links.rs` now takes its minting and hash from `crates/ordo-identity/src/hashed_secret.rs`, which keys use too |
| K1a | S | **A key's ops are narrowed by the grant block's patterns.** Owed by K1 (owner, 2026-12-27). | `ordo-peer` (service) | `GrantPattern` (`crates/ordo-syntax/src/decl.rs`), `Matcher` (`crates/ordo-schema/src/grant_reach.rs`), the `!` lines, the grant's expanded op list | pattern text in `$ops` and in the `ops` column; the refusal for a pattern that matches nothing in the type | **Built** (2026-12-27, PR 259). `Narrowing` (`crates/ordo-peer/src/grant_keys.rs`) takes patterns where it takes exact names. A stored list of exact names still reads |
| K2 | M, 1 to 2 CI rounds | **The door admits a key.** First end to end: `curl` with a key reads and writes in the deployment's own space. | `ordo-host` (host), `ordo-identity` (service) for the key's form | `PeerDoor::decide`, `remember`, `remembered`; `IdentityAccess::check_peer`, `peer_decision`; `AccessChecker::peer_refused`; `peer_door::agent`; the `LetIn` reload call for the in-memory keys; the `peer_support` test kit | the key proof; the in-memory live keys; `crates/ordo-host/tests/peer_keys.rs` | **Built** (2026-12-27, PR 259), with the fixes of its security review. `decide_call` asks the narrowing before the decision, and a key is never remembered. **seam 1**: `PeerDoor::admit` takes its caller from 1 of 2 proofs, and no longer needs `PeerSettings` for a key. **seam 2**: `grants_of` asks the proof for the tie. The 2 `is_peer_shape` calls in `access.rs` use a predicate that knows a key. `tied_client` refuses a value beginning `key-` |
| K3 | S | **A tenant lets a deployment owner's key in.** First end to end for a tenant's data. Not for a key made inside a tenant: its subject's seat admits it (finding c). | `ordo-host` (host) tests only | `std.space.setGrantee`, `std.space.grantees`, `$spacegrantees`, `LetIn::admits`, the Grantees screen, `LET_IN_PASSES_REAUTH` | door tests; the reserved `from` value `key` | **Built** (2026-12-27, PR 265). The op, the table and `LetIn::admits` admit a key as planned, and no op was added. What differs is under "What K3 changed" below. Seam 3's wart stays |
| K4 | M, 1 to 2 CI rounds | **CLI and the e2e script.** The use case runs in CI. | `ordo-cli` (tool); `examples/note-viewer/e2e` | the CLI's one door client (`crates/ordo-cli/src/deployment/door.rs`), `dispatch.rs`; the federation e2e stack and workflow; `examples/notes-v3`'s `grant note_viewer as itself` | `crates/ordo-cli/src/deployment/grant_keys.rs`, so the deployment owner makes a key from the CLI; one Node script with `fetch`; a how-to page that leads with the signed key, shows the pasted secret prominently as the easy path, and gives the CLI command | `PEER_PATHS` in `scripts/ci-affected.mjs` gains the new paths |
| K5 | M | **Rotation, expiry, and the plan's warning.** | `ordo-peer` (service), `ordo-host` (host), `ordo-cli` (tool) | the overlap idea of `deployments::set_grantee_key`; the plan's "stops granting" lines (`grantee_grants::plan`) | `std.deployment.rotateKey`; `retire_at`; a plan line naming live keys under a grant a change removes | `grantee_grants::plan` reads `$grantkeys` to name keys |
| K6 | M | **Per-key quota and usage.** | `ordo-api` (service), `ordo-host` (host), `ordo-metrics` (service), `ordo-cli` (tool) | `PgQuotas::check`, its refresh and its refusal; `ordo quota` | a `subject` column on `$quotas`; the counter by grant | **changes `PgQuotas`**: its key becomes `(space, subject, quantity)`. **Changes `QuotaGate::check`** (`crates/ordo-api/src/spec.rs`): it takes `(space, op)` today and must be given the caller |
| K7 | L, 2 sessions with a review between, 3 to 4 CI rounds | **Making a key in a tenant: the op, exposed and assigned, and revoking.** Session 1: the general exposure and a profile that can list an exposed op of Ordo's own. Session 2: the key ops and revoking. Nothing is admitted at the door yet. Tests: not exposed, the op is refused by name to the owner too; exposed to 1 tenant, another tenant is still refused; first exposed, only the owner has it; with a template entry, the roles it names have it; the tenant gives it to editors and an editor makes a key; a manager cannot hand it out without having it; a key wider than its type is refused; exposure withdrawn, no new key is made and the keys made still list; the tenant's owner revokes 1 key and all keys with exposure withdrawn; the deployment owner revokes 1 key and all keys of a tenant. | `ordo-peer` (service), `ordo-signin` (service), `ordo-host` (host), `ordo-cli` (tool) | the K1 store and its `revoke`, `Narrowing`, minting and hashing; the tenant's profile, groups and overrides (`profile_ops.rs`), `ProfileOps::limit`; `ORDO_ACCESS_TEMPLATE` for the default roles; the reauth gate and `Situation::ApiKeys`; the pattern of `$touchexposure` and `DoorTouches::read`; `std.deployment.revokeKey` | `space` and `subject` columns on `$grantkeys`; `std.space.issueKey`, `keys`, `revokeKey`, `revokeKeys` and `std.deployment.revokeKeys($space)` as thin calls into the store; one store call that ends every key of a tenant; the exposure table for any of Ordo's own tenant ops, the deployment owner's op that writes it and the one that reads it; a CLI command for each | **`listable`** (`profile_ops.rs:326`) admits one of Ordo's own tenant ops when it is exposed to that tenant. **The engine's platform op loop** (`crates/ordo-host/src/engine.rs:777`) takes an exposed op's roles from the tenant's profile, then the template, then the owner; and none where not exposed, except the owner's revoke. **`AccessTemplate::parse`** (`crates/ordo-signin/src/access_template.rs:95`) lets an entry name an exposable op |
| K8 | M | *Optional.* **A caller with no calling space** (seam 3's clean fix). It serves a deployment owner's key and a program with a signed key. A key made inside a tenant never uses this list. | `ordo-peer` (service), `ordo-host` (host), console | the list's op, record and reload | none | `$spacegrantees`' key, `LetIn::admits`, `setGrantee`'s check and the Grantees screen let `from` be absent |
| K9 | M | **The console's Keys screen.** | `clients/ordo-console-web`, `ordo-console` (host) | the console server's one client to the door; the Grantees and Shares screens' list and confirm patterns; the reauth relay | `Keys.tsx`, `keys.ts`, the server's routes | none. The agent invokes `modern-web-guidance:modern-web-guidance` first |
| K10 | M, 1 to 2 CI rounds | **The door admits a personal key as its maker.** First end to end inside a tenant. After K2 and K7. Tests: an op that asks a reauth is refused naming the op and the setting, and passes with the setting on; the key calls an op its type and its maker both reach; it is refused an op its maker cannot call, by the engine's reason; it is refused an op outside its type, by name; it is refused in another tenant with the one answer; it stops on the next call when its maker is suspended or leaves; `$caller` is its maker; the record names the person and the key. | `ordo-host` (host) | the K2 key proof and live keys in memory; `PeerDoor::decide`'s on-behalf branch; `PeerDecision::OnBehalf` and the engine call after it (`crates/ordo-host/src/access.rs:756`); `AccessEngine::check`; `refused_after_allow` | the subject in what the key proof answers; the tenant check on a key with a `space`; `std.space.rotateKey` once K5 is in | `decide` reads the tie and the tenant from the key's row for a key with a subject. `OnBehalf`'s field `person` is renamed for what it is, a member. An op that asks a reauth is refused by name, naming the op and `ORDO_TENANT_KEYS_PASS_REAUTH`; with the setting on, it passes (1 new setting, documented in `docs/settings.md`) |
| K11 | L, 2 to 3 sessions with a review between | **Service accounts and service keys.** After K10. Tests: a service account is added with a role and is marked in every list and record; it is not counted as a person (the last owner, the member count, release); a service key acts as it and is held to its role, its groups and its overrides; an override takes 1 op away and the next call is refused; suspending it stops its keys; removing it ends them; it is refused sign-in. | `ordo-write` (language), `ordo-signin` (service), `ordo-peer` (service), `ordo-host` (host), `ordo-cli` (tool), `clients/ordo-console-web` | `ordo_write::membership` and `MemberOps` for the row, the role and suspension; the profile and overrides unchanged; K7's ops and K10's door path unchanged; the members reload | `kind: service` on a members row; `std.space.addServiceAccount`, `serviceAccounts`, `removeServiceAccount`; `$for` on `std.space.issueKey`; the mark in `std.space.members`, `std.space.profile`, the security record, the command log and the People screen | the members `kind` gains a third value. The door loads it as a membership with no change (`crates/ordo-host/src/engine.rs:431`). Each of the about 30 queries on `"kind" = 'principal'` is read once and left as it is where it means a person. Export and import carry the new kind. A service account is refused the owner role by default, naming `ORDO_SERVICE_ACCOUNT_OWNER`; with it on, the role is taken and the last-owner rule still counts people only. What sets the pace is that reading. The console agent invokes `modern-web-guidance:modern-web-guidance` first |
| K12 | S | **The signed key path, smoothed.** Independent of K2 to K11. Tests: an external service registers with a handle and a key and no web address; a deployment still needs its console's address; a signed statement with the standard label `JWT` is taken, and Ordo's own still is; the external service is not in the list of deployments; a registration with no address is refused every sign-in page and return URL. | `ordo-identity-service` (host), `ordo-identity` (service), `ordo-cli` (tool), docs | registration, `client_credentials`, the replay table, `ORDO_GRANTEE_<NAME>_CLIENT`, the peer door unchanged; the 2 tests of PR 251 | a kind of registration for an external service with a key; the recipe page, with a script in 1 language that signs with a stock library | **registration's check** (`crates/ordo-identity-service/src/deployments.rs:315`) lets an external service with a key and no sign-in have 0 client origins. **The assertion check** (`crates/ordo-identity-service/src/exchange.rs:300`) accepts 2 labels. `deployments::list` leaves external services out, and a second listing names them. The custody (KMS) work does not apply |

- **K2 is the first increment that gives the use case end to end**, in the
  deployment's own space. K3 extends it to a tenant's data. K4 proves it in
  CI with a script that is not Ordo.
- K1 to K4 are the queued build: about 3 sessions and 5 to 7 CI rounds.
  K1 is merged (PR 251). What sets the pace is the federation e2e run.
- **Inside a tenant, in order: K7, K10, K11.** About 5 to 6 sessions and 7
  to 10 CI rounds. K10 is the first that works end to end for a tenant's
  member. The 5 choices are ruled (§7), so nothing waits on the owner.
  What sets the pace is the review between K7's 2 sessions and the
  reading of the people-only queries in K11.
- K1a, K5, K6, K8, K9 and K12 follow in any order. K6 is the one increment
  that is not a clean addition, and it says so.
- **Reauth, in every increment:** issuing, rotating and revoking ask a
  reauth by default, and a documented setting turns it off.
- **CDK (rule 13):** no language addition, so nothing is owed. The `grant`
  form exists in `clients/ordo-cdk`. Keys inside a tenant add no syntax.
- **Honest share:** for a deployment owner's keys, about 75% of the
  behaviour is reuse and 25% is new code. Inside a tenant the decision is
  all reuse (the on-behalf path and the access engine). The new code is
  the exposure table, the 2 columns, the service account's row and ops,
  and the marks in lists and screens.

### What K3 changed

The plan said tests only. The let-in mechanism did admit a key unchanged.
Five gaps were closed in it, with no new setting, op or table:

1. `std.space.setGrantee` refuses a key's name with a `$from` other than
   `key`.
2. A read of the lists that began before a row was turned off here no longer
   brings it back. Turning off a row another replica already turned off stops
   it here at once too. Both hold for a grantee deployment as well.
3. When the lists cannot be read again, no key is admitted past
   `ORDO_DOOR_STALE_GRACE_SECS`, in any space, as when the keys cannot be.
4. A read-only key learns nothing of a tenant's version before that tenant
   lets it in.
5. `std.space.callersOf` leaves out a key whose narrowing keeps it from the
   space, or from an op that writes.

The Grantees screen shows and turns off a key's row. It has no form to let a
new caller in, for a key or a deployment, and its words speak of deployments
only. K9 owns that.

### What changed on 2026-12-27

1. **One model.** A grant block defines a type of key. A key picks 1 type
   and narrows it. The same block serves a deployment owner's key and a key
   made inside a tenant.
2. **Personal and service keys stay.** The suggestion to drop them is
   withdrawn. K7, K10 and K11 build them.
3. **A service account is a member with a role**, marked as one, never
   asked for a reauth, under the same permission system as people (K11).
4. **Making a key in a tenant is an ordinary op.** The app developer
   exposes it, by tenant. The tenant's profile and overrides assign it. No
   new syntax, no line on the grant block naming roles, no separate
   per-tenant switch for keys (K7).
5. **K7 was "a tenant's owner issues keys"** with 1 column and 4 thin ops.
   It is now K7, K10 and K11.
6. **K3 and K8 are for a deployment owner's key only.** A key made inside
   a tenant is admitted by its subject's seat, not by `$spacegrantees`.
7. **Ops are narrowed by the grant block's patterns** (K1a, built). K1 took exact
   names.
8. **Reauth is on by default and a documented setting turns it off.**
   Every section agrees.
9. **The signed key is proven by test** (PR 251), with no door change. K12
   smooths it: no web address required, the standard label accepted, not
   listed as a deployment, a recipe. The custody (KMS) work does not apply.
10. **The docs lead with the signed key**, show the pasted secret
    prominently as the easy path, and the deployment owner makes a key
    from the CLI (K4).
11. **The console key stays.** Nothing in this plan removes it. (Removed
    2026-12-28 by a later ruling.)
12. **The 5 choices the plan found are ruled.** Exposure is general. A
    tenant's key is refused an op that asks a reauth, with a setting. The
    default role is the owner unless the app developer says otherwise.
    Keys made keep working when exposure is withdrawn, and K7 carries
    revoking 1 and all. A service account is not an owner by default. K7
    grew from M to L.
13. **Found in code:** no way to expose 1 op to 1 tenant; a profile cannot
    list a platform op; the engine never reads a member's kind; letting a
    caller in and a seat are different things (§7, findings a, b and c).

### Built in phase 1 (2026-10-10, 706020ab, 5c6f2fa4, bb615bac)

| Row | Where | Tests |
|---|---|---|
| 1 | `crates/ordo-plan/src/public.rs` (compile classes), `crates/ordo-schema/src/lib.rs` (`resolve_public`), `crates/ordo-api/src/router.rs` (`public_call`, `anonymous_home`, `ANONYMOUS`), `crates/ordo-host/src/public.rs` | `the_anonymous_door` in `crates/ordo-host/tests/public_path.rs`; `a_public_rows_file_is_served_and_a_private_rows_is_not` in `crates/ordo-host/tests/blob_door.rs`; `crates/ordo-plan/tests/public_ops.rs`; `crates/ordo-conformance/tests/public_catalogue.rs` |
| 3 | `crates/ordo-api/src/public.rs` (cache), `crates/ordo-host/src/public.rs` (settings, purge hook) | `the_cache_and_its_invalidation` in `crates/ordo-host/tests/public_path.rs`; the unit tests in `crates/ordo-api/src/public.rs` |
| 4 | `crates/ordo-api/src/public.rs`, `crates/ordo-host/src/public.rs` | `the_cdn_headers` in `crates/ordo-host/tests/public_path.rs` |

Departures from the design as written:

- **Tokenless `?live=1` answers `not_live`.** Shared public streams (row 6) come later.
- **No per-address read limit.** The 2026-10-06 ruling is that no decision uses
  a client address.
- **The purge secret is a file.** `ORDO_PUBLIC_CDN_PURGE_SECRET_FILE` names it.
  A secret in `ORDO_PUBLIC_CDN_PURGE_SECRET` is refused at boot.
- **A lost listener stores nothing.** While the database listener is lost the
  cache keeps no new entry, and answers say `s-maxage=0`. The design said to
  serve with `s-maxage=0`. This is stricter.
- **Settings are environment variables** until the settings mechanism 24a exists.
- **`public_tenant_entity` is not enforced.** The `deployment` entity line is
  not built, so the public path reads the deployment's space.

### Built in phase 2 (2026-10-11)

| Row | Where | Tests |
|---|---|---|
| 7 | `crates/ordo-plan/src/public.rs` (the three write classes), `crates/ordo-api/src/router.rs` and `public.rs` (the door order, the answer), `crates/ordo-host/src/public.rs` (the cap, the human check, the counters), `crates/ordo-host/src/proxy.rs` (proxy mode) | `crates/ordo-plan/tests/public_ops.rs`: `a_public_write_that_creates_compiles`, `a_public_write_that_changes_a_row_is_refused`, `a_public_write_keyed_on_a_unique_field_is_refused_unless_create_once`, `a_public_create_once_on_a_unique_field_compiles`, `a_public_write_into_a_guarded_entity_is_refused`, `a_public_write_aiming_a_ref_at_a_private_row_is_refused`. `crates/ordo-host/tests/public_writes.rs`: `a_public_write_creates_a_row_as_the_anonymous_principal`, `a_public_write_cannot_reach_outside_what_its_op_names`, `the_human_check_is_on_by_default_and_names_its_settings`, `public_writes_past_the_hourly_cap_are_refused_by_name`, `a_public_write_drops_the_public_answers_that_read_its_entity`, `proxy_mode_slows_a_busy_visitor_and_never_refuses`. `crates/ordo-host/tests/marketing_site_app.rs`. Unit tests in `crates/ordo-host/src/proxy.rs` and `public.rs` |
| 9 | `crates/ordo-api/src/cors.rs` (the layers, the public `*`), `crates/ordo-host/src/tenant_origins.rs` (the lists, `std.space.setOrigins`, `std.space.origins`) | `a_tenant_lists_its_own_origins_when_the_deployment_allows_it` in `crates/ordo-host/tests/public_writes.rs`; `crates/ordo-api/tests/cors_layers.rs`; the unit tests in `crates/ordo-host/src/tenant_origins.rs` |

The public counters `ordo_public_requests_total{op, kind, outcome}` and
`ordo_public_slowed_total` were built with row 7. `examples/marketing-site` is
on the public path, with its contact form as a public write.

Departures from the design as written, phase 2:

- **A per-op hourly cap** replaces the per-address and per-tenant windows
  (ruled, ask 25). `ORDO_PUBLIC_WRITES_PER_HOUR`, per node.
- **No `pow` provider.** The providers are `turnstile`, `hcaptcha` and
  `recaptcha`, and the check is on by default (ruled).
- **No `public.trusted_proxies` per-address window.** Proxy mode slows a busy
  visitor and never refuses (ruled, ask 28).
- **Two CORS layers, not three.** The developer layer waits on 24a. The layers
  are the deployment's and the tenant's. Tenant lists are off until
  `ORDO_CORS_TENANT_ORIGINS_MAX` is set.
- **Public writes into a tenant through a grant** (§5, "Grants for forms and
  uploads") are not built. A public write lands in the deployment's space.
- **The write answer keeps `created` only** for each row.

Increments 1 to 4 make a single-node deployment correct and cacheable.
Increment 5 is the horizontal scaling the owner asked for. 7 to 10 can
proceed in any order after 1.

---

## 12 · Draft board asks

Each is one question for the owner, with the recommendation first. All 12
were answered on 2026-10-03. Asks 6 and 7 are about API keys, and both
stand: ask 7 (the key is the bearer on every call), and ask 6 (personal and
service kinds), which the owner confirmed on 2026-12-27 (§7, decision 4).

1. **ask:** Should a public read accept `$refine` in v1, or only its declared parameters?
   **suggest:** **Declared parameters only.** Every distinct refinement is a distinct cache key, so an open `$refine` lets one crawler turn every request into a database read.

2. **ask:** What should the shipped default for `s-maxage` on public responses be?
   **suggest:** **60 seconds.** A CDN with no purge hook is stale for at most this long after an erasure, and a hooked CDN drops the entry at once anyway.

3. **ask:** Which human check ships as the default for public writes: the built-in proof-of-work, or none until a provider is configured?
   **suggest:** **The built-in proof-of-work.** The ruling asks for a human check, and a default that needs an account with a third party is a default that is off.

4. **ask:** What should the shipped default per-address limit on public writes be?
   **suggest:** **10 a minute.** A person fills a form a few times at most, and a flood of 10 a minute per address costs a tenant little while the developer tunes it.

5. **ask:** Should the read layer be the same binary in a mode (`ordo serve --public-read`) rather than a separate service?
   **suggest:** **Same binary, in a mode.** It needs the artifact, the bus and the cache module that already exist, and a second service would carry a second copy of the registry loader.

6. **ask:** Which API key kind ships first: personal keys that act as their issuer, or service keys with a seat of their own?
   **suggest:** **Personal keys first.** A customer signs in and automates what they can already do, every existing guard applies, and no new seat or acl machinery is built.

7. **ask:** Is an API key presented directly as the bearer on every call, or exchanged once for a short-lived token?
   **suggest:** **Directly, resolved in memory.** API customers expect the key as the bearer, and the map costs the door one hash and one lookup with no database read.

8. **ask:** May `public` on an entity carry a row condition, so drafts stay private without a condition in every public op?
   **suggest:** **Yes.** A landing page has drafts, and one condition on the declaration is checked once by the compiler instead of remembered in every op. (For the syntax plan too.)

9. **ask:** On a public live stream, should Ordo push the fresh result, or send `invalidate` and let each visitor refetch as today?
   **suggest:** **Push the result.** A public result is identical for every visitor, so one frame saves N refetches, and the private path keeps today's signal.

10. **ask:** Should the command log record a public write as `$anonymous` plus the site label, with the caller's address kept out of the chain?
    **suggest:** **Yes, address out.** The chain is exported with the space and kept forever, and an address there is a behavioural log nobody asked for; the rate limiter holds it for a minute.

11. **ask:** Should a deploy drop the whole public cache, including entries for ops the deploy did not change?
    **suggest:** **Yes, drop everything.** A deploy may move rows, the version is in the key anyway, and one rule is easier to trust than a per-op diff.

12. **ask:** Are per-address rate windows counted per node in v1, accepting that 3 nodes admit up to 3 times the limit?
    **suggest:** **Per node in v1.** The window is a cost bound, not a number a tenant relies on, and a shared count through `PgSync` is one later increment.
