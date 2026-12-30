//! The deployment owner's ops over a tenant's command log
//! (`command_log_ops`): which key a prune is checked with, what a prune
//! leaves on the record, and where the ops answer. What the commands print,
//! and the door's own refusals, are `ordo-cli/tests/triggers.rs` and
//! `operator.rs`.
//!
//! Needs the conformance cluster (`scripts/conformance-pg.sh start`).

use std::sync::Arc;

use ordo_api::{BoundParams, ErrorCode};
use ordo_commandlog::{
    Actor, Command, CommandGroup, CommandId, CommandKind, CorrelationId, Ed25519Signer, Image,
    SpaceId, Timestamp,
};
use ordo_conformance::Pg;
use ordo_exec::undo;
use ordo_exec::witness::Witness;
use ordo_exec::{CommandLogTx, Pool, PoolConfig};
use ordo_host::command_log_ops::{CommandLogOps, LOG_CONSUMERS, PRUNE_ACT, PRUNE_FLOOR, PRUNE_LOG};
use ordo_host::tenants;
use ordo_secevent::Recorder;
use serde_json::{json, Value};

const HOME: &str = "home";
const TENANT: &str = "spc_log_ops";
const OWNER: &str = "usr_owner";
/// Long past the undo horizon of every entry here.
const NOW: u64 = 10_000_000_000;

fn signer() -> Ed25519Signer {
    Ed25519Signer::from_seed("chk-log-ops", &[7u8; 32])
}

fn group(n: u64) -> CommandGroup {
    CommandGroup {
        correlation: CorrelationId(format!("cg_{n}")),
        actor: Actor::User("usr_ada".into()),
        commands: vec![Command {
            id: CommandId(format!("cmd_{n}")),
            space: SpaceId(TENANT.into()),
            entity: "tasks".into(),
            row_id: format!("task_{n}"),
            kind: CommandKind::Create,
            before: None,
            after: Some(Image::new()),
            at: Timestamp(1_000 + n),
        }],
        owner_administration: false,
        backfill: None,
        restored_unverified: false,
        restore: None,
    }
}

async fn append(pool: &Pool, from: u64, to: u64) {
    for n in from..to {
        let tx = pool.begin().await.unwrap();
        tx.append_group(&group(n)).await.expect("append");
        tx.commit().await.unwrap();
    }
}

/// A tenant with 6 entries, signed at 4.
async fn tenant(db: &str) -> Pool {
    let admin = Pg {
        db: "postgres".into(),
        ..Pg::default()
    };
    let _ = admin.exec(&format!("DROP DATABASE IF EXISTS {db} WITH (FORCE)"));
    admin
        .exec(&format!("CREATE DATABASE {db}"))
        .expect("created");
    let pool = Pool::connect(PoolConfig {
        db: db.to_string(),
        size: 3,
        ..PoolConfig::from_env()
    })
    .await
    .expect("pool");
    pool.ensure_platform_tables().await.expect("tables");
    tenants::ensure_table(&pool).await.expect("tenants");
    tenants::reserve(&pool, TENANT, "Log ops", "usr_ada", 1, None)
        .await
        .expect("reserved");
    append(&pool, 0, 4).await;
    let witness = Witness::new(pool.clone());
    witness.ensure_table().await.expect("witness");
    undo::sign_checkpoint(
        &pool,
        &SpaceId(TENANT.into()),
        &signer(),
        Timestamp(2_000),
        &witness,
    )
    .await
    .expect("signed");
    append(&pool, 4, 6).await;
    pool
}

/// The spaces of a deployment whose program the tests here never reach.
/// Reverts do, and are in `revert_door.rs`.
fn unread_spaces(pool: &Pool) -> Arc<ordo_host::spaces::Spaces> {
    use ordo_conformance::RunOnPsql;
    let f = Arc::new(ordo_conformance::Fixture::load().expect("fixture"));
    let exec = ordo_exec::Executor {
        pool: pool.clone(),
        schema: f.schema.clone(),
        registry: f.registry.clone(),
        keys: f.keys.clone(),
        space: ordo_conformance::fixture_space(),
    };
    let deployment = ordo_host::platform_ops::pinned_with_platform_ops(
        "command-log-ops-test",
        f,
        exec,
        ordo_host::platform_ops::specs(),
    )
    .expect("pinned");
    ordo_host::spaces::Spaces::new(deployment)
}

fn ops(pool: &Pool, with_key: bool) -> (CommandLogOps, Arc<Recorder>) {
    let stream = Arc::new(Recorder::default());
    let ops = CommandLogOps {
        control: pool.clone(),
        pools: Arc::new(ordo_exec::route::SinglePool::new(pool.clone())),
        home: HOME.into(),
        served: Arc::new(|_: &str| None),
        spaces: unread_spaces(pool),
        pipeline: None,
        verifier: with_key.then(|| signer().verifier()),
        stream: Some(stream.clone()),
        now: Arc::new(|| NOW),
    };
    (ops, stream)
}

fn params(v: Value) -> BoundParams {
    BoundParams(v.as_object().expect("an object").clone())
}

