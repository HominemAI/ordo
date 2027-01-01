# How to write a routine

For app developers. Built in checklist 12a, 2026-10-08. A routine is work the platform runs by itself, on a clock or after a change.

The design is `definition-language.md` sections 7 and 8. A full example file is `examples/syntax/20-routines.ordo`.

## What a routine is

- A routine is a named block with one `trigger` and one `run` body.
- The platform runs it in every tenant. Nobody calls it.
- It is not an op. It is not in the interface descriptor.
- Its writes land as one command group, attributed `routine:<name>@<version>`.
- The writes go through the write protocol: locks, images, chain append.

## The shape

```ordo
routine <name> [in <domain>] {
  trigger <one trigger>
  run[($now: datetime, $today: date)] [unguarded] [nopause]:
    <write statements>
}
```

The name is lowerCamel and cannot match an op. The optional `in <domain>` must name the domain of the file.

## The three triggers

Every N units of time:

```ordo
routine expireOld in shop {
  trigger every 15m
  run($now: datetime):
    set orders(status == "new" and placed < $now - 7d) { status: "expired" }
}
```

- Units are `s`, `m`, `h`, `d`, `w`.
- `mo`, `y` and `ms` are refused.
- A schedule fires once per period for the whole deployment. It enqueues one run per tenant.

Once a day, at a UTC time:

```ordo
routine morningSweep {
  trigger every day 09:00Z
  run($now: datetime):
    set orders(status == "new" and placed < $now - 7d) { status: "expired" }
}
```

- The `Z` is required. `09:00` without it is refused by name.
- UTC is never implied.

After a change:

```ordo
routine reviewNew {
  trigger when shop.orders.created debounce 5s coalesce
  run:
    set orders(reviewed == false) { reviewed: true }
}
```

- The form is `when <domain>.<entity>.<kind>`.
- Kinds: `created`, `converged`, `deleted`, `written`, `ingested`, `fed`, `reverted`.
- `written` means any of created, converged and deleted.
- An unknown kind is `unknown_event_kind`.
- `debounce 60s` waits for a quiet minute.
- `coalesce` keeps at most one run waiting.
- The change is read from each tenant's own chain.
- A routine first deployed into a tenant with history starts at the head of that chain. It reacts to changes from then on, not to the past.
- A tenant the server could not reach at boot starts at the head too, when it is first reached.
- Only a tenant created after the version was activated starts at the beginning of its chain. All of its chain is new.

## What the body may do, and as whom

- The body is write statements, exactly as in a write op: `set`, `del`, `let x = set`.
- Or a read pipeline followed by `each ->` and write statements. See "Reading rows with each".
- It runs as the routine itself, not as a person.
- `$caller` is refused. A routine has no caller.
- `$list each ->`, over rows a caller sends, is a write op's. A routine runs over rows it reads.
- Every entity and field the body writes must exist.

## Reading rows with each

A body may read rows first and write once per row.

```ordo
routine expire in shop {
  trigger every day 08:00Z
  run($today: date):
    leases(status == "active" and end < $today)[id]
    each ->
      set leases { id: id, status: "expired" }
}
```

- The shape is `run[($now, $today)] [unguarded] [nopause]: <pipeline> each -> <write statements>`.
- A plain write body, with no pipeline, works as before.
- In the emission braces `{ ... }`, and in the `{ id: ... }` of an addressed `del`, the names in scope are the fields of the row the pipeline produced.
- The run's own `$now` and `$today` are in scope too.
- A dotted name the pipeline wrote reaches the same field: `unit.name` for a projected `[unit.name]`, `plants.id` for the `id` of source `plants`.
- After a `group`, the row is the group keys and the aggregate names.
- A statement's condition, `set e(...)` or `del e(...)`, keeps the scope of the entity it writes, as every condition does.
- A name the row does not carry is `invalid_routine`: "is not a field of the row the pipeline produces".
- A `blob` or `json` row field cannot be carried into a write. That is `invalid_routine`.
- The emission passes the same write rules as a write op: `insert_incomplete`, `bulk_identity_field` and the rest.
- One run is one command group, attributed `routine:<name>@<version>`, whatever the number of rows. Its revert undoes the whole run.

The row limit:

- A run handles at most `ORDO_ROUTINE_EACH_MAX_ROWS` rows. The default is 500.
- It is a deployment setting. Unset, zero or not a number means the default.
- When more rows matched, the log says "handled N rows ... and more matched".
- Nothing is carried to the next run.
- A body whose writes take a row out of its selection, like `expire` above, finishes the rest over the next runs.
- A body whose writes leave rows matching meets the same first rows again each run. An example is converge-or-create of an alert by key.

The bound for change routines:

- A clock-woken run passes guards.
- A change-woken run reads only rows reachable from the changed rows: the changed rows and rows one declared ref away. `unguarded` on the `run` header lifts that.
- An emission may converge a row by `id` without `unguarded`: `set projects { id: project, lastActivity: $today }`.
- That row is written when the change reaches it and left alone when it does not.
- A `set` with no condition and no `id` is a create, or a converge-or-create by unique key. In a change routine it is `routine_out_of_bound` unless `run` says `unguarded`.

`ordo check` lists the routine in its ROUTINES section, for example `thirstCheck (every day 09:00Z, each row of plants waterings, at most 500 a run)`.

## The bound for change routines

- A scheduled routine runs with guards passing.
- A routine woken by a change may touch only the changed rows and rows one declared ref away. The ref may point either way.
- The platform narrows every statement's condition to those ids.
- A `set` with no condition creates a row. A change routine cannot do that.
- `unguarded` on the `run` header lifts the bound and allows the create.

```ordo
routine rebuildAll {
  trigger when shop.orders.written
  run unguarded:
    set lines(stale == true) { stale: false }
}
```

- The refusal is `routine_out_of_bound`.

## A routine that wakes itself

A routine's writes are changes like any other. One that writes the entity it listens to, with a kind it listens to, wakes itself again. Nothing stops the loop: `debounce` and `coalesce` only slow it down.

`ordo check` warns about it, for routines and for triggered functions. The program still checks and applies.

```
warning: shop.ordo:21:3: routine `touch` is woken by `shop.orders.written`, and its body converges `orders`: a run can wake it again. Give the write a condition that is false once it has run, or listen to a narrower change: `created` or `deleted`.
```

- A `set` on a row that exists raises `converged`, even when no value changes. So a `created` routine that only updates the row does not wake itself.
- A `del` raises `deleted` on the row and on every row it owns.
- The warning goes away when the write makes its own condition false: `set orders(reviewed == false) { reviewed: true }`. In an `each` body, the pipeline's filter is that condition.
- The check compares literals, `null` and parameters. A condition on another field, on a ref's field, or with `<` and `>` is still warned about.
- A bounded routine on `deleted` is not warned about. The rows it may touch are gone.
- Two routines that wake each other are not looked for.

## Parameters

- Only `$now: datetime` and `$today: date` exist.
- The platform fills both from the run's own instant.
- Declare only the ones the body uses.
- Any other parameter is `invalid_routine`.

## Telling people by email: `notify`

Built 2026-10-22, for the notes app's reminders. A routine can email the people on the rows it writes.

```ordo
routine fireReminders in notes {
  trigger every 30s
  notify admin "A reminder on one of your notes is due"
  run($now: datetime):
    reminders(due <= $now and fired == null)[id]
    each ->
      set reminders { id: id, fired: $now }
}
```

- The line is `notify <level> "<text>"`, between the trigger and `run`.
- After a run commits, each row it created or changed is followed to the row its `acl` lives on.
- That is the row itself, or the owner it inherits its acl from (`reminders.note -> notes owned`).
- Each active member who holds exactly `<level>` there gets one email. Several rows for one person in one run are one email.
- The subject is the text. The body is the text and the line "Open the app to see it."
- Nothing from a row is in the mail. The text is a literal, so the detail stays in the app.
- A person is mailed at the address they sign in with by emailed code. A person with no email sign-in, or a deleted account, is mailed nothing.
- It needs the mail channel, `ORDO_MAIL_KIND` (`howto-sign-in.md` §9). Without it the log says how many people were not told, and names the setting.

Once, and only once:

- A schedule fires once for the deployment, however many servers run.
- The notices are queued after the commit. A run that rolled back tells nobody.
- Write a body that marks its rows, as `fired` above, so the next run no longer matches them.
- A crash between the commit and the queue loses that run's mail. So does a commit whose answer is lost, when the log cannot be read straight after it. The run's writes stand either way. It is not queued twice: a second execution of the run is refused, and queues nothing.
- A queued notice is delivered at least once. A crash after the relay took it can send it again (`howto-sign-in.md` §9).

