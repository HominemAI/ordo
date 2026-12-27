# The command log: forward and backward compatibility

Audit and plan, 2026-12-26. Read-only. Checked on `bleeding` (c17fe8be) and
`origin/stream-c-function-triggers` (638c17a0). Nothing was built or run.

**Lead line.** The format is backward compatible today and not forward
compatible. Recommended: keep the bytes, make the reader tolerant, and add
one marker for the forms a reader must understand. About 4 agent sessions.

**Status.** Ruled 2026-12-26: option B, a distinct exit code, and the
security stream in the same work. Rows 1 and 2 of "The work" are built, in one
pull request. Rows 3 and 4 are open. Section 1 describes the code before row 1.

**What building it corrected here:**

- `Actor::parse` cannot become tolerant: a test pins that it refuses `admin:root`. `Actor::read` is the tolerant one.
- Pruning by age does need a decoder. It reads each group's newest `at`.
- The plain `actor` and `correlation` columns are not hashed, so an opaque group's own are read from its bytes.
- Option C's marker would read as `Unreadable` today, not as a newer form.
- The export gap was real. `group_json` left out trailers `0x02`, `0x03` and `0x04`. Fixed in row 2.

## 1. Facts

### The format

- The encoding is Ordo's own canonical binary layout. `crates/ordo-commandlog/src/chain.rs:17-45` is the grammar.
- The doc calls it "frozen and unversioned" (`chain.rs:68`, `chain.rs:463`).
- There is no version field, no magic bytes and no domain prefix in a group.
- `hash = SHA-256(prev ‖ group bytes)` (`chain.rs:221`).
- The actor string is inside the hashed bytes. `encode_group` writes `actor.to_string()` as the 2nd field (`chain.rs:284`).
- The `$commandlog` table also keeps `actor` as a plain text column beside `body` (`crates/ordo-pool/src/platform_ddl.rs:41-50`). The column is not hashed. `body` holds exactly the hashed bytes.
- A checkpoint signs `space ‖ upto ‖ head ‖ at` with Ed25519 (`store.rs:319`). No version, no domain prefix. It does not see the actor.

### How the format has grown so far

- 4 trailers (`0x01` to `0x04`) and value tag `6` (decimal) were added "by presence".
- An older group renders the same bytes as before each addition. Golden hashes in `tests.rs` pin that.
- So every addition has been backward compatible: a new reader reads every old entry.
- No addition has been forward compatible: an old reader refuses the new entry.

### What a reader does with a form it does not know

| Unknown thing | Result | Where |
|---|---|---|
| Actor form | `DecodeError::BadActor`, whole group refused | `command.rs:61-85` |
| Value tag | `BadTag`, whole group refused | `chain.rs:658-678` |
| Command kind | `BadTag`, whole group refused | `chain.rs:618-623` |
| Trailer tag | `TrailingBytes`, whole group refused | `chain.rs:537-550` |
| Extra field | Not possible. No field has a length a reader could skip | grammar |

- The refusals are deliberate. The comments say a silently dropped flag or an unattributable actor is worse than a loud failure (`chain.rs:123-130`, `command.rs:58-60`).
- `DecodeError` says every variant "is corruption or tampering, never a lawful older format" (`chain.rs:460-463`). A newer lawful format is not considered.

### What a failed decode does downstream

- Reads decode every row. One bad row fails the whole batch (`crates/ordo-exec/src/commandlog.rs:409`, `:468`).
- Verify decodes, re-encodes, then hashes (`chain.rs:264`). It never hashes the stored bytes directly.
- So an entry the reader does not understand is reported as `TamperKind::Unreadable`: "chain could not be read".
- `ordo verify` exits 3 for that, the same as tampering (`crates/ordo-cli/src/operator.rs:47`).
- Undo, prune, export and the verify-before-sign checkpoint all read through the same decode (`undo.rs:283`, `prune.rs:637`, `export.rs:1495`). They stop for that space.
- One caller skips a bad row silently: the undo-horizon count in `migrate.rs:868`.

### The branch

- `origin/stream-c-function-triggers` adds `Actor::Function(String)`, rendered `function:<name>@<version>` (`command.rs:38-41`, `:80`).
- 1 producer: `crates/ordo-host/src/functions.rs:1377`.
- 0.5.1's `Actor::parse` returns `BadActor` for it. Every effect above follows.

### The other formats, and whether they carry a version

