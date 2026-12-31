//! The hand-written `OpSpec`s of the platform ops: `specs()` and one function per group.

use ordo_api::{
    FieldSpec, NotSyncable, OpCost, OpKind, OpSpec, ParamSpec, ParamTy, RefineTier, Syncability,
};

use super::families::Family;
use super::{CALLERS_OF, MY_TENANTS};
use crate::deployment_ops::PLATFORM_VERSION;

/// The platform ops this build serves.
///
/// A function rather than a constant so the specs are owned values the
/// registry can take, and so adding the rest of `std.space.*` is one entry
/// here rather than a change of shape.
pub fn specs() -> Vec<OpSpec> {
    vec![
        OpSpec {
            name: CALLERS_OF.to_string(),
            version_hash: PLATFORM_VERSION.to_string(),
            kind: OpKind::Read,
            params: vec![ParamSpec {
                name: "op".to_string(),
                ty: ParamTy::Text { max_len: Some(256) },
                required: true,
                bounds: None,
            }],
            output_fields: vec![
                FieldSpec::new("principal"),
                FieldSpec::new("via"),
                FieldSpec::new("detail"),
            ],
            // A live subscription would have to invalidate on membership,
            // profile and grant writes — three sources, one of which
            // (`$capabilitygrant`) is not a domain table and publishes no
            // staleness signal. DL §5's "named ⇒ subscribable" is about
            // *compiled* reads over entities; this is neither, and claiming
            // live-capability the invalidation path cannot honour would make a
            // subscriber believe a stale answer was current.
            live_capable: false,
            reads_external: false,
            sync: Syncability::NotSyncable(NotSyncable::NoAnchor),
            requires_idempotency_key: false,
            public: Default::default(),
            // No refinement surface. `$refine` is validated against
            // `output_fields`, and a condition over `principal` would be a
            // filtered enumeration — the shape every oracle in the security
            // review takes.
            refinable: RefineTier::None,
            aggregate_only: false,
            mode_label: None,
            // The honest registration for an op no planner classified. It is
            // read from the access engine's in-memory state plus one indexed
            // registry lookup keyed on `(space, op)`, which is bounded by the
            // space's membership — not by anything a caller supplies. `Sql` is
            // the class; `refine_candidate_bounded: false` is what refuses a
            // refinement outright rather than serving one on a fact nobody
            // established.
            cost: OpCost::default(),
        },
        // ── the exit ops (`definition-language.md` §8) ──
        //
        // `Write` rather than `Read` for the export, and the choice is not
        // cosmetic: `OpKind` fixes the HTTP verb, and an export produces a
        // durable artifact on the deployment's disk and a disclosure record in
        // the owner's security stream. A `GET` that does both would be a `GET`
        // with side effects, which every cache and every prefetcher in the
        // world is entitled to repeat.
        OpSpec {
            name: crate::exit_ops::EXPORT.to_string(),
            version_hash: PLATFORM_VERSION.to_string(),
            kind: OpKind::Write,
            params: vec![ParamSpec {
                // A **bool**, not a `mode: text` with two legal spellings,
                // and the difference is which layer refuses a typo. Text
                // would put an enum check inside the handler — and an
                // executor may not say `invalid_param`, which is the
                // door's word, so a typo would have reached the caller as
                // `internal`. A bool has no invalid value: `bind_params`
                // type-checks it at the door, in the door's own
                // vocabulary, before the op is reached.
                //
                // Absent (or false) is *opened*, which is `migration.md`
                // §6's disclosure and what an owner leaving the platform
                // wants. The one thing this must never do is fall back to
                // total disclosure on a value it did not understand.
                name: "ciphertext".to_string(),
                ty: ParamTy::Bool,
                required: false,
                bounds: None,
            }],
            output_fields: vec![
                FieldSpec::new("space"),
                FieldSpec::new("version"),
                FieldSpec::new("sealed"),
                FieldSpec::new("bundle"),
                FieldSpec::new("members"),
                FieldSpec::new("entities"),
                FieldSpec::new("rows"),
                FieldSpec::new("logGroups"),
            ],
            live_capable: false,
            reads_external: false,
            sync: Syncability::NotSyncable(NotSyncable::NotARead),
            requires_idempotency_key: false,
            public: Default::default(),
            refinable: RefineTier::None,
            aggregate_only: false,
            mode_label: None,
            cost: OpCost::default(),
        },
        // `std.space.import` (11-10a), and it is a `Write` for a stronger
        // reason than the export's: it writes every row in the bundle
        // through the write protocol. The verb is the honest one.
        OpSpec {
            name: crate::exit_ops::IMPORT.to_string(),
            version_hash: PLATFORM_VERSION.to_string(),
            kind: OpKind::Write,
            params: vec![
                ParamSpec {
                    // A **staged bundle's name**, never a path. The door
                    // type-checks that it is text and the handler refuses
                    // anything that is not a plain name, so `..` never
                    // reaches the filesystem: see `ExitOps::staged` for why
                    // an illegal name and an absent bundle are one refusal.
                    name: "bundle".to_string(),
                    ty: ParamTy::Text { max_len: Some(128) },
                    required: true,
                    bounds: None,
                },
                ParamSpec {
                    // The import's name, and it is **required** because it
                    // is the resume key. Two runs under one name resume
                    // each other and two names are two imports, so a
                    // default would silently decide which of those an
                    // operator meant on the one call where it matters: the
                    // retry after a crash.
                    name: "name".to_string(),
                    ty: ParamTy::Text { max_len: Some(64) },
                    required: true,
                    bounds: None,
                },
            ],
            output_fields: vec![
                FieldSpec::new("space"),
                FieldSpec::new("name"),
                FieldSpec::new("bundle"),
                FieldSpec::new("entities"),
                FieldSpec::new("rows"),
                FieldSpec::new("groups"),
                FieldSpec::new("batchesWritten"),
                FieldSpec::new("batchesSkipped"),
                FieldSpec::new("objectsAttached"),
                FieldSpec::new("objectsSkipped"),
                FieldSpec::new("peopleMapped"),
            ],
            live_capable: false,
            reads_external: false,
            sync: Syncability::NotSyncable(NotSyncable::NotARead),
            // **Not required, and the import's own name is why.** Item 44
            // put an `Idempotency-Key` on `std.space.create` because a
            // retried create with no key mints a second tenant. A retried
            // import under the same name resumes the first one: the batch
            // leases in `$replay` are keyed by the import name and
            // fingerprinted by their source ids. The parameter is the
            // idempotency key.
            //
            // **It is weaker than this comment used to claim.** It said a
            // changed bundle under a used name "refuses rather than
            // skipping". The fingerprint covers ids and not values, so a
            // bundle with the same ids and different values resumes and
            // reports success over a mixture of old and new rows
            // (`security-review-6.md` S6-006). Whether a header would have
            // been stronger is therefore open again, and is not decided
            // here.
            requires_idempotency_key: false,
            public: Default::default(),
            refinable: RefineTier::None,
            aggregate_only: false,
            mode_label: None,
            cost: OpCost::default(),
        },
        OpSpec {
            name: crate::exit_ops::DELETE.to_string(),
            version_hash: PLATFORM_VERSION.to_string(),
            kind: OpKind::Delete,
            params: vec![ParamSpec {
                // The confirmation is the space's own id typed back. A
                // `required` boolean would be supplied for free by any retry,
                // and a token the platform issued would make the platform the
                // party that decided.
                name: "confirm".to_string(),
                ty: ParamTy::Text { max_len: Some(128) },
                required: true,
                bounds: None,
            }],
            output_fields: vec![
                FieldSpec::new("space"),
                FieldSpec::new("rowsDeleted"),
                FieldSpec::new("deleted"),
                FieldSpec::new("retained"),
                FieldSpec::new("logGroups"),
                FieldSpec::new("insideUndoHorizon"),
                FieldSpec::new("sealedPayloads"),
                FieldSpec::new("strandedMirrors"),
                FieldSpec::new("objectsDeleted"),
                FieldSpec::new("objectsLeft"),
                // E7: what deleting the tenant did to the identities it made.
                FieldSpec::new("identities"),
                // What versions left behind that the erasure reached
                // (`$orphans`, plan-versions.md §2.7).
                FieldSpec::new("orphans"),
            ],
            live_capable: false,
            reads_external: false,
            sync: Syncability::NotSyncable(NotSyncable::NotARead),
            requires_idempotency_key: false,
            public: Default::default(),
            refinable: RefineTier::None,
            aggregate_only: false,
            mode_label: None,
            cost: OpCost::default(),
        },
        // -- attestation (`security-logging-design.md` section 7, layers 2 and 4) --
        //
        // `Write`, on the export's argument: it mints a per-sink secret,
        // stores a destination, and writes a `CustodyAction` into the owner's
        // security stream. A `GET` that does those things is a `GET` with
        // side effects, which every cache and every prefetcher in the world
        // is entitled to repeat -- and repeating this one rotates the secret
        // out from under a receiver who is already using it.
        OpSpec {
            name: crate::attest_ops::ATTEST_TO.to_string(),
            version_hash: PLATFORM_VERSION.to_string(),
            kind: OpKind::Write,
            params: vec![
                ParamSpec {
                    // 2048 rather than 256: a webhook URL with a signed path
                    // segment is routinely longer than a hostname, and the
                    // one thing this must not do is refuse a legitimate
                    // destination for a length nobody chose on purpose. The
                    // door measures it, so an over-long value is
                    // `bound_violation` in the door's own vocabulary.
                    //
                    // **Optional** since the owner ruling of 2026-10-05: no
                    // destination removes the one that is set. The three
                    // below are optional with it, and the op refuses a
                    // destination that comes without them.
                    name: "destination".to_string(),
                    ty: ParamTy::Text {
                        max_len: Some(2048),
                    },
                    required: false,
                    bounds: None,
                },
                ParamSpec {
                    name: "ownerKeyId".to_string(),
                    ty: ParamTy::Text { max_len: Some(128) },
                    required: false,
                    bounds: None,
                },
                ParamSpec {
                    // 64 hex characters of Ed25519 public key. Typed as text
                    // with a length the door checks; the *content* check is
                    // the signature verification, which is the only check
                    // that means anything.
                    name: "ownerKey".to_string(),
                    ty: ParamTy::Text { max_len: Some(64) },
                    required: false,
                    bounds: None,
                },
                ParamSpec {
                    // 128 hex characters of Ed25519 signature over
                    // `ordo_exec::webhook::consent_bytes`.
                    name: "signature".to_string(),
                    ty: ParamTy::Text { max_len: Some(128) },
                    required: false,
                    bounds: None,
                },
            ],
            output_fields: vec![
                FieldSpec::new("space"),
                FieldSpec::new("destination"),
                FieldSpec::new("destinationKeyId"),
                // Shown once at grant, section 7b's word.
                // `std.space.attestation` reads the destination back and
                // never this.
                FieldSpec::new("secret"),
                FieldSpec::new("watchingFrom"),
                FieldSpec::new("reachable"),
                FieldSpec::new("schema"),
                // `set`, or `removed` / `unchanged` for no destination.
                FieldSpec::new("outcome"),
            ],
            live_capable: false,
            reads_external: false,
            sync: Syncability::NotSyncable(NotSyncable::NotARead),
            requires_idempotency_key: false,
            public: Default::default(),
            refinable: RefineTier::None,
            aggregate_only: false,
            mode_label: None,
            cost: OpCost::default(),
        },
        // `std.space.attestation` and `std.space.attestationDeadLetters`
        // (owner ruling 2026-10-05): read-backs, owner-only like the
        // `attestTo` they read. `Read`: neither writes or records anything.
        OpSpec {
            name: crate::attest_ops::ATTESTATION.to_string(),
            version_hash: PLATFORM_VERSION.to_string(),
            kind: OpKind::Read,
            params: Vec::new(),
            output_fields: [
                "space",
                "destination",
                "destinationKeyId",
                "setAt",
                "watchingFrom",
                "deadLetters",
            ]
            .iter()
            .map(|f| FieldSpec::new(*f))
            .collect(),
            live_capable: false,
            reads_external: false,
            sync: Syncability::NotSyncable(NotSyncable::NoAnchor),
            requires_idempotency_key: false,
            public: Default::default(),
            refinable: RefineTier::None,
            aggregate_only: false,
            mode_label: None,
            cost: OpCost::default(),
        },
        OpSpec {
            name: crate::attest_ops::ATTESTATION_DEAD_LETTERS.to_string(),
            version_hash: PLATFORM_VERSION.to_string(),
            kind: OpKind::Read,
            params: Vec::new(),
            output_fields: ["upto", "destination", "attempts", "at", "kind"]
                .iter()
                .map(|f| FieldSpec::new(*f))
                .collect(),
            live_capable: false,
            reads_external: false,
            sync: Syncability::NotSyncable(NotSyncable::NoAnchor),
            requires_idempotency_key: false,
            public: Default::default(),
            refinable: RefineTier::None,
            aggregate_only: false,
            mode_label: None,
            cost: OpCost::default(),
        },
        // `Read`, and the export's argument runs the other way here. A chain
        // proof writes nothing, mints nothing, and records nothing -- it
        // discloses no space content, only digests and signatures, so there
        // is no disclosure whose record is owed. It is a pure function of
        // (state, from, to), which is exactly the property a cache and a
        // prefetcher are entitled to assume, so a `GET` is honest.
        OpSpec {
            name: crate::attest_ops::CHAIN_PROOF.to_string(),
            version_hash: PLATFORM_VERSION.to_string(),
            kind: OpKind::Read,
            params: vec![
                ParamSpec {
                    name: "from".to_string(),
                    ty: ParamTy::Int,
                    required: true,
                    bounds: None,
                },
                ParamSpec {
                    name: "to".to_string(),
                    ty: ParamTy::Int,
                    required: true,
                    bounds: None,
                },
            ],
            output_fields: vec![
                FieldSpec::new("space"),
                FieldSpec::new("from"),
                FieldSpec::new("to"),
                FieldSpec::new("links"),
                FieldSpec::new("anchors"),
                FieldSpec::new("head"),
                // The artifact, as a **string**. Structured JSON here would
                // be re-serialised by whatever renders the response, and a
                // verifier whose input depends on a client library's key
                // ordering is a verifier that fails for reasons nobody can
                // reproduce. The bytes built are the bytes checked.
                FieldSpec::new("proof"),
            ],
            live_capable: false,
            reads_external: false,
            sync: Syncability::NotSyncable(NotSyncable::NoAnchor),
            requires_idempotency_key: false,
            public: Default::default(),
            refinable: RefineTier::None,
            aggregate_only: false,
            mode_label: None,
            cost: OpCost::default(),
        },
        // ── BYO bucket (`definition-language.md` §2, pin 1) ──
        //
        // `Write`, not `Read`, for the exit ops' reason one step further:
        // `OpKind` fixes the HTTP verb, and this one changes storage
        // custody and writes a record to the owner's security stream. A
        // `GET` that did either would be a `GET` with side effects.
        //
        // Every parameter is a **name**, never a secret. `$credential` is
        // a label the operator installed out of band; see
        // `ordo_exec::bucket`'s module doc for why an access key here
        // would be an access key in the plaintext command log.
        OpSpec {
            name: crate::bucket_ops::ATTACH_BUCKET.to_string(),
            version_hash: PLATFORM_VERSION.to_string(),
            kind: OpKind::Write,
            params: vec![
                ParamSpec {
                    name: "endpoint".to_string(),
                    ty: ParamTy::Uri,
                    required: true,
                    bounds: None,
                },
                ParamSpec {
                    name: "region".to_string(),
                    ty: ParamTy::Text { max_len: Some(64) },
                    required: true,
                    bounds: None,
                },
                ParamSpec {
                    name: "bucket".to_string(),
                    ty: ParamTy::Text { max_len: Some(63) },
                    required: true,
                    bounds: None,
                },
                ParamSpec {
                    name: "credential".to_string(),
                    ty: ParamTy::Text { max_len: Some(128) },
                    required: true,
                    bounds: None,
                },
                // **A bool, and required.** `exit_ops`' `ciphertext`
                // makes the same choice for the same stated reason: text
                // with two legal spellings puts an enum check inside the
                // handler, and an executor may not say `invalid_param` —
                // so a typo would reach the caller as `internal`. A bool
                // has no invalid value, and `bind_params` refuses a
                // non-boolean at the door in the door's own vocabulary.
                //
                // Required with no default, because the two positions
                // answer differently to "what does deleting this space do
                // to these objects" — defaulting would be the platform
                // deciding a disclosure on the owner's behalf. `true` is
                // platform-sealed (their bucket holds ciphertext they
                // cannot read alone); `false` is their own perimeter.
                ParamSpec {
                    name: "platformSealed".to_string(),
                    ty: ParamTy::Bool,
                    required: true,
                    bounds: None,
                },
                // U1 (`docs/plan-tenant-storage.md` §2 B-C2), both optional
                // and both `NULL`/absent meaning today's behaviour, so an
                // attachment that never mentions either is indistinguishable
                // from one made before these parameters existed.
                //
                // `pathStyle`: `S3Config::new`'s derivation is right for the
                // deployment's own store and wrong for a self-hosted gateway
                // behind TLS on a real hostname, which needs path style and
                // gets virtual-host style instead — a DNS lookup for
                // `<bucket>.<host>` that does not resolve. This is the
                // tenant's only way to say which one their gateway needs.
                ParamSpec {
                    name: "pathStyle".to_string(),
                    ty: ParamTy::Bool,
                    required: false,
                    bounds: None,
                },
                // `keyPrefix`: a prefix ahead of the space segment in every
                // key this attachment's objects live under, for a tenant
                // whose own bucket holds other things besides this
                // platform's objects. Charset-checked in the handler on
                // `ordo_blob::space_prefix`'s own rule — refused rather than
                // sanitised — because no `ParamTy` expresses "usable as a
                // bucket key segment".
                ParamSpec {
                    name: "keyPrefix".to_string(),
                    ty: ParamTy::Text { max_len: Some(128) },
                    required: false,
                    bounds: None,
                },
            ],
            output_fields: vec![
                FieldSpec::new("space"),
                FieldSpec::new("bucket"),
                FieldSpec::new("endpoint"),
                FieldSpec::new("region"),
                // **Never `credential`.** It is a label the operator
                // installed, not a secret, but it is deployment-side naming
                // material a space owner has no use for — returnable to a
                // deployment administrator, never to a tenant. See
                // `docs/plan-tenant-storage.md` §10 B-X4.2.
                FieldSpec::new("custody"),
                FieldSpec::new("pathStyle"),
                FieldSpec::new("keyPrefix"),
                FieldSpec::new("outcome"),
                FieldSpec::new("disclosure"),
                FieldSpec::new("existingObjects"),
            ],
            live_capable: false,
            reads_external: false,
            sync: Syncability::NotSyncable(NotSyncable::NotARead),
            requires_idempotency_key: false,
            public: Default::default(),
            refinable: RefineTier::None,
            aggregate_only: false,
            mode_label: None,
            cost: OpCost::default(),
        },
        // `std.space.detachBucket` (owner ruling 2026-10-05): the attach run
        // back. `Write` for the attach's reason, and no parameter: the
        // space it is bound to is the only thing it acts on.
        OpSpec {
            name: crate::bucket_ops::DETACH_BUCKET.to_string(),
            version_hash: PLATFORM_VERSION.to_string(),
            kind: OpKind::Write,
            params: Vec::new(),
            output_fields: vec![
                FieldSpec::new("space"),
                FieldSpec::new("bucket"),
                FieldSpec::new("endpoint"),
                FieldSpec::new("custody"),
                FieldSpec::new("outcome"),
                FieldSpec::new("disclosure"),
            ],
            live_capable: false,
            reads_external: false,
            sync: Syncability::NotSyncable(NotSyncable::NotARead),
            requires_idempotency_key: false,
            public: Default::default(),
            refinable: RefineTier::None,
            aggregate_only: false,
            mode_label: None,
            cost: OpCost::default(),
        },
        // ── the deploy door (18l) ──
        //
        // `std.deployment.*`, and the namespace is the gate restated in
        // the name: every other op here acts on the space it is bound to,
        // and this one acts on the deployment that holds every space. See
        // `crate::apply_op`'s module doc for the three checks that stack
        // behind it, and in particular for the one neither the profile nor
        // step-up can express — the bound space must be the platform's
        // own, because the profile is deployment-wide policy installed in
        // every space and a tenant owner passes it.
        //
        // `Write`, and not arguably: it runs DDL, stores an artifact,
        // re-points the deployment and writes a `$migrations` row and a
        // security event. A `GET` that did any of those is a `GET` with
        // side effects.
        OpSpec {
            name: crate::apply_op::APPLY.to_string(),
            version_hash: PLATFORM_VERSION.to_string(),
            kind: OpKind::Write,
            params: vec![
                ParamSpec {
                    // The program **source**, not a compiled artifact.
                    // The service compiles it, through the same pipeline
                    // the load gate uses, which is what keeps "what was
                    // planned against this database" and "what a node
                    // would load" one thing. Accepting a client-compiled
                    // artifact would put the compiler on the caller's side
                    // of the trust boundary and make the deployment's
                    // schema a function of whichever `ordo` binary was
                    // nearest.
                    //
                    // A megabyte, measured at the door in the door's own
                    // vocabulary (`bound_violation`). Every `.ordo` file
                    // in this repository's corpus fits inside a few tens
                    // of kilobytes; a program past this is not a program.
                    name: "program".to_string(),
                    ty: ParamTy::Text {
                        max_len: Some(1024 * 1024),
                    },
                    required: true,
                    bounds: None,
                },
                ParamSpec {
                    // `--no-activate`, inverted. A bool for `ciphertext`'s
                    // stated reason: text with two legal spellings puts an
                    // enum check inside the handler, and an executor may
                    // not say `invalid_param`.
                    //
                    // Optional, defaulting to **activate**, because that is
                    // what `ordo apply` does without a flag. A door that
                    // defaulted the other way would make a deploy over the
                    // wire a different act from a deploy on the box, which
                    // is the one difference 17u exists to remove.
                    name: "activate".to_string(),
                    ty: ParamTy::Bool,
                    required: false,
                    bounds: None,
                },
                ParamSpec {
                    // Backend functions' code (`plan-backend-functions.md`
                    // §4.3): a JSON object from each `code "..."` path to
                    // `{"hash", "text"}`. The door hashes each text itself,
                    // refuses one that does not match the hash the caller
                    // read, and stores it by hash before the version that
                    // names it ([`crate::apply_op::CodeFiles`]). Text and
                    // not `json`, because `ORDO_JSON_MAX_BYTES` is the app's
                    // field limit and a bundle is not app data. Required
                    // only for a program that declares functions.
                    name: "code".to_string(),
                    ty: ParamTy::Text {
                        max_len: Some(crate::apply_op::MAX_DOOR_CODE as u32),
                    },
                    required: false,
                    bounds: None,
                },
                ParamSpec {
                    // `ordo apply --label`: one line of at most 80
                    // characters, which `run_with` checks and names. The
                    // bound here is only a ceiling, wide enough that the
                    // refusal a person reads is that one.
                    name: "label".to_string(),
                    ty: ParamTy::Text {
                        max_len: Some(1024),
                    },
                    required: false,
                    bounds: None,
                },
                ParamSpec {
                    // `ordo apply --branch <name>` (`plan-versions.md`
                    // §3.3): store without activating, and serve the
                    // version to the branch's own tenant alone
                    // (`crate::branches`). The name is checked there.
                    name: crate::branches::BRANCH_PARAM.to_string(),
                    ty: ParamTy::Text {
                        max_len: Some(crate::branches::MAX_BRANCH_CHARS as u32 * 4),
                    },
                    required: false,
                    bounds: None,
                },
                ParamSpec {
                    // The git commit the CLI read where the source lives,
                    // `-dirty` when the applied files had changes not in
                    // it. Asserted by the caller, as `--as` is on the
                    // direct path; checked for shape.
                    name: "gitCommit".to_string(),
                    ty: ParamTy::Text {
                        max_len: Some(crate::versions::MAX_COMMIT_CHARS as u32),
                    },
                    required: false,
                    bounds: None,
                },
            ],
            output_fields: vec![
                FieldSpec::new("version"),
                FieldSpec::new("notes"),
                FieldSpec::new("schema"),
                FieldSpec::new("stored"),
                FieldSpec::new("activation"),
            ],
            live_capable: false,
            reads_external: false,
            sync: Syncability::NotSyncable(NotSyncable::NotARead),
            requires_idempotency_key: false,
            public: Default::default(),
            refinable: RefineTier::None,
            aggregate_only: false,
            mode_label: None,
            cost: OpCost::default(),
        },
        // `std.space.create` (17aa piece 3). Named for the space it
        // creates and not for the deployment it is bound to, which is the
        // opposite convention from `std.deployment.apply` above and is
        // `bootstrap.md` §1's name, kept because that document has
        // specified this surface since before the code existed.
        //
        // `Write`, plainly: it mints custody, writes a founding member
        // row, writes a registry row and wakes every replica's door.
        // `std.space.reap` — release what a failed provision left behind
        // (`bootstrap.md` §4.5). **Deliberately not `std.space.delete`**:
        // that one is the owner's and destroys a live space through
        // crypto-erasure with a confirmation window. This one is the
        // deployment operator's and refuses anything `active`, because a
        // failed provision has no owner to ask and "clean up a mess" must
        // never be the same button as "destroy a customer's world".
        OpSpec {
            name: crate::reap_op::REAP.to_string(),
            version_hash: PLATFORM_VERSION.to_string(),
            kind: OpKind::Write,
            params: vec![ParamSpec {
                // The tenant's minted id. Named rather than bound as
                // `$space`, because the op is bound to the **deployment's**
                // space: it is the deployment acting on one of its tenants.
                name: "tenant".to_string(),
                ty: ParamTy::Text { max_len: Some(128) },
                required: true,
                bounds: None,
            }],
            output_fields: vec![
                FieldSpec::new("space"),
                FieldSpec::new("outcome"),
                FieldSpec::new("released"),
            ],
            live_capable: false,
            reads_external: false,
            sync: Syncability::NotSyncable(NotSyncable::NotARead),
            requires_idempotency_key: false,
            public: Default::default(),
            refinable: RefineTier::None,
            aggregate_only: false,
            mode_label: None,
            cost: OpCost::default(),
        },
        OpSpec {
            name: crate::tenant_ops::CREATE.to_string(),
            version_hash: PLATFORM_VERSION.to_string(),
            kind: OpKind::Write,
            params: vec![
                ParamSpec {
                    // The human reference, and **not** an identity. There
                    // is no uniqueness rule on it and there will not be
                    // one: two tenants may be called the same thing, and
                    // the id is what tells them apart.
                    name: "name".to_string(),
                    ty: ParamTy::Text {
                        max_len: Some(crate::tenant_ops::MAX_NAME_LEN),
                    },
                    required: true,
                    bounds: None,
                },
                ParamSpec {
                    // The principal who will hold the space. Required and
                    // not defaulted to the caller: a deployment owner
                    // minting a tenant for a customer is the ordinary
                    // case, and a default that made the operator the owner
                    // of every tenant would be a default nobody notices
                    // until they try to hand one over.
                    name: "owner".to_string(),
                    ty: ParamTy::Text { max_len: Some(256) },
                    required: true,
                    bounds: None,
                },
                // ── Which cluster the tenant's database goes in ─────────
                //
                // **Not whether it gets one.** Ruled 2026-09-25: every
                // tenant has a database and its name is minted from the
                // space id, so there is no `$db` and never was a choice
                // about it. These five name a **cluster**, and `$dbHost` is
                // what decides: absent, the deployment's default tenant
                // cluster, which itself defaults to the deployment's own
                // server; present, a cluster this deployment was not
                // configured with, which has to be described in full.
                //
                // `TenantOps::target_for` refuses a half-stated address
                // rather than completing it from this deployment's own
                // connection, because a caller who named a user and forgot
                // the host asked for somewhere else.
                //
                // **The system chooses, not the caller's customer.** Ruled
                // 2026-09-13 (`db-attach-gate`): at provisioning there is
                // no owner yet to consent and no space without a place to
                // store it, so this is a parameter of creation rather than
                // an owner-consented attach op. Changing it afterwards is a
                // two-party act and is 18e.
                //
                // Every parameter is a **name**, never a secret.
                // `$dbCredential` is a label the operator installed out of
                // band, for `ordo_exec::spacedb`'s stated reason: the
                // command log is plaintext by design and a password here
                // would be a password in it.
                ParamSpec {
                    name: "dbHost".to_string(),
                    ty: ParamTy::Text { max_len: Some(255) },
                    required: false,
                    bounds: None,
                },
                ParamSpec {
                    name: "dbPort".to_string(),
                    ty: ParamTy::Int,
                    required: false,
                    bounds: None,
                },
                ParamSpec {
                    name: "dbUser".to_string(),
                    ty: ParamTy::Text { max_len: Some(63) },
                    required: false,
                    bounds: None,
                },
                ParamSpec {
                    name: "dbCredential".to_string(),
                    ty: ParamTy::Text { max_len: Some(128) },
                    required: false,
                    bounds: None,
                },
                // **A bool, for `platformSealed`'s reason.** Custody as
                // text would put an enum check inside the executor, and an
                // executor may not say `invalid_param` (§4.1) — so a typo
                // would reach the caller as a 500. A bool has no invalid
                // value. Optional only because `$db` is; given `$db` it is
                // required, because the two positions disclose different
                // things about what deleting the space does and defaulting
                // would be the platform choosing that for the owner.
                ParamSpec {
                    name: "dbOwnPerimeter".to_string(),
                    ty: ParamTy::Bool,
                    required: false,
                    bounds: None,
                },
                // **`dryRun`** (`bootstrap.md` §2 item 45). Runs phase 0 —
                // every decidable check, including a dial of the target
                // cluster — and returns the resolved plan without
                // reserving an id or touching a resource. *"This is the
                // surface agents and operators should call first."*
                //
                // A bool for `$dbOwnPerimeter`'s reason: an executor may
                // not raise `invalid_param` (api-engine-design §4.1), so
                // a parameter whose wrong values are the executor's
                // problem is a parameter whose typos arrive as 500s. A
                // bool has no wrong value.
                //
                // Optional and false by default, which is the only safe
                // direction: a caller who forgets it gets the create they
                // asked for, where a caller who forgets a default-true
                // would get silence and no tenant.
                ParamSpec {
                    name: "dryRun".to_string(),
                    ty: ParamTy::Bool,
                    required: false,
                    bounds: None,
                },
            ],
            output_fields: vec![
                FieldSpec::new("space"),
                FieldSpec::new("name"),
                FieldSpec::new("owner"),
                FieldSpec::new("reachable"),
                // Only on the `dryRun` answer, and null otherwise: a plan
                // rendered beside a tenant that was actually created would
                // read as a description of what is standing rather than of
                // what was intended.
                FieldSpec::new("plan"),
            ],
            live_capable: false,
            reads_external: false,
            sync: Syncability::NotSyncable(NotSyncable::NotARead),
            // **The one op where the header is required** (`bootstrap.md`
            // §2 item 44). Every other write can be retried at worst into a
            // duplicate row, which the row's key, a `rev` CAS or a
            // `converge` mode bounds. This one mints a KMS key and creates
            // a database *before* it activates the registry row, so a retry
            // after a network failure makes a **second tenant** — a second
            // database, a second master key — and answers with the second
            // one's id. The caller never learns the first exists, both rows
            // are `active` and correct, and nothing reconciles them: the
            // orphan is visible only to somebody reading the cluster.
            requires_idempotency_key: true,
            public: Default::default(),
            refinable: RefineTier::None,
            aggregate_only: false,
            mode_label: None,
            cost: OpCost::default(),
        },
    ]
    .into_iter()
    .chain(member_specs())
    .chain(person_specs())
    .chain(crate::pause::specs())
    .chain(crate::tenant_providers::specs())
    .chain(crate::consent::specs())
    .chain(crate::profile_ops::specs())
    .chain(crate::deploy_ops::specs())
    .chain(crate::peer_ops::specs())
    .chain(crate::clones::specs())
    .chain(crate::branches::specs())
    .chain(crate::rehearsals::specs())
    .chain(crate::window_ops::specs())
    .chain(crate::tenant_builds::specs())
    .chain(crate::revoked_moves::specs())
    .chain(crate::people_ops::specs())
    .chain(Family::ALL.into_iter().flat_map(of_family))
    .collect()
}

