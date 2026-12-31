# Run claims: the decision

Date: 2026-12-26. Read against `bleeding` at d6daf8d7 and `origin/stream-c-function-triggers` at 0343e9a8.
Nothing was built or run when it was written. No repo file and no board entry was changed.
**Status, 2026-12-26: pull request 1 is built (section 12): `ordo_pool::lease`, `triggers.rs` and `crates/ordo-host/src/trigger_runs.rs` on it. So is pull request 2, the parallel runner; "As built" in section 5 says where it differs from the text. Pull request 6 is dropped (owner, 2026-12-26: "These things should not be serial... they should be in parallel"), and Ordo promises no order between runs. 3 to 5, 7 and 8 are not built.**
This file stands alone. A builder does not need the 2 designs it compares.

## 1. The decision in 10 lines

1. **Chosen: the lease on the row (design 1), with 5 parts of design 2 and 4 corrections of my own.**
2. A claim hides the row until a time on the database's clock and writes who claimed it. A replica that stops renews nothing. Its runs come due again with no second party.
3. Every settle is fenced by `attempts` and `claimed_by`. A replica that lost a claim cannot delete or reschedule the row.
4. Why not replica liveness (design 2): it needs a membership table, a reaper, a race guard, a steady rule and a reconcile pass to reach the same promise. Its one gain is 0 writes during a long run. The lease costs 1 row update per 20 s per long run, and 0 for a millisecond run.
5. The mail outbox already runs this shape in production (`crates/ordo-mail/src/lib.rs:1473-1622`): lease in the due column, fence on `attempts`. The design generalises a proven pattern. It adds renewal, the database clock and `claimed_by`.
6. From design 2: connections of its own for the mechanism, the missing index, `Busy` carrying its scope, a skip list for a busy tenant, the dead letter in 1 statement.
7. My corrections: renew by key, never "all mine"; the lease end rounded up; no "started" duty on handlers; a gate at the pool so queued runs never stand in front of requests.
8. The runner has no limit on running work. It has 1 rule against hoarding: it does not claim more while a chunk of its claims is still waiting to be admitted.
9. Pull request 1 closes the defect alone: the lease, the fence, renewal and recovery of stranded rows, with the runner still serial. Size L.
10. 2 decisions are the owner's: a pool reserve for requests, and the function engine's 2 defaults.

## 2. What the code does today (each line checked)

| Fact | Where |
|---|---|
| `claim_runs` sets `claimed = true`, counts the attempt, commits. Only `fail_run` ever clears `claimed` | `crates/ordo-exec/src/triggers.rs:514-529`, `:606-613` |
| The runner claims 16 and handles them one after another, outside the claim | `crates/ordo-host/src/workers.rs:23`, `:195-246` |
| A settle that cannot open a transaction returns the error out of the pass. The rest of the 16 stay claimed for good | `workers.rs:210`, `:241` |
| That error counts toward quarantine. 10 in a row stop the runner for the life of the process | `crates/ordo-host/src/supervisor.rs:107`, `:1056-1067` |
| `pending_run` matches any row of that listener in that tenant, claimed or not. A stranded row stalls a `coalesce` listener in that tenant for good | `triggers.rs:408`, `:436-445` |
| `$triggerruns` has its primary key `(space, run_key)` and no other index. The claim filters and sorts the whole table | `crates/ordo-pool/src/platform_ddl.rs:146-155` |
| Attestation deliveries are a copy with the same defect. Up to 8 a pass, one after another | `crates/ordo-exec/src/webhook.rs:362-383`, `:438-480`; `crates/ordo-secstream/src/attestdrain.rs:74`, `:290-340` |
| The mail outbox leases and fences correctly: `next_at = now + lease`, 1 row claimed just before its send, each settle `AND "attempts" = n`. No renewal. The lease uses the replica's clock | `crates/ordo-mail/src/lib.rs:1489-1622` |
| `claim_jobs` and `finish_job` have no caller outside `crates/ordo-exec/tests/jobs.rs` | `crates/ordo-pool/src/jobs.rs:103-138` |
| Due times are each replica's own clock (`ctx.now()`) | `workers.rs:194`, `crates/ordo-host/src/worker.rs:129-132` |
| `$nodes` already stamps and reads with the database's clock | `crates/ordo-pool/src/nodes.rs:112`, `:155` |
| The runner uses the request pool. Size is cores held to 2..8. A waiter fails after 2 s with `Saturated`, class `Busy` | `crates/ordo-pool/src/lib.rs:248-257`, `:1692-1748`; `crates/ordo-fault/src/lib.rs:22-25` |
| One tenant's share of a pool is on by default: size minus a quarter (at least 1). 6 of 8 | `ordo-pool/src/lib.rs:580-582`, `:626-629`, `:1695` |
| Dropping an uncommitted `TxConn` discards its connection, which rolls the transaction back | `ordo-pool/src/lib.rs:28-33` |
| Function engine, on the branch: 10 calls a tenant, 100 a process. Both are fields of `HostConfig::default()`. Nothing in `ordo-host` sets them. `try_acquire` refuses at once with `FnError::Busy { scope }` | branch `crates/ordo-fn/src/lib.rs:140-159`, `:546-566` |
| `run_triggered` answers `Result<(), String>`. The runner sees a plain refusal, calls `fail_run`, and 5 of those dead-letter the run | branch `crates/ordo-host/src/functions.rs:1713-1719`, `:1789-1803`; branch `routines.rs:1474-1477`; `triggers.rs:586` |
| A triggered function runs 900 s by default. The ceiling defaults to 900 s and can be set to 86400 | branch `functions.rs:566-575`; branch `crates/ordo-schema/src/function.rs:31`, `:38` |
| A run for an erased tenant is recorded as skipped and finished. A run for a paused tenant too. Both gates are at the start of a run | `crates/ordo-host/src/routines.rs:1329-1338`, `:1369-1377` |
| Erasing a tenant deletes no `$triggerruns` row. Only `triggers.rs` writes that table | grep of `crates/` |
| The supervisor gives workers 10 s at shutdown. It is a literal | `crates/ordo-host/src/runtime/serving.rs:284` |

## 3. The 2 designs compared

