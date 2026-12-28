//! `ordo verify`.

use super::checkpoint_keys::{security_verifiers, verifier};
use super::connect::{connect, pool_config};
use super::flags::Flags;
use super::outcome::Outcome;
use super::restore::hex32;
use ordo_commandlog::{CheckpointVerifier, RestoreSource, SpaceId, UnknownForm, Unread};
use ordo_exec::undo::{Anchor, Db};
use ordo_exec::witness::Witness;
use ordo_exec::{undo, Pool};

/// What one part of `ordo verify` found, in rising order: the run's answer
/// is the highest of its parts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Finding {
    Verified,
    /// Intact, with entries a newer Ordo wrote that this one did not read.
    Unread,
    Failed,
}

impl Finding {
    fn of(failed: bool) -> Finding {
        if failed {
            Finding::Failed
        } else {
            Finding::Verified
        }
    }

    fn outcome(self, report: String) -> Outcome {
        let code = match self {
            Finding::Verified => 0,
            Finding::Unread => 4,
            Finding::Failed => 3,
        };
        Outcome { report, code }
    }
}

/// The word a part with no failure leads with, its finding, and the lines
/// that say what was not read. `VERIFIED` only when every entry was.
///
/// `covered` of them lie before the checkpoint the run started from.
fn read_or_not(unread: &Unread, covered: usize) -> (&'static str, Finding, String) {
    let Some((index, first)) = &unread.first else {
        return ("VERIFIED", Finding::Verified, String::new());
    };
    let form = match &first.form {
        UnknownForm::Actor(a) => format!("the actor `{a}`"),
        UnknownForm::Encoding(e) => e.to_string(),
    };
    let hashes = if covered == 0 {
        "Their hashes hold.".to_string()
    } else {
        format!(
            "{covered} of them {} before the checkpoint this run started from: its signature \
             covers\n          them, and --from-genesis recomputes their hashes.",
            if covered == 1 { "is" } else { "are" }
        )
    };
    let lines = format!(
        "UNREAD    {} entr{} from a newer Ordo, the first at index {index} ({form})\n\
         \x20         {hashes} What they say was not read and is not vouched for.\n\
         \x20         Upgrade this Ordo to the version that wrote them, or a later one, and \
         verify again.\n\
         \x20         If no newer Ordo has written here, treat this as a finding.\n",
        unread.count,
        if unread.count == 1 { "y" } else { "ies" },
    );
    ("INTACT", Finding::Unread, lines)
}

/// `ordo verify --proof <file>` -- check an exported chain proof with no
/// database at all.
///
/// The key comes from the same two flags the online mode uses, and the same
/// environment fallbacks, so a deployment owner does not learn two spellings. Absent,
/// it is structure-only and the report says the word.
fn verify_proof_file(path: &str, flags: &Flags) -> Outcome {
    let doc = match std::fs::read_to_string(path) {
        Ok(d) => d,
        Err(e) => return Outcome::failed(format!("{path}: {e}")),
    };
    let verifier = match verifier(flags) {
        Ok(v) => v,
        Err(e) => return Outcome::usage(e),
    };
    let pinned = flags.named.get("--head").map(String::as_str);
    match ordo_verify_proof::verify_proof(&doc, verifier.as_ref(), pinned) {
        Ok(v) => {
            let mut out = format!("{}\n", v.summary());
            for f in &v.findings {
                out.push_str(&format!("  [{}] {}\n", f.step, f.detail));
            }
            out.push_str(&format!(
                "  verifiable from index {} (unsigned; a feasibility hint, not a claim)\n",
                v.verifiable_from
            ));
            for c in v.caveats() {
                out.push_str(&format!("  NOTE: {c}\n"));
            }
            if v.ok() {
                Outcome::ok(out)
            } else {
                Outcome::tampered(out)
            }
        }
        Err(e) => Outcome::failed(format!("could not read the proof: {e}")),
    }
}

// ── verify ───────────────────────────────────────────────────────────────