`invalid_routine` refuses:

- a text that is empty, over 200 bytes, or more than one line;
- a level the acl does not declare;
- a `set` on an entity with no acl, of its own or inherited;
- a body that only deletes.

`ordo check` lists it: `fireReminders (every 30s, ..., emails the holders of `admin`)`.

Not built: other channels (push, SMS), a template, a link in the mail, and the CDK spelling.

## Paused tenants

- A paused tenant's runs are skipped.
- A skipped run is finished. It is not retried.
- Each skip is recorded in the control database's `$routineskips` table, with the reason `paused`, and in the log.
- `nopause` on the `run` header runs the routine anyway.
- The default is not to run.

```ordo
routine heartbeat {
  trigger every 1h
  run nopause:
    set lines(stale == true) { stale: false }
}
```

See `howto-pause.md` for what a pause is.

## Missed runs

A scheduled run is missed when no server was up to start it, or when it could not be queued for a tenant. A run is `late` when the server was up and its clock came too late to it, for example because the database was slow.

- **A missed or late run is recorded as skipped. It is not run late.**
- The record is a row in the control database's `$routineskips`, with the reason `missed` or `late`.
- One outage makes one row for each tenant and routine. `count` is how many runs were missed. The key, `missed-<first>-<last>:<routine>@<version>`, holds the first and last time missed, in Unix seconds. 1 late look makes one row in the same way, and its key begins with `late-`.
- A tenant whose run could not be queued has one row for each routine and version, `unqueued:<routine>@<version>`. Its `count` rises each time and `at` is the last.
- A row is kept 90 days after it was last written (`ORDO_ROUTINE_SKIPS_RETENTION_DAYS`).
- The log has a line for an outage too.
- **What counts as late: more than 300 s after its time**, by the database's clock. Up to then the run still begins, so a short restart loses nothing. `ORDO_TRIGGERS_CLOCK_LATE_SECS` changes it, from 0 to 86400.
- **Late to begin and the reason `late` are 2 things.** That setting is how old a run may be and still begin. The reason `late` says why a run was skipped: the clock was at work and came too late to it, also by 1 s when the next run was due by then.
- With 0 no run begins late. A run whose time comes during a restart is then missed. The clock looks at each whole second, so a run found within 2 s is on time.
- Of several times that passed, only the last can still run, and only within that limit. The next run is at the next time on the schedule.
- A change trigger misses nothing. The server reads the log from where it stopped.

To see them, in the control database:

```sql
SELECT "space", "run_key", "reason", "count", "at" FROM "$routineskips" WHERE "reason" IN ('missed', 'late');
```

**To replay one:**

1. Decide whether you need to. A body that selects by state (`set lines(stale == true)`) does all the outstanding work at its next run.
2. If the work cannot wait, or the body depends on `$now` or `$today`, run the same writes yourself. Call an op that does what the body does. For a triggered function, call the ops it calls.
3. Replay once for each time you need. A later run of the routine does not know about it, so write an op that is safe to repeat.

There is no command that runs a routine now.

## Failures and retries

**What happens once:**

- **A run's writes.** A run can execute more than once, and its writes land once. The command log refuses the second one. That covers the rows of the tenant the run is in, in both kinds of body.
- **A change's run.** A change is put in 1 run of each routine it wakes. 2 servers that read the log at the same moment, or a server that stops halfway, do not make a second run of it.

**What can still happen twice.** Write a body that gives the same result when run twice where one of these matters:

- **The body itself.** A run whose write did not land executes again. So does a run that found nothing to change: it left no entry, and a repeat reads the rows again.
- **Mail.** A notice is queued once and delivered at least once.
- **A triggered function.** Each op it calls is a write of its own, so a repeated run writes again (`howto-functions.md`).
- **Anything outside the tenant's rows.** A call to another service is not undone when the write is refused.
- **Around a rollout.** While servers of a version from before 2026-12-26 run beside new ones, 1 change can make 2 runs, and a run an old server executes can write twice.
- **When a routine's trigger changes**, a server that stops while it hands the log over can wake the routine again for the last changes it read.
- **After a tenant is restored.** The changes after the restored point are read again.

**Retries:**