| Question | Design 1: lease per row | Design 2: replica liveness | Verdict |
|---|---|---|---|
| A replica killed mid-run | The lease ends. The row is due within 60 s. Nobody has to notice | Another replica must be steady, find the stale row in `$replicas`, and release the work. About 35 s | Both correct. 1 has no second party |
| A paused replica returns | Its first renewal names what it lost. Its settles are fenced | Its first stamp updates 0 rows. It cancels everything | Same promise. Same short overlap |
| Database failover | Leases are rows and move with the data. A lost claim commit is caught by the fence on `claimed_by` | Stamps are lost. The steady rule waits 10 s | Both hold |
| The database clock steps forward more than the lease, connections kept | Every claimed row looks expired at once | Every replica looks stopped at once. The steady rule does not help: stamps never failed | Both fail the same way. Section 8 narrows it |
| Every replica restarted at once | Graceful: released at once. Hard: 60 s | Graceful: released at once. Hard: 30 to 40 s | Same |
| Clock skew between replicas | No effect | No effect | Same |
| Old and new replicas together | 1 extra column tells a lease from an old claim. Exact | A stamp on first sight. It goes stale when an old replica re-claims the row | 1 is right |
| A 15 minute function, healthy | 45 renewals. Dropped only if no renewal lands for a full lease (60 s) | 0 writes. Dropped if no stamp lands for 20 s | 1 tolerates 3 times longer. Both numbers are settings |
| Cost of a millisecond run | 1 claim share, 1 settle. Never renewed | The same, plus a key-share lock on `$replicas` per claim | Same |
| Fixed cost per replica | 1 renewal statement per 20 s | 1 stamp and 1 takeover check per 5 s on a connection of its own, 1 reconcile a minute | 1 is lighter |
| New tables | 0 | 1 (`$replicas`), in the same database as every queue it guards | 1 |
| Moving parts | claim, renew, settle, adopt | register, stamp, self-fence, re-register, takeover, steady rule, reconcile, legacy rule, window | 1 |
| "No cap" | No limit on running work. A brake on claims that have not started | A window that learns. No limit, but a control loop to tune | 1 is simpler. 2's window is the fallback if churn is measured |
| `Busy` | Uncounted, a `spared` counter, never a dead letter | Uncounted by lowering `attempts`. Dead letter after 100 | 1 is right on both |
| Shared by rule 11 | 1 module in `ordo-pool` for the 3 queues | 1 module in `ordo-pool` for the 3 queues | Same |
| First pull request closes the defect | No. The second does | No. The second does | Neither. Section 11 fixes it |

## 4. Where each design is wrong

### Design 1

- **Its renewal can hide a row for good.** Its statement, keyed on the replica's id alone, renews every row the replica has in the table. A claim whose answer was lost on the wire is in the table and in no task. It is renewed until the process ends. That is the defect again, in a smaller form. Fix: renew by key, only the runs the process has in memory.
- **The lease end can be up to 1 s early.** It says the replica's own deadline "is never later than the database's". `extract(epoch ...)::bigint` rounds to the nearest second. The fix is `floor(...)` for now and 1 s added to the lease end.
- **Its renewal rides the request pool.** With parallel runs the pool is full by design. A renewal that waits 2 s and is refused 3 times drops every long run on the replica. It needs connections of its own. Design 2 saw this for its stamp.
- **The "started" mark is a duty on every handler**, on a seam the function branch also implements. It is not needed. Section 5.6 has a rule with no duty.
- Its index is `(next_attempt)` alone. The claim sorts by `next_attempt, run_key`. The index should carry both.
- Its first pull request has no caller. The defect closes in its second.

### Design 2

- **Its case against leases is wrong.** It says a missed renewal "is a double run". A replica that cannot renew for a full lease drops its own runs first, on its own monotonic clock. That is the same act as design 2's own self-fence, and design 2 does it after 20 s where the lease does it after 60 s.
- **It lowers `attempts` on `Busy`.** A counter that goes down cannot be a fence. Mail fences on `attempts` and design 2 keeps that fence for mail.
- **`ORDO_RUNS_DEFER_MAX` dead-letters healthy work.** 100 `Busy` answers at 1 s apart is 100 s of backpressure. A flood then destroys runs, which is what "Busy is not an attempt" was meant to end.
- **Its legacy rule goes stale.** `claimed_at` is stamped on first sight. An old replica that releases and re-claims the row leaves the old stamp, so the row can be released under a live old replica. Design 1's `attempts` comparison does not have this.
- **The steady rule does not cover a clock step.** It covers a failover, where stamps fail. A forward step of the database clock with connections kept leaves every replica steady, and the first to act reaps the rest.
- It left 1 fact open that the code settles: the tenant's share of the pool. The code is right (a quarter, at least 1, when the setting is unset). `docs/settings.md:456` and `crates/ordo-host/src/settings.rs:1541` say 0 and are stale. `runtime/config.rs:1412` reads the setting with a default of 0 only to refuse a bad value. The pool itself reads it at `ordo-pool/src/lib.rs:580`, where unset means the quarter.
- Its first pull request has no caller either.

### Both are right that

- Mail leases and fences correctly. Confirmed. It is the pattern to generalise.
- The function engine's 10 and 100 are constants, refuse at once, and the refusal is a counted attempt. Confirmed on the branch.
- The `coalesce` stall is real.

## 5. The mechanism

One module, `crates/ordo-pool/src/lease.rs`, layer `language`. Every statement goes through `Pool` and answers `PoolError` (rule 9). A lost claim is a value, `Settled::Lost`, never an error.

### 5.1 Words

- **Due**: `next_attempt <= database now`. Any replica may claim the row.
- **Claimed**: `next_attempt` is the lease end, in the future. `claimed_by` is the boot id of the replica process that has it.
- **Boot id**: 128 random bits, drawn once per process start. A restarted replica is a different claimant.
- **Database now**: `floor(extract(epoch from clock_timestamp()))::bigint`, computed by Postgres inside the statement. No replica clock is written to a queue row or compared with one.

### 5.2 Columns

Same names on every queue table.

| Column | Meaning |
|---|---|
| `next_attempt` (`next_at` on mail) | When the row is next due. While claimed, the lease end. Whole seconds |
| `attempts` | Counts every claim. Never goes down. Half of the fence |
| `claimed_by` | New. The boot id. NULL when unclaimed. The other half of the fence |
| `claim_attempt` | New. `attempts` as the lease wrote it. Tells a lease from an old-version claim (section 6). Only on tables that have `claimed` |
| `spared` | New. Claims that do not count toward dead-lettering |
| `claimed` | Kept and written for old replicas. No longer the truth |

### 5.3 Claim

1 statement, autocommit, no transaction held.

```sql
WITH "t" AS MATERIALIZED (
  SELECT floor(extract(epoch from clock_timestamp()))::bigint AS "now"),
"next" AS MATERIALIZED (
  SELECT "space", "run_key" FROM "$triggerruns"
  WHERE "next_attempt" <= (SELECT "now" FROM "t")
    AND (NOT "claimed" OR "claim_attempt" = "attempts")
    AND "space" <> ALL(<tenants this replica was just told are busy>)   -- pull request 2
  ORDER BY "next_attempt", "run_key" LIMIT <n> FOR UPDATE SKIP LOCKED)
UPDATE "$triggerruns" AS r SET
  "attempts" = r."attempts" + 1, "claim_attempt" = r."attempts" + 1,
  "claimed_by" = <boot id>, "claimed" = true,
  "next_attempt" = (SELECT "now" FROM "t") + <lease> + 1
FROM "next" WHERE r."space" = "next"."space" AND r."run_key" = "next"."run_key"
RETURNING r."space", r."run_key", r."listener", r."payload", r."attempts", r."spared"
```

- The process notes its monotonic clock **before** it sends the claim. Its own deadline for these rows is that instant plus the lease. The database's lease end is at least 1 s later. So the process always gives up first.
- A returned row with `attempts - spared > max attempts` is not run. It is dead-lettered at once with the reason "the replica running attempt N stopped; no attempt is left". This keeps today's rule that an attempt is counted at claim (`webhook.rs:364-368` says why), so a run that kills its replica every time still ends in the dead letters.
- `"t"` is evaluated once. `clock_timestamp()` written twice could give 2 values.