pub(super) async fn verify(flags: Flags) -> Outcome {
    if let Err(e) = flags.only(&[
        "--space",
        "--db",
        "--key-id",
        "--public-key",
        "--from-genesis",
        "--proof",
        "--head",
        "--control-db",
        "--attestation",
        "--objects",
        "--master-key-file",
        "--passphrase-file",
        "--security-key-id",
        "--security-public-key",
        "--deployment",
        "--identity",
    ]) {
        return Outcome::usage(e);
    }
    // `--proof` is the offline mode, and it short-circuits before anything
    // touches a database. It is here because a deployment owner looks for
    // verification beside the other verification commands; the **normative**
    // home is `ordo-verify-proof`, a binary that links no driver at all, and
    // a third party is pointed there rather than at this one. Both call
    // `ordo_verify_proof::verify_proof`, so there is one routine and two
    // front doors -- a second implementation of a verifier is the one place
    // a disagreement would read as tampering.
    if let Some(path) = flags.named.get("--proof").cloned() {
        return verify_proof_file(&path, &flags);
    }
    // **The security keys, validated here and not inside the report.** A
    // mismatched `--security-key-id`/`--security-public-key` pair is a usage
    // error — you passed the flags wrong — and surfacing it inside the
    // security paragraph made it exit 3, the code for *the record is wrong*.
    // Those are opposite findings and a deployment owner's scripts watch for the
    // second one.
    let security_keys = match security_verifiers(&flags) {
        Ok(v) => v,
        Err(e) => return Outcome::usage(e),
    };
    // **The deployment security stream has no space and no command chain.**
    // `security-logging-design.md` §6.1 routes everything with no space
    // relationship here — unverified callers, non-members, tokens naming a
    // space they have nothing to do with — plus the platform's own custody
    // and key-release events. It is the deployment owner's artifact, and it is the
    // only place a **cross-space sweep** is visible, because a principal
    // probing a hundred spaces appears in none of their per-space streams by
    // design. So it gets its own mode rather than being folded into a
    // space's: there is no `--space` that would name it, and a caller who
    // passed one would be verifying a different stream.
    // **`--identity`** is the deployment's stream, verified, and then every
    // link in the directory reconciled against it (`plan-passkey-recovery.md`
    // R8). A link with no record behind it is one somebody wrote by hand, and
    // is a verification failure, exit 3, because the stream is the artifact
    // meant to be believed when a table is in doubt.
    if flags.has("--identity") {
        if flags.named.contains_key("--space") {
            return Outcome::usage(
                "`--identity` reconciles the deployment's directory against the deployment's \
                 own security stream, which belongs to no space, so `--space` does not apply"
                    .to_string(),
            );
        }
        let pool = match connect(&flags).await {
            Ok(p) => p,
            Err(o) => return o,
        };
        let scope = ordo_secevent::Scope::Deployment;
        let mut found = Finding::Verified;
        let mut out = String::new();
        match security_report(&security_keys, &pool, &scope).await {
            Ok((lines, part)) => {
                out.push_str(lines.trim_start());
                found = found.max(part);
            }
            Err(e) => {
                out.push_str(&format!("security  {}\nFAILED    {e}\n", scope.key().0));
                found = Finding::Failed;
            }
        }
        out.push('\n');
        match crate::identity::reconcile(&pool).await {
            Ok((lines, bad)) => {
                out.push_str(&lines);
                found = found.max(Finding::of(bad));
            }
            Err(e) => {
                out.push_str(&format!("identity  FAILED    {e}\n"));
                found = Finding::Failed;
            }
        }
        return found.outcome(out);
    }
    if flags.has("--deployment") {
        if flags.named.contains_key("--space") {
            return Outcome::usage(
                "`--deployment` verifies the deployment's own security stream, which belongs to \
                 no space, so `--space` does not apply to it"
                    .to_string(),
            );
        }
        let pool = match connect(&flags).await {
            Ok(p) => p,
            Err(o) => return o,
        };
        let scope = ordo_secevent::Scope::Deployment;
        return match security_report(&security_keys, &pool, &scope).await {
            Ok((lines, found)) => found.outcome(lines.trim_start().to_string()),
            Err(e) => Outcome::tampered(format!("security  {}\nFAILED    {e}\n", scope.key().0)),
        };
    }
    let space = match flags.require("--space") {
        Ok(s) => SpaceId(s.to_string()),
        Err(e) => return Outcome::usage(e),
    };
    // `--objects` is the third mode `docs/plan-blob-chain.md` §4.5 names,
    // and it is independent of the other two: chain integrity ("the
    // record is intact") is a question about hashes and needs no schema,
    // no key and no store; object integrity ("the world still matches
    // it") needs all three, because it has to know which columns are
    // blob columns and it has to open what the chain recorded. It
    // short-circuits here, before an anchor is chosen, for the same
    // reason `--proof` does: it is not that mode's question.
    if flags.has("--objects") {
        return verify_objects(flags, space).await;
    }
    let verifier = match verifier(&flags) {
        Ok(v) => v,
        Err(e) => return Outcome::usage(e),
    };
    // The attestation files first: a document for another space is a usage
    // error, and a usage error must not be reported after a verification
    // that already ran.
    let receivers = match receivers_from(&flags, &space) {
        Ok(r) => r,
        Err(o) => return o,
    };
    let pool = match connect(&flags).await {
        Ok(p) => p,
        Err(o) => return o,
    };
    let db = Db::Pool(&pool);

    // The anchor is chosen and *reported*, never assumed. A deployment owner
    // reading a green line has to be able to tell "the whole chain
    // recomputes" from "the suffix since a signed marker recomputes"; they
    // are different claims and only one of them covers last month.
    let (anchor, anchor_hash) = if flags.has("--from-genesis") {
        (Anchor::Genesis, ordo_commandlog::ChainHash::GENESIS)
    } else {
        match undo::choose_anchor(db, &space, verifier.as_ref()).await {
            Ok(a) => a,
            Err(e) => return Outcome::tampered(format!("space   {space}\nFAILED  {e}\n")),
        }
    };
    let mut out = format!("space   {space}\nanchor  {anchor}\n");
    if matches!(anchor, Anchor::Genesis) && verifier.is_none() {
        if let Ok(Some(cp)) = undo::latest_checkpoint(db, &space).await {
            out.push_str(&format!(
                "note    a checkpoint at position {} is stored but no verifying key was \
                 supplied, so it was not used as an anchor (--key-id/--public-key, or \
                 ORDO_CHECKPOINT_KEY_ID/ORDO_CHECKPOINT_PUBKEY)\n",
                cp.upto
            ));
        }
    }
    // **Both artifacts, always, and reported apart.** Ruled on the board
    // (`secevent`, *"Execute your suggested rollout"*): `ordo verify` walks
    // both chains and reports them separately, because a merged verdict
    // hides which artifact moved and which one moved is the whole
    // diagnosis. So neither half short-circuits the other — a broken
    // command chain must not stop the security stream being checked, since
    // the security stream is the artifact you are meant to be able to
    // believe *after* the domain record is in doubt.
    let mut found = Finding::Verified;
    let covered = match &anchor {
        Anchor::Genesis => 0,
        Anchor::Checkpoint { upto, .. } => *upto,
    };
    // Counted before the walk moves on from them: the next checkpoint must
    // not turn "not read" into "all clear".
    let verified = match undo::unread_before(db, &space, covered).await {
        Ok(before) => undo::verify(db, &space, anchor, anchor_hash)
            .await
            .map(|v| (before, v)),
        Err(e) => Err(undo::VerifyFailure::Store(e)),
    };
    match verified {
        Ok((before, v)) => {
            let covered = before.count;
            let mut unread = before;
            unread.count += v.unread.count;
            unread.first = unread.first.or(v.unread.first.clone());
            let (word, part, lines) = read_or_not(&unread, covered);
            found = found.max(part);
            match v.head {
                Some((idx, hash)) => out.push_str(&format!(
                    "{word} {} group{} · head index {idx} = {hash}{}\n",
                    v.checked,
                    if v.checked == 1 { "" } else { "s" },
                    discontinuity_summary(&v.discontinuities),
                )),
                None => out.push_str("VERIFIED 0 groups · this space has no history\n"),
            }
            out.push_str(&lines);
            // A recorded restore is lawful history, so it exits 0 with the
            // rest of a green run; it is printed, never folded into the
            // summary alone, because the deployment owner's next question is which
            // restore and from where.
            for d in &v.discontinuities {
                out.push_str(&format!("restore   {}\n", describe_marker(d)));
            }
            // An orphan is listed only when a marker vouches for it —
            // `undo::verify` fails on one that nothing attests — so the
            // markers are re-read here to name which, rather than printing
            // a position and leaving the deployment owner to find the restore.
            if !v.orphaned_checkpoints.is_empty() {
                let markers = undo::read_markers(db, &space)
                    .await
                    .unwrap_or_default()
                    .known;
                for (upto, head) in &v.orphaned_checkpoints {
                    let by = match undo::explained_by(&markers, *upto) {
                        Some(idx) => format!("explained by restore at index {idx}"),
                        None => "unexplained".to_string(),
                    };
                    out.push_str(&format!(
                        "orphaned  checkpoint upto {upto} head {head}, {by}, kept\n"
                    ));
                }
            }
            // **The records outside this space's own tables** (R2d-iv).
            // Printed after the chain's own findings, because a deployment owner
            // reads the chain first and then asks who else recorded a head
            // it has moved away from.
            match records_report(db, &flags, &space, &receivers).await {
                Ok((lines, bad)) => {
                    out.push_str(&lines);
                    found = found.max(Finding::of(bad));
                }
                Err(e) => {
                    out.push_str(&format!("FAILED  {e}\n"));
                    found = Finding::Failed;
                }
            }
        }
        Err(e) => {
            out.push_str(&format!("FAILED  {e}\n"));
            found = Finding::Failed;
        }
    }

    // The second artifact.
    let scope = ordo_secevent::Scope::Space(space.clone());
    match security_report(&security_keys, &pool, &scope).await {
        Ok((lines, part)) => {
            out.push_str(&lines);
            found = found.max(part);
        }
        Err(e) => {
            out.push_str(&format!("\nsecurity  {}\nFAILED    {e}\n", scope.key().0));
            found = Finding::Failed;
        }
    }

    found.outcome(out)
}