fn records(stream: &Recorder) -> String {
    format!("{:?}", stream.drain_all(Timestamp(NOW + NOW)))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_prune_is_checked_with_a_key_and_leaves_a_record() {
    let pool = tenant("ordo_clo_prune").await;
    let (keyless, stream) = ops(&pool, false);
    let ask = params(json!({ "tenant": TENANT }));

    // Where it would cut needs no key, and changes nothing.
    let floor = keyless
        .execute(PRUNE_FLOOR, HOME, &ask, OWNER)
        .await
        .expect("a floor");
    assert_eq!(floor.rows[0]["floor"]["position"], 4, "{:?}", floor.rows);
    assert_eq!(
        floor.rows[0]["heldBy"].as_str().map(|h| h.contains("tail")),
        Some(true)
    );

    // No key anywhere: refused, naming both ways to give one.
    let e = keyless
        .execute(PRUNE_LOG, HOME, &ask, OWNER)
        .await
        .expect_err("no key");
    assert_eq!(e.code, ErrorCode::TenantRefused);
    for named in ["ORDO_CHECKPOINT_PUBKEY", "$publicKey", "--dry-run"] {
        assert!(e.message.contains(named), "{}", e.message);
    }
    let half = params(json!({ "tenant": TENANT, "keyId": "chk-log-ops" }));
    let e = keyless
        .execute(PRUNE_LOG, HOME, &half, OWNER)
        .await
        .expect_err("half a key");
    assert_eq!(e.code, ErrorCode::InvalidParam);
    assert!(!records(&stream).contains(PRUNE_ACT), "nothing was tried");

    // A key that did not sign the cut point: refused, and on the record.
    let other = Ed25519Signer::from_seed("chk-log-ops", &[8u8; 32]);
    let wrong = params(json!({
        "tenant": TENANT, "keyId": "chk-log-ops",
        "publicKey": other.verifier().public_hex(),
    }));
    let e = keyless
        .execute(PRUNE_LOG, HOME, &wrong, OWNER)
        .await
        .expect_err("another key");
    assert_eq!(e.code, ErrorCode::TenantRefused);
    assert!(records(&stream).contains("result=refused"));

    // The deployment's own key, given by nobody. The delete and the
    // tenant's record are 1 transaction: with nowhere to write the record,
    // nothing is deleted.
    let (keyed, stream) = ops(&pool, true);
    let count = |table: &'static str| {
        let pool = pool.clone();
        async move {
            let sql = format!("SELECT count(*) FROM \"{table}\"");
            pool.rows(&sql).await.unwrap()[0][0].clone().unwrap()
        }
    };
    let kept = count("$commandlog").await;
    let rename = |from: &str, to: &str| format!("ALTER TABLE \"{from}\" RENAME TO \"{to}\"");
    pool.rows(&rename("$secevents", "$secevents_away"))
        .await
        .unwrap();
    let e = keyed.execute(PRUNE_LOG, HOME, &ask, OWNER).await;
    pool.rows(&rename("$secevents_away", "$secevents"))
        .await
        .unwrap();
    e.expect_err("no record, no prune");
    assert_eq!(count("$commandlog").await, kept);
    assert!(records(&stream).contains("result=failed"));
    pool.rows("DELETE FROM \"$secevents\"").await.unwrap();
    let done = keyed
        .execute(PRUNE_LOG, HOME, &ask, OWNER)
        .await
        .expect("pruned");
    assert_eq!(done.rows[0]["pruned"], true, "{:?}", done.rows);
    assert_eq!(done.rows[0]["entries"], 4);
    assert_eq!(done.rows[0]["verifiableFrom"], 4);
    assert_eq!(
        count("$secevents").await,
        "1",
        "stored in the tenant's stream"
    );
    let text = records(&stream);
    for part in [
        PRUNE_ACT,
        OWNER,
        "space=spc_log_ops key=chk-log-ops entries=4 below=4 result=pruned",
    ] {
        assert!(text.contains(part), "{part}: {text}");
    }
    let again = keyed
        .execute(PRUNE_LOG, HOME, &ask, OWNER)
        .await
        .expect("nothing left");
    assert_eq!(again.rows[0]["pruned"], false, "{:?}", again.rows);
}

/// The deployment's own space alone, and only a tenant that is there.
#[tokio::test(flavor = "multi_thread")]
async fn the_ops_answer_at_home_about_a_tenant_that_is_there() {
    let pool = tenant("ordo_clo_where").await;
    let (ops, _) = ops(&pool, true);
    let ask = params(json!({ "tenant": TENANT }));
    let e = ops
        .execute(LOG_CONSUMERS, TENANT, &ask, OWNER)
        .await
        .expect_err("a tenant's space");
    assert_eq!(e.code, ErrorCode::NotFound);

    ops.execute(
        LOG_CONSUMERS,
        HOME,
        &params(json!({ "tenant": HOME })),
        OWNER,
    )
    .await
    .expect("the deployment's own log");
    pool.rows(&format!(
        "UPDATE \"$spaces\" SET \"state\" = 'deleted' WHERE \"$space\" = '{TENANT}'"
    ))
    .await
    .expect("deleted");
    for name in [PRUNE_LOG, LOG_CONSUMERS] {
        let e = ops
            .execute(name, HOME, &ask, OWNER)
            .await
            .expect_err("a deleted tenant");
        assert_eq!(e.code, ErrorCode::NotFound, "{name}: {}", e.message);
    }
}
