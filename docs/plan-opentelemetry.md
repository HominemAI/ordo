# Logging and observability against OpenTelemetry

**Status, 2026-12-26 (owner):** future work, quality of life, after the current streams. Built as 1 feature set in 1 pull request, not the 9 below. Prometheus scraping of `/metrics` stays, beside OTLP. Tenant id and any relevant detail are attached by default. JSON log lines on stderr by default.

Audit and plan, 2026-12-26. Read-only. Checked on `bleeding` (c17fe8be). Nothing was built or run.

**Lead line.** Ordo meets OpenTelemetry on none of the 3 signals today. Metrics come closest. The plan is 9 pull requests, about 10 to 11 agent sessions.

## 1. What exists

### Process logs

- Every server process logs with `eprintln!` to stderr. Free text, one line each.
- No logging crate. No workspace crate depends on `tracing`, `log` or `opentelemetry`. `tracing` and `log` are in `Cargo.lock` only through other crates.
- No levels. A few lines carry the word `WARNING`.
- No timestamp. The container runtime adds one.
- No correlation id, request id or trace id on any line.
- A component prefix by habit: `ordo-supervisor:`, `door:`, `routine {name}:`, `worker triggers.runner:`.
- Tenant ids appear inside the text (`tenant {space}`), not as a field.

`eprintln!` sites in `src/`, counted with `git grep` on `bleeding`. Total 292. The count includes any site inside an inline test module.

| Crate | Sites | Kind |
|---|---|---|
| `ordo-host` | 141 | server |
| `ordo-supervisor` | 36 | server |
| `ordo-cli` | 25 | output for the person at the terminal |
| `ordo-console` | 24 | server |
| `ordo-identity-service` | 19 | server |
| `ordo-evolution` | 12 | library |
| `ordo-verify-proof` | 9 | output for the person at the terminal |
| `ordo-peer` | 9 | library |
| `ordo-signin` | 4 | library |
| `ordo-deployment-core` | 4 | library |
| `ordo-metrics` | 3 | library |
| `ordo-mail`, `ordo-api` | 2 each | library |
| `ordo-pool`, `ordo-exec` | 1 each | library |

- 258 sites are server or library logging. 34 are terminal output and stay as they are.
- In the host the largest files are `runtime/deploy_listener.rs` (23), `runtime/assemble.rs` (19) and `routines.rs` (14).

### The security stream

- `crates/ordo-secevent`: an append-only, hash-chained record with its own prefix `ordo.secevent.v1`. Design in `docs/security-logging-design.md` §6.1.
- 2 scopes. A tenant's own stream holds its members' denials. The deployment's stream holds what has no tenant home: unverified callers, sweeps across tenants, sign-ins, deploys, quotas, pauses.
- `crates/ordo-secstream` drains it to Postgres and serves it.
- Read by: `GET /security/events?space=` for a tenant, `std.deployment.securityEvents` for the deployment's own (`security_record.rs:1-12`).
- Checked by `ordo verify --security`.
- The attestation webhook sends signed heads out (`ordo.attestation/1`). It sends heads, not events.
- The "deployment security log" that `implementation.md` describes as ordinary structured logging is not built. `ordo-metrics/src/metrics.rs` says so: "the JSON-per-request log is not".

### Metrics

- `crates/ordo-metrics`, layer service. An in-process registry of counters, histograms and gauges.
- Served at `/metrics` on the host in Prometheus text format 0.0.4, behind the `platform.metrics` capability (`ordo-host/src/serve.rs:345`, `:1090`).
- `/alerts` evaluates the 1 built alert rule, denial volume.
- Histograms: `ordo_op_duration_seconds{op,outcome}`, `ordo_chain_append_lock_wait_seconds`, `ordo_chain_append_seconds`.
- A hard cap on series, with `ordo_metrics_series_dropped_total` counting the drops.
- Per replica. It resets on restart. No push. No totals across replicas.
- The identity service, the supervisor and the console serve no `/metrics` (grep found the 1 route).

