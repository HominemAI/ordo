//! `$chainwitness`, the control-plane record of every signed head
//! (`plan-production-ops.md` R2d-i, ruling `restore-witness` 2026-09-19).
//!
//! The property under test is one sentence: **no stored checkpoint without
//! a witness row.** Everything here is a consequence of it, including the
//! two refusals, because a refusal is how an invariant survives a failure
//! rather than being quietly broken by one.
//!
//! These run against the shared cluster the way `cadence_prune.rs` does,
//! each test in a database of its own.

use ordo_exec::CommandLogTx;
use std::time::Duration;

use ordo_commandlog::{
    Actor, ChainHash, Checkpoint, CheckpointVerifier, Command, CommandGroup, CommandId,
    CommandKind, CorrelationId, Ed25519Signer, Image, RestoreMarker, RestoreSource, Signer,
    SpaceId, Timestamp, Value,
};
use ordo_exec::undo::{self, Checkpointed, Continuity, Db};
use ordo_exec::witness::{Witness, WitnessKind};
use ordo_exec::{Pool, PoolConfig};

async fn fresh(db: &str) -> Pool {
    let _ = ordo_conformance::Pg::named(db);
    let pool = Pool::connect(PoolConfig {
        db: db.to_string(),
        size: 4,
        acquire_timeout: Duration::from_secs(5),
        ..PoolConfig::from_env()
    })
    .await
    .expect("boot");
    for t in ["$commandlog", "$checkpoints"] {
        pool.rows(&format!("DELETE FROM \"{t}\"")).await.unwrap();
    }
    // A previous run of `a_witness_that_cannot_be_written_signs_nothing`
    // may have left its view behind if it panicked before its own cleanup,
    // and a view of that name is exactly what stops the table being made.
    let _ = pool.rows("DROP VIEW IF EXISTS \"$chainwitness\"").await;
    let w = Witness::new(pool.clone());
    w.ensure_table().await.expect("$chainwitness");
    pool.rows("DELETE FROM \"$chainwitness\"").await.unwrap();
    pool
}

fn space() -> SpaceId {
    SpaceId("spc_witness".into())
}

fn signer() -> Ed25519Signer {
    Ed25519Signer::from_seed("witness-key", &[71u8; 32])
}

fn img(fields: &[(&str, Value)]) -> Image {
    fields
        .iter()
        .map(|(k, v)| (k.to_string(), v.clone()))
        .collect()
}

fn group(n: usize) -> CommandGroup {
    CommandGroup {
        correlation: CorrelationId(format!("cg_{n}")),
        actor: Actor::User(format!("usr_{n}")),
        commands: vec![Command {
            id: CommandId(format!("cmd_{n}")),
            space: space(),
            entity: "task".into(),
            row_id: format!("tsk_{n}"),
            kind: CommandKind::Create,
            before: None,
            after: Some(img(&[("title", Value::Text(format!("t{n}")))])),
            at: Timestamp(1_000 + n as u64),
        }],
        owner_administration: false,
        backfill: None,
        restored_unverified: false,
        restore: None,
    }
}

async fn append(pool: &Pool, g: &CommandGroup) {
    let tx = pool.begin().await.unwrap();
    tx.append_group(g).await.expect("append");
    tx.commit().await.unwrap();
}

async fn append_n(pool: &Pool, range: std::ops::Range<usize>) {
    for n in range {
        append(pool, &group(n)).await;
    }
}

async fn hash_at(pool: &Pool, idx: usize) -> ChainHash {
    let rows = pool
        .rows(&format!(
            "SELECT encode(\"hash\", 'hex') FROM \"$commandlog\" \
             WHERE \"space\" = 'spc_witness' AND \"idx\" = {idx}"
        ))
        .await
        .unwrap();
    let hex = rows[0][0].clone().expect("an entry at this index");
    let mut h = [0u8; 32];
    for (i, b) in h.iter_mut().enumerate() {
        *b = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap();
    }
    ChainHash(h)
}