### 5.4 Renew

A task per replica, every third of the lease. 1 statement per queue, by key, in pieces of 1000 keys.

```sql
UPDATE "$triggerruns" AS r
SET "next_attempt" = floor(extract(epoch from clock_timestamp()))::bigint + <lease> + 1
FROM (VALUES (<space>, <run_key>, <attempts>), ...) AS k("space", "run_key", "attempts")
WHERE r."space" = k."space" AND r."run_key" = k."run_key"
  AND r."attempts" = k."attempts" AND r."claimed_by" = <boot id>
RETURNING r."space", r."run_key"
```

- The keys are the runs the process has in memory at that tick. Nothing else is renewed.
- A key sent and not answered was claimed by another. Its task is dropped at once.
- A key answered gets a new local deadline: the instant before the send, plus the lease.
- A renewal that fails is tried again at the next tick. Each run's local deadline keeps counting. A run whose deadline passes is dropped by its own timer. Correctness does not need the renewal task to be healthy.
- A run that settles inside a third of the lease is never renewed.
- A row in the table that the process has no task for (a claim answer lost on the wire) is not renewed. It is due again after 1 lease.

### 5.5 Settle

Each is 1 autocommit statement that ends `AND "attempts" = <n> AND "claimed_by" = <boot id>`. It answers whether it matched. No match is `Settled::Lost`: the task logs it, counts `ordo_trigger_lost_claims_total`, and does nothing else.

| Outcome | Statement |
|---|---|
| Done | `DELETE FROM "$triggerruns" WHERE <key> AND <fence>` |
| Failed, attempts left | `UPDATE ... SET "claimed" = false, "claimed_by" = NULL, "claim_attempt" = NULL, "next_attempt" = <database now> + <backoff(attempts - spared)> WHERE <key> AND <fence>` |
| Failed, none left | `WITH "gone" AS (DELETE ... WHERE <key> AND <fence> RETURNING *) INSERT INTO "$deadletters" (...) SELECT ..., <database now>, <reason> FROM "gone" ON CONFLICT ("space", "run_key") DO NOTHING` |
| Busy (pull request 2) | As "attempts left", plus `"spared" = "spared" + 1`, due after the busy wait with jitter |
| Shutdown, unfinished | As busy, due at once, for a list of keys in 1 statement |

- The dead letter is 1 statement, so a stale replica can never write one.
- A settle that fails on the database is retried by its own task until the run's local deadline. Then the process forgets the run, the lease ends, and the run executes again. That is the at-least-once case. It no longer strands the batch and no longer counts toward quarantine.

### 5.6 Running, and the one rule on claiming

Pull request 1 keeps the serial loop, and claims 1 run at a time: a claim counts the attempt, so 15 runs claimed to wait behind one that stops the replica would each lose an attempt and dead-letter without running. Pull request 2 must keep that from happening to a chunk. It makes the runner a dispatcher:

- A pass claims 1 chunk, spawns each run as its own task in a `JoinSet`, and returns. A full chunk returns `more`, so the supervisor re-enters at once (`worker.rs:29-39`).
- Each task waits on 3 things: the handler, the loss of its claim (the renewal said so, or its local deadline passed), and shutdown. Losing the claim drops the handler. A routine's open transaction rolls back when its `TxConn` is dropped.
- A panic in a task is reported by the `JoinSet` and settled as a failed attempt.
- **No semaphore, no count of running work.**
- **The rule against hoarding.** A claimed row is invisible to a replica that has room. So a pass claims `chunk - waiting` rows, where `waiting` is this replica's claims that have not settled and are younger than `ORDO_PG_ACQUIRE_TIMEOUT_MS`. Every wait on the way to being admitted is bounded by that budget (`admit`, `ordo-pool/src/lib.rs:1692-1736`) or refuses at once (the function engine). A run older than the budget is running. No handler has to say so.
- What the rule bounds: at most 1 chunk of runs waiting per replica. What it does not bound: running runs. Long runs start at up to 1 chunk per budget per replica, 128 a second at the defaults. Millisecond runs free their place as they settle.
- A run that ends `Busy` for the whole replica (the pool refused) stops claiming for 1 busy wait. When no run ended on the replica while the refused one waited, it stops until every run it put back is due, and 2 looks more (2.5 s by default), or until a run ends on it. With 1 wait for both, a replica with no room could claim the same runs again each time they came due, ahead of a replica with room, and hold them 2 s each time (2026-12-28).
- A run that ends `Busy` for its tenant (the tenant's share of the pool, the function engine's tenant limit) puts that tenant on the replica's skip list for 1 busy wait. The claim leaves its rows for others. So does a run that waited 1 busy wait for a function slot on a full replica and got none. Without this, 1 tenant at its function limit with a backlog bounces about 1000 rows a second.

### 5.7 Busy is not an attempt

- `Busy` must reach the runner as a type. `PoolError::Saturated` already arrives as `Fail::Store` with class `Busy` (`ordo-fault/src/fail.rs:40`). The function path loses it: `run_triggered` answers a `String`. It changes to answer `ordo_fault::Fail`, and `FnError::Busy { scope }` keeps its scope. `BusyScope::Process` and `BusyScope::Tenant` already exist on the branch.
- A busy run is released with `spared + 1`. `attempts` still rises, so the fence holds. Backoff and the dead-letter test both use `attempts - spared`.
- A run can be spared without end. That is load. It shows as `ordo_trigger_spared_total` and as the age of the oldest due run. It is never dead-lettered for it. A run that had what it needed and lost its race every time is another case, and does end (5.10, rounds).

### 5.8 Connections of its own

- Claim, renew and settle go through a **queue pool**: a second small `Pool` on the control database, built the way the door's store pool is (`store_pool_config`, `crates/ordo-host/src/runtime/config.rs:441`), with `Pool::connect_without_ddl`.
- A flood of runs that fills the request pool cannot then stop a renewal or a settle.
- Pull request 1 may use `ctx.pool`, because its runner is serial. The queue pool arrives with the parallel runner.

### 5.9 Enqueue

The 2 inserts into `$triggerruns` (`triggers.rs:413-423`, `:929-943`) write `next_attempt` as database now, not the replica's `now`. A replica whose clock is ahead no longer delays its own runs.

### 5.10 As built in pull request 2

These replace what 5.3, 5.6, 5.7 and section 9 say.