### Health

| Process | Endpoints |
|---|---|
| Host | `/health/live`, `/health/ready`, `/health/deep`, `/health/deploy` |
| Identity service | `/health/live`, `/health/ready` |
| Console | `/health/live`, `/health/ready` |
| Supervisor | `/health/live` |

### Traces and ids

- No traces. `howto-operating.md:497`: "OpenTelemetry spans are documented but not emitted."
- No `traceparent` is read or written anywhere (grep).
- No request id header.
- A command group has a correlation id (`grp_…`, `ordo-commandlog/src/command.rs:24`). It joins the rows of one call in the command log. It is on no log line and no metric.
- Unverified: whether the correlation id is returned to the caller.

### Backend functions

- 1 row per call in `$fnruns` (`ordo-host/src/functions.rs:83`): function, version, `space`, wake, principal, start, wall and CPU time, peak memory, fetch count, hosts, bytes in and out, outcome, message, logs, blocked hosts.
- `console.log`, `.warn` and `.error` lines go into the row's `logs`, with a level.
- Read with `ordo fn runs`, `ordo fn log <run>` and `std.deployment.functionRuns`.

### Other records

- Usage ledger: `$usage` and `$usage_replica`, off unless `ORDO_USAGE_LEDGER=1`. For billing, not telemetry.
- Observed op cost and each node's row in `$nodes` (`ordo-metrics`).

### The board task

`model-observability`, "Model observability, built in". Status Filed, future, no asks. The owner, 2026-10-16, wants an app's model calls visible: model, tokens, cost, latency, errors, per op, function, tenant and person. It would sit on the egress proxy and backend functions. No design yet.

### What the design already says

`docs/implementation.md:490-540`, "Observability [proposed]", already pins the target:

- OpenTelemetry, 1 span per request, with a fixed attribute set (`ordo.op`, `ordo.space`, `ordo.principal`, `ordo.correlation`, `ordo.cost_class`, `ordo.outcome` and more).
- Child spans that mirror the dispatch pipeline.
- JSON logs, 1 event per request, with the correlation id.
- What never appears in telemetry: parameter values, row values, sealed plaintext, page tokens, idempotency keys, bearer tokens.

So the intent matches the owner's ask. Only the metrics part was built.

### Per tenant and per deployment

| Thing | Scope |
|---|---|
| A tenant's security stream | per tenant |
| A tenant's command log | per tenant |
| `$fnruns` rows | per tenant (`space` column), stored in the deployment's database |
| `$usage` rows | per tenant, stored in the control database |
| The deployment's security stream | per deployment |
| `/metrics` | per replica. A `space` label only on a few series, or with `ORDO_METRICS_PER_SPACE` |
| stderr lines | per replica, tenant id inside the text |
| Health endpoints | per replica |

### What a deployment owner can export today

- Scrape `/metrics` with Prometheus.
- Collect stderr from the container.
- Read security events through the door.
- Point the attestation webhook at their own endpoint.
- Read `$fnruns` with the CLI.
- Nothing speaks OTLP.

## 2. Against OpenTelemetry

Spec details below are from memory. Each one marked "check" must be read in the current spec before it is built on. No version number is asserted.