/// `$checkpoints` as the test reads it: `(upto, head)` per row, ascending.
async fn stored(pool: &Pool) -> Vec<(u64, String)> {
    pool.rows(
        "SELECT \"upto\", encode(\"head\", 'hex') FROM \"$checkpoints\" \
         WHERE \"space\" = 'spc_witness' ORDER BY \"upto\"",
    )
    .await
    .unwrap()
    .iter()
    .map(|r| {
        (
            r[0].as_deref().unwrap().parse().unwrap(),
            r[1].clone().unwrap(),
        )
    })
    .collect()
}

// ── the invariant ────────────────────────────────────────────────────────

/// Every signed checkpoint is in the control database too, field for field
/// and signature included, so a reader holding the public key checks the
/// copy with the routine that checks the original.
#[tokio::test(flavor = "multi_thread")]
async fn every_signed_checkpoint_has_a_witness_row_with_the_same_five_fields() {
    let pool = fresh("ordo_witness_same").await;
    let w = Witness::new(pool.clone());
    let mut signed = Vec::new();
    for (n, at) in [(2usize, 200u64), (4, 400), (6, 600)] {
        append_n(&pool, signed.len() * 2..n).await;
        let Checkpointed::Signed(cp) =
            undo::sign_checkpoint(&pool, &space(), &signer(), Timestamp(at), &w)
                .await
                .expect("checkpoint")
        else {
            panic!("expected a fresh signature")
        };
        signed.push(cp);
    }

    let rows = w.rows(&space()).await.expect("witness rows");
    assert_eq!(rows.len(), 3, "one row per signed checkpoint");
    let verifier =
        CheckpointVerifier::from_public_hex("witness-key", &signer().verifier().public_hex())
            .unwrap();
    for (row, cp) in rows.iter().zip(signed.iter()) {
        assert_eq!(row.kind, WitnessKind::Checkpoint);
        assert_eq!(
            (row.upto, row.head, row.at, row.key_id.as_str()),
            (cp.upto, cp.head, cp.at, cp.key_id.as_str())
        );
        assert_eq!(row.signature, cp.signature);
        assert!(
            verifier.verify_checkpoint(&row.as_checkpoint(&space())),
            "the copy verifies the way the original does"
        );
    }
    assert!(
        rows.windows(2).all(|p| p[0].seq < p[1].seq),
        "in seq order, which is the order the boot check reads"
    );
    assert_eq!(
        w.latest_checkpoint(&space()).await.unwrap().map(|r| r.upto),
        Some(6)
    );
}

/// **A witness that cannot be written signs nothing.**
///
/// The order inside `sign_checkpoint` is chosen for exactly this: the
/// witness lands first, so a control database that will not take the row
/// rolls the whole thing back instead of leaving a checkpoint no
/// control-plane record vouches for.
///
/// The failure is arranged the way a deployment would meet it — the name
/// taken by a relation that will not accept an insert — and a view is the
/// cheapest such relation. `CREATE TABLE IF NOT EXISTS` sees a relation of
/// that name and stands down, so `ensure_table` cannot paper over it.
///
/// **Observed failing first:** before the change the checkpoint is stored.
#[tokio::test(flavor = "multi_thread")]
async fn a_witness_that_cannot_be_written_signs_nothing() {
    let pool = fresh("ordo_witness_refuses").await;
    pool.rows("DROP TABLE IF EXISTS \"$chainwitness\"")
        .await
        .unwrap();
    // Readable and not writable, which is the shape that isolates the
    // claim: `continuity` reads the witness before anything is signed, so a
    // relation that cannot even be *read* refuses earlier and for a
    // different reason. Here the read answers "nothing witnessed" and only
    // the insert fails.
    pool.rows(
        "CREATE VIEW \"$chainwitness\" AS SELECT 0::bigint AS \"seq\", \
         ''::text AS \"space\", ''::text AS \"kind\", 0::bigint AS \"upto\", \
         ''::bytea AS \"head\", 0::bigint AS \"at\", ''::text AS \"key_id\", \
         ''::bytea AS \"signature\" WHERE false",
    )
    .await
    .unwrap();
    append_n(&pool, 0..3).await;

    let w = Witness::new(pool.clone());
    let e = undo::sign_checkpoint(&pool, &space(), &signer(), Timestamp(300), &w)
        .await
        .expect_err("the witness cannot be written");
    assert!(
        matches!(e, undo::CheckpointFailure::Unwitnessed(_)),
        "{e:?}"
    );
    assert!(
        e.to_string().contains("$chainwitness"),
        "the message names the table: {e}"
    );
    assert!(
        stored(&pool).await.is_empty(),
        "nothing was signed, so there is no checkpoint for the witness to be missing from"
    );

    pool.rows("DROP VIEW \"$chainwitness\"").await.unwrap();
}