- A failing run retries after 2s, 4s, 8s and 16s.
- After 5 attempts it is dead-lettered. The command log is asked first. A run that had committed is finished instead. When the log does not answer, the run waits for its lease to end and is asked again.
- The server keeps serving.
- The reason is in the log.

### Runs go in parallel

- Runs start as soon as they are due, side by side, and beside the requests people make. Ordo sets no limit on how many run at once.
- **Ordo promises no order between runs.** 2 runs of one routine in one tenant can overlap, and a later change's run can finish before an earlier one's. A routine whose work must happen in order has to see to that itself, for example with a condition on the rows it writes.
- A `coalesce` routine still has 1 run at a time in each tenant.
- What does limit them is the database. Each run that writes needs a connection, and one tenant's runs and requests together may hold only that tenant's share (`ORDO_PG_SPACE_RESERVE` in `settings.md`).
- A run that gets no connection in time is put back for about a second and tried again. That is not a failed attempt, and it is never given up on for it. `ordo_trigger_spared_total` counts these, by listener.
- **Nothing is held back for requests.** They wait for the same connections as the runs.
- **Writes in one tenant that overlap cannot both commit; one starts again.** So a tenant's runs take turns to write on each server. A run waits for its turn without a connection, for `ORDO_TRIGGERS_TURN_WAIT_SECS` at most, 10 s by default. Then it is put back, which is not a failed attempt.
- A person's write never waits for that turn. It can overlap the 1 run that is writing, and then the run gives way and starts again.
- **A run that gave way on every try but its last holds up the tenant's other writes on that one**, until it commits. Without this a slow run in a tenant whose pages are written all the time would never end. Rarely that try is lost too. The run is then put back for another round, with no attempt counted: after 1 s, then twice as long each time. The number of tries is `ORDO_WRITE_RETRIES` plus 1. Pages of that tenant can then wait about as long as 1 run takes, so keep the writes of a run short. That is 1 run also with several servers: a run lets the pages that waited go first.
- **A run holds up its tenant for `ORDO_WRITE_ALONE_MAX_SECS` at most, 20 s by default.** Past that it gives way and is put back, with no attempt counted, and the log names the setting. A run whose writes take longer commits only when nobody else in the tenant writes meanwhile.
- **A run that cannot finish is given up on after `ORDO_TRIGGERS_MAX_ROUNDS` rounds, 20 by default.** That is about 15 minutes of waits, and the rounds themselves. It goes to the dead letters, and the reason names what would let it finish: shorter writes, or more of `ORDO_WRITE_ALONE_MAX_SECS`, `ORDO_WRITE_RETRIES` or `ORDO_TRIGGERS_MAX_ROUNDS`. Until then you see it here:
  - `ordo_trigger_rounds_lost_total` counts the rounds, by listener. They are not in `ordo_trigger_spared_total`, which is load.
  - `/health/deep` shows `runs_losing` under `triggers.runner`: how many waiting runs have lost a round, on any server. The metric is `ordo_trigger_runs_losing`.
  - `ordo triggers show` says how many rounds a run has lost. The log says so each time.
- **A run Postgres has no room for (SQLSTATE 53200) counts such a round too.** It reads as busy and uses no attempt. After `ORDO_TRIGGERS_MAX_ROUNDS` rounds it goes to the dead letters; 0 means never.
- A page that waited 30 s behind a run (`ORDO_PG_STATEMENT_TIMEOUT_MS`) is told `server_busy`, and the SDK sends it again.
- **A slow run does not hold up another tenant.** 1 write that keeps losing may stop the writes of a whole database, and it asks for that for `ORDO_WRITE_ALONE_WAIT_MS` at most, 250 ms by default.
- **Keep the writes of a run to seconds, also for the database's sake.** Postgres remembers what every write read for as long as an older write is open. When that table is full it refuses writes in every tenant on that Postgres cluster (`out of shared memory`, answered as `server_busy`). The table is one per cluster, so tenants on another cluster are not affected. With the default `max_pred_locks_per_transaction` of 64 and 100 connections, a run of 10 s beside about 175 writes a second was enough. Raise the setting if you need such runs.
- Measured 2026-12-27 with 300 runs of 200 ms each in one tenant and 20 writes a second beside them for 10 s: half of those writes took at most 5 to 6 ms, by pool size, 99 of 100 at most 0.22 to 0.25 s, and none was refused. Another tenant's writes in the same database took at most 5 ms and 18 to 19 ms. Without the runs it is 5 ms and 17 to 20 ms. The runs took 71 to 72 s together.
- A run may take `ORDO_TRIGGERS_RUN_MAX_SECS` at most. Past it the run is stopped and counts as failed. The time starts when the run begins, not while it waits for its turn.