/// The security stream's block of a `verify` report, and what it found.
///
/// Its own paragraph with its own `VERIFIED`/`FAILED` line, never folded
/// into the command chain's verdict. The fields it prints are the ones that
/// change what the verdict *means*: an anchor at genesis covers the whole
/// history and an anchor at a checkpoint covers the suffix since that
/// marker, and a deployment owner reading a green line is entitled to know which
/// claim they were handed.
async fn security_report(
    verifiers: &[CheckpointVerifier],
    pool: &Pool,
    scope: &ordo_secevent::Scope,
) -> Result<(String, Finding), String> {
    let store =
        ordo_exec::secevent::PgSecurityStore::new(pool.clone(), tokio::runtime::Handle::current());
    let audit = ordo_exec::secevent::audit_stream(&store, scope, verifiers)
        .await
        .map_err(|e| e.to_string())?;

    let mut out = format!("\nsecurity  {}\n", scope.key().0);
    out.push_str(&match audit.anchored_at {
        Some(at) => format!("anchor    checkpoint at position {at}\n"),
        None => "anchor    genesis\n".to_string(),
    });
    if audit.verifiable_from > 0 {
        out.push_str(&format!(
            "retained  from position {} — nothing before it is recomputable\n",
            audit.verifiable_from
        ));
    }
    if let Some(id) = &audit.key_id {
        out.push_str(&format!("key       {id}\n"));
    }
    // **Said, not assumed.** Without a key, checks 2 and 4 of
    // `audit_stream` do not run, so a green line here is a narrower claim
    // than a green line with one — and the narrower claim is precisely the
    // one that cannot detect entries removed from the *end* of the stream.
    if verifiers.is_empty() {
        let known = match audit.latest_checkpoint {
            Some(at) => format!("a checkpoint at position {at} is stored but was not used"),
            None => "no checkpoint is stored".to_string(),
        };
        out.push_str(&format!(
            "note      no verifying key was supplied ({known}), so the entries recompute \
             against each other and nothing proves none was removed from the end \
             (--security-key-id/--security-public-key, or {}/{})\n",
            ordo_secevent::SECURITY_KEY_ID_ENV,
            ordo_secevent::SECURITY_PUBKEY_ENV,
        ));
    }

    // **A marker signed by a key that was not supplied is not a failure.**
    // It is a narrower answer, and saying so is the whole of the rotation
    // fix: after a key rotation every pre-rotation marker is signed by a key
    // a single-key run does not hold, and reporting that as tampering meant
    // the record cried wolf exactly when a deployment had rotated because it
    // suspected a compromise.
    if let Some(id) = &audit.unreadable_marker {
        out.push_str(&format!(
            "note      the newest checkpoint is signed by key `{id}`, which was not supplied, \
             so nothing proves no entry was removed from the end. Pass that key as well \
             (--security-key-id/--security-public-key repeat, and pair up in order)\n"
        ));
    }

    match (&audit.failure, audit.head) {
        (Some(why), _) => {
            out.push_str(&format!("FAILED    {why}\n"));
            Ok((out, Finding::Failed))
        }
        (None, Some((idx, hash))) => {
            let (word, part, lines) = read_or_not(&audit.unread, 0);
            out.push_str(&format!(
                "{word:<8}  {} entr{} · head index {idx} = {hash}\n",
                audit.checked,
                if audit.checked == 1 { "y" } else { "ies" },
            ));
            out.push_str(&lines);
            Ok((out, part))
        }
        (None, None) => {
            out.push_str("VERIFIED  0 entries · this scope has recorded nothing\n");
            Ok((out, Finding::Verified))
        }
    }
}

