# Ordo language: decided, not built (2027-01-02)

**Short answer.** 11 pieces. I would build 2 before the first release: the `deployment` line and the enforced `auth` block. That is about 4 to 6 sessions.

How this was checked:
- Code read on `bleeding`.
- Small files run through `target/debug/ordo` built 2026-12-27. It is a few days old. The parser answers match today's code and the reference.
- Sizes: S part of 1 session, M about 1 session and 1 to 2 CI rounds, L 2 to 3 sessions. Sizes include CDK work.

## 1. Deployment entity line

- **Lets you say:** these rows are shared by the whole deployment; tenants have none of their own.
- **Example** (`plan-syntax-additions.md` 3a):
```
entity announcements {
  title: text
  body:  text
  deployment
}
```
- **Without it today:** a public op reads the deployment's space only, nothing checks that the entity's rows belong there, and signed-in tenants have no general way to read a shared non-public table.
- **State:** parses no. Compiles no. Host acts no. The entity body only knows `public` (`crates/ordo-syntax/src/declparse.rs:1479`). The CDK has no `.deployment()`.
- **Size:** L.
- **Depends on:** nothing. It unblocks tenant-pause P6.
- **Recommend: before.** The ruling says `public` requires this line, so adding that refusal after release breaks published programs. You gave the go on 2026-11-09.

## 2. Guards on the caller's tenant and role

- **Lets you say:** who may read, by the caller's role or their tenant's facts (for example, plan).
- **Example** (`plan-syntax-additions.md` 3c):
```
entity betaNotes {
  deployment
  access read   subscriptions(tenant == $tenant and plan == "pro")
                or $caller.role == "owner"
  access write  open
}
```
- **Without it today:** a guard cannot see the tenant at all, and reaches a role only through a ref to a member.
- **State:** parses no. Compiles no. Host acts no. Guards take `$caller` or a literal only (`declparse.rs:2692`). No `tenants` platform entity.
- **Size:** L.
- **Depends on:** 1.
- **Recommend: after.** It only adds, and notes, shop and a one-tenant workspace do not need it.

## 3. Public row condition

- **Lets you say:** only some rows are public (published, not drafts), once, on the entity.
- **Example:** no settled spelling.
- **Without it today:** repeat the condition in every public op, on a field that is itself `public`.
- **State:** parses no. Compiles no. Host acts no (`docs/definition-language.md:1526`).
- **Size:** M.
- **Depends on:** nothing.
- **Recommend: after.** The workaround is one condition per op. The risk is forgetting it and showing a draft.

## 4. Host enforces the `auth` block

- **Lets you say:** how people sign in to your app.
- **Example** (reference, "Sign-in"):
```
auth {
  methods           passkey, email, google, work
  secondFactor      optional
  session           token 1h, max 12h, tenants 15m to 4h
}
```
- **Without it today:** the deployment owner sets `ORDO_AUTH_*` settings by hand. The block is recorded and ignored, and `ordo check` warns `auth_not_enforced`.
- **State:** parses yes. Compiles yes. Host acts **no** (`ENFORCED` is empty, `crates/ordo-schema/src/auth.rs:31`). CDK `auth()` exists.
- **Size:** L. Left: host reads it at boot and apply, ceilings, old-settings migration, the SDK's 2 sign-outs.
- **Depends on:** nothing.
- **Recommend: before.** A file that says `secondFactor required` and does not require it is a security surprise.

## 5. `requires` declaration

- **Lets you say:** what the deployment must supply, or the apply is refused.
- **Example:** `requires mail` (ruled 2026-11-14). The full list of forms has no settled spelling.
- **Without it today:** you document it, and the app fails at run time.
- **State:** parses no. Compiles no. Host acts no. (`requires` inside `auth` is refused at `crates/ordo-syntax/src/auth.rs:582`.)
- **Size:** M.
- **Depends on:** nothing. Best built after 4.
- **Recommend: after.** It helps the deployment owner but blocks no app.

## 6. `settings` block

- **Lets you say:** your app's values, and how far a tenant or person may change them.
- **Example** (`plan-syntax-additions.md` 7):
```
settings {
  session.life    = 12h   tenant <= 12h   person <= 12h
  share.linkLife  = 7d    tenant <= 30d
  door.pageSize   = 50
}
```
- **Without it today:** the deployment owner sets environment or console values, and some have a platform op.
- **State:** parses no. Compiles no. Host acts no (no `settings` arm in `declparse.rs`).
- **Size:** L for the block and app values. Tenant and person layers are more on top.
- **Depends on:** nothing.
- **Recommend: after.** The board says settings layers are "Ordo v2, no go".
- Note: the config audit's batch (session policy, mail templates, retention, step-up, share links, client, recovery, caps) overlaps this. Same answer: after.

