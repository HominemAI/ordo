# Application findings for the board handoff

2026-11-26. The example-test plan reserves board and roadmap changes for
Claude. These are findings and evidence to transfer, not recorded board state.
All changes remain in PR #59.

## Browser reload served acknowledged edits late

- Seen: an editor saved a product. Studio read revision 2, but the public page
  reload displayed revision 1. CI 45894957979 retained the network trace.
- Cause: `stale-while-revalidate` in `Cache-Control` permits a browser to reuse
  stale data while fetching a replacement. `max-age=0` does not prevent this.
- Fix: keep immediate browser revalidation in `Cache-Control`; target the CDN
  stale allowance through `CDN-Cache-Control` (RFC 9213). Public blob answers
  carry the same split. Authenticated immutable file policy is unchanged.
- Regression: the existing real-browser public editor journey keeps normal
  browser caching enabled and must display the acknowledged edit after reload.
  It also checks the split headers. Existing host header assertions track it.
- Status: implementation 90878598; browser journey passed in CI 45897056095.
- Source: https://www.rfc-editor.org/rfc/rfc9213.html

## Real console could not create a tenant

- Seen: console creation completed both passkey touches, then the real door
  refused `400 missing_param`, naming the required `Idempotency-Key` header.
  CI 45897056095 retained the page and network trace.
- Cause: the console's shared door client had no way to carry this key.
  Stand-in door fixtures did not enforce the host's side-effect contract.
- Fix: the page creates one key per action, retained across the touch retry.
  The tenant route passes it through the shared door client on a request-scoped
  clone. Existing API clients without a key receive a generated single-attempt
  key; supplying the key enables an explicit replay.
- Regression: the real-console browser journey creates a tenant and replays
  the exact keyed request. Both responses must name the same tenant.
- Status: implemented; the door still requires the key on bleeding (`platform_ops.rs`, `requires_idempotency_key: true`).

## Fixture corrections, not product failures

- Reminder: the fixture scheduled in `system`, which the routine scheduler
  explicitly excludes. The execution journey now uses the owner's tenant.
- Version apply: the default rolling strategy acknowledged a rollout start,
  not completed activation. The cache journey selects the supported `all`
  strategy through an authenticated application call before applying.
- Console rotation: rotation consumes the old key's deployment touch. Tenant
  creation must answer the next real passkey prompt.
- Machine administration: CLI redemption returns a session secret. Exchange
  it at `/token` for the deployment token before calling administration APIs.
- Tenant creation requires an idempotency key; the lifecycle fixture now sends it.

## Contract checks, settled against the runtime (2026-11-30)

- Unknown/forbidden refusals echo the op name the caller sent. The echo tells
  the caller nothing new. The isolation tests now check each echo against its
  request and compare the rest byte for byte.
- Public calls naming `system` serve the public answer; an unknown space is
  refused. `system` is the deployment's home, where public answers come from.
  The test now asserts that documented split.
- A comment-only apply is byte-identical and already active, so no version
  swap and no cache drop. The owner ruled the runtime right (2026-11-30): a
  comment changes nothing served. The test asserts hits on both nodes, and
  `docs/plan-example-tests.md` is corrected.

## Notes v3 deploy outran its wait

- Seen: `ordo apply` of notes v3 waited 240 s while the tenant catch-up was
  still running over 83 databases (runs 46383338051, 46406531123).
- Cause: the isolation spec made 2 new tenants per test, about 23 in all.
  Erasing a tenant removes its rows and keys but not its database, which
  the catch-up still visits, so erasing could not shrink the count.
- Fix: Ada and Bo are worker fixtures shared by the file's tests, which run
  in order in one worker. The erase now asserts 200.

## Console could not delete a tenant

- Seen: the real console's Delete for good answered `405 method_mismatch`.
- Cause: the console posted `std.space.delete`; the door serves a delete op
  on `DELETE` only. The console's stand-in door took any method.
- Fix: `DoorClient::op_delete` sends `DELETE` with the query. The stand-in
  door in `crates/ordo-console/tests/tenants.rs` now refuses as the real one.

## A deleted tenant answers 500 on the other replica