/// The specs of one declared family ([`super::families`]).
pub(super) fn of_family(family: Family) -> Vec<OpSpec> {
    match family {
        Family::Admission => admission_specs(),
        Family::Origins => origins_specs(),
        Family::Grantees => grantee_specs(),
        Family::Credentials => credential_specs(),
        Family::Identity => identity_specs(),
        Family::Shares => share_specs(),
        Family::Invites => invite_specs(),
        Family::SelfServe => self_serve_specs(),
        Family::Guest => guest_specs(),
        Family::SessionPolicy => session_policy_specs(),
        Family::GuessLimits => crate::guess_limits::specs(),
        Family::Touches => crate::tenant_touches::specs(),
        Family::EmailPolicy => email_policy_specs(),
        Family::ShareLinks => crate::share_links::specs(),
        Family::ObservedCost => crate::observed_cost::specs(),
        Family::GrantKeys => crate::grant_keys::specs(),
        Family::Secrets => crate::secrets::specs(),
        Family::FnRuns => crate::fn_runs::specs(),
        Family::CommandLog => crate::command_log_ops::specs(),
        Family::TenantList => crate::fleet::specs(),
        Family::Settings => crate::settings::specs(),
        Family::Quotas => crate::quotas::specs(),
        Family::SecurityRecord => crate::security_record::specs(),
    }
}

