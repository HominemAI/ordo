# The host's background jobs: what each can break, and a design that shrinks it

Board task: `a-quarantined-worker-has-no-way`. The analysis (sections 1 to 3) was read from the code at 7282c738 on 2026-12-30, before any of it was built, and its line numbers are of that commit.

## 0. What is ruled and what is built

Owner, 2026-12-30:

- "Retries should be allowed for the possibility of self-heal."
- "Restarting a whole system for 1 worker is not effective design."
- A replica whose list of revoked sessions, members or paused tenants is stale stops taking traffic: "yes, as long as others are serving correctly." So it leaves traffic only while at least 1 other replica serves with fresh lists. If every replica is stale, or there is 1 replica, it keeps serving and the state is recorded. A setting keeps it serving regardless.
- A leader whose leader-only job keeps failing gives leadership to another replica, once per replica per job: "yes".
- A stale security list is written to the deployment's security events: "yes". 2 entries per episode: went stale, and recovered.
- The split-out jobs are `sessions.sweep`, `live-updates.refresh` and `quotas.refresh`: "ok".
- The word `quarantined` stays on health and now means retrying slowly. Health says when the next try is: "ok".

| Change | State |
|---|---|
| C1 readiness asks about freshness | built, 2026-12-30 |
| C2 a failing job keeps trying | built, 2026-12-30 |
| C3 one tenant fails alone | built, 2026-12-30 |
| C4 what protects is split from what tidies | built, 2026-12-30 |
| C5 `usage.flush` puts back what it did not write | built, 2026-12-30 |
| C6 a failing leader steps down | built, 2026-12-30 |
| C7 a failed scheduled pass is owed | built, 2026-12-30 |
| C8 records of what was missed | built, 2026-12-30. Replaying a trigger dead letter: built, 2026-12-31 |
| C9 any replica shows every replica | health and metric built, 2026-12-30. The console's Health page: built, 2026-12-31 |
| The 6 items the reviews of PR 302 left | built, 2026-12-30 |
| Marking seats after an account is deleted | built, 2026-12-30 |

## 1. How a job was run before this

- One loop per job (`ordo-host/src/supervisor.rs:945`). A failed pass waits `min(backoff, the job's own tick)` (`:1224`).
- 10 counted failures in a row (`ORDO_WORKER_QUARANTINE_AFTER`, floor 2, cap 1000) set `quarantined` and **end the loop** (`:1190-1202`, `:1079`). Nothing restarts it.
- A failure while the deployment's own database does not answer is not counted (`:1177`). The check asks the deployment's database only, never a tenant's (`:1212`).
- `/health/ready` answers 503 when **any** job is quarantined (`ordo-host/src/serve.rs:730-748`).
- Leadership is one Postgres advisory lock for the whole supervisor (`:824-866`). Every leader-only job shares it.
- A job on a named schedule is claimed before it runs (`:982`, `ordo-pool/src/jobs.rs:188` sets `next_due = now + period`). A pass that then fails is not tried again until the next period. Only a busy pass is owed (`:1019-1020`).

## 2. The jobs

"All" means every replica runs it. "Leader" means the replica holding the lock.