- **A claim counts no attempt.** Counting at the claim cannot be right for a chunk: a run that stops its replica would cost each run waiting beside it an attempt. The claim raises `attempts` and `spared` together, so `attempts` is still the fence and the count (`attempts - spared`) stands still.
- **An attempt is counted when a run begins.** A fenced update lowers `spared` by 1 and is durable before the body executes. For a routine that is after its write has a connection. It is 1 small write a run, sent for all the runs that begin together.
- A spared or released run sets `spared` back, whether or not it had begun. A failure always counts.
- Runs that had really begun beside one that stops the replica do lose that attempt. The database cannot tell which of them did it.
- **The rule against hoarding uses that mark, not the age of the claim.** Not every wait before a run begins is bounded by the acquire budget: reaching a tenant can wait on its keys (10 s), a dial and several checkouts. So `waiting` is the claims that have not begun, and one older than twice the budget no longer counts, so 1 slow tenant cannot stop the claims of the rest.
- **A tenant at its share is told apart from a full pool** (`PoolError::SpaceSaturated`). The first skips the tenant. The second pauses the claims, unless the pool is the tenant's own.
- **A routine's write is tried again when it loses a race** (`40001`), as a request's is. It was tried once, which the serial runner hid.
- The queue pool waits for a connection for a sixth of the lease, not 2 s, so runs that all end together are not refused their settles.
- There is no gate and no reserve for requests (section 9, pull request 6). Measured cost before the write turn below, 300 runs of 200 ms and 20 writes a second in 1 tenant: the writes took 3.0 to 4.6 s at the median and 23 to 52 of 100 were refused as busy, on pools of 2, 4 and 8 alike. The runs took 64 s on each: writes that overlap in 1 tenant lose a serialization race and are tried again, so they go about 1 at a time. The pool is not what limits them. Work outside the tenant was not slowed from 4 connections up.
- **The write turn** (owner, 2026-12-26; `ordo_exec::turn`). A tenant's runs write 1 after another on each replica. A run waits for its turn before it takes a connection, and is put back uncounted when it does not come in time. Requests never take it. It is per replica: nothing depends on it to be correct.
- A run in line does not count as waiting to begin, and a tenant with a long line has no more claimed. So 1 tenant's line stops no other tenant's claims.
- **A run's last try holds up its own tenant's writes** (the gate, below). Measured without it: 5 runs of 200 ms beside 20 page writes a second, and none had committed after 30 s. With it all 5 had after 6.3 s, 1 round of tries each. Over 140 runs, 2 needed a second round: Postgres can still cancel the last try for a read/write dependency. So the bound is 1 round of tries, rarely 2, after its turn comes; it is not absolute. No try of a run holds up another tenant directly.
- Same load with the turn and the gate: page writes 5 to 6 ms at the median, 0.22 to 0.25 s at the 99th percentile, none refused. Another tenant's: 5 ms and 18 to 19 ms (0.19 to 0.42 s before the gate). The 300 runs took 71 to 72 s, not 64, because they give way. A page write with nothing beside it takes 1.0 ms and 1.3 ms, with the gate and without.
- **The gate** (`turn::open`, second review). An advisory lock for each tenant, held until the commit. Every write shares it, and a run's last try takes it for itself.
  - The order is `$renames`, the gate, rows, the append lock, for every write. Taking the append lock first turned that order around: a page that had a row and waited for the append lock was in a deadlock with a run that then came to the row, and the run lost each time.
  - A write only looks whether the gate is free. If not, it ends its transaction and looks again later, with no connection in hand. So nothing waits for the gate with a lock another write wants, and no write has a snapshot from before its wait.
  - **A look takes its snapshot before its lock.** A commit between the 2 left the gate free to a write that could not see it, and that write lost. So the look then asks whether anything its snapshot lacks has committed, and if so takes a new snapshot, for `ORDO_WRITE_LOOK_AGAIN_MS` at most (8 ms; `ENDED_SINCE`). The question adds 0.05 ms to a write.
  - Commits of every database on the server count, because Postgres does not say where one was. Each costs 1 round trip more, and no write is kept out by them. Looks made again, measured with the load in another database (2026-12-30, Postgres 17 on a laptop): 2% at 500 commits a second, 6% at 2,000, half at 20,000. At 127,000 nearly every look is late: after the 8 ms the write goes in as it is and can lose, as before this check.
  - Each repeat uses a transaction id, so many of them bring the server's next freeze vacuum nearer.
  - A person's write takes it for itself from its third try, if it comes within `ORDO_WRITE_ALONE_WAIT_MS` (250 ms). Beside a slow run it never does, because the run shares the gate for as long as it takes. The write then holds up the tenant's other requests only, by a second lock that requests share and runs do not. Until 2026-12-28 it went on beside them and could lose every try: with 6 people on 1 row beside a run of 8 s, 5 of 236 writes were refused as `serialization_conflict`, and none without the run. Every request waits 250 ms at most for a row that a run in flight has changed, and is then made again without that lock: holding it, or sharing it, it would be in the way of the others for as long as the run takes. A request's body may hold or share that lock for `ORDO_WRITE_ALONE_MAX_SECS` at most, as a run may hold the gate; past that it is made again without it.
  - Those that want it alone line up in the process first, and the first keeps its place until it has committed. At the gate many at once kept each other out: with 120 people on 1 row the longest write took 1.0 to 1.5 s, and 0.2 to 0.3 s with the line. A session lock would do the same across replicas, and the write path takes none (`implementation.md`).
  - A run has it for `ORDO_WRITE_ALONE_MAX_SECS` at most (20 s). Its statement is then cancelled, and it is put back uncounted. The cancel has a socket of its own and is sent until the body has ended, so a full pool does not stop it. A call to a peer is left at once. The connection is not used again: a late cancel would end someone else's statement. A run dropped while it has the gate, by a lost lease or a shutdown, gives way the same, and a shutdown waits up to 2 s for that. So does a request whose caller left, also on its last try, when it has the whole database. This holds after the body too: in the overlays, the wait for the tenant's log and the checks at the commit. Until 2026-12-29 the statement it was in went on in the database, and the tenant's next write waited for it: 15.0 s beside a statement of 15 s, and about 6 ms now.
  - **Between 2 runs that hold it alone, the others get in.** With 2 replicas the second run waited in the queue and had the gate the moment the first let go, so pages waited for both. A run that finds the gate shut now waits until it is open and 100 ms more. The worst wait of a page's try, with any number of replicas: 250 ms of a run standing in the queue, 20 s of its hold, what its statements after the body take, and 64 ms to the next look.
  - Only its last try asks for the whole database (`overlay::take_turn`), for 250 ms at most. It waited without a bound before: another tenant's write took 19.9 s beside a run of 10 s.
  - Erasing a tenant takes it alone too, first before anything is destroyed, for `ORDO_ERASE_WAIT_SECS` at most. So a refusal leaves the tenant whole. If it stops after the keys are gone, the owner sends the same deletion again, and the door lets that 1 call through. The other replicas hear that the keys are gone as soon as they are, and stop serving the tenant then. Writes that do not go through `Executor::attempt` (undo, prune, import) and replicas from before the gate do not take it.
- **Rounds** (owner, 2026-12-27). A run that lost its last try, or was over its hold, is put back uncounted, and `rounds` on its row goes up by 1 in the same statement. At `ORDO_TRIGGERS_MAX_ROUNDS` it is dead-lettered, by the path a failed run takes. On the row and not in memory, so a restart or another replica goes on counting.
- **A claim that the database refuses** shows as `ordo_trigger_claims_failing` and as `claims_failing` in the health answer. It quarantines the runner only when waiting cannot mend it: a table, a column or a permission is missing.
- **Left:** a step of a schema change (`"$renames"` in `EXCLUSIVE` mode) waits for the writes in flight, and every tenant's new writes wait behind it. Beside a slow run that is as long as the run.
- **Left:** a long write transaction fills Postgres's table of predicate locks, and then writes in every tenant are refused (`howto-routines.md`).