/// `std.deployment.setSelfServe` (`plan-provisioning-on-signup.md` P2). Every
/// parameter is optional text: a mode word, and two limits that are a number
/// or `unlimited`.
fn self_serve_specs() -> Vec<OpSpec> {
    let text = |name: &str, max: u32| ParamSpec {
        name: name.to_string(),
        ty: ParamTy::Text { max_len: Some(max) },
        required: false,
        bounds: None,
    };
    vec![OpSpec {
        name: crate::self_serve::SET_SELF_SERVE.to_string(),
        version_hash: PLATFORM_VERSION.to_string(),
        kind: OpKind::Write,
        params: vec![text("mode", 16), text("signupsPerHour", 16)],
        output_fields: ["mode", "signupsPerHour"]
            .iter()
            .map(|f| FieldSpec::new(*f))
            .collect(),
        live_capable: false,
        reads_external: false,
        sync: Syncability::NotSyncable(NotSyncable::NotARead),
        requires_idempotency_key: false,
        public: Default::default(),
        refinable: RefineTier::None,
        aggregate_only: false,
        mode_label: None,
        cost: OpCost::default(),
    }]
}

/// `std.deployment.setEmailPolicy` ([`crate::contact_email`]): one optional
/// text parameter, `required`: `off`, `all`, a comma list of ops, or
/// `default`, and `changeTouch`: `on`, `off` or `default`. Without either the
/// op reads what is in force.
fn email_policy_specs() -> Vec<OpSpec> {
    vec![OpSpec {
        name: crate::contact_email::SET_POLICY.to_string(),
        version_hash: PLATFORM_VERSION.to_string(),
        kind: OpKind::Write,
        params: vec![
            ParamSpec {
                name: "required".to_string(),
                ty: ParamTy::Text {
                    max_len: Some(4096),
                },
                required: false,
                bounds: None,
            },
            ParamSpec {
                name: "changeTouch".to_string(),
                ty: ParamTy::Text { max_len: Some(16) },
                required: false,
                bounds: None,
            },
        ],
        output_fields: crate::contact_email::FIELDS
            .iter()
            .map(|f| FieldSpec::new(*f))
            .collect(),
        live_capable: false,
        reads_external: false,
        sync: Syncability::NotSyncable(NotSyncable::NotARead),
        requires_idempotency_key: false,
        public: Default::default(),
        refinable: RefineTier::None,
        aggregate_only: false,
        mode_label: None,
        cost: OpCost::default(),
    }]
}