| Job | What it does | Runs | Unit | While it is down | Worst finding |
|---|---|---|---|---|---|
| `triggers.drain` | reads each tenant's command log into batches | All, tick 1 s | per tenant, per listener | no routine woken by a change fires; each tenant's log stops shrinking | one tenant's error aborts the pass for every tenant after it (`ordo-host/src/routines.rs:468,475,493,500`); 10 s of that quarantines it on every replica (F1) |
| `triggers.batch` | closes due batches into runs | All, tick 1 s | one transaction for every tenant | debounced routines never fire | one transaction for all tenants (`ordo-host/src/workers.rs:175-178`); a batch row that does not parse is skipped forever with no record (`ordo-exec/src/triggers.rs:404`) |
| `triggers.clock` | fires due clock routines, one run per tenant | Leader, tick 1 s | per routine, all tenants in one transaction | no scheduled routine fires, for every tenant | a failed tenant-list read is hidden and the schedule is still claimed: every tenant but the first loses that tick, no record (F3) |
| `triggers.runner` / `triggers.renew` / `triggers.adopt` | claims and executes runs; renews claims | All | per run | routines stop on that replica; other replicas take the runs | has its own dead letters and put-back. `triggers.renew` never fails by design (`ordo-host/src/trigger_runs.rs:1105`). Not attacked further |
| `tenant.catchup` | brings each tenant database to the program's version | All, 15 s | per database | tenants behind stay closed | none: a pass never errors, each held database is named in `$nodes` and on `/health/ready`. **The pattern to copy** |
| `provisioning.reconciler` | marks a stale `provisioning` tenant `failed` | Leader, 60 s | one statement | a stuck provision is never shown as failed | shares the leader's fate (F2) |
| `tenants.setup.sweep` | restarts stalled setups of a person's own tenant | All, lease per tenant | per tenant | stalled setups stay stalled on this replica; others continue | one `mark_stuck` failure aborts the sweep before the not-ready map is replaced (`ordo-host/src/tenant_ops/create.rs:1059`) |
| `tenant.erased` | drops a deleted tenant's database | Leader, 60 s | per tenant, isolated | a deleted tenant's data stays on disk | a drop that keeps failing is one log line a minute, forever, and nothing else (`ordo-evolution/src/tenant_erased.rs:178`) |
| `sessions.refresh` | re-reads the session deny list; also sweeps renewals and session policies | All, 15 s | one global read | **this replica keeps honouring sessions that were ended** | a failed sweep of old renewals stops the deny list being re-read (F4) |
| `access.refresh` | rebuilds the door from every tenant's members; also refreshes the live-update bus | All, 30 s | per tenant database, isolated, with a grace | **this replica keeps serving removed or suspended members** | a failed bus refresh counts as the job failing (`ordo-host/src/workers.rs:1402-1405`) (F4) |
| `tenants.pause.refresh` | re-reads which tenants are paused | All, 30 s | one global read | **this replica serves a paused tenant, or refuses a resumed one** | no age is kept, so the door cannot tell a list 30 s old from one 3 days old (F4) |
| `second-step.levels.refresh` | re-reads each tenant's second-step level | All, 30 s | one global read | this replica applies an old second-step level | as above |
| `tenant-origins.refresh` | re-reads tenants' CORS origins | All, 30 s | one global read | a new origin is refused on this replica | takes the replica out of traffic today (F5) |
| `secevent.drain` | writes security events to the database | All, not supervised | per event | bounded loss, declared as `EventsDropped` | none: never quarantined by design (`ordo-host/src/runtime/supervisor.rs:644`) |
| `secevent.checkpoint` | signs the head of every security stream | Leader, claim per period | per stream, isolated | removal from the end of a stream is undetectable for longer | the period is claimed before the work, so a failed pass waits a whole period |
| `secevent.retain` | cuts security streams to their floor | Leader, claim per period | per stream, isolated | storage grows | as above |
| `commandlog.checkpoint` | signs a marker at the head of the deployment's own log | Leader, claim per period | one space | no new cut point; pruning and restore witnesses stall | claim before work. Covers the boot space only (`ordo-host/src/workers.rs:291`); tenants' logs unverified |
| `commandlog.attest` | publishes an attestation | Leader, claim per period | one space | unattested history grows | as above |
| `commandlog.prune` | cuts the log to its floor (off by default) | Leader, hourly schedule | one space | log grows | a failed pass waits an hour |
| `attest.deliver` | delivers attestations to webhooks | All | per delivery, with dead letters | tenants' webhooks go quiet | none found: per-delivery retry and `$attestdeadletters` exist |
| `keys.reseal` | moves ciphertext off a retired key epoch | Leader, chunk per tick | one chunk | a retired key stays in use | covers `ctx.space` only (`ordo-host/src/workers.rs:892`); tenants unverified |
| `answers.sweep` | drops stored answers past `ORDO_IDEMPOTENCY_WINDOW_SECS` | Leader, hourly schedule | per database, in batches of 1000 | `$idempotency` grows, and an answer no key opens keeps its key epoch | a database that is not reached waits for the next pass |
| `blob.gc` | deletes unreferenced objects | Leader, hourly schedule | per database, per tenant, isolated | deleted files stay in storage (cost, and a deletion promise) | none in the pass. Records each pass in the tenant's security stream. **Second pattern to copy** |
| `usage.flush` | writes this replica's in-memory usage counts; reloads quotas | All | per tenant row | usage is not billed; quotas go stale | counts are taken out of memory before they are written, so a failed write loses them (F6) |
| `usage.rollup` | one usage row per tenant per period | Leader, schedule | per tenant, 64 a pass | usage for the period is not rolled up | one tenant's failed read aborts every tenant after it (`ordo-host/src/workers.rs:786-823`), and the pass is not retried until the next period |
| `auth.ceremony.sweep` | deletes expired sign-in ceremonies, email counters and tickets | All, 60 s | one statement | a table grows | takes the replica out of traffic today (F5) |
| `auth.recovery.sweep` | removes passkeys a recovery retired, after the contest window | All, 60 s | per recovery | retired passkeys and their public keys are kept past the window | whether a kept passkey can still sign in is unverified |
| `accounts.removal`, `registrations.sweep`, `functions.runs.sweep`, mail | removal sweeps and the mail outbox | `registrations.sweep` is Leader; the rest unverified | unverified | deleted accounts' data kept; mail not sent | not read in full: **unverified** |

## 3. Findings, worst first

**F1. One tenant can take every replica out of traffic.**
- `drain_pass` returns the first tenant's error (`ordo-host/src/routines.rs:468,475,493,500`). Tenants later in the list are not visited.
- The failing tenant stays due, so every pass fails. `triggers.drain` ticks every second, so 10 failures take about 10 s.
- A tenant database is not the deployment's database, so the "database is away" exemption does not apply (`ordo-host/src/supervisor.rs:1212`).
- Every replica reads the same list in the same order, so every replica quarantines `triggers.drain`.
- Each then answers 503 on `/health/ready` (`ordo-host/src/serve.rs:735`). Whole deployment out, until every replica restarts. And they will quarantine again after the restart if the tenant is still broken.
- Unverified: which tenant errors reach these lines in practice. An unreachable tenant is already a miss (`routines.rs:455`); a connection that dies after `pool_of` is not.

**F2. A quarantined leader keeps the lock.**
- The loop ends (`supervisor.rs:1079`). The overseer keeps the lock while its session lives (`:830-842`) and never looks at the jobs.
- That job is now stopped for the whole deployment. No follower can take it.
- `/health/live` stays 200, so nothing restarts the replica.
- A new leader after a restart starts with a clean count, so the old leader's knowledge is lost too.

**F3. A missed clock tick leaves no record.**
- `Tenants::list_created` hides a failed registry read and returns the first space alone (`routines.rs:620`). `triggers.clock` then claims the schedule and enqueues for that one space (`workers.rs:235-248`). Every other tenant silently loses the tick.
- While `triggers.clock` is down, ticks pass. On return `claim_schedule` sets `next_due = now + period` (`ordo-pool/src/jobs.rs:188`): one run, no catch-up, no count of what was missed.