| Thing | Version marker | Unknown version |
|---|---|---|
| Command group bytes | none | n/a |
| Checkpoint signed bytes | none | n/a |
| Security stream entry | 16-byte prefix `ordo.secevent.v1` (`crates/ordo-secevent/src/chain.rs:140`) | `WrongDomain`, refused |
| Export bundle | `ordo.space-export.v1` (`export.rs:139`) | import refuses (`import.rs:264`) |
| Chain proof | `ordo.chainproof/1` | verifier refuses (`ordo-verify-proof/src/proof.rs:207`) |
| Attestation payload | `ordo.attestation/1` | refused (unverified in code, from `howto-audit.md`) |

- The security stream shares the problem. Its subject can hold an actor and it calls the same `Actor::parse` (`ordo-secevent/src/chain.rs:496`).
- The chain proof carries links (`prev`, `hash`) and signed markers. By its module doc it never decodes a group. A new actor form does not touch it.
- The export writes each group as JSON with the actor as a string (`export.rs:1523-1549`). An outside reader re-encodes to check the hash.
- **Gap found.** `group_json` emits `ownerAdministration` and nothing for trailers `0x02`, `0x03`, `0x04`. A grep of `export.rs` on `bleeding` finds no `restored_unverified`, `restore` or `backfill` field. A group with one of those would re-encode short and read as tampering outside. Confirmed and fixed in row 2.

### Federation

- No chain entry crosses between deployments. `crates/ordo-peer` does not call `decode_group` or `Actor::parse` (grep).
- Each deployment writes its own chain. 2 deployments on different Ordo versions do not read each other's log.
- What crosses is signed heads and proofs, which have their own version strings.
- Unverified: the full call graph of peer reads. This is from grep, not a trace.

### Versions in the field

- Workspace version: `0.5.1` (`Cargo.toml:70`).
- The board's summary tile reads "up 0.5.1", "Live deployment" (`docs/board-summary.json`).
- 2026-09-25 ruling: nothing had deployed, so no migration was owed (`corpus-rulings.md:9031`).
- 2026-10-19 ruling: "Live means deployed, with its data kept across upgrades" (`corpus-rulings.md:10698-10703`). This is the standing rule for live data.
- Owner, 2026-12-26: "currently there is no 'older ordo version'". Recorded with Claude's note that 0.5.1 runs on the test instance (`corpus-rulings.md:12634-12645`).
- Reading: there is 1 instance, it is the owner's test instance, and no deployment in the field is pinned to an old binary.

### Does a rollout run 2 Ordo versions against one database?

Two different things are called a version. They must be kept apart.

- **Program versions** (`ordo rollout`, pins, `$nodes.serving`). Many are served at once by design. This is not the case in question. All replicas run the same binary.
- **Ordo binary versions** (the image). A deployment is served by 1 or more replicas (`glossary.md:55-58`). A rolling image update runs old and new replicas against the same databases for a while. The docs assume this happens (`howto-operating.md:1395`, `deploying.md:73`, `plan-runtime.md:1669`).

So yes. A rolling image update is the real case where an older Ordo reads a newer log. An image rollback is the second case.

- The stated rule today: a new tag "is a forward step the whole fleet takes before the first entry using it is written", and release notes say so (`plan-opslog.md:106`, `plan-versions.md:950`).
- Nothing enforces it. `$nodes` records the program version a node serves. It has no column for the binary version (`crates/ordo-pool/src/nodes.rs:51-65`).
- Unverified: whether an old binary would refuse to load a program that declares a triggered function. If it does, that is an accidental guard for this one case.

## 2. Is there a standard to follow?

No standard defines an append-only, hash-chained, per-row command log with before and after images. Each candidate fits one edge of it.

| Standard | What it is | Fit |
|---|---|---|
| CloudEvents | An envelope for events in transit: id, source, type, time, specversion | Could wrap an exported entry or a webhook delivery. It has no canonical bytes and no chaining. Not for the stored chain |
| Certificate Transparency (RFC 6962, RFC 9162) | Merkle tree logs with inclusion and consistency proofs | A different structure. Ordo's chain is linear per tenant. The public transparency log was declined (`audit-board-coverage.md` row 12) |
| C2SP checkpoint and signed note | A text format for a signed log head | The closest match to Ordo's checkpoint. Worth a look if outside witnesses are wanted. Status needs checking |
| IETF SCITT | Transparency services with COSE receipts | Aimed at supply-chain statements. Draft status needs checking |
| COSE (RFC 9052), JOSE (RFC 7515) | Signing envelopes | Could wrap a checkpoint so stock verifiers read it. Does not define the log |
| Deterministic CBOR (RFC 8949 §4.2), JCS (RFC 8785) | Canonical encodings | Could replace the hand-written layout. A full rewrite for no gain in what is stored |
| OpenTelemetry logs | A telemetry record | Lossy and unsigned by design. Not an audit record |

