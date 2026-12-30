# Service calls past the own space: the plan

Status: **plan, decided after 3 passes, 2026-12-11. Building since the
owner's "now" (board `federation-service-calls-past-own-space` ask 7,
2026-12-15): I1, I2, I3, I5 and I6 built; I4 dropped (ask 5); routine
calls built (asks 8 to 10, 2026-12-22); I7 built (the example and e2e); I8 built
(the console's Grantees screen, ask 13, 2026-12-24).** Parked
work from board task `federation-build-5-choices-from-steps`, asks 24, 33
and 34. Pass 2's review is not kept in the repo; its findings are folded in.

## 1 · Summary

1. Before I3 a call as itself reached only the granter deployment's own space. Since I3 it reaches a tenant that let its calling space in.
2. Decided: a tenant in the granter deployment keeps 1 list of calling spaces it has let in. An owner of that tenant writes each row. The granter checks it on every call.
3. Stored once, at the granter. The grantee stores nothing. Who may come in is the tenant's list, at the granter. Which tenant to call is an address the app provides: a person's call with `$peerSpace`, a routine's `each` row with `peer <name> at <field>` (asks 9 and 10, 2026-12-22). A call as itself that names none goes to the default space (`ORDO_PEER_<NAME>_SPACE`). The granter never picks a tenant.
4. Seamless is met: the app developer's page code lets space X in to space C as the signed-in owner, with no screen. 1 piece is missing today and is in the build (section 2.4). M1 is built.
5. 8 increments, about 7 agent sessions and 9 CI rounds. 5 owner questions.

**Words.** The granter and the grantee are deployments. "The
calling space" is the space in the grantee deployment a call is made from.
"Let in" is ask 33's own phrase. Op names here are working names.

## 2 · The decision

### 2.1 The one design

| Part | What | Where |
|---|---|---|
| The opt-in | The granter's file adds the line `std.space.setGrantee` to a grant marked `as itself`. It names no tenant. No line: today's reach. | the granter's file |
| The list (ask 33) | 1 table, `$spacegrantees`: `space` (C), `grantee` (the handle), `from` (the calling space X), `on`, `by`, `at`. | the granter deployment's database, 1 table with a `space` column, as `$spaceorigins` |
| Who writes a row | An owner of C, with `std.space.setGrantee`. Directly at the granter, or by a call made for that person through the grantee. | the granter |
| The calling space | A `from` claim in the peer token. The grantee's host sends it. The identity service writes it under its signature, as it does `chain`. App code never sets it. | the token |
| Which space a call reaches | The app names it per call with `$peerSpace` (built, G11). The app keeps C's id in its own data, written by an ordinary op. | the app |
| How a call is made | Who makes the call decides it (owner, 2026-12-15, ask 5). A person's op calls for that person. A call with no person is the service call, made as itself. No mark in the file: the `as itself` mark on a `peer` line is dropped (I4). | the grantee's runtime |

**Stored once.** The grantee deployment keeps no table. This answers "why
is a tenant storing a space externally?": it does not. The app holds an id
in a row of its own, as it holds any id. An id grants nothing.

### 2.2 What each deployment checks

**The grantee**, on a call with no person:

- It sends the call as itself, with `from` = X, the space the call runs in.
- A routine's `each` row may name its tenant at the peer, by a field of
  the row (`peer <name> at <field>`, owner, 2026-12-22, ask 9). It is sent
  as `$peerSpace` is (below, "Routine calls as built").
- Any other names no space: the call goes to the default,
  `ORDO_PEER_<NAME>_SPACE`, exactly as before (ask 10). Naming another is
  refused at the grantee.
- A visitor and a delegated call still name no space (`peer_spaces_allowed`).
- A person's op calls for the person, as today, and never as itself.

**The granter**, in `PeerDoor::decide`, as itself, outside its own space:

1. The token verifies and carries `from`. No `from`: refused, "upgrade the identity service".
2. The op is in a grant marked `as itself`.
3. That grant lists `std.space.setGrantee`.
4. C has a row for this grantee and this `from`, and it is on.
5. C is not erased. The pause gate runs after, as for any caller.

One answer for "no row" and "no such space", as G11 gives a stranger.
The refusal names the fix: "grantee `viewer`, op `publicNotes`: the space
named has not let in calling space `spc_…`. Fix: an owner of that space
lets it in from `viewer`, or at this deployment."

**Letting in, through the grantee.** The grantee has 1 platform op,
`std.peer.setGrantee($peer, $space, $on)`. It stores nothing.

- The grantee checks the caller is owner of X (`owner_only`).
- It calls the granter's `std.space.setGrantee` for that person, in C,
  through `PeerClient`, with `from` = X.
- The granter checks the token, the grant line, and that the person is
  owner of C (the access engine, then `refused_after_allow`). It writes
  the row and announces on `ordo.members`.

**Limits, stated plainly.**

- `from` is the grantee host's word. The granter already trusts that host
  to vouch for a person. `from` is not proof against the grantee itself.
- The grant line trusts the grantee's code to act for any owner of a
  space who signs in to it. The granter cannot tell a click from none.
- An admitted call counts against C's quota. C's owner accepted that.

### 2.3 What the app developer writes, and what the end user sees

| | (a) Default, secure | (b) Seamless |
|---|---|---|
| The granter's file | Nothing new. Or the line, with a click at the grantee. | The line `std.space.setGrantee` in `grant <name> as itself`. |
| The grantee's file | Nothing new. | Nothing new. The service call is a call with no person (I4 dropped). |
| The grantee's page | With the line: a "Connect" screen lists the person's spaces at the granter (`std.person.tenants`). They pick one. | On the owner's first open, code picks the space and calls `std.peer.setGrantee`. No screen. |
| The end user sees | No line: nothing, and no reach. With the click: 1 screen, once, for the owner. | Nothing. |

The same mechanism serves both. Only the caller of the 1 op differs.

### 2.4 The seamless case, step by step, and what is missing

A suite: both apps sign people in through the identity service. Acme signs
up once, at the grantee.

1. Ada signs up at the grantee and gets space X (self-serve, built).
2. The page reads `std.person.tenants` at the granter for Ada. This first
   call signs her up there and starts her tenant C (built, M1 below),
   where `ORDO_PROVISION_SELF_SERVE` is on. The page reads again until C
   shows.
3. The page calls `std.peer.setGrantee(notes, C, on)`. Both deployments
   check Ada. **No "Confirm it's you" is asked (missing, M2 below).**
4. The page writes C's id into a row in X with an ordinary op.
5. ~~Ben, a member of X with no seat in C, opens the app. The page reads
   the row and calls the marked op with `$peerSpace` = C.~~ Dropped with
   I4 (owner, 2026-12-15, ask 5): Ben's op calls for Ben, who has no seat
   in C, and is refused. Only a call with no person is the service call
   the row admits. **A person's click cannot trigger a service read.**

The app developer's own logic chose C in step 3. No end user acted.

| Missing | What the code does today | The smallest thing to build |
|---|---|---|
| M1. No space C for a new person (built, owner 2026-12-15) | Built. A first call for a new person signs them up and calls `Signup::on_sign_in`, the hook a direct sign-in calls. Its setting and hourly limit apply. A person who already owns a tenant gets nothing new. | Done: `peer_door.rs` `person`, tests `a_first_call_*` in `peer_reads.rs`. If the hour's tenants are used, the call is refused naming `ORDO_PROVISION_SIGNUPS_PER_HOUR`; a person known there who owns no space (by the access engine, in memory) is given one on a later call, as every direct sign-in does. A person who owns a space costs no read. |
| M2. The reauth gate | A platform write that `situation_of` does not place asks for a reauth at every level. A call made for a person carries no presence, so it is refused. | Place both ops in `Membership`, beside `share` and `shareLink`: it asks at `High` only (Q2). |

**The honest limit.** On a granter at security level `High`, or where the
deployment owner lists the op in `ORDO_STEP_UP_REQUIRED_OPS`, letting in
through the grantee is refused by name. C's owner then does it at the
granter, with a reauth. That is the secure choice and it is not seamless.
The same holds where C requires a second sign-in step (owner, 2026-12-09).

**What the app developer's code cannot do.** Let X in to a space the
signed-in person does not own. This is the safety property, not a gap: a
tenant's owner in the grantee never reaches a space they do not own.

## 3 · Scenarios

notes is the granter, note_viewer the grantee. Acme owns C in notes.

| Scenario | What happens |
|---|---|
| The same person owns both tenants | Click or silent, the app developer's choice (2.3). If they own 2 spaces at notes, the app needs a rule or a click. |
| Seamless suite | Section 2.4. Letting in works after M1 and M2. A member with no seat in C reads it only through a call with no person; their own click calls for them (I4 dropped). |
| A stranger knows C's id | Names C from their own space Y. No row for Y: refused, same answer as for a space that does not exist. Their `setGrantee` call is refused as a stranger's. Nothing is stored. Each try is recorded in C's stream. |
| A second tenant of the grantee, Y | Y needs its own row, written by an owner of C. X's row never admits Y. C's list shows 2 rows. |
| Turning it off | C's owner sets the row off, at the granter or through the grantee. It answers while C is paused. The next call is refused by name on every replica. The app developer removes the grant line to end it for every tenant. |
| The person who let it in leaves | The row stays. It is the tenant's act, as an invitation is. `by` and the audit log name them. Any owner of C can turn it off. |
| C is erased | Its rows are deleted with it. A call is refused as for a space that does not exist. |
| X is erased | C's row stays and can never be used. Space ids are not reused. C's list shows it until an owner turns it off. Nothing tells the granter. |
| C or X is paused | C paused: the call is refused, `space_paused`. X paused: its members make no calls. |

## 4 · Considered and dropped

- **A second value for a suite, where the 2 deployment owners let spaces in.** App code cannot hold deployment authority, so it was a person typing 2 ids per tenant. With M1 and M2 the first value covers the suite.
- **The granter's file trusts the grantee for every tenant, no rows.** Drops ask 33's list and off switch. Any tenant's owner in the grantee could name any space.
- **A second record at the grantee (`$spacepeers`).** The same fact twice. It adds no check, and the 2 drift when one side turns off or is erased.
- **The granter finds the space from `from`, the app names none.** Needs a lookup, and fails when X is let in to 2 spaces. `$peerSpace` exists. Built once for routines on a wrong ask, then removed (owner, 2026-12-22): see "Routine calls as built".
- **The space is let in when a row appears, with no mark in the file.** The same op changes meaning by data. `myNotes` would go empty.
- **`from` as a header.** Equal trust, but a stolen token is then not tied to 1 calling space, and it needs a new argument through the door.
- **A backend function lets in on the server.** `uses` refuses platform ops and only the `call` wake-up is built. Page code can do it today.
- **A space made at the granter for each calling space, with no owner.** Peer calls as itself are reads. Such a space would stay empty.
- **Different owners for C and X, 2 acts.** Parked until an example needs it.
- **A page per tenant for visitors.** A visitor is always in the grantee's own space and names no space. Out of scope.

## 5 · Facts checked in the code (2026-12-11)

Paths are under `crates/`.

| Fact | Where |
|---|---|
| As itself: a grantable platform op is refused; the op must be in a grant marked `as itself`; any space but the own one is refused. | `ordo-host/src/peer_door.rs:621-646` |
| A first call for a new person counts a `Registration`, signs them up, and calls `on_sign_in` (built 2026-12-15). | `ordo-host/src/peer_door.rs` `person` |
| `on_sign_in` gives a tenant, answers the existing one, and counts against the hour. Its callers are the sign-in route, `retry` and the first call through a grantee. | `ordo-host/src/signin_ops/self_serve_ops.rs:256-294`, `:343-349`; `ordo-host/src/auth/signup.rs:94` |
| An unplaced platform write asks at every level. `Membership` asks at `High` only. `setOrigins` is `AccountSecurity`. | `ordo-signin/src/security_level.rs:207-216`, `:294-299`, `:313-315` |
| A call for a person carries `user_presence_at: None`. As itself skips the engine and `refused_after_allow`, so the erased check is not run. | `ordo-host/src/access.rs:655-683`, `:250-271` |
| The token carries no calling space. Since I1 it does: `from`. | `ordo-identity/src/peer_token.rs` `FROM_CLAIM`, `PeerClaims::from` |
| `GRANTABLE_PLATFORM_OPS` is 1 read about 1 person. `platform_op_shape` writes that 1 shape. | `ordo-peer/src/grantee_grants.rs:79-92` |
| `PeerClient::call` already sends a write as a `POST`. | `ordo-peer/src/peer_client.rs:1088-1125` |
| `$spaceorigins` is 1 table with a `space` column. Other replicas re-read it on a timer. | `ordo-signin/src/tenant_origins.rs:18-21`, `:38-43` |
| A pause is announced on `ordo.members`. The gate runs after the door's access check. | `ordo-host/src/pause.rs:33-44` |
| A visitor's call runs only in the own space. A visitor and a delegated call name no peer space; a signed-in person may. | `ordo-api/src/router.rs:1773-1790`, `:1878-1879` |
| note_viewer's file lists `std.person.tenants` in its `peer` block. Its externals are reads. | `examples/note-viewer/viewer.ordo:22-26` |
| "Permission is never space to space" is in the section on a person's call. | `docs/definition-language.md:2689-2691` |

**Still unverified.**

- The owner's words for asks 24 and 33. The board was not read in any pass.
- ~~That the pause gate has no branch for a peer caller.~~ Checked in I2: `pause::gate` takes the op and the space only.
- ~~That `ordo_signin::enrolment::record` fits the 2 audit acts.~~ Checked in I2: it records both, as it records `origins-set`.
- The engine's reauth refusal (`ordo-identity/src/access.rs:1621`). Seen by search, not traced.
- How long a new tenant takes to show in `std.person.tenants`.
- `scripts/layers.mjs` was not run.

## 6 · Increments

Sizes per AGENTS.md "Sizing work". The pace is set by CI (about 12 minutes
a run), the e2e rounds on `bleeding`, and the owner's 5 answers. I1 can
start now. I2 to I6 wait for Q1, Q2 and Q3.

| # | Builds | Guarded by | A regression looks like | Size |
|---|---|---|---|---|
| I1 | The `from` claim: the grantee sends it, the identity service writes it. Nothing reads it yet. **Built** (branch `fed-from-claim`), see below. | `federation_exchange.rs`, `peer_token` unit tests | A token for X accepted with another `from`; a token with no `from` reaching a tenant | S |
| I2 | The granter's list: `$spacegrantees`, `std.space.setGrantee`, `std.space.grantees`, the `Membership` placement, the op as a grantable write, the 2 audit acts, rows deleted at erasure, off answers while paused. **Built** (branch `fed-grantee-list`), see below. | `peer_grantees.rs`, `exit_ops.rs`; planned in `peer_door.rs`: a non-owner refused; no grant line refused by name; the act for a person works at `Standard` and is refused at `High` | A row written for a person who is not owner; a reauth asked at the default level | M |
| I3 | The door's check: the let-in set beside memberships, refreshed by `ordo.members`; the branch in `decide`; the erased check; `RecordedDecision::GranteeNotLetIn`; `from` on the allowed record; `callersOf`. **Built** (branch `fed-door-check`), see below. | `peer_door_check.rs`: own space unchanged; no row refused; X's row does not admit Y; off refuses on a second replica; no row and no such space answer alike | A call reaches a tenant with no row; the own space starts needing a row | M |
| I4 (dropped) | ~~The `as itself` mark on a `peer` line.~~ Dropped (owner, 2026-12-15, ask 5): who makes the call decides it. A routine's call has no person and is the service call; a person's op calls for that person. The limit: a person's click cannot trigger a service read. | none | | |
| I5 | The grantee's `std.peer.setGrantee`: owner gate, 1 call through `PeerClient`, nothing stored. An SDK helper. **Built** (branch `fed-grantee-relay`), see below. | `peer_reads.rs`, 2 deployments: a member who is not owner refused; a stranger's try writes nothing | A row written when the granter refused; a second error type | S |
| I6 (built) | M1: the first call for a new person runs `on_sign_in`. | `peer_door.rs`: `on-signup` gives a tenant; `off` gives none; the hourly limit holds | A tenant made with self-serve `off`; 2 tenants for 1 person | S |
| I7 | The example and e2e (2.4 as click-and-expect, plus the stranger and turning off). **Built** (branch `fed-i7-example`), see below. Docs: `definition-language.md` "Which space at the granter", the glossary's federation entry, `plan-federation-grants.md`. | note-viewer e2e, 1 new project | The e2e passes without reaching its steps | M |
| I8 | The console's Grantees screen for a tenant: the list, on and off. **Built** (branch `fed-i8-console-grantees`), see below. | console tests | An owner cannot turn a row off | S |

About 7 sessions and 9 CI rounds. I5 and I6 fit 1 session.

**I1 as built.**

- The calling space is the executor's own space, `ordo_exec::Executor::space`, the one every statement of the call is confined to. It is no request parameter or header. `peer_reads::serve` takes it and puts it on every `Fetch` as `from_space`: a plain read, a batched ref and a guard's read inside a write (`BlockingTx::calling_space`).
- `DoorReads::fetch` asks for the token with `PeerClient::token_from`, which sends `ordo_space`. `PeerClient::token` sends none; it serves `std.peer.grant`, made outside any space.
- No token cache exists. A token is minted per fetch and dropped with it, so one made for space X is never used for Y. A cache added later must be keyed by the calling space.
- The identity service (`exchange.rs` `from_of`) checks the shape with `principal::well_formed_space`, moved down from `ordo-api` so both read one rule. Malformed: `bad_request`, naming `ordo_space`, no token. None sent: no `from`.
- The granter parses `from` into `PeerClaims.from`. A signed `from` that is not a space id is refused as malformed. Nothing else reads it.
- Mixed releases. A new grantee with an old service: the old service ignores `ordo_space`, the token has no `from`, calls work as before. An old grantee with a new service: it sends none, the token has no `from`, calls work as before. I3 refuses a call that needs `from` and has none.
- Tests: `ordo-identity` `peer_token` (`a_calling_space_is_one_well_formed_space_id`, `the_from_claim_is_read_when_present_and_absent_stays_absent`); `ordo-identity-service/tests/federation_exchange.rs` `the_calling_space_is_written_as_from_under_the_signature`; `ordo-host/tests/peer_reads.rs` `each_calling_space_gets_its_own_from_and_a_request_cannot_set_it`.

**I2 as built.**

- The table and its ops: `crates/ordo-peer/src/space_grantees.rs`. `$spacegrantees` (`space`, `grantee`, `from`, `on`, `by`, `at`), keyed by the first 3, made at boot beside `$spaceorigins` (`ordo-host/src/runtime/door.rs` `platform_ops_for`). Turning off a space never let in writes nothing.
- The arm: `ordo-host/src/platform_ops/dispatch.rs` `space_grantees`. It reads the grantee from `$agent` (`peer_door::grantee_of`) and the calling space from a new reserved key, `$peerFrom` (`ordo_api::PEER_FROM_PARAM`), which the router fills from `AccessChecker::peer_from` beside `$chain`. Through a grantee, the row's grantee and `from` must be the token's; a token with no `from` is refused, naming the upgrade.
- The owner gate: `owner_only` lists `std.space.setGrantee`; `std.space.grantees` takes the default, managers and owners.
- The placement: `setGrantee` in `Membership` (`ordo-signin/src/security_level.rs`). Through a grantee at `High`, the engine's step-up denial is named in `IdentityAccess::peer_refused`.
- The grantable write: `GRANTABLE_PLATFORM_OPS` holds `std.space.setGrantee` with its shape. `PeerDoor::decide` takes it only from a grant marked `as itself`, and the refusal names the line and the grant.
- The audit acts: `grantee-let-in` and `grantee-turned-off`, through `ordo_signin::enrolment::record`, at deployment scope and mirrored to the tenant, as `origins-set` is. Only a change is recorded.
- Paused: both ops are in `answers_while_paused`; letting in is refused by `pause::held`, the gate's refusal split out.
- Erased: `space_grantees::forget`, called by `ExitOps::delete` after the registry is marked.
- A change is announced on `ordo.members`. Nothing listens for it yet: the in-memory set is I3's, beside the memberships it is refreshed with.
- Found on the way: `SwappableAccess`, the served door, did not pass `peer_chain` on, so a peer call's chain never reached the executor on a real server. It does now, with `peer_from`.
- Tests: `ordo-host/tests/peer_grantees.rs` (`an_owner_lets_a_calling_space_in_turns_it_off_and_on_and_each_act_is_recorded`, `only_the_owner_writes_the_list_and_another_tenants_list_is_never_seen`, `no_reauth_is_asked_at_the_default_level_and_one_is_at_high`, `through_the_grantee_a_person_lets_in_only_the_space_they_call_from`, `on_a_paused_space_a_row_is_turned_off_and_none_is_let_in`); `exit_ops.rs` `deletion_needs_the_spaces_own_id_and_then_ends_the_space`; the unit tests in `space_grantees.rs`.

**I5 as built.**

- The op: `std.peer.setGrantee($peer, $space, $on)`, a write in `ordo-peer` `peer_uses.rs` (`SET_GRANTEE`), spec in `ordo-host/src/peer_ops.rs`. It runs in the space the person is in, so `platform_ops/dispatch.rs` `peer_set_grantee` takes it before the home-space check of `PeerOps::execute`.
- The owner gate: `gates.rs` `owner_only` already lists every `peer_ops::OPS` name. No new check. A member who is not an owner, and a stranger, are refused at the door and the granter is never asked.
- The call: `DoorReads::set_grantee` (`ordo-peer/src/peer_reads.rs`). It finds the person's id at the identity service with the same lookup a peer read uses (`subject_of`, split out of `subject`), mints a token for that person with `from` = the space the call runs in (`token_from`), and makes 1 `POST` of the granter's `std.space.setGrantee` through `PeerClient::call_with`, in `$space`. The body is the grantee (this deployment's handle), `from` and `on`. The granter checks both against the token, as I2 does.
- Nothing is stored here. A granter's refusal is a `PeerClientError::GranterRefused`, turned into the door's answer by `to_exec_error`, the one edge. No second error type.
- The placement: `("std.peer", "setGrantee")` is `Membership` in `security_level.rs`, beside the granter's `setGrantee`. Unplaced, `std.peer.*` is `Deploying`, which asks at `High` too; the placement names the op for what it is.
- The SDK: `std.peer.setGrantee` in the platform op table of `clients/ordo-react/src/platform.ts`, beside `std.space.share`. The app names it with `withPlatformOps` and calls it with `useCommit`.
- Tests: `ordo-host/tests/peer_set_grantee.rs`, 2 deployments over a real identity service (`the_owners_call_writes_the_row_at_the_granter_and_turns_it_off`, `a_member_who_is_not_owner_and_a_stranger_are_refused_and_write_nothing`, `the_granters_refusal_comes_back_and_nothing_is_stored`); `ordo-react` `platform.test.ts` `the grantee op`.
- Not decided here: whether `$peer` must be a peer the program declares. It is read from the deployment's settings (`ORDO_PEER_<NAME>_URL`), as the key ops are.

**I3 as built.**

- The set: `ordo_peer::space_grantees::LetIn`, the rows that are on, one per replica, held by `PeerDoor` (`let_in`, `reload_let_in`). `SpaceGrantees::with_let_in` puts each change into it as it is written, so the replica that wrote it holds it at once.
- Refreshed with the memberships: `runtime/access.rs` `rebuild_access` reads it again first. Both `ordo.members` (`deploy_listener.rs` `members_changed`, which I2's change already announced) and the access refresh tick run that rebuild. `assemble.rs` reads it once at boot. A failed read keeps what is held, as a failed read of the memberships does.
- The branch: `PeerDoor::decide`, as itself, outside the own space. No `from`: refused naming the upgrade. No row on: `not_let_in`, recorded `GranteeNotLetIn`, with one text that names no space. A row: `PeerDecision::LetIn`.
- What only the door knows: `IdentityAccess::peer_decision`, read by both `check_peer` and `peer_refused`. An erased space gets `not_let_in`. An op that asks a reauth (`step_up_in`) is refused by name, recorded `StepUpRequired`, unless `peer_door::LET_IN_PASSES_REAUTH` (false, pending the owner; the 1-line change). The second sign-in step is not asked.
- The record: `TokenFacts.from`, the calling space, on the subject of a let-in call, admitted or refused. It is security stream subject tag 3, so every earlier entry keeps its bytes (`ordo-secevent/src/chain.rs`). The security record JSON shows it as `session.from`.
- `callersOf`: `PeerDoor::let_in_callers`, the rows held that are on and whose grantee has the op in a grant marked `as itself`. Rows `grantee:<handle>`, via `let-in`.
- Found on the way: an op reachable as itself never asks a reauth today. `ORDO_STEP_UP_REQUIRED_OPS` and the levels apply to platform ops only, and no platform op answers as itself in a tenant. The reauth branch guards a future op; its test tells the engine an app op asks one.
- Step 0, the routine path, traced for ask 5 (built since, below). A routine cannot make a peer call today. Its run (`ordo-host/src/routines.rs` `RoutineRunner::handle`) writes through `Executor::platform_write`, which passes no peer client (`ordo-exec/src/lib.rs` `platform_write`, `attempt(.., None, ..)`). A guard or body that reads a peer is refused, "this write path serves no door reads" (`BlockingTx::serve_peers`). An `each` routine plans its read without serving peers at all (`ordo-write/src/routine.rs` `run_each_on`). What is missing: the runner passes a `PeerWrite` with no caller, no chain and no spaces (the host has the client: `Deployment::peer_reads`), `platform_write` takes it, and `run_each_on` calls `serve_peers` before planning. Then the call goes as itself, `from` = the routine's tenant, to the default space. A routine still names no space: it reaches C only where `ORDO_PEER_<NAME>_SPACE` is C. Not built here: it is the grantee's side, and needs its own test of a routine reading a peer.
- Tests: `ordo-host/tests/peer_door_check.rs` (`the_own_space_needs_no_row_and_a_tenant_admits_only_the_calling_space_it_let_in`, `no_row_another_calling_space_an_erased_space_and_no_such_space_answer_alike`, `a_row_turned_off_refuses_on_a_second_replica`, `an_op_that_asks_for_a_reauth_is_refused_to_a_let_in_service_by_name`, `a_call_for_a_person_is_unchanged_and_a_row_lets_no_person_in`, `the_served_door_passes_a_peer_calls_chain_and_calling_space_to_the_executor`); `ordo-secevent` `a_let_in_calls_space_is_tag_3_and_decodes_back`. The granter harness moved to `tests/peer_support/list_granter.rs`, shared with `peer_grantees.rs`, and now serves through `SwappableAccess`.
- The second-replica test reads the list as the rebuild does (`reload_let_in`); it does not drive the `ordo.members` listener itself.

**Routine calls as built** (owner, 2026-12-22, ask 8: a routine uses the same token machinery as any call, with no person, and carries its space as `from`. Asks 9 and 10: the tenant it calls is the app's to provide; none named is the default space).

**Why the first build was changed.** It answered a wrong ask: the granter worked out the tenant from its list when a routine named none. That contradicted the ruling of 2026-12-06 ("it is provided by the application, no different than what we normally do") and "Considered and dropped" above. 2 facts are kept apart now:

- Who may come in is a permission. It stays at the granter: the tenant's list, checked by I3's branch in `PeerDoor::decide`.
- Which tenant to call is an address. The caller provides it.

Removed: `AccessChecker::unnamed_space`, `PeerDoor::unnamed_space`, `several_let_in`, `LetIn::letting_in`, `UnnamedSpace`, `DoorRefusal::LetInBySeveral`, the router's branch, and `RecordedDecision::GranteeLetInBySeveral`. Tag 74 was never on `bleeding` or `main`, so no recorded entry carries it. The grantee's `found_no_tenant` went with them.

- The grantee. `RoutineRunner::run` (`ordo-host/src/routines.rs`) writes through `Executor::platform_write_served` with `PeerWrite::routine`: no person, no chain, no space named for the run, `routine` set. `platform_write` is that call with `None`. The same `BlockingTx::serve_peers` and `peer_reads::serve` a person's write uses serve it.
- The form: `each -> peer <name> at <field>` (`ordo-syntax` `PeerAt`, `RoutineDecl::peer_at`). The compile checks: the peer is declared (`ordo_schema::routine::check`); the field is in the row and `text` (`ordo_plan::each::row_spaces`, called by `check_op`). Each is `invalid_routine`, by name. In a plain body the line is refused at parse: there is no row.
- At run time `run_each_on` (`ordo-write/src/routine.rs`) resolves the same `row_spaces` and calls `WriteDb::serve_peers_at`. `peer_reads::serve` adds the field to the probe, groups each joined peer's refs by the tenant their row names, and sends 1 batched call per tenant with `Fetch::space` set. A null field: no ref is sent, and the row is skipped before its writes; the runner logs the count. The peer read as the pipeline's own source is refused by name.
- `DoorReads::fetch` (`ordo-peer/src/peer_reads.rs`) refuses a named space on a call as itself unless `Fetch::routine`. Only a routine's row sets it; a routine has no `$peerSpace`. The granter's refusal is told with the tenant, the calling space and the fix (`in_row_space`).
- A routine that names none: `Fetch::space` is `None`, so `Granter.space` stays `ORDO_PEER_<NAME>_SPACE`, exactly as any call as itself.
- An `each` body is served before it is planned (`ordo-write/src/routine.rs` `run_each_on`).
- The token is asked `as itself` with `from` = the tenant the run is in (`token_from`).
- The granter: nothing new. A call as itself that names tenant C with `from` X is admitted only when C's list lets (grantee, X) in (I3). Otherwise `GranteeNotLetIn`, one answer for no row, a row off, and no such tenant.
- Found on the way: an `each` run's own limit (`ORDO_ROUTINE_EACH_MAX_ROWS` + 1, 501 by default) was going to the granter as a `take`, past its `ORDO_REFINE_MAX_LIMIT` (200). The peer is now served before that limit is set, so the granter is read in pages, bounded by `ORDO_PEER_READ_MAX_ROWS`.
- A tenant that refuses (owner, 2026-12-24, Q8): the door answers `GranteeNotLetIn` as its own class, `tenant_not_let_in` (`AccessChecker::peer_refused`). `in_row_space` keeps it as `PeerReadFail::TENANT_NOT_LET_IN`; `peer_reads::serve` reads nothing there and answers the tenant; `run_each_on` skips its rows as it skips a null field, and the runner logs the count, the peer and the fix. Every other refusal, and `peer_unavailable`, still fails the run. With every tenant refusing, every row is skipped and the run succeeds.
- A row sees only rows read in the tenant it named. Each served row carries its tenant (`$tenant`), and the join's `ON` adds `$tenant = <the row's field>` (`peer_reads::join_by_tenant`). 2 tenants may hold the same key. A person's call is not touched.
- Tests: `ordo-host/tests/peer_routine_calls.rs` (`each_row_names_its_tenant_and_the_granter_decides_from_its_list`, `a_row_joins_only_the_rows_of_the_tenant_it_named`, `a_routine_that_names_no_tenant_reads_the_default_space`, `only_a_routines_row_names_a_space_for_a_call_as_itself`, `one_tenant_of_3_refusing_skips_its_row_and_serves_the_rest`, `a_granter_that_is_down_still_fails_the_run`, `a_refusal_of_the_whole_call_still_fails_the_run`); `ordo-conformance/tests/routine_peer_at.rs` (the form and its 3 compile errors); `ordo-syntax/tests/routine_peer_at.rs` (the parse); `clients/ordo-cdk/test/routine.test.ts` (`peerAt`). The runner is driven run by run (`RoutineRunner::run`), not by the supervisor.

**I7 as built.**

- The example: note_viewer's pinned notes (`examples/note-viewer/viewer.ordo`). A tenant of note_viewer is a team. `pins` holds `tenant`, the id of a tenant at notes v2, and `note`, a ref to `published`. The page writes both with `pinNote`.
- The page lets the team in at the picked tenant, or turns it off, with `std.peer.setGrantee`, called in the team's space. It takes pinnable ids from `publicNotesIn`, a read of `published` for the person in that tenant.
- The routine `readPins` (`every 10s`) reads `note.title` and `note.body` with `each -> peer notes at tenant`, and writes them and `seen`.
- notes v2's grant adds `std.space.setGrantee`; so do notes v3 and the e2e fixtures, so a later apply does not drop it.
- The e2e: project `service`, `tests/service/pinned-notes.spec.ts`. Let in and read; a tenant that never let the team in, skipped while the other is read on 2 later runs; turned off, then a new title at notes v2 never shows. It waits for the routine's clock. Local run: 18 passed, 0 failed.
- Not built as 2.4 writes it: the tenants at both deployments are made by the developers (`ordo space create --owner`), not by self-serve (steps 1 and 2); the page lets in with a press, not silently (step 3).
- Found on the way: a ref to an external checks the id's prefix only. An id read through `entries` (`myNotes`) is refused as a `published` ref, `not_found`. The page reads ids from `published` itself.

**I8 as built** (owner, 2026-12-24, ask 13: "Make it implicit").

- The implicit op: a grant marked `as itself` grants `std.space.setGrantee`
  with no line. `ordo_peer::grantee_grants::expand` is the one place it is
  added (`WITH_AS_ITSELF`). Naming it is still legal. A grant without the
  mark never gets it. The plan lists it as "comes with `as itself`";
  `std.peer.grant` and `std.deployment.versions` name it in
  `comesWithAsItself`. notes v2, v3 and the e2e fixtures no longer name it.
- The console's reach: `std.space.grantees` and `std.space.setGrantee`
  join `console_keys::TENANT_OPS_OPEN`. The door still checks the
  deployment owner's role in the tenant: manager or owner to read, owner
  to change (`platform_ops::owner_only`).
- The routes: `GET grantees?tenant` and `POST grantees/set`
  (`ordo-console/src/server/shares.rs`), through the one door client, with
  the touch at the deployment. A change is on the console's audit log as
  `grantees.set`.
- The screen: `clients/ordo-console-web/src/screens/Grantees.tsx`. The
  list, a confirmation before turning off, turning on. A manager sees the
  list and no switch, with the fix named.
- Tests: `ordo-console/tests/shares.rs`
  (`a_tenants_grantees_show_with_a_touch_and_only_where_the_owner_holds_a_role`,
  `an_owner_turns_off_a_row_someone_else_set_and_on_again`); the console
  e2e project `grantees`, over the stand-in door
  (`tests/support/shares_door.rs`); `ordo-peer` `grantee_grants`
  `the_let_in_op_comes_with_as_itself_and_naming_it_means_the_same`;
  `peer_grantees.rs` and `peer_set_grantee.rs` (no line, and a grant
  without the mark).
- Not built: a manager-only case in the console tests. The stand-in door
  gives the deployment owner only the owner role; the real owner-only rule
  is tested in `peer_grantees.rs`.

**Reuse (rule 11).** Called, never copied:

- `PeerDoor::decide`, `AccessChecker::check_peer`, `peer_refused`: the one decision, record and error edge. The direct route and the route through the grantee end in the same `std.space.setGrantee`.
- `owner_only` (`platform_ops/gates.rs`) for both ops. `situation_of` for the placement.
- `Signup::on_sign_in` for M1, with its limits.
- `$peerSpace` and `withPeerSpace` for naming the space. No second way.
- `PeerClient` and `PeerClientError` (rule 9). No new error type.
- `ordo.members` and `AccessRefresh` for replicas. `refused_after_allow` and `erased` for the space's state. `well_formed_space` for `from`, checked at the granter's door.
- `GRANTABLE_PLATFORM_OPS` documented itself as reads about 1 person. I2 rewrote that note when it added the write.

**Layers (rule 12).** No crate reaches up. No `up = {…}` is expected.

| Crate | Layer | Gets |
|---|---|---|
| `ordo-syntax`, `ordo-schema`, `ordo-plan` | foundation, language | `PeerAt` and its checks (ask 9); the `as itself` mark was dropped (I4) |
| `ordo-identity` | service | `PeerClaims.from` |
| `ordo-signin` | service | the `Membership` placement |
| `ordo-peer`, `ordo-exec` | service | `from` on the token ask; the `$spacegrantees` store; the let-in set (`LetIn`) |
| `ordo-secevent` | service | `GranteeNotLetIn`; `TokenFacts.from`, subject tag 3 |
| `ordo-identity-service`, `ordo-host`, `ordo-console` | host | the claim written; the 3 ops, the check, the hook call; the console's reach; the screen's routes |

## 7 · Open questions for the owner

Each was to be one board ask. They are on the board, task
`federation-service-calls-past-own-space`, and are ruled there
(corrected 2026-12-29).

- **Q1.** May a tenant's owner let a calling space of another deployment
  in to their space, for calls made as itself? This is an exception to
  "Permission is never space to space", which was written for a person's
  call. Recommendation: **yes**, only for ops the granter's file opens
  `as itself`, only when that file adds the opt-in line, and only by an
  owner of the space. The line trusts the grantee's code to act for any
  owner who signs in to it; the docs say so.
- **Q2.** Does letting a calling space in ask for a reauth at the default
  security level? If it does, it cannot be done silently, or through the
  grantee at all. Recommendation: **no, place it with `share` and
  `shareLink` (`Membership`)**. It gives lasting read access to chosen
  data, as a share link does. It asks at `High`, and a deployment owner
  can require it by setting.
- **Q3.** On a granter whose self-serve setting gives a tenant at sign-up,
  does a person's first call through a grantee give them one too?
  Recommendation: **yes**, under the same hourly limit. Without it the
  suite case needs the person to open both apps. **Ruled yes, 2026-12-15**
  ("Only setup a tenant if that app is setup in that fashion"): built.
- **Q4.** A space that requires a second sign-in step: does it answer a
  call as itself from a calling space its owner let in? Recommendation:
  **yes**. The owner let the caller in and there is no person to ask.
  Letting in through the grantee stays refused there.
- **Q5.** May a `peer` line carry the mark `as itself`, so a signed-in
  person's call is made as the deployment? **Ruled no, 2026-12-15**: who
  makes the call decides it. I4 is dropped.

- ~~**Q6.** A routine that names no space and no tenant let in.~~ Gone
  with the granter's lookup: ruled 2026-12-22, ask 10, a routine that
  names no tenant reads the default space.
- ~~**Q7.** Several tenants let the same calling space in.~~ Gone with
  the lookup: the row names 1 tenant, and the granter checks only it.
- ~~**Q8.** One row of an `each` routine names a tenant that refuses it.~~
  Ruled 2026-12-24, "yes": that row is skipped and logged, and the rest
  are served. Built on PR 217.

Housekeeping, not a question: board task `peer-spaces-tied` looks
superseded by this plan. Check it against the board when Q1 is answered.