- Seen: after `std.space.delete` on one replica, a read naming that tenant
  answered `500` for at least 20 s, not `403`. Both replicas kept running its
  routine (`no key custody for space ...`) for minutes.
- Cause, from the source: the door still authorizes the space until the access
  refresh (default 30 s), and `SpaceRefusal::NoCustody` maps to `internal`
  (`crates/ordo-host/src/executor.rs`, `space_refusal`).
- Not fixed here. The e2e stack sets `ORDO_ACCESS_REFRESH_SECS=5`, which
  narrows the window but does not remove it.

## Import refuses an owned child of an acl'd parent

- Seen: the Studio's "Import staged bundle" of an export from another
  workspace answered `import_refused: row_refused: ... assets source row ...:
  access_guard: create assets as usr_...`. The batch rolled back whole.
  Run 46393283162, `browser/portability.spec.ts`.
- The program: `assets.campaign -> campaigns owned`, and `campaigns` has
  `acl (read, write, admin)`. Creating an asset checks write on its campaign.
- Likely cause, not confirmed: the importer holds no acl grant on the newly
  imported campaign when its assets load (`crates/ordo-exec/src/import.rs`).
- Fixed in Ordo by PR 129.

## The Studio import had no people map (example defect, not Ordo)

- Seen after PR 129: `unresolved_ref: campaignsAccess.member of source row
  camp-acce_... names members row usr_..., which this import has not loaded`.
  Run 46430514160.
- Not a product defect. The owner ruled on 2026-09-26 (`platform-ref-import`)
  that an import needs a supplied people map and refuses any person it does
  not cover: a bundle must never grant access to the space it is loaded into
  (`ImportOptions::people`, `crates/ordo-exec/src/import.rs`).
- Fix: the Studio's Data tab now has a People map. It lists each member of
  the source workspace with a picker of members here, maps each person to
  themself by default, and shows the JSON the operator stages beside the
  bundle as `<bundle>.people`. The door takes the map only as that file.
- Regression: `browser/portability.spec.ts` imports once with no map and
  expects `unresolved_ref`, then stages the page's map and resumes under the
  same import name, expecting "Import complete.".
- Note: the unmapped run committed the `campaigns` batch before it refused,
  so a fresh name then answers `space_not_empty`. The doc comment on
  `ImportOptions::people` says such a run "writes nothing". The refusal names
  the remedy (re-run under the same name), but the comment overstates it.

## A money value grows by 100 on export and import

- Seen: a campaign with `budget: money(2)` of `42.75` came back from export
  and import as `4275.00`. Run 46450169333, `browser/portability.spec.ts`.
- Cause, from the source: export writes money as an integer of minor units
  (`Encoding::Integer`, `crates/ordo-exec/src/export.rs`). Import passes that
  integer on as the value (`ScalarTy::Money(_)` with `Int`,
  `crates/ordo-exec/src/import.rs`), and the language reads it as whole units.
- Fixed: the import spells money with `major_spelling` at the field's places.
  Regression test: `money_round_trips_at_its_places_negative_and_whole_too`
  in `crates/ordo-exec/tests/import.rs` (money(2), negatives, money).

## `ORDO_USAGE_LEDGER=on` is ignored

- The ledger reads `1`, `true` or `yes`. `on` turns nothing on, and the boot
  line says "ORDO_USAGE_LEDGER is not set". Other switches take `on`.
- The marketing stack now sets `1`. The host is unchanged.

## Controlled HTTPS function receiver needs supported trust configuration

- Source finding: `runtime.rs` constructs the function fetch transport with
  `TlsRoots::webpki()`. The configured `ORDO_AUTH_PROVIDER_CA_FILE` is passed
  to identity-provider transports, but not to function fetch.
- Impact on the requested journey: a throwaway local HTTPS receiver signed by
  the fixture CA cannot exercise successful function egress under that wiring.
  `ORDO_EGRESS_PRIVATE_HOSTS` permits its address but does not trust its CA.
- Reproduction to add: call an egress-authorized function against a fixture-CA
  HTTPS endpoint. Identity-provider trust configuration alone cannot make the
  function transport trust it.
- Status: source-level limitation, not yet an executed failure. No runtime fix
  made. Successful local HTTPS secret-consumer coverage remains unresolved.
