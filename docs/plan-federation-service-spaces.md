# Service calls past the own space: a plan

Status: **plan only, nothing built** (2026-12-10). Parked work from board task
`federation-build-5-choices-from-steps`, asks 24, 33 and 34.

**Summary.**
1. Today a call as itself (no person) reaches only the granter's own space.
2. This plan lets a tenant in the granter deployment let a consumer in, as runtime data, never in the file.
3. A tenant in the consumer deployment stores which space in the granter deployment its service calls go to.
4. With nothing stored, every call behaves exactly as today.
5. Four increments (S, M, M, M), about 3 to 4 agent sessions and 5 CI rounds, proved by a note_viewer e2e.

**Words.** The granter and the consumer are deployments (glossary). Neither word names a tenant. "A tenant in the granter deployment" is one tenant among the spaces that deployment serves; "a tenant in the consumer deployment" likewise. "The calling tenant" is the tenant in the consumer deployment that a service call is made for.

## 1 · What the owner ruled, and what is proposal

Quoted from the board answers only.

| Ask | The owner's words | What it settles |
|---|---|---|
| 24 | *"correct - the TLDR is you can't hardcode dynamic data, it makes no sense."* (2026-11-30) | No tenant, space or person is named in the definition file. The `as itself` grant lists ops, the same for every tenant. |
| 33 | *"A tenant cannot add a deployment... unless you mean something else. check glossary"*, then *"yes. But these should also be left in the audit logs no?"* (2026-12-06) | Each tenant keeps a list of consumers it has let in, on or off, apart from members. Letting in, removing and each such call go in the audit log. |
| 34 | *"Go ahead. Proceed"*, recorded as: a service call stays in the deployment's own space until an example needs more; ask 33's list is built then. | The work is parked until an example needs it. |

Everything below that is not in this table is **the plan's proposal**.
In particular, ask 34's own suggestion (one stored link per tenant and
peer) was not itself ruled: the recorded answer parks it. Section 7 puts it
back as a question.

Wording, per ask 33: a tenant does not add a deployment. Its owner lets in a
**consumer handle** that the granter's file already grants `as itself`.
No member row and no role are made. A service call stays a service call.

## 2 · Where it stands today

- The granter's door decides in `PeerDoor::decide`
  (`crates/ordo-host/src/peer_door.rs`). As itself, the op must be in a grant
  marked `as itself`, and `home != Some(space)` is refused: "a call as itself
  reaches only this deployment's own space".
- `AccessChecker::check_peer` (`crates/ordo-host/src/access.rs`) records every
  allowed and refused peer call in the space's security-event stream
  (`Recorder::observe`, `Recorder::deny`). As itself it skips the access
  engine: there is no member to check.
- The consumer picks the space in `DoorReads::fetch`
  (`crates/ordo-peer/src/peer_reads.rs`). With no person, a `$peerSpace` other
  than `ORDO_PEER_<NAME>_SPACE` is refused before the call (G11).
- The token (`PeerClaims`, `crates/ordo-identity/src/peer_token.rs`) names the
  consumer handle and the chain. It does not name the calling tenant.
- note_viewer's public list already calls notes v2's `publicNotes` as itself,
  in notes v2's own space (`examples/note-viewer/README.md`).

## 3 · The design

### 3.1 The granter: a tenant lets a consumer in

- A new platform table in each space's own database, proposed
  `$consumeradmission`: `space`, `consumer` (the handle), `from` (the
  calling tenant, section 3.3), `on`, `by`, `at`.
- Changed only by platform ops, so every change is a command:
  - `std.space.setConsumer($consumer, $from, $on)`: tenant owner only
    (proposal; question Q3).
  - `std.space.consumers`: the list, for the tenant owner and managers.
- The door's check, as itself, in a space that is not the own space:
  1. The op is in a grant marked `as itself` (unchanged).
  2. The tenant has a row for this handle and this `from`, and it is on.
  3. The space's own state checks pass: erased, paused, second step
     (`refused_after_allow`, reused). An op that needs a second step is
     refused, as for a capability token.
- The own space keeps today's rule. `std.peer.*` ops stay own-space only.
- `std.space.callersOf` lists each consumer let in, with the ops its grant
  opens. The glossary promises that query is exhaustive.

### 3.2 The consumer: which space in the granter deployment a service call goes to

- A new platform table in the calling tenant's own database, proposed
  `$peerspacelink`: `space`, `peer`, `granter_space`, `by`, `at`.
  The name `$peerlink` is not reused: G8 removed a table of that name.
- Ops: `std.space.setPeerSpace($peer, $space)` (empty clears it) and
  `std.space.peerSpaces`. Tenant owner only (proposal).
- `DoorReads::fetch`, with no person: the link for (this tenant, this peer)
  if one is stored, else `ORDO_PEER_<NAME>_SPACE`, as today.
- `$peerSpace` stays refused for a call with no person. The app cannot steer
  a service call; only the tenant owner's stored link can.
- The granter still decides. A link to a space that has not let this consumer
  in is refused there, by name.

### 3.3 Why the admission names the calling tenant