**F4. The security refresh jobs fail open, and are tied to housekeeping.**
- `sessions.refresh` re-reads the deny list, then sweeps renewals and session policies in the same pass (`workers.rs:1690-1706`). 10 failed sweeps end the loop, and the deny list is never read again on that replica.
- `access.refresh` fails when the live-update bus refresh fails (`workers.rs:1402-1405`).
- None of the 4 lists keeps the time it was last read. The door cannot refuse on age.
- Today the only guard is the 503 from F5, which arrives about 100 s (sessions) or 180 s (access) after the first failure, and only if a readiness probe is wired.

**F5. Readiness treats every job alike.**
- A quarantined `auth.ceremony.sweep` (a table that grows) takes a replica out of traffic exactly as a dead deny list does (`serve.rs:735`).
- On 1 of 3 replicas: the replica leaves the load balancer, is never restarted, and no other replica's health answer mentions it. Capacity drops by a third and nobody is told.
- On all replicas at once (shared cause): full outage for a job that protects nothing.

**F6. `usage.flush` loses counts.**
- `usage_take()` empties the ledger (`ordo-metrics/src/metrics.rs:567`), then each row is written with `?` (`workers.rs:606-626`). A failed write drops that row and every row after it. Same in `on_shutdown` (`:656`).
- Billing data lost with one log line.
- The quota reload sits after the write (`:648`), so a failing write also freezes quotas.

**F7. A scheduled job does not retry.**
- `blob.gc`, `usage.rollup`, `commandlog.prune`: the schedule is claimed, the pass fails, and the next claim says "not due" (`supervisor.rs:979-1010`). The backoff sleeps and then nothing happens until the next period.
- Same shape inside `commandlog.checkpoint`, `commandlog.attest`, `secevent.checkpoint`, `secevent.retain`, which claim their own tick first (`workers.rs:286,328`; `ordo-secstream/src/secdrain.rs:839`).
- Beside the board's `workers-4-gaps-found-2026-12-27`, first bullet (the "more to do" case).

**F8. A per-tenant miss floods the log.**
- `triggers.drain` prints every unreachable tenant every second (`workers.rs:85-87`).

## 4. The design

Ordered by impact removed per effort. Sizes are agent sessions (AGENTS.md "Sizing work"). Each change is one PR and 1 to 2 CI rounds.

### C1. Readiness asks about freshness, not about quarantine. Size S.
As built (`ordo-host/src/door_lists.rs`).

- The 4 lists: `revoked-sessions`, `members`, `paused-tenants`, `second-step-levels`. Since C4 one job reads each and does nothing else. So a list is as old as its job's last pass that worked, and the stores keep no time of their own.
- A list past its limit is stale. The limits are `ORDO_SESSIONS_STALE_SECS`, `ORDO_MEMBERS_STALE_SECS`, `ORDO_PAUSES_STALE_SECS` and `ORDO_SECOND_STEP_STALE_SECS`: 300, floor 2 reads of that list, cap 86400. One that is not set is 300 or 2 reads, the longer, so a deployment with a long period still boots.
- Each replica writes its stale lists into its `$nodes` row (`stale_lists`), by the database's clock. An empty list is a claim: this process watches all 4 lists, each is fresh, and its other readiness checks pass. A process that cannot claim it writes NULL. So does one that has just started and one that has begun to stop.
- `/health/ready` answers 503 for `workers` only when a list here is stale and a row makes that claim. The row must have been written within 1 beat and 2 s.
- A replica leaves only once its own row has said for 1 look (5 s) that it is stale. A claim of "fresh" is written for 1 look and 2 s, and no heartbeat repeats it after that. Without this, 2 replicas that went stale in the same look each read the other's old claim, and both left for about 5 s (second review of PR 302).
- `lists_at` is the time of the beat that wrote `stale_lists`. An older Ordo that takes the row over, after a rollback under the same `ORDO_REPLICA_ID`, moves `seen_at` alone. Then the claim is not believed.
- A list the boot could not read is stale from the start (`age_secs` null). The boot refuses without the other 3, so this is `second-step-levels`.
- Ages are by the process's monotonic clock, so a clock set back does not keep a list fresh.
- If every replica is stale, or there is 1, they serve and `/health/deep` is `degraded`.
- `ORDO_SERVE_WHEN_STALE` (off) keeps a stale replica in traffic regardless. The 503 text names it.
- Any other job past the failure limit makes `/health/deep` `degraded` and is named there. It never causes a 503. Proven before the change: a failing `auth.ceremony.sweep` answered 503.
- 2 security events for each episode, kind `door-list`: `stale` and `recovered`, in the deployment's stream. A replica that stops while stale writes no `recovered`.
- `left-traffic` is written when a probe is first told that the replica left, or at the next look, whichever comes first. Only the look wrote it at first, so a replica that was back before the next look (5 s) had left with no record. Test: `a_replica_that_leaves_traffic_between_2_looks_says_so`.
- "Serving correctly" is read as: ready by every other check, with all 4 lists fresh. The first build read it as alive with no stale list. A process that runs jobs only then counted as fresh, and the only door left traffic: a full outage (security review of PR 302).
- A process whose `ORDO_WORKERS` leaves a refresh job out never counts as fresh for others. It is not watched for that list itself, so do not route traffic to it.
- A replica that is killed still counts for up to 1 beat and 2 s.
- One tenant whose members cannot be read is still `ORDO_DOOR_STALE_GRACE_SECS`'s business. It does not make the member list stale.
- Files: `ordo-host/src/door_lists.rs`, `ordo-host/src/serve.rs`, `ordo-host/src/supervisor.rs`, `ordo-host/src/runtime/supervisor.rs`, `ordo-pool/src/nodes.rs`, `ordo-metrics/src/node_status.rs`, `ordo-secevent/src/event.rs`.
- Tests (`tests/supervisor.rs`): `a_failing_job_that_protects_nothing_leaves_the_replica_in_traffic`, `a_replica_with_a_stale_list_leaves_traffic_only_while_another_is_fresh`, `a_setting_keeps_a_stale_replica_in_traffic`, `a_replica_does_not_leave_traffic_to_a_process_that_cannot_serve`, `a_row_that_does_not_say_so_now_is_no_fresh_replica`, `a_list_the_boot_could_not_read_is_stale_from_the_start`, `two_replicas_that_go_stale_in_one_look_never_both_leave`. With 3 processes (`tests/runtime.rs`): `a_stale_replica_leaves_traffic_to_a_replica_and_never_to_a_job_process`.
- Removes F5, and the outage in F1.