/// The other failure direction, which is the one the write order **allows**:
/// a witness row whose checkpoint never committed. It names a head the chain
/// holds, because it was read under the append lock from committed rows, so
/// it classifies as current and nothing is alarmed. The next signing stores
/// the checkpoint and the unique key absorbs the repeat.
#[tokio::test(flavor = "multi_thread")]
async fn a_witness_row_whose_checkpoint_never_committed_is_current_and_harmless() {
    let pool = fresh("ordo_witness_orphan_row").await;
    let w = Witness::new(pool.clone());
    append_n(&pool, 0..3).await;

    // The row `sign_checkpoint` would have written, by hand, with no
    // checkpoint behind it.
    let head = hash_at(&pool, 2).await;
    w.record_checkpoint(&ordo_commandlog::Checkpoint {
        space: space(),
        upto: 3,
        head,
        at: Timestamp(300),
        key_id: "witness-key".into(),
        signature: signer().sign(&ordo_commandlog::Checkpoint::signed_bytes(
            &space(),
            3,
            head,
            Timestamp(300),
        )),
    })
    .await
    .unwrap();
    assert!(stored(&pool).await.is_empty());
    assert_eq!(
        undo::continuity(Db::Pool(&pool), &w, &space())
            .await
            .unwrap(),
        Continuity::Intact,
        "the witness names the head the chain holds"
    );

    let Checkpointed::Signed(cp) =
        undo::sign_checkpoint(&pool, &space(), &signer(), Timestamp(300), &w)
            .await
            .expect("the next signing lands")
    else {
        panic!("expected a fresh signature")
    };
    assert_eq!((cp.upto, cp.head), (3, head));
    assert_eq!(stored(&pool).await.len(), 1);
    assert_eq!(
        w.rows(&space()).await.unwrap().len(),
        1,
        "the unique key absorbed the repeat"
    );
}

/// A chain restored under a running process is refused a checkpoint at the
/// next tick rather than witnessed as current. Without this, a rewind would
/// acquire the deployment's own signature over it, which is the one way an
/// unrecorded restore could come to look vouched for.
#[tokio::test(flavor = "multi_thread")]
async fn signing_refuses_a_chain_the_witness_contradicts() {
    let pool = fresh("ordo_witness_rewind").await;
    let w = Witness::new(pool.clone());
    append_n(&pool, 0..6).await;
    let Checkpointed::Signed(cp6) =
        undo::sign_checkpoint(&pool, &space(), &signer(), Timestamp(600), &w)
            .await
            .expect("checkpoint at 6")
    else {
        panic!("expected a fresh signature")
    };

    // The rewind a `DELETE` leaves: the chain is short and the checkpoint
    // row survived to say so.
    pool.rows("DELETE FROM \"$commandlog\" WHERE \"space\" = 'spc_witness' AND \"idx\" >= 4")
        .await
        .unwrap();
    let e = undo::sign_checkpoint(&pool, &space(), &signer(), Timestamp(700), &w)
        .await
        .expect_err("a rewind is not a head to sign");
    let undo::CheckpointFailure::WouldWitnessARewind(c) = &e else {
        panic!("expected WouldWitnessARewind, got {e:?}")
    };
    assert_eq!(
        c,
        &Continuity::Rewound {
            head: Some(3),
            checkpoint_upto: 6,
            checkpoint_head: cp6.head,
            // The `DELETE` left `$checkpoints` alone, so the stored row and
            // its witness copy both say 6; the copy is the one judged.
            source: undo::RecordSource::Witness,
        }
    );

    // Recorded, the restore is lawful history and signing resumes.
    let marker = CommandGroup {
        correlation: CorrelationId("restore_1".into()),
        actor: Actor::System("restore".into()),
        commands: vec![],
        owner_administration: false,
        backfill: None,
        restored_unverified: false,
        restore: Some(RestoreMarker {
            space: space(),
            restored_from: (3, hash_at(&pool, 3).await),
            pre_restore_head: Some((5, cp6.head)),
            source: RestoreSource::Pitr {
                at: Timestamp(1_757_000_000),
            },
            operator: "ops@example.test".into(),
        }),
    };
    append(&pool, &marker).await;
    w.record_restore(
        &space(),
        4,
        hash_at(&pool, 4).await,
        "ops@example.test",
        Timestamp(700),
    )
    .await
    .unwrap();

    let Checkpointed::Signed(cp) =
        undo::sign_checkpoint(&pool, &space(), &signer(), Timestamp(800), &w)
            .await
            .expect("a recorded restore is signable history")
    else {
        panic!("expected a fresh signature")
    };
    assert_eq!(cp.upto, 5, "the head is the marker, at index 4");
    let kinds: Vec<WitnessKind> = w
        .rows(&space())
        .await
        .unwrap()
        .iter()
        .map(|r| r.kind)
        .collect();
    assert_eq!(
        kinds,
        vec![
            WitnessKind::Checkpoint,
            WitnessKind::Restore,
            WitnessKind::Checkpoint
        ],
        "seq orders the two kinds against each other"
    );
}