/// `std.deployment.setGuest` (`plan-auth-federated.md` §7A): one optional
/// text parameter, `on` or `off`.
fn guest_specs() -> Vec<OpSpec> {
    vec![OpSpec {
        name: crate::auth::guest::SET_GUEST.to_string(),
        version_hash: PLATFORM_VERSION.to_string(),
        kind: OpKind::Write,
        params: vec![ParamSpec {
            name: "mode".to_string(),
            ty: ParamTy::Text { max_len: Some(8) },
            required: false,
            bounds: None,
        }],
        output_fields: vec![FieldSpec::new("mode")],
        live_capable: false,
        reads_external: false,
        sync: Syncability::NotSyncable(NotSyncable::NotARead),
        requires_idempotency_key: false,
        public: Default::default(),
        refinable: RefineTier::None,
        aggregate_only: false,
        mode_label: None,
        cost: OpCost::default(),
    }]
}

/// The session policy ops ([`crate::session_policy`]): the app developer's
/// layer, a tenant's own values and their read. Every parameter is optional
/// text: a number of seconds, `on` or `off`, a `min-max` range, or
/// `default` to clear that layer's value.
fn session_policy_specs() -> Vec<OpSpec> {
    use crate::session_policy::{APP_FIELDS, READ_TENANT, SET_APP, SET_TENANT, TENANT_FIELDS};
    let text = |name: &str| ParamSpec {
        name: name.to_string(),
        ty: ParamTy::Text { max_len: Some(32) },
        required: false,
        bounds: None,
    };
    let values = || {
        vec![
            text("tokenSecs"),
            text("maxSecs"),
            text("remember"),
            text("rememberSecs"),
            text("rememberMaxSecs"),
        ]
    };
    let spec = |name: &str, kind: OpKind, params: Vec<ParamSpec>, fields: &[&str]| OpSpec {
        name: name.to_string(),
        version_hash: PLATFORM_VERSION.to_string(),
        kind,
        params,
        output_fields: fields.iter().map(|f| FieldSpec::new(*f)).collect(),
        live_capable: false,
        reads_external: false,
        sync: Syncability::NotSyncable(NotSyncable::NotARead),
        requires_idempotency_key: false,
        public: Default::default(),
        refinable: RefineTier::None,
        aggregate_only: false,
        mode_label: None,
        cost: OpCost::default(),
    };
    let mut app = values();
    app.extend([
        text("tokenSecsRange"),
        text("maxSecsRange"),
        text("rememberSecsRange"),
        text("rememberMaxSecsRange"),
    ]);
    vec![
        spec(SET_APP, OpKind::Write, app, &APP_FIELDS),
        spec(SET_TENANT, OpKind::Write, values(), &TENANT_FIELDS),
        OpSpec {
            sync: Syncability::NotSyncable(NotSyncable::NotARead),
            ..spec(READ_TENANT, OpKind::Read, Vec::new(), &TENANT_FIELDS)
        },
    ]
}