A space id is public (glossary, **tenant**). If a tenant in the granter deployment let in the
handle alone, any tenant of that consumer could store a link to it and read
its data. So the granter's row names the calling tenant too (`from`).

- The token carries it. The consumer sends its tenant as `ordo_space` at the
  token endpoint; the identity service writes it as a claim under its
  signature, as G3 did for `ordo_chain`.
- The granter trusts the consumer's host for it, as it already trusts the
  consumer to vouch for a person (`plan-federation-grants.md` §7, the session
  statement). App code never sets it.
- A token with no such claim (an older consumer) matches no row. It is
  refused, naming the release that sends it.
- Proposal; question Q1.

### 3.4 The audit log (ask 33)

| Act | Where it is recorded | Through |
|---|---|---|
| A tenant lets a consumer in, or turns it off | The stream of that tenant in the granter deployment and the deployment's | `ordo_signin::enrolment::record`, acts `consumer-let-in`, `consumer-turned-off` |
| A tenant in the consumer deployment stores or clears a link | The calling tenant's stream | the same writer, act `peer-space-linked` |
| Each admitted service call | The stream of that tenant in the granter deployment | `check_peer`'s existing `allowed`, its subject gaining `from` |
| Each refused service call | The stream of that tenant in the granter deployment | `check_peer`'s existing `deny`, a new `RecordedDecision::ConsumerNotLetIn` |

The new decision is a new fact, not a copy: a tenant owner can count calls
refused for want of their consent apart from calls the file never granted.

### 3.5 Refusals name the fix

- Granter, not let in: "consumer `viewer` from tenant `spc_…` is not let in
  to this space. Fix: this tenant's owner calls `std.space.setConsumer`
  (viewer, spc_…, on), or the console's Consumers screen".
- Granter, turned off: the same, saying it was turned off, by whom and when.
- Consumer, link to a space that refused: the granter's message, with the
  peer, the linked space and "Fix: this tenant's owner changes
  `std.space.setPeerSpace`, or a tenant in the granter deployment lets this consumer in".
- Granter, old token: "the token names no calling tenant. Fix: upgrade the
  consumer to Ordo <release>".

### 3.6 Secure by default

- No admission row anywhere: every service call is decided as today.
- No link stored: every service call goes to the setting's space, as today.
- Off is the same as absent. Removal takes effect on every replica through
  the path member changes take (section 4).

## 4 · Reuse, not rewrite (AGENTS.md rule 11)

The build calls these and copies none of them:

- `PeerDoor::decide` and `AccessChecker::check_peer`: the one decision and
  the one place calls are recorded.
- `AccessChecker::peer_refused`: the door's one error edge for a peer.
- `refused_after_allow`: erased, paused and second-step checks.
- `ordo_signin::enrolment::record`: the tenant-mirrored audit act.
- `refresh_access` and the control database's `ordo.members` announcement
  (`signin_ops/member_ops.rs`): how a change reaches the engine on every
  replica.
- `engine_from_directory`: reads every space's database at boot; the
  admission rows are read beside `members`.
- The member ops' owner gate and `well_formed_space` for `$from` and
  `$space`.
- `PeerClient` and `PeerClientError::GranterRefused` (rule 9: one client,
  one typed error). No new error type on the consumer.
- `DoorReads::fetch`'s space choice and `peer_client::space_env`.

## 5 · SOLID, and the layers (rule 12)

- **Single responsibility.** Four units, each with one job:
  the admission list (store and ops), the space link (store and ops), the
  grant check (`decide`, unchanged in purpose), the audit (the recorder).
  None reads another's table.
- **Open/closed.** `decide` today takes `home: Option<&str>`. It takes a
  small `ServiceReach` instead, asked only for a call as itself outside the
  own space. The own-space rule and the admission rule are two links of one
  chain. Callers of `decide` change once, in `access.rs`; no op changes.
- **Liskov.** Every `ServiceReach` answers the same question the same way:
  reached, or refused with a reason. A test double (always home only) gives
  today's behaviour, and the existing `peer_door.rs` tests run against it.
- **Interface segregation.** `ServiceReach` has one method,
  `reaches(space, consumer, from) -> Result<(), String>`. The door needs
  nothing else of the engine.
- **Dependency inversion, move first.** The admission set is runtime access
  state, so it moves down into `AccessEngine` (`ordo-identity`, service),
  beside memberships, with `admit`, `turn_off`, `admits`. The host's
  `AccessChecker` implements `ServiceReach` over it. No crate reaches up and
  no `up = {…}` exception is needed.

| Crate | Layer | Gets |
|---|---|---|
| `ordo-identity` | service | `AccessEngine` admission set; `PeerClaims.from` |
| `ordo-identity-service` | host | writes the `from` claim from `ordo_space` |
| `ordo-peer` | service | `ordo_space` on the token ask; the link in `DoorReads::fetch` |
| `ordo-exec` | service | `Fetch.from_space`, the tenant the read runs in |
| `ordo-secevent` | service | `RecordedDecision::ConsumerNotLetIn` |
| `ordo-host` | host | the tables, the 4 ops, `ServiceReach`, engine loading |

## 6 · Increments

