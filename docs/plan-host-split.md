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