What is worth borrowing is one idea that several of these share: **mark each extension as critical or not**. COSE has `crit`. X.509 has critical extensions. PNG marks chunks as safe to ignore. A reader carries what is marked safe and stops at what is marked critical.

Honest answer to the owner's "if there is a standard log protocol": there is none for this. The compatibility rule has to be Ordo's own. Spec details above come from memory and need checking before any is cited in a doc.

## 3. Design

### Two things the current code treats as one

- **Integrity**: are these the bytes that were appended? Needs only `SHA-256(prev ‖ body)`. `body` is stored whole.
- **Understanding**: what do the bytes mean? Needs a decoder that knows every form.

Today verify does the first through the second. That is the whole reason an old reader calls a lawful new entry unreadable. Separating them is most of the fix.

### What must be understood to be safe

| Act | Needs understanding? | Why |
|---|---|---|
| Verify links and hashes | No | Bytes are enough |
| Sign a checkpoint, build a chain proof | No | They cover heads |
| Append on top | No | Needs only the head hash |
| Prune to a checkpoint | Partly | Dropping verified bytes needs none. Finding the cut by age reads each group's newest `at` (`prune.rs:637`, `:692`), so it stops at a group it cannot decode |
| Show the entry to a person | Partly | An unknown actor string can be shown as written. An unknown trailer cannot be explained, only counted |
| Undo the group | Yes | Inverting a group it half understands could write wrong rows |
| Find a restore marker or a backfill record | Yes | The verifier anchors on them (`command.rs:439-442`) |
| Decide access | Never reads the log | `owner_administration` "is not an authorization input" (`command.rs:178`) |

The risk the comments name is an unattributable actor. A tolerant reader does not lose the attribution. It keeps the string, byte for byte, and shows it. What it loses is the ability to classify it. That is safe as long as an unknown form can never be mistaken for a known one, such as `system:restore`.

### Option A: keep the strict reader, add a gate

- The reader still refuses anything it does not know.
- Each database stores a chain level, a small integer. Each binary knows the highest level it reads.
- A binary below the stored level refuses to serve that database. The refusal names the level and the Ordo version to run.
- A binary writes a new form only after the level is raised. The level rises when every live node reports it can read it.
- Result: a mixed rollout is safe. An old reader says "written by a newer Ordo", not "tampered".
- Cost: after the first new-form entry, an image rollback cannot serve that tenant at all. Every new actor form or flag is a level bump.
- Size: M. About 1 session and 2 CI rounds.

### Option B: tolerant reader plus a gate for critical forms (recommended)

1. **Verify hashes the stored bytes.** `SHA-256(prev ‖ body)` straight from the column. For a group that decodes, the re-encode check stays as a second finding ("stored bytes are not canonical").
2. **An actor form the reader does not know is kept, not refused.** A new variant holds the string verbatim. It re-encodes to the same bytes, because the actor is a length-prefixed string. It is shown as written. It equals no known form.
3. **A group that does not decode for any other reason is kept as opaque bytes**, with its plain `actor` and `correlation` columns for display. Integrity is checked. Meaning is reported as "written by a newer Ordo".
4. **Acts that need understanding refuse for that group only**, with one typed error that names the cause and the fix (run a newer Ordo). Undo is the main one.
5. **Every future form is declared carry or critical.**
   - Carry: an old reader may keep and show it. New actor forms. Trailers in a reserved high range (`0x80` and up), each with a length so it can be skipped.
   - Critical: an old reader must stop. New value tags, new command kinds, anything that changes how rows are inverted.
6. **A critical form uses Option A's gate.** A carry form needs no gate.
7. **`ordo verify` reports 3 outcomes, not 2**: verified, verified with N entries from a newer Ordo, failed. The exit code for the middle one is a decision (see the end).

- Result: an old reader verifies, signs, proves, prunes, appends and lists a newer log. It refuses only what it cannot do safely. An image rollback still serves.
- Cost: the reader gains a state between "decoded" and "corrupt". Every caller of `decode_group` (about 8 sites in `ordo-exec`) must say what it does with it. Rule 11: one function decides, the callers ask it.
- The bytes do not change. No golden moves.
- Size: about 4 sessions. See the split below.