/// `std.space.invite`, `std.space.invitations` and
/// `std.space.revokeInvitation` (24e).
fn invite_specs() -> Vec<OpSpec> {
    use crate::invite_ops::{INVITATIONS, INVITE, REVOKE_INVITATION};
    let param = |name: &str, ty: ParamTy, required: bool| ParamSpec {
        name: name.to_string(),
        ty,
        required,
        bounds: None,
    };
    let text = |name: &str, max: u32, required: bool| {
        param(name, ParamTy::Text { max_len: Some(max) }, required)
    };
    let spec = |name: &str, kind: OpKind, params: Vec<ParamSpec>, out: &[&str]| OpSpec {
        name: name.to_string(),
        version_hash: PLATFORM_VERSION.to_string(),
        sync: if kind == OpKind::Read {
            Syncability::NotSyncable(NotSyncable::NoAnchor)
        } else {
            Syncability::NotSyncable(NotSyncable::NotARead)
        },
        kind,
        params,
        output_fields: out.iter().map(|f| FieldSpec::new(*f)).collect(),
        live_capable: false,
        reads_external: false,
        requires_idempotency_key: false,
        public: Default::default(),
        refinable: RefineTier::None,
        aggregate_only: false,
        mode_label: None,
        cost: OpCost::default(),
    };
    vec![
        spec(
            INVITE,
            OpKind::Write,
            vec![
                text("role", 32, false),
                param("expires", ParamTy::Duration, false),
                text("to", 256, false),
                text("label", 256, false),
            ],
            &["ticket", "expiresAt", "role", "outcome"],
        ),
        spec(
            INVITATIONS,
            OpKind::Read,
            Vec::new(),
            &[
                "id",
                "role",
                "for",
                "label",
                "issuedBy",
                "issuedAt",
                "expiresAt",
                "status",
                "declinedAt",
            ],
        ),
        spec(
            REVOKE_INVITATION,
            OpKind::Write,
            vec![text("id", 64, true)],
            &["id", "outcome"],
        ),
    ]
}