// ── a leaked earlier key ─────────────────────────────────────────────────

/// What listing a leaked key allows, and what it does not.
///
/// The thief holds the earlier seed and can write the space's database. They
/// cut the log and sign the shorter one as the earlier key. The witness copy,
/// in the control database, still refuses that. With the witness rewritten
/// too, nothing stored says otherwise: the new key signs the forged head,
/// and it verifies under the new key alone from then on. So the earlier key
/// is taken off the list as soon as no log needs it, and a forgery made after
/// that is refused.
#[tokio::test(flavor = "multi_thread")]
async fn a_leaked_earlier_key_can_forge_only_while_it_is_listed() {
    let pool = fresh("ordo_witness_leaked_key").await;
    let w = Witness::new(pool.clone());
    let new = Ed25519Signer::from_seed("witness-key-2", &[72u8; 32]);
    let both = Ed25519Signer::from_seed("witness-key-2", &[72u8; 32])
        .with_earlier(vec![signer().verifier()]);
    append_n(&pool, 0..6).await;
    undo::sign_checkpoint(&pool, &space(), &signer(), Timestamp(600), &w)
        .await
        .expect("honest, at 6");

    // Cut to 4 entries, signed with the stolen seed.
    for sql in [
        "DELETE FROM \"$commandlog\" WHERE \"idx\" >= 4",
        "DELETE FROM \"$checkpoints\"",
    ] {
        pool.rows(sql).await.unwrap();
    }
    let (head, at) = (hash_at(&pool, 3).await, Timestamp(601));
    let forged = Checkpoint {
        space: space(),
        upto: 4,
        head,
        at,
        key_id: signer().key_id().into(),
        signature: signer().sign(&Checkpoint::signed_bytes(&space(), 4, head, at)),
    };
    let tx = pool.begin().await.unwrap();
    tx.put_checkpoint(&forged).await.unwrap();
    tx.commit().await.unwrap();

    let e = undo::sign_checkpoint(&pool, &space(), &both, Timestamp(700), &w)
        .await
        .expect_err("the witness says 6");
    assert!(
        matches!(e, undo::CheckpointFailure::WouldWitnessARewind(_)),
        "{e:?}"
    );

    // The earlier key is off the list: the forgery is refused by its key,
    // whatever the witness says.
    pool.rows("DELETE FROM \"$chainwitness\"").await.unwrap();
    let e = undo::sign_checkpoint(&pool, &space(), &new, Timestamp(700), &w)
        .await
        .expect_err("a key that is not accepted");
    assert!(e.to_string().contains("witness-key"), "{e}");

    // While it is listed, and with both databases written, it is endorsed.
    let Checkpointed::Signed(cp) =
        undo::sign_checkpoint(&pool, &space(), &both, Timestamp(700), &w)
            .await
            .expect("nothing stored contradicts it")
    else {
        panic!("one entry names it, and the new key signs that")
    };
    assert_eq!((cp.upto, cp.key_id.as_str()), (5, "witness-key-2"));
    undo::choose_anchor(Db::Pool(&pool), &space(), Some(&new.verifier()))
        .await
        .expect("not prevented: this is why the key is removed at once");
}