## 6. Table changes and the upgrade path

All in `ordo_pool::platform_ddl`, appended to `TRIGGERS_DDL`, run at boot by `ensure_platform_tables` under its lock.

```sql
ALTER TABLE "$triggerruns" ADD COLUMN IF NOT EXISTS "claimed_by" text;
ALTER TABLE "$triggerruns" ADD COLUMN IF NOT EXISTS "claim_attempt" int;
ALTER TABLE "$triggerruns" ADD COLUMN IF NOT EXISTS "spared" int NOT NULL DEFAULT 0;
ALTER TABLE "$triggerruns" ADD COLUMN IF NOT EXISTS "rounds" int NOT NULL DEFAULT 0;
CREATE INDEX IF NOT EXISTS "$triggerruns_due" ON "$triggerruns" ("next_attempt", "run_key");
CREATE INDEX IF NOT EXISTS "$triggerruns_old_claims" ON "$triggerruns" ("space", "run_key")
  WHERE "claimed" AND "claim_attempt" IS DISTINCT FROM "attempts";
```

- The same on `$attestdeliveries`, with its key `(space, upto, head)` (`webhook.rs:111-122`).
- `$mailoutbox` gets `claimed_by` and `spared`. It has no `claimed`, and it already has an index on `next_at` (`ordo-mail/src/lib.rs:1269`).
- No new table.
- A nullable column, or one with a constant default, rewrites nothing.
- `CREATE INDEX` blocks writes to the table while it builds. A queue table is small unless a backlog exists. Say so in the release note.
- `$triggerruns_old_claims` is empty once every replica is new. It costs nothing then. It goes with the adoption pass.

### Old and new replicas together

Old replicas name their columns in every statement (`triggers.rs:514-613`, `webhook.rs:370-478`), so new columns do not disturb them.

| Case | What happens |
|---|---|
| New replica has a row | `claimed = true`. An old replica skips it |
| New replica releases a row | `claimed = false`. Either kind may claim it |
| Old replica claims a row | `claimed = true`, `attempts + 1`. `claim_attempt` no longer equals `attempts`. No new replica takes it for an ended lease |
| Old replica finishes or fails | Unfenced, as today. It touches only rows it claimed |
| Old replica stops with a row | Adopted, below |
| Rows stranded before the upgrade | The same rows, the same rule. They run again after the grace. Stalled `coalesce` listeners start again |

**Adoption.** A row with `claimed = true` and `claim_attempt` not equal to `attempts` was claimed the old way. A worker on every replica that has a runner stamps such rows every 30 s:

```sql
UPDATE "$triggerruns" SET "claim_attempt" = "attempts", "claimed_by" = 'adopted',
  "next_attempt" = <database now> + <grace>
WHERE "claimed" AND "claim_attempt" IS DISTINCT FROM "attempts"
```

- The row is then an ordinary lease that nobody renews. It is due when the grace ends.
- An old replica that is really running it finishes first and deletes it. One that fails it and claims it again raises `attempts`, so the row is adopted afresh with a new grace.
- The statement is safe to run twice, so no replica leads for it. There is 1 leadership for the whole deployment: a process with only the trigger workers must not take it from the one with the clock and the checkpoints, and a leader with no runner would adopt nothing.
- A row stranded on its last attempt is dead-lettered when claimed, with the reason in 5.3.
- **The grace covers 1 old run, not an old batch.** An old replica claims 16 rows and runs them one after another. A row that waits in that batch for longer than the grace is run by a new replica, and then by the old one when it gets there. The old finish has no fence and deletes the row, even while the new replica runs it.
- That is a run executed twice, never a run lost: the old replica deletes a row only after it ran it.
- It needs 16 old runs that together pass 30 minutes. No released version runs functions from a trigger, and an old routine body takes milliseconds. So the default stays 1800. An old replica left frozen for longer than the grace does the same.

**The numbers during a rollout.** An old replica compares `attempts` alone, so a spared run dead-letters slightly early on an old replica.

**Rolling back.** Rows a new replica has claimed at that moment stay `claimed = true`. Old replicas never free them. That is today's defect for those rows. Rolling forward adopts them.

**1 release later:** remove the adoption worker, the `old_claims` index and the `claimed` term of the claim, and stop writing `claimed`.

## 7. Settings

Each gets a row in `docs/settings.md` and an entry in `ordo_host::settings::REGISTRY`. A value outside its range refuses the boot and names the setting and the default.

| Setting | Meaning | Default | Floor | Cap | PR |
|---|---|---|---|---|---|
| `ORDO_TRIGGERS_LEASE_SECS` | How long a claimed run stays hidden without a renewal. Bounds the delay after a replica stops. Renewal is a third of it | 60 | 15 | 3600 | 1 |
| `ORDO_TRIGGERS_ADOPT_GRACE_SECS` | How long a row claimed the old way is left before it is due. A value set must exceed `ORDO_FN_WALL_CEILING_SECS` plus 60, or the boot is refused naming both | 1800, or that ceiling plus 61 if more | 60 | 90000 | 1 |
| `ORDO_TRIGGERS_CLAIM_ROWS` | Rows 1 claim statement takes. Replaces `RUN_BATCH = 16` (`workers.rs:23`). Not a limit on running work | 256 | 1 | 4096 | 2 |
| `ORDO_TRIGGERS_MAX_ATTEMPTS` | Counted attempts before a dead letter. Replaces `MAX_ATTEMPTS = 5` (`triggers.rs:502`) | 5 | 1 | 20 | 2 |
| `ORDO_TRIGGERS_MAX_ROUNDS` | Rounds lost to other writes of the tenant before a dead letter (5.10) | 20 | 1 | 1000 | 2 |
| `ORDO_TRIGGERS_BACKOFF_MAX_SECS` | Longest wait between attempts. Replaces the 6 in `1 << min(attempts, 6)` (`triggers.rs:505-507`) | 64 | 1 | 86400 | 2 |
| `ORDO_TRIGGERS_BUSY_WAIT_SECS` | Wait before a busy run is due again, jittered from half to one and a half. Also how long a busy tenant is skipped and claiming pauses | 1 | 1 | 300 | 2 |
| `ORDO_TRIGGERS_TURN_WAIT_SECS` | How long a run waits for its tenant's turn to write before it is put back, uncounted (5.10) | 10 | 1 | 300 | 2 |
| `ORDO_TRIGGERS_RUN_MAX_SECS` | Longest 1 run may take on a live replica before it is dropped and settled as failed. Must exceed `ORDO_FN_WALL_CEILING_SECS` | that ceiling plus 60 | 30 | 90000 | 2 |
| `ORDO_PG_QUEUE_POOL_SIZE` | Connections claim, renew and settle use, apart from the request pool | 2 | 1 | 32 | 2 |
| `ORDO_WORKER_SHUTDOWN_GRACE_SECS` | How long workers get at shutdown before unfinished runs are released. Replaces the literal 10 (`serving.rs:284`) | 10 | 1 | 3600 | 2 |
| `ORDO_FN_PER_TENANT` | The most function calls at once for 1 tenant on 1 replica. Replaces `per_space: 10` | `ORDO_FN_PER_REPLICA` (owner, 2026-12-27) | 1 | 10000 | 3 |
| `ORDO_FN_PER_REPLICA` | Function calls at once on 1 replica. Replaces `per_process: 100` | 100 | 1 | 10000 | 3 |
| `ORDO_ATTEST_LEASE_SECS` | The lease for attestation deliveries | 120 | 30 | 3600 | 4 |
| `ORDO_ATTEST_CLAIM_ROWS` | Replaces `CLAIM_BATCH = 8` (`attestdrain.rs:74`) | 8 | 1 | 500 | 4 |
| `ORDO_PG_BACKGROUND_RESERVE` | Connections of each pool held out of background work's reach. Owner decision 1 | 0 until he rules | 0 | size minus 1 | 6 |