### C2. A failing job keeps trying; it never ends. Size M.
- The loop no longer returns. After `ORDO_WORKER_QUARANTINE_AFTER` counted failures the wait keeps doubling past the job's own tick, up to a ceiling.
- Setting: `ORDO_WORKER_RETRY_MAX_SECS`, default 900, floor 5, cap 86400. Each wait is spread by up to 20% at random so replicas do not retry in step.
- The 4 refresh jobs of C1 never wait longer than their own period. They are cheap reads, and their age is what readiness measures.
- One success puts the job back on its cadence and ends the count, so the next failure waits 1 backoff. The first build kept the count for 64 s more, and a failure in that time waited up to 15 minutes.
- `quarantined` stays in the health answer and means "past the limit, retrying slowly". Beside it: `failing_since_secs`, `next_try_secs`, and the last error in `reason`.
- Log: one line when it passes the limit, one for each slow wait, one when it recovers.
- 0 stops a quarantined job until the next restart, as before. The 4 refresh jobs of C1 never stop, whatever the setting: a single replica would answer from a frozen deny list.
- Files: `ordo-host/src/supervisor.rs` (`worker_loop`, `fail`, `retry_wait`), `ordo-host/src/worker.rs` (`Timing`), `settings_declared.rs`, `docs/plan-runtime.md` §3.3, `docs/howto-operating.md`.
- Tests (`ordo-host/tests/supervisor.rs`): a job that fails 12 times then succeeds is running again with no restart. The wait never passes the ceiling. A refresh job that fails for a day logs about 100 lines, not 5760. `after_a_pass_that_works_the_next_failure_waits_briefly`, `a_job_that_keeps_a_door_list_never_stops_for_good`.
- Removes the restart from every finding.

### C3. One tenant fails alone in the jobs that walk tenants. Size M.
As built. The rule is in one place, `ordo-host/src/set_aside.rs`.

- A tenant whose work fails is set aside and tried again after 2, 4, 8 s and on, up to `ORDO_WORKER_TENANT_RETRY_MAX_SECS` (60, floor 1, cap 86400). A tenant turned away because its pool is full is tried again the next second.
- The pass fails for 2 reasons only. The deployment's own database is at fault. Or every tenant is set aside, for a fault that is not its own database being away.
- Which database failed is known from the call, not from a probe (`DrainFault`). A fault of the deployment's database is the job's, after the other tenants had their turn. The exception is an answer about the row itself: a constraint, a value that does not fit, a trigger that raised. That is the tenant's.
- The first build asked the database whether it answers, with a read. Batches that could not be written were then the fault of each tenant that had one, the idle tenants were served, and health said `ok`.
- "Every visited tenant failed" was the first rule, and it is wrong for the drain. An idle tenant is visited less often, so the broken one can be the only one visited.
- `triggers.drain`: proven before the change with an entry that does not decode, and with a tenant database that stopped taking connections. Each ended the pass.
- `usage.rollup`: a tenant that cannot be read gets a `$usage_gaps` row and the loop goes on.
- `triggers.batch` and `triggers.clock`: still one transaction. Each tenant's part has a savepoint (`TxConn::attempt`), so its failure undoes its own rows. When no tenant's run can be queued the schedule is not claimed. A tenant that fails while others are queued keeps its batch, and loses that tick of the schedule: C8 records it.
- A batch row that does not parse is not handled, because there is none: every column of `$triggerbatches` is NOT NULL and typed.
- `Tenants::list` returns its error. It was read as "no other tenant", so a clock tick was claimed and lost for every tenant left out.
- `tenants.setup.sweep`: a setup that cannot be marked stuck is named, and still tried.
- At boot, a tenant whose listeners cannot be registered is logged and left to the drain. It refused the boot before.
- `/health/deep` has `not_done: [{space, since_secs, next_try_secs, reason}]` under the job. The gauge is `ordo_worker_tenants_set_aside{worker}`. The log has one line when a tenant is set aside and one when it is served again.
- Files: `ordo-host/src/set_aside.rs`, `ordo-host/src/routines.rs`, `ordo-host/src/workers.rs`, `ordo-exec/src/triggers.rs`, `ordo-host/src/tenant_ops/create.rs`, `ordo-pool/src/lib.rs`.
- Tests: `one_tenants_fault_does_not_keep_the_drain_from_the_others`, `a_fault_that_is_no_one_tenants_fails_the_drain`, `one_tenants_run_that_cannot_be_queued_keeps_no_other_tenants_back`, `a_fault_of_the_deployments_database_is_never_a_tenants`, `the_clock_and_the_batches_tell_a_tenants_fault_from_the_deployments` (`tests/routines.rs`), `a_tenant_that_cannot_be_measured_leaves_a_gap_and_the_others_a_row` (`tests/usage.rs`), `a_setup_that_cannot_be_marked_stuck_keeps_no_other_back` (`tests/provision_own.rs`).
- Removes F1's cause and the first half of F3.

