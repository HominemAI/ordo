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
    Actor, CheckpointVerifier, Command, CommandGroup, CommandId, CommandKind, CorrelationId,
    Ed25519Signer, Image, SpaceId, Timestamp,
};
use ordo_conformance::Pg;
use ordo_exec::undo;
use ordo_exec::witness::Witness;
use ordo_exec::{CommandLogTx, Pool, PoolConfig};
use ordo_host::command_log_ops::{
    CommandLogOps, LogKeys, CHECKPOINT_KEYS, LOG_CONSUMERS, PRUNE_ACT, PRUNE_FLOOR, PRUNE_LOG,
};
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
        log_keys: Default::default(),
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

/// What each log's first row says of the looks.
fn states(rows: &[Value]) -> Vec<&str> {
    rows.iter().filter_map(|r| r["state"].as_str()).collect()
}

fn joined(now: &Ed25519Signer, earlier: &Ed25519Signer) -> ordo_commandlog::CheckpointVerifier {
    now.verifier().joined(vec![earlier.verifier()]).unwrap()
}

/// A changed key, from both logs of a quiet, pruned tenant still needing the
/// earlier one to that key being removed: the report names them, the workers'
/// first pass signs them, the report is clean, and the new key alone verifies
/// and prunes.
#[tokio::test(flavor = "multi_thread")]
async fn an_earlier_key_can_be_removed_once_the_workers_signed_every_log() {
    use ordo_exec::secevent::{self, PgSecurityStore};
    use ordo_host::supervisor::{Plan, Supervisor};
    use ordo_host::workers::{CommandlogCheckpoint, KeyChange, SecEventCheckpoint};
    use std::time::Duration;

    const DB: &str = "ordo_clo_key_change";
    let pool = tenant(DB).await;
    let space = SpaceId(TENANT.into());
    let scope = ordo_secevent::Scope::Space(space.clone());
    let sec = PgSecurityStore::new(pool.clone(), tokio::runtime::Handle::current());
    let ask = params(json!({ "tenant": TENANT }));
    let none = params(json!({}));

    // Pruned to the earlier key's checkpoint, then signed at the head by it.
    let (mut ops, _) = ops(&pool, true);
    ops.execute(PRUNE_LOG, HOME, &ask, OWNER)
        .await
        .expect("pruned to 4");
    let witness = Witness::new(pool.clone());
    undo::sign_checkpoint(&pool, &space, &signer(), Timestamp(2_001), &witness)
        .await
        .expect("signed at 6");
    let old_sec = Ed25519Signer::from_seed("sec-old", &[17u8; 32]);
    secevent::checkpoint_scope(&sec, &scope, &old_sec, Timestamp(2_001))
        .await
        .expect("signed");

    let new = Ed25519Signer::from_seed("chk-new", &[9u8; 32]);
    let new_sec = Ed25519Signer::from_seed("sec-new", &[19u8; 32]);
    ops.log_keys = LogKeys {
        earlier: vec![signer().verifier()],
        security_earlier: true,
        within: Duration::from_secs(30),
        command: Some(joined(&new, &signer())),
        security: Some(joined(&new_sec, &old_sec)),
    };
    // Nobody looked yet, which is not "nothing found".
    let report = ops
        .execute(CHECKPOINT_KEYS, HOME, &none, OWNER)
        .await
        .expect("a report");
    assert_eq!(states(&report.rows), ["never", "never"]);
    assert_eq!(report.rows.len(), 2, "{:?}", report.rows);
    let now = params(json!({ "tenant": TENANT, "fresh": true }));
    let report = ops
        .execute(CHECKPOINT_KEYS, HOME, &now, OWNER)
        .await
        .expect("a report");
    assert_eq!(states(&report.rows), ["fresh", "fresh"]);
    assert_eq!(
        report.rows[2..],
        [
            json!({ "log": "command", "space": TENANT, "keyId": "chk-log-ops", "position": 4 }),
            json!({ "log": "command", "space": TENANT, "keyId": "chk-log-ops", "position": 6 }),
            json!({ "log": "security", "space": TENANT, "keyId": "sec-old", "position": 1 }),
        ]
    );
    let e = ops
        .execute(CHECKPOINT_KEYS, TENANT, &none, OWNER)
        .await
        .expect_err("the deployment's own space alone");
    assert_eq!(e.code, ErrorCode::NotFound);

    // Out of time is no clean answer, and says what to set.
    ops.log_keys.within = Duration::ZERO;
    let report = ops
        .execute(CHECKPOINT_KEYS, HOME, &now, OWNER)
        .await
        .expect("a report");
    let said = format!("{:?}", report.rows);
    assert!(said.contains("ORDO_CHECKPOINT_KEYS_SECS"), "{said}");
    ops.log_keys.within = Duration::from_secs(30);

    // One id, one key: a caller's key does not hide the deployment's.
    let other = Ed25519Signer::from_seed("chk-log-ops", &[99u8; 32]).verifier();
    let shadow = params(json!({
        "tenant": TENANT, "keyId": "chk-log-ops", "publicKey": other.public_hex(),
    }));
    let e = ops
        .execute(PRUNE_LOG, HOME, &shadow, OWNER)
        .await
        .expect_err("two keys under one id");
    assert!(e.message.contains("two different public keys"), "{e:?}");

    // Every checkpoint and entry of the earlier key's time, as stored.
    let old_rows = || {
        let pool = pool.clone();
        async move {
            let mut all = Vec::new();
            for sql in [
                "SELECT c::text FROM \"$checkpoints\" c WHERE \"key_id\" = 'chk-log-ops' ORDER BY \"upto\"",
                "SELECT c::text FROM \"$chainwitness\" c WHERE \"key_id\" = 'chk-log-ops' ORDER BY \"upto\"",
                "SELECT c::text FROM \"$commandlog\" c WHERE \"idx\" < 6 ORDER BY \"idx\"",
                "SELECT c::text FROM \"$seccheckpoints\" c WHERE \"key_id\" = 'sec-old' ORDER BY \"upto\"",
                "SELECT c::text FROM \"$secevents\" c WHERE \"idx\" < 1 ORDER BY \"idx\"",
            ] {
                all.push(pool.rows(sql).await.unwrap());
            }
            all
        }
    };
    let before = old_rows().await;
    let counts: Vec<usize> = before.iter().map(Vec::len).collect();
    assert_eq!(counts, [2, 2, 2, 1, 1]);

    // The workers, with neither schedule due.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let hour = Duration::from_secs(3600);
    secevent::register_checkpoint_schedule(&pool, hour, now)
        .await
        .expect("schedule");
    let tx = pool.begin().await.unwrap();
    tx.schedule(ordo_exec::cadence::CHECKPOINT_SCHEDULE, now + 3600)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let home = ordo_crypto::SpaceId(HOME.into());
    let keys: Arc<dyn ordo_crypto::KeyProvider> =
        Arc::new(ordo_crypto::TestProvider::with_space(HOME));
    let metrics = Arc::new(ordo_host::metrics::Metrics::new());
    let sup = Supervisor::start(
        pool.clone(),
        keys.clone(),
        ordo_host::deploy::Deployment::empty(home.clone(), pool.clone(), keys).expect("empty"),
        metrics.clone(),
        home,
        PoolConfig {
            db: DB.into(),
            ..PoolConfig::from_env()
        },
        Plan {
            workers: vec![
                Arc::new(CommandlogCheckpoint {
                    signer: Arc::new(
                        Ed25519Signer::from_seed("chk-new", &[9u8; 32])
                            .with_earlier(vec![signer().verifier()]),
                    ),
                    policy: ordo_exec::cadence::LogPolicy::DEFAULT,
                    witness,
                    pools: Arc::new(ordo_exec::route::SinglePool::new(pool.clone())),
                    key_change: KeyChange::new(Duration::ZERO, hour, 2),
                }),
                Arc::new(SecEventCheckpoint {
                    checkpointer: ordo_host::secdrain::Checkpointer::new(
                        pool.clone(),
                        metrics,
                        Arc::new(ordo_host::secdrain::DrainHealth::default()),
                        Arc::new(
                            Ed25519Signer::from_seed("sec-new", &[19u8; 32])
                                .with_earlier(vec![old_sec.verifier()]),
                        ),
                        hour,
                    ),
                    tick: Duration::from_millis(50),
                }),
            ],
            ..Plan::default()
        },
    )
    .await
    .expect("starts");
    let mut left = vec![Value::Null];
    for _ in 0..200 {
        left = ops
            .execute(CHECKPOINT_KEYS, HOME, &none, OWNER)
            .await
            .expect("a report")
            .rows;
        if states(&left) == ["complete", "complete"] && left.len() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let health = sup.health();
    sup.shutdown(Duration::from_secs(5)).await;
    assert_eq!(
        states(&left),
        ["complete", "complete"],
        "{left:?}: {health}"
    );
    assert_eq!(left.len(), 2, "{left:?}: {health}");
    // It stands once the earlier keys are out of the settings, and not for
    // another current key.
    ops.log_keys.command = Some(new.verifier());
    ops.log_keys.security = Some(signer().verifier());
    let after = ops.execute(CHECKPOINT_KEYS, HOME, &none, OWNER).await;
    assert_eq!(states(&after.unwrap().rows), ["complete", "never"]);

    assert_eq!(old_rows().await, before, "nothing old is signed again");
    // 1 entry, which names both checkpoints, and 1 signature over it.
    let after = pool
        .rows("SELECT \"idx\", \"actor\" FROM \"$commandlog\" WHERE \"idx\" >= 6")
        .await
        .unwrap();
    assert_eq!(
        after,
        [[Some("6".to_string()), Some("system:checkpoint".to_string())]]
    );

    // The earlier keys are gone. The security stream says when, once.
    undo::choose_anchor(undo::Db::Pool(&pool), &space, Some(&new.verifier()))
        .await
        .expect("the command log verifies");
    let audit = secevent::audit_stream(&sec, &scope, Some(&new_sec.verifier()))
        .await
        .expect("read");
    assert_eq!((audit.failure, audit.end), (None, 2));

    append(&pool, 6, 8).await;
    undo::sign_checkpoint(
        &pool,
        &space,
        &new,
        Timestamp(2_002),
        &Witness::new(pool.clone()),
    )
    .await
    .expect("signs on");
    append(&pool, 8, 9).await;
    ops.verifier = Some(new.verifier());
    let cut = ops
        .execute(PRUNE_LOG, HOME, &ask, OWNER)
        .await
        .expect("prunes a log that began at the earlier key's checkpoint");
    assert_eq!(cut.rows[0]["pruned"], true, "{:?}", cut.rows);
}

/// With 1 key and no earlier one nothing is looked for and nothing is kept. A
/// log that is refused a signature is named whatever its keys, and another key
/// under the current one's id is not the current key.
#[tokio::test(flavor = "multi_thread")]
async fn the_key_report_names_a_refusing_log_and_a_reused_id() {
    use ordo_host::key_needs::{KeyChange, Log, Signing};
    let pool = tenant("ordo_clo_key_report").await;
    let (mut ops, _) = ops(&pool, true);
    let now = params(json!({ "tenant": TENANT, "fresh": true }));
    let report = |ops: CommandLogOps| {
        let now = now.clone();
        async move {
            let rows = ops.execute(CHECKPOINT_KEYS, HOME, &now, OWNER).await;
            (ops, rows.expect("a report").rows.split_off(2))
        }
    };
    let hour = std::time::Duration::from_secs(3600);
    for log in [Log::Command, Log::Security] {
        let keys = &signer().verifier();
        let signing = Signing::Nothing { log, keys };
        let round = KeyChange::new(hour, hour, 1)
            .round(
                &pool,
                ops.pools.as_ref(),
                signing,
                NOW,
                std::future::pending(),
            )
            .await
            .expect("no error");
        assert_eq!(round.looked, 0, "{log:?}");
    }
    let kept = "SELECT to_regclass('\"$keylooks\"') IS NULL";
    assert_eq!(pool.rows(kept).await.unwrap()[0][0].as_deref(), Some("t"));

    ops.log_keys.command = Some(signer().verifier());
    let unlisted = ops
        .execute(CHECKPOINT_KEYS, HOME, &params(json!({})), OWNER)
        .await;
    let unlisted = unlisted.expect("a report").rows;
    let unlisted = states(&unlisted);
    assert_eq!(unlisted, ["nothingListed", "nothingListed"]);
    let (mut ops, rows) = report(ops).await;
    assert!(rows.is_empty(), "{rows:?}");

    let reused = Ed25519Signer::from_seed("chk-log-ops", &[99u8; 32]);
    ops.log_keys.command = Some(reused.verifier());
    let (mut ops, rows) = report(ops).await;
    assert_eq!(rows[0]["keyId"], "chk-log-ops", "{rows:?}");
    assert_eq!(rows[0]["position"], 4, "{rows:?}");

    let mut forged = group(6);
    forged.actor = Actor::System("checkpoint".into());
    forged.commands[0].entity = "$checkpoints".into();
    forged.commands[0].row_id = format!("2:{}:1", ordo_commandlog::ChainHash::GENESIS);
    let tx = pool.begin().await.unwrap();
    tx.append_group(&forged).await.unwrap();
    tx.commit().await.unwrap();
    ops.log_keys.command = Some(signer().verifier());
    let (_, rows) = report(ops).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["space"], TENANT);
    let why = rows[0]["refused"].as_str().expect("a reason");
    assert!(why.contains("ordo restore --record"), "{why}");
}

