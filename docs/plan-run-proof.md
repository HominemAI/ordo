# Proof that a run was done: the options

Date: 2026-12-26. Read-only research. Nothing was built or run. No repo file and no board entry was changed.
Read on `bleeding` (561e201b), `origin/run-claims-lease` (b2be64ff) and `origin/stream-c-function-triggers`.
"Branch L" below is `origin/run-claims-lease`. "Branch C" is `origin/stream-c-function-triggers`.

## 1. Summary in 10 lines

1. Today a finished run leaves no record of its own. Its `$triggerruns` row is deleted. A run that changed nothing leaves nothing at all.
2. A routine's writes are in the tenant's command log, attributed `routine:<name>@<version>`. The entry does not carry the run's key, so nobody can tie an entry to a run.
3. The effect and the settle are 2 transactions, and can be 2 databases. That gap is why a run can execute twice.
4. Ordo does not need consensus (Raft, Paxos). One Postgres per deployment is already the single arbiter. Consensus would replace it, not add to it.
5. The standard answer for work inside the database is: write the completion record in the same transaction as the effect. Ordo's chain can be that record.
6. The chain already refuses a second entry with the same correlation in a tenant. If a run's entry takes the run key as its correlation, a second execution cannot commit. That is exactly-once effect for routines, with 0 new tables.
7. For effects outside the database (mail, webhooks, function egress) no design gives exactly-once. The standard is an idempotency key the receiver checks. Ordo already hands a function its `runKey`.
8. Recommended, smallest first: **A** the run key in the chain (S to M). **B** every terminal outcome as a chain entry, with a counted summary for runs that changed nothing (L). **C** a run receipt a third party can check offline (M, after B).
9. Build A now. It gives proof through `ordo verify` and closes the double-effect case the lease plan lists as open. B waits for the command log compatibility work.
10. The owner decides 3 things: whether a run that changed nothing is recorded, who must be able to check, and whether dead letters and skips go in the tenant's chain.

## 2. What Ordo records today

### 2.1 The records

| Record | What it says | Where | Lifetime | Tamper-evident |
|---|---|---|---|---|
| `$triggerruns` row | A run is waiting or claimed. Key `(space, run_key)`, `attempts`, `next_attempt`, `claimed` | `crates/ordo-pool/src/platform_ddl.rs:146-155` | Deleted when the run finishes: branch L `crates/ordo-pool/src/lease.rs:318-326` | No |
| `$deadletters` row | A run gave up: key, listener, payload, attempts, time, reason | `platform_ddl.rs:156-165`; written branch L `crates/ordo-exec/src/triggers.rs:604-612` | I found no statement that deletes one (grep of `crates/`) | No |
| `$routineskips` row | A run was not executed: `paused`, `undeclared`, `deleted`. Also 1 folded entry per routine and peer for refused rows | `crates/ordo-host/src/routines.rs:53-75`, `:125-171`, `:1335`, `:1363`, `:1374` | I found no delete (grep) | No |
| `$fnruns` row | One function call or attempt: function, version, tenant, `wake`, `principal`, times, outcome, logs | `crates/ordo-host/src/functions.rs:77-100`, `:1756-1793` | `ORDO_FN_RUN_RETENTION_DAYS`, 14 by default: `crates/ordo-host/src/fn_runs.rs:45-50` | No |
| Command log entry | Every write, as a group with a correlation, an actor and before and after images, hashed into the tenant's chain | `crates/ordo-commandlog/src/chain.rs:17-45`; `platform_ddl.rs:40-54` | Until pruned to a signed checkpoint | Yes: `ordo verify` |
| Log lines and metrics | Failures, lost claims, dead letters | branch L `crates/ordo-host/src/trigger_runs.rs:196-217` | The log's own | No |

### 2.2 What ties a chain entry to a run