- `ORDO_MAIL_LEASE_SECS`, `ORDO_MAIL_MAX_ATTEMPTS` and `ORDO_MAIL_BATCH` stay.
- The runner's tick stays under `ORDO_WORKER_TRIGGERS_RUNNER_TICK_MS` (`docs/settings.md:620`).
- **Goes away, per the owner's words:** the serial loop of 16. Nothing in the runner limits running work.
- `backoff_secs` stays 1 function. The supervisor calls it too (`worker.rs:108-111`). It gains the cap as an argument.
- `QUARANTINE_AFTER = 10` (`supervisor.rs:107`) stays. One run's failed settle no longer reaches it.
- Fix in passing: `docs/settings.md:456` and `settings.rs:1541` give `ORDO_PG_SPACE_RESERVE` a default of 0. The code's default is a quarter of the pool, at least 1.

## 8. Failure cases

| Case | What happens | Worst result |
|---|---|---|
| A replica is killed mid-run | It renews nothing. Its rows are due within 1 lease and 1 s. Another replica claims them | 61 s of delay. The attempt was counted. No overlap |
| A settle fails after a run | That task retries until its local deadline. Other runs are untouched. The worker does not fail | The run executes again. True today too |
| A paused replica returns | Its rows came due and were claimed. On waking, each run's own timer has passed and drops it. Its first renewal names the rest. Its settles are fenced out | A body in mid-effect at the wake can overlap the new run for a moment |
| A replica cut off from the database | It drops its runs after 1 lease by its own monotonic clock, at least 1 s before another may claim them | No overlap. A 15 minute function starts over |
| The database stalls for everyone | Nobody claims. Every replica drops its runs after 1 lease. The leases end. When it clears, runs are claimed again | Long runs start over. Attempts counted |
| Database failover | Leases are rows and move with the data. Renewals fail and retry. With an asynchronous standby a claim can be lost while its run executes: another replica claims the row with the same `attempts`. The fence on `claimed_by` refuses the first replica's settle | Runs in flight at the failover may run twice. True of any design |
| The database clock steps forward by S | Leases end S early. If S is under two thirds of the lease, renewals land first. Over that, claimed rows come due while their runs execute | Runs in flight run twice. The renewal task compares database time with its own clock at each tick, renews at once on a step, and logs it. Design 2 has the same exposure |
| Clock skew between replicas | No effect. No replica clock is in a queue row | None |
| Every replica restarted, gracefully | The dispatcher stops claiming. Runs get the shutdown grace. `on_shutdown` releases the rest in 1 statement, due at once, spared | A function cut by the deploy starts again. No attempt charged |
| Every replica killed at once | New replicas claim the rows as their leases end | 61 s of delay, attempts counted |
| Old and new replicas together | Section 6 | A run an old replica held past the grace can run twice |
| A tenant erased mid-run | The run in flight fails or commits against the erase, as today. A leftover row is claimed, recorded as skipped and removed (`routines.rs:1329-1338`) | None new |
| A tenant paused mid-run | The gate is at the start (`routines.rs:1369-1377`). A run in flight finishes. Unchanged | A 15 minute function is not cut by a pause |
| A run hangs on a live replica | Dropped at `ORDO_TRIGGERS_RUN_MAX_SECS`, settled as failed, retried on the backoff | Delay |
| A run that stops its replica every time | Each claim counts. The claim after the last attempt dead-letters it without running it | A dead letter after 5 stops |
| A claim answer lost on the wire | The rows are in the table and in no task. They are not renewed. Due after 1 lease | 61 s, 1 attempt counted |

### What a handler must tolerate

At least once, as today. A run may execute again after a failure, and again after its effect committed and its finish did not. New and rare: **twice at the same time**, after a frozen replica wakes or a failover loses a commit.

- A routine body that marks its rows no longer matches them on the second run. A routine that only appends is not safe to repeat.
- A triggered function gets `runKey` in its input, the same on every attempt (branch `functions.rs:1745-1752`). A function that calls outside must send it as its idempotency key. `docs/howto-functions.md` should say this also covers a second execution at the same time.

### A 15 minute function, under each design

| | This design | Design 2 |
|---|---|---|
| Writes while it runs | 45 row updates | 0 |
| Cancelled when healthy if | no renewal lands for 60 s | no stamp lands for 20 s |
| Restarted by a false expiry if | the process freezes for over 60 s, or the clock steps | the process freezes for over 30 s, or the clock steps |
| Delay after its replica stops | up to 61 s | about 35 s |

## 9. What bounds load

"No cap" is met in the runner: it counts nothing that is running. These are the limits that exist, and each is at the database or in the engine that owns the resource.

| Limit | Value | Where | On reaching it |
|---|---|---|---|
| Connections to a database | `ORDO_PG_POOL_SIZE`, cores held to 2..8, per replica per database | `ordo-pool/src/lib.rs:248-257` | waits up to `ORDO_PG_ACQUIRE_TIMEOUT_MS` (2000), then `Saturated`: busy, spared |
| One tenant's share of a pool | size minus `ORDO_PG_SPACE_RESERVE`. Unset: a quarter, at least 1 | `ordo-pool/src/lib.rs:626-629`, `:1695-1716` | the same, and the tenant is skipped for 1 busy wait |
| Writes in 1 tenant | 1 at a time at the chain append, `pg_advisory_xact_lock` | `crates/ordo-exec/src/commandlog.rs:32-55`, `:171` | waits, holding its connection |
| A statement | `ORDO_PG_STATEMENT_TIMEOUT_MS`, 30000 | `docs/settings.md:452` | the run fails, counted |
| Function calls | `ORDO_FN_PER_REPLICA` (100), and `ORDO_FN_PER_TENANT` when set | `ordo-fn/src/slots.rs` | A full replica: the run waits for a slot up to 1 busy wait, then `Busy`: spared. A tenant at its own cap: `Busy` at once, spared. Either skips the tenant for 1 busy wait |
| Function memory, CPU, wall | `ORDO_FN_MEMORY_BYTES`, `ORDO_FN_CPU_SECS`, `ORDO_FN_WALL_SECS` and their ceilings | `docs/settings.md:533-538` | the call fails, counted |
| Rows an `each` routine handles | `ORDO_ROUTINE_EACH_MAX_ROWS`, 500 | `docs/settings.md:607` | the next run reads again |
| Runs waiting to be admitted | 1 chunk per replica (5.6) | new, the runner | the next claim is smaller |
| Postgres | `max_connections`, commit rate | the database | everything |