/// **The witness never names an entry that was rolled back.** The checkpoint
/// row is refused after the witness took its own, on the pass that writes the
/// key-change entry. The entry is committed by then, so the witness names a
/// head the chain holds, and the next pass signs it.
#[tokio::test(flavor = "multi_thread")]
async fn a_key_change_whose_signature_fails_is_signed_by_the_next_pass() {
    let pool = fresh("ordo_witness_key_change_fails").await;
    let w = Witness::new(pool.clone());
    let both = Ed25519Signer::from_seed("witness-key-2", &[72u8; 32])
        .with_earlier(vec![signer().verifier()]);
    append_n(&pool, 0..3).await;
    undo::sign_checkpoint(&pool, &space(), &signer(), Timestamp(600), &w)
        .await
        .expect("signed by the earlier key");

    for sql in [
        "CREATE OR REPLACE FUNCTION no_checkpoint() RETURNS trigger LANGUAGE plpgsql \
         AS $$ BEGIN RAISE EXCEPTION 'the disk is full'; END $$",
        "DROP TRIGGER IF EXISTS no_checkpoint ON \"$checkpoints\"",
        "CREATE TRIGGER no_checkpoint BEFORE INSERT ON \"$checkpoints\" \
         FOR EACH ROW EXECUTE FUNCTION no_checkpoint()",
    ] {
        pool.rows(sql).await.unwrap();
    }
    let e = undo::sign_checkpoint(&pool, &space(), &both, Timestamp(700), &w).await;
    pool.rows("DROP TRIGGER no_checkpoint ON \"$checkpoints\"")
        .await
        .unwrap();
    assert!(matches!(e, Err(undo::CheckpointFailure::Store(_))), "{e:?}");
    let seen = w.latest_checkpoint(&space()).await.unwrap().expect("a row");
    assert_eq!((seen.upto, seen.head), (4, hash_at(&pool, 3).await));

    let sid = space();
    let boot = || undo::continuity(Db::Pool(&pool), &w, &sid);
    assert!(matches!(boot().await.unwrap(), Continuity::Intact));
    let Ok(Checkpointed::Signed(cp)) =
        undo::sign_checkpoint(&pool, &space(), &both, Timestamp(701), &w).await
    else {
        panic!("the next pass signs")
    };
    assert_eq!(
        (cp.upto, cp.key_id.as_str()),
        (4, "witness-key-2"),
        "1 entry"
    );
    assert!(matches!(boot().await.unwrap(), Continuity::Intact));
}