/// `std.space.share` (`plan-sharing.md` G2). Text parameters carry the op
/// list (comma-separated names) and the rows (a JSON array), because a
/// platform op's parameters are scalars.
fn share_specs() -> Vec<OpSpec> {
    let param = |name: &str, ty: ParamTy, required: bool| ParamSpec {
        name: name.to_string(),
        ty,
        required,
        bounds: None,
    };
    let text = |name: &str, max: u32, required: bool| {
        param(name, ParamTy::Text { max_len: Some(max) }, required)
    };
    let revoke = OpSpec {
        name: crate::share_ops::REVOKE_SHARE.to_string(),
        version_hash: PLATFORM_VERSION.to_string(),
        kind: OpKind::Write,
        params: vec![text("seat", 256, true)],
        output_fields: [
            "seat",
            "principal",
            "grants",
            "aclRows",
            "suspended",
            "outcome",
            "door",
        ]
        .iter()
        .map(|f| FieldSpec::new(*f))
        .collect(),
        live_capable: false,
        reads_external: false,
        sync: Syncability::NotSyncable(NotSyncable::NotARead),
        requires_idempotency_key: false,
        public: Default::default(),
        refinable: RefineTier::None,
        aggregate_only: false,
        mode_label: None,
        cost: OpCost::default(),
    };
    vec![OpSpec {
        name: crate::share_ops::SHARE.to_string(),
        version_hash: PLATFORM_VERSION.to_string(),
        kind: OpKind::Write,
        params: vec![
            text("ops", 4096, true),
            text("rows", 16384, true),
            param("expires", ParamTy::Duration, true),
            text("to", 256, false),
            text("label", 256, false),
        ],
        output_fields: ["ticket", "expiresAt", "windowEndsAt", "ops", "outcome"]
            .iter()
            .map(|f| FieldSpec::new(*f))
            .collect(),
        live_capable: false,
        reads_external: false,
        sync: Syncability::NotSyncable(NotSyncable::NotARead),
        requires_idempotency_key: false,
        public: Default::default(),
        refinable: RefineTier::None,
        aggregate_only: false,
        mode_label: None,
        cost: OpCost::default(),
    }]
    .into_iter()
    .chain([revoke])
    .chain([OpSpec {
        // `std.space.shares` (owner ruling 2026-10-05). `Read`; the
        // manager's and the owner's, as `revokeShare`, `links` and
        // `invitations` are.
        name: crate::share_ops::SHARES.to_string(),
        version_hash: PLATFORM_VERSION.to_string(),
        kind: OpKind::Read,
        params: Vec::new(),
        output_fields: [
            "seat",
            "displayName",
            "guest",
            "ops",
            "grantedAt",
            "expiresAt",
        ]
        .iter()
        .map(|f| FieldSpec::new(*f))
        .collect(),
        live_capable: false,
        reads_external: false,
        sync: Syncability::NotSyncable(NotSyncable::NoAnchor),
        requires_idempotency_key: false,
        public: Default::default(),
        refinable: RefineTier::None,
        aggregate_only: false,
        mode_label: None,
        cost: OpCost::default(),
    }])
    .collect()
}