### Option C: a new versioned envelope

- New entries start with a marker and are framed as tag, length, value with a critical bit, or as deterministic CBOR.
- Old entries stay as they are. A reader tells them apart by the first 8 bytes: today they are the correlation's length, so a marker that is an impossible length is refused by 0.5.1 as `BadLength` and read by a new binary as "envelope 2".
- Result: every later field is skippable by construction.
- Cost: 2 decoders kept for good, a new canonical-form proof, new goldens, the export and every outside verifier follow. No stored entry needs it today.
- Size: L, 3 or more sessions with a review, and a research step on the encoding (1 or 2 tries).
- Not recommended now. Option B keeps the door open: reserve the impossible-prefix marker in the grammar doc so C stays possible.

### Recommendation

Option B. Reasons:

- It answers the owner's words directly: forward and backward compatible, with no rewrite of stored data.
- "Live data kept across upgrades" holds in both directions, including an image rollback.
- It keeps the audit property the comments defend. Nothing is dropped or guessed. Unknown content is preserved, counted and named.
- Option A alone leaves the format as brittle as it is and only makes the failure polite.
- Option C pays for flexibility nothing needs yet.

### How a mixed-version rollout stays safe under B

- From the release that ships B, any replica reads any carry form. No ordering rule is needed for those.
- For a critical form: new columns on `$nodes` say each node's binary version and chain level. The stored level rises only when every live node can read it. A node below the stored level fails `/health/ready` for that database and says why.
- The one rollout B cannot cover is 0.5.1 to the first release with `Actor::Function`. 0.5.1 is strict.
  - A triggered function writes only after a program that declares one is applied.
  - So: update the image on every replica, then apply the program. Say it in the release notes.
  - With 1 test instance and no other deployment, this is a note, not a mechanism.
- Stream C does not need to wait. `Actor::Function` and B should ship in the same release, so no release exists that writes the form and cannot tolerate the next one.

### Upgrade path for existing logs

- No rewrite, no migration, no re-signing.
- Every stored group is already a lawful encoding under B. Hashes, checkpoints and exported proofs are unchanged.
- The chain level starts at 0 when the row is absent.
- `$nodes` gains 2 columns by `ADD COLUMN IF NOT EXISTS`, as its last 4 did.
- The export gains a `body` hex field on an opaque group only, by presence. `ordo.space-export.v1` stays.

### The work

| # | Pull request | Size | Crates |
|---|---|---|---|
| 1 | Verify over stored bytes. The unknown-actor variant. Opaque groups. One typed "newer form" error. Fixtures "from the future" that must verify, round-trip and refuse undo | M | `ordo-commandlog`, `ordo-secevent` (both foundation or service, no layer change), `ordo-exec` |
| 2 | Each `decode_group` caller states its behaviour. `ordo verify` third outcome. Export carries opaque bodies and the 3 missing trailers | M | `ordo-exec`, `ordo-cli` |
| 3 | The chain level: stored row, `$nodes` columns, readiness refusal that names the fix, the write gate | M | `ordo-pool`, `ordo-metrics` (`node_status`), `ordo-host` |
| 4 | Grammar doc: carry and critical rule, reserved trailer range, reserved envelope marker. Update `plan-opslog.md` §0.10, `plan-versions.md` §1.12, `howto-audit.md`. A CI test that the last release's fixtures still decode | S | docs, `ordo-commandlog` tests |

**Row 1, as built.**

- `ordo-commandlog/src/stored.rs`: `read_group` (known or opaque), `verify_stored_from` (hashes the stored bytes, returns what it could not understand), `NewerForm` (the one typed error). The security stream calls the same walk with its own reader (`read_entry`, `verify_stored_stream_from`).
- `Actor::read` keeps an unknown actor form. `Actor::parse` stays strict: an existing test pins that it refuses `admin:root`.
- An opaque group's correlation and actor come from the hashed bytes, not from the plain columns, which nothing hashes.
- **Exactly these count as newer.** A known tag never changes its shape, so nothing else can be a lawful later form.
  - An actor `tag:name` whose tag this Ordo does not have. The tag is lowercase letters, digits, `-` or `_`.
  - In the command log, an unknown tag for a value, a command kind, a restore source, a backfill kind or a trailer, with everything before it read well.
  - In the security stream, the same for a scope, a subject, a subject kind, an event kind, a recorded decision or a trailer, after its domain.