/// Someone who can write to the database and holds no key appends an entry
/// that looks like ours and names a checkpoint of their own. Nothing is
/// signed over it, whatever its plain columns say, until the checkpoint it
/// names is stored and verifies under an accepted key.
#[tokio::test(flavor = "multi_thread")]
async fn a_forged_key_change_entry_is_never_signed_over() {
    let pool = fresh("ordo_witness_forged_entry").await;
    let w = Witness::new(pool.clone());
    append_n(&pool, 0..4).await;
    undo::sign_checkpoint(&pool, &space(), &signer(), Timestamp(600), &w)
        .await
        .expect("honest, at 4");
    append_n(&pool, 4..6).await;

    let (sid, ours) = (space(), signer());
    let stranger = Ed25519Signer::from_seed("stranger", &[9u8; 32]);
    let (head, at) = (hash_at(&pool, 2).await, Timestamp(601));
    let mut forged = group(7);
    forged.actor = Actor::System("checkpoint".into());
    forged.commands[0].entity = "$checkpoints".into();
    forged.commands[0].row_id = format!("3:{head}:601");
    append(&pool, &forged).await;

    let refused = |signer: Ed25519Signer| {
        let (pool, w) = (pool.clone(), w.clone());
        async move {
            let e = undo::sign_checkpoint(&pool, &space(), &signer, Timestamp(700), &w)
                .await
                .expect_err("nothing vouches for what it names");
            let said = e.to_string();
            assert!(
                matches!(
                    e,
                    undo::CheckpointFailure::WouldVouchForAnUnknownCheckpoint(_)
                ),
                "{said}"
            );
            assert!(said.contains("ORDO_CHECKPOINT_EARLIER_PUBKEYS"), "{said}");
        }
    };
    refused(signer()).await;
    // The plain column says otherwise, to be put right after the signature.
    pool.rows("UPDATE \"$commandlog\" SET \"actor\" = 'user:usr_7' WHERE \"idx\" = 6")
        .await
        .unwrap();
    refused(signer()).await;
    // The attestation signs the same bytes with the same key, so it asks the
    // same question, before its first record and after one.
    ordo_exec::cadence::ensure_tables(&pool).await.unwrap();
    pool.rows("DELETE FROM \"$attestations\"").await.unwrap();
    let policy = ordo_exec::cadence::LogPolicy::DEFAULT;
    let attest = || ordo_exec::cadence::attest_due(&pool, &sid, &ours, &policy, Timestamp(700));
    let ordo_exec::cadence::Attested::Refused { why } = attest().await.unwrap() else {
        panic!("attested over a forged entry")
    };
    assert!(why.contains("ordo restore --record"), "{why}");
    let why = undo::refusal(Db::Pool(&pool), &sid, &ours.verifier())
        .await
        .unwrap();
    assert!(why.is_some_and(|why| why.contains("ordo restore --record")));
    // A door's head pin is signed without that question, so it must count for
    // nothing where a checkpoint or an attestation is stored.
    let (head_7, pin_time) = (hash_at(&pool, 6).await, Checkpoint::PIN_TIME);
    let pin = Checkpoint {
        space: space(),
        upto: 7,
        head: head_7,
        at: pin_time,
        key_id: ours.key_id().into(),
        signature: ours.sign(&Checkpoint::signed_bytes(&sid, 7, head_7, pin_time)),
    };
    let tx = pool.begin().await.unwrap();
    tx.put_checkpoint(&pin).await.unwrap();
    tx.commit().await.unwrap();
    append(&pool, &group(8)).await;
    undo::sign_checkpoint(&pool, &sid, &ours, Timestamp(700), &w)
        .await
        .expect_err("a pin is no checkpoint");
    let columns = "\"space\", \"upto\", \"head\", \"at\", \"key_id\", \"signature\"";
    pool.rows(&format!(
        "INSERT INTO \"$attestations\" ({columns}) SELECT {columns} FROM \"$checkpoints\" \
         WHERE \"upto\" = 7"
    ))
    .await
    .unwrap();
    pool.rows("DELETE FROM \"$checkpoints\" WHERE \"upto\" = 7")
        .await
        .unwrap();
    let late = Timestamp(10_000_000);
    let after_pin = ordo_exec::cadence::attest_due(&pool, &sid, &ours, &policy, late).await;
    assert!(
        matches!(
            after_pin.unwrap(),
            ordo_exec::cadence::Attested::Refused { .. }
        ),
        "nor an attestation to go on from"
    );
    // Nor one anybody reads, and it does not keep the real one out.
    let series = || ordo_exec::cadence::attestations(&pool, &sid);
    assert!(series().await.unwrap().is_empty());
    let real = ordo_exec::cadence::Attestation {
        space: space(),
        upto: 7,
        head: head_7,
        at: Timestamp(700),
        key_id: pin.key_id.clone(),
        signature: ours.sign(&Checkpoint::signed_bytes(&sid, 7, head_7, Timestamp(700))),
    };
    assert!(real.verify(&ours.verifier()));
    let planted = ordo_exec::cadence::Attestation {
        at: pin_time,
        signature: pin.signature.clone(),
        ..real.clone()
    };
    assert!(!planted.verify(&ours.verifier()));
    ordo_exec::cadence::put_attestation(&pool, &real)
        .await
        .unwrap();
    assert_eq!(series().await.unwrap(), [real]);
    // Stored now, by a key nobody accepts.
    let cp = Checkpoint {
        space: space(),
        upto: 3,
        head,
        at,
        key_id: stranger.key_id().into(),
        signature: stranger.sign(&Checkpoint::signed_bytes(&space(), 3, head, at)),
    };
    let tx = pool.begin().await.unwrap();
    tx.put_checkpoint(&cp).await.unwrap();
    tx.commit().await.unwrap();
    refused(signer()).await;

    // The deployment owner says the key is theirs: then it is no forgery.
    let accepted = signer().with_earlier(vec![stranger.verifier()]);
    undo::sign_checkpoint(&pool, &space(), &accepted, Timestamp(701), &w)
        .await
        .expect("it verifies under an accepted key");
}