### C4. Split what protects from what tidies. Size S.
As built.

- `sessions.refresh` reads the deny list and writes nothing. It deleted expired rows first, which the design had not seen: one delete that was refused stopped the list being re-read, and an ended session was still served. Proven before the change.
- `sessions.sweep` does those deletes, the idle renewals and the ended sessions' tenants. Its period is `ORDO_SESSION_REFRESH_SECS`.
- `access.refresh` rebuilds the door. `live-updates.refresh` refreshes the bus, every `ORDO_ACCESS_REFRESH_SECS`.
- `usage.flush` writes counts. `quotas.refresh` reloads the quotas as soon as a flush has written, and at least every `ORDO_USAGE_FLUSH_SECS`. It follows the flush because counts leave memory when they are written, and a quota that has not been re-read would miss them.
- `quotas.refresh` takes no `ORDO_WORKER_<NAME>_TICK_MS`, as `triggers.renew` takes none. One set refuses the boot.
- Files: `ordo-host/src/workers.rs`, `ordo-host/src/runtime/supervisor.rs`, `ordo-signin/src/sessions.rs`.
- Test: `a_failing_sweep_does_not_stop_the_lists_the_door_answers_from` (`tests/runtime.rs`), against the binary.
- Removes the second half of F4.

### C5. `usage.flush` puts back what it did not write. Size S.
As built.

- Counts that were not written go back into the ledger, and the next pass writes them. Memory is bounded by the number of tenants, because counts add. They are booked in the period they are written in.
- `usage::add_replica` adds to an existing row, checked. So a retry of a row that was written would count twice.
- One pass is one transaction. A tenant whose row is refused undoes its own row, is put back and is named as `not_done`. The others are written, their periods close and the quotas are re-read.
- A commit that fails can have been made. The transaction's id is kept and the database is asked how it ended (`Pool::outcome`, `pg_xact_status`) before anything is put back.
- On shutdown, counts still unwritten become a `$usage_gaps` row for each tenant, with the numbers in its reason, or a log line if that cannot be written.
- A server that is killed still loses what it counted since its last pass.
- Known limit, closed in session 2: after a failover to a standby that had not received the commit, the new primary can give the same transaction id to another transaction. If that one committed, 1 flush is taken as written and is lost.
- Files: `ordo-metrics/src/metrics.rs`, `ordo-host/src/workers.rs`, `ordo-pool/src/usage.rs`, `ordo-pool/src/lib.rs`.
- Tests: `counts_that_could_not_be_written_are_written_later_and_once`, `counts_still_unwritten_at_shutdown_are_a_gap`, `one_refused_usage_row_keeps_nothing_from_the_other_tenants` (`tests/usage.rs`), `how_a_transaction_ended_can_be_asked_afterwards` (`ordo-exec/tests/pool.rs`).
- Removes F6.

### C6. A leader whose leader-only job keeps failing gives leadership away. Size M.
As built.

- Each replica says in `$nodes.jobs` which leader's jobs it runs (`can_lead`) and whether it holds off (`holds_off`). The leader steps down only when another could take the lead, and each that could runs all of the leader's jobs. Otherwise it keeps the lead, and the once is not used up.
- The first build counted any live row. The second replica then gave the lead back to a first that still held off, and nobody led for up to `ORDO_LEADER_STEP_DOWN_SECS` (review of PR 306).
- The once is used up when another replica's row says that it leads, and not before (second review of PR 306). When none took the lead, it comes back, and the replicas that let it go by are asked again after `ORDO_WORKER_RETRY_MAX_SECS`. A replica that is new is asked at once.
- Health names what is in the way of the move (`supervisor.leadership.kept_because`). Each move is 1 security event: `leadership-given-away` or `leadership-not-taken`.
- The replica that left the lead comes back before its time when no other leads: 3 looks after it left, or once the row of a leader that was killed is 1 beat and 2 s old.
- When the job fails on every replica the lead stays where it is. Health has `gave_lead_away` and `quarantined` for it, and the log 1 line.
- The once is over when the job has worked, here or on the replica the lead went to.
- When a leader-only job passes the limit on the leader, the leader releases the lock and does not contend for a hold-off.
- Setting: `ORDO_LEADER_STEP_DOWN_SECS`, default 60, floor 10, cap 3600. 0 turns it off.
- A replica steps down at most once for a given job until that job has succeeded on it. So a shared cause moves leadership once per replica and then stops.
- A deployment with 1 replica takes the lock back after the hold-off.
- Files: `ordo-host/src/supervisor.rs` (`Overseer::contend`, `fail`), `settings_declared.rs`, `docs/plan-runtime.md` §3.5.
- Tests (`tests/supervisor.rs`): `a_leader_whose_job_keeps_failing_gives_the_lead_to_another`, `a_job_that_fails_on_every_replica_moves_the_lead_once_from_each`, `the_lead_is_never_left_to_a_replica_without_the_leaders_jobs`, `a_lead_nobody_took_goes_back_and_is_given_to_the_next_that_can_take_it`, `a_lead_whose_taker_was_killed_comes_back_once_its_row_is_old`.
- Removes F2.

#### Replicas as pods
Owner, 2026-12-30: "at some point replicas will run across k8s pods."

