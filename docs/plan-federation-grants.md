# Federation through the door: grants between Ordo deployments

Status: **design agreed with the owner in conversation, 2026-11-25 and 2026-11-26.**
G1 to G11 and G5b built, and PRs 194 to 197 merged. Board task `federation-ordo-deployments-share-data-through`.
G8 removed the shared-database peer path (`peer` alone, `reader`, Postgres
grants); `definition-language.md` "`peer` alone and `reader`" lists what
went and what to write instead.
A call made for a person is refused in a space that requires a second sign-in
step, and in a deleted space (owner, 2026-12-09), until the token can carry
the person's second step.
Peer call limits guarded (audit 2026-12-08, branch `peer-limits-guarded`): a
whole read ends after 3 empty pages in a row that each carry `next`; the
answer size, row cap, batch size, chain length and `iat` leeway each have a
test (`peer_reads.rs`, `peer_door.rs`). The leeway covers `iat` only; a
token's `exp` takes none.
A call made for a person needs that person's own sign-in to the grantee
(owner, 2026-12-09): the identity service refuses the token until they have
signed in to it once on their current membership. Built on
`on-behalf-needs-own-sign-in`.

## 1 · Words

- **Deployment**: one instance of an app, with its own data, keys, door,
  definition file and settings. Its environment (dev, staging, production)
  is a property of it.
- **Replica**: one running copy of the Ordo server. More than one replica can
  serve the same deployment, as identical copies for high availability.
  Settings are one value per deployment, the same on every replica serving it.
- **Granter**: the deployment that holds a piece of data.
- **Grantee**: a deployment that uses a granter's data through the granter's door.
- **External system**: anything not Ordo. Read through generated translations
  in Ordo's own database (`plan-external-entities.md`). Unchanged by this plan.
- **Grant**: what a granter allows one grantee, written in the granter's file.
- **On behalf of a person**: a call carrying the person's identity; the granter
  applies its own access rules for that person.
- **As itself**: a call carrying only the grantee's identity.

## 2 · The rules