/// An honest entry whose plain columns were changed is found by its body, so
/// a pruned log does not get another on every signing.
#[tokio::test(flavor = "multi_thread")]
async fn a_hidden_key_change_entry_is_not_written_again() {
    let pool = fresh("ordo_witness_hidden_entry").await;
    let w = Witness::new(pool.clone());
    let both = Ed25519Signer::from_seed("witness-key-2", &[72u8; 32])
        .with_earlier(vec![signer().verifier()]);
    append_n(&pool, 0..3).await;
    undo::sign_checkpoint(&pool, &space(), &signer(), Timestamp(600), &w)
        .await
        .expect("at 3");
    append_n(&pool, 3..5).await;
    pool.rows("DELETE FROM \"$commandlog\" WHERE \"idx\" < 3")
        .await
        .unwrap();
    for (n, upto) in [(5, 6), (6, 7)] {
        let Ok(Checkpointed::Signed(cp)) =
            undo::sign_checkpoint(&pool, &space(), &both, Timestamp(700), &w).await
        else {
            panic!("signed")
        };
        assert_eq!(cp.upto, upto, "1 entry, at 5");
        pool.rows("UPDATE \"$commandlog\" SET \"actor\" = 'user:usr_1' WHERE \"idx\" = 5")
            .await
            .unwrap();
        append_n(&pool, n + 10..n + 11).await;
    }
}