/// `ordo verify --space <spc> --objects <dir|file.ordo>` —
/// `docs/plan-blob-chain.md` §4.5, the offline form of §4.3: walk every
/// image the chain has ever stored and compare its recorded digest
/// against the object that is there, rather than recomputing hashes.
///
/// **A schema, unlike the other two modes.** Chain-hash verification never
/// asks what a column means, only whether the bytes chain — `verify` and
/// `--proof` both take no program. Object verification has to know which
/// columns are blob columns before it can know which images have anything
/// to check, and that answer lives in the schema, not in the log. So this
/// is the one `verify` mode that takes the program positionally, the way
/// `revert` already does and for the identical reason.
///
/// **Real custody, unlike `ordo revert`'s.** `revert`'s own comment below
/// explains why it still passes `None` for both handles: the deployment owner
/// tool's custody *selection* did not exist yet, and wiring a store there
/// first would mean a revert reporting absence for every object in a
/// deployment it was never configured to see. This is the command that
/// selection was deferred to. Opening a recorded digest is a key use with
/// no substitute, so a mode whose only job is opening digests has nothing
/// to do without one — the master-key ceremony is the one `ordo keys`
/// already runs (`--master-key-file`/`--passphrase-file`, or
/// `ORDO_MASTER_KEY`; see `keys::master_from`'s own doc on why the two
/// tools read the same two sources in the same order), and the object
/// store is the same `ORDO_BLOB_STORE` contract the server boots from
/// (`ordo_host::runtime::blob_from_env`). Both are called, not
/// reimplemented: a second store-selection dialect in this one binary
/// would be exactly the drift those functions' own docs warn against.
async fn verify_objects(flags: Flags, space: SpaceId) -> Outcome {
    let Some(path) = flags.positional.first().cloned() else {
        return Outcome::usage(
            "verify --objects needs the program (a `.ordo` file or a directory): only the \
             schema says which columns are blob columns, and the log does not carry that"
                .into(),
        );
    };
    let src = match crate::Sources::read(std::path::Path::new(&path)) {
        Ok(s) => s,
        Err(e) => return Outcome::failed(e),
    };
    let (schema, _registry) = match crate::load_sources(&src) {
        Ok(pair) => pair,
        Err(e) => return Outcome::failed(e),
    };
    let master = match crate::keys::master_from(&flags) {
        Ok(m) => m,
        Err(e) => {
            return Outcome::usage(format!(
                "verify --objects opens a recorded digest under a key release, and has none: \
                 {e}"
            ))
        }
    };
    let store = match ordo_exec::keystore::PgKeyStore::open(pool_config(&flags)) {
        Ok(s) => s,
        Err(e) => return Outcome::failed(format!("$keycustody: {e}\n")),
    };
    let keys: std::sync::Arc<dyn ordo_crypto::KeyProvider> = std::sync::Arc::new(
        ordo_crypto::LocalKeyProvider::from_master(master, Box::new(store)),
    );
    let binding = match ordo_host::runtime::blob_from_env() {
        Ok(Some(b)) => b,
        Ok(None) => {
            return Outcome::usage(
                "verify --objects needs a configured object store: set ORDO_BLOB_STORE=s3 \
                 (from ORDO_BLOB_S3_*) or ORDO_BLOB_STORE=fs:<path> (plus \
                 ORDO_DEV_UNSAFE_BLOB_STORE=1 outside dev)\n"
                    .into(),
            )
        }
        Err(e) => return Outcome::usage(format!("ORDO_BLOB_STORE: {e}\n")),
    };
    // **Each row's recorded store**, as the sweep resolves it. Since 25ac
    // every file records the bucket it was written to, and a tenant that
    // has attached, changed or detached a bucket has files in several
    // stores. A `SingleStore` here answered every name with the
    // deployment's own store, so a file in a tenant's bucket was looked for
    // in the wrong place and reported absent. The provider is the one the
    // serving runtime reads (`ORDO_TENANT_CREDENTIALS`); without one, a row
    // that names a bucket is reported unverified with that reason.
    let pool = match connect(&flags).await {
        Ok(p) => p,
        Err(o) => return o,
    };
    let credentials: Option<std::sync::Arc<dyn ordo_exec::creds::BucketCredentials>> =
        match ordo_host::runtime::credentials_from_env() {
            Ok(Some(dir)) => Some(dir),
            Ok(None) => None,
            Err(e) => return Outcome::usage(format!("ORDO_TENANT_CREDENTIALS: {e}\n")),
        };
    let pipeline = ordo_blob::BlobPipeline::new(
        ordo_exec::bucket::recorded_stores(pool.clone(), binding.store, credentials),
        keys.clone(),
        ordo_blob::BlobPolicy::DEFAULT,
    );
    let db = Db::Pool(&pool);
    let mut out = format!("space   {space}\nstore   {}\n", binding.label);
    match undo::verify_objects(db, &schema, &pipeline, keys.as_ref(), &space).await {
        Ok(v) => {
            out.push_str(&format!(
                "OBJECTS {} image{} walked over the stored chain, {} unverified\n",
                v.images,
                if v.images == 1 { "" } else { "s" },
                v.unverified.len(),
            ));
            for u in &v.unverified {
                out.push_str(&format!(
                    "unverified  `{}.{}` on `{}` (group `{}`): {}\n",
                    u.entity, u.field, u.row_id, u.correlation.0, u.reason,
                ));
            }
            let (word, found, lines) = read_or_not(&v.unread, 0);
            out.push_str(&format!(
                "{word} every recorded digest against the object that is there\n"
            ));
            out.push_str(&lines);
            found.outcome(out)
        }
        Err(e) => {
            out.push_str(&format!("FAILED  {e}\n"));
            Outcome::tampered(out)
        }
    }
}