- **A new name at each start.** Nothing here needs a replica to keep its name. `gave_away` and the hold-off are in memory, so a new process starts without them. The replicas that let the lead go by are remembered by name, and a new name is a new one.
- **Rows of pods that are gone.** A `$nodes` row stops counting for the lead and for traffic after 1 beat and 2 s (7 s), and for a deploy after 3 beats and 2 s (17 s). Nothing deleted it. Every replica does now, once a minute, after twice that. A row stays for as long as `ordo keys destroy` waits for its replica: until it is sure to have stopped sealing (a heartbeat plus `ORDO_KEYS_MAX_AGE_SECS`, 300), with the most slack `ORDO_KEYS_STOP_SLACK_PERCENT` allows, which doubles it. For one that does not say, 2 days. `$usage_gaps` rows go after `ORDO_USAGE_GAPS_RETENTION_DAYS`.
- **A rolling deploy.** A replica that begins to stop says at once that it does not serve. Each new process may give the lead away once for a job, so a job that always fails moves the lead again after a deploy.
- **A pod that is killed.** Its connection closes and the lead is free at the next look. When the machine is lost the connection does not close, and Postgres kept the lead for over 2 hours. It is `ORDO_LEADER_LOST_SECS` (30) now, also when an answer was still on its way. A leader that is cut off sees it within 4 looks (20 s) and stops the leader's jobs, though the write of its row hangs.
- **Probes.** A stale replica fails `/health/ready` and never `/health/live`, so it is not restarted for being stale.
- **What does not hold.** A pod that was killed still counts as fresh for up to 7 s, so a stale one may fail its readiness checks for that long with nobody else serving. Only the lead's connection notices a lost machine: other connections of that machine keep their locks until Postgres's own default (roadmap: the audit of connections that do not heal).

### C7. A failed scheduled pass is owed. Size S, or M with the four self-claiming jobs.
As built.

- `owed` covers any failed pass of a scheduled job, not only a busy one. The retry follows C2's wait.
- A replica that stops, or loses the lead, gives an owed claim back: the schedule is due again for the next one.
- `commandlog.checkpoint` claims its own tick and puts it back when the work fails.
- `commandlog.attest` claims its own tick and, in the same transaction, writes 1 owed row in `$schedules` for each space (`commandlog.attest:<space>`), as account removal does. A space's row goes when its head is signed. A killed leader loses no space: the next leader signs the rows that are left, without waiting for the next period.
- `secevent.*` passes report per-stream notes and do not fail.
- Fold in the first bullet of `workers-4-gaps-found-2026-12-27`.
- Tests (`tests/supervisor.rs`): `a_failed_scheduled_pass_is_tried_again_and_not_a_period_later`, `a_pass_still_owed_at_shutdown_is_due_for_another_replica`.
- Removes F7.

### C8. A record of what was missed, in what exists. Size M.
No new table. Each kind of work already has a home.

| What was missed | Where it is recorded | Exists |
|---|---|---|
| a run that gave up | `$deadletters`, `$attestdeadletters`, on `/health/deep` | yes |
| a run skipped for a paused tenant | `$routineskips` (has `reason` and `count`) | yes |
| **a clock tick that passed while the clock was down** | `$routineskips`, one row per tenant and routine, a new reason, `count` = ticks missed | table yes, reason new |
| usage not measured | `$usage_gaps` | yes; C3 and C5 add callers |
| objects not deleted | the tenant's security stream, `CustodyAction` | yes |
| a tenant database not brought forward | `$nodes.held`, `/health/ready` | yes |
| **a deleted tenant's database not dropped** | the deployment's security stream, once when it starts failing and once when done | stream yes, entry new |
| **a refresh list that went stale on a replica, from when to when** | the deployment's security stream, 2 entries per episode | stream yes, entry new |
| **each replica's failing jobs** | a `workers` column on the replica's `$nodes` row (`ordo-pool/src/nodes.rs:51`) | table yes, column new |

As built.

- Owner: a missed scheduled run is recorded as skipped and not run late.
- The clock counts the times that passed when it next claims. The last one still runs if it is at most `ORDO_TRIGGERS_CLOCK_LATE_SECS` old (300, 0 to 86400), by the database's clock. The others are 1 `$routineskips` row for each tenant and routine, reason `missed`, with the count.
- The clock looks at each whole second of the database's clock, not 1 s after its last pass. Before, each look was later by the length of a pass, so an `every 1s` routine missed a second now and then on a healthy server. A run passed over by a look that came late, with the clock at work since the look before it, has the reason `late` and not `missed`. Test: `a_clock_whose_passes_take_time_misses_no_second_and_says_when_a_look_was_late`.
- A tenant whose run could not be queued while others' were gets 1 row for each routine and version, and its count rises.
- Entries are kept `ORDO_ROUTINE_SKIPS_RETENTION_DAYS` (90).
- `$nodes` has a `jobs` column: who leads, and what fails.
- `tenant.erased` writes `deleted-tenant-database-not-dropped` and `deleted-tenant-database-dropped`, once each for an episode. A new leader writes `not-dropped` again, and always writes `dropped`.
- Replay, built 2026-12-31: `std.deployment.replayDeadLetters($tenant, $run?, $routine?)`, and `ordo triggers replay`. The dead letter is deleted and the run queued again in 1 transaction, so 2 callers queue it once.
  - The run keeps its key, and so the correlation of its entry. The chain refuses a second commit under it.
  - It gets all its attempts and rounds again. If it gives up again, its dead letter counts the attempts before the replay too.
  - Refused while the tenant is paused, unless the routine says `nopause`, and when the tenant's version does not declare the routine. The dead letter stays.
  - A routine whose trigger changed is no longer woken by the old one. Its dead letters from then are left, and the answer counts them as `otherTrigger`.
  - 1 call queues at most `ORDO_TRIGGERS_REPLAY_ROWS` (100, 1 to 1000), the oldest first. `left` says how many remain.
  - A pause or a version change after the run was queued still skips it, as any queued run. The letter is gone by then. `$routineskips` keeps the key.
  - Recorded once for each dead letter, with the reason it gave up, in the deployment's security stream (in the same transaction) and in the tenant's: `dead-letter-replayed`.
  - Dead letters of attestation deliveries (`$attestdeadletters`) have no replay.
  - Drain work needs none: the cursor did not move, so C2 and C3 resume it.
  - Files: `ordo-exec/src/triggers.rs`, `ordo-host/src/command_log_ops.rs`, `ordo-host/src/routines.rs`, `ordo-cli/src/triggers.rs`.
  - Tests: `a_replayed_run_begins_again_and_its_dead_letters_add_up`, `a_replay_takes_one_routines_letters_up_to_its_limit` (`ordo-exec/tests/triggers.rs`), `a_dead_letter_replayed_by_2_callers_runs_once_and_is_recorded`, `a_dead_letter_that_would_be_skipped_is_refused_and_stays` (`ordo-host/tests/routines.rs`), `replay_refuses_what_would_run_nothing_and_keeps_the_dead_letter` (`ordo-cli/tests/triggers.rs`).