| Area | OpenTelemetry expects | Ordo today |
|---|---|---|
| Traces | Spans with trace id, span id, parent, kind, status, attributes | none |
| Metrics | Instruments exported over OTLP, with a resource, units and a start time | a private registry, Prometheus text, pull only |
| Logs | Records with timestamp, severity number and text, body, attributes, trace id and span id | free text on stderr |
| OTLP | gRPC and HTTP (protobuf, and JSON) | none |
| Resource | `service.name`, `service.version`, `service.instance.id`, the deployment environment (key name: check) | none. The node id in `$nodes` could be the instance id |
| HTTP conventions | Server and client spans, `http.server.request.duration` (name and unit: check) | `ordo_op_duration_seconds` by op, not by route |
| Database conventions | Client spans with the system name and operation (keys: check) | none |
| Messaging conventions | Spans and links for queued work | none. Routines, triggers and workers are queue-shaped |
| FaaS conventions | Invocation spans, trigger kind, cold start (keys: check) | `$fnruns` holds the same facts in a table |
| GenAI conventions | Model, token counts, operation (status was "in development": check) | nothing. This is the `model-observability` task |
| W3C Trace Context | `traceparent` and `tracestate` in and out | none |
| Across federation | Context carried on calls between deployments, with care at a trust boundary | none |
| Into a function's outbound calls | Client span, optional header injection | none. `ordo-egress` counts fetches and hosts |

Two Ordo facts shape the comparison:

- **SQL is built with values inline** (`sql_lit`, seen across `ordo-exec`). The statement text holds tenant data. It must never be a span attribute.
- **Prometheus scraping is an accepted OpenTelemetry path.** A Collector can scrape `/metrics` today. That is why metrics are "partly".

## 3. Verdict

| Signal | Verdict | Why |
|---|---|---|
| Traces | does not meet | No spans, no propagation |
| Metrics | partly | Scrapeable by a Collector. No OTLP, no resource, no standard names, 1 process only |
| Logs | does not meet | No severity, no structure, no trace correlation |
| Propagation | does not meet | No `traceparent` anywhere |

## 4. The plan

### The one interface (rule 9)

A new crate, `ordo-telemetry`, layer **foundation**.

- Foundation, because `ordo-pool` (language layer) and `ordo-egress` (foundation) must call it, and no crate may reach up (rule 12).
- It is the only crate that names `opentelemetry*`. A check in `scripts/` refuses the name anywhere else, and refuses `eprintln!` in server crates.
- It exposes: start from settings, a logger, spans, `inject` and `extract` for headers, a metrics push, flush and shutdown.
- One typed error, `TelemetryError`. It keeps its cause and says what a caller can do: fix a setting, or nothing (an export failed and will be retried).
- An export failure never fails a request. It is counted (`ordo_telemetry_export_failures_total`) and logged to stderr at most once per interval.
- Attribute keys are typed constants in this crate. A call site cannot pass a free-form key. Redaction is then a property of the type, not of review.

### Crates

| Crate | Use | Note |
|---|---|---|
| `tracing` | the in-process API for spans and log events | already in the lock file through other crates |
| `tracing-subscriber` | JSON lines to stderr | |
| `opentelemetry`, `opentelemetry_sdk` | the SDK | Rust stability per signal: check |
| `opentelemetry-otlp` | OTLP export | HTTP with protobuf first. gRPC pulls in `tonic` |
| `tracing-opentelemetry` | spans from `tracing` to the SDK | |
| `opentelemetry-appender-tracing` | log events to OTLP logs | name and status: check |
| `opentelemetry-semantic-conventions` | key names | |

All live in `ordo-telemetry`. The versions, the minimum Rust version and whether each is stable need 1 research pass before pull request 2.

### Metrics: reuse, do not re-instrument (rule 11)

- `ordo-metrics` stays the one place a metric is recorded.
- On a tick it hands its snapshot down to `ordo-telemetry`, which pushes it over OTLP. The higher crate calls the lower one. No new interface.
- Added: a process start time, units, the resource, and the HTTP server duration histogram at the door.
- `/metrics` stays. Scraping keeps working.
- How Prometheus names map to OTLP names: check.

### Settings, with secure defaults

- **Export is off until an endpoint is set.** With no endpoint the SDK is not started.
- The standard names are honoured: `OTEL_EXPORTER_OTLP_ENDPOINT`, `OTEL_EXPORTER_OTLP_HEADERS`, `OTEL_EXPORTER_OTLP_PROTOCOL`, `OTEL_SERVICE_NAME`, `OTEL_RESOURCE_ATTRIBUTES`, `OTEL_TRACES_SAMPLER` and its argument.
- The headers value is a secret. It is read once, never logged, never echoed by a settings read.
- Ordo's own settings, each named in `docs/settings.md`, each refusal naming the setting and the value to change:

| Setting | Default | Meaning |
|---|---|---|
| `log.format` | `json`, or `text` on a terminal | stderr format |
| `log.level` | `info` | lowest severity written |
| `telemetry.sample_ratio` | a number, to be chosen | share of traces kept. A setting, not a constant |
| `telemetry.incoming_context` | `restart` | a caller's `traceparent` starts a new trace with a link. `trust` continues it |
| `telemetry.peers` | empty | peers that trace context is sent to and accepted from |
| `telemetry.function_fetch_context` | `off` | whether a function's outbound call carries `traceparent` |
| `telemetry.principal` | `off` | whether a principal id is an attribute |
| `telemetry.function_logs` | `off` | whether a function's console lines are exported |
| `telemetry.tenant_security_events` | `off` | whether tenant streams are mirrored |

### What is never exported

- The list in `implementation.md`: parameter values, row values, sealed plaintext, page tokens, idempotency keys, bearer tokens.
- Added here: SQL text, query strings, request and response bodies, email addresses, secret names' values, the OTLP headers.
- A function's outbound call exports the host only, as `$fnruns.hosts` does.
- Baggage is never read and never sent.
- A tenant id is an attribute on spans and logs. It is a metric label only where it is today.
- A test proves it: a request that carries marker values in every one of those places, and an in-memory exporter that must contain none.

### The security stream and `$fnruns`

| Existing | Keep, bridge or replace | How |
|---|---|---|
| Security stream | keep, and bridge one way | It stays the tamper-evident record. A copy of each event may be sent as an OpenTelemetry log record for a SIEM. The copy is marked as a copy. The deployment's stream is mirrored when export is on. A tenant's stream only by setting |
| `$fnruns` | keep, and bridge | It is what `ordo fn runs` reads and it works with no collector. Each run also becomes a span. The row gains a `trace_id` so the 2 join |
| `/metrics` | keep | OTLP push is added beside it |
| Usage ledger | keep, untouched | It is for billing |
| Command log | keep, untouched | `ordo.correlation` on the root span joins a trace to a group |

Nothing is replaced. OpenTelemetry records are lossy and unsigned by design. They cannot be the audit record.

### Propagation

- **At the door.** Read `traceparent`. Default: start a new trace and link to the caller's. A public caller is not trusted to set the trace id or the sampling bit.
- **Between deployments.** `ordo-door-client` is already the one client for the door. It injects the header for peers in `telemetry.peers`. The granter accepts it only from a listed peer.
- **Routines, triggers, workers.** The wake carries a link to the write that caused it. A new trace per run, so a slow worker does not stretch a request's trace.
- **Functions.** 1 span per run. Each outbound call through `ordo-egress` is a client span. The header is sent only where the setting allows it, because it tells an outside host a trace id.

### Cost on the hot path

- Export off: a disabled span is a few nanoseconds. No allocation, no lock.
- Export on: spans go to a bounded queue. A full queue drops and counts. Export runs on its own task. A request never waits for it.
- An attribute string is built only when the span is sampled.
- Shutdown flushes with a time limit.
- Measured, not assumed: the `bench/` runs with export off, on at the default ratio, and on at 100%. The numbers go in the pull request.

### Tests

- In-memory exporter in `ordo-telemetry`: shape of every span, log record and metric point.
- The redaction test above.
- Propagation across 2 deployments, on the existing peer test harness (`ordo-host/tests/peer_routine_calls.rs`).
- 1 CI job against a real OpenTelemetry Collector container with the file exporter. It proves the bytes are OTLP a collector accepts.
- A script check: no `eprintln!` in server crates, no `opentelemetry` outside `ordo-telemetry`.
- `scripts/pre-push.sh` runs the new check (rule 10).

