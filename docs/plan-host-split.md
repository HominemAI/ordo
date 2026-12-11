# Splitting ordo-host

Owner direction, 2026-12-02: split `crates/ordo-host` along its
responsibilities, behind interfaces, so each unit builds and tests alone.
Mail went first to prove the pattern. Evolution (about 40k lines) and auth
(about 25k) come next.

## What the mail split did

1. **Found the edges.** `crates/ordo-host/src/mail.rs` (2,131 lines) named 3
   host modules:
   - `crate::metrics::Metrics`, for 4 counters in `run_pass`.
   - `crate::passkeys::{SyncPg, Source, scrub}`, the synchronous Postgres
     bridge under `PgMailQueue`.
   - `crate::supervisor::{Worker, WorkerCtx, ...}`, for the `mail.send`
     worker.
   - `boot_composers` named 4 host composers (routines, rollouts, contact
     email, email codes).
2. **Pushed each edge down or turned it around.**
   - `SyncPg`, `Source` and `scrub` are plain Postgres utilities. They moved
     to `ordo_exec::sync_pg`. `passkeys.rs` re-exports them, so the 4 stores
     that use them did not change.
   - The counters became a trait, `ordo_exec::metrics::Counters`
     (`incr(name, labels)`). The host implements it for `Metrics`.
     `run_pass` takes `&dyn Counters`. It sits beside `AppendObserver`,
     the same seam for the same reason.
   - `MailSend` (the worker) and `boot_composers` stay in the host. Both
     name host types; neither is mail logic.
3. **Made the crate.** `mail.rs` moved to `crates/ordo-mail/src/lib.rs`.
   Git shows the host's `mail.rs` as changed, because a new one replaces it. Dependencies: ordo-egress, ordo-exec, ordo-fault,
   serde_json, tokio. `FaultClass` now comes from `ordo-fault`, not through
   `ordo-identity`. No `ordo-host`, checked with
   `cargo tree -p ordo-mail -e normal`.
4. **Kept the old paths.** The host's `src/mail.rs` is now 84 lines:
   `pub use ordo_mail::*`, the worker and `boot_composers`. No call site
   changed.
5. **Moved the tests.**
   - The unit tests moved with the file.
   - `smtp.rs` and `mail_api.rs` (no database) and `mail_outbox.rs`
     (Postgres, no host) moved to `crates/ordo-mail/tests/`. The outbox
     test counts through a do-nothing `Counters`; it read rows, never
     counts.
   - The fake relay and API (`tests/mail_support/mod.rs`, 550 lines) is
     also used by 4 host test files. It became `ordo_mail::testing`, behind
     a `test-support` feature that also turns on `ordo-egress/test-pin`.
     The host turns it on in `[dev-dependencies]` only. The host's
     `tests/mail_support/mod.rs` is now a 1-line re-export.
   - The 3 DER files it embeds were copied to `crates/ordo-mail/src/testing/`.
   - Host tests that need a booted host stay: `email_outbox`, `auth_email`,
     `contact_email`. `mail_error_text_scan` stays too, and now reads
     `ordo-mail/src/lib.rs` as well.
6. **Updated what lists crates and test binaries.**
   - Root `Cargo.toml` members.
   - `.config/ci-test-map.json`: `smtp`, `mail_api`, `mail_outbox` removed
     from its lists. The map only covers ordo-host files, so ordo-mail
     needs no entry; `scripts/ci-affected.mjs` reads crates from
     `cargo metadata`.
   - `.config/ci-host-timings.json`: the 27 timings of the moved binaries.
   - `coverage/web-inventory.json`, rewritten by its script.
   - Nothing else lists crates: the Dockerfiles copy the whole tree, and
     there is no `deny.toml`.

## Measured, 2026-12-02