- Files: `ordo-exec/src/triggers.rs`, `ordo-host/src/routines.rs`, `ordo-pool/src/nodes.rs`, `ordo-metrics/src/node_status.rs`, `ordo-evolution/src/tenant_erased.rs`, `ordo-host/src/workers.rs`.
- Tests: `a_scheduled_run_that_was_missed_is_recorded_and_never_run_late` (`tests/routines.rs`), `a_replicas_own_clock_makes_no_run_late` (`tests/routines.rs`), `a_schedule_runs_for_the_last_time_it_was_due_and_never_late` (`ordo-exec/src/triggers.rs`), `a_deleted_tenants_database_that_stays_is_2_security_events` (`tests/tenant_create.rs`).
- Removes the rest of F3.

### C9. Any replica shows every replica. Size S for health, M with the console.
As built.

- `/health/deep` has `replicas`: each live `$nodes` row with its failing jobs, their `failing_since_secs` and reason. A row past its heartbeat is left out: a replica that was replaced leaves one behind, and it would read as trouble.
- `jobs.leader` in each says which one leads.
- A failing job on another live replica makes the answer `degraded`. It takes no replica out of traffic.
- `jobs.all` in each has every job that replica runs: its state, when it last worked and last failed, the last error, and whether a pass is owed. It is as of the replica's last beat. `/health/deep` adds what each job is for and what stops without it (`ordo-host/src/job_words.rs`).
- The console's Health page shows it (`clients/ordo-console-web/src/screens/Jobs.tsx`): first each job that keeps failing, with its cause, what has stopped and what to do, then a table for each replica.
- `secevent.drain` is not in the page's tables: the supervisor does not run it, so it has no row in `jobs.all`. `/health/deep` has it under `security_stream`.
- Steps in Chromium and Firefox: `clients/ordo-console-web/e2e/tests/health.spec.ts`.
- Metric: `ordo_worker_failing{worker}` as a gauge, 1 while past the limit.
- Test (`tests/supervisor.rs`): `a_failing_job_on_one_replica_shows_on_every_other_and_takes_none_out`.
- Removes "1 of 3 and nobody notices".

### Session 2: left by the reviews of PR 302
Found on 306f4f8c. All are built. Each bullet says what was found, then what was done.

- **A fault of every write that reads as each tenant's.** A constraint, bad-type or trigger error that hits every write of a deployment table sets each active tenant aside, and health says `ok` (`ordo-host/src/set_aside.rs:37`, `ordo-host/src/serve.rs:982`: `not_done` does not affect the status). When most or all active tenants are set aside for the same error class in 1 pass, it is the job's fault. `not_done` shows as `degraded`.
  - Built: 2 tenants refused in the same way, with no tenant's work done since, are the job's fault. A tenant refused more than once makes health `degraded`. Tests: `a_refusal_every_tenant_with_work_meets_is_the_jobs_fault`, `a_refusal_2_tenants_share_is_the_workers_until_somebodys_work_is_done`.
- **The reverse.** 1 tenant's statement timeout or oversized batch counts as the job's fault (`ordo-host/src/set_aside.rs:37`). Repeated, it slows the drain for every tenant.
  - Built: a statement timeout and SQLSTATE class 54 are the tenant's own, unless a second tenant meets them too. Test: `a_fault_of_the_deployments_database_is_never_a_tenants`.
- **A refused usage row is recorded only at a clean shutdown.** `$usage_gaps` is written then and not before (`ordo-host/src/workers.rs`, `UsageFlush::give_up`). A server that is killed loses the counts with no record.
  - Built: the gap is written at the first refusal, and removed once the counts are written. Tests: `one_refused_usage_row_keeps_nothing_from_the_other_tenants`, `two_gaps_for_one_space_and_period_are_both_kept`, `a_process_that_takes_a_killed_ones_name_keeps_the_record_of_its_counts`. A server that is killed still loses what it counted since its last pass.
- **A failover that lost the commit** loses 1 replica's usage flush, silently (`ordo-pool/src/lib.rs:2138`, review finding 10). A sure answer needs a marker row for each flush.
  - Built: `$usage_replica` has a `flush` column, and the row says which flush wrote it. Tests: `a_usage_row_says_which_flush_wrote_it`, `counts_of_a_commit_that_a_failover_lost_are_written_again`.