### Pull requests, in order

| # | Pull request | Size | Model |
|---|---|---|---|
| 1 | Research pass on crate versions and spec keys. `implementation.md` "Observability" moved from proposed to a plan. The owner's answers recorded | S | Sonnet |
| 2 | `ordo-telemetry`: settings, resource, typed keys, JSON stderr logger, OTLP logs, the error type, the test exporter, the script check | M | Opus |
| 3 | Move the 258 server and library `eprintln!` sites to the logger, with severity and attributes. Host first, then the rest | L | Sonnet |
| 4 | Traces at the door: root span, pipeline child spans, `ordo.correlation`, incoming context, the sampler | M | Opus |
| 5 | Spans below the door: database calls in `ordo-pool`, chain append with its lock wait, key release | M | Sonnet |
| 6 | Metrics over OTLP from `ordo-metrics`. The HTTP histogram. `/metrics` on the identity service | M | Sonnet |
| 7 | Propagation: the door client and peers, links for routines and triggers, function run spans, `ordo-egress` client spans, `$fnruns.trace_id` | M | Opus |
| 8 | Security stream mirror | S | Sonnet |
| 9 | Collector job in CI, the bench numbers, `howto-operating.md` and `settings.md` | M | Sonnet |

- Total: 2 S, 6 M, 1 L. About 10 to 11 agent sessions and 12 to 16 CI rounds.
- Pull requests 5 and 6 can run side by side after 4. At most 2 building agents at once.
- What sets the pace: the owner's answers below, the research pass (1 try, 2 if a crate is not stable), the Collector job settling in CI (1 to 3 rounds), and CI at about 12 minutes a round.
- No CDK work. Nothing in the `.ordo` language changes (rule 13).
- Model observability is not in this total. It becomes GenAI spans on top of pull request 7, on its own task.

## 5. The owner's decisions

Each is 1 question with a recommendation. They belong on the board as asks.

1. **In-process API: `tracing` with a bridge, or the OpenTelemetry API directly?** Recommended: `tracing`. It is the Rust habit, it is already in the lock file, and it gives the stderr logger for free.
2. **OTLP over HTTP first, gRPC later?** Recommended: yes. HTTP reuses the TLS stack already in the tree. gRPC adds `tonic` and can come as a feature.
3. **Honour the standard `OTEL_*` names?** Recommended: yes, with Ordo's own settings only for what the standard does not cover.
4. **Is a tenant id allowed as a span and log attribute by default?** Recommended: yes. It is an opaque id and a deployment owner cannot debug without it. Principal ids stay off by default.
5. **A caller's `traceparent` at the public door: restart or trust?** Recommended: restart with a link. `trust` is a setting.
6. **Trace context across federation: off, or on for listed peers?** Recommended: off by default, on for peers the deployment owner lists.
7. **May a function's outbound call carry `traceparent`?** Recommended: off by default, on by setting.
8. **Which records are mirrored when export is on?** Recommended: the deployment's security stream yes. A tenant's stream and a function's console lines only by setting.
9. **Does the exporter go through `ordo-egress`'s rules?** A collector is usually at a private address, which those rules exist to refuse. Recommended: the endpoint is the deployment owner's own setting and is trusted, private addresses allowed for this destination only. Unverified: what the 6 pins in `security-logging-design.md` §7b refuse.
10. **stderr becomes JSON by default in a container?** Recommended: yes, with `log.format text` to switch back. It changes what any log scraper sees today.
11. **Model observability: part of this work or its own task?** Recommended: its own task, started after pull request 7.

## 6. Not verified

- Every OpenTelemetry detail marked "check", and all crate names, versions and stability.
- Whether the correlation id reaches the caller.
- Whether any `eprintln!` site sits in a test module (the 292 is a raw count).
- What `ordo-egress`'s pins refuse.
- Whether the console and the supervisor need metrics of their own.
- The hot-path cost. It is a target until the bench runs.