/// `std.identity.recover`, `std.identity.recoveryTicket`,
/// `std.identity.cancelRecovery` and `std.space.succeedOwner` (recovery R5).
fn identity_specs() -> Vec<OpSpec> {
    use crate::identity_ops::{
        APPROVE_MEMBER_RECOVERY, APPROVE_RECOVERY, CANCEL_RECOVERY, CLOSE_CONTEST, OBJECT_TO_CASE,
        OPEN_CASES, RECOVER, RECOVERY_TICKET, RECOVER_MEMBER, RESOLVE_OBJECTION,
        SET_RECOVERY_POLICY, SUCCEED_OWNER,
    };
    let optional = |name: &str, ty: ParamTy| ParamSpec {
        name: name.to_string(),
        ty,
        required: false,
        bounds: None,
    };
    let text = |name: &str, max: u32, required: bool| ParamSpec {
        name: name.to_string(),
        ty: ParamTy::Text { max_len: Some(max) },
        required,
        bounds: None,
    };
    let spec = |name: &str, params: Vec<ParamSpec>, out: &[&str]| OpSpec {
        name: name.to_string(),
        version_hash: PLATFORM_VERSION.to_string(),
        kind: OpKind::Write,
        params,
        output_fields: out.iter().map(|f| FieldSpec::new(*f)).collect(),
        live_capable: false,
        reads_external: false,
        sync: Syncability::NotSyncable(NotSyncable::NotARead),
        requires_idempotency_key: false,
        public: Default::default(),
        refinable: RefineTier::None,
        aggregate_only: false,
        mode_label: None,
        cost: OpCost::default(),
    };
    vec![
        spec(
            RECOVER,
            vec![
                text("principal", 256, true),
                text("evidence", 64, true),
                text("reference", 128, false),
            ],
            &[
                "case",
                "principal",
                "state",
                "maturesAt",
                "approvalsRequired",
                "ticket",
                "ticketExpiresAt",
                "outcome",
            ],
        ),
        spec(
            APPROVE_RECOVERY,
            vec![text("case", 256, true)],
            &["case", "approvals", "approvalsRequired", "outcome"],
        ),
        spec(
            APPROVE_MEMBER_RECOVERY,
            vec![text("member", 256, true), text("case", 256, true)],
            &[
                "case",
                "member",
                "approvals",
                "approvalsRequired",
                "outcome",
            ],
        ),
        spec(
            RECOVERY_TICKET,
            vec![text("case", 256, true)],
            &["case", "ticket", "ticketExpiresAt", "outcome"],
        ),
        spec(
            CANCEL_RECOVERY,
            vec![text("case", 256, true), text("reason", 64, false)],
            &["case", "outcome"],
        ),
        spec(
            RECOVER_MEMBER,
            vec![text("member", 256, true), text("case", 256, false)],
            &[
                "case",
                "member",
                "principal",
                "state",
                "maturesAt",
                "approvalsRequired",
                "ticket",
                "ticketExpiresAt",
                "outcome",
            ],
        ),
        spec(
            SET_RECOVERY_POLICY,
            vec![
                optional("hold", ParamTy::Bool),
                optional("delaySecs", ParamTy::Int),
                optional("approvals", ParamTy::Int),
                optional("pathEnabled", ParamTy::Bool),
                optional("codesEnabled", ParamTy::Bool),
                optional("managersMayRecover", ParamTy::Bool),
            ],
            &[
                "space",
                "hold",
                "delaySecs",
                "approvals",
                "pathEnabled",
                "codesEnabled",
                "managersMayRecover",
                "outcome",
            ],
        ),
        spec(
            SUCCEED_OWNER,
            vec![
                text("tenant", 256, true),
                text("principal", 256, false),
                text("evidence", 64, false),
                text("reference", 128, false),
                text("case", 256, false),
                optional("departed", ParamTy::Json),
                optional("endGrants", ParamTy::Bool),
            ],
            &[
                "case",
                "tenant",
                "principal",
                "member",
                "from",
                "role",
                "maturesAt",
                "departed",
                "endsGrants",
                "grantsEnded",
                "delegationsEnded",
                "notEnded",
                "outcome",
                "door",
            ],
        ),
        spec(
            OBJECT_TO_CASE,
            vec![text("case", 256, true)],
            &["case", "tenant", "path", "state", "outcome"],
        ),
        spec(
            RESOLVE_OBJECTION,
            vec![
                text("case", 256, true),
                text("decision", 16, true),
                text("reason", 64, true),
            ],
            &[
                "case",
                "decision",
                "reason",
                "objections",
                "state",
                "outcome",
            ],
        ),
        spec(
            CLOSE_CONTEST,
            vec![text("case", 256, true), text("reason", 64, true)],
            &["case", "principal", "reason", "retired", "state", "outcome"],
        ),
        OpSpec {
            kind: OpKind::Read,
            sync: Syncability::NotSyncable(NotSyncable::NoAnchor),
            ..spec(
                OPEN_CASES,
                vec![text("tenant", 256, false)],
                &[
                    "case",
                    "path",
                    "tenant",
                    "principal",
                    "evidence",
                    "reference",
                    "openedAt",
                    "maturesAt",
                    "state",
                    "mature",
                    "paused",
                    "approvals",
                    "approvalsRequired",
                    "departed",
                    "objections",
                ],
            )
        },
    ]
}

/// `std.person.tenants`: one read, no parameter.
fn person_specs() -> Vec<OpSpec> {
    vec![OpSpec {
        name: MY_TENANTS.to_string(),
        version_hash: PLATFORM_VERSION.to_string(),
        kind: OpKind::Read,
        params: Vec::new(),
        output_fields: vec![
            FieldSpec::new("space"),
            FieldSpec::new("name"),
            FieldSpec::new("role"),
            FieldSpec::new("status"),
        ],
        live_capable: false,
        reads_external: false,
        sync: Syncability::NotSyncable(NotSyncable::NoAnchor),
        requires_idempotency_key: false,
        public: Default::default(),
        refinable: RefineTier::None,
        aggregate_only: false,
        mode_label: None,
        cost: OpCost::default(),
    }]
}

/// `std.space.createPerson`, `std.space.resetCredential` and
/// `std.space.setTemporaryPassword` (E6).
fn credential_specs() -> Vec<OpSpec> {
    use crate::credential_ops::{CREATE_PERSON, RESET_CREDENTIAL, SET_TEMPORARY_PASSWORD};
    let text = |name: &str, max: u32, required: bool| ParamSpec {
        name: name.to_string(),
        ty: ParamTy::Text { max_len: Some(max) },
        required,
        bounds: None,
    };
    let spec = |name: &str, params: Vec<ParamSpec>, out: &[&str]| OpSpec {
        name: name.to_string(),
        version_hash: PLATFORM_VERSION.to_string(),
        kind: OpKind::Write,
        params,
        output_fields: out.iter().map(|f| FieldSpec::new(*f)).collect(),
        live_capable: false,
        reads_external: false,
        sync: Syncability::NotSyncable(NotSyncable::NotARead),
        requires_idempotency_key: false,
        public: Default::default(),
        refinable: RefineTier::None,
        aggregate_only: false,
        mode_label: None,
        cost: OpCost::default(),
    };
    vec![
        spec(
            CREATE_PERSON,
            vec![
                text("display", 256, true),
                text("role", 32, false),
                text("purpose", 16, false),
            ],
            &[
                "principal",
                "member",
                "role",
                "ticket",
                "expiresAt",
                "outcome",
                "door",
            ],
        ),
        spec(
            RESET_CREDENTIAL,
            vec![text("member", 256, true)],
            &["principal", "member", "ticket", "expiresAt", "outcome"],
        ),
        spec(
            SET_TEMPORARY_PASSWORD,
            vec![
                text("member", 256, true),
                text("identifier", 256, true),
                text("password", 1024, true),
            ],
            &["principal", "member", "outcome"],
        ),
    ]
}