| What | Number |
|---|---|
| ordo-host `src/` lines | 162,515 before, 160,358 after |
| ordo-host lines with tests | 326,254 before, 322,372 after |
| ordo-mail lines | 2,630 src, 1,193 tests |
| ordo-mail tests | 45, in 2.95 s under nextest |
| Clean ordo-mail build (own target dir) | 1 min 38 s, on a laptop at load average 72 (other agents' builds); most of it is ordo-exec and its tree |
| Host tests that name mail, plus host and ordo-exec unit tests | 425, all pass |
| What a change to `ordo-mail/src/lib.rs` reaches | ordo-mail, ordo-host, ordo-cli, ordo-console, ordo-playground |
| What a change to `ordo-mail/tests/smtp.rs` reaches | `ordo-mail::smtp` alone |

Before the split, a change to `mail.rs` ran every ordo-host test (`"all"`
in the map). A change to a mail test now runs that test alone.

## Traps

- **Test helpers shared across crates.** A `tests/<x>_support/` module
  cannot be imported by another crate. Move it into the new crate behind a
  `test-support` feature and leave a re-export shim in the host. Do not
  `#[path]` across crates: `ci-affected` would not see the edge.
- **`include_bytes!` fixtures.** The helper's paths point into the host's
  `tests/fixture/`. Copy the files; a library crate must not read the host's
  tree. Regenerating the host's test CA now means copying it again.
- **`&Arc<T>` does not coerce to `&dyn Trait`.** Call sites that held an
  `Arc<Metrics>` need `&*metrics`.
- **Private consts used by the host's leftover.** `OUTBOX` was private;
  the worker's scrub needs it, so it is now `pub`.
- **Doc links to `crate::`.** Intra-doc links to host modules break
  silently in the new crate. Turn them into plain code spans.
- **The test map refuses unknown binaries.** Remove moved binaries from
  `.config/ci-test-map.json`, or `node scripts/ci-affected.test.mjs` fails.
- **Coverage floors.** `coverage/floor.json` has no ordo-mail entry, and
  ordo-host's percent moves when its covered lines leave. Coverage runs
  only on the pull request to main; re-measure there and set both.

## Re-exports that can go later

- `ordo_host::mail::*` (`pub use ordo_mail::*`). About 10 host source files
  and 9 host test files name `crate::mail::` or `ordo_host::mail::`.
- `crates/ordo-host/tests/mail_support/mod.rs`, once the 4 host tests
  (`notes_app`, `store_pool_stress`, `upgrade_continuity`,
  `authz_support`) name `ordo_mail::testing`.
- `crate::passkeys::{SyncPg, Source, scrub}`, once the 4 stores name
  `ordo_exec::sync_pg`.

## Checklist for the next extraction (evolution, then auth)

1. List every `crate::` the module names, with `grep -n "crate::"`. Sort
   each into: a plain utility (move it down to ordo-exec or another lower
   crate), a host service (a trait in the new crate, or in ordo-exec when 2
   crates will need it, implemented by the host), or host wiring (stays in
   the host).
2. Check the reverse too: which host types implement the module's traits,
   and which host code the module calls back. Wiring that names host types
   stays behind as a thin host module.
3. `git mv` the code. Make the host file a
   `pub use new_crate::*` shim plus the wiring.
4. Build the new crate alone, then `cargo tree -p <crate> -e normal` and
   confirm `ordo-host` is absent.
5. Move the unit tests with the code. Move each integration test that
   does not boot a host. Shared test helpers go behind `test-support`.
6. Update root `Cargo.toml`, `.config/ci-test-map.json`,
   `.config/ci-host-timings.json`, `coverage/web-inventory.json` (script),
   and any source scan that reads file paths
   (`grep -rn "src/<module>" crates`).
7. Check `node scripts/ci-affected.mjs --files <list>` for one source file
   and one test file of the new crate.
8. `cargo clippy -p <crate> -p ordo-host --all-targets -- -D warnings`,
   `cargo fmt --all`, the new crate's tests and the host tests that named
   the module.
9. Measure: host lines before and after, the new crate's test time, a
   clean build in its own target dir. Add the numbers here.

Evolution and auth are larger and more tangled than mail: expect more
edges in step 1, and more of them to be traits than utilities. Auth will
need the `scrub_fault`/`StoreFault` path, which today is host code over
`ordo-identity`.

## Evolution

### Stage 1, 2026-12-03: moved inside the host

23 files, 35,502 lines, moved to `crates/ordo-host/src/evolution/`.
`lib.rs` re-exports each at its old path, so no caller or test changed.

- Moved: `versions`, `versions_diff`, `version_removal`, `pin_stream`,
  `deploy_ops`, `evolve`, `evolve_settings`, `precheck`, `prev_offer`,
  `orphan_ops`, `backfill`, `dual_writes`, `every_tenant`,
  `revoked_moves`, `rollouts`, `rollout_strategies`, `branches`,
  `tenant_builds`, `clones`, `rehearsals`, `promotion`, `step_door`,
  `environments`.
- Left out, borderline:
  - `schema_apply` (8,923) and `external_check` (1,124). They form a
    cycle with evolution (see below); the next stage decides.
  - `apply_op` (2,676), the apply door. It is the hub that calls 9
    evolution modules.
  - `tenant_forward` (853), the catch-up after an apply. It names 6
    evolution modules and `supervisor`.
  - `deploy` (2,264), the node's loaded program. Every request path uses it.
  - `release_check`, `windows`, `window_ops`, `tightened`, `fleet`.
- Host `src/` lines: 160,374 before, 160,414 after (`evolution/mod.rs`
  is 34, the re-export block in `lib.rs` 6 more).

### Stage 2, 2026-12-03: the clock down, 5 modules in

- **Clock.** `now_secs` is `ordo_exec::clock::now_secs`;
  `runtime::now_secs` re-exports it. Evolution's 47 calls name the
  ordo-exec path, so evolution no longer names `runtime` at all. The
  identical private copies in `supervisor` and `guess_limits` use it too.
  `ordo-exec`'s `undo.rs` keeps its own: it returns a `Timestamp`.
- **Moved** to `evolution/`, re-exported at the old paths: `tenants`,
  `windows`, `window_ops`, `input_caps`, `grant_kills` (3,797 lines).
  - `tenants`, `windows`, `input_caps` name only evolution.
  - `window_ops` is the op surface for `windows`, like `deploy_ops`. It
    names `apply_op::ApplyOps` and `PLATFORM_VERSION`, 2 edges evolution
    already had.
  - `grant_kills` names `crate::{Fixture, build_specs, op_pin}` in
    `lib.rs`: pure functions over `ordo_conformance::Fixture`, no host
    wiring. A new edge to move down before the crate split.
- Left: nothing from the list.
- Host `src/` lines: 160,395 before, 160,384 after. `evolution/` is
  39,343 of them (29 files); the host outside it is 121,041.

Cycles, counted as: evolution names a host module in code (not doc
comments), and that module names evolution. 16 before stage 2, 13 after.

- Gone: `runtime` (the clock), and `grant_kills`, `input_caps`,
  `tenants`, `windows` (now inside).
- Of stage 1's 7: `schema_apply`, `apply_op`, `deploy`, `spaces` and
  `functions` remain. `grant_kills` is gone. `tenant_forward` was never a
  code cycle: evolution names it only in a doc comment in `versions`.
- Also remaining: `platform_ops` (`PLATFORM_VERSION`), `backups`,
  `release_check`, `mail`, `sinks`, `tenant_ops`.
- New, because `tenants` is now inside: `pause` (`revoked_moves` names
  `pause::roles`; `pause` names `tenants`) and `reap_op` (`branches`
  names `ReapOps`; `reap_op` names `tenants`).

### Stage 3, 2026-12-03: `schema_apply` in

- **Moved** `schema_apply` (8,923 lines) to `evolution/`, re-exported at
  the old path. No behaviour change.
- What it names outside evolution:
  - `crate::Fixture` (`lib.rs`), the `ordo_conformance` re-export.
    `grant_kills` already named it.
  - `apply_op::ApplyLock`, the apply edge evolution already had.
  - `external_check::{check, ExternalReport}`. It names nothing in the
    host, so it is an edge, not a cycle. Left in the host: `serve`,
    `runtime`, `evolve` and `promotion` name it too.
  - `runtime::now_secs` (1 call). It now names `ordo_exec::clock::now_secs`,
    the same function, so no `runtime` edge returns.
- New edges for evolution: none.
- `deploy_ops` moved up to the host as the operations layer, 2026-12-03.
  `VERSION_SOURCE` moved down to `step_door`, re-exported by `deploy_ops`.
- Cycles, same count: 13 before, 12 after. `schema_apply` is gone.
  Left: `apply_op`, `backups`, `deploy`, `functions`, `mail`, `pause`,
  `platform_ops`, `reap_op`, `release_check`, `sinks`, `spaces`,
  `tenant_ops`.
- Edges with no cycle: `external_check`, `node_status`, `peer_client`,
  `share_ops`.

### Stage 4, 2026-12-03: the crate `ordo-evolution`

- **Moved** all 33 files of `crates/ordo-host/src/evolution/` to
  `crates/ordo-evolution/src/`, layer `service`. `mod.rs` became
  `lib.rs`. No behaviour change.
- Dependencies: async-trait, base64, ed25519-dalek, futures, getrandom,
  serde_json, sha2, tokio, and ordo-api, -blob, -commandlog,
  -conformance, -crypto, -env, -exec, -fault, -identity, -mail, -plan,
  -schema, -secevent, -sema, -syntax. No `ordo-host`
  (`cargo tree -p ordo-evolution -e normal`).
- The host re-exports every module at its old path from `ordo_evolution`.
  The facades `branches`, `clones` and `promotion` name
  `ordo_evolution::<m>`. No caller changed.
- Made `pub` for the host, 4 items, each one the compiler named:
  `op_catalog::{count_pair, param_ty_of}`, `revoked_moves::roles`,
  `evolve::reindex_only`. No inherent impl or foreign trait had to move.
- Tests: the lock-key test moved from `apply_op` to `change_lock`, which
  it tests. Its `fnv1a` stays `pub(crate)`.
- Followed the move: `.config/ci-test-map.json` (34 entries out; a change
  to the crate now runs ordo-host whole, as for `ordo-mail`; only
  `environments.rs` had been narrower), `coverage/web-inventory.json`,
  `upload_seam`, `edge_scan` and `stored_bytes_scan` (both now read
  `ordo-evolution/src` too), `g12_guard` (paths under `crates/`). The
  unit entry in the root `Cargo.toml` is gone: the unit is done.
- Host `src/` lines: 161,033 before, 113,801 after. `ordo-evolution/src`:
  47,236.

### What evolution names in the host (step 1)

Plain utilities, to move down:

- `runtime::now_secs` (13 files). It reads `SystemTime`; there is no
  clock seam today. Moved down in stage 2.
- `platform_ops::PLATFORM_VERSION` (9), a constant.
- `release_check::release` (rehearsals), `ORDO_RELEASE` from ordo-plan.
- `share_ops::duration_secs`, `windows::{parse_length, format_utc}`,
  `pause::roles`: text parsing.

Code that depends only on `versions` and could join evolution:

- `tenants` (the registry table), `windows` (`Windows` client),
  `input_caps` (also `evolve_settings`), `grant_kills` (also
  `build_specs` and `op_pin` in `lib.rs`), `backups` (also
  `PLATFORM_VERSION`). All but `backups` joined in stage 2.

Host services, future traits:

- **Apply** (14 files): `apply_op::{ApplyOps, ApplyLock, ApplyRefused,
  Activation, CodeFiles}`. Not in the estimate, and the largest edge.
- **Schema** (14 files): `schema_apply::{Program, BackfillStep,
  SchemaState, bring_forward_from, ...}`. Better moved than traited.
- **TenantDirectory**: `tenant_ops::TenantOps` (branches, clones),
  `spaces::Spaces` (4 files), `tenants::*` (3).
- **DeployState**: `deploy::{Deployment, PinMap, Swapped, MoveOverlays,
  announce_members}` (pin_stream, dual_writes, branches).
- **GrantSink**: `grant_kills::{record_at_switch, read_all}`
  (dual_writes, pin_stream).
- **CodeStore**: `functions::{load_code, store_code, HostFunctions}`.
- **Peers**: `peer_client::PeerClient` (clones, promotion).
- Smaller: `backups::record`, `sinks::*` (clones), `reap_op::ReapOps`
  (branches), `node_status::NodeStatus` (pin_stream).
- Mail: `rollout_strategies` sends an alert through `crate::mail`. That is
  `ordo-mail` now, a direct dependency, no trait.

### What the host names in evolution (step 2)

- `versions` is named by 22 host files. Every split keeps the host
  depending on evolution, never the reverse.
- Cycles to break: `schema_apply`, `apply_op`, `tenant_forward`,
  `deploy`, `spaces`, `functions` and `grant_kills` all name evolution
  and are named by it. Stage 2 recounted them (see above).
- `lib.rs` names `rehearsals` and `revoked_moves` (boot wiring);
  `runtime` names 11 evolution modules (workers, routes).

### The 5-trait estimate

It does not hold as stated.

- Clock is not a seam: one `SystemTime` read. Move it down.
- PinNotifier is `pin_stream` applying pins to `Deployment`. It is the
  same edge as DeployState; fold the two, or keep `pin_stream` in the host
  as wiring.
- TenantDirectory, DeployState and GrantSink hold.
- Missing: Apply and Schema (the largest), CodeStore, Peers.
- Dependencies: DeployState's `deploy` reads `versions` settings, and
  `tenant_ops` reads `versions` and `deploy`. Both point into evolution,
  so the traits are clean once `versions` is in the evolution crate.
  PinNotifier depends on DeployState and GrantSink.

## Auth

### Stage 1, 2026-12-03: moved inside the host

23 modules (`auth.rs` with its `auth/` folder, and 22 single files),
29,098 lines, moved to `crates/ordo-host/src/signin/`. `signin/mod.rs`
(34 lines) declares each. `lib.rs` re-exports each at its old path, so
no caller or test changed. Only paths in source-scan tests, the test map
and the coverage inventory were updated.

- Moved: `auth`, `recovery`, `session_policy`, `oidc`, `guess_limits`,
  `identity_keys`, `contact_email`, `recovery_codes`, `recovery_settings`,
  `credentials`, `sessions`, `passkeys`, `tickets`, `renewal`,
  `admission`, `enrolment`, `email_code`, `second_factors`,
  `second_factor_store`, `security_level`, `federation`, `ceremonies`,
  `principal_directory`.
- Cycles the script lists for `src/signin`: 20.
  `access_template`, `consent`, `console_keys`, `credential_ops`, `mail`,
  `member_ops`, `pause`, `pgsync`, `platform_ops`, `presence`,
  `provision`, `registrations`, `release_ops`, `runtime`, `self_serve`,
  `serve`, `share_accept`, `share_links`, `share_ops`,
  `tenant_providers`.
- Left in the host on purpose: the op surfaces `identity_ops`,
  `credential_ops`, `member_ops`, `profile_ops`, `invite_ops`,
  `people_ops`, `recovery_hold`, `identity_removal`, `console_keys`,
  `consent`, `tenant_providers` and `self_serve`. They are operations,
  a layer above.

### Stage 2, 2026-12-03: the HTTP app moved back up

The HTTP sign-in app is wiring: routes, and an app state holding handles
to host op surfaces. It moved back to `src/auth.rs` (3,168 lines) and
`src/auth/` (20 files, 7,868 lines). `lib.rs` declares `pub mod auth;`
again.

- `store_failure` stayed down, as `src/signin/store_failure.rs` (393
  lines). The lower files use its fault mapping and `StoreFailure`.
- One impl went up with the app: `IntoFault for mail::MailError`, now in
  `auth.rs`, since `mail` is a host service.
- `crate::auth::store_failure::*` and `crate::auth::StoreFailure` still
  resolve, re-exported from `auth.rs`. Files in `src/signin/` name
  `crate::signin::store_failure`.
- Cycles for `src/signin`: 20 before, 8 after. Left: `access_template`,
  `mail`, `member_ops`, `platform_ops`, `presence`, `provision`,
  `runtime`, `share_links`.

### Stage 3, 2026-12-04: the last 8 cycles

Cycles for `src/signin`: 8 before, 0 after. The folder is 18,558 lines.

- Plain names: `ordo_exec::clock::now_secs`, `ordo_mail` items,
  `ordo_exec::erase::SYSTEM_SPACE`, `deployment_ops::PLATFORM_VERSION`.
- Moved down into `signin/`: `access_template` (with its 5 reserved op
  names; `serve.rs` re-exports them), `pgsync`, `layered_limits`,
  `member_ops::ROLES` (to `admission`), `SET_PASSWORD_LIMITS` (to
  `session_policy`), and `Faulty` with `op_store_unavailable` from
  `lib.rs` (to `store_failure`). The `MailError` conversion is in
  `store_failure` too: `MailError` is `ordo-mail`'s type.
- Moved up to the host: the `Admission` type, which holds `MemberOps`,
  as `admission_ops.rs`; `recovery::roles_from`, the door's reader of
  roles, into `recovery_hold`. `crate::admission` and `crate::recovery`
  are facades over both halves.
- One constructor change: `ContactEmails` no longer reads the op
  catalogue. The host gives it the platform op names with
  `with_platform_ops`. The 1 runtime site and 5 test sites pass them.
- No interface was added for sign-in.

### Stage 4, 2026-12-04: the crate `ordo-signin`

- **Moved** all 27 files of `crates/ordo-host/src/signin/` to
  `crates/ordo-signin/src/`, layer `service`. `mod.rs` became `lib.rs`.
  No behaviour change.
- Dependencies: axum, ed25519-dalek, hyper, hyper-util, http-body-util,
  rustls, tokio-rustls, webpki-roots, serde_json, sha2, tokio, and
  ordo-api, -commandlog, -crypto, -egress, -env, -evolution, -exec,
  -fault, -identity, -mail, -secevent. No `ordo-host`
  (`cargo tree -p ordo-signin -e normal`).
- Inside the crate, `crate::signin::` became `crate::`, and the one
  evolution path, `deployment_ops::PLATFORM_VERSION`, names
  `ordo_evolution`. Doc links to host modules are plain code spans.
- The host re-exports every module at its old path from `ordo_signin`.
  The facades `admission` and `recovery` name `ordo_signin::<m>`.
  No caller changed.
- Made `pub` for the host, 7 items, each one the compiler named:
  `APP_KEY` in `session_policy`, `contact_email` and `guess_limits`;
  `admission::{newcomer_want, render_providers}` and the fields
  `PolicyStore::{pool, levels}`. The host's `mail.rs` names
  `ordo_exec::sync_pg::scrub` instead of the private re-export in
  `passkeys`.
- `#[non_exhaustive]` came off 6 error enums the host matches whole:
  `TicketError`, `recovery::{OpenError, CompleteError}`, `CodeError`,
  `ConfirmError`, `KeyEnrolError`. Inside one crate it had no effect, so
  the host's matches stay exhaustive. The CLI's catch-all arm on
  `OpenError` became unreachable and went.
- No inherent impl or foreign trait had to move. No unit test needed a
  host helper.
- Followed the move: `.config/ci-test-map.json` (27 entries out; a change
  to the crate now runs ordo-host whole, as for `ordo-evolution`),
  `ci-affected.test.mjs`, `coverage/web-inventory.json`, `edge_scan` and
  `stored_bytes_scan` (both now read `ordo-signin/src` too),
  `auth_store_failure_scan`, `mail_error_text_scan`,
  `provider_client_scan`, `g12_guard`. The unit entry in the root
  `Cargo.toml` is gone: the unit is done.
- Host `src/` lines: 113,890 before, 95,331 after. `ordo-signin/src`:
  18,549.

### Stage 5, 2026-12-04: `console_keys` and `self_serve` lower halves

- **`console_keys`** (1,136 lines) split. Down to
  `ordo-signin/src/console_keys.rs` (803 lines): the op names, the key
  store and its tables, sign-in by challenge and signature,
  `is_console_session`, `Reach`, `TENANT_REACH_SECS`, `verify`, `record`
  and all 3 unit tests. Up in `ordo-host/src/console_key_ops.rs` (348
  lines): `NEVER_EXEMPT` (names `rehearsals`), `TENANT_OPS_OPEN` (op names
  of 9 host modules), `console_may`, `specs` (names `platform_ops`) and
  `ConsoleKeyOps`.
- **`self_serve`** (773 lines) split. Down to
  `ordo-signin/src/self_serve.rs` (350 lines): the op name, the setting's
  words, `Setting`, `SelfServeStore`, the tables, the readback, the
  census, `Counted`, `Given` and `STUCK_REASON`. Up in
  `ordo-host/src/self_serve_ops.rs` (435 lines): `SelfServeConfig` (names
  `tenant_setup`), the boot seeding, `SelfServeOps`, `Refusal`, `Signup`
  and `OwnStatus` (name `tenants`, `tenant_ops`, `runtime`).
- `Refusal` stayed up: it is `#[non_exhaustive]`, and across a crate
  boundary that would force a catch-all arm on 3 callers.
- `SelfServeStore::boot` became the host's free function
  `self_serve::boot(&store, &env, at)`: it reads `SelfServeConfig`.
  Callers: `runtime/door.rs` and `tests/provision_own.rs`.
- Made `pub` for the host: `KeyRow::json`, `mint_id`,
  `SelfServeStore::{pool, stored, put}`, `Limit::allows`, `Counted::kind`,
  `MODE_KEY` and `PER_HOUR_KEY` (were `pub(crate)`).
- Facades `console_keys` and `self_serve` in the host's `lib.rs` name
  both halves at the old paths. `ordo-signin` gained `getrandom`.
- Followed the move: `.config/ci-test-map.json`, `g12_guard`,
  `coverage/web-inventory.json`.

### Stage 6, 2026-12-04: `tenant_providers` cut by responsibility

- **`tenant_providers`** (1,476 lines) had one type, `TenantConnections`,
  holding storage, the sign-in resolver and the op bodies in one `impl`.
  Its one host tie below the ops was `pool()`, which asks `MemberOps`
  for the tenant's database. The cut: the pool is passed in, no trait.
- **Down** to `ordo-signin/src/tenant_providers.rs` (1,029 lines): the
  setting, op names, `Kind`, `Settings` and its JSON, `Row`, `Live`,
  `Resolved`, `Without`, the lock settings, all 4 unit tests, and 2 types:
  - `TenantProviderStore` (`keys`, the made-table set): `ensure`, `rows`,
    `insert`, `rewrite`, `retire`, `seal`, `open`. Each takes the pool.
  - `TenantProviderResolver` (holds the store, `directory`, `ceremonies`,
    `transports`, `returns`, `oidc`, the built-provider cache): `check`,
    `build`, `resolve_row`, `forget`, `tenant_owned`, `keeps_on`,
    `lock_on`, `release`, `callback_url`.
- **Up** in `ordo-host/src/tenant_provider_ops.rs` (650 lines):
  `TenantConnections` (`enabled`, `members`, `resolver`, `home`,
  `admission`, `lock_wait_ms`) and `specs`. It finds the pool through
  `MemberOps` and keeps `resolve`, `public_list`, `lock`, `guarded`,
  `hold_if_kept`, `member_change` (names `member_ops`), `arrive` (names
  `admission_ops`) and the ops `execute`, `add`, `update`, `retire`,
  `list`, which note through `MemberOps`.
- `guarded`, `hold_if_kept` and `lock` stayed up: the lock is taken on the
  pool `MemberOps` finds. `lock` still starts its deadline before it asks
  for the pool, so the wait is measured from the call as before.
- Every old method keeps its name and caller; `tenant_owned`, `release`
  and `callback_url` are 1-line delegations.
- Callers changed: only `tests/auth_tenant_providers.rs`, which read the
  moved fields (`h.tc.keys` is now `h.tc.resolver.store.keys`).
- Made `pub` for the host: `refused`, `list`, `Kind::parse`,
  `Settings::to_json`, `Row` and its fields. No marker removed.
- Followed the move: `.config/ci-test-map.json`,
  `custody_error_text_scan`, `provider_client_scan`,
  `coverage/web-inventory.json`, `plan-tenant-providers.md`.

## Observability

### 2026-12-04: the crate `ordo-metrics`

- **The unit**: `metrics` (2,066 lines), `observed_cost` (657),
  `node_status` (148) and `decrypt_seen` (255). Together they named 2
  host items. `decrypt_seen` names nothing in the host and is named only
  by `metrics` and `runtime/serving`, so it went down too.
- **Stayed up**: `fleet` (449 lines). It is an op surface over
  `spaces`, `tenants` and `versions`, and nothing in the unit names it.
- **Moved** the 4 files to `crates/ordo-metrics/src/`, layer `service`.
  No behaviour change. `MeteredExecutor` and the `observedCost` op went
  down whole: neither names `platform_ops` or `runtime`.
- **Edges cut**, both plain constants moved down:
  - `quotas::LEDGER_ENV` now lives in `metrics`, beside the usage
    ledger it switches on. `quotas` re-exports it.
  - `PLATFORM_VERSION` now lives in `ordo-api`, beside `OpSpec`. Both
    `deployment_ops` and `platform_ops` re-export it.
- Dependencies: futures, serde_json, tokio, and ordo-api, -commandlog,
  -crypto, -env, -exec, -secevent. No `ordo-host`, `ordo-evolution` or
  `ordo-signin` (`cargo tree -p ordo-metrics -e normal`).
- The host re-exports the 4 modules at their old paths from
  `ordo_metrics`. No caller or test changed its imports. No facade was
  needed: nothing of a moved module stayed up.
- Made `pub`: none. Every item the host names was `pub` already. No
  inherent impl or foreign trait had to move.
- Tests: the 21 unit tests moved with their code.
- Followed the move: `.config/ci-test-map.json` (4 entries out; a change
  to the crate runs ordo-host whole, as for `ordo-evolution`),
  `coverage/web-inventory.json`, `edge_scan` and `stored_bytes_scan`
  (both now read `ordo-metrics/src` too).
- Host `src/` lines: 114,101 before, 110,975 after. `ordo-metrics/src`:
  3,144.

## The pool

### 2026-12-04: the crate `ordo-pool`

`ordo-exec` was 40,977 lines in 41 files. The database pool inside it
now is its own crate, layer `language`, below `ordo-exec`.

- **Moved whole** (`git mv`, 15 files): `pool_error`, `clock`, `dburl`,
  `bridge`, `sync_pg`, `metrics`, `holders`, `incident`, `jobs`,
  `fleet`, `nodes`, `usage`, `nfc`, `keystore`, `shape`.
- **Cut out of `lib.rs`** (about 2,100 lines): `Pool`, `PoolConfig`,
  `PoolLimits`, `PoolClock`, `TxConn`, `TextRow`, `Permit`, `OpClass`,
  `Isolation`, the schema settings, `probe`, `create_database`,
  `drop_database`, the retry backoff and its tests, and `sql_lit`, into
  `ordo-pool/src/lib.rs`. The replay journal (`REPLAY_DDL`,
  `LeaseState`, `claim_lease`, `complete_lease`) into `replay.rs`.
- **Text moved down** for `Pool::ensure_platform_tables`, into
  `platform_ddl.rs`: the DDL of `$commandlog`, `$secevents`,
  `$triggerbatches`, `$importmap`, `$renames`, `$fills`, `$held` and
  `$seals`. Each old module re-exports its statement.
- **The dial gate** (`TENANT_DIAL_*`, `tenant_dial_wait`,
  `tenant_dial_concurrency`, `wait_for_dial_gate`) moved from `route` to
  `dial_gate.rs`; `route` re-exports it.
- **Stayed in `ordo-exec`**, as traits, because the code is the
  executor's or the log's, and an inherent `impl` cannot stay behind:
  - `CommandLogTx` (`append_group`, `put_checkpoint`) in `commandlog`.
  - `SecurityLogTx` (`append_security_entry`,
    `put_security_checkpoint`) in `secevent`.
  - `PoolOverlay` (`with_overlay`, `overlay`) in `overlay`. The pool
    holds the overlay as `Arc<dyn Any + Send + Sync>`, because
    `MoveOverlay` is worked out from the schema. The trait is the only
    way in and out.
  - Callers import the trait: 33 files in `ordo-exec`, `ordo-host`,
    `ordo-cli` and `ordo-evolution`.
- **Made `pub`** for `ordo-exec`: `Pool::observer`, `Pool::lost_race`,
  `PoolError::exhausted`, `runs_alone`, `wait_for_dial_gate`, and the
  new `TxConn::pool` accessor (the field stays private).
- Dependencies: getrandom, serde_json, tokio, tokio-postgres, and
  ordo-commandlog, -crypto, -env, -fault, -plan, -schema, -syntax.
  `ordo-plan` is there for 2 constants (`REGEX_MAX_LEN_GUC` and its
  default); `ordo-schema` for `ddl::q` and `shape`'s `Schema`. Those 2
  set the layer to `language`. No `ordo-exec` or `ordo-host`
  (`cargo tree -p ordo-pool -e normal`).
- `ordo-exec` re-exports the crate whole (`pub use ordo_pool::*`), so
  every `ordo_exec::` path still resolves.
- Followed the move: `db_error_text_scan` and `custody_error_text_scan`
  read `ordo-pool/src`; `http.rs`'s prefix scan reads the pool's
  `lib.rs` too; the verifier's `offline` test forbids `ordo-pool`;
  `coverage/web-inventory.json`. `.config/ci-test-map.json` maps only
  host files, and `ci-affected` finds `ordo-pool`'s dependents from the
  manifests: a change to it runs what a change to `ordo-exec` ran, plus
  `ordo-pool`.
- Integration tests of the pool (`tests/pool.rs`, `pool_idle`,
  `dial_wait`, `jobs`, `keystore`, `nfc`, `shape`, `platform_tables`)
  stay in `ordo-exec` for now. They name `ordo_exec::` paths that still
  resolve.
- Lines: `ordo-exec/src` 40,977 before, 33,331 after (28 files).
  `ordo-pool/src`: 7,790 in 19 files.
- **Dropped `ordo-exec`** (second commit): `ordo-mail` and
  `ordo-identity-service` name `ordo_pool::` and depend on it alone.
  `ordo-identity-service` still reaches `ordo-exec` in tests, through
  its dev-dependency `ordo-console`.
- **Kept `ordo-exec`**: `ordo-console` names `registry::active_version`
  and `route::SinglePool`, which are the executor's. `ordo-egress`
  never depended on it (its manifest forbids it); only its docs name it.

## Federation

### 2026-12-04: the crate `ordo-peer`

Calls between deployments, layer `service`. The 5 evolution op files
(`apply_op`, `branch_ops`, `clone_ops`, `promotion_ops`, `deploy_ops`)
and `runtime/` name `peer_client`; that edge now points down.

- **Moved** to `crates/ordo-peer/src/`: `peer_client`, `peer_key`,
  `peer_reads`, `consumer_grants`, and 2 files cut out first:
  - `peer_settings`: `PeerSettings` and its 5 settings, out of
    `peer_door`. The client and the peer reads read them.
  - `peer_uses`: the lower half of `peer_ops`. The op names, the
    recorded uses (`record`, `recorded`, `breaks`) and the consumer's
    `check_uses`.
- **Stayed up**, as operations and wiring:
  - `peer_door`: the granter's HTTP door. It holds `auth::AuthState` and
    admits through `self_serve`. It re-exports `peer_settings`.
  - `peer_ops`: the op specs, the `PeerOps` state (holds the door) and
    its `execute`. It re-exports `peer_uses`, so every `peer_ops::` path
    still resolves.
- Edges cut: `peer_door` from `peer_client`, `peer_reads` and
  `consumer_grants` (`PeerSettings` moved down; 1 doc link became a code
  span); `peer_ops` from `peer_client` and `consumer_grants` (they name
  `peer_uses`); `apply_op` in `consumer_grants` was a doc link, now a
  code span. `platform_ops` was named only by the specs, which stayed up.
  No interface was added.
- Dependencies: async-trait, ed25519-dalek, futures, regex, serde_json,
  tokio, and ordo-api, -blob, -crypto, -env, -evolution (`versions`,
  `deployment_ops`' client slot for `give`/`of`), -exec, -identity,
  -schema, -signin (`identity_keys`, `federation::prefix`), -syntax. No
  `ordo-host` (`cargo tree -p ordo-peer -e normal`). The host no longer
  needs `regex`.
- The host re-exports the 6 modules at their old paths from `ordo_peer`.
  No caller or test changed its imports.
- Made `pub`: nothing; every item the host names was already `pub`. No
  inherent impl or foreign trait had to move, and no `#[non_exhaustive]`
  came off.
- Followed the move: `.config/ci-test-map.json` (4 entries out),
  `coverage/web-inventory.json`, `edge_scan` and `stored_bytes_scan`
  (both now read `ordo-peer/src` too).
- Host `src/` lines: 95,542 before, 92,453 after. `ordo-peer/src`:
  3,146.

## Tests moved out of the host, 2026-12-04

A test file moves when it names no host module and declares no helper
module that needs the host. Each went to the highest lower crate it names,
with `ordo_host::` rewritten to that crate. All of them use Postgres, so
all of them run in the `rest` shards of CI.

| Home | Files | Tests |
|---|---|---|
| `ordo-evolution` | `apply_lock_timeout`, `apply_not_valid`, `backfill`, `backfill_moves`, `json_schema_change`, `mapping_edge_cases`, `revert_past_rescale`, `take_param`, `text_param_bound` | 59 |
| `ordo-signin` | `tickets`, `auth_durability` | 37 |
| `ordo-metrics` | `decrypt_seen`, `lock_wait` | 6 |

- 13 of 198 files moved. 185 stayed.
- Dev-dependency added: `ordo-conformance` in `ordo-metrics` and
  `ordo-signin` (`ordo-evolution` has it already).
- `take_param`'s `seeded-once` group in `.config/nextest.toml` now names
  `ordo-evolution::take_param`.
- The timings of the moved tests are renamed to their new binary in
  `.config/ci-host-timings.json`, so the `rest` shards stay balanced.
- A change to a moved test now runs that binary alone. A change to a
  home crate's source reaches its own tests.
- No moved test shares a database name with a test that stayed.

What holds the other 185 back (files naming the module or helper; one file
names several):

| Host item | Files |
|---|---|
| `deploy` | 64 |
| `IdentityAccess` (crate root) | 55 |
| `spaces` | 47 |
| `apply_op` | 45 |
| `runtime` | 43 |
| `platform_ops` | 40 |
| `FixtureExecutor` (crate root) | 39 |
| `auth` | 36 |
| `grants` | 32 |
| `DEFAULT_SPACE` (crate root) | 30 |

- 14 stayed with no host module named: 10 source scans (including
  `one_resolver` and `upload_seam`), 2 app tests that run the host binary
  (`marketing_site_app`, `shopfront_app`), `email_outbox` (needs a booted
  host) and `fleet_view`. `fleet_view` names only `ordo-exec` and could
  move there.
- 12 files declare `refine_support` and 12 `oauth2_support`; both read
  the host.
- 43 files name exactly 1 host item. `apply_op` alone holds 10 of them
  back, `refine_support` 6, `secdrain` 4. Lifting `apply_op` frees the
  most.

## Security stream

### 2026-12-04: the crate `ordo-secstream`

The security stream over Postgres, layer `service`. A new crate, not a
join: `ordo-secevent` stays driver-free on purpose (a third party's
verifier must not pull a database driver), and `ordo-metrics` would gain
`ordo-egress` and 3,500 lines that are not observability.

- **Moved whole** to `crates/ordo-secstream/src/`: `secdrain` (1,286
  lines), `attest` (290), `attest_ops` (746), `attestdrain` (516),
  `boot_record` (260) and `security_record` (375). None names `runtime`,
  `platform_ops` state or `serve`. `attest_ops` holds no specs (they are
  in `platform_ops::specs`) and its state is a pool, a resolver and the
  recorder. `security_record`'s spec and `execute` read only the control
  pool. Both went down whole, as `observedCost` did.
- **Stayed up**: `tightened` (157 lines). It builds
  `runtime::BootRefusal`, which holds `ProvisionRefusal` and
  `LoadRefusal`. Nothing in the unit names it.
- **Edges cut**: `metrics::Metrics` (2 files) now names `ordo_metrics`;
  `platform_ops::PLATFORM_VERSION` was already `ordo_api::PLATFORM_VERSION`.
  3 doc links to host items became code spans. No interface was added.
- Dependencies: async-trait, serde_json, sha2, tokio, and ordo-api,
  -commandlog, -crypto, -egress, -env, -exec, -fault, -metrics,
  -secevent. No `ordo-host` (`cargo tree -p ordo-secstream -e normal`).
- The host re-exports the 6 modules at their old paths from
  `ordo_secstream`. No caller or test changed its imports.
- Made `pub`: nothing. No inherent impl or foreign trait had to move, and
  no `#[non_exhaustive]` came off.
- Tests: the 6 unit tests (`boot_record` 4, `security_record` 2) moved.
- Followed the move: `.config/ci-test-map.json` (6 entries out),
  `coverage/web-inventory.json`, `edge_scan` and `stored_bytes_scan` (both
  now read `ordo-secstream/src` too), `custody_error_text_scan` (reads
  `secdrain` at its new path), `security/attack-catalog/COVERAGE.md`.
- Host `src/` lines: 89,328 before, 85,856 after. `ordo-secstream/src`:
  3,489.

## The crate `ordo-deployment-core` (ruled 2026-12-04, built 2026-12-04)

The owner's name and scope (board `deployment-core-crate`): what holds
the deployment's loaded programs and versions, and routes an incoming
call to its space and version.

- **In:** `deploy.rs` (load, check, hold, swap, pins), `shape.rs` (the
  load gate), `spaces.rs` (routing), the pause state from `pause.rs`
  (about 240 lines), `invalidation.rs` (its index is derived from the
  loaded program and must change with a swap).
- **Out:** running ops (`ordo-exec` is the engine; the door's adapter
  `executor.rs` and `refine_call.rs` stay in the host), changing the
  program (`ordo-evolution`), the workers, the function engine.
- **`replay.rs` moved to `ordo-exec`** (built 2026-12-04, as
  `replay_cache.rs`), with op writes. `ordo-exec` takes `ordo-api` as a
  dependency for the interface; every crate that uses `ordo-exec`
  already uses `ordo-api`. `ordo_host::replay` re-exports it. The two
  replay suites moved to `crates/ordo-exec/tests/`.
- **Before the lift, so the crate does not depend on `ordo-signin`:**
  1. `deploy` is handed the platform op specs and manifests at the 2
     places it still calls `platform_ops` (it already takes them as a
     parameter elsewhere). **Done 2026-12-04:** `boot_serving`,
     `empty_serving` and `pinned_serving` take a `PlatformCatalogue`;
     the host's `*_with_platform_ops` (in `platform_ops.rs`) hand in
     `platform_ops::catalogue()`. They are inherent methods, so at the
     lift they become host functions.
  2. `shape` is handed sign-in's table definitions, not
     `principal_directory::directory_ddl()`. **Done 2026-12-04, moved
     down, not handed in:** the 6 directory definitions and
     `directory_ddl()` are in `ordo-pool/src/platform_ddl.rs` beside the
     other platform tables; `principal_directory` re-exports them.
     Handing them in reached about 49 call sites, and they are plain
     table text like the 8 already there.
  3. `Faulty` and `op_store_unavailable` move from `ordo-signin` to
     `ordo-fault`. **Done 2026-12-04:** the trait is in `ordo-fault`,
     each impl beside its type (`ordo-pool`, `ordo-exec/src/faulty.rs`),
     the function in `ordo-api` beside `ExecError::of_fault`.
  4. The untyped `peer_client` slot leaves `DeploymentOps`; the host's
     op surfaces hold the client. Done 2026-12-04: `PlatformOps::peers`
     reads the client the peer ops already hold and hands it to the
     deploy, apply, branch and clone ops as a `peers` parameter.
  5. `compile_stored` (14 lines) moves down from `release_check`.
     **Done 2026-12-04:** it and `TEST_UNCOMPILABLE` are in `deploy.rs`;
     `release_check` re-exports both.
- Only 2 or 3 of the 64 test files naming `deploy` or `spaces` can move
  with it; the rest also need the access engine and the grants registry.

### 2026-12-04: built

Layer `service`. What a replica holds of its deployment.

- **Moved whole** to `crates/ordo-deployment-core/src/`: `deploy`
  (2,322 lines), `spaces` (1,444), `invalidation` (670), `shape` (557)
  and `pause_state` (184). In code they named only each other and
  modules the host re-exports from lower crates; those paths now name
  `ordo_evolution` and `ordo_metrics`. 10 doc links to host items
  (`serve`, `provision`, `platform_ops`, `pin_stream`, `tenant_forward`,
  `FixtureExecutor`) became code spans; 2 spans (`pause::gate`,
  `apply_op`) lost their `crate::`.
- **Dependencies:** futures, getrandom, serde_json, tokio, and ordo-api,
  -commandlog, -conformance, -crypto, -evolution, -exec, -fault,
  -identity, -metrics, -plan, -schema, -sema, -syntax. No `ordo-host`,
  `ordo-signin`, `ordo-peer` or `ordo-secstream`
  (`cargo tree -p ordo-deployment-core -e normal`).
- The host re-exports the 5 modules at their old paths. No caller
  changed its imports except for the constructors below.
- **Constructors:** `Deployment::{boot,empty,pinned}_with_platform_ops`
  were inherent methods in `platform_ops.rs` on what is now a foreign
  type. They are free functions in `platform_ops` with the same names
  and arguments. 42 call sites changed: 4 in host `src`, 36 in host
  tests, 2 in `ordo-cli` tests, 0 in `ordo-console` and
  `ordo-playground`.
- **Moved down:** `impl Faulty for SpaceRefusal`, from the host's
  `executor.rs` to `spaces.rs` beside the type.
- **Made `pub`:** `spaces::kept_on_shared` (the deploy op reads it). No
  `#[non_exhaustive]` came off. No trait was added.
- **Tests moved** to `crates/ordo-deployment-core/tests/`:
  `deployment_schema` (7), `invalidation_routing` (1), `money_places`
  (8), `schema_behind` (6). 22 tests, all on Postgres, in the `rest`
  shards; their timings are renamed in `.config/ci-host-timings.json`.
  `versions_memory` could move too but stays: `scripts/ci-test-shard.sh`
  names it as a host binary in `PERF`, `PERF_ONLY_HOST` and the `perf`
  build, which is more than a rename.
- **Followed the move:** `.config/ci-test-map.json` (5 entries out; a
  change to the crate reaches the host's tests whole, as for
  `ordo-evolution`), `edge_scan` and `stored_bytes_scan` (read the new
  crate's `src` too), `coverage/web-inventory.json`, a path in
  `health.rs`.
- Host `src/` lines: 84,477 before, 79,293 after.
  `ordo-deployment-core/src`: 5,208.

## Where this stands, 2026-12-03 (read this first in a new session)

**Closed 2026-12-05.** The restructuring is finished as far as it was
taken, and work goes back to evolution and federation. PR 137 to 185 are
merged (170 was closed unmerged). The numbers, measured on `bleeding`:

| | Start (2026-12-02) | End (2026-12-05) |
|---|---|---|
| `ordo-host` `src` | 161,033 lines | 80,396 |
| Crates | 27 | 35 (8 split out) |
| Largest dependency cycle in the host | 67 files | 4 |
| In `ordo-evolution`, `ordo-exec`, `ordo-signin` | 21, 8, 9 | 5, 3, 2 |
| Functions over 150 lines | about 155 | 137 (31 broken up) |
| Unit coverage | 87.03% | 87.90%, every floor passing |
| A CI round | about 12 min | about 10 min, set by the host shards |

What holds it in place: `node scripts/layers.mjs` (layers),
`scripts/dep-graph/check.sh` (cycle limits for 5 crates), the scan tests
(rule 9), `coverage/floor.json`, and a full Rust run on every push to
`bleeding` that is never cancelled.

What was decided against, with the reason, so it is not tried again
blind: picking CI tests by the file graph (item 15), grouping host test
files (PR 170), untangling the lower crates for test reach (item 16), an
`ordo-tenants` crate.

The owner answered both Future tasks on 2026-12-05 (after the close).
`split-the-two-broad-files-in`: "now". Done in PR 187: `versions.rs`
(5,370 lines) is `versions/`, 10 files, and `schema_apply.rs` (9,561) is
`schema_apply/`, 20 files; code moved, nothing rewritten.
`rule-9-the-database-error-loses`: yes to all 3. A busy apply answers
`server_busy` (built next); the typed write-path error and the one
shared door client wait until evolution and federation are finished.
Items 1 to 20 below are the record.

Merged into bleeding: PR 137 and 138 (CI tiers, parallel e2e), PR 140
(flakes), PR 139 (`ordo-mail`), PR 141 to 143 (evolution moved under
`src/evolution/`, the clock down to `ordo-exec`, 5 modules and
`schema_apply` in).

**The standing rules** (AGENTS.md):

- Rule 11: reuse before writing; code in its layer; one set of checks per
  end.
- Rule 12: every crate states its layer; `node scripts/layers.mjs`
  refuses a crate reaching up and a new cycle. The 12 cycles evolution
  has left are listed in the root `Cargo.toml`
  (`workspace.metadata.ordo.units`), and the list only shrinks.
- Move first, interface last. For evolution expect about 3 interfaces
  (the running deployment, the tenant directory, open connections), not
  the 8 the stage 1 inventory suggested.

**What the owner and Claude settled in conversation, and what is next:**

1. `apply_op` is not moved into evolution whole, and gets no interface
   over its 23 parts. Its change lock and its ops context moved down into
   evolution, renamed for what they are: `change_lock::ChangeLock` and
   `deployment_ops::DeploymentOps`. Apply stays a layer above. Built
   2026-12-03.
2. There are 3 layers: **carry out** (execute schema steps, activate a
   version), **logistics** (apply, evolve steps, moves, rollouts: what to
   do and in what order), **operations** (what users call: `deploy_ops`,
   `branches`, `promotion`).
3. **The routes were compared, 2026-12-03.** See "The routes, compared"
   below. Built from it: one load gate, `schema_apply::holds`, for the
   activation of a stored version, a revoke's move and a rollout's end,
   and the setting `rollout.end_when_behind` (owner, 2026-12-03: "It
   should wait or warn of a possible failure. (make it configurable)").
   **Built next, 2026-12-03 (PR 146):** a step finishes
   one way. `schema_apply::land_step` checks the held rows, sends the
   end's statements, and clears `$fills` and `$held`.
   `schema_apply::record_step` reads the database against the schema,
   then records the version. The evolve end and the soak close call
   both. Every send of steps outside an apply goes through
   `schema_apply::execute_recorded`, which writes a `$migrations` row
   when it fails and never moves the recorded version.
   Gap 2 was proven and fixed in the same PR: every route to "active"
   calls one trade, `schema_apply::trade_kept`.
4. **The cycles are gone, 2026-12-03: 12 to 0.** How each went:
   - Plain utilities moved down: `PLATFORM_VERSION` (to
     `deployment_ops`), `pause::roles` (to `revoked_moves`),
     `release_check::release` (rehearsals reads `ORDO_RELEASE`), mail
     (evolution names `ordo_mail`), `MoveOverlays` (to `dual_writes`),
     `ApplyRefused` (to `evolution/apply_refused.rs`), `SinkScope` (to
     `clones`), `backups.rs` whole.
   - Operations moved up to the host, a layer above apply: `deploy_ops`
     and `pin_stream` whole; the op halves of `branches`, `promotion`
     and `clones` as `branch_ops.rs`, `promotion_ops.rs`,
     `clone_ops.rs`. `lib.rs` keeps `crate::branches`, `crate::promotion`
     and `crate::clones` as facades over both halves, so no caller
     changed. Files inside evolution name `crate::evolution::<m>`, never
     the facade.
   - One interface, for live state: `deployment_ops::ServingNode` (4
     methods), implemented by `spaces::Spaces`.
   - One opaque slot, `DeploymentOps.peer_client`, carried the host's
     peer client without naming its type. Gone 2026-12-04: the host hands
     the client to the ops that need it (`PlatformOps::peers`).
   - `rehearsals::execute` takes the context and the keys, no longer
     `CloneOps`.
   - The work was planned in one session and done by 6 parallel agents
     in worktrees, each checked by clippy and `layers.mjs`, merged here.
5. `src/evolution/` is the crate `ordo-evolution`, layer `service`.
   Built 2026-12-03 (Stage 4 above).
6. Sign-in is the crate `ordo-signin`, layer `service`. Built
   2026-12-04 (Auth, Stage 4). The HTTP app and the op surfaces stay in
   the host.
7. `runtime.rs` and `platform_ops.rs` are split into submodules inside
   the host, moves only (2026-12-04). Every old path still resolves
   through `pub use` in the parent.
   - `runtime/`: `assemble` 2,652 lines, `config` 1,939, `door` 755,
     `access` 716, `supervisor` 652, `credentials` 538, `custody` 508,
     `deploy_listener` 464, `serving` 433, `blob` 145. Parent 77.
   - `platform_ops/`: `specs` 1,663, `dispatch` 645, `handles` 616,
     `gates` 191, `manifest` 145, `executor` 96. Parent 184.
   - Item names before and after are identical (76 and 24). Nothing
     became `pub`; shared privates are `pub(super)`.
   - Not done, a separate step: helpers for the repeated shapes (38
     "wired no state" accessors, about 40 dispatch arms, 54 direct
     environment reads), and breaking up `assemble_program` (2,141
     lines) and the other long functions.
   - **Done for `platform_ops`, 2026-12-04, no behaviour change.**
     `handles.rs` 616 to 621 lines plus a 94-line test; `dispatch.rs`
     645 to 558.
     - `handles::wired(slot, registered, for_what)` builds all 26
       "wired no state" refusals (10 accessors, 16 inline in dispatch).
     - `handles::configured(slot, why)` serves the 9 sign-in refusals
       (`TenantRefused`, whole message passed).
     - All 35 messages were checked byte for byte against the old
       literals; a unit test pins 4 of them.
     - `dispatch::person` resolves the caller's principal at 5 sites;
       `dispatch::closed_to_tenant` is the one template check for the 3
       tenant setters.
     - Arms: none collapsed. Each surface already has one arm that calls
       its own `execute`; the per-name arms (exit, attest, buckets,
       apply) call different methods. Admission's guard is an or-pattern.
   - Left, with the reason:
     - The 37 `with_*` builders: typed, greppable API used by
       `runtime/door.rs` and tests; a macro would hide them.
     - The bucket refusal carries two runs of 18 spaces (a lost line
       continuation). Fixing it changes the text; a separate change.
     - The sign-in messages are passed whole: 2 wordings ("has no
       authentication configured ... so X", "X need(s) sign-in"), and
       `need`/`needs` varies, so a template would not shorten them.
     - `release_ops` and `member_ops` both wrap their call in
       `tenant_connections.guarded`, but build `Without` differently.
     - The 54 direct environment reads and `assemble_program` are
       untouched.
8. The host's `lib.rs` is split by concern, moves only (2026-12-04).
   It keeps the crate docs, the module list, the re-exports and facades,
   `DEFAULT_SPACE` and `deployment_space`: 284 lines, from 3,368.
   - New files: `access` 1,386 lines (`IdentityAccess`), `engine` 760
     (the engine builders, `Served`), `executor` 652 (`FixtureExecutor`,
     `classify`, `exec_failure`, the source literals), `catalog` 291,
     `member_access` 68.
   - Every moved item is re-exported at its old root path. Item names
     before and after are identical (36). Nothing changed visibility.
   - Only `catalog` names nothing in the host but `manifests` (a
     re-export of `ordo-evolution`). `executor` names `spaces` and
     `refine_call`; `access` and `engine` name several host modules
     (`deploy`, `peer_door`, `platform_ops`, `serve` and others).
9. The host's operation surfaces are grouped in folders, moves only
   (2026-12-04). Each module is re-exported at its old root path.
   - `evolution_ops/` (over `ordo-evolution`): `apply_op`, `deploy_ops`,
     `branch_ops`, `promotion_ops`, `clone_ops`, `pin_stream`.
   - `signin_ops/` (over `ordo-signin`): `identity_ops`, `credential_ops`,
     `member_ops`, `profile_ops`, `invite_ops`, `people_ops`,
     `admission_ops`, `recovery_hold`, `identity_removal`,
     `console_key_ops`, `self_serve_ops`, `tenant_provider_ops`, `consent`.
   - Not grouped: the tenant lifecycle files, which are tangled with
     `tenant_ops.rs`; `auth.rs` and `auth/`.
   - `catalog` moved down to `ordo-evolution` beside `op_catalog`. It named
     only `manifests`. `collect_entities` became `pub` there; the host
     re-exports it `pub(crate)` and the four public items at the root.
10. `deploy_ops::execute` is broken up, moves only (2026-12-04). It was
    1 function of 1,078 lines; it is 106 now, a table of ops.
    - 29 private functions, each moved as it was: 23 arms (the 3 guarded
      `setPromotionSetting` arms count 3), and the
      6 setting groups of `setVersionSetting` (rollout, backfill, soak,
      windows, input caps, evolve). Longest: `activate` 94 lines,
      `set_version_setting` 80, `version_source` 50, `promote` 49,
      `version_settings` 49.
    - The early `return Ok(ExecResult { rows: vec![row] })` in the
      setting groups became `Ok(row)`: `execute` wraps every row that way.
    - 4 helpers for real duplication: `setting_answer` (5 setting
      groups), `read_ordinal` (3), `own_of` (5), `chain_json` (6).
    - Left: the 3 short arms (`versions`, `diff`, `revoked`) stay inline;
      `soak.length`'s answer records a literal name, so it keeps its own
      tail; the prune and preview setting arms differ in method, error
      text and record kind; the `value`/`reason` reads are one line each.
11. `assemble_program` is a list of stages, moves only (2026-12-04). It
    was one function of 2,147 lines; it is 305, and calls 50 private
    stages in `runtime/assemble.rs` in the order the code ran.
    - Stages in call order, with lines: `install_policies` 19,
      `open_pools` 94, `open_custody` 41, `read_node_settings` 66,
      `record_release_and_connections` 54, `load_program` 123,
      `spawn_release_check` 13, `route_spaces` 51,
      `provision_system_space` 18, `check_blob_need` 19,
      `open_door_tables` 29, `record_deployment_owners` 26,
      `take_signin_secrets` 27, `open_signin` 109 (it calls
      `ensure_signin_tables` 41, `open_signin_stores` 53,
      `register_providers` 157, `admit_guests` 31, `contact_emails` 64,
      `wire_console_keys` 33), `start_security_drain` 64,
      `build_access` 72, `wire_identity_service` 65, `connect_bus` 28,
      `read_blob_switches` 27, `attestation` 20, `mount_blobs` 137,
      `share_acl` 19, `load_tenant_origins` 24, `proxy_pacer` 25,
      `open_secrets` 22, `member_wiring` 67, `split_platform_ops` 42,
      `wire_peer_ops` 56, `wire_tenant_providers` 48,
      `choose_quota_gate` 14, `read_public_path` 25, `watch_external` 73,
      `dispatch_executor` 36, `platform_state` 52, `wire_signin_routes`
      103 (it calls `wire_recovery` 115, `wire_second_factors` 49),
      `track_node` 32, `routine_wiring` 28, `own_download` 18,
      `prepare_functions` 47, `auth_label` 19, `passkey_label` 20,
      `build_functions` 45.
    - Two context structs: `Boot` (the pools, metrics, keys, recorder,
      tenant credentials, deployment, spaces, second-step levels) and
      `Wired` (`Boot` plus the access engine, home space, replica and the
      recovery and redeem handles). References only.
    - Left inline: taking `cfg` apart (a partial move, so no stage after
      it can take `&cfg`); the `PlatformWiring`, `ApiState` and `Runtime`
      literals (about 100 lines between them, one field per local); the
      boot reconciliation call with its comment; the bus, census and mail
      table lines. `member_wiring`, `dispatch_executor` and
      `build_functions` are called inside those literals, at the field
      they built, so evaluation order is unchanged.
    - `register_providers` (157 lines) is one `match` over the methods;
      splitting the arms would split one loop.
    - Checked: the sorted 12-character string list is identical; the
      sequence of 204 side-effect lines (prints, spawns, table creations,
      opens, refusals, `set`/`wire_` calls), read with each stage expanded
      at its call, matches the old function's source order. `.clone()`
      count is 282 before and after.

12. Tenant lifecycle's long functions are broken up, moves only
    (2026-12-04). `tenant_ops::create` 358 lines to 99, `target_for` 153
    to 39, `build_own` 124 to 64; `provision::preflight` 223 to 64,
    `commit_target` 149 to 72; `tenant_forward::sweep` 269 to 51;
    `reap_op::reap` 206 to 46; `exit_ops::delete` 151 to 68, `import`
    129 to 73; `release_ops::leave` 151 to 56. No function in those 6
    files is over 99 lines. Helpers for real copies: `routed`,
    `Routing::target`, `TenantOps::preflight` (4 sites each),
    `import_refused` (11), `op_store_unavailable` reused in reap (3).
    Left: the "reserved before this failed" answer (2 sites), the
    reserve race in `provision_own` and `start_own` (2), the
    enrolment-record shape (3).

13. Tenant lifecycle is tidied, moves only (2026-12-04). The 8 op
    files are the folder `tenant_ops/` (`create`, `provision`,
    `exit_ops`, `release_ops`, `release_check`, `reap_op`,
    `tenant_forward`, `tenant_setup`); old paths resolve through
    `lib.rs`. The 4 store-like files went down, no new interface:
    - `tenant_origins`, `tenant_identities`, `identity_removal`: whole,
      to `ordo-signin` (they need `enrolment`; evolution sits below
      sign-in).
    - `registrations`: the sweep and table checks to `ordo-signin`; the
      worker stays as `registrations_ops.rs` (83 lines).
    - `tenant_erased`: `Finisher` to `ordo-evolution` beside `tenants`;
      the worker stays as `tenant_erased_ops.rs` (51 lines).
    Host `src` is 78,771 lines. Cost: `tenant_identities` had its own
    short list of host tests; as a sign-in file its change now runs all
    of them. Left duplicated: `table_exists` is open-coded in
    `ordo-exec/src/bucket.rs` and `ordo-host/tests/apply_everywhere.rs`.
    A crate `ordo-tenants` is not made; that is the owner's call.

14. The host's dependency cycle is cut (2026-12-04, branch
    `host-cycle`). Why: CI picks tests by dependency graph, and 67 of the
    host's 113 files named each other in one cycle, so traversal could
    not tell them apart. Method: a feature file named a wiring, registry
    or router file because that file defined something small the feature
    needed; the definition moved to a leaf, with `pub use` at the old
    path.
    - Largest cycle: 67 files to 4. Left: 9 local loops (one of 4, one
      of 3, seven pairs).
    - A one-file host change selects, by file graph, a median 52% of
      test-seconds (77% before); a quarter of the files 33% or less.
      `ordo-signin` 78% to 64%. `ordo-evolution`, `ordo-pool`,
      `ordo-exec`, `ordo-api`: unchanged at 79 to 83%.
    - New leaves: `worker.rs` (the `Worker` contract), `auth/state.rs`,
      `auth/reply.rs` and 7 more under `auth/`, `op_names.rs` files,
      `platform_ops/{kit,names,all_names}.rs`, `recovery_roles.rs`,
      `ordo_signin::{recovery_ops,profile_ops}`.
    - Past pure moving: `people_ops` takes a `PeopleState` view;
      `directory::Cache::read` returns what it read and `engine.rs`
      builds from it; `ShareFailure::answer` is a free function; the
      factor routes merge in `auth_routes`; `is_platform_op` reads
      `platform_ops/all_names.rs`, held equal to `specs()` by a test.
    - Measure: `python3 scripts/dep-graph/graph.py . <dir>` then
      `python3 scripts/dep-graph/cycles.py <dir>/graph.json`. The graph
      is static text parsing; it does not see trait objects, the worker
      registry, or tables shared by name in SQL.
    - Not done: CI does not select by this graph yet. It still uses the
      crate graph and `.config/ci-test-map.json`. 19 test programs boot
      the real server (23% of host test-seconds) and always run.

15. The file graph is not CI's test selector (decided 2026-12-05; the
    reasoning is in `docs/corpus-rulings.md` under that date). Three
    adversarial reviews found:
    - No full run ever happened on `bleeding`, and pushes cancelled each
      other. Fixed first: a push to `bleeding` runs the whole Rust suite
      and is never cancelled.
    - No time to save yet. The `rest` shards set a round's length; 13 of
      the last 20 PRs ran everything; on the other 6 the graph picked 72%
      against today's 73%.
    - The graph is close to sound. Two holes, both fixed in the tool:
      `include!`, and tests that read source or docs from disk.
    - The graph is now a ratchet: `scripts/dep-graph/check.sh` refuses a
      host cycle over 4 files, in pre-push and CI.
    Look again when: the net has caught a deliberate break; a typical
    PR's pick is under half (the lower crates need the host's treatment
    first); the `rest` shards no longer set the round.

16. The lower crates, 2026-12-05. A hub analysis found they are not
    worth untangling for test reach: 140 to 150 of the 160 host test
    programs really use them (70 build an executor), and breaking every
    cycle in them moves their median reach by at most 1.6 points. No new
    crate is needed. Done as structure only, by the item-14 method:
    `ordo-evolution`'s largest cycle 21 files to 5, `ordo-exec` 8 to 3.
    `ordo-signin` reads 3 and `ordo-api` 5, unchanged in code.
    `scripts/dep-graph/check.sh` holds each crate at its size. Left:
    `versions` and `promotion` call each other, and `evolve.rs` and its
    helpers do; cutting those means splitting `evolve.rs`. Board
    `split-the-two-broad-files-in`.

17. Rule 9, audited 2026-12-05: 91 places turn a typed store error into
    text or drop it. Mail, sign-in providers and the console's door
    client hold the rule. About 25 mechanical sites are fixed, with scan
    tests (board `store-failures-answered-as-refusals`). The write
    path's text seam, what a busy apply answers, and one door client for
    the console, CLI, step door and peers wait for the owner (board
    `rule-9-the-database-error-loses`).

18. More long functions, moves only (2026-12-05). In the host:
    `start_supervisor` 630 lines to 74, `from_env` 609 to 113,
    `platform_ops_for` 522 to 54, sign-in's `complete` 492 to 126,
    `engine_from_directory_served` 453 to 56, `spawn_deploy_listener`
    446 to 82, `execute_all` 354 to 50, `health_ready` 347 to 81,
    `auth_from_env` 294 to 92. Proof: each file's string literals are
    identical before and after, and the test list is the same. Context
    structs: `Census`, `OpsCtx`, `Completing`, `Listening`, `Checks`.
    `runtime/config.rs` (2,167 lines) and `auth.rs` (2,489) stayed
    whole: a child file would have grown a cycle past its limit.

19. CI rounds, 2026-12-05. A third `rest` shard (`test (rest 3)`, a
    required check): the slowest `rest` shard went from about 9.6 min to
    7 min 48 s, and the host shards now set the round at about 8 min.
    Unit coverage 87.03% to 87.90% after 106 tests for the console, CLI
    and schema; every floor passes.

20. The last blocks, 2026-12-05.
    - `ordo-evolution`, 10 long functions, moves only (PR 185):
      `triage_counted` 616 lines to 51, `dual_writes::run` 596 to 100,
      `evolve::execute` 524 to 23, `render_stored` 419 to 37,
      `verify_inner` 402 to 18, `close_with` 391 to 89,
      `Rollouts::start` 379 to 29, `run_step_with` 358 to 50, `lead` 351
      to 58, `map_step` 343 to 50. No transaction or lock span moved.
      Three sets of 3 identical blocks became one helper each
      (`take_seal_step`, `leave_renames`, `take_entity_parts`).
    - Five duplications unified in the host (PR 184): the platform op
      name set, the "reserved before this failed" answer, the reserve
      race, the enrolment record, a pair of table checks. Two more store
      failures answer by class (`provision.rs`, `release_ops.rs`).
    - Left: 137 functions over 150 lines (28 in the host, 24 in
      `ordo-evolution`, 15 in `ordo-exec`); the longest that is logic is
      `apply_op::sequence` at 475. `specs()` at 889 is a table.

**CI, 2026-12-04:** `test (rest 2)` and `lint` are required checks on
`main` (ruleset "Protect", 25 checks; the owner: "do 3"). Coverage
floors for the 8 crates split out are in `coverage/floor.json`, unit and
examples, from run 47494664390 (2026-12-05). The same run shows 9 older
floors below their mark; board `nine-unit-coverage-floors-read-below`.
No `ordo-tenants` crate (the owner: "skip 2").

**Grouping the small host test files: tried and dropped, 2026-12-04.**
113 files became 7 programs on branch `test-groups` (PR 170, closed
unmerged; 1,829 tests before and after). Measured over 2 CI runs: the
build per host shard saved about 5 s (83 to 87 s before, 69 to 89 s
after), and the run got less even (250 to 265 s before; 234 to 338 s
after). The slowest host shard went from about 7 min to 7 min 57 s, then
8 min 23 s with timings refreshed. Linking many small programs is not
the cost; compiling the host is. The owner: "Let's skip the grouping
then." Do not try it again for CI time. `ordo-exec` depends on 11 workspace crates, the
most below the host; not yet looked at.

**Held, unchanged:** federation G8 (PR 117) until the owner says the
codex app merge into notes-v2 is in.

## The routes, compared (2026-12-03)

### To "active": 3 routes

| Check | Apply sequence (`activate_with`) | `apply_op::activate` | Rollout end (`activate_alone`) |
|---|---|---|---|
| Apply lock held | yes | yes | no, the pin lock only |
| The own database holds the version | yes, in the schema step | yes, `sa::holds` | yes since 2026-12-03, `sa::holds`; before, at start only |
| Kept blind indexes traded back (B10) | yes since 2026-12-03 | yes | yes since 2026-12-03 |
| Stored, not revoked, through promotion | yes | yes | yes |
| Below `versions.minimum` | yes | yes | yes since 2026-12-04; before, at start only |
| Another rollout open | refused | refused | skipped: it is that rollout |

- Deliberate: the rollout's end moves no tenant pin (Q5) and is not
  refused for its own rollout.
- Gap 1, proven and fixed: a rollout finished by hand flipped "active"
  over a database missing the target's columns (`tests/rollouts.rs`,
  `a_rollouts_end_waits_while_the_own_database_is_behind`).
- Gap 2, proven and fixed 2026-12-03: only `apply_op::activate` traded
  kept indexes back on the deployment's own database. A rollout back
  across a `normalize` change, and an at-once apply of the older
  program, left `==` finding no row. All 3 now call
  `schema_apply::trade_kept` (`tests/sealed_backfill.rs`, the 3 tests
  named `..._across_a_new_normalize_finds_every_row`). Unchanged and by
  design: during a rollout back, a tenant on the own database is
  refused its pin until the end, naming `ordo rollback`.
- Gap 3, proven and fixed 2026-12-04: `versions.minimum` raised during
  a rollout was not read again at its end, so a rollout back could put
  "active" below it. All 3 routes and the rollout's pins now call
  `Versions::refuse_below_minimum_in` under the pin lock
  (`tests/rollouts.rs`,
  `a_rollouts_end_is_refused_below_a_minimum_raised_meanwhile`).
- Left duplicated: `Rollouts::start` reads `schema_state` itself, because
  it also allows a database that a move with dual writes will expand, and
  it uses the compiled program afterwards. The apply sequence reads it
  too, to create or migrate, not only to refuse.

### To executing steps

Every route runs under the apply lock.

| Route | Checks before `execute` | A failure is recorded in `$migrations` |
|---|---|---|
| Apply and the tenant walk, through `sa::apply_planned` | externals, ghost, plan refusals, serving drift, triage | yes |
| Evolve expand (`expand_step`), through `apply_planned` | those, and stale, digest, rehearsed, kept index, pre-checks | yes |
| Evolve end, through `sa::land_step` | sealed-unique duplicates, `check_held` | yes since 2026-12-03 |
| Soak close (`close_with`), through `sa::land_step` | fill catch-up, unmatched rows, `check_held`, already landed | yes since 2026-12-03 |
| `index_held`, `land_uniques`, through `sa::execute_recorded` | none, or `check_held` | yes since 2026-12-03 |

- The expand is one function already.
- The evolve end and the soak close repeated one tail, and the 4 direct
  calls left no record of a failed validate or an invalid index. Both
  fixed 2026-12-03 (`land_step`, `record_step`, `execute_recorded`;
  test `a_failed_send_outside_an_apply_is_recorded_and_moves_no_version`
  in `tests/apply_not_valid.rs`).
- The failure row names the version the database already records, as
  both its from and its to. A database with no recorded version gets no
  row.
- Left apart on purpose: what each caller records between landing and
  recording. The evolve end records kept plaintext and old blind
  indexes as orphans. The soak close drops the held indexes, forgets
  the reverse revisions, lands entity renames and closes the move.
- Left duplicated: `apply_planned` writes its own `$migrations` row,
  because it writes one on success too and names the version it leads
  to. It shares the phase of a failure (`ExecFailure::phase`).