/// The `witness` and `receiver` lines, and whether any record the chain has
/// moved away from is one nothing accounts for.
///
/// The reading, stated where a deployment owner meets it: **a receiver's head the
/// chain has moved away from, with no marker attesting a pre-restore head at
/// or above it, is a restore nobody recorded**, whatever the deployment's
/// own records say about each other. The deployment cannot reach a receiver
/// to ask, and that is exactly why the receiver's copy is evidence.
async fn records_report(
    db: Db<'_>,
    flags: &Flags,
    space: &SpaceId,
    receivers: &[Receiver],
) -> Result<(String, bool), String> {
    let control = flags.named_value("--control-db");
    if control.is_none() && receivers.is_empty() {
        return Ok(("witness  not read (--control-db)\n".to_string(), false));
    }
    // A second pool only when the two names differ; otherwise the space's
    // own, which is the single-database deployment.
    let control_pool = match control {
        Some(dbname) if Some(dbname) != flags.named_value("--db") => {
            let mut cfg = pool_config(flags);
            cfg.db = dbname.to_string();
            Some(
                Pool::connect(cfg)
                    .await
                    .map_err(|e| format!("control database: {e}"))?,
            )
        }
        Some(_) => match db {
            Db::Pool(p) => Some(p.clone()),
            Db::Tx(_) => None,
        },
        None => None,
    };
    let witness = control_pool.map(Witness::new);
    let heads: Vec<(u64, ordo_commandlog::ChainHash)> =
        receivers.iter().map(|r| (r.upto, r.head)).collect();
    let verdicts = undo::classify_records(db, witness.as_ref(), space, &heads)
        .await
        .map_err(|e| e.to_string())?;

    let mut out = String::new();
    if control.is_none() {
        out.push_str("witness  not read (--control-db)\n");
    }
    let mut failed = false;
    for v in &verdicts {
        let (label, detail) = match &v.origin {
            // The stored rows are already reported as `orphaned` lines
            // above; repeating them here would be one fact twice.
            undo::RecordOrigin::Stored => continue,
            undo::RecordOrigin::Witness { .. } => ("witness ", String::new()),
            undo::RecordOrigin::Receiver { index } => {
                ("receiver", format!("{}: ", receivers[*index].label))
            }
        };
        let state = match v.agreement {
            undo::Agreement::Current => "current".to_string(),
            undo::Agreement::BelowFloor => "below the floor".to_string(),
            undo::Agreement::Orphaned => match v.explained_by {
                Some(by) => format!("orphaned, explained by {by}"),
                None => "orphaned, UNEXPLAINED".to_string(),
            },
        };
        if matches!(v.agreement, undo::Agreement::Current) {
            // A record the chain agrees with is the ordinary case and says
            // nothing a deployment owner has to act on. Only the receivers are
            // listed unconditionally, because the deployment owner supplied those
            // files and expects a line per file.
            if matches!(v.origin, undo::RecordOrigin::Witness { .. }) {
                continue;
            }
        }
        out.push_str(&format!(
            "{label} {detail}checkpoint upto {} head {} {state}\n",
            v.upto, v.head
        ));
        if v.agreement == undo::Agreement::Orphaned && v.explained_by.is_none() {
            failed = true;
            out.push_str(&format!(
                "FAILED  the chain no longer reaches a head that {} recorded: upto {} head {}\n",
                v.origin, v.upto, v.head
            ));
        }
    }
    Ok((out, failed))
}