## 7. Bare `duration`

- **Lets you say:** a length of time in calendar terms, without naming a unit.
- **Example** (reference):
```
everyDays: duration = 7d
```
- **Without it today:** name the unit, `duration(d)`. That works.
- **State:** parses no. Compiles no. Host acts no (`declparse.rs`, `scalar_ty`, requires `(`).
- **Size:** L. It replaces the engine's duration type.
- **Depends on:** nothing.
- **Recommend: after.** The workaround costs 3 characters.

## 8. A `check` that walks a ref

- **Lets you say:** a rule across a row and the rows it points at.
- **Example** (reference):
```
entity tickets {
  customer -> customers
  assignee -> members
  check assignee.org == customer.org
}
```
- **Without it today:** nothing refuses the bad write; a routine can only find and repair it afterwards.
- **State:** parses yes. Compiles no, `check_beyond_row` (`crates/ordo-schema/src/check.rs:341`). Host acts no.
- **Size:** L (triggers on every entity the walk passes).
- **Depends on:** nothing.
- **Recommend: after.** It is a real integrity gap, but one tenant per organisation removes the most common case. This is the one I am least sure of.

## 9. A blob's `.mime` and `.size`

- **Lets you say:** list a file's type and size in a read.
- **Example** (`examples/syntax/README.md`):
```
products[photo.mime, photo.size]
```
- **Without it today:** keep your own columns, filled by the client, so they can be wrong.
- **State:** parses yes. Compiles no, `not_a_ref`. Host acts no (`crates/ordo-sema/src/lib.rs:6773`).
- **Size:** L.
- **Depends on:** nothing.
- **Recommend: after.** An app with attachments will notice, but `examples/notes-v3` already works around it with a `mediaType` column.

## 10. `blob private` serving

- **Lets you say:** a file the server can never open.
- **Example** (`examples/syntax/16`):
```
scan: blob private?
```
- **Without it today:** cannot be done.
- **State:** parses yes. Compiles yes. Host acts no, refuses upload and read (`crates/ordo-host/src/blob.rs:562`). CDK `.private()` exists.
- **Size:** larger than L, about 4 sessions (passkey key derivation, device key wrapping, direct upload). My estimate.
- **Depends on:** nothing.
- **Recommend: after.** None of notes, shop or workspace needs it.

## 11. `blob sealed` and `blob inline` serving

- **Lets you say:** seal a file under the tenant's key, or keep small files in the row.
- **Example** (`examples/syntax/16`):
```
thumbnail: blob inline?
```
- **Without it today:** use `blob?`, whose bytes are already encrypted.
- **State:** parses yes. Compiles yes. Host acts no (`blob.rs:575` onward). CDK methods exist.
- **Size:** M. My estimate.
- **Depends on:** nothing.
- **Recommend: after.** `blob?` covers it.

## Not counted

- **API key profiles:** not needed. Replaced on 2026-12-27 by the built `grant name as itself { ... }` block.
- **Never promised (lean design text):** `enum(...)`, the `domain` package block, `principal`, `client`, `policy`, `channel`, `route`, `app`, `page`, `when ... -> run x`.
- **Smaller gaps the reference also marks:** reading `$trigger` in a routine body, `webhook` on a function, `prev` over two entities, per-op settings (ruled "later").
- **Not syntax:** form grant `std.deployment.formLink`, index-key rotation.

## Where the board and the code disagree

1. `syntax-additions` still lists apikey profiles as left. They were withdrawn (2026-12-27).
2. `dl-spec-gaps` lists only `blob private` serving. `blob sealed` and `blob inline` are not served either.
3. `dl-spec-gaps` says the owner wants the rest built "in the release" (2026-11-09). Its ask 7 answer is later: "save it for roadmap" (2026-12-30).
4. `docs/audit-configuration-syntax.md` says the parser refuses `auth`. It parses now.
5. `audit-configuration-in-the-syntax` shows status "Building", but its work state is "queued" and nothing is in flight.
6. `plan-syntax-additions.md` says "nothing here is built". `prev`, `public`, orphan pruning and external entities are built (its own sections say so for some).

## Table

| # | Piece | Size | When |
|---|---|---|---|
| 1 | `deployment` line | L | **before** |
| 2 | Tenant and role guards | L | after |
| 3 | Public row condition | M | after |
| 4 | `auth` block enforced | L | **before** |
| 5 | `requires` | M | after |
| 6 | `settings` block | L | after |
| 7 | Bare `duration` | L | after |
| 8 | Walking `check` | L | after |
| 9 | Blob `.mime` / `.size` | L | after |
| 10 | `blob private` | about 4 sessions | after |
| 11 | `blob sealed` / `inline` | M | after |

**Total marked "before": 2 pieces, about 4 to 6 sessions.**