- A routine's group has the actor `routine:<name>@<version>`: `routines.rs:1380`, `crates/ordo-conformance/src/routine.rs:95-96`, `crates/ordo-conformance/src/write.rs:493-503`.
- The actor is inside the hashed bytes: `chain.rs:32` (the grammar's `group` line).
- The group's correlation is a fresh `cg_<n>`: `write.rs:551-556`. It is not the run key. Nothing in the entry names the run, the batch or the attempt.
- A triggered function runs as `function:<name>@<version>` and gets `runKey` and `attempt` in its input: branch C `crates/ordo-host/src/functions.rs:1707`, `:1745-1752`. Its `$fnruns` row has no column for the run key, so 5 attempts of 1 run are 5 rows that nothing joins: branch C `functions.rs:83-104`.
- A run that changed nothing writes no group. The attempt is rolled back and the run is finished: `routines.rs:1237-1241`, `:1432-1434`, `:1485`. The chain refuses an empty group: `crates/ordo-commandlog/src/command.rs:386-394`.

### 2.3 One transaction or two

Two.

- The effect commits in the tenant's executor, with the chain append inside it: `routines.rs:1468-1472`, `crates/ordo-exec/src/lib.rs:1628-1652`, `crates/ordo-exec/src/commandlog.rs:23-30`.
- The settle is a separate autocommit statement on the worker's pool: branch L `trigger_runs.rs:268-275`, `:304`.
- If the settle fails it is retried until the lease ends, then the run executes again: branch L `trigger_runs.rs:219-231`, `docs/plan-run-claims.md:175`.
- In a deployment with a database per tenant the 2 statements are in 2 databases, so they cannot be 1 transaction. The plan lists "every queue is in the control database" as not verified: `docs/plan-run-claims.md:468`.
- The mail a routine queues (`notify`) is a third step after the commit. A crash between them loses it: `routines.rs:1475-1479`. That one is at-most-once.

### 2.4 What a person can check afterwards

| Question | Today | Command |
|---|---|---|
| Is the tenant's write history intact? | Yes | `ordo verify --space <s> --db <d>`: `crates/ordo-cli/src/operator.rs:540-571` |
| Can an outside party check it with no database? | Yes, for chain heads and proofs | `ordo verify --proof <file>`, `ordo-verify-proof`: `operator.rs:474-505`, `:561-571`. Signed head attestations and the attestation webhook: `docs/howto-audit.md:31`, `:283` |
| Did routine X write this row? | Yes, by actor | the chain, `std.E.history` (`docs/glossary.md:644-645`) |
| Did run K execute and finish? | No. The row is gone and no entry names K | none |
| Did run K execute and change nothing? | No | none |
| Which runs were dead-lettered? | Partly. The supervisor reads them for its own space into its health census | `crates/ordo-host/src/supervisor.rs:851-866`. `ordo triggers` has only `ls` and `deregister`: `crates/ordo-cli/src/triggers.rs:4-5`. I found no command that lists trigger dead letters or skips (grep, not a trace) |
| What did a function attempt do? | Yes, for 14 days, not tied to the run | `ordo fn runs`, `ordo fn log <seq>`: `operator.rs:5783-5794` |

## 3. The standard designs

### 3.1 Effect and completion in one transaction (outbox, inbox)

- **What it is.** The message or the "done" mark is a row written in the same local transaction as the business change. A relay forwards it later. Source: https://microservices.io/patterns/data/transactional-outbox.html
- **What it guarantees.** Effect and record commit together or not at all. For work whose only effect is in that database, this is exactly-once effect. One Postgres queue documents it in these words: "if the transaction successfully commits, the job will never rerun". The same page says it covers only writes in that transaction, never mail or other outside effects. Source: https://riverqueue.com/docs/transactional-job-completion
- **What it does not guarantee.** The relay may publish twice, so the receiver must keep the ids it has handled (the inbox). Source: the microservices.io page above.
- **Cost.** 1 row in the transaction that was already open.
- **On Ordo.** The settle cannot join the effect's transaction in general (2.3). The inbox can: the dedup record goes where the effect is, in the tenant's database. Ordo already has that record. `$commandlog` has a unique index on `(space, correlation)` (`platform_ddl.rs:51-52`), and the append refuses a duplicate under the tenant's lock (`crates/ordo-exec/src/commandlog.rs:272-283`). Revert already uses this as its "already done" guard: `crates/ordo-exec/src/undo.rs:2233-2238`. This is option A.

### 3.2 Idempotency keys for effects outside the database

- **HTTP.** The IETF draft `Idempotency-Key` header, version 09, active, standards track: the key "MUST be unique and MUST NOT be reused with another request with a different request payload"; the resource may store a fingerprint; it should publish an expiry policy; 409 while the first request is running, 422 for a key reused with another body. Source: https://datatracker.ietf.org/doc/draft-ietf-httpapi-idempotency-key-header/
- **A widely used payments API.** Saves the status and body of the first request, replays them, compares parameters, removes keys after 24 hours, keys up to 255 characters. Source: https://docs.stripe.com/api/idempotent_requests
- **A managed queue.** A deduplication id holds for a 5 minute window; a second message with the same id is acknowledged and not delivered. Source: https://docs.aws.amazon.com/AWSSimpleQueueService/latest/SQSDeveloperGuide/using-messagededuplicationid-property.html
- **Webhooks.** The Standard Webhooks spec: `webhook-id` stays the same across retries and is the receiver's idempotency key; id, timestamp and body are signed. Source: https://github.com/standard-webhooks/standard-webhooks/blob/main/spec/standard-webhooks.md
- **What it guarantees.** At-most-once effect at the receiver, inside the receiver's retention window, if the receiver implements it. The sender can prove only that it sent the key.
- **On Ordo.** The door already implements the receiver side: `$idempotency`, keyed `($space, principal, op, key)`, with a fingerprint (`crates/ordo-exec/src/replay_cache.rs:109-121`; `docs/howto-functions.md:559-562`). The sender side exists for functions: `runKey` is the same on every attempt (branch C `functions.rs:1707`, `:1748`). The plan already says a function must send it (`docs/plan-run-claims.md:312`). What is missing is small: Ordo could set the header itself on a triggered function's outbound calls, and mail could carry the run key as its message id. Neither is proof. They are duplicate suppression.

### 3.3 Fencing tokens with leases

- **What it is.** The lock service hands out a number that only goes up. The resource being written remembers the highest it has seen and rejects a lower one. The point is the paused client whose lease ended while it slept. Source: https://martin.kleppmann.com/2016/02/08/how-to-do-distributed-locking.html
- **The condition.** "The storage server [must] take an active role in checking tokens." A fence that only the lock service checks does not protect the resource. Same source.
- **On Ordo: where the fence is one.** `attempts` rises on every claim and never goes down, and `claimed_by` names the process. Every renew and settle matches both: branch L `lease.rs:12-17`, `docs/plan-run-claims.md:111-112`, `:164`. For the queue row itself this is a true fencing token. `claimed_by` is there because an asynchronous failover can lose a claim and hand out the same `attempts` twice (`docs/plan-run-claims.md:295`).
- **Where it is not.** The resource a run writes is the tenant's tables, or an outside service. Neither checks the token. A replica that wakes mid-body can still commit its effect after another replica ran the same run. The plan says so: "A body in mid-effect at the wake can overlap the new run for a moment" (`docs/plan-run-claims.md:292`, `:309`).
- **What closes it.** For a routine, option A: the tenant's chain refuses the second commit. That is stronger than a fence. The first commit wins whichever attempt it was. For an outside service, `attempt` is already in a function's input (branch C `functions.rs:1749`) and can be sent as a token to a service that checks one. Few do.

### 3.4 Durable execution engines

- **What it is.** Each workflow has an append-only event history. Code is replayed against it. A step's result is read from the history, not run again. Source: https://docs.temporal.io/workflow-execution/event
- **What "proof the step ran" means there.** A completion event in the history, written when the worker reports. It is the engine's own record. It is not signed and not hash-chained.
- **The limit.** The same gap as Ordo's. "The Activity function completes successfully, but the Worker crashes just before it notifies" the service, so the step runs again. The advice is an idempotency key made of the run id and the step id. Source: https://docs.temporal.io/activity-definition
- **Cost.** At least 3 history events per step (scheduled, started, completed), a hard cap of 51,200 events per execution, and the rule that workflow code is deterministic. Source: the event page above.
- **On Ordo.** Ordo's routines have no I/O and are 1 transaction (`docs/glossary.md:664-667`). They need no replay. A triggered function is the only multi-step unit. Durable execution would mean recording each op call's result and replaying it on retry. That is a large engine for one case. Ordo's chain is already a stronger history than these engines keep. Not recommended. The part worth taking is the key: run key plus step number.

### 3.5 Postgres job queues

- **The claim.** `FOR UPDATE SKIP LOCKED`. The manual says it is for "multiple consumers accessing a queue-like table". Source: https://www.postgresql.org/docs/current/sql-select.html
- **What they keep as the record of done work.**

| Queue | Done job | Default retention | Source |
|---|---|---|---|
| River | Row kept, state completed | 24 hours completed and cancelled, 7 days discarded. A negative value keeps forever | https://riverqueue.com/docs/maintenance-services |
| Oban | Row kept, then pruned | 60 seconds, 10,000 rows a pass | https://oban.hexdocs.pm/Oban.Pruner.html |
| Graphile Worker | Row deleted on success. No log of keys | none | https://worker.graphile.org/docs/job-key |

- **What that proves.** A plain row that anyone with write access can change. It answers "what happened last night". It is not evidence.
- **Unique jobs.** A key on insert that updates or skips an existing pending job. Ordo has this: the primary key and `ON CONFLICT DO NOTHING` (`platform_ddl.rs:130-134`, `triggers.rs:413-417`).
- **On Ordo.** Ordo is in the third row today. Keeping done rows for a day (a `done` state, or a `$triggerdone` table) is the cheap industry norm. It costs 1 kept row per run and a sweep. I do not recommend it alone: it is a second unverifiable record beside a chain that can carry the same fact with proof.

### 3.6 Consensus proper

- **What it is.** "Multiple servers agreeing on values", used to keep replicated state machines in the same order. It makes progress while a majority is up: 5 servers survive 2 failures. Source: https://raft.github.io/ (the paper at https://raft.github.io/raft.pdf could not be read as text here).
- **What it gives.** One agreed order of events with no single machine that must stay up. A lock service built on it can issue fencing tokens. The fencing article says a correctness lock needs this or an equal single authority. Source: the article in 3.3.
- **What it would add to Ordo.** Nothing that a single Postgres does not already give. Every claim, settle and chain append is decided by 1 primary. Row locks and the tenant's advisory lock are the ordering point (`commandlog.rs:32-55`). A consensus store beside it would be a second arbiter that must itself be kept in step with the database, which is a new failure mode.
- **Where the single arbiter is weak.** Failover to an asynchronous standby can lose commits: "some transactions that were committed may not have been replicated". Synchronous replication closes that. Source: https://www.postgresql.org/docs/current/warm-standby.html (section 26.2.8). That is a setting of the deployment owner's Postgres, not something Ordo builds. The lease's `claimed_by` already covers the lost-claim case.
- **When Ordo would need it.** Only if a deployment had no single database of record: several writable databases for 1 tenant, or runs claimed across deployments. Federation does not do that. Each deployment writes its own chain and peers exchange signed heads (`docs/plan-command-log-compat.md:75-77`).
- **Direct answer.** No. Do not add Raft, Paxos or a consensus-backed lock service.
- **If "consensus" means "more than 1 party agrees the work was done".** That is witnessing, in 3.7. Ordo already has the first half: signed head attestations on every response and an attestation webhook (`docs/howto-audit.md:31`, `:283`).

### 3.7 Verifiable logs, receipts and attestations

- **Hash chain.** Each entry hashes the one before. Changing any entry breaks every later hash. Ordo has this per tenant: `hash = SHA-256(prev ‖ group)`, `chain.rs:44`. Checking 1 entry means reading the chain from a trusted point.
- **Merkle tree log.** An inclusion proof shows 1 entry is in the tree with a short list of hashes. A consistency proof shows a newer tree only appended. A signed tree head is the log's signed size and root. Source: https://www.rfc-editor.org/rfc/rfc9162.html (sections 2.1.3, 2.1.4, 4.10).
- **Signed checkpoint and witnesses.** A checkpoint is 3 lines: origin, tree size, root hash, in a signed note. Other parties may add cosignatures, and must never sign 2 checkpoints that disagree. Source: https://github.com/C2SP/C2SP/blob/main/tlog-checkpoint.md
- **Attestations of execution.** An in-toto statement binds subjects, by digest, to a typed predicate. SLSA provenance is such a predicate: a builder states what it ran, with `builder.id`, `invocationId`, `startedOn`, `finishedOn`. The verifier trusts the builder: it "is trusted to have correctly performed the operation". Sources: https://github.com/in-toto/attestation/blob/main/spec/v1/statement.md , https://slsa.dev/spec/v1.0/provenance
- **What all of these prove.** That a named party said "this happened", that the statement has not changed since, and (with witnesses) that the party has not shown different histories to different people. None proves the work was really carried out. Only the effect being in the same record does that.
- **On Ordo.** This is where Ordo is already strong. For a routine the effect and the statement are 1 entry: the before and after images are the work. What is missing is the run's identity in that entry and an entry for outcomes with no write. A run's completion as a chain entry means `ordo verify` proves it, checkpoints sign it, head attestations and the webhook witness it, and a chain proof carries it offline. No new log is needed. A Merkle tree would make 1-entry proofs short. The public transparency log was already declined (`docs/plan-command-log-compat.md:109`), and a per-tenant chain read from a checkpoint is short enough.

### 3.8 Standards for describing and tracing work

- **CloudEvents 1.0.2.** An envelope: `id`, `source`, `specversion`, `type`. "`source` + `id` is unique for each distinct event", and consumers may treat a repeat as a duplicate. It says nothing about delivery guarantees, signing or integrity. Source: https://github.com/cloudevents/spec/blob/v1.0.2/cloudevents/spec.md
- **OpenTelemetry messaging spans.** Operations create, send, receive, process and settle. Links tie a process span to the message's creation, and are the only way to do so for a batch. Status: Development, not stable. Source: https://opentelemetry.io/docs/specs/semconv/messaging/messaging-spans/
- **W3C Trace Context.** `traceparent` carries a trace id, a parent id and flags. A Recommendation since 2021. A caller's header is advice, and a service at a trust boundary may restart the trace. Source: https://www.w3.org/TR/trace-context/
- **What they prove.** Nothing. They are unsigned, sampled and lossy by design. They answer "what touched what, and how long did it take".
- **On Ordo.** Useful as the shape for the observability work filed as future. A run would be a process span, its settle a settle span, linked to the write that woke it. The run key is the natural CloudEvents `id` if run outcomes are ever sent to the deployment owner's endpoint. Keep them out of the proof path.

## 4. Options for Ordo

### Option A. The run key in the chain (smallest)

**Status: built, 2026-12-26** (owner: "Lets proceed with A"). It differs from the text below in 9 ways:

- The correlation is `run-` and 32 hex digits, a digest of the tenant and the run key. `run:<run_key>` would be replaced in the security stream, which takes no `:` or `@` and at most 64 bytes.
- The run key was not unique. 2 batches of 1 listener opened in the same second shared it. The batch id now ends in a uuid. A key without one, from a server of the version before, may name 2 runs, so its entry keeps a minted `cg_` correlation.
- 1 change could make 2 runs, with 2 keys, and both committed. 2 servers read 1 cursor, or a server stopped between the batch and the cursor. `$triggerdrains` now keeps how far the batches have read, moved in the batch's own transaction from the position the drain read.
- 2 executions at the same moment meet as a serialization conflict, not as `DuplicateCorrelation`. So an execution that fails for any reason asks the chain whether the run committed.
- `ordo triggers show` looks a run up by its key.
- The chain is asked before a run is dead-lettered or recorded as skipped, and a commit whose answer was lost is told from a second execution by the entry's first command.
- An `each` run is 1 group. The access grants a split copies are groups of their own in the same transaction.
- `$fnruns` has the 2 columns. Function triggers fill them when they land. The op calls of a function are not covered.

**What changes.**

- The routine's run opens its write with the correlation `run:<run_key>` in place of a minted `cg_<n>`. The hook exists: `WriteLog::open_batch` (`write.rs:534`).
- The runner reads `AppendError::DuplicateCorrelation` for that correlation as "this run already committed" and settles `Finish`. It is not a failed attempt.
- `$fnruns` gains `run_key` and `attempt` columns, by `ADD COLUMN IF NOT EXISTS` as its last 2 did (`functions.rs:98-100`).
- For a triggered function's op calls, the n-th op of a run takes `run:<run_key>:<n>`. This part needs a design pass: it is exact only if the function calls its ops in the same order on a retry. Could be left to option B.
- No new table. No setting. No change to the chain's bytes: the correlation is already a string in the hashed bytes (`chain.rs:32`). No change to the definition language, so no CDK work.

**What can be proved, and how.**

- A run that wrote did so exactly once in its tenant. The database enforces it (`platform_ddl.rs:51-52`, `commandlog.rs:272-283`).
- `ordo verify --space <s>` proves the entry is intact. The entry names the run, the routine and its version, and holds the rows before and after.
- A person finds a run's work by its key: the correlation column is indexed. A small read (`ordo runs show <key>` or a `std` op) is an S on top.
- It closes the lease plan's open case of a second execution "at the same time" for routines (`docs/plan-run-claims.md:309-311`). A routine that only appends becomes safe to repeat.

**What it does not prove.** A run that changed nothing, a skip, a dead letter. Those stay as they are.

**Cost per run.** 0 extra statements, 0 extra rows. The correlation grows from about 10 bytes to the run key's length, about 40 to 80 bytes, once in `body` and once in each of 2 indexes. At 2000 runs a second that is about 0.3 MB a second more, on entries that were being written anyway.

**With the lease.** It needs nothing from the lease and changes none of its statements. It turns the "run executes again" outcome of a lost settle (`docs/plan-run-claims.md:175`) from a second effect into a no-op.

**With command log compatibility.** None. No new form. A 0.5.1 reader reads the entry.

**Risks to check before building.**

- That an `each` body builds exactly 1 group per run. `log.pending()` is singular (`write.rs:654`), not traced further.
- The dedup lasts as long as the entry. A pruned chain has forgotten it. The undo horizon is 90 days (`docs/settings.md:111`) and a run row lives minutes, so this is theoretical.
- Run keys contain `:` and `@` (`triggers.rs:412`, `:925`). Check nothing parses a correlation by those.
- Sealed payload rows are stamped with the group's correlation (`write.rs:378-382`). Check that a longer correlation is fine there.

**Size.** S to M: part of 1 session to 1 session, 1 to 2 CI rounds. The function part adds an S.

### Option B. Every terminal outcome is a chain entry

**What changes.**

- A new trailer, the **run record**: run key, listener, attempt, outcome (`done`, `nothing_changed`, `skipped` with its reason, `dead_lettered` with its reason). On a group with commands it rides that group. With no commands it is a marker group, the shape the restore marker and the summarised backfill record already have (`command.rs:218-232`, `chain.rs:38-41`).
- Dead letters and skips each write a marker in the tenant's chain with the correlation `run:<run_key>:<outcome>`, before the settle. The duplicate rule makes the retry a no-op, so the 2-database gap cannot double it.
- Runs that changed nothing: 1 **summary** entry per listener per period, holding a count and a hash over the run keys. The backfill record is the precedent: `rows` and `hash32` (`chain.rs:41`). One entry per run is also possible and is the costly choice, below.
- A setting, for example `ORDO_RUN_RECORDS`: `effects` (option A's behaviour, the default), `summary`, `all`. A number that picks the summary period.
- `ordo verify` reports run records it met. A read lists a tenant's run outcomes from the chain.
- No change to the definition language. No CDK work, unless the owner wants the choice per routine in the `.ordo` file. That would be a language change and carries CDK work (rule 13).

**What can be proved.** For every run: that it ended, how, on which attempt, signed by the next checkpoint and witnessed by the attestation webhook. For runs that changed nothing: how many, and that a given key was among them (recompute the hash from the keys).

**Cost per run.**

| Outcome | Extra writes | Bytes |
|---|---|---|
| Wrote something | 0 statements. The trailer rides the group | about 60 to 100 |
| Dead letter, skip | 1 chain append in the tenant | about 350 to 450 with indexes |
| Changed nothing, `summary` | 1 append per listener per period | about 400 per period |
| Changed nothing, `all` | 1 append per run | about 350 to 450 per run |

- `all` at 2000 no-op runs a second is about 0.8 MB a second, near 70 GB a day, and every append takes the tenant's append lock, 1 at a time (`commandlog.rs:32-55`; `docs/plan-run-claims.md:331`). It turns free runs into chain writes. This is why `summary` exists.
- Byte figures are estimates from the grammar and the table shape. Not measured.

**With the lease.** Independent of the claim. The marker is written before the fenced settle. A replica that lost its claim may still write a marker, so the marker must mean "this attempt ended this way", and the duplicate rule keeps it to 1 per run and outcome.

**With command log compatibility (option B there is ruled).** This is a new form. Under that plan it is a "carry" form: a trailer in the reserved range `0x80` and up, with a length, that an older reader keeps and shows (`docs/plan-command-log-compat.md:160-163`). So this option waits for that plan's pull requests 1 and 4. The export must also emit it: the plan found the export already misses 3 trailers (`docs/plan-command-log-compat.md:71`).

**Size.** L: 2 to 3 sessions with a review, 3 to 4 CI rounds. Paced by the compatibility work landing first and by owner question 1.

### Option C. A run receipt a third party can check offline

**What changes.** A command that exports, for 1 run key, the chain proof of its entry (`ordo.chainproof/1` exists) plus the decoded run record. Optionally the same statement in a standard envelope, an in-toto statement whose subject is the entry's hash, and delivery to the deployment owner's endpoint as a signed webhook with the run key as its id.

**What can be proved.** Someone with only the file and the deployment's public key checks that the run's entry is in the tenant's signed history. No database access.

**Cost per run.** 0 unless a receipt is asked for or delivery is on. Delivery is 1 outbound call per run and belongs behind a setting.

**With the lease and the log.** Builds on B's record. No new form of its own.

**Size.** M after B. The standard envelope adds an S and a research step on the format, 1 to 2 tries.

### Not recommended

- **A completed-runs table** (3.5). A second, unverifiable record. Only worth it if the owner wants a plain 24 hour list more than proof.
- **Settle inside the effect's transaction.** Works only when the queue and the tenant share a database, so it would be 2 code paths. Option A gives the same promise in every layout.
- **A durable execution engine** (3.4) and **consensus** (3.6).

## 5. Recommendation

Build **A** now.

- It answers the owner's words for the common case: the work, who did it and for which run, provable with a command that exists.
- It costs nothing per run and adds no moving part.
- It makes routines exactly-once in effect, which the lease alone does not.
- It can ride in the lease's pull request 2 or stand alone. It touches `routines.rs`, the runner's error arm and `$fnruns`.

Then **B** after the command log compatibility pull requests, with `summary` for runs that changed nothing. **C** only when someone outside the deployment needs to check a run.

## 6. The owner's decisions

1. **Should a run that changed nothing leave a record in the chain?** Recommend: not one per run. Off by default, with a setting that turns on a counted summary per listener per period. One entry per run would make every idle run a chain write, about 70 GB a day at 2000 a second.
2. **Who must be able to check that a run was done: the deployment owner with the database, or an outside party with only a file?** Recommend: the deployment owner first (`ordo verify`, options A and B). The offline receipt (C) when a real outside checker exists.
3. **Should dead letters and skipped runs be entries in the tenant's chain?** Recommend yes, in option B. They are rare, they are the outcomes people dispute, and today they are plain rows in the control database that nothing protects.

## 7. Surprises in today's code

- A successful run leaves no trace of itself. The row is deleted, and a run that changed nothing writes nowhere (2.1, 2.2).
- The chain already has the dedup key and the index for exactly-once (`platform_ddl.rs:51-52`). Routines do not use it because the correlation is minted fresh (`write.rs:551-556`).
- `$fnruns` cannot be joined to the run that caused it, though the function itself is handed the run key.
- I found no command or op that lists trigger dead letters or routine skips. The health census reads dead letters for the process's own space only (`supervisor.rs:851-853`). Grep, not a trace.
- A routine's `notify` mail is at-most-once while its writes are at-least-once (`routines.rs:1475-1479`).

## 8. Not verified

- That an `each` body yields exactly 1 group per run.
- How `DuplicateCorrelation` surfaces through `Executor::attempt` to `RoutineRunner::run`. Read at the append only.
- Whether anything parses correlation ids, or bounds their length.
- The byte costs. They are estimates.
- That no code deletes `$deadletters` or `$routineskips` rows (grep only).
- The Raft paper's own text. The project page was read in its place.
- The in-toto signing envelope. The statement page read does not name it.
- Branch C line numbers are as of the fetch on 2026-12-26 and will move.