### When a server stops in the middle of a run

- A server claims a run for `ORDO_TRIGGERS_LEASE_SECS`, 60 s by default, and renews the claim while the run goes on.
- A server that stops renews nothing. Another server runs the run again within about that long. The attempt counts if the run had begun. A run that was still waiting for a connection has lost none.
- A server that is shut down in order lets its runs go on for `ORDO_WORKER_SHUTDOWN_GRACE_SECS`, 10 s by default, and gives back the ones that did not end. That attempt does not count. A run still waiting for its turn does not begin any more, and is due at once on another server.
- A server that cannot renew drops the run. The run commits nothing, and another server has it, or will.
- A dropped run stops at its next statement. The statement it is in goes on until it ends, 30 s at most by default, and keeps the run's row locks until then. The other server's run can wait on them. A run that holds up its tenant's other writes at that moment has its statement cancelled, and lets go at once.
- Rarely, a run executes twice at the same moment: a server was frozen and woke, or the database failed over. One of them commits. The other writes nothing and the run is finished.
- A run that stops its server every time is dead-lettered after `ORDO_TRIGGERS_MAX_ATTEMPTS`, 5 by default, with the reason "the replica running attempt 5 stopped; no attempt is left". Runs that had begun beside it on that server lose that attempt too.
- `ordo_trigger_lost_claims_total` counts the runs a server claimed and lost, by listener.
- `ordo_trigger_claims_failing` is how many times in a row a server could not claim runs, and 0 when it can. `/health/deep` shows it as `claims_failing` under `triggers.runner`. While the database is away, busy, read-only or out of disk the server keeps trying. A database that stays busy is raised in the log and in `/health/deep` after `ORDO_WORKER_BUSY_RAISE_SECS`. When a table, a column or a permission is missing, waiting mends nothing, and the runner is quarantined after `ORDO_WORKER_QUARANTINE_AFTER` failures: it tries again more and more slowly, up to every `ORDO_WORKER_RETRY_MAX_SECS`, and goes on by itself once the cause is mended.

### The proof that a run was done

- A run that wrote has 1 entry in the tenant's command log. The entry's correlation is made from the run's key.
- It holds the rows before and after, and names the routine and its version. `ordo verify` proves it was not changed (`howto-audit.md`).
- The correlation is `run-` and 32 hex digits: the start of the SHA-256 of the tenant's id, a newline and the run key.
- While a split is being moved, the access grants it copies are entries of their own beside the run's, with their own correlations. They commit with it or not at all. The run's proof is the 1 entry with the run's correlation.
- To run a dead-lettered run again: `ordo triggers replay --space <space> (--run <key> | --routine <name>) --home <s> --host <h>` (`howto-operating.md`, "Running a Dead-lettered Run Again").
- To look a run up by its key: `ordo triggers show --space <space> --run <key> --home <s> --host <h>` (`howto-operating.md`, "Looking a Routine Run Up").
- When a second execution is refused, the log says `a second execution of run <key> in <tenant> (attempt <n>) was refused`, with the correlation.
- `ordo_trigger_repeats_refused_total` counts them, by listener. It is not a failed attempt, and the run is not dead-lettered.
- The refusal lasts as long as the entry does. A pruned entry refuses nothing.
- A revert does not take the entry away. A run that was reverted and is executed again writes nothing, and the revert stands.
- A new version does not change a queued run's key, so a run is refused across a deploy too.
- A run that committed is not recorded as skipped when its tenant is paused before it comes due again.
- Entries an older version wrote for a routine have a `cg_` correlation and name no run.
- So has the entry of a run an older version queued with a key that 2 runs can share. Such a run is not refused, and can write twice.

### When a routine waits at an entry from a newer Ordo

- After an image rollback, the log can hold an entry this Ordo cannot read. A triggered routine waits there and skips nothing.
- `/health/deep` shows it as `waits_on_newer_entry` under `triggers.drain`, and so does the gauge `ordo_newer_entry_waits`. The log names the routine.
- Run the newer Ordo again and the routine goes on.
- A run whose own entry is in a newer form has committed. Its correlation says so. It is not run again, dead-lettered or recorded as skipped.