/// 60 tenants: no look is made twice for a server that stops and another that
/// goes on, an unfinished pass is not a clean one, and what was found comes in
/// pages, or for 1 tenant.
#[tokio::test(flavor = "multi_thread")]
async fn the_looks_go_on_where_they_stopped_and_the_report_says_how_far_they_are() {
    use ordo_host::key_needs::{kept, KeyChange, Log, Page, Reach, Signing};
    use std::time::Duration;
    let pool = tenant("ordo_clo_key_looks").await;
    let (ops, _) = ops(&pool, true);
    ordo_exec::spacedb::ensure_table(&pool).await.unwrap();
    // Each in a database of its own by name, all of them this one: a log that
    // needs a key is found in each.
    pool.rows(
        "INSERT INTO \"$spacedb\" SELECT 'spc_' || n, 'h', 1, 'u', 'd' || n, 'c', 'platform', 0, 'x' \
         FROM generate_series(1, 60) n",
    )
    .await
    .unwrap();
    let new = Ed25519Signer::from_seed("chk-new", &[9u8; 32]);
    let keys = joined(&new, &signer());
    let signing = Signing::Nothing {
        log: Log::Command,
        keys: &keys,
    };
    let round = |pause: u64, now: u64, stop: u64| {
        let (pool, pools) = (pool.clone(), ops.pools.clone());
        async move {
            let change =
                KeyChange::new(Duration::from_millis(pause), Duration::from_secs(3_600), 2);
            let stop = tokio::time::sleep(Duration::from_millis(stop));
            let done = change
                .round(&pool, pools.as_ref(), signing, now, stop)
                .await;
            done.expect("a round")
        }
    };
    let all = Page {
        limit: 50,
        ..Page::default()
    };
    let first = round(100, NOW, 1_000).await;
    assert!(
        first.stopped && first.looked > 0 && first.looked < 61,
        "{first:?}"
    );
    let (reach, _) = kept(&pool, Log::Command, Some(&keys), all).await.unwrap();
    assert!(
        matches!(reach, Some(Reach::Underway { left: 1.. })),
        "{reach:?}"
    );

    let rest = round(0, NOW + 5, 60_000).await;
    assert!(!rest.stopped && !rest.more, "{rest:?}");
    // Those under way at the stop are looked at again, 1 for each lane.
    let total = first.looked + rest.looked;
    assert!((61..=63).contains(&total), "{total}");
    assert!(rest.said.len() <= 12, "{:?}", rest.said);
    assert_eq!(round(0, NOW + 6, 60_000).await.looked, 0);

    let (reach, found) = kept(&pool, Log::Command, Some(&keys), all).await.unwrap();
    assert!(matches!(reach, Some(Reach::Complete { .. })), "{reach:?}");
    assert_eq!(found.len(), 50);
    let next = Page {
        after: found[49].0,
        ..all
    };
    let (reach, found) = kept(&pool, Log::Command, Some(&keys), next).await.unwrap();
    assert_eq!((reach, found.len()), (None, 11), "the first page said it");
    let one = Page {
        space: Some("spc_7"),
        ..all
    };
    let (reach, found) = kept(&pool, Log::Command, Some(&keys), one).await.unwrap();
    assert!(matches!(reach, Some(Reach::Complete { .. })), "{reach:?}");
    assert!(found.is_empty(), "its own log needs none: {found:?}");

    // A tenant attached since has no row yet, and is one left to look at.
    pool.rows(
        "INSERT INTO \"$spacedb\" VALUES ('spc_new', 'h', 1, 'u', 'new', 'c', 'platform', 0, 'x')",
    )
    .await
    .unwrap();
    let reached = |space: Option<&'static str>, keys: CheckpointVerifier| {
        let pool = pool.clone();
        async move {
            let page = Page {
                limit: 50,
                space,
                ..Page::default()
            };
            kept(&pool, Log::Command, Some(&keys), page)
                .await
                .unwrap()
                .0
                .expect("a first page")
        }
    };
    let left = |left: u64| Reach::Underway { left };
    assert_eq!(reached(None, keys.clone()).await, left(1));
    assert_eq!(reached(Some("spc_new"), keys.clone()).await, left(1));
    let seven = reached(Some("spc_7"), keys.clone()).await;
    assert!(matches!(seven, Reach::Complete { .. }), "{seven:?}");
    assert_eq!(round(0, NOW + 70, 60_000).await.looked, 1);
    let all_done = reached(None, keys.clone()).await;
    assert!(matches!(all_done, Reach::Complete { .. }), "{all_done:?}");

    // A recorded restore has the tenant's database looked at at once, and the
    // report is not clean until it was.
    let spc_7 = ordo_crypto::SpaceId("spc_7".into());
    let marked = ordo_exec::key_looks::look_again(&pool, &spc_7).await;
    assert!(marked.unwrap());
    assert_eq!(reached(Some("spc_7"), keys.clone()).await, left(1));
    let recorded = undo::record_restore(
        &pool,
        &Witness::new(pool.clone()),
        &SpaceId(TENANT.into()),
        undo::RestoreRecord {
            operator: "ada".into(),
            source: ordo_commandlog::RestoreSource::Pitr { at: Timestamp(1) },
            pre_restore_head: None,
            again: false,
            restored_from: None,
        },
    )
    .await
    .expect("recorded");
    assert_eq!(recorded.looked_again, Some(true));
    assert_eq!(reached(None, keys.clone()).await, left(2));
    let stopped = reached(None, new.verifier()).await;
    assert_eq!(stopped, Reach::Stopped { left: 2 }, "no earlier key listed");
    assert_eq!(round(0, NOW + 71, 60_000).await.looked, 2);
    let all_done = reached(None, new.verifier()).await;
    assert!(matches!(all_done, Reach::Complete { .. }), "{all_done:?}");

    // What still needs a key is tried again after the setting's hour.
    assert_eq!(round(0, NOW + 3_800, 60_000).await.looked, 62);
    // Another list of keys starts a pass of its own.
    let more = keys.clone().with_earlier(vec![
        signer().verifier(),
        Ed25519Signer::from_seed("chk-older", &[3u8; 32]).verifier(),
    ]);
    let (reach, found) = kept(&pool, Log::Command, Some(&more), all).await.unwrap();
    assert_eq!((reach, found.len()), (Some(Reach::Never), 0));
}