- Everything else is `Unreadable`, exit 3, however good its hash: a short body, an impossible length, bad UTF-8, a decimal's other spelling, an empty actor, a known actor tag of another shape, an option byte that is not 0 or 1, a zero or repeated trailer, a body moved from the other table.
- So a new form always takes a new tag. Row 4 writes that into the grammar.
- So option C's impossible-length marker needs its own rule in `read_group` before a release relies on it. Row 4 reserves the marker.

**Row 2, as built.** What each caller does with a newer form:

| Caller | Unknown actor | Group it cannot decode |
|---|---|---|
| `ordo verify` (every mode) | Exit 4, counted | Exit 4, counted |
| Undo | Refused, `RevertError::NewerForm` | Refused, the same |
| Find a restore marker | Not a marker | Kept as unread. A checkpoint that needs it is `VerifyFailure::UnreadMarker`, exit 3 |
| Prune | By its age | Stops there. `FloorHolder::NewerForm` says so |
| Blob sweep | By its age | Uses the time of the entry before it. With none stored, refused |
| Triggered routines | Stop there, cursor kept, shown in `/health/deep` | The same |
| Migration's undo count | Counted by its fields | Counted as unread and printed |
| Export | Actor as written | `body` in hex |
| Checkpoint, attestation, chain proof | Go on. `verify` still counts what a checkpoint covers | The same |
| Security events (HTTP and console) | Subject as written | A row of kind `unread` |
| `verify --identity` | Read | Counted, and a note says a link may show as unexplained |
| Federation | Reads no log | Reads no log |

- `PoolError::NewerForm` carries the one typed error out of the store.
- One reader takes a stored row apart (`commandlog.rs`, `stored_row`). It replaced the copies in 3 files.
- The cost of stopping a routine: after an image rollback, routines in a space that holds a newer entry wait until the upgrade. Skipping would lose events.
- **Defect found and fixed.** A listener's cursor is a chain index, and the drain read by row count. After a prune removed N entries, the drain skipped up to N live ones. Chain proofs and the export's `idx` had the same slip. All 3 read by index now (`PgStore::try_rows`). A new cursor starts at the index after the last entry (`PgStore::try_end`), and a deletion compares cursors with that too. `deploying.md`, "Upgrading", says what older cursors do.
- With a key, `ordo verify` reads the entries before the checkpoint to count unread ones. A figure stored beside the checkpoint would not do: the Ordo that signed may be the newer one, which read them all. The cost is a read of the stored prefix on each such run.

### Risks

- **Forged bytes can pass as "newer".** Someone who can write the database can put a well-formed start and then a tag this Ordo does not have at an entry past the last signed checkpoint, and recompute the hashes from there. `ordo verify` then answers 4 where it answered 3 before.
  - Signed checkpoints, the witness and receivers' attestations bound it. Anything at or below one of those heads cannot be rewritten without exit 3.
  - Exit 4 is not 0, and its text says the entries are unread and not vouched for.
  - Row 3 narrows it. With a stored chain level, an entry above that level is not a lawful newer form.
  - The same person could already append a well-formed false entry past the last checkpoint, and that reads as 0. So the hole is not new, only noisier.
- **A checkpoint signs bytes, not meaning.** `ordo checkpoint` signs over entries it could not read. After that the signature says they were there, not that anyone understood them.

- Total: 3 M and 1 S. About 4 agent sessions and 5 to 7 CI rounds.
- What sets the pace: the owner's pick between A, B and C, the review of pull request 1 (it changes what "verified" means), and CI at about 12 minutes a round.
- No CDK work. Nothing in the `.ordo` language changes (rule 13).

### Open points for the owner

These are for the coordinator to put on the board as asks. None was asked here.

1. Pick A, B or C. Recommended: B.
2. When `ordo verify` passes integrity and meets entries from a newer Ordo, is that exit 0 with a warning or a distinct non-zero code? Recommended: a distinct code, so a script cannot read "not understood" as "all clear".
3. Should the security stream move in the same pull requests? Recommended: yes. It shares `Actor::parse` and the same failure.

## 4. Not verified

- Peer read call graph (grep only).
- Whether 0.5.1 refuses to load a program with a triggered function.
- The attestation payload's handling of an unknown version.
- All statements about outside standards are from memory.
- That the instance at 0.5.1 is a test instance comes from the ruling's note, not from the repo.