### Upgrading from a version without leases

- A run an older version claimed and never finished is found by the new one. It runs again after `ORDO_TRIGGERS_ADOPT_GRACE_SECS`, 30 minutes by default.
- A `coalesce` routine that such a run had stopped starts again then.
- Old and new servers can run side by side. A run an old server claimed and has not finished when the grace ends can run twice, and write twice: an older version gives its entry no run correlation. It is never lost. See `deploying.md`, "Shutdown".
- The upgrade adds 2 indexes to `$triggerruns`. Writes to that table wait while they are built, which is short unless many runs are queued.
- After a rollback, runs the new version had claimed at that moment stay claimed until a new version runs again.

## The two compile classes

- `invalid_routine`: a duplicate name, or a name that matches an op. A wrong `in` domain. A change trigger on another domain. A wildcard or unknown entity. A parameter other than `$now` or `$today`. `$caller`. An entity or field the body writes that does not exist. In an `each` body: a name that is not a field of the row the pipeline produces, and a `blob` or `json` row field carried into a write.
- `routine_out_of_bound`: a change routine's `set` with no condition and no `id`, without `unguarded`.
- `invalid_routine` also refuses a bad `notify` line. See "Telling people by email".

`ordo check` prints either one as `DOES NOT COMPILE [class] reason`.

## How to see them

- `ordo check` prints a ROUTINES section.
- The startup log prints a `routines` line.
- A skipped run is a row in `$routineskips`. Its reason is `paused`, `undeclared`, `deleted`, `missed` or `late`.
- A row skipped because the peer's tenant refused the call (`peer <name> at <field>`) is recorded in `$routineskips` too. There is one entry for each routine and peer, with the `peer`, a `count` of rows skipped so far, the latest reason and time. A refusal that repeats every run raises the count and adds no row. The table holds at most one such entry for each routine and peer in a tenant, so it needs no cap.
- A program with no routines runs the `triggers.*` workers idle, so a later version that adds one starts it with no restart. Idle costs no query.
- A Rust embedding that sets its own wiring (`Runtime::with_triggers`) keeps it across switches. With none, the workers are disabled and the log says "the program declares no routine".

## How often the platform looks

- The change routines' drain visits each tenant once a second while its chain moves.
- A tenant whose chain has not moved is visited less often: after 2 s, then 4 s, then 8 s, up to a ceiling.
- The ceiling is `ORDO_TRIGGERS_IDLE_MAX_SECS`, 10 s by default. It is a deployment setting.
- So a change in a quiet tenant can wait up to the ceiling before its routine is woken. Debounce counts from when the change is read.
- The first change seen puts the tenant back to once a second.
- `ORDO_ROUTINE_EACH_MAX_ROWS` is the other routine setting: the most rows one `each` run handles, 500 by default.
- The scheduled-routine clock reads the tenant list only when a schedule is due.

## A hot deploy

- Any change to a routine, its body, its trigger or its flags, is a new program version. Apply and activate it like any other change.
- An edited body takes effect once that version is active.
- **A run executes under its tenant's version.** A tenant pinned to a version other than the active one runs that version's body, and its command group names that version. A routine the tenant's version does not declare is skipped and recorded as `undeclared`.
- The schedules and change triggers are the active version's. A routine that only a non-active version declares does not fire yet.
- A routine added, retimed or removed by a hot deploy takes effect when each node switches to the version, with no restart. The log prints a `routines:` line with the version.
- `ordo apply` waits for that switch on every node before it returns (`deploying.md` §7, "When a new version is served").
- A routine kept under its name whose trigger changed gets a new cursor when each tenant is next reached after the switch.
- The new cursor starts where the old trigger's cursor stopped. Changes the old one had not read are handed to the new one.
- Once the new cursor passes the old one, the old one is retired and the act is recorded in the tenant's security stream as `listener_deregistered`.
- Only a server on the new version retires it.
- A renamed or deleted routine leaves its cursor behind. The deployment owner retires it with `ordo triggers deregister`.

## What is not built yet

- The top-level `when ... -> run x` line. It is refused with a pointer to the routine form.
- A wildcard entity in a change trigger.
- Reading `$trigger` in a body.
- Rate caps.