/// One receiver's `ordo.attestation/1` document, read from a file.
struct Receiver {
    label: String,
    upto: u64,
    head: ordo_commandlog::ChainHash,
}

/// Parse every `--attestation <file>`.
///
/// Checked through `ordo_verify_proof::verify_attestation`, the same routine
/// a third party runs, so this command cannot disagree with the verifier a
/// receiver was pointed at. Without a key it is structure only and the line
/// says the word. A document naming another space is a usage error: it
/// answers a question about a different chain, and comparing it against this
/// one would be an answer nobody asked for.
fn receivers_from(flags: &Flags, space: &SpaceId) -> Result<Vec<Receiver>, Outcome> {
    let key = match verifier(flags) {
        Ok(v) => v,
        Err(e) => return Err(Outcome::usage(e)),
    };
    let mut out = Vec::new();
    for path in flags.all_values("--attestation") {
        let doc = std::fs::read_to_string(path)
            .map_err(|e| Outcome::failed(format!("could not read `{path}`: {e}")))?;
        let verdict = ordo_verify_proof::verify_attestation(&doc, key.as_ref())
            .map_err(|e| Outcome::usage(format!("`{path}`: {e}")))?;
        if verdict.space != space.0 {
            return Err(Outcome::usage(format!(
                "`{path}` is an attestation for space `{}`, not `{space}`",
                verdict.space
            )));
        }
        let head =
            ordo_commandlog::ChainHash(hex32(&verdict.head).map_err(|e| {
                Outcome::usage(format!("`{path}`: the head is not a chain hash: {e}"))
            })?);
        let name = std::path::Path::new(path)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.to_string());
        let label = if verdict.structure_only {
            format!("{name} (unverified)")
        } else {
            name
        };
        out.push(Receiver {
            label,
            upto: verdict.upto,
            head,
        });
    }
    Ok(out)
}

/// ` · 1 restore discontinuity at index N`, or nothing when the walk passed
/// no marker.
fn discontinuity_summary(ds: &[undo::Discontinuity]) -> String {
    match ds {
        [] => String::new(),
        [d] => format!(" · 1 restore discontinuity at index {}", d.idx),
        many => format!(
            " · {} restore discontinuities at indices {}",
            many.len(),
            many.iter()
                .map(|d| d.idx.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// One marker, as the deployment owner reads it: where it sits, where history
/// resumed, what it was restored from, who ran it, and what the chain
/// said before (or that nobody could say).
fn describe_marker(d: &undo::Discontinuity) -> String {
    let m = &d.marker;
    let source = match &m.source {
        RestoreSource::Pitr { at } => format!("pitr at {}", at.0),
        RestoreSource::Bundle { manifest_sha256 } => format!(
            "bundle {}",
            manifest_sha256
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        ),
    };
    let before = match m.pre_restore_head {
        Some((idx, hash)) => format!("pre-restore head {idx} = {hash}"),
        None => "pre-restore head unattested".to_string(),
    };
    format!(
        "index {} · restored from {} = {} · {source} · deployment owner {} · {before}",
        d.idx, m.restored_from.0, m.restored_from.1, m.operator
    )
}