1. A deployment's data lives only in that deployment. No copy of any kind,
   managed or not (owner: *"no copy. data lives within its deployment end of
   story"*). Where its database sits is not part of the design.
2. One Ordo deployment reaches another only through the granter's door, never
   its database (board, ask 1, *"Yes"*).
3. The shared-database path is removed once this works (ask 2, *"Remove"*).
4. The public image carries the minimum for separate deployments to share
   data or sign-in (ask 3).
5. The identity service says who is calling: the person and the grantee.
   The granter alone decides what they may do.
6. A grantee writes only by calling the granter's own ops. Reads are ops too
   (`std.<entity>.get`, `std.<entity>.list`).
7. On behalf of a person, a grantee can do nothing the person could not do
   in the granter directly. As itself, only what its grant opens to it.
8. A person is the same person in 2 deployments when the provider and the
   subject match. Never by email. Shared sign-in is needed only for calls on
   behalf of a person.
9. 2 deployments may grant each other. Only a call chain that comes back to a
   deployment already in it is refused.

## 3 · The grant, in the granter's file

```
grant note_viewer {
  std.notes.get
  std.notes.list
  /std\.notesAccess\..*/
  /add.*/
  !addAdmin
}

grant billing as itself {
  markPaid
}

grant provider hominem {
  std.notes.get
}
```

- A line is an exact op name, a `/regex/` that must match the whole name
  (Rust `regex` syntax, linear time), or `*`.
- `!` before a line negates it. Lines are read top to bottom and the last line
  that matches an op decides. No match means not granted.
- Patterns are expanded at apply. The door checks only the expanded list.
  The plan shows the list and every change to it ("note_viewer gains
  addReaction, matches /add.*/"). A later op that matches is granted by the
  pattern and shown in the plan.
- Refused at apply, by name: a pattern that matches no op at all; a
  `/regex/` that does not compile.
- A line with no effect is a plan warning naming the line, and the apply
  goes on: a `!x` with nothing above granting `x`, or a line a later line
  overrides (owner, 2026-11-26, ask 4: the likely cause is a typo or a
  wrong order).
- `as itself` in the header allows calls with no person. Without it, the
  grant is used only on behalf of a person.
- `grant provider <name>` covers every deployment registered at that
  identity service, on behalf of a person only. Allowed only for an Ordo
  identity service; refused for an outside provider, since everything
  registered with Google is anyone.
- The block holds op lines only. A keyword is added only when something
  other than ops must go there.
- The tie from the name `note_viewer` to that grantee's id at the identity
  service is a setting on the granter, `ORDO_GRANTEE_<NAME>_CLIENT`, never in
  the file (ids differ per environment; owner ruling 2026-11-14).
- A grant is a fact about the deployment, never about one tenant. The door
  takes grants from the active version for every space (`peer_door.rs`,
  `refresh_grants`). A space pinned to another version runs the op as its
  own version declares it, and an op that version lacks is refused as
  unknown. The same rule holds for `reader` lines (`plan-versions.md`).

## 4 · The grantee's file

```
peer notes {
  std.notes.list
  addComment
}
```

- At the grantee's apply, Ordo reads the granter's expanded grant and op
  shapes from the granter's door and refuses, by name, anything the granter
  does not grant.
- The granter keeps nothing about its grantees (owner, 2026-11-30, ask 29:
  *"A should send its changes, and B can do the logic of knowing if
  something is broken."*). Deployments evolve and roll back on their own.
- The grantee follows the granter's grant live (`std.peer.grant?live=1`).
  A change of the granter's grants pushes a fresh answer. The grantee
  compares it with the peer ops of every version its tenants are served,
  and keeps what breaks (G10). A granter that stops granting it anything
  refuses the stream; that is kept as nothing granted, every called op a
  break.
- The granter's plan names, from its own grants, each op a change removes
  or stops granting and the grantee it was granted to ("stops granting
  addEntry, granted to note_viewer"). A warning: the apply goes on, and
  from the activation the grantee's calls are refused by name. No grace
  period (ask 32).
- **Which space at the granter** (owner, 2026-12-06, asks 34 and 35).
  Spaces are not shared across deployments. A call names the space at the
  granter (`X-Ordo-Peer-Space: notes=<id>`, or `$peerSpace`), and the app
  provides it. `ORDO_PEER_<NAME>_SPACE` stays the default. The granter
  checks the token, its grant and the named space's own rules; permission
  is never space to space. A call as itself stays in the default. The app
  learns a person's spaces from the granter's `std.person.tenants` (G11).
- External entities from a peer become door calls, not SQL. A filter, sort,
  limit and field list are sent whole and run as the granter's own SQL; a join
  between a native entity and a peer entity is one batched call, never one
  call per row. One client inside the host, with one typed error (AGENTS.md
  rule 9).
- **Consistency.** There is no transaction across deployments. 2 reads of a
  granter in one op are 2 calls, not one snapshot, and the rows read from the
  granter are not of the same instant as this deployment's own. A write here
  never waits on, or undoes, anything in the granter.

## 5 · How a call proves who it is

1. Both deployments are registered at the identity service and trust its
   signature; the granter fetches its public keys once.
2. On behalf of a person: the grantee sends the service the person's token
   and its own credential and receives a token for the granter that says
   "this person, acting through this grantee" (OAuth token exchange, the
   actor claim). The person's browser talks only to the grantee.
3. As itself: the grantee gets a token for itself, addressed to the granter.
4. The granter checks the signature, the audience, the grantee's id against
   its grant, then its own access rules for the person. Its log records both.
5. A person with no member in the granter is handled by the granter's own
   sign-up rules: open sign-up makes a member with no data; invite-only refuses.

## 6 · What follows

- Sealed fields: the granter opens them in its own answers, under the grant.
  No key moves. The `seal_read_by_reader` refusal goes. **Built in G7**:
  a derived `std.<entity>.list` carries a sealed field only when the
  entity says `std sealed` (definition-language §3), the granter's own act.
  The refusal went with the `reader` line in G8.
- A tenant kept in a database of its own reaches a peer like any other.
  **Built in G7.**
- `$ordorelease` grants to readers (PR 106) went with the shared-database
  path in G8. **Since G10** the granter's `std.peer.grant` answers its
  version and Ordo release; the grantee keeps both (`$peergranters`), and
  `ordo release-check` names each peer with them. A granter no longer knows
  a grantee's release: it keeps nothing about its grantees (ask 29).

## 7 · Open, to settle while building

- How a grantee proves itself to the service. Clients are public today
  (PKCE, no secret; `ordo-identity-service/src/oidc.rs`). Recommendation:
  a key derived from the deployment's master key, registered at the service
  when the deployment is registered, so no person handles a key (owner on
  Q11: having to give a key is a nuisance). Built in G2 this way
  (`plan-identity-service.md` 11.5). Who carries the public half: G4
  built the host's side as the door op `std.peer.registerKey($token)`,
  which registers it with a token for the deployment's own admin. The
  host holds no admin token of its own, so a person (CLI or console)
  passes theirs once; the apply's refusal names the op until then. A
  first `ordo apply --direct` has no door: `ordo peers key --direct`
  prints the key, and the service's admin registers it with
  `ordo-identity-service deployment grantee-key <handle> <key>`.
  Whether the CLI or console should do this unasked is ruled (board `federation-build-5-choices-from-steps`, ask 10, 2026-11-26).
- How a `grant provider` tells Ordo's identity service from an outside
  provider. G1 uses the deployment's settings: the connection is an OIDC
  connection whose `ORDO_AUTH_<NAME>_ISSUER` is `ORDO_IDENTITY_ORIGIN`.
  G2 now exists; whether the service should mark itself (for example in
  its discovery document) is for G6. **G6 kept the settings test**, the
  conservative choice: the door already trusts only the service's issuer
  for peer tokens, so a mark in discovery would add a second source for
  the same fact. Ruled (board `federation-build-5-choices-from-steps`, ask 3, 2026-11-26).
- How the call chain is carried for the loop check. **Settled in G3**: a
  `chain` claim in the token itself, not a header, so it is under the
  service's signature and cannot be stripped. The grantee sends its own
  incoming chain as `ordo_chain` at the token endpoint; the service adds the
  grantee last (at most 8). The granter refuses a chain that names it. The
  grantee's host passing its incoming chain on is G4 and G5. **On the
  read path since G5b:** the door hands a peer call's chain to the
  executor (`$chain`), and every peer read and every guard's peer read in
  a write passes it on. 2 deployments whose guards read each other are
  refused as a loop by name at once.
- The calling space. **Built, `plan-federation-service-spaces.md` I1**: a
  `from` claim beside `chain`, under the service's signature. The
  grantee's host sends the space it executes the call in as `ordo_space`
  at the token endpoint; the service checks its shape and writes it. The
  granter reads it into `PeerClaims.from` and acts on it from I3. The
  token's claims are now: `iss`, `sub`, `aud`, `act.sub` (on behalf),
  `client_id`, `kind`, `iat`, `exp`, `jti`, `chain`, and `from` when sent.
- How a grantee keeps acting for a person past their 10-minute ID token
  (board `federation-build-5-choices-from-steps`, ask 2). **Built in G5,
  the simpler option, ruled 2026-11-26 (ask 2):** the grantee signs a session
  statement (`typ` `ordo-session+jwt`: `iss` the grantee, `sub` the
  person, `aud` the service, at most `ORDO_IDENTITY_CLIENT_ASSERTION_SECS`)
  with its grantee key and exchanges it (`subject_token_type`
  `urn:ietf:params:oauth:token-type:jwt`). The service takes it from that
  grantee only, for a person still its member, and the token lives its own
  `ORDO_IDENTITY_PEER_TOKEN_SECS`. Measured against refresh tokens: the
  service has no `refresh_token` grant and the host keeps no ID token after
  sign-in, so refresh tokens need a grant, a store, rotation and revocation
  at the service, and a sealed store per session on every grantee replica.
  The statement needs about 60 lines at the service and 20 in the client,
  and nothing is held. What it gives up: the grantee, not the person's
  live token, vouches that the person is there, so a grantee can act for
  any of its members. The granter's rules still bound every call.

## 8 · Build order

| Step | What | Size |
|---|---|---|
| G1 | `grant` blocks: parser, expansion at apply, plan output, refusals. **Built** (branch `fed-g1-grant-blocks`): the parser and the CDK's `grant()` and `grantProvider()`; `ordo_host::grantee_grants` expands each block at plan and apply, stores the lists in `$granteegrant` by version, and shows each list, its changes and `ORDO_GRANTEE_<NAME>_CLIENT`; the refusals are `grant_refused`. Since `fed-audit-fixes` (1d774525) (owner, 2026-11-26, ask 4) a line with no effect (`grant_line_changes_nothing`) is a plan and apply warning naming the line, and the version is stored; a pattern matching no op and a broken regex stay refused. A provider is the identity service when its OIDC issuer is `ORDO_IDENTITY_ORIGIN`. Not enforced on the door (G3). Tests: `ordo-syntax/tests/grant.rs`, `ordo-host/tests/grantee_grants.rs` (notes v2 with a `grant note_viewer` block), `ordo-cdk/test/grant.test.ts`, the isomorphism corpus | M |
| G2 | The identity service: grantee credentials, token exchange with the actor claim. **Built** on `fed-g2-token-exchange`: grantee key derived from the master key, public half registered (`granteeKey`, `deployment grantee-key`); RFC 7523 assertions, header `typ` `ordo-client-assertion+jwt` (anything else, or none, is refused `invalid_client`, so a key rotation statement is not taken as one), each `jti` once; RFC 8693 exchange (`typ` `ordo-peer+jwt`, `act.sub`) and `client_credentials` (`typ` `ordo-client+jwt`, `kind` `client`), `aud` `ordo-peer:<granter>`; `ORDO_IDENTITY_PEER_TOKEN_SECS` 300, `ORDO_IDENTITY_CLIENT_ASSERTION_SECS` 120; audit `oidc.exchange`, `oidc.client-token`. Tests: `ordo-identity-service/tests/federation_exchange.rs`, 7. The host deriving and registering its key is G4 | M |
| G3 | The granter's door: grant check on every call, on behalf or as itself, the loop check, audit. **Built** on `fed-g3-holder-door` (c4b6cd8d): `ordo_host::peer_door`. The token gate verifies `ordo-peer+jwt` and `ordo-client+jwt` with the identity service's keys (`typ`, the issuer of the one sign-in connection to the service, `aud` `ordo-peer:<ORDO_IDENTITY_DEPLOYMENT>`, `exp`), refuses a chain that names this deployment, and resolves the person as a direct sign-in does (`oidc:<connection>:<sub>`, the sign-up rules and ceiling; where `ORDO_PROVISION_SELF_SERVE` is on, a person's first call also starts their tenant, as a direct sign-in does, owner 2026-12-15). `check` then needs the op in the grantee's grants for the serving version (`ORDO_GRANTEE_<NAME>_CLIENT`; `grant provider <connection>` on behalf of a person only); as itself, a grant marked `as itself`, in the deployment's own space only; on behalf, the access engine for that person. Refusals name the grantee, the op and the fix (`AccessChecker::peer_refused`, answered `access_denied`); a bad signature keeps the uniform denial. Recorded as `PeerTokenRefused`, `GranteeNotGranted`, `PeerLoop`, and each allowed call with the person and the grantee (`peer-person`/`peer-client`); a write's command log names `grantee:<handle>` as the agent. G2 change: the service writes the `chain` claim from `ordo_chain`. Tests: `ordo-host/tests/peer_door.rs` (4, real service and door), `federation_exchange.rs` chain test, `peer_token` unit tests. No live stream for a peer token yet. Hardened on `fed-audit-fixes` (1d774525): a token whose signature fails is never remembered, and at `ORDO_PEER_DOOR_MAX_TOKENS` (4096) the door forgets the expired tokens, then one refusal, then the admission that ends soonest, never all at once. Test: `peer_door.rs` `a_flood_of_bad_tokens_does_not_cost_a_caller_its_admission`. A person new here, on behalf through a grant or `grant provider`, is made and counted as a sign-up only after the grant is found to cover the op (owner, 2026-11-30, ask 25): the gate is told the op (`AccessChecker::token_gate(token, op)`, `PeerDoor::admit`). Since `fed-one-check-point` (owner, 2026-11-30, ask 27) the gate is one method with the op required, so a wrapper cannot drop it: `SwappableAccess`, the door the server serves with, had forwarded the gate without the op, so no on-behalf call through it made a record. A live read (`?live=1`, a read added to `/live`, each idle re-check) is gated with its op. Empty only where no op is called: the catalog, the interface, and a `/live` stream's open and removal. Test: `peer_door.rs` `a_live_read_on_behalf_of_a_new_person_is_gated_with_its_op`, through `SwappableAccess`. Test: `a_new_person_is_made_here_only_for_an_op_the_grant_covers` (checks the record; the count is taken in the same step, not asserted directly). The door's and the client's numbers are settings (owner, 2026-11-25): `ORDO_PEER_DOOR_LEEWAY_SECS` (30), `ORDO_PEER_MAX_CHAIN` (8), `ORDO_PEER_MAX_ANSWER_BYTES` (4 MiB), `ORDO_PEER_ASSERTION_SECS` (60), `ORDO_PEER_KEY_SYNC_SECS` (15), `ORDO_PEER_USES_MAX_OPS` (1000, removed in G10); the service's `ORDO_IDENTITY_PEER_MAX_CHAIN` (8) | M |
| G4 | The grantee: `peer` block checked against the granter at apply; the granter records uses and names breaks (the use record was removed in G10). **Built** on `fed-g4-consumer` (135b7166). `peer <name> { op … }` (`peer_block`); the one-line form stays until G8. One client, `ordo_peer::peer_client` (`PeerClientError`: retry, refuse, fix input): grantee key from custody (`blind_index` seed, then `peer_token::grantee_key`), a client assertion per token, `client_credentials` or token exchange, the incoming chain as `ordo_chain`, the door by `GET`/`POST`/`DELETE`. Settings `ORDO_PEER_<NAME>_URL`, `_DEPLOYMENT` (default the nickname), `_SPACE`, `ORDO_PEER_PLAIN_HTTP`. Door ops (`ordo_host::peer_ops`): `std.peer.grant` (read, the grantee's expanded grants and each granted op's `op`, `kind`, `params`), `std.peer.recordUse` (`$peeruses`), both only as itself in the granter's own space; `std.peer.registerKey($token)`, owner only. Grantee apply and plan: an ungranted op is `peer_refused` / `peer_op_not_granted`, nothing stored; the use is recorded before the version is stored. Granter plan and apply: `warning     breaks note_viewer: note_viewer calls addEntry …`, never a refusal (owner question). Tests: `ordo-host/tests/peer_grantee.rs` (3, real service and 2 deployments), `ordo-syntax/tests/peer.rs`, `peer_ops` and `peer_client` unit tests, `ordo-cdk/test/peer.test.ts`, the isomorphism corpus. The CLI command for the key came with G9: `ordo peers key`, `register-key` and `rotate-key` (`ordo-cli/src/peers.rs`). The promotion gate checks peer blocks since `fed-audit-fixes` (1d774525): a promoted version calling an op the target's granter never granted is refused by name, nothing stored, through the one check the apply uses (`apply_op::check_peer_blocks`; a version that comes down with a staging clone too). Test: `peer_grantee.rs` `a_promotion_calling_an_op_the_granter_never_granted_is_refused_by_name` |. One check point since `fed-one-check-point` (owner, 2026-11-30, ask 26): the check runs in `apply_op::run_program_with`, the one sequence that stores a version, before anything is written, and records the use under the name the version is stored by. Every path that stores one passes through it: the door apply, `ordo apply --direct`, `--branch`, a promotion, a staging clone, a removed version applied again, a rebuild of a stored one. `--direct` and `--branch` never checked before. Restore and import store no version. Test: `ordo-host/tests/branches.rs` `a_branch_that_calls_another_deployment_meets_the_grant_check`. `--direct` runs the check itself since `fed-direct-peer-check` (f7953946) (owner, 2026-11-30, ask 28): it builds the host's own client (`peer_client::for_deployment`, the one construction the boot uses too) from the same settings, with custody opened as the boot opens it (`runtime::direct_custody`, which mints nothing). An ungranted op is refused by name, nothing stored; a granted program is stored and its use recorded with the granter; a missing setting (`ORDO_SPACE`, `ORDO_KEY_PROVIDER`, `ORDO_IDENTITY_URL`, `ORDO_PEER_<NAME>_URL`) is refused by name. A program with no `peer` block reads none of them. `--direct` does not register the grantee key (it holds no admin token); an unregistered key is refused naming `std.peer.registerKey` and the service command. `ordo rollback --direct`, like the door's activation, stores no version and runs no check. A grantee's first apply is `--direct`, with no program and no admin yet, so nothing printed the key the service command needs (seen in the federation e2e, 2026-12-07). `ordo peers key --direct` prints it from the client `--direct` builds (`operator::direct_peer_client`), with the service command, and the refusal names it. The federation stack registers it so before the viewer's first apply. Tests: `ordo-host/tests/peer_direct.rs` (4, real service and granter door; `a_first_direct_apply_passes_once_the_admin_registers_the_printed_key`) | M |
| G5 | Peer entities served by door calls: pushdown, batched joins, `$caller` through the exchanged token. **Built** on `fed-g5-peer-reads` (7953d8e0 to f92cc99c). A `peer` with `ORDO_PEER_<NAME>_URL` set is read through its door: `ordo_exec::peer::resolve` marks it (`PeerSource::door`), skips its schema setting and drops it from every shared-database check. `ordo_exec::peer_reads::serve` runs before the plan: each alias of a peer entity is one call to `std.<table>.list` with a `$refine` (its conditions, its fields; for the read's own rows also its sort, the id, and its `take` or page as `limit`); a ref hop from a native row is one batched `id in [...]` call, its refs from a probe (the read with that peer's rows empty); the answers are served to the one statement as typed literals (`ordo_plan::external_source`) and dropped with it. `field == $caller` on a peer entity goes as a `caller` condition the granter decides; here it reads `IS NOT NULL`; one under `or` or `not` is refused. Calls go for the person (`Acting::ForPerson`, their `sub` from `oidc:<connection>:<sub>`), or as itself when nobody is signed in. Granter side: `$refine` gains `sort`, `limit` (`ORDO_REFINE_MAX_LIMIT`, 200) and the `caller` op; a sorted read is never paged. The grantee apply checks and records `std.<table>.list` as if the block listed it. `ORDO_PEER_TIMEOUT_SECS` (10), `ORDO_PEER_READ_MAX_ROWS` (1000), `ORDO_PEER_BATCH_KEYS` (200); `peer_unavailable` (503), `peer_refused` (403). Ask 2 of `federation-build-5-choices-from-steps`: the session statement (§7). Tests: `ordo-host/tests/peer_reads.rs` (6: pushdown in 1 call, 100 joined rows in 1 call, `$caller` by the granter and past 20 minutes, ungranted refused, timeout refused, the shared path unchanged), `refine_door.rs` (`sort_limit_and_caller_…`), `federation_exchange.rs` (session statement and its 6 refusals). Left by this step, settled since (corrected 2026-12-29): `read_as` answered a 500 and now refuses a peer read by name (G8); the note-viewer e2e moved over in G8. A read of a peer is not live, by design (test `no_read_of_a_peer_is_followed_live`). The chain on reads and writes whose guards read a peer: G5b | L |
| G5b | 2 defects G5 left. **Built** on `fed-g5b-chain-guards` (f6834d06). (1) The chain on every peer call: `AccessChecker::peer_chain` reads the admitted token's `chain` (`PeerDoor::chain_of`), the door binds it as `$chain` (`ordo_api::CHAIN_PARAM`), and `PeerFetch::fetch` sends it as `ordo_chain`. Before, a read sent an empty chain, and 2 deployments whose guards read each other called each other until `ORDO_PEER_TIMEOUT_SECS` and answered `peer_unavailable`. (2) A write whose guard reads a peer through its door: the write protocol asks its connection to serve the guard's query (`WriteDb::serve_peers`) before it is planned, at the create check, the row check (pinned to the one row) and the ranged write. `BlockingTx` runs `peer_reads::serve` there: the granter is asked while the write runs, outside its transaction; the refs come from a probe in the transaction; the guard is decided on the granter's answer. A refusal is `access_guard`, a granter's refusal `peer_refused`; before, `internal` (500). Made to work rather than refused, because the write already reads native rows that may change after it, and a granter's rows are never in its transaction: the guard reads the granter as of the call, as a read does. The cost: the write's transaction stays open for the call, up to `ORDO_PEER_TIMEOUT_SECS`, and a retry asks again. Tests: `ordo-host/tests/peer_chain.rs` (3: guards that read each other refused as a loop in under 3 s; a create and an update allowed and refused on the granter's answer; a write whose guard read loops refused by name, nothing written) | M |
| G6 | `grant provider`. **Built** on `fed-g6-g7` (624f5554). G1 parsed and expanded it, G3 honoured it on the door, G4's `std.peer.grant` answered it. G6 checked it end to end and finished the plan: it shows `grant provider <name>`, never the bare name (a `grant ids` and a `grant provider ids` are 2 grants), and names the issuer it trusts and that a call as itself needs a grant of its own. Tests: `peer_grantee.rs` `a_provider_grant_covers_an_unnamed_grantee_for_a_person_and_never_as_itself` (real service and 2 deployments): `stranger`, registered at the service and in no grant, applies against `grant provider ids` (an op outside it refused by name, nothing stored; the use recorded), reads for Ada, is refused as itself naming `ORDO_GRANTEE_<NAME>_CLIENT=stranger`, and the granter's plan that drops the grant names it as broken. `peer_door.rs` keeps the door half | S |
| G7 | Sealed fields through the granter; tenants in their own database. **Built** on `fed-g6-g7` (624f5554). Sealed: the granter opens a sealed field in its own `std.<entity>.list` answer when the entity says `std sealed`; no key leaves it. A seal of a field a `grant` opens is not refused; `seal_read_by_reader` stays for a `reader` line (the shared path) and its fix now names the door. Tenants: `DoorReads` reads the member in the tenant's database and the sign-in link in the deployment's (`with_directory`), so a tenant in a database of its own reads through the door; before, its `$authenticator` join failed there. On the shared path such a tenant's op is refused `peer_refused`, line `peer_tenant_database`, naming the peer and `ORDO_PEER_<NAME>_URL` (`external_check::shared_peer_refusal`, checked in `FixtureExecutor` when the space's database is not the deployment's). Tests: `peer_reads.rs` `a_sealed_field_is_opened_by_the_granter_and_never_stored_plain`, `a_tenant_in_its_own_database_reaches_the_peer_through_the_door`, `a_tenant_in_its_own_database_is_refused_the_shared_database_path_by_name`; `sealed_backfill.rs` `a_seal_of_a_field_a_door_grantee_reads_is_not_refused`. The note-viewer e2e for plan-example-tests #15 was left to G8, which moved the viewer to the door (project `seal`, `sealed-through-the-door.spec.ts`) and removed the shared path the refusal guarded (corrected 2026-12-29) | S |
| G8 | note-viewer and the federation e2e move over; the shared-database path is removed. **Built** on `fed-g8-move-over` (2026-11-26), carried onto the split crates and merged as PR 189 (2026-12-06). **Language:** a one-line `peer` and a `reader` line are refused by name (`peer_name`, `reader_line`), each writing the block to use and the setting that replaces its old one. An external named like an op of its `peer` block reads that op (`PeerSource::op`), so a granter's own read, under its own conditions, is a grantee's table; `std.<table>.list` otherwise. **Removed:** `ordo_exec::peer` down to `door_url_env`, `external_schema_env` and `resolve` (a peer read by an external needs `ORDO_PEER_<NAME>_URL`, refused at boot by name); `$caller` through the peer's tables (`$peerlink`, the planner now reads it as the granter answered, `field IS NOT NULL`); `reader`, `Schema::readers`, the Postgres grants (`$readergrant`), `ORDO_READER_<NAME>_ROLE`, `ORDO_PEER_<NAME>_SCHEMA`, `ORDO_PEER_SHARED_ROLE`; `ordo_exec::sign_in_contract` and `$ordorelease` (`grant_release_to_peers`); the renamed-column comment, `changing` and `/health/ready` `external.changing`; `seal_read_by_reader`; `peer_tenant_database`; the promotion's reader check; `$authconnection.subject_claim` writes; the CDK's `reader()` and one-line `peer()`. **Kept:** plain externals and `ORDO_EXTERNAL_<SCHEMA>_SCHEMA`; F1, now listing each `grant` that opens a changed table (`grantee_grants::tables_read`). **Release check:** each side kept the other's release from the door (`std.peer.recordUse` sent and answered it), listed as `peer` and `grantee`; since G10 only the grantee keeps its granter's, listed as `peer`. **`read_as`** (G5 left a 500) and a door read with no client refuse a peer read by name, `peer_refused`; the shape gate counts a read of a peer apart (`ShapeReport::peer_reads`), never as coverage it lacks. **Examples:** notes v2 0.2.1 (0.2.0 unchanged elsewhere) adds `publicNotes` and `grant note_viewer as itself { myNotes  publicNotes }`; notes v3 0.3.0 the same (an owner question: its content changed in place); note_viewer 0.2.0 reads through `peer notes { myNotes  publicNotes }`, authored ops rather than `std.notes.list`, which a notes editor may not call and whose fields follow every rename, its page shows each list's refusal in that list's place. **Tests:** `ordo-syntax/tests/peer.rs` (the 2 refusals), `ordo-exec` `peer::tests`, `peer_reads.rs` (`read_as_refuses_…`, `an_external_named_like_an_op_…`), `peer_grantee.rs` (releases both ways), `stored_plans.rs` (F1 on grants), the note-viewer e2e (projects `door`, `api`, `browser`, `v3`, `rename`, `orphans`, `seal`, `narrowed`), the notes e2e's seal without the reader step. Deleted: `reader_grants.rs`, `peer_entities.rs`, the reader tests of `promotion.rs`, `prechecks.rs`, `sealed_backfill.rs`, `identity_service_oidc.rs` | M |
| G9 | Grantee key lifecycle (owner, 2026-11-26, `federation-build-5-choices-from-steps` ask 10: "Make sure it persists over plans. Make sure it can be rotated as well, we don't want to get stuck with permanent keys."). **Built** on `fed-consumer-key-lifecycle`. Registered by itself: `ordo apply --host` of a file with a `peer` block asks `std.peer.keyStatus` (read, new) and, when the key is not registered, calls `std.peer.registerKey` with the token it holds; later applies and plans only ask. The version and the key last registered are one row of `$granteekey` in the control database (`ordo_host::peer_key`), so it holds across plans, applies and restarts, and a plan says `peer key    grantee key v1 (…) is registered` or `is not registered` (`ApplyOps::peer_key_note`). Rotation: `ordo peers rotate-key [--overlap-secs n]` calls `std.peer.rotateKey`: the label `$consumerkey`/`v1` (kept: it is an input to the key) becomes `v2` (`peer_client::grantee_key_version`), the new public key is registered, the old one stays accepted for `ORDO_IDENTITY_GRANTEE_KEY_OVERLAP_SECS` (3600; migration 8 adds `prev_consumer_key`, `prev_consumer_key_until`, columns that keep the earlier word; `POST /deployments/{h}/grantee-key` takes `overlapSecs`), then dropped. Other nodes read the stored version at most every 15 seconds (`PeerClient::sync_key`). Rotating the index key rotates the grantee key too: documented in `definition-language.md`. Tests: `ordo-host/tests/peer_grantee.rs` (3: registered once and the plan says so across a restart; v1 works in the overlap and is refused by name after, a token for another deployment's admin rotates nothing; no overlap drops the old key at once). Index-key rotation (owner, 2026-11-28, ask 18; branch `fed-key-rotate-with-index`): the derived key at the same version changes, so `KeyState.replaces` names the key the service still holds, the plan says `the home space's index key changed`, and `std.peer.registerKey` (token from the caller, since the server holds no credential for the service) registers the new key and answers `previousGranteeKey`. The service keeps the replaced key accepted for the overlap by itself, so peer calls hold. CLI: `ordo peers register-key`, `ordo apply`, and `peers::reregister` for the command that rotates the index key to call in the same act; no such command exists yet (SMK rotation is not built, `keys rotate` moves the data key only). Test: `peer_grantee.rs` `an_index_key_rotation_is_followed_by_one_registration_and_peer_calls_hold`. Signed rotation (branch `fed-key-signed-rotation`, 0898fea5 and 9edab357): a stolen owner token could set any key, or none, for its deployment. Now a deployment's token sets its first key only (`KeyGuard::Unset`, checked in the write); replacing or removing a held key is refused `consumer_key_held` (the code keeps the earlier word), naming `ordo peers rotate-key` and the home reset. A rotation is `{rotation}` with no token: a JWT, `typ` `ordo-key-rotation+jwt`, `iss`/`sub` the handle, `aud` the issuer, `jti` once, `exp` within `ORDO_IDENTITY_CLIENT_ASSERTION_SECS`, the new key in `granteeKey`, signed with the key registered now; the overlap key is refused (`key_rotation_refused`), except a retry naming the key already registered, which changes nothing. The home admin replaces or removes a key (the lost-key recovery). Re-registering a deployment keeps its key. Host: `std.peer.rotateKey` and `ordo peers rotate-key` take no token. The index-key hook is sign-by-old: `PeerClient::follow_index_key` posts the new key signed by the old one, then swaps; a node that finds the service holding a key it no longer derives is refused `KeyLost`, naming `ordo-identity-service deployment grantee-key <handle> <new key>`. Tests: `federation_exchange.rs` (route narrowed; `a_deployment_rotates_its_key_with_a_statement_signed_by_the_current_one`: rotates, overlap signer, stranger key, claim mismatch, other issuer, `jti` replay, no key, re-registration keeps the key), `peer_grantee.rs` (`an_owner_token_cannot_replace_a_registered_key`, the index test rewritten, `an_index_key_change_without_the_old_key_is_refused_naming_the_home_reset`), `peers_cli.rs` `rotate_key_sends_no_identity_token`. Home reset (owner, 2026-11-30, ask 23; 63bf2138): the home admin's reset of a grantee key drops the old key at once, since it is the act for a lost or stolen key; `--overlap-secs` (command) or `overlapSecs` (route) keeps it for a while. Test: `federation_exchange.rs` `the_grantee_key_is_set_by_the_registry_or_the_deployment_itself`. Not built: a CLI-level test of `ordo apply` registering and `ordo peers`, which needs the identity service and a grantee's door behind one CLI test door | S |
| G10 | The granter's changes reach the grantee (owner, 2026-11-30, `federation-build-5-choices-from-steps` asks 29 to 32). **Built** on `fed-holder-changes-reach-consumer`, merged with PR 192 (2026-12-07). **Removed:** `ORDO_PEER_USES_MAX_OPS`, the granter's reading and writing of `$peeruses` (an upgraded granter's table is left in place and never read, so an upgrade drops no data), `PeerClient::record_use`, and the `grantee` half of the release check. `std.peer.recordUse` stays for one release, accepted and storing nothing, answering the shape it had, so a 0.5.x grantee (which refuses its apply when the call fails) still applies against an upgraded granter; the release after drops it (owner question). **Granter:** `std.peer.grant` is live-capable and answers its version and release as before. When the grants the door holds change, it signals its node's live reads of it (`PeerDoor::on_grants_changed`, wired at assembly to `PgInvalidationBus::signal_local`). The door reads the serving version at every peer call and every re-check of an open stream (`ORDO_LIVE_RECHECK_SECS`, and at once after an activation), so a node that never loaded the new version signals too. A feed whose space moved version ends with `version_changed`, one whose grant is gone ends with a refusal; both are opened again. Its plan and apply warn from its own grants (`peer_uses::losses`): "stops granting addEntry, granted to note_viewer (grantee `viewer`)" or "removes addEntry", never a refusal. **Grantee:** `ordo_peer::peer_watch`, one supervisor per node, follows each peer any served version names (`Versions::served`: active, pinned tenants, the own space), through the one client (`PeerClient::follow_grant` over SSE, `watch_grant` reopening it). A stream that stayed open opens again at once, and closes itself 2 heartbeats before its token's `exp`. A refused stream is read once more with a fresh token: answered (the token had expired on the granter's clock), it opens again silently; refused again, it is kept as nothing granted (`refused`, every called op a break). After a failure it waits `ORDO_PEER_RECONNECT_SECS` (5 s), doubling up to `ORDO_PEER_RECONNECT_MAX_SECS` (300 s), logged naming the settings; a stream silent for 4 heartbeats (60 s) is lost (`PeerClient::with_live_silence` sets another wait, for tests; `peer_client` unit test `a_live_stream_that_goes_silent_is_lost`). A failure no retry fixes (a setting, a granter whose release answers `not_live`) waits the cap and is kept on the row as `trouble`, shown with the breaks. Each answer is compared with the peer ops of every served version (`peer_uses::calls_of`, the list the apply checks, and `breaks`) and kept in `$peergranters` (new columns `granted`, `breaks`, `checked_at`, `refused`, `trouble`). Every node writes the same row for the same answer: the content is sorted, its time moves only when it changes, and an answer heard earlier never replaces one heard later. A peer no served version names is dropped and its row deleted. Each version's peer ops are compiled once per process. The deploy listener nudges it at an activation and each pin read. The apply keeps the same row from its own read and shows "peer notes serves 0.2.1 (Ordo 0.5.1)" and each break by peer, op and versions. **Shown:** `std.deployment.versions` answers `linked` (each granter as last heard, each grant of the active version with its grantee), which `ordo deploys` prints and the console's Deploys screen lists under "Linked deployments". Not compared: an op's params or kind, nor how it is granted (`as itself` or on behalf). A grantee decides that per call at run time (a person signed in or not, `peer_reads`), so its file does not say which way it calls; a granter that narrows a grant to on-behalf reads as still granted, and the grantee's calls as itself are refused by name at the door. **Tests:** `peer_grantee.rs`: `the_granters_activation_reaches_the_grantee_and_a_dropped_stream_reads_again` (an activation written to the granter's database reaches the grantee through the door's own signal; a cut stream reads again), `a_grant_removed_by_the_granter_is_kept_as_nothing_granted`, `an_expired_token_reopens_the_stream_silently`, `a_peer_no_served_version_calls_is_dropped_and_forgotten`, recordUse accepted with nothing stored; the existing tests rewritten for the removal; unit tests in `peer_uses` (breaks across 3 served versions, the granter's warnings), `peer_client` (SSE framing, the setting), `peer_watch`. The note-viewer e2e (`door`, `orphans`, `narrowed`, `rename`) read the new lines | M |
| G11 | The space at the granter (owner, 2026-12-06, `federation-build-5-choices-from-steps` asks 34 and 35). **Built** on `fed-app-names-peer-space`, merged as PR 192 (2026-12-07); the federation e2e ran on the merge, 16 passed (run 47961788388). **Carrier:** `X-Ordo-Peer-Space: <peer>=<space>,…` or `$peerSpace` in the envelope (text, or an object in a body), beside `X-Ordo-Space`. The door checks the shape after the access check (`ordo_api::parse_peer_spaces`: peer name, `well_formed_space`, at most 16; header and envelope must agree; `invalid_param` naming `$peerSpace`) and binds it as `$peerSpace` before the public-path cache key and the replay fingerprint, so neither is shared across spaces. **Flow:** the executor reads it (`peer_spaces_of`) into `Peers.spaces` and `PeerWrite.spaces`; each `Fetch` carries its peer's space (`base_fetch`); `DoorReads::fetch` sends it as the granter's `x-ordo-space`. So external reads, batched refs and a guard's read inside a write are all made in it. No peer answer is cached; a batch is one call's. Door reads are not live-capable (`not_live`), so nothing re-reads on the server; a client sends the header again on each refetch. **Refusals:** as itself with a space other than the default is refused before the call, naming `ORDO_PEER_<NAME>_SPACE` and the fix; the granter's 403 for a named space gets the space, the peer and the fix appended, and is the same for a space that does not exist. **Listing:** `std.person.tenants` (`platform_ops/dispatch.rs` `my_tenants`, over `engine.spaces_of`, `ordo-identity/src/access.rs`) is grantable by exact name (`grantee_grants::GRANTABLE_PLATFORM_OPS`), answered in `std.peer.grant`'s op shapes, refused as itself at the granter (`peer_door::decide`). It lists guest seats with role null (`dispatch.rs`, "A guest seat: no role"), suspended seats and the own space. It takes no refinement, so it is read whole and sorted here. **After review (PR 192):** a call with nobody signed in, and a delegated call, may not name a space (`router.rs` `peer_spaces_allowed`, before the public cache, so the public key no longer carries it); an undeclared peer is refused listing the declared ones (`executor.rs` `declared_peers`); `/fn` carries the spaces to `ctx.op` (`CallerDoor::with_peer_spaces`) and keys its replay on them; a `!` line never brings a platform op in reach of a pattern; the peer-name rule is `ordo_syntax::is_peer_name`. Ruled: a delegated call names no space (`definition-language.md`, "Which space at the granter"). **Closed 2026-12-08 (ask 37):** a person with no seat, or a guest seat, in the granter's own space lists their spaces through a peer. `AccessEngine::opened_to` (`ordo-identity/src/access.rs`) opens `std.person.tenants` in the own space to any person's own session or a peer's call for a person, never a capability or delegated token, never a suspended seat. **Ask 39 (ruled 2026-12-08):** the op refuses a capability grant and a delegated token in every space, members included, as `GET /auth/spaces` does (`grant_person_scoped` forbids both; `my_tenants.rs`). A peer call for a person carries neither and is unchanged; the door and the peer door both decide through `AccessEngine::check`. The op and `GET /auth/spaces` read one source (`person_seats.rs`). **Ask 38 (ruled 2026-12-08):** in the own space the op is exempt from that space's quota, neither gated nor counted, for every caller (`quotas::QuotaExemption`, read by `ExemptingGate` and `MeteredExecutor::exempting`). Tests: `my_tenants.rs`, `peer_reads.rs` (a person with seats only in tenants), note-viewer e2e `spaces`. **Clients:** ordo-sdk `peerSpaces` and `withPeerSpace(peer, space)` (`core/peer-space.ts`); ordo-react's `DescriptorClient` the same; ordo-gen emits no space plumbing. **Example:** note_viewer lists `mySpaces`, reads Your notes in the one picked, keeps it in `?notesSpace=`. **Tests:** `ordo-host/tests/peer_reads.rs` (6 new: a named tenant and the default, a stranger and an unknown space alike, as itself refused, 2 spaces never share an answer at once and in a batch, a write's guard reads the named space, the listing with a guest seat); `ordo-api/tests/api.rs` (4: each carrier, malformed values, a replay with another space, `/fn` to `ctx.op`); after review also `public_path.rs` (a visitor naming a space), `delegation.rs` (delegated, and an undeclared peer), `peer_reads.rs` (64 spaces in the right top 50; no peer read is live-capable), `peer_grantee.rs` (the plan line), `grantee_grants` unit (`!` then `*`); `ordo-sdk/test/peer-space.test.ts` (5); note-viewer e2e project `spaces`. The e2e found `X-Ordo-Peer-Space` missing from the door's CORS preflight (`ordo_api::cors::ALLOW_HEADERS`); it is allowed now, and a unit test holds every addressing header there. The public preflight does not allow it: a tokenless call reaches only the default | M |

**After G11.** A call made as the grantee itself, past the granter's own
space, is `plan-federation-service-spaces.md`. A tenant at the granter
lets a calling space in, and a routine's `each` row names the tenant it
reads (`peer <name> at <field>`). note_viewer uses it for pinned notes:
its routine `readPins` reads a team's pins from the tenants that let the
team in. The note-viewer e2e project `service` runs it (I7).