### The risk the owner should see

Runs and people's requests share each database's pool, and it queues in arrival order. Today the serial loop hides that. With parallel runs and a backlog of slow runs, up to 1 chunk of run tasks can stand in the queue ahead of a request. A request waits 2 s and answers `server_busy`.

The fix is at the pool, where the owner said limits belong:

- A **background gate** on each pool. A handle made with `Pool::background()` takes a permit from the gate before it joins the pool's queue, and keeps it for the life of the checkout. It is the shape `Pool::sweeping` already has (`ordo-pool/src/lib.rs:1531-1548`).
- A run's writes use a background handle. Queued runs then wait at the gate, never in front of a request. At most a gate's worth of runs is ever ahead of a request.
- The gate's size is the pool's size minus `ORDO_PG_BACKGROUND_RESERVE`. With a reserve of 0 the gate alone already removes the deep queue. A reserve above 0 keeps connections that only requests can take. That number is owner decision 1.

### Cost at thousands of runs a second

| Step | Today | This design |
|---|---|---|
| Claim | begin, 1 statement, commit, per 16. A full sort of the table | 1 autocommit statement per 256, by index |
| Settle | begin, 1 statement, commit | 1 autocommit statement |
| Renew | none | 0 for a run under 20 s. Else 1 row update per 20 s |
| Held during a run | nothing | nothing |
| Row versions per run | 2 | 2 |
| Indexes touched per run | 1 | 2 |

- At 2000 runs a second on 1 replica: about 8 claims and 2000 settles a second on the queue pool. A renewal lists the runs in flight at that instant, about 10 at 5 ms each.
- 100 long functions cost 5 row updates a second.
- The settle is what grows. If measured to matter, settles group: 1 `DELETE` for many keys, each still fenced. Not in these pull requests.
- The claim changes an indexed column, so it is never a HOT update. Dead index entries gather at the head of `next_attempt` until vacuum. Tighter autovacuum on the 3 queue tables is worth a line in the docs.
- Under saturation, up to 1 chunk of runs bounces per acquire budget per replica: about 128 spared releases a second at worst. It does not grow with the backlog. If `ordo_trigger_spared_total` shows it matters, design 2's window (grow by 1 per clean settle, halve on `Busy`) is the next step, with a measured run before it is trusted.
- Claim order is `next_attempt`, then key. A tenant with a large backlog is served before later arrivals of others until its limits push it back: its busy runs are rescheduled behind, and the skip list leaves its rows.

## 10. Where each piece lives (rules 9, 11, 12)

| Piece | Crate | Layer |
|---|---|---|
| `lease::Queue`: a value that describes a queue table (name, key columns, due column, payload columns, whether it has `claimed`) | `ordo-pool`, `lease.rs` beside `jobs.rs` and `nodes.rs` | language |
| `lease::claim`, `renew`, `finish`, `retry`, `spare`, `take` (delete and return, for a dead letter), `adopt` | `ordo-pool` | language |
| `lease::Leases`: the runs 1 process has, their local deadlines, the renew call, the release at shutdown, the boot id | `ordo-pool` | language |
| The trigger queue's description, its dead-letter insert, its backoff | `ordo-exec`, `triggers.rs` | service |
| The attestation queue's description and dead letter | `ordo-exec`, `webhook.rs`, used by `ordo-secstream` | service |
| The mail queue's description | `ordo-mail` | service |
| The dispatcher, the renew worker, the adoption worker, the queue pool, the settings | `ordo-host`, `workers.rs`, `settings.rs` | host |
| `Pool::background()` and its gate | `ordo-pool` | language |

- A move down, not an interface. 3 service crates need it and all 3 already depend on `ordo-pool`.
- Dead-lettering stays each queue's own, because the 3 dead-letter shapes differ. It runs inside the shared fenced `take`.
- **Found duplicated, to be named in each pull request:** the `MATERIALIZED` claim pasted in 4 places (`jobs.rs:106-116`, `triggers.rs:517-525`, `webhook.rs:372-382`, `mail/lib.rs:1613-1621`); `MAX_ATTEMPTS` and `backoff_secs` shared by import (`webhook.rs:80`).
- **Left, and why:** `claim_schedule` and the cadence claims advance a `next_due` and hold nothing. The tenant setup lease and `replay::claim_lease` are single named rows, not queues. Leadership stays a session lock.
- **`$jobs`:** `claim_jobs` and `finish_job` have no production caller and carry the defect. Delete them and their test in pull request 5. Keep the table and `enqueue`. **Superseded 2026-12-30** (`jobs-table-fills-with-rows-nothing-reads`): `enqueue` is gone too, because nothing read what it wrote. The table stays for replicas on an older version, and `jobs.sweep` empties it.
- **CDK (rule 13):** no syntax changes. No CDK work.
- **Rule 7:** the defect gets a task in "Reported fixes", with tests 11 and 12 named as its guards. The board was not touched from here.

## 11. Tests

In `ordo-pool`, against the conformance cluster, 2 pools standing for 2 replicas:

1. 2 claimers at once never get the same row. A claim never exceeds its chunk.
2. A claimed row cannot be claimed before its lease ends, and can after, with no other act.
3. A late replica's finish, retry, spare and take match nothing after a re-claim. The newer claim's row is untouched.
4. A claim replayed with the same `attempts` and another `claimed_by` is fenced out.
5. Renewal extends exactly the keys sent, answers exactly those still claimed, and leaves a row the caller did not list to expire.
6. The lease is by the database's clock: no replica time is an argument of any statement.
7. A spared release leaves `attempts` rising and does not move a run toward the dead letters. A counted one does.
8. The claim after the last attempt dead-letters without running.
9. The claim's plan uses `$triggerruns_due` (an `EXPLAIN` assertion, as `outbox-claimed-not-sent` guards its plan).
10. **Mixed versions.** A table made by the old DDL, holding rows, some `claimed = true`, gains the columns. The old claim, finish and fail statements, kept as text in the test, run beside the new ones. An old claim is never taken for an ended lease. A new claim is never taken by an old replica. Every run finishes once when nothing is stopped. Stranded rows are adopted and come due after the grace, and an old replica's re-claim earns a fresh grace.

In `ordo-host` (`tests/routines.rs`, the real handler, a short lease set by the test):

11. **A replica killed mid-run.** Replica A claims a run whose handler blocks. A's tasks are aborted with no release and its renewals stop, which is all the database sees of a kill. Replica B runs it within 1 lease. The handler ran twice, 1 finish, `attempts = 2`, no dead letter.
12. The same with a `coalesce` listener: its next batch fires after the recovery. The regression test for the reported defect.
13. A paused replica: A's renewals are held past the lease while its handler blocks. B completes the run. A resumes. A's task is dropped, its settle matches nothing, and the lost-claims counter is 1.
14. A settle that fails once on the database is retried, does not stop the other runs, and does not count against the worker.
15. A run that stops its replica on every attempt is dead-lettered after the last, with the reason of 5.3.

Pull request 2 adds:

16. Parallel: 1000 runs with a handler that sleeps 50 ms finish far under 50 s on 1 replica, and the peak running passes 256.
17. 1000 routine runs with a pool of 4 all complete. None dead-letters. The count of waiting runs never passes 1 chunk.
18. `Busy` for the replica: a handler that admits 10 and answers `Busy` otherwise. All runs finish, none dead-letters, `attempts - spared = 1` on each.
19. `Busy` for 1 tenant: tenant X always busy, tenant Y free. Y's runs all finish while X's wait. X's are never dead-lettered.
20. Shutdown: unfinished runs are due at once on another replica, with no attempt counted.
21. A run past `ORDO_TRIGGERS_RUN_MAX_SECS` is dropped and retried.
22. With the request pool held full, renewals and settles still land through the queue pool.

1 process test (`scripts/pre-push.sh --e2e`): start `ordo serve`, start a triggered function that waits on a test server that never answers, `SIGKILL` the process, start a second, and see the run complete and the row gone.

Attestation and mail keep their suites and gain tests 2, 3 and 11 on their own tables. Each test goes in the test map and the coverage inventory.

## 12. Pull requests, in order

> **Owner, 2026-12-26:** runs go in parallel beside requests and nothing is reserved for requests. Pull request 6 (the background gate and `ORDO_PG_BACKGROUND_RESERVE`) is dropped, and pull request 2 does not wait for it. Ordo promises no order between runs. See `docs/corpus-rulings.md`.

Sizes are in agent sessions (AGENTS.md "Sizing work"). A CI round is about 12 minutes.

| # | What | Size | Paces it |
|---|---|---|---|
| 1 | **Closes the defect.** `ordo_pool::lease` (claim, renew, finish, retry, take, adopt, `Leases`), the columns and 2 indexes on `$triggerruns`, enqueue on the database clock. `triggers.rs` onto it. The runner stays serial and claims 1 run at a time, but: claims are leases, a renew worker runs, each settle is fenced, autocommit and retried on its own, a lost claim drops the run, the claim past the last attempt dead-letters, `on_shutdown` releases. The adoption worker. `ORDO_TRIGGERS_LEASE_SECS`, `ORDO_TRIGGERS_ADOPT_GRACE_SECS`. Tests 1 to 6, 8 to 15. The "Reported fixes" task | L: 2 sessions, a review between | 2 to 3 CI rounds. The kill tests wait on real leases of a few seconds |
| 2 | **Built.** The parallel runner: the dispatcher, a task per run, the rule against hoarding, `Busy` and `spared` for the pool's refusal, the skip list, the queue pool, the remaining `ORDO_TRIGGERS_*` settings, the shutdown grace. Tests 7, 16 to 22. Fix the stale `ORDO_PG_SPACE_RESERVE` default in the docs | L | A review. A measured run at a few thousand runs a second against the conformance cluster |
| 3 | Built with function triggers: `run_triggered` answers `Fail`, and a run the engine has no room for is spared. `ORDO_FN_PER_TENANT` and `ORDO_FN_PER_REPLICA` are settings, and the refusal names them. A full replica does not stop the claims: a run waits for a slot, and a freed one goes to the waiting tenant with the fewest calls running | S | that merge; owner decision 2 for the defaults |
| 4 | Attestation deliveries onto the lease. `ORDO_ATTEST_LEASE_SECS`, `ORDO_ATTEST_CLAIM_ROWS` | S to M | 1 CI round |
| 5 | Mail onto the lease: `claimed_by`, the database clock, 1 row at a time as now, no renewal. Delete `claim_jobs` and `finish_job` | M | 1 to 2 CI rounds. The `outbox-claimed-not-sent` suite stays green |
| 6 | **Dropped by the owner, 2026-12-26.** `Pool::background()`, the gate, `ORDO_PG_BACKGROUND_RESERVE`. Runs use it | M | owner decision 1 for the default. Can land before 2 if he answers early |
| 7 | The process kill test | S | may take 2 tries to make steady on CI |
| 8 | 1 release later: remove adoption, the `old_claims` index and the writes of `claimed` | S | a release in between |

- Pull request 1 alone ends "a run claimed by a replica that then stops is never retried", repairs rows already stranded, and restarts stalled `coalesce` listeners.
- Pull request 2 should not reach a deployment with slow runs before pull request 6, or before the owner has seen the risk in section 9.
- Total: about 8 to 10 sessions and 10 to 14 CI rounds.

## 13. The owner's decisions

1. **Should each pool keep connections that only requests can take?** Runs and requests share a pool. The gate in section 9 stops runs queueing ahead of requests either way. A reserve also guarantees requests a connection while runs fill the rest. **Recommend yes: `ORDO_PG_BACKGROUND_RESERVE` defaults to a quarter of the pool, at least 1, the same shape as the tenant share. 0 turns it off.** It is a limit at the database level. It costs background work a quarter of its throughput under a flood.
2. **The function engine admits 10 calls a tenant and 100 a replica. Both become settings. Keep 10 and 100 as the defaults?** **Recommend yes.** Each call can hold `ORDO_FN_MEMORY_BYTES`, so the number bounds a replica's memory. A run over the limit now waits and is never failed for it, so the limit no longer destroys work. A deployment that wants more raises the setting. **Ruled 2026-12-27:** 100 a replica stays, and a tenant has no limit of its own unless one is set. A tenant can be big, and 1 tenant alone was held to 10 of 100.

Not asked, because he ruled it: runs of 1 listener in 1 tenant may now overlap on 1 replica. With 2 replicas they already could. A `coalesce` listener still has 1 run at a time.

## 14. Main risks

- **Mixed versions.** `claim_attempt = attempts` is the only thing that tells a lease from an old claim. It must be right in every statement that writes either column. Test 10 exists for this. If it is wrong, the failure is a run executed twice during a rollout, never a lost run.
- **The rule against hoarding rests on 1 premise:** every wait before a run is admitted is bounded by the acquire budget. A handler path that waits longer elsewhere would be counted as running early. That costs extra claims, never correctness.
- **Pull request 2 before pull request 6** exposes requests to queued runs.

## 15. Not verified

- That dropping `FnHost::call` mid-call frees its instance and its permits, and cuts an outbound call in flight.
- Where exactly a run's write handle is made, so that `Pool::background()` reaches every statement of a routine and of a triggered function's ops (`platform_write_served`, `WokenOps`).
- That `PoolError::Saturated` from a tenant's share can be told from one from the pool's own bound. Both are `Saturated` today (`ordo-pool/src/lib.rs:1711`, `:1724`). The skip list needs the difference, so `PoolError` may need a scope.
- The attestation delivery's HTTP timeout against a 120 s lease.
- Build time of the 2 indexes on a large live `$triggerruns`.
- Whether `platform_ddl` may set autovacuum storage parameters on the queue tables.
- The exact form of `FOR UPDATE SKIP LOCKED` beside the scalar read of `"t"` in the claim. It should need no `OF`. Test 1 and test 9 settle it.
- That every queue is in the control database in a deployment with a database per tenant. Mail says so (`ordo-mail/src/lib.rs:16`) and the attestation drain uses the worker's pool. The lease does not depend on it, since it needs no shared table.
- The pause gate for a triggered function was read on the branch at `routines.rs:1462-1466`, not run.
- Line numbers on the branch are as of 0343e9a8 and will move.