- **A process with all 4 list jobs and no traffic counts as fresh** (`ordo-host/src/door_lists.rs`, `DoorLists::row`). Nothing in the process said that no traffic is routed to it.
  - Ruled (owner, 2026-12-30): on a quiet deployment a stale replica leaves traffic when another is fresh and ready, even if no request has been seen there. The first build counted a replica only after a person's request, and that is taken out.
  - Built: `ORDO_TAKES_TRAFFIC` (on). A process that only runs jobs sets it to `off` and never counts. It has to be set: such a process opens the same port and answers the same probes, so nothing in it tells. A replica that leaves traffic names the one it left to.
  - Tests: `a_replica_does_not_leave_traffic_to_a_process_that_cannot_serve`, `a_stale_replica_leaves_traffic_to_a_replica_and_never_to_a_job_process`.
- **`degraded` flickers** when a job alternates success and failure (`ordo-host/src/supervisor.rs`, `leave_quarantine`; `ordo-host/src/serve.rs:982`).
  - Built: a job counts as failing for `ORDO_WORKER_SETTLE_SECS` (300, 0 to 86400) after it works again. Test: `a_job_that_was_quarantined_counts_as_failing_until_it_has_settled`.

### Seats of a deleted account
Board task `seat-marking-is-tried-once`.

- A seat that could not be marked when the account was deleted is written down as a row in `$schedules` (`account.seats:...`).
- `accounts.seats` tries each after 1 minute, then 2, 4 and on, up to `ORDO_WORKER_RETRY_MAX_SECS`, on the leader, and removes the row once the seat is marked. After `ORDO_WORKER_QUARANTINE_AFTER` tries it writes 1 security event, health is no longer `degraded` for it, and the slow tries go on. The row counts the tries. It needs no account row, so it also works when the account was removed at once.
- `$jobs` was not used: nothing consumed or removed the `invalidate` rows it held. Since 2026-12-30 no write adds one and the table is gone.
- Test: `a_seat_the_delete_could_not_mark_is_marked_by_the_job` (`tests/member_release.rs`).

### Order
C1, C2, C3, C4, C5, C6, C7, C8, C9. C1 to C3 remove the deployment-wide outage. C1 and C2 touch the same loop and are best built in one session by one builder.

## 5. The design attacked once

| Change | New failure | Answer |
|---|---|---|
| C1 | A shared cause (the deny list table cannot be read on any replica) makes every list stale at once | They keep serving, because no replica is fresh, and health says `degraded`. Somebody signed out elsewhere may be served meanwhile. The security events say from when to when |
| C1 | Flap: ready, not ready, ready | Age only falls on a good read and only passes the limit after `limit` seconds with none. A job that alternates never reaches it |
| C1 | A process that cannot serve is taken for a fresh replica, and nobody serves | The row claims it only when the process watches all 4 lists and is ready |
| C2 | Retry storm as a database returns | Waits are spread by 20%. A job past the limit makes 1 pass per wait |
| C2 | A job retrying forever hides that it is broken | `failing_since` on health, the gauge, `degraded`, and C9 on every replica |
| C2 | The ceiling makes a short fault cost 15 minutes | The wait grows by doubling from the tick. 15 minutes is reached only after about 15 minutes of failing |
| C3 | A fault in every tenant now looks like N small misses | The pass fails when every tenant is set aside, so it still counts |
| C3 | The set-aside list grows forever | It is in memory, one entry per tenant, removed on that tenant's next good pass or when the tenant is deleted |
| C3 | A tenant set aside for days pins its log | Only in its own database. Health shows `since`. Stated, not fixed |
| C4 | More jobs, more rows on health | 3 more rows. Accepted |
| C5 | Counts put back are counted twice | Only unwritten rows are put back, and a failed commit is asked about first |
| C6 | Leadership moves round and round | Once per replica per job until that job succeeds there |
| C6 | Each move stops the leader-only jobs until another replica looks: up to 5 s. Up to 20 s when the replica that was to take the lead was killed or cannot reach the lock | Accepted. Each is safe to run late, by its own doc comment. A scheduled run up to `ORDO_TRIGGERS_CLOCK_LATE_SECS` late still begins |
| C7 | An hourly job now retries every few seconds | It follows C2's wait, which doubles to the ceiling |
| C8 | Security stream flood from a job that fails, recovers, fails | 2 entries per episode, and an episode starts only past the limit, which takes `limit` seconds to reach |
| C8 | `$routineskips` grows | One row per tenant and routine per outage, with a count |
| C9 | A `$nodes` row from a dead replica shows old trouble | Rows past the heartbeat are already treated as gone (`nodes.rs` `stale_after`) |

## 6. What is still asked

Nothing. Board ask 4 (missed scheduled runs) is answered: "yes - just document it".

## 7. Not verified

- `accounts.removal`, `registrations.sweep`'s inner sweep, `functions.runs.sweep` and the mail job: bodies not read.
- Which real tenant errors reach the 4 `drain_pass` lines of F1, and how a dead tenant connection is classed (busy or broken).
- Whether `usage::add_replica` adds to an existing row.
- Whether a passkey kept past its contest window can still be used while `auth.recovery.sweep` is down.
- Whether `commandlog.checkpoint`, `commandlog.attest` and `keys.reseal` cover tenants' own databases through another path. The jobs read cover `ctx.space` only.
- Who writes the `$nodes` heartbeat and how often (`ordo-metrics/src/node_status.rs:118` calls it; cadence not read).
- Nothing here was run. Every line number is from reading.