/// A busy space: 300 entries land between the key-change entry and its
/// signature, in either log. The entry is found, so no signing writes another,
/// and the earlier key is not needed any more.
#[tokio::test(flavor = "multi_thread")]
async fn a_key_change_entry_is_found_whatever_was_written_before_its_signature() {
    use ordo_exec::secevent::{self, PgSecurityStore, SecurityLogTx};
    let pool = fresh("ordo_witness_busy_key_change").await;
    for table in ["$secevents", "$seccheckpoints"] {
        pool.rows(&format!("TRUNCATE \"{table}\"")).await.unwrap();
    }
    let w = Witness::new(pool.clone());
    let both = || {
        Ed25519Signer::from_seed("witness-key-2", &[72u8; 32])
            .with_earlier(vec![signer().verifier()])
    };
    let store = PgSecurityStore::new(pool.clone(), tokio::runtime::Handle::current());
    let scope = ordo_secevent::Scope::Space(space());
    let denied = |n: usize| {
        let (pool, scope) = (pool.clone(), scope.clone());
        async move {
            let entries: Vec<_> = (0..n)
                .map(|n| {
                    ordo_secevent::StreamEntry::single(
                        scope.clone(),
                        ordo_secevent::Subject::platform("busy"),
                        "board.card.move",
                        ordo_secevent::EventKind::CustodyAction {
                            action: format!("act-{n}"),
                        },
                        Timestamp(600),
                        ordo_secevent::correlation::mint(),
                    )
                })
                .collect();
            let tx = pool.begin().await.unwrap();
            tx.append_security_entries(&entries).await.unwrap();
            tx.commit().await.unwrap();
        }
    };
    let sign = |signer: Ed25519Signer, at: u64| {
        let (pool, w, store, scope) = (&pool, &w, &store, &scope);
        async move {
            let at = Timestamp(at);
            let one = undo::sign_checkpoint(pool, &space(), &signer, at, w).await;
            let two = secevent::checkpoint_scope(store, scope, &signer, at).await;
            (one.is_ok(), two.is_ok())
        }
    };
    append_n(&pool, 0..3).await;
    denied(3).await;
    assert_eq!(sign(signer(), 600).await, (true, true));
    append_n(&pool, 3..5).await;
    denied(2).await;
    // Both logs begin at the earlier key's checkpoint.
    for table in ["$commandlog", "$secevents"] {
        let cut = format!("DELETE FROM \"{table}\" WHERE \"idx\" < 3");
        pool.rows(&cut).await.unwrap();
    }

    pool.rows(
        "CREATE OR REPLACE FUNCTION no_checkpoint() RETURNS trigger LANGUAGE plpgsql \
         AS $$ BEGIN RAISE EXCEPTION 'the disk is full'; END $$",
    )
    .await
    .unwrap();
    for table in ["$checkpoints", "$seccheckpoints"] {
        pool.rows(&format!(
            "CREATE OR REPLACE TRIGGER no_checkpoint BEFORE INSERT ON \"{table}\" \
             FOR EACH ROW EXECUTE FUNCTION no_checkpoint()"
        ))
        .await
        .unwrap();
    }
    assert_eq!(sign(both(), 700).await, (false, false));
    for table in ["$checkpoints", "$seccheckpoints"] {
        pool.rows(&format!("DROP TRIGGER no_checkpoint ON \"{table}\""))
            .await
            .unwrap();
    }
    for n in 0..3 {
        append_n(&pool, 1_000 * (n + 1)..1_000 * (n + 1) + 300).await;
        denied(300).await;
        assert_eq!(sign(both(), 701 + n as u64).await, (true, true));
    }
    for sql in [
        "SELECT \"idx\" FROM \"$commandlog\" WHERE \"actor\" = 'system:checkpoint'",
        "SELECT \"idx\" FROM \"$secevents\" WHERE \"op\" = 'security-checkpoint-key-changed'",
    ] {
        let entries = pool.rows(sql).await.unwrap();
        assert_eq!(entries, [[Some("5".to_string())]], "{sql}");
    }
    let keys = both().verifier();
    let needs = undo::checkpoints_needing_another_key(Db::Pool(&pool), &space(), Some(&keys)).await;
    assert!(needs.unwrap().is_empty());
    let needs = secevent::markers_needing_another_key(&store, &scope, Some(&keys)).await;
    assert!(needs.unwrap().is_empty());
}

/// Time 0 is a head pin's. A checkpoint or an attestation signed by a clock
/// that stands there is refused, before anything is stored.
#[tokio::test(flavor = "multi_thread")]
async fn a_clock_at_the_epoch_signs_nothing() {
    let pool = fresh("ordo_witness_epoch_clock").await;
    let w = Witness::new(pool.clone());
    append_n(&pool, 0..2).await;
    let epoch = Checkpoint::PIN_TIME;
    let e = undo::sign_checkpoint(&pool, &space(), &signer(), epoch, &w)
        .await
        .expect_err("1970 is no time to sign at");
    assert!(matches!(e, undo::CheckpointFailure::ClockIsWrong), "{e}");
    assert!(e.to_string().contains("clock"), "{e}");
    ordo_exec::cadence::ensure_tables(&pool).await.unwrap();
    let policy = ordo_exec::cadence::LogPolicy::DEFAULT;
    let done = ordo_exec::cadence::attest_due(&pool, &space(), &signer(), &policy, epoch).await;
    assert!(
        matches!(done.unwrap(), ordo_exec::cadence::Attested::Refused { .. }),
        "nor to attest at"
    );
    undo::sign_checkpoint(&pool, &space(), &signer(), Timestamp(600), &w)
        .await
        .expect("nothing was left behind to stop it");
}