/// `std.space.setAdmission` and `std.space.admission` (E4, E5). The claim
/// code op was removed (owner, 2026-10-30).
fn admission_specs() -> Vec<OpSpec> {
    use crate::admission::{ADMISSION, SET_ADMISSION};
    let param = |name: &str, ty: ParamTy| ParamSpec {
        name: name.to_string(),
        ty,
        required: false,
        bounds: None,
    };
    let base = |name: &str, kind: OpKind, params: Vec<ParamSpec>| OpSpec {
        name: name.to_string(),
        version_hash: PLATFORM_VERSION.to_string(),
        kind,
        params,
        output_fields: vec![
            FieldSpec::new("open"),
            FieldSpec::new("role"),
            FieldSpec::new("providers"),
            FieldSpec::new("firstComer"),
            FieldSpec::new("secondFactor"),
            FieldSpec::new("presenceFrom"),
            FieldSpec::new("ceiling"),
        ],
        live_capable: false,
        reads_external: false,
        sync: Syncability::NotSyncable(match kind {
            OpKind::Read => NotSyncable::NoAnchor,
            _ => NotSyncable::NotARead,
        }),
        requires_idempotency_key: false,
        public: Default::default(),
        refinable: RefineTier::None,
        aggregate_only: false,
        mode_label: None,
        cost: OpCost::default(),
    };
    vec![
        base(
            SET_ADMISSION,
            OpKind::Write,
            vec![
                param("open", ParamTy::Bool),
                param("role", ParamTy::Text { max_len: Some(32) }),
                param(
                    "providers",
                    ParamTy::Text {
                        max_len: Some(2048),
                    },
                ),
                param("firstComer", ParamTy::Bool),
                param("secondFactor", ParamTy::Text { max_len: Some(32) }),
                param(
                    "presenceFrom",
                    ParamTy::Text {
                        max_len: Some(1024),
                    },
                ),
            ],
        ),
        base(ADMISSION, OpKind::Read, Vec::new()),
    ]
}

/// `std.space.setOrigins` and `std.space.origins`
/// (`crate::tenant_origins`). The admission ops' shape, renamed.
fn origins_specs() -> Vec<OpSpec> {
    use crate::tenant_origins::{ORIGINS, SET_ORIGINS};
    admission_specs()
        .into_iter()
        .take(2)
        .zip([SET_ORIGINS, ORIGINS])
        .map(|(mut spec, name)| {
            spec.name = name.to_string();
            spec.output_fields = vec![FieldSpec::new("origins"), FieldSpec::new("max")];
            spec.params = if name == SET_ORIGINS {
                vec![ParamSpec {
                    name: "origins".to_string(),
                    ty: ParamTy::Text {
                        max_len: Some(8192),
                    },
                    required: true,
                    bounds: None,
                }]
            } else {
                Vec::new()
            };
            spec
        })
        .collect()
}

/// `std.space.setGrantee` and `std.space.grantees`
/// (`crate::space_grantees`, `plan-federation-service-spaces.md` I2). The
/// admission ops' shape, renamed.
fn grantee_specs() -> Vec<OpSpec> {
    use crate::space_grantees::{GRANTEES, SET_GRANTEE};
    let param = |name: &str, ty: ParamTy| ParamSpec {
        name: name.to_string(),
        ty,
        required: true,
        bounds: None,
    };
    let fields = |names: &[&str]| names.iter().map(|n| FieldSpec::new(*n)).collect();
    admission_specs()
        .into_iter()
        .take(2)
        .zip([SET_GRANTEE, GRANTEES])
        .map(|(mut spec, name)| {
            spec.name = name.to_string();
            if name == SET_GRANTEE {
                spec.params = vec![
                    param("grantee", ParamTy::Text { max_len: Some(63) }),
                    param(
                        "from",
                        ParamTy::Text {
                            max_len: Some(ordo_identity::principal::MAX_SPACE_LEN as u32),
                        },
                    ),
                    param("on", ParamTy::Bool),
                ];
                spec.output_fields = fields(&["grantee", "from", "on", "by", "at", "outcome"]);
            } else {
                spec.params = Vec::new();
                spec.output_fields = fields(&["grantee", "from", "on", "by", "at"]);
            }
            spec
        })
        .collect()
}

/// The membership commands' specs (`plan-enrolment.md` E3). Their own
/// function so the five share one shape and a sixth is one line.
fn member_specs() -> Vec<OpSpec> {
    use crate::member_ops::{ADMIT, REINSTATE, REMOVE, SET_ROLE, SUSPEND};
    let text = |name: &str, max: u32, required: bool| ParamSpec {
        name: name.to_string(),
        ty: ParamTy::Text { max_len: Some(max) },
        required,
        bounds: None,
    };
    let spec = |name: &str, params: Vec<ParamSpec>| OpSpec {
        name: name.to_string(),
        version_hash: PLATFORM_VERSION.to_string(),
        kind: OpKind::Write,
        params,
        output_fields: vec![
            FieldSpec::new("member"),
            FieldSpec::new("principal"),
            FieldSpec::new("role"),
            FieldSpec::new("status"),
            FieldSpec::new("outcome"),
            FieldSpec::new("door"),
        ],
        live_capable: false,
        reads_external: false,
        sync: Syncability::NotSyncable(NotSyncable::NotARead),
        requires_idempotency_key: false,
        public: Default::default(),
        refinable: RefineTier::None,
        aggregate_only: false,
        mode_label: None,
        cost: OpCost::default(),
    };
    vec![
        spec(
            ADMIT,
            vec![
                text("principal", 256, true),
                text("role", 32, true),
                text("display", 256, false),
            ],
        ),
        spec(
            SET_ROLE,
            vec![text("member", 256, true), text("role", 32, true)],
        ),
        spec(SUSPEND, vec![text("member", 256, true)]),
        spec(REINSTATE, vec![text("member", 256, true)]),
        spec(REMOVE, vec![text("member", 256, true)]),
        // 27aq. No parameter: the seat is the caller's own, so nobody can
        // name another person's seat to leave.
        OpSpec {
            output_fields: ["member", "status", "rule", "effects", "door"]
                .iter()
                .map(|f| FieldSpec::new(*f))
                .collect(),
            ..spec(crate::release_ops::LEAVE, Vec::new())
        },
    ]
}

#[cfg(test)]
mod snapshot_tests {
    use sha2::{Digest, Sha256};

    /// The whole served list, in order: one line per op with its name, kind,
    /// parameter names and a hash of every field of the spec. A changed line
    /// is a changed platform surface; copy the printed list into the fixture
    /// when the change is meant.
    #[test]
    fn specs_match_the_snapshot() {
        let got: String = super::specs()
            .iter()
            .map(|s| {
                let params: Vec<&str> = s.params.iter().map(|p| p.name.as_str()).collect();
                let hash: String = Sha256::digest(format!("{s:?}").as_bytes())
                    .iter()
                    .take(8)
                    .map(|b| format!("{b:02x}"))
                    .collect();
                format!("{} {:?} ({}) {hash}\n", s.name, s.kind, params.join(","))
            })
            .collect();
        assert!(
            got == include_str!("specs.snapshot"),
            "specs() changed; it is now:\n{got}"
        );
    }
}