Sizes per AGENTS.md "Sizing work". The pace is set by CI (about 12 minutes a
run), the e2e rounds on `bleeding`, and the owner's answers to section 7.

| # | Builds | Crates (layer) | Tests that guard it | A regression looks like | Size |
|---|---|---|---|---|---|
| S1 | The token names the calling tenant: `ordo_space` at the token endpoint, the `from` claim, `PeerClaims.from`, the token cache keyed by it. Nothing reads it yet. | `ordo-peer` (service), `ordo-identity` (service), `ordo-identity-service` (host) | `federation_exchange.rs`: the claim is written, a malformed one refused, absent stays absent; `peer_token` unit tests | A token for tenant A reused for tenant B; an old consumer's call refused before S2 | S |
| S2 | The granter's admission list: table, `std.space.setConsumer`, `std.space.consumers`, the engine set, `ServiceReach`, `ConsumerNotLetIn`, the audit acts, `callersOf`. | `ordo-identity`, `ordo-secevent` (service), `ordo-host` (host) | `peer_door.rs`: home unchanged; tenant refused with no row; let in, then allowed; tenant A's row does not admit tenant B; off refuses at once on a second replica; a paused tenant refuses; audit rows for let in, off, allowed, refused. `ordo-identity` unit tests for the set | A service call reaches a tenant with no row; `from` ignored; a removal waits for a restart; the own space starts needing a row | M |
| S3 | The consumer's link: table, `std.space.setPeerSpace`, `std.space.peerSpaces`, `Fetch.from_space`, the space choice in `DoorReads::fetch`, its audit act. | `ordo-exec`, `ordo-peer` (service), `ordo-host` (host) | `peer_reads.rs` (real service, 2 deployments): no link reads the default; a link reads the linked space once let in; refused naming both fixes before; `$peerSpace` with no person still refused; 2 consumer tenants never share an answer | A tenant's call follows another tenant's link; `$peerSpace` steers a service call; a missing link refuses instead of using the default | M |
| S4 | The example and its e2e (section 8), the docs: `definition-language.md` "Which space at the granter", the glossary's federation entry, `plan-federation-grants.md` §4, the console's Consumers screen. | `examples/note-viewer`, `examples/notes-v2`, `ordo-console` (tool) | note-viewer e2e project `board` | The e2e passes without reaching the steps ("not reached"); the console shows a consumer as a member | M |

## 7 · Open questions for the owner

Each goes on the board as one ask, with its recommendation.

- **Q1.** Should a tenant let in a consumer from one named tenant of that
  consumer, not the consumer as a whole? Recommendation: **yes.** Space ids
  are public, so letting in a handle alone lets every tenant of that
  consumer link to the space and read it.
- **Q2.** For a service call, should the calling tenant's owner store which
  space in the granter deployment it calls (ask 34's suggestion), rather than the app naming it
  in `$peerSpace`? Recommendation: **yes.** A routine or a visitor has no
  request to carry it, and the public cache stays keyed by the tenant alone.
- **Q3.** Who in a tenant in the granter deployment may let a consumer in: the owner only?
  Recommendation: **owner only.** It opens every `as itself` op to another
  deployment, close to an export; managers can read the list.
- **Q4.** Is a per-tenant public board in note_viewer the example that
  "needs more"? Recommendation: **yes.** It extends the public list note_viewer
  already has, and nothing else needs a service call past the own space yet.
- **Q5.** Should `peer-spaces-tied` close? Recommendation: **yes, as
  superseded.** Its gap was the shared-database `$caller` match that G8
  removed; G11 names the space for a person, and this plan ties the space
  for a service call.

## 8 · The example: note_viewer's public board per tenant

Proposal. notes v2 gains a tenant, Acme. note_viewer gains self-serve tenants
(`ORDO_PROVISION_SELF_SERVE` on), one of them acme-board. Its public page
shows Acme's public notes to visitors, through `publicNotes` as itself.
Nothing in either file names a tenant.

e2e project `board`, click and expect:

1. Acme's owner, in notes v2, writes a note tagged public: "Hello from Acme".
2. A visitor opens acme-board's public page. It shows notes v2's own public
   list, as today. "Hello from Acme" is absent.
3. acme-board's owner links peer `notes` to Acme's space id. The visitor
   reloads: the list shows the refusal, naming `std.space.setConsumer`.
4. Acme's owner lets in consumer `note_viewer` from acme-board. The visitor
   reloads and sees "Hello from Acme".
5. A second note_viewer tenant, globex-board, links to Acme's space. Its
   visitor is refused (Q1).
6. Acme's owner reads the audit log: the let-in act, the allowed call, the
   refused call from globex-board.
7. Acme's owner turns it off. acme-board's visitor is refused again; the
   log has the off act.

## 9 · Where `peer-spaces-tied` sits

Filed 2026-11-18 for the shared-database `$caller` match ("a peer row
matches the person's member in any of the peer's spaces"). G8 removed that
path, and G11 made a person's call name its space. What is left of its aim,
a tenant in the consumer deployment tied to a space in the granter deployment, is this plan's S3 for service
calls. Recommended: close it as superseded once Q5 is answered, pointing
here.
