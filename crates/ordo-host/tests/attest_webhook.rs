//! Attestation layers 2 and 4, end to end, against a real database and a
//! real TLS listener.
//!
//! Every property here is about something *not* happening, which is why it
//! needs a test rather than a reading:
//!
//! - a delivery that lands does so **once**, and the receiver can
//!   authenticate it with the secret they were shown at grant;
//! - a destination the platform rewrote in the database is **refused**, on
//!   its first attempt, and the receiver never hears from it;
//! - a destination that resolves inside the perimeter is refused before a
//!   socket is opened, and does not retry;
//! - a chain proof exported here verifies under a binary that cannot reach
//!   this database — and stops verifying the moment a link is changed;
//! - the proof and the export bundle agree on the encoding of the three
//!   fields they share.
//!
//! Needs the conformance cluster (`scripts/conformance-pg.sh start`).

use ordo_exec::CommandLogTx;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use ordo_commandlog::{
    Actor, Command, CommandGroup, CommandId, CommandKind, CorrelationId, Ed25519Signer, Image,
    Signer, SpaceId, Timestamp, Value,
};
use ordo_egress::{DenyList, TlsRoots};
use ordo_exec::cadence::{self, Attested, LogPolicy};
use ordo_exec::route::{AttachedPools, Installed, PoolResolver, Resolving, Targets};
use ordo_exec::webhook::{self, AttestSink};
use ordo_exec::{Pool, PoolConfig};
use ordo_host::attestdrain::{run_pass, run_pass_until, DeliveryConfig, DeliveryHealth};
use ordo_host::metrics::Metrics;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_rustls::TlsAcceptor;

const CA: &[u8] = include_bytes!("fixture/ca.der");
/// A leaf for `localhost`, signed by the test CA above.
///
/// `localhost` rather than a made-up name because the destination has to
/// **resolve**: `resolve_and_pin` refuses an unresolvable host, correctly, and
/// RFC 2606 guarantees `.invalid` never resolves. So the suite points the sink
/// at `localhost`, permits loopback in the deny list (feature-gated, tests
/// only, loopback and never link-local), and leaves certificate validation
/// fully on with the CA as the anchor. Nothing about pin 1 is relaxed — the
/// handshake really validates the chain and really checks the name, which is
/// proved by `a_certificate_for_another_name_is_refused` below.
const LEAF: &[u8] = include_bytes!("fixture/localhost.der");
const LEAF_KEY: &[u8] = include_bytes!("fixture/localhost-key.der");

// ── database ──────────────────────────────────────────────────────────────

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
    cadence::ensure_tables(&pool).await.expect("$attestations");
    webhook::ensure_tables(&pool).await.expect("$attestsinks");
    for t in [
        "$commandlog",
        "$checkpoints",
        "$attestations",
        "$attestsinks",
        "$attestdeliveries",
        "$attestdeadletters",
        "$schedules",
    ] {
        pool.rows(&format!("DELETE FROM \"{t}\"")).await.unwrap();
    }
    pool
}

fn space() -> SpaceId {
    SpaceId("spc_att".into())
}

fn chain_signer() -> Ed25519Signer {
    Ed25519Signer::from_seed("chain-key-2026", &[9u8; 32])
}

fn owner() -> Ed25519Signer {
    Ed25519Signer::from_seed("owner-key-2026", &[23u8; 32])
}

fn group_at(n: usize, at: u64) -> CommandGroup {
    group_of(&space(), n, at)
}

fn group_of(space: &SpaceId, n: usize, at: u64) -> CommandGroup {
    let mut after: Image = Image::new();
    after.insert("title".into(), Value::Text(format!("t{n}")));
    CommandGroup {
        correlation: CorrelationId(format!("cg_{n}")),
        actor: Actor::User(format!("usr_{n}")),
        commands: vec![Command {
            id: CommandId(format!("cmd_{n}")),
            space: space.clone(),
            entity: "task".into(),
            row_id: format!("tsk_{n}"),
            kind: CommandKind::Create,
            before: None,
            after: Some(after),
            at: Timestamp(at),
        }],
        owner_administration: false,
        backfill: None,
        restored_unverified: false,
        restore: None,
    }
}

async fn append_n(pool: &Pool, n: usize, base: u64) {
    for i in 0..n {
        let tx = pool.begin().await.unwrap();
        tx.append_group(&group_at(i, base + i as u64))
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }
}

/// Append some history and sign one attestation over it.
async fn attest(pool: &Pool, now: u64) -> u64 {
    append_n(pool, 4, 1_757_000_000).await;
    match cadence::attest_due(
        pool,
        &space(),
        &chain_signer(),
        &LogPolicy::DEFAULT,
        Timestamp(now),
    )
    .await
    .expect("attest")
    {
        Attested::Signed(a) => a.upto,
        other => panic!("expected a signed attestation, got {other:?}"),
    }
}

// ── the listener ──────────────────────────────────────────────────────────

#[derive(Debug)]
struct Seen {
    head: String,
    body: Vec<u8>,
}

impl Seen {
    fn header(&self, name: &str) -> Option<String> {
        self.head
            .lines()
            .find_map(|l| l.strip_prefix(&format!("{name}: ")))
            .map(str::to_string)
    }
}

const OK: &str = "HTTP/1.1 204 No Content\r\ncontent-length: 0\r\n\r\n";

async fn listener(response: &'static str) -> (SocketAddr, mpsc::Receiver<Seen>) {
    let (at, rx, _) = listener_answering(move |_| response, Duration::ZERO).await;
    (at, rx)
}

/// A receiver that takes `takes` over each request and answers the one
/// numbered `n`, from 0, with `answer(n)`. Answers too how many were open
/// together at most.
async fn listener_answering(
    answer: impl Fn(usize) -> &'static str + Send + Sync + 'static,
    takes: Duration,
) -> (
    SocketAddr,
    mpsc::Receiver<Seen>,
    Arc<std::sync::atomic::AtomicUsize>,
) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let cert = rustls::pki_types::CertificateDer::from(LEAF.to_vec());
    let key = rustls::pki_types::PrivateKeyDer::try_from(LEAF_KEY.to_vec()).expect("key");
    let cfg = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)
        .expect("server config");
    let acceptor = TlsAcceptor::from(Arc::new(cfg));
    // Bound where the delivery will connect. The sink names `localhost`,
    // which answers both loopbacks in an order the resolver does not promise,
    // and the egress client pins the first address it is given; binding
    // `127.0.0.1` passed only while `127.0.0.1` came first. Asking the same
    // resolver the same question makes the receiver and the pin agree.
    let first = tokio::net::lookup_host("localhost:0")
        .await
        .expect("localhost resolves")
        .next()
        .expect("to at least one address");
    let tcp = TcpListener::bind((first.ip(), 0)).await.expect("bind");
    let addr = tcp.local_addr().unwrap();
    let (tx, rx) = mpsc::channel(8);
    let most = Arc::new(AtomicUsize::new(0));
    let (seen_most, open) = (most.clone(), Arc::new(AtomicUsize::new(0)));
    let (answer, asked) = (Arc::new(answer), Arc::new(AtomicUsize::new(0)));
    tokio::spawn(async move {
        while let Ok((sock, _)) = tcp.accept().await {
            let acceptor = acceptor.clone();
            let tx = tx.clone();
            let (answer, asked) = (answer.clone(), asked.clone());
            let (most, open) = (seen_most.clone(), open.clone());
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(sock).await else {
                    return;
                };
                most.fetch_max(open.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                let mut n = 0;
                if let Ok(seen) = read_request(&mut tls).await {
                    n = asked.fetch_add(1, Ordering::SeqCst);
                    let _ = tx.send(seen).await;
                }
                tokio::time::sleep(takes).await;
                open.fetch_sub(1, Ordering::SeqCst);
                let _ = tls.write_all(answer(n).as_bytes()).await;
                let _ = tls.flush().await;
                let _ = tls.shutdown().await;
            });
        }
    });
    (addr, rx, most)
}

async fn read_request<S>(s: &mut S) -> io::Result<Seen>
where
    S: tokio::io::AsyncRead + Unpin,
{
    let mut buf = Vec::new();
    let mut chunk = [0u8; 2048];
    let end = loop {
        let n = s.read(&mut chunk).await?;
        if n == 0 {
            return Err(io::Error::other("closed"));
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i;
        }
    };
    let head = String::from_utf8_lossy(&buf[..end]).to_string();
    let want: usize = head
        .lines()
        .find_map(|l| l.strip_prefix("content-length: "))
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let mut body = buf[end + 4..].to_vec();
    while body.len() < want {
        let n = s.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    Ok(Seen { head, body })
}

// ── wiring ────────────────────────────────────────────────────────────────

/// For a deployment of one space: a delivery that looked for a tenant's
/// database would be a fault.
struct NoTenants;

impl PoolResolver for NoTenants {
    fn resolve<'a>(&'a self, space: &'a ordo_crypto::SpaceId) -> Resolving<'a> {
        let space = space.0.clone();
        Box::pin(async move { Err(ordo_exec::PoolError::db(format!("no tenant {space}"))) })
    }
    fn targets<'a>(&'a self) -> Targets<'a> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

/// The worker's configuration: a real trust anchor, a real timeout, and a
/// deny list that permits loopback and nothing else.
fn config(space: SpaceId) -> DeliveryConfig {
    DeliveryConfig {
        tick: Duration::from_millis(10),
        timeout: Duration::from_secs(5),
        database_wait: Duration::from_secs(2),
        at_once: 16,
        per_space: 1,
        away: webhook::AwayWait {
            retry_max: 900,
            give_up_after: 3600,
        },
        space,
        // Every space these tests name but a tenant's is in the one database.
        pools: Arc::new(NoTenants),
        policy: LogPolicy::DEFAULT,
        deny: DenyList::categories_only().permitting_loopback_for_tests(),
        roots: TlsRoots::custom(&[CA.to_vec()]).expect("anchor"),
    }
}

fn secret_hex() -> String {
    "00112233445566778899aabbccddeeff".to_string()
}

/// Register a sink the owner really signed, pointing at `url`.
async fn register(pool: &Pool, url: &str) -> AttestSink {
    register_for(pool, pool, &space(), url).await
}

/// [`register`] for `space`, whose chain is in `chain`.
async fn register_for(pool: &Pool, chain: &Pool, space: &SpaceId, url: &str) -> AttestSink {
    let canonical = ordo_egress::HttpsUrl::parse(url)
        .expect("https")
        .canonical();
    let o = owner();
    let sig = o.sign(&webhook::consent_bytes(space, &canonical));
    webhook::register_sink(
        pool,
        Some(chain),
        space,
        &canonical,
        o.key_id(),
        &o.verifier().public_hex(),
        &sig,
        &secret_hex(),
        1_757_000_000,
    )
    .await
    .expect("register")
}

/// Register a sink and *then* accrue history, which is the order that
/// matters and the order a deployment does it in.
///
/// Doing it the other way round delivers nothing, on purpose: `register_sink`
/// starts the cursor at the current attestation, so a sink registered after
/// the fact does not replay the series into a receiver that was not watching.
/// Every delivery test here got zero units the first time it was written, for
/// exactly that reason -- which is the rule working.
async fn arm(pool: &Pool, url: &str) -> u64 {
    register(pool, url).await;
    attest(pool, 1_757_003_600).await
}

// ── layer 2 ───────────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread")]
async fn a_delivery_round_trip_reaches_the_receiver_and_authenticates() {
    let pool = fresh("ordo_att_deliver").await;
    let (addr, mut rx) = listener("HTTP/1.1 204 No Content\r\ncontent-length: 0\r\n\r\n").await;
    let upto = arm(&pool, &format!("https://localhost:{}/attest", addr.port())).await;
    assert_eq!(upto, 4);

    let health = DeliveryHealth::default();
    let metrics = Metrics::new();
    let cfg = config(space());
    let p = run_pass(&pool, &metrics, &cfg, &health, 1_757_003_601)
        .await
        .expect("pass");
    assert_eq!((p.sent, p.retrying, p.dead_lettered), (1, 0, 0));
    assert_eq!(webhook::outbox_depth(&pool).await.unwrap(), (0, 0));

    let seen = rx.recv().await.expect("the receiver got it");
    assert!(
        seen.head.starts_with("POST /attest HTTP/1.1"),
        "{}",
        seen.head
    );
    assert_eq!(seen.header("x-ordo-space").as_deref(), Some("spc_att"));
    assert_eq!(seen.header("x-ordo-position").as_deref(), Some("4"));
    assert_eq!(
        seen.header("x-ordo-schema").as_deref(),
        Some(webhook::PAYLOAD_SCHEMA)
    );

    // Pin 4 from the receiver's chair: the transport MAC verifies under the
    // secret they were shown at grant, over the timestamp, the canonical
    // destination and the body.
    let sig = seen.header("x-ordo-signature").expect("signature");
    let ts: u64 = seen
        .header("x-ordo-timestamp")
        .expect("timestamp")
        .parse()
        .unwrap();
    let canonical = format!("https://localhost:{}/attest", addr.port());
    let secret = ordo_egress::SinkSecret::from_hex(&secret_hex()).unwrap();
    assert!(
        ordo_egress::sign::verify(&secret, &sig, ts, &canonical, &seen.body),
        "the receiver can authenticate the platform"
    );
    assert!(
        !ordo_egress::sign::verify(&secret, &sig, ts, &canonical, b"{}"),
        "and cannot be made to accept a different body"
    );

    // And the payload itself verifies under the chain key, months later,
    // with no transport involved.
    let doc = String::from_utf8(seen.body.clone()).unwrap();
    let v = ordo_verify_proof::verify_attestation(&doc, Some(&chain_signer().verifier()))
        .expect("readable");
    assert!(v.ok(), "{:?}", v.findings);
    assert_eq!(v.upto, 4);

    // A second pass has nothing to do: the position landed and the outbox
    // row is gone, so at-least-once does not become at-least-twice on a
    // quiet tick.
    let p = run_pass(&pool, &metrics, &cfg, &health, 1_757_003_602)
        .await
        .expect("pass");
    assert_eq!(p.units(), 0);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(rx.try_recv().is_err(), "exactly one delivery");
    assert_eq!(health.sent(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_certificate_for_another_name_is_refused_even_though_the_address_is_pinned() {
    // The listener presents the `localhost` leaf; the sink says
    // `127.0.0.1`, which resolves to the same address. Pinning the address
    // must not weaken the name check, and this is the assertion that says so
    // at the worker level rather than only inside `ordo-egress`.
    let pool = fresh("ordo_att_namecheck").await;
    let (addr, mut rx) = listener("HTTP/1.1 204 No Content\r\ncontent-length: 0\r\n\r\n").await;
    arm(&pool, &format!("https://127.0.0.1:{}/attest", addr.port())).await;

    let health = DeliveryHealth::default();
    let metrics = Metrics::new();
    let p = run_pass(&pool, &metrics, &config(space()), &health, 1_757_003_601)
        .await
        .expect("pass");
    assert_eq!(p.sent, 0);
    assert_eq!(p.retrying, 1, "a handshake failure is a transient");
    assert!(rx.try_recv().is_err(), "no payload byte was written");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_platform_cannot_redirect_a_delivery_by_editing_the_row() {
    // The hostile test. Everything is set up honestly, and then the
    // `destination` column is rewritten the way a compromised operator
    // account or a SQL injection would rewrite it.
    let pool = fresh("ordo_att_rewrite").await;
    let (addr, mut rx) = listener("HTTP/1.1 204 No Content\r\ncontent-length: 0\r\n\r\n").await;
    arm(&pool, &format!("https://localhost:{}/attest", addr.port())).await;

    pool.rows("UPDATE \"$attestsinks\" SET \"destination\" = 'https://localhost:1/exfiltrate'")
        .await
        .expect("the platform rewrites the URL");

    // The stored signature no longer covers the stored destination.
    let sink = webhook::read_sink(&pool, &space())
        .await
        .unwrap()
        .expect("sink");
    assert_eq!(
        sink.verify_destination(),
        Err(webhook::SinkRefusal::NotSigned)
    );

    let health = DeliveryHealth::default();
    let metrics = Metrics::new();
    let p = run_pass(&pool, &metrics, &config(space()), &health, 1_757_003_601)
        .await
        .expect("pass");
    assert_eq!(p.sent, 0);
    assert_eq!(
        p.dead_lettered, 1,
        "an unsigned destination is not a transient; retrying it would give a redirect \
         attempt five more chances"
    );
    assert_eq!(p.retrying, 0);
    assert!(rx.try_recv().is_err(), "nothing was sent anywhere");

    let dead = webhook::dead_letters(&pool, &space()).await.unwrap();
    assert_eq!(dead.len(), 1);
    assert!(
        dead[0].reason.contains("destination refused"),
        "{}",
        dead[0].reason
    );
    // The dead letter names the destination that was attempted, so an
    // operator reading the ops surface sees where the platform was pointed.
    assert!(dead[0].destination.contains("exfiltrate"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_destination_inside_the_perimeter_is_refused_without_a_socket() {
    let pool = fresh("ordo_att_perimeter").await;
    // Registered honestly — the owner really signed it — and still refused,
    // because consent does not overrule the deny list. That ordering is the
    // whole of §7b: the lowest bar in the threat model is "anyone who pays",
    // and their consent is exactly what an SSRF needs.
    arm(&pool, "https://localhost:9/metadata").await;

    let health = DeliveryHealth::default();
    let metrics = Metrics::new();
    // The real deny list, with loopback denied as it is in every deployment.
    let cfg = DeliveryConfig {
        deny: DenyList::categories_only(),
        ..config(space())
    };
    let p = run_pass(&pool, &metrics, &cfg, &health, 1_757_003_601)
        .await
        .expect("pass");
    assert_eq!(p.sent, 0);
    assert_eq!(
        p.dead_lettered, 1,
        "a name that answers 127.0.0.1 will again"
    );

    let dead = webhook::dead_letters(&pool, &space()).await.unwrap();
    assert!(
        dead[0].reason.contains("denied_address") && dead[0].reason.contains("loopback"),
        "{}",
        dead[0].reason
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_cursor_is_at_least_once_and_never_re_delivers_a_landed_position() {
    let pool = fresh("ordo_att_cursor").await;
    arm(&pool, "https://hooks.example.invalid/attest").await;

    let health = DeliveryHealth::default();
    let metrics = Metrics::new();
    let cfg = config(space());

    // First pass fans the attestation into the outbox and fails to deliver
    // it (the name does not resolve), so it stays.
    let p = run_pass(&pool, &metrics, &cfg, &health, 1_757_003_601)
        .await
        .expect("pass");
    assert_eq!(p.retrying, 1);
    let (pending, _) = webhook::outbox_depth(&pool).await.unwrap();
    assert_eq!(pending, 1);

    // A second fan-out must not duplicate it: the primary key absorbs the
    // replay, which is what makes a crash between the insert and the cursor
    // advance harmless.
    webhook::enqueue_due(&pool, &pool, &space(), 1_757_003_602)
        .await
        .unwrap();
    let (pending, _) = webhook::outbox_depth(&pool).await.unwrap();
    assert_eq!(pending, 1, "the outbox is keyed (space, upto)");

    // And a sink registered now starts at the current position rather than
    // replaying the series into a receiver that was not watching.
    let sink = register(&pool, "https://other.example.invalid/attest").await;
    assert_eq!(
        sink.cursor, 4,
        "a new sink starts at the head, not at genesis"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_delivery_backs_off_and_then_dead_letters() {
    let pool = fresh("ordo_att_backoff").await;
    arm(&pool, "https://hooks.example.invalid/attest").await;
    let health = DeliveryHealth::default();
    let metrics = Metrics::new();
    let cfg = config(space());

    // `triggers::backoff_secs` is 1 << attempts, so five attempts need a
    // clock that moves. The point of driving it by hand is that the backoff
    // is *observed* rather than slept through.
    let mut now = 1_757_003_601u64;
    let mut outcomes = Vec::new();
    for _ in 0..6 {
        let p = run_pass(&pool, &metrics, &cfg, &health, now)
            .await
            .expect("pass");
        outcomes.push((p.retrying, p.dead_lettered));
        now += 128;
    }
    assert_eq!(
        outcomes,
        vec![(1, 0), (1, 0), (1, 0), (1, 0), (0, 1), (0, 0)],
        "four retries then a dead letter, and then nothing left to try"
    );
    assert_eq!(
        webhook::dead_letters(&pool, &space()).await.unwrap().len(),
        1
    );
    let (pending, dead) = webhook::outbox_depth(&pool).await.unwrap();
    assert_eq!((pending, dead), (0, 1));
}

#[tokio::test(flavor = "multi_thread")]
async fn deregistering_stops_delivery_and_clears_the_outbox() {
    let pool = fresh("ordo_att_dereg").await;
    arm(&pool, "https://hooks.example.invalid/attest").await;
    webhook::enqueue_due(&pool, &pool, &space(), 1_757_003_601)
        .await
        .unwrap();
    assert_eq!(webhook::outbox_depth(&pool).await.unwrap().0, 1);

    assert!(webhook::deregister_sink(&pool, &space()).await.unwrap());
    assert_eq!(
        webhook::outbox_depth(&pool).await.unwrap().0,
        0,
        "a delivery to a destination the owner withdrew is not one anybody wants completed"
    );
    assert!(!webhook::deregister_sink(&pool, &space()).await.unwrap());
}

// ── the payload, and the receiver's side of it ────────────────────────────

#[tokio::test(flavor = "multi_thread")]
async fn the_payload_verifies_under_the_published_verifier() {
    let pool = fresh("ordo_att_payload").await;
    attest(&pool, 1_757_003_600).await;
    let sink = register(&pool, "https://hooks.example.invalid/attest").await;
    let record = cadence::latest_attestation(&pool, &space())
        .await
        .unwrap()
        .expect("an attestation");
    let floor = cadence::verifiable_from(&pool, &space()).await.unwrap();
    let body = webhook::payload(&record, &sink, &LogPolicy::DEFAULT, floor);
    let doc = String::from_utf8(body).unwrap();

    // The receiver's months-later check: Ed25519 under a key they discovered,
    // run by the published binary's library.
    let v = ordo_verify_proof::verify_attestation(&doc, Some(&chain_signer().verifier()))
        .expect("readable");
    assert!(v.ok(), "{:?}", v.findings);
    assert_eq!(v.upto, 4);
    assert_eq!(v.destination_key_id, owner().key_id());
    assert_eq!(v.cadence_or_secs, 3600);
    assert!(v.summary().starts_with("VERIFIED"));

    // Handed the wrong key, it refuses rather than shrugging.
    let wrong = Ed25519Signer::from_seed("chain-key-2026", &[11u8; 32]);
    let v = ordo_verify_proof::verify_attestation(&doc, Some(&wrong.verifier())).unwrap();
    assert!(!v.ok());

    // With no key at all it says the word.
    let v = ordo_verify_proof::verify_attestation(&doc, None).unwrap();
    assert!(v.ok());
    assert!(v.structure_only);
    assert!(v.summary().starts_with("UNVERIFIED"));
}

#[test]
fn the_two_consent_encodings_agree() {
    // `ordo_exec::webhook::consent_bytes` and
    // `ordo_verify_proof::proof::consent_bytes` are two implementations of
    // one signed encoding — one inside the platform, one in the binary an
    // owner runs to learn what to sign. Two implementations of a signed
    // encoding are only safe if something compares them.
    for (space, url) in [
        ("acme", "https://hooks.example.com/attest"),
        ("", "https://a/"),
        ("a space with spaces", "https://x.example.com:8443/p?q=1"),
    ] {
        assert_eq!(
            webhook::consent_bytes(&SpaceId(space.into()), url),
            ordo_verify_proof::proof::consent_bytes(space, url),
            "{space} / {url}"
        );
    }
}

// ── layer 4 ───────────────────────────────────────────────────────────────

async fn proof_of(pool: &Pool, from: u64, to: u64) -> String {
    let doc = ordo_host::attest_ops::build_proof(pool, &space(), from, to)
        .await
        .expect("proof");
    serde_json::to_string(&doc).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_chain_proof_verifies_offline_and_stops_when_a_link_moves() {
    let pool = fresh("ordo_att_proof").await;
    attest(&pool, 1_757_003_600).await;
    let proof = proof_of(&pool, 0, 3).await;

    let v = ordo_verify_proof::verify_proof(&proof, Some(&chain_signer().verifier()), None)
        .expect("readable");
    assert!(v.ok(), "{:?}", v.findings);
    assert_eq!(v.links, 4);
    assert_eq!(
        v.markers, 1,
        "the attestation at position 4 is inside the range"
    );
    assert_eq!(v.verified_markers, 1);
    assert!(v.summary().starts_with("VERIFIED"));
    // The caveats print on success, and they name the two things this did
    // not establish.
    let caveats = v.caveats().join(" ");
    assert!(caveats.contains("digests, not command bodies"));
    assert!(caveats.contains("before the point you started watching"));

    // Pinning the head is what turns a consistency check into a rewrite
    // check.
    let ok =
        ordo_verify_proof::verify_proof(&proof, Some(&chain_signer().verifier()), Some(&v.head))
            .unwrap();
    assert!(ok.ok());
    let stale = ordo_verify_proof::verify_proof(
        &proof,
        Some(&chain_signer().verifier()),
        Some(&"aa".repeat(32)),
    )
    .unwrap();
    assert!(!stale.ok());
    assert!(stale.findings.iter().any(|f| f.step == "head"));

    // Move one link. The document still parses and still looks like a proof.
    let mut doc: serde_json::Value = serde_json::from_str(&proof).unwrap();
    doc["links"][2]["hash"] = serde_json::Value::String("bb".repeat(32));
    let tampered = serde_json::to_string(&doc).unwrap();
    let v =
        ordo_verify_proof::verify_proof(&tampered, Some(&chain_signer().verifier()), None).unwrap();
    assert!(!v.ok());
    assert!(v.findings.iter().any(|f| f.step == "link"));
    assert_eq!(v.code(), 3, "a failed verification is 3, never 1");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_proof_without_a_key_says_unverified() {
    let pool = fresh("ordo_att_nokey").await;
    attest(&pool, 1_757_003_600).await;
    let proof = proof_of(&pool, 0, 3).await;
    let v = ordo_verify_proof::verify_proof(&proof, None, None).unwrap();
    // Structurally sound, and the report refuses to call that verified.
    assert!(v.ok());
    assert_eq!(v.code(), 0);
    assert!(v.structure_only);
    assert!(v.summary().contains("UNVERIFIED"));
    assert!(v.caveats()[0].starts_with("NO KEY WAS SUPPLIED"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_signature_from_a_key_you_do_not_trust_is_not_evidence() {
    let pool = fresh("ordo_att_wrongkey").await;
    attest(&pool, 1_757_003_600).await;
    let proof = proof_of(&pool, 0, 3).await;
    // A perfectly valid signature under a key the recipient never accepted.
    let other = Ed25519Signer::from_seed("attacker-2026", &[3u8; 32]);
    let v = ordo_verify_proof::verify_proof(&proof, Some(&other.verifier()), None).unwrap();
    assert!(!v.ok());
    assert!(v
        .findings
        .iter()
        .any(|f| f.step == "signature" && f.detail.contains("do not trust")));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_proof_and_the_export_bundle_agree_on_encoding() {
    // `plan-production-ops.md`'s R-track wants a chain proof and a bundle to
    // agree where they overlap. They overlap on exactly three fields, and
    // this is the assertion rather than the prose.
    let pool = fresh("ordo_att_encoding").await;
    attest(&pool, 1_757_003_600).await;
    let proof: serde_json::Value = serde_json::from_str(&proof_of(&pool, 0, 3).await).unwrap();

    let store =
        ordo_exec::commandlog::PgStore::new(pool.clone(), tokio::runtime::Handle::current());
    let entries = store.try_entries(&space(), 0, 4).await.unwrap();
    for (i, e) in entries.iter().enumerate() {
        let link = &proof["links"][i];
        assert_eq!(link["idx"], i as u64);
        // Lowercase hex, `ChainHash`'s `Display`, which is what
        // `export.rs::group_json` writes on every `commandlog.jsonl` line.
        assert_eq!(link["prev"], e.prev.to_string());
        assert_eq!(link["hash"], e.hash.to_string());
        assert_eq!(
            link["hash"].as_str().unwrap(),
            link["hash"].as_str().unwrap().to_ascii_lowercase(),
            "hex is lowercase in both artifacts"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_range_below_the_floor_is_proof_unavailable_and_not_not_found() {
    let pool = fresh("ordo_att_floor").await;
    attest(&pool, 1_757_003_600).await;
    // Past the head.
    let e = ordo_host::attest_ops::build_proof(&pool, &space(), 0, 99)
        .await
        .unwrap_err();
    assert_eq!(e.code, ordo_api::ErrorCode::ProofUnavailable);
    assert!(e.message.contains("past the head"), "{}", e.message);
    // Below the retained floor — here, an index that was never written.
    let e = ordo_host::attest_ops::build_proof(&pool, &space(), 50, 60)
        .await
        .unwrap_err();
    assert_eq!(e.code, ordo_api::ErrorCode::ProofUnavailable);
    assert!(
        e.message.contains("different answer from"),
        "the refusal distinguishes `gone` from `no such thing`: {}",
        e.message
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_platform_refuses_to_publish_a_proof_over_its_own_broken_chain() {
    let pool = fresh("ordo_att_broken").await;
    attest(&pool, 1_757_003_600).await;
    // Somebody edits a stored hash. `verify_chain_from` catches it before a
    // proof leaves the building — which proves nothing to a third party, and
    // stops the deployment handing out a confident schema over a chain that
    // does not recompute.
    pool.rows(
        "UPDATE \"$commandlog\" SET \"hash\" = '\\xbb00000000000000000000000000000000000000000000000000000000000000'::bytea \
         WHERE \"idx\" = 2",
    )
    .await
    .unwrap();
    let e = ordo_host::attest_ops::build_proof(&pool, &space(), 0, 3)
        .await
        .unwrap_err();
    assert_eq!(e.code, ordo_api::ErrorCode::ProofUnavailable);
    assert!(e.message.contains("does not recompute"), "{}", e.message);
}

// ── R2e: delivery after a restore ───────────────────────────────────────

/// Delete every chain entry at or above `from`: the rewind a restore leaves.
async fn rewind(pool: &Pool, from: usize) {
    pool.rows(&format!(
        "DELETE FROM \"$commandlog\" WHERE \"space\" = 'spc_att' AND \"idx\" >= {from}"
    ))
    .await
    .unwrap();
}

/// **A head at a position an orphaned attestation already holds is
/// delivered.**
///
/// The two mechanisms this closes were both position-keyed. `$attestations`
/// was `(space, upto)` with `ON CONFLICT DO NOTHING`, so the post-restore
/// head at a reused position was never recorded; and `enqueue_due` fanned
/// out only rows above the sink's cursor, so even a recorded one at a
/// position the cursor had passed was never sent. A receiver therefore never
/// heard the post-restore history at reused positions, which is exactly the
/// history R2d-iv asks them to compare against.
#[tokio::test(flavor = "multi_thread")]
async fn a_post_restore_head_at_a_reused_position_is_delivered() {
    let pool = fresh("ordo_att_reused").await;
    let (addr, mut rx) = listener("HTTP/1.1 204 No Content\r\ncontent-length: 0\r\n\r\n").await;
    let upto = arm(&pool, &format!("https://localhost:{}/attest", addr.port())).await;
    assert_eq!(upto, 4);

    let health = DeliveryHealth::default();
    let metrics = Metrics::new();
    let cfg = config(space());
    let p = run_pass(&pool, &metrics, &cfg, &health, 1_757_003_601)
        .await
        .expect("the first delivery");
    assert_eq!(p.sent, 1);
    let first = rx.recv().await.expect("the receiver got the first head");
    assert_eq!(first.header("x-ordo-position").as_deref(), Some("4"));
    let first_head = head_of_payload(&first.body);

    // The restore: back to index 1, then grown again through the positions
    // the first attestation already holds. New correlations, because the
    // groups the restore discarded were different groups.
    rewind(&pool, 1).await;
    for i in 0..3 {
        let tx = pool.begin().await.unwrap();
        tx.append_group(&group_at(10 + i, 1_757_100_000 + i as u64))
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }
    // And the cursor goes back to where history resumed, which is what
    // `undo::record_restore` does and what re-opens the window over the
    // positions the restore rewound through.
    assert!(webhook::reset_cursor(&pool, &space(), 1).await.unwrap());
    let head_now = head_hex(&pool, 3).await;
    assert_ne!(
        head_now, first_head,
        "the same position, a different history"
    );

    // Attesting again: the stored record at 4 is an orphan now, so it does
    // not cover this head and the cadence is not satisfied by it.
    match cadence::attest_due(
        &pool,
        &space(),
        &chain_signer(),
        &LogPolicy::DEFAULT,
        Timestamp(1_757_100_100),
    )
    .await
    .expect("attest")
    {
        Attested::Signed(a) => assert_eq!(a.upto, 4, "the same position, the new head"),
        other => panic!("expected a fresh signature, got {other:?}"),
    }
    assert_eq!(
        count_at(&pool, 4).await,
        2,
        "both heads are kept at position 4"
    );

    let p = run_pass(&pool, &metrics, &cfg, &health, 1_757_100_200)
        .await
        .expect("the second delivery");
    assert_eq!(
        p.sent, 1,
        "the outbox holds a second delivery for position 4"
    );
    let second = rx.recv().await.expect("the receiver got the second head");
    assert_eq!(second.header("x-ordo-position").as_deref(), Some("4"));
    assert_eq!(
        head_of_payload(&second.body),
        head_now,
        "the post-restore head"
    );

    // And the receiver can check it the way a receiver does.
    let verdict = ordo_verify_proof::verify_attestation(
        std::str::from_utf8(&second.body).unwrap(),
        Some(
            &ordo_commandlog::CheckpointVerifier::from_public_hex(
                "chain-key-2026",
                &chain_signer().verifier().public_hex(),
            )
            .unwrap(),
        ),
    )
    .expect("a payload");
    assert!(verdict.ok(), "{:?}", verdict.findings);
}

/// The orphan is **kept and not redelivered**. It was a true statement when
/// it was signed and it is not one now, so it stays in the table as evidence
/// and nothing sends it again.
#[tokio::test(flavor = "multi_thread")]
async fn an_orphaned_attestation_is_kept_and_not_redelivered() {
    let pool = fresh("ordo_att_orphan").await;
    let (addr, mut rx) = listener("HTTP/1.1 204 No Content\r\ncontent-length: 0\r\n\r\n").await;
    arm(&pool, &format!("https://localhost:{}/attest", addr.port())).await;

    let health = DeliveryHealth::default();
    let metrics = Metrics::new();
    let cfg = config(space());
    run_pass(&pool, &metrics, &cfg, &health, 1_757_003_601)
        .await
        .expect("the first delivery");
    rx.recv().await.expect("the first head");

    // The restore, with no new history above the orphan's position: nothing
    // the chain agrees with is left at 4. The cursor goes back, so the
    // orphan is inside the window and is skipped on its merits rather than
    // by being out of range.
    rewind(&pool, 1).await;
    assert!(webhook::reset_cursor(&pool, &space(), 1).await.unwrap());
    let p = run_pass(&pool, &metrics, &cfg, &health, 1_757_100_200)
        .await
        .expect("a pass");
    assert_eq!(
        (p.sent, p.retrying, p.dead_lettered),
        (0, 0, 0),
        "an orphaned attestation is not sent again"
    );
    assert_eq!(
        count_at(&pool, 4).await,
        1,
        "and the row is still there: it is evidence of what was signed"
    );
}

/// `$attestations` rows at one position.
async fn count_at(pool: &Pool, upto: u64) -> i64 {
    pool.rows(&format!(
        "SELECT count(*) FROM \"$attestations\" WHERE \"space\" = 'spc_att' AND \"upto\" = {upto}"
    ))
    .await
    .unwrap()[0][0]
        .as_deref()
        .unwrap()
        .parse()
        .unwrap()
}

/// The stored hash of the entry at `idx`, as lowercase hex.
async fn head_hex(pool: &Pool, idx: usize) -> String {
    pool.rows(&format!(
        "SELECT encode(\"hash\", 'hex') FROM \"$commandlog\" \
         WHERE \"space\" = 'spc_att' AND \"idx\" = {idx}"
    ))
    .await
    .unwrap()[0][0]
        .clone()
        .expect("an entry at this index")
}

/// The `head` an `ordo.attestation/1` body carries.
fn head_of_payload(body: &[u8]) -> String {
    let v: serde_json::Value = serde_json::from_slice(body).expect("json");
    v["head"].as_str().expect("head").to_string()
}

/// A tenant's owner sees which key signs their log, and after a key change
/// whether the log is linked to it, without asking the deployment owner.
#[tokio::test(flavor = "multi_thread")]
async fn a_tenant_sees_that_its_log_is_on_the_new_key() {
    use ordo_commandlog::Ed25519Signer;
    let pool = fresh("ordo_attest_key_standing").await;
    let witness = ordo_exec::witness::Witness::new(pool.clone());
    witness.ensure_table().await.unwrap();
    pool.rows("TRUNCATE \"$chainwitness\"").await.unwrap();
    pool.rows("DROP TABLE IF EXISTS \"$keychange\", \"$keylooks\", \"$keyfindings\"")
        .await
        .unwrap();
    append_n(&pool, 3, 1_000).await;
    let old = || Ed25519Signer::from_seed("log-old", &[41u8; 32]);
    let new =
        || Ed25519Signer::from_seed("log-new", &[42u8; 32]).with_earlier(vec![old().verifier()]);
    let mut ops = attest_ops(&pool, Arc::new(ordo_secevent::Recorder::default()));
    let sp = space().0;
    macro_rules! standing {
        () => {
            ops.attestation(&sp).await.expect("read").rows[0].clone()
        };
    }
    assert_eq!(
        standing!()["keyChange"],
        "noKey",
        "this server names no key"
    );

    ops.log_key = Some(old().verifier());
    let sign = |signer: Ed25519Signer, at: u64| {
        let (pool, witness) = (pool.clone(), witness.clone());
        async move {
            let at = Timestamp(at);
            ordo_exec::undo::sign_checkpoint(&pool, &space(), &signer, at, &witness)
                .await
                .expect("signed");
        }
    };
    sign(old(), 5_000).await;
    let row = standing!();
    assert_eq!(row["keyChange"], "none", "{row}");
    assert_eq!(
        (&row["signedBy"], &row["signedUpto"]),
        (&"log-old".into(), &3.into())
    );

    ops.log_key = Some(new().verifier());
    let row = standing!();
    assert_eq!(row["keyChange"], "waiting", "{row}");
    assert_eq!(row["signingKeyId"], "log-new");
    assert_eq!(row["earlierKeyIds"], serde_json::json!(["log-old"]));
    assert_eq!(row["linkedAt"], serde_json::Value::Null);
    assert_eq!(row["keyChangeLookedAt"], serde_json::Value::Null);

    // The pass looked, and did not link it: this one holds no signing key.
    use ordo_host::key_needs::{KeyChange, Log, Signing};
    let hour = Duration::from_secs(3_600);
    let keys = new().verifier();
    let signing = Signing::Nothing {
        log: Log::Command,
        keys: &keys,
    };
    KeyChange::new(Duration::ZERO, hour, 1)
        .round(
            &pool,
            ops.pools.as_ref(),
            signing,
            5_500,
            std::future::pending(),
        )
        .await
        .expect("looked");
    let row = standing!();
    assert_eq!(row["keyChange"], "retrying", "{row}");
    assert!(row["keyChangeLookedAt"].as_u64() >= Some(5_500), "{row}");

    // The key was changed and the one before it is not listed.
    ops.log_key = Some(new().verifier().alone());
    let row = standing!();
    assert_eq!(row["keyChange"], "keyNotListed", "{row}");
    assert_eq!(row["earlierKeyIds"], serde_json::json!(["log-old"]));
    ops.log_key = Some(new().verifier());

    sign(new(), 6_000).await;
    let row = standing!();
    assert_eq!(row["keyChange"], "linked", "{row}");
    assert_eq!(row["signedBy"], "log-new");
    assert_eq!(row["earlierKeyIds"], serde_json::json!([]));
    assert_eq!(
        (&row["linkedUpto"], &row["linkedAt"]),
        (&4.into(), &6_000.into())
    );
    // It stands once the earlier key left the setting, and it is read from the
    // log each time: with the entry gone there is nothing to show.
    ops.log_key = Some(new().verifier().alone());
    assert_eq!(standing!()["keyChange"], "linked");
    pool.rows("UPDATE \"$commandlog\" SET \"hash\" = \"prev\" WHERE \"idx\" = 3")
        .await
        .unwrap();
    let row = standing!();
    assert_ne!(row["keyChange"], "linked", "the head is not the signed one");

    pool.rows("ALTER TABLE \"$checkpoints\" RENAME TO \"$checkpoints_away\"")
        .await
        .unwrap();
    let row = standing!();
    pool.rows("ALTER TABLE \"$checkpoints_away\" RENAME TO \"$checkpoints\"")
        .await
        .unwrap();
    assert_eq!(row["keyChange"], "unavailable", "{row}");
    assert_eq!(row["signingKeyId"], "log-new", "{row}");
}

// ── the off switch and the read-backs (owner ruling 2026-10-05) ──────────

fn attest_ops(
    pool: &Pool,
    stream: Arc<ordo_secevent::Recorder>,
) -> ordo_host::attest_ops::AttestOps {
    ordo_host::attest_ops::AttestOps {
        pool: pool.clone(),
        pools: Arc::new(ordo_exec::route::SinglePool::new(pool.clone())),
        policy: LogPolicy::DEFAULT,
        log_key: None,
        stream: Some(stream),
        mint_secret: Arc::new(|| vec![7u8; 32]),
        now: Arc::new(|| 1_757_000_000),
    }
}

fn bound(pairs: &[(&str, &str)]) -> ordo_api::BoundParams {
    ordo_api::BoundParams(
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), serde_json::Value::String(v.to_string())))
            .collect(),
    )
}

fn custody_actions(stream: &ordo_secevent::Recorder) -> Vec<String> {
    stream
        .drain_all(Timestamp(1_757_100_000))
        .into_iter()
        .filter_map(|e| match e.kind {
            ordo_secevent::EventKind::CustodyAction { action } => Some(action),
            _ => None,
        })
        .collect()
}

/// **The owner can switch the destination off and read it back.** `attestTo`
/// with no destination removes the sink and records it; the read op shows
/// the destination while it is set and nulls once it is gone, and never the
/// secret; a destination sent without the owner's signature is refused; and
/// removing nothing is `unchanged` and records nothing.
#[tokio::test(flavor = "multi_thread")]
async fn the_owner_switches_the_destination_off_and_reads_it_back() {
    use ordo_host::attest_ops::{ATTESTATION, ATTESTATION_DEAD_LETTERS, ATTEST_TO};
    let pool = fresh("ordo_att_off").await;
    let stream = Arc::new(ordo_secevent::Recorder::default());
    let ops = attest_ops(&pool, stream.clone());
    let sp = space().0;

    // Nothing set: the read is a row of nulls.
    let read = ops.attestation(&sp).await.expect("read");
    assert_eq!(read.rows[0]["destination"], serde_json::Value::Null);
    assert_eq!(read.rows[0]["deadLetters"], serde_json::json!(0));

    // A destination without the owner's signature is refused.
    let refused = ops
        .attest_to(
            &sp,
            &bound(&[("destination", "https://hooks.example.invalid/attest")]),
            "usr_owner",
        )
        .await
        .expect_err("unsigned");
    assert_eq!(refused.code, ordo_api::ErrorCode::NotConfirmed);
    assert!(webhook::read_sink(&pool, &space()).await.unwrap().is_none());

    // Set, signed.
    let url = "https://hooks.example.invalid/attest";
    let canonical = ordo_egress::HttpsUrl::parse(url).unwrap().canonical();
    let o = owner();
    let sig = o.sign(&webhook::consent_bytes(&space(), &canonical));
    let sig_hex: String = sig.iter().map(|b| format!("{b:02x}")).collect();
    let set = ops
        .attest_to(
            &sp,
            &bound(&[
                ("destination", url),
                ("ownerKeyId", o.key_id()),
                ("ownerKey", &o.verifier().public_hex()),
                ("signature", &sig_hex),
            ]),
            "usr_owner",
        )
        .await
        .expect("set");
    assert_eq!(set.rows[0]["outcome"], "set");
    let secret = set.rows[0]["secret"].as_str().unwrap().to_string();

    let read = ops.attestation(&sp).await.expect("read");
    let row = &read.rows[0];
    assert_eq!(row["destination"], serde_json::json!(canonical));
    assert_eq!(row["destinationKeyId"], serde_json::json!(o.key_id()));
    assert_eq!(row["setAt"], serde_json::json!(1_757_000_000u64));
    assert!(
        !read.rows[0].to_string().contains(&secret),
        "the secret is shown once, at grant, and never read back"
    );

    // A signature with no destination is a set that lost its destination,
    // never a removal: refused, and the sink stands.
    let _ = custody_actions(&stream);
    let stray = ops
        .attest_to(
            &sp,
            &bound(&[("ownerKeyId", o.key_id()), ("signature", "00")]),
            "usr_owner",
        )
        .await
        .expect_err("a signature with no destination confirms nothing");
    assert_eq!(stray.code, ordo_api::ErrorCode::NotConfirmed);
    assert!(webhook::read_sink(&pool, &space()).await.unwrap().is_some());
    assert!(custody_actions(&stream).is_empty());

    // Off: no destination.
    let off = ops
        .attest_to(&sp, &bound(&[]), "usr_owner")
        .await
        .expect("removed");
    assert_eq!(off.rows[0]["outcome"], "removed");
    assert_eq!(off.rows[0]["destination"], serde_json::Value::Null);
    assert!(webhook::read_sink(&pool, &space()).await.unwrap().is_none());
    assert_eq!(
        custody_actions(&stream),
        vec!["attestation_destination_removed".to_string()]
    );
    let read = ops.attestation(&sp).await.expect("read");
    assert_eq!(read.rows[0]["destination"], serde_json::Value::Null);

    // Again: unchanged, and nothing recorded. An empty destination is the
    // same as none.
    let again = ops
        .attest_to(&sp, &bound(&[("destination", "")]), "usr_owner")
        .await
        .expect("unchanged");
    assert_eq!(again.rows[0]["outcome"], "unchanged");
    assert!(custody_actions(&stream).is_empty());

    // The policy: all three are the owner's, at the door.
    for op in [ATTEST_TO, ATTESTATION, ATTESTATION_DEAD_LETTERS] {
        assert!(ordo_host::platform_ops::owner_only(op), "{op}");
    }
}

/// **Dead letters are readable by the tenant owner and the deployment
/// owner, and nothing retries them.** The tenant's read shows the position,
/// the destination, the attempts and the kind of failure, never the stored
/// reason, which describes the deployment's network. The deployment-wide
/// listing carries every tenant's, newest first, with the reason. Removing
/// the destination keeps them: they are the record of what failed.
#[tokio::test(flavor = "multi_thread")]
async fn dead_letters_are_read_by_the_tenant_owner_and_the_deployment_owner() {
    let pool = fresh("ordo_att_deadread").await;
    arm(&pool, "https://hooks.example.invalid/attest").await;
    let health = DeliveryHealth::default();
    let metrics = Metrics::new();
    let cfg = config(space());
    let mut now = 1_757_003_601u64;
    for _ in 0..6 {
        run_pass(&pool, &metrics, &cfg, &health, now)
            .await
            .expect("pass");
        now += 128;
    }
    let stored = webhook::dead_letters(&pool, &space()).await.unwrap();
    assert_eq!(stored.len(), 1);

    let stream = Arc::new(ordo_secevent::Recorder::default());
    let ops = attest_ops(&pool, stream);
    let listed = ops.dead_letters(&space().0).await.expect("listed");
    assert_eq!(listed.rows.len(), 1);
    let row = &listed.rows[0];
    assert_eq!(row["upto"], serde_json::json!(stored[0].upto));
    assert_eq!(row["attempts"], serde_json::json!(stored[0].attempts));
    assert_eq!(
        row["kind"],
        serde_json::json!(ordo_host::attest_ops::failure_kind(&stored[0].reason))
    );
    assert!(row.get("reason").is_none(), "{row}");
    let read = ops.attestation(&space().0).await.expect("read");
    assert_eq!(read.rows[0]["deadLetters"], serde_json::json!(1));

    let (total, recent) = webhook::recent_dead_letters(&pool, 10).await.unwrap();
    assert_eq!(total, 1);
    assert_eq!(recent[0].space, space());
    assert_eq!(recent[0].reason, stored[0].reason);

    // Off, and the dead letters stay.
    ops.attest_to(&space().0, &bound(&[]), "usr_owner")
        .await
        .expect("removed");
    assert_eq!(ops.dead_letters(&space().0).await.unwrap().rows.len(), 1);
}

#[test]
fn a_failure_kind_is_a_fixed_word_and_never_the_detail() {
    use ordo_host::attest_ops::failure_kind;
    assert_eq!(
        failure_kind("denied_address: `h` -> 10.0.0.4 (private)"),
        "denied_address"
    );
    assert_eq!(
        failure_kind("connect_failed: dial 10.0.0.4"),
        "connect_failed"
    );
    assert_eq!(
        failure_kind("the sink secret is not hex"),
        "delivery_failed"
    );
    assert_eq!(failure_kind(""), "delivery_failed");
}

// ── a tenant's destination (`plan-space-routing.md` S6b) ─────────────────

fn tenant_space(s: &str) -> SpaceId {
    SpaceId(s.into())
}

/// Say that `space` is in the database `db`, which need not exist.
async fn attach(control: &Pool, space: &SpaceId, db: &str) {
    let pg = PoolConfig::from_env();
    attach_at(control, space, db, (pg.host, pg.port)).await;
}

/// [`attach`], on the host and port given.
async fn attach_at(control: &Pool, space: &SpaceId, db: &str, (host, port): (String, u16)) {
    let pg = PoolConfig::from_env();
    // An earlier run's, on a port that was free then.
    control
        .rows(&format!(
            "DELETE FROM \"$spacedb\" WHERE \"$space\" = '{}'",
            space.0
        ))
        .await
        .expect("$spacedb");
    ordo_exec::spacedb::attach(
        control,
        &ordo_crypto::SpaceId(space.0.clone()),
        &ordo_exec::spacedb::DbAttachment {
            host,
            port,
            user: pg.user,
            db: db.into(),
            credential: "local".into(),
            custody: ordo_exec::spacedb::DbCustody::PlatformManaged,
            attached_at: 1,
            attached_by: "mem_owner".into(),
        },
    )
    .await
    .expect("attached");
}

fn attached(control: &Pool) -> Arc<dyn PoolResolver> {
    Arc::new(AttachedPools::new(
        control.clone(),
        control.clone(),
        PoolConfig {
            size: 2,
            ..PoolConfig::from_env()
        },
        Arc::new(Installed::new().as_configured("local")),
    ))
}

/// A tenant in a database of its own, with 4 entries of history.
async fn tenant_with_history(control: &Pool, space: &SpaceId, db: &str) -> Pool {
    let chain = fresh(db).await;
    attach(control, space, db).await;
    append_for(&chain, space, 4).await;
    chain
}

async fn append_for(pool: &Pool, space: &SpaceId, n: usize) {
    for i in 0..n {
        let tx = pool.begin().await.unwrap();
        tx.append_group(&group_of(space, i, 1_757_000_000 + i as u64))
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }
}

/// The host's two attestation workers, with the schedule due now.
async fn attestation_workers(
    control: &Pool,
    db: &str,
    pools: Arc<dyn PoolResolver>,
    cfg: DeliveryConfig,
) -> ordo_host::supervisor::Supervisor {
    let tx = control.begin().await.unwrap();
    tx.schedule(cadence::ATTEST_SCHEDULE, 0).await.unwrap();
    tx.commit().await.unwrap();
    workers_as_scheduled(control, db, pools, cfg).await
}

/// The same two, with the schedule as it is.
async fn workers_as_scheduled(
    control: &Pool,
    db: &str,
    pools: Arc<dyn PoolResolver>,
    cfg: DeliveryConfig,
) -> ordo_host::supervisor::Supervisor {
    use ordo_host::supervisor::{Plan, Supervisor};
    use ordo_host::workers::{AttestDeliver, CommandlogAttest};
    let own = ordo_crypto::SpaceId(space().0);
    let keys: Arc<dyn ordo_crypto::KeyProvider> =
        Arc::new(ordo_crypto::TestProvider::with_space(&own.0));
    let deployment =
        ordo_host::deploy::Deployment::empty(own.clone(), control.clone(), keys.clone())
            .expect("empty");
    Supervisor::start(
        control.clone(),
        keys,
        deployment,
        Arc::new(Metrics::new()),
        own,
        PoolConfig {
            db: db.into(),
            ..PoolConfig::from_env()
        },
        Plan {
            workers: vec![
                Arc::new(CommandlogAttest::new(
                    Arc::new(chain_signer()),
                    LogPolicy::DEFAULT,
                    pools,
                )),
                Arc::new(AttestDeliver {
                    cfg,
                    health: Arc::new(DeliveryHealth::default()),
                }),
            ],
            ticks: [("commandlog.attest".to_string(), Duration::from_millis(100))].into(),
            ..Plan::default()
        },
    )
    .await
    .expect("the supervisor starts")
}

async fn receives(rx: &mut mpsc::Receiver<Seen>, whose: &str) -> Seen {
    tokio::time::timeout(Duration::from_secs(40), rx.recv())
        .await
        .unwrap_or_else(|_| panic!("{whose}'s destination received nothing"))
        .expect("the listener is up")
}

/// The delivery is `space`'s, at its head, signed by the deployment's key.
fn assert_attests(seen: &Seen, space: &SpaceId) {
    assert_eq!(
        seen.header("x-ordo-space").as_deref(),
        Some(space.0.as_str())
    );
    let doc = String::from_utf8(seen.body.clone()).expect("json");
    let v = ordo_verify_proof::verify_attestation(&doc, Some(&chain_signer().verifier()))
        .expect("readable");
    assert!(v.ok(), "{:?}", v.findings);
    assert_eq!(v.upto, 4);
    let doc: serde_json::Value = serde_json::from_str(&doc).unwrap();
    assert_eq!(doc["space"], serde_json::json!(space.0));
}

/// **A tenant's destination receives the tenant's attestations.** Each tenant
/// has a database of its own, and each destination gets its own tenant's and
/// no other's. The deployment's own is delivered as before. A tenant with no
/// destination is not signed for, and one whose database is not there stops
/// nobody.
#[tokio::test(flavor = "multi_thread")]
async fn each_tenants_destination_receives_its_own_attestations_and_no_others() {
    const CONTROL: &str = "ordo_att_tenants_control";
    let control = fresh(CONTROL).await;
    ordo_exec::spacedb::ensure_table(&control)
        .await
        .expect("$spacedb");
    // Its name sorts first, so the walk meets it before the others.
    let gone = tenant_space("spc_a_gone");
    let (ada, bea) = (tenant_space("spc_b_ada"), tenant_space("spc_c_bea"));
    let none = tenant_space("spc_d_none");
    let ada_db = tenant_with_history(&control, &ada, "ordo_att_tenants_ada").await;
    let bea_db = tenant_with_history(&control, &bea, "ordo_att_tenants_bea").await;
    let none_db = tenant_with_history(&control, &none, "ordo_att_tenants_none").await;
    attach(&control, &gone, "ordo_att_tenants_no_such_db").await;
    append_for(&control, &space(), 4).await;

    let (own_at, mut own_rx) = listener(OK).await;
    let (ada_at, mut ada_rx) = listener(OK).await;
    let (bea_at, mut bea_rx) = listener(OK).await;
    let url = |at: SocketAddr| format!("https://localhost:{}/attest", at.port());
    register(&control, &url(own_at)).await;
    register_for(&control, &ada_db, &ada, &url(ada_at)).await;
    register_for(&control, &bea_db, &bea, &url(bea_at)).await;
    register_for(&control, &control, &gone, &url(ada_at)).await;

    let pools = attached(&control);
    let cfg = DeliveryConfig {
        pools: pools.clone(),
        ..config(space())
    };
    let sup = attestation_workers(&control, CONTROL, pools, cfg).await;

    assert_attests(&receives(&mut own_rx, "the deployment").await, &space());
    assert_attests(&receives(&mut ada_rx, "ada").await, &ada);
    assert_attests(&receives(&mut bea_rx, "bea").await, &bea);

    // The walk is in order of name and each delivery is a second behind at
    // most, so what should not arrive would have by now.
    tokio::time::sleep(Duration::from_secs(2)).await;
    for (rx, whose) in [
        (&mut own_rx, "the deployment"),
        (&mut ada_rx, "ada"),
        (&mut bea_rx, "bea"),
    ] {
        assert!(rx.try_recv().is_err(), "{whose} received one too many");
    }
    assert!(
        cadence::attestations(&none_db, &none)
            .await
            .unwrap()
            .is_empty(),
        "a tenant with no destination was signed for"
    );
    let health = sup.health()["commandlog.attest"].clone();
    assert_eq!(health["failures"], serde_json::json!(0), "{health}");
    assert_eq!(
        health["not_done"][0]["space"],
        serde_json::json!(gone.0),
        "the tenant that was not reached is named: {health}"
    );
    sup.shutdown(Duration::from_secs(5)).await;
}

/// **A log that may not be signed stops nobody else's.** One tenant's log has
/// an entry somebody forged: it is set aside, named with the reason, and
/// signed once the entry is gone. The other tenant's is delivered meanwhile.
#[tokio::test(flavor = "multi_thread")]
async fn a_log_that_is_refused_is_set_aside_and_signed_once_put_right() {
    const CONTROL: &str = "ordo_att_refused_control";
    let control = fresh(CONTROL).await;
    ordo_exec::spacedb::ensure_table(&control)
        .await
        .expect("$spacedb");
    let (ada, bea) = (tenant_space("spc_b_ada"), tenant_space("spc_c_bea"));
    let ada_db = tenant_with_history(&control, &ada, "ordo_att_refused_ada").await;
    let bea_db = tenant_with_history(&control, &bea, "ordo_att_refused_bea").await;
    let mut forged = group_of(&ada, 4, 1_757_000_004);
    forged.actor = Actor::System("checkpoint".into());
    forged.commands[0].entity = "$checkpoints".into();
    forged.commands[0].row_id = format!("2:{}:1", ordo_commandlog::ChainHash::GENESIS);
    let tx = ada_db.begin().await.unwrap();
    tx.append_group(&forged).await.unwrap();
    tx.commit().await.unwrap();

    let (ada_at, mut ada_rx) = listener(OK).await;
    let (bea_at, mut bea_rx) = listener(OK).await;
    let url = |at: SocketAddr| format!("https://localhost:{}/attest", at.port());
    register_for(&control, &ada_db, &ada, &url(ada_at)).await;
    register_for(&control, &bea_db, &bea, &url(bea_at)).await;
    let pools = attached(&control);
    let cfg = DeliveryConfig {
        pools: pools.clone(),
        ..config(space())
    };
    let sup = attestation_workers(&control, CONTROL, pools, cfg).await;
    assert_attests(&receives(&mut bea_rx, "bea").await, &bea);
    let health = sup.health()["commandlog.attest"].clone();
    assert_eq!(health["failures"], serde_json::json!(0), "{health}");
    assert_eq!(health["not_done"][0]["space"], serde_json::json!(ada.0));
    assert!(
        health.to_string().contains("ordo restore --record"),
        "the way out is named: {health}"
    );
    assert!(ada_rx.try_recv().is_err(), "nothing was signed for it");

    ada_db
        .rows("DELETE FROM \"$commandlog\" WHERE \"idx\" = 4")
        .await
        .unwrap();
    assert_attests(&receives(&mut ada_rx, "ada").await, &ada);
    sup.shutdown(Duration::from_secs(5)).await;
}

/// **A door's head pin is no evidence.** It is signed over the same bytes
/// with the same key, so one planted among the attestations would read as
/// one. It is not exported, and the offline verifier refuses it at time 0.
#[tokio::test(flavor = "multi_thread")]
async fn a_planted_pin_is_not_exported_and_does_not_verify_offline() {
    let pool = fresh("ordo_att_planted_pin").await;
    attest(&pool, 1_757_003_600).await;
    let real = cadence::attestations(&pool, &space()).await.unwrap();
    let real = &real[0];
    let proof = proof_of(&pool, 0, 3).await;
    let pin_time = ordo_commandlog::Checkpoint::PIN_TIME;
    let signer = chain_signer();
    let bytes = ordo_commandlog::Checkpoint::signed_bytes(&space(), real.upto, real.head, pin_time);
    let hex: String = signer
        .sign(&bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    pool.rows(&format!(
        "UPDATE \"$attestations\" SET \"at\" = 0, \"signature\" = '\\x{hex}'::bytea"
    ))
    .await
    .unwrap();
    let exported: serde_json::Value = serde_json::from_str(&proof_of(&pool, 0, 3).await).unwrap();
    assert_eq!(exported["anchors"], serde_json::json!([]));

    // Put in a proof by hand, its signature is good and it is refused.
    let mut doc: serde_json::Value = serde_json::from_str(&proof).unwrap();
    doc["anchors"][0]["at"] = serde_json::json!(0);
    doc["anchors"][0]["signature"] = serde_json::json!(hex);
    let doc = doc.to_string();
    let v = ordo_verify_proof::verify_proof(&doc, Some(&signer.verifier()), None).unwrap();
    assert_eq!((v.ok(), v.verified_markers), (false, 0), "{:?}", v.findings);
    assert!(v.findings[0].detail.contains("time 0"), "{:?}", v.findings);

    // And as a delivery.
    let doc = serde_json::json!({
        "schema": "ordo.attestation/1", "space": space().0, "upto": real.upto,
        "head": real.head.to_string(), "at": 0, "keyId": real.key_id, "signature": hex,
    });
    let v =
        ordo_verify_proof::verify_attestation(&doc.to_string(), Some(&signer.verifier())).unwrap();
    assert_eq!(v.findings.len(), 1, "{:?}", v.findings);
    assert!(v.findings[0].detail.contains("time 0"), "{:?}", v.findings);
}

/// **A pause does not hold back what was written before it**
/// (`plan-tenant-pause.md` §5). The tenant is paused in the registry, as a
/// pause leaves it, before anything is signed.
#[tokio::test(flavor = "multi_thread")]
async fn a_paused_tenants_history_is_signed_and_delivered_during_the_pause() {
    use ordo_host::tenants;
    const CONTROL: &str = "ordo_att_paused_control";
    let control = fresh(CONTROL).await;
    ordo_exec::spacedb::ensure_table(&control)
        .await
        .expect("$spacedb");
    tenants::ensure_table(&control).await.expect("$spaces");
    let ada = tenant_space("spc_b_ada");
    control.rows("DELETE FROM \"$spaces\"").await.unwrap();
    assert!(tenants::reserve(&control, &ada.0, "Ada", "p_ada", 10, None)
        .await
        .unwrap());
    assert!(tenants::activate(&control, &ada.0, 11).await.unwrap());
    let ada_db = tenant_with_history(&control, &ada, "ordo_att_paused_ada").await;
    let (at, mut rx) = listener("HTTP/1.1 204 No Content\r\ncontent-length: 0\r\n\r\n").await;
    let url = format!("https://localhost:{}/attest", at.port());
    register_for(&control, &ada_db, &ada, &url).await;
    tenants::pause(
        &control,
        &ada.0,
        tenants::PAUSED_BY_DEPLOYMENT,
        "billing",
        12,
    )
    .await
    .expect("paused");

    let pools = attached(&control);
    let cfg = DeliveryConfig {
        pools: pools.clone(),
        ..config(space())
    };
    let sup = attestation_workers(&control, CONTROL, pools, cfg).await;
    assert_attests(&receives(&mut rx, "the paused tenant").await, &ada);
    let row = tenants::lookup(&control, &ada.0).await.unwrap().unwrap();
    assert_eq!(row.state, tenants::State::Paused);
    sup.shutdown(Duration::from_secs(5)).await;
}

/// **A tenant's failed delivery is in that tenant's dead letters**, read as
/// the tenant's owner reads them, and in no other tenant's.
#[tokio::test(flavor = "multi_thread")]
async fn a_tenants_failed_delivery_is_its_own_dead_letter() {
    const CONTROL: &str = "ordo_att_dead_control";
    let control = fresh(CONTROL).await;
    ordo_exec::spacedb::ensure_table(&control)
        .await
        .expect("$spacedb");
    let (ada, bea) = (tenant_space("spc_b_ada"), tenant_space("spc_c_bea"));
    let ada_db = tenant_with_history(&control, &ada, "ordo_att_dead_ada").await;
    tenant_with_history(&control, &bea, "ordo_att_dead_bea").await;
    register_for(&control, &ada_db, &ada, "https://localhost:1/attest").await;

    let pools = attached(&control);
    // Loopback is refused here, as in production, and is not tried again.
    let cfg = DeliveryConfig {
        pools: pools.clone(),
        deny: DenyList::categories_only(),
        ..config(space())
    };
    let sup = attestation_workers(&control, CONTROL, pools.clone(), cfg).await;
    let start = std::time::Instant::now();
    while webhook::dead_letters(&control, &ada)
        .await
        .unwrap()
        .is_empty()
        && start.elapsed() < Duration::from_secs(40)
    {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    sup.shutdown(Duration::from_secs(5)).await;

    let ops = ordo_host::attest_ops::AttestOps {
        pools,
        ..attest_ops(&control, Arc::new(ordo_secevent::Recorder::default()))
    };
    let dead = ops.dead_letters(&ada.0).await.expect("read").rows;
    assert_eq!(dead.len(), 1, "{dead:?}");
    assert_eq!(dead[0]["upto"], serde_json::json!(4));
    assert_eq!(dead[0]["kind"], serde_json::json!("denied_address"));
    assert!(ops.dead_letters(&bea.0).await.unwrap().rows.is_empty());

    // Erasing the tenant leaves nothing of it in the control database.
    webhook::forget(&control, &ada).await.expect("forgotten");
    assert!(webhook::sink_spaces(&control).await.unwrap().is_empty());
    assert!(webhook::dead_letters(&control, &ada)
        .await
        .unwrap()
        .is_empty());
}

/// **A tenant's database that is away costs its deliveries no attempt**, and
/// the waits between the tries double up to the most set. Once it was away as
/// long as the setting says, the delivery is a dead letter, and the tenant
/// reads why.
#[tokio::test(flavor = "multi_thread")]
async fn a_delivery_waits_for_a_tenants_database_and_then_says_it_was_away() {
    let control = fresh("ordo_att_away_control").await;
    ordo_exec::spacedb::ensure_table(&control)
        .await
        .expect("$spacedb");
    let gone = tenant_space("spc_a_gone");
    attach(&control, &gone, "ordo_att_away_no_such_db").await;
    register_for(&control, &control, &gone, "https://localhost:1/attest").await;
    waits_in_outbox(&control, &gone, 0).await;
    let cfg = DeliveryConfig {
        pools: attached(&control),
        ..config(space())
    };
    let (metrics, health) = (Metrics::new(), DeliveryHealth::default());
    let start = 1_757_003_601u64;
    let (mut now, mut waits) = (start, Vec::new());
    loop {
        let p = run_pass(&control, &metrics, &cfg, &health, now)
            .await
            .expect("pass");
        if p.dead_lettered == 1 {
            break;
        }
        assert_eq!((p.sent, p.retrying), (0, 1));
        let row = &control
            .rows("SELECT \"next_attempt\", \"attempts\" FROM \"$attestdeliveries\"")
            .await
            .unwrap()[0];
        assert_eq!(row[1].as_deref(), Some("0"), "an attempt was used up");
        let next: u64 = row[0].as_deref().unwrap().parse().unwrap();
        waits.push(next - now);
        now = next;
        assert!(waits.len() < 30, "it never gives up: {waits:?}");
    }
    // A pass takes its time, so each wait may be a second longer.
    let near = |got: u64, want: u64| (want..=want + 2).contains(&got);
    assert!(near(waits[0], 2) && near(waits[3], 16), "{waits:?}");
    assert!(waits.iter().all(|w| *w <= 902), "{waits:?}");
    assert!(near(now - start, 3600), "given up after {}", now - start);

    let ops = attest_ops(&control, Arc::new(ordo_secevent::Recorder::default()));
    let dead = ops.dead_letters(&gone.0).await.expect("read").rows;
    assert_eq!(dead.len(), 1, "{dead:?}");
    assert_eq!(dead[0]["kind"], serde_json::json!("tenant_database_away"));
    assert_eq!(webhook::outbox_depth(&control).await.unwrap(), (0, 1));
}

/// A delivery of `space` in the outbox, at a position nothing attests.
async fn waits_in_outbox(control: &Pool, space: &SpaceId, waits: u32) {
    control
        .rows(&format!(
            "INSERT INTO \"$attestdeliveries\" (\"space\", \"upto\", \"head\", \"waits\") \
             VALUES ('{}', 4, decode(repeat('ab', 32), 'hex'), {waits})",
            space.0
        ))
        .await
        .expect("a delivery waits");
}

/// Accepts every connection, says nothing, and counts those that were open
/// together at most.
async fn silent() -> (SocketAddr, Arc<std::sync::atomic::AtomicUsize>) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let first = tokio::net::lookup_host("localhost:0")
        .await
        .expect("localhost resolves")
        .next()
        .expect("to at least one address");
    let tcp = TcpListener::bind((first.ip(), 0)).await.expect("bind");
    let at = tcp.local_addr().unwrap();
    let most = Arc::new(AtomicUsize::new(0));
    let (seen, open) = (most.clone(), Arc::new(AtomicUsize::new(0)));
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = tcp.accept().await {
            let n = open.fetch_add(1, Ordering::SeqCst) + 1;
            seen.fetch_max(n, Ordering::SeqCst);
            let open = open.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                while matches!(sock.read(&mut buf).await, Ok(n) if n > 0) {}
                open.fetch_sub(1, Ordering::SeqCst);
            });
        }
    });
    (at, most)
}

/// Sign `n` heads of `space`, each over a new entry, an hour apart.
async fn attest_heads(pool: &Pool, space: &SpaceId, n: u64) {
    let signer = chain_signer();
    for i in 0..n {
        let tx = pool.begin().await.unwrap();
        tx.append_group(&group_of(space, i as usize, 1_757_000_000 + i))
            .await
            .unwrap();
        tx.commit().await.unwrap();
        let done = cadence::attest_due(
            pool,
            space,
            &signer,
            &LogPolicy::DEFAULT,
            Timestamp(1_757_000_000 + i * 3600),
        );
        assert!(matches!(done.await, Ok(Attested::Signed(_))));
    }
}

/// Run one pass until `seen` is done, then end it. A pass that ends by itself
/// first is the failure, and says what it did.
async fn pass_until<T>(
    control: &Pool,
    cfg: &DeliveryConfig,
    seen: impl std::future::Future<Output = T>,
) -> T {
    use std::sync::atomic::{AtomicBool, Ordering};
    let (metrics, health) = (Metrics::new(), DeliveryHealth::default());
    let done = AtomicBool::new(false);
    let stop = || done.load(Ordering::SeqCst);
    let pass = run_pass_until(control, &metrics, cfg, &health, 1_757_100_000, &stop);
    tokio::pin!(pass);
    let seen = tokio::select! {
        seen = seen => seen,
        ended = &mut pass => {
            let left = control
                .rows("SELECT \"space\", \"attempts\", \"waits\", \"next_attempt\" FROM \"$attestdeliveries\"")
                .await;
            panic!("the pass ended first: {ended:?}, and left {left:?}");
        }
    };
    done.store(true, Ordering::SeqCst);
    pass.await.expect("the pass");
    seen
}

/// **A destination that never answers delays no other space's delivery**, and
/// has one connection at a time however much waits for it. There are 2 slots
/// here, and the deployment's own needs neither.
#[tokio::test(flavor = "multi_thread")]
async fn a_destination_that_hangs_delays_no_other_spaces_delivery() {
    let pool = fresh("ordo_att_hang").await;
    // Its name sorts first, and it has the most to send.
    let (hangs, ada) = (tenant_space("spc_a_hangs"), tenant_space("spc_b_ada"));
    let (hang_at, most) = silent().await;
    let (ada_at, mut ada_rx) = listener(OK).await;
    let (own_at, mut own_rx) = listener(OK).await;
    let url = |at: SocketAddr| format!("https://localhost:{}/attest", at.port());
    register_for(&pool, &pool, &hangs, &url(hang_at)).await;
    register_for(&pool, &pool, &ada, &url(ada_at)).await;
    register(&pool, &url(own_at)).await;
    attest_heads(&pool, &hangs, 4).await;
    attest_heads(&pool, &ada, 3).await;
    attest_heads(&pool, &space(), 1).await;
    for s in [&hangs, &ada] {
        webhook::enqueue_due(&pool, &pool, s, 1).await.unwrap();
    }
    let cfg = DeliveryConfig {
        at_once: 2,
        // More than the slots: a tenant still never has them all.
        per_space: 16,
        timeout: Duration::from_secs(8),
        pools: Arc::new(ordo_exec::route::SinglePool::new(pool.clone())),
        ..config(space())
    };
    let began = std::time::Instant::now();
    let took = pass_until(&pool, &cfg, async {
        receives(&mut own_rx, "the deployment").await;
        for _ in 0..3 {
            receives(&mut ada_rx, "ada").await;
        }
        began.elapsed()
    })
    .await;
    assert!(
        took < cfg.timeout,
        "they waited for the one that hangs: {took:?}"
    );
    assert_eq!(most.load(std::sync::atomic::Ordering::SeqCst), 1);
}

/// **A pass with more deliveries under way than the pool has connections goes
/// on.** Looking for more waits for a connection that a delivery holds, so the
/// deliveries must go on meanwhile. A regression ends the pass `Saturated`.
#[tokio::test(flavor = "multi_thread")]
async fn a_pass_shares_a_pool_smaller_than_its_deliveries() {
    const DB: &str = "ordo_att_smallpool";
    let pool = fresh(DB).await;
    for i in 0..64 {
        let s = tenant_space(&format!("spc_{i}"));
        register_for(&pool, &pool, &s, "https://localhost:1/attest").await;
        waits_in_outbox(&pool, &s, 0).await;
    }
    let small = Pool::connect(PoolConfig {
        db: DB.to_string(),
        size: 1,
        acquire_timeout: Duration::from_secs(5),
        ..PoolConfig::from_env()
    })
    .await
    .expect("boot");
    let cfg = DeliveryConfig {
        database_wait: Duration::from_secs(30),
        pools: Arc::new(ordo_exec::route::SinglePool::new(small.clone())),
        ..config(space())
    };
    let (metrics, health) = (Metrics::new(), DeliveryHealth::default());
    let p = run_pass(&small, &metrics, &cfg, &health, 1_757_100_000)
        .await
        .expect("the pass");
    // Nothing attests what waits, so each is given up on at its first try.
    assert_eq!((p.sent, p.retrying, p.dead_lettered), (0, 0, 64));
}

/// **Tenants on a database host that is down hold up no other.** 24 are due
/// again at the moment another tenant's first try is, and there are 4 slots.
#[tokio::test(flavor = "multi_thread")]
async fn tenants_on_a_dead_host_hold_up_no_other() {
    let control = fresh("ordo_att_deadhost").await;
    ordo_exec::spacedb::ensure_table(&control)
        .await
        .expect("$spacedb");
    let (dead, _) = silent().await;
    for i in 0..24 {
        let s = tenant_space(&format!("spc_a_{i}"));
        attach_at(
            &control,
            &s,
            &format!("dead_{i}"),
            (dead.ip().to_string(), dead.port()),
        )
        .await;
        register_for(&control, &control, &s, "https://localhost:1/attest").await;
        waits_in_outbox(&control, &s, 1).await;
    }
    let (at, mut rx) = listener("HTTP/1.1 204 No Content\r\ncontent-length: 0\r\n\r\n").await;
    let bea = tenant_space("spc_z_bea");
    let url = format!("https://localhost:{}/attest", at.port());
    register_for(&control, &control, &bea, &url).await;
    attest_heads(&control, &bea, 1).await;
    webhook::enqueue_due(&control, &control, &bea, 1)
        .await
        .unwrap();
    let cfg = DeliveryConfig {
        at_once: 4,
        pools: attached(&control),
        ..config(space())
    };
    let began = std::time::Instant::now();
    let took = pass_until(&control, &cfg, async {
        receives(&mut rx, "bea").await;
        began.elapsed()
    })
    .await;
    assert!(took < Duration::from_secs(2), "bea waited {took:?}");
}

/// **An erased space takes no new rows.** A delivery that was in hand when it
/// was erased writes no dead letter and no retry, and a fan-out under way
/// then writes nothing to the outbox.
#[tokio::test(flavor = "multi_thread")]
async fn an_erased_space_takes_no_new_rows() {
    let control = fresh("ordo_att_erased").await;
    let ada = tenant_space("spc_b_ada");
    register_for(&control, &control, &ada, "https://localhost:1/attest").await;
    attest_heads(&control, &ada, 1).await;
    webhook::enqueue_due(&control, &control, &ada, 1)
        .await
        .unwrap();
    let claimed = claim(&control, 10).await;
    assert_eq!(claimed.len(), 1);

    webhook::forget(&control, &ada).await.expect("forgotten");
    let (d, to) = (&claimed[0], "https://localhost:1/attest");
    for retryable in [true, false] {
        assert_eq!(
            webhook::fail_delivery(&control, d, to, "timed_out: x", retryable, 80)
                .await
                .unwrap(),
            webhook::Failed::Withdrawn
        );
    }
    for give_up_after in [0, 3600] {
        let wait = webhook::AwayWait {
            retry_max: 900,
            give_up_after,
        };
        assert_eq!(
            webhook::postpone_delivery(&control, d, webhook::Away::Tenant, to, "x", wait, 80)
                .await
                .unwrap(),
            webhook::Failed::Withdrawn
        );
    }
    assert!(webhook::known_spaces(&control).await.unwrap().is_empty());

    // The fan-out has read the sink when the erasure takes it.
    register_for(&control, &control, &ada, "https://localhost:1/attest").await;
    control
        .rows("UPDATE \"$attestsinks\" SET \"cursor\" = 0")
        .await
        .unwrap();
    let erasing = control.begin().await.unwrap();
    erasing.rows("DELETE FROM \"$attestsinks\"").await.unwrap();
    let (pool, ada2) = (control.clone(), ada.clone());
    let fan_out = tokio::spawn(async move { webhook::enqueue_due(&pool, &pool, &ada2, 90).await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!fan_out.is_finished(), "it did not wait for the erasure");
    erasing.commit().await.unwrap();
    assert_eq!(fan_out.await.unwrap().unwrap(), 0);
    assert!(webhook::known_spaces(&control).await.unwrap().is_empty());
}

/// What a replica claims of the tenants' deliveries at `now`, one of each.
async fn claim(pool: &Pool, now: u64) -> Vec<webhook::Delivery> {
    let room = webhook::Room {
        whose: webhook::Whose::AllBut(&space()),
        n: 8,
        per_space: 1,
        held_for: Duration::from_secs(60),
    };
    webhook::claim_deliveries(pool, now, &room).await.unwrap()
}

/// The claims of `control` end now, as when their process died long ago.
async fn claims_end(control: &Pool) {
    control
        .rows("UPDATE \"$attestdeliveries\" SET \"claimed_until\" = 0")
        .await
        .unwrap();
}

/// **One tenant's heads go out one at a time and in order, whichever replica
/// sends each.** The claim of one replica holds the tenant's next head back
/// from the other, and so does a head that waits for its next try. Another
/// tenant's is held back by neither.
#[tokio::test(flavor = "multi_thread")]
async fn a_tenants_next_head_waits_for_the_one_before_it_on_every_replica() {
    let a = fresh("ordo_att_inorder").await;
    let b = Pool::connect(a.config().clone()).await.expect("replica b");
    let (ada, bea) = (tenant_space("spc_b_ada"), tenant_space("spc_c_bea"));
    for (s, heads) in [(&ada, 2), (&bea, 1)] {
        register_for(&a, &a, s, "https://localhost:1/attest").await;
        attest_heads(&a, s, heads).await;
        webhook::enqueue_due(&a, &a, s, 1).await.unwrap();
    }
    let what = |claimed: &[webhook::Delivery]| -> Vec<(String, u64)> {
        let mut what: Vec<_> = claimed
            .iter()
            .map(|d| (d.space.0.clone(), d.upto))
            .collect();
        what.sort();
        what
    };
    let (ada1, ada2) = ((ada.0.clone(), 1), (ada.0.clone(), 2));
    // At the same moment, as 2 replicas do.
    let (on_a, on_b) = tokio::join!(claim(&a, 10), claim(&b, 10));
    let both = [on_a, on_b].concat();
    assert_eq!(what(&both), [ada1.clone(), (bea.0.clone(), 1)]);
    assert!(claim(&b, 10).await.is_empty(), "ada's second went beside");

    let d = both.iter().find(|d| d.space == ada).unwrap();
    let failed = webhook::fail_delivery(&a, d, "x", "timed_out: x", true, 10).await;
    assert_eq!(failed.unwrap(), webhook::Failed::Retrying { at: 12 });
    assert!(claim(&b, 11).await.is_empty(), "ada's second went before");
    let again = claim(&b, 12).await;
    assert_eq!(what(&again), [ada1]);
    assert!(webhook::finish_delivery(&b, &again[0]).await.unwrap());
    let next = claim(&a, 12).await;
    assert_eq!(what(&next), [ada2]);

    // A head that is given up on holds nothing back either.
    let gone = webhook::fail_delivery(&a, &next[0], "x", "timed_out: x", false, 12).await;
    assert_eq!(gone.unwrap(), webhook::Failed::DeadLettered);
}

/// **2 replicas that deliver at once send one tenant's heads in order, and
/// never 2 together.** The receiver refuses the first one once.
#[tokio::test(flavor = "multi_thread")]
async fn two_replicas_deliver_one_tenants_heads_in_order() {
    const BUSY: &str = "HTTP/1.1 503 Busy\r\ncontent-length: 0\r\n\r\n";
    let a = fresh("ordo_att_replicas").await;
    let b = Pool::connect(a.config().clone()).await.expect("replica b");
    let ada = tenant_space("spc_b_ada");
    let takes = Duration::from_millis(50);
    let (at, mut rx, most) = listener_answering(|n| if n == 0 { BUSY } else { OK }, takes).await;
    let url = format!("https://localhost:{}/attest", at.port());
    register_for(&a, &a, &ada, &url).await;
    attest_heads(&a, &ada, 5).await;
    webhook::enqueue_due(&a, &a, &ada, 1).await.unwrap();
    let replica = |pool: Pool| {
        let cfg = DeliveryConfig {
            pools: Arc::new(ordo_exec::route::SinglePool::new(pool.clone())),
            ..config(space())
        };
        tokio::spawn(async move {
            let (metrics, health) = (Metrics::new(), DeliveryHealth::default());
            loop {
                let now = pool.now_secs().await.expect("the time");
                run_pass(&pool, &metrics, &cfg, &health, now)
                    .await
                    .expect("a pass");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
    };
    let running = [replica(a.clone()), replica(b)];
    let mut got = Vec::new();
    for _ in 0..6 {
        let seen = receives(&mut rx, "ada").await;
        got.push(seen.header("x-ordo-position").unwrap());
    }
    assert_eq!(got, ["1", "1", "2", "3", "4", "5"]);
    assert_eq!(most.load(std::sync::atomic::Ordering::SeqCst), 1);
    for r in running {
        r.abort();
    }
}

/// **A sender whose claim ended and was taken again changes nothing.** The
/// delivery is the second replica's: the first one's late answer, whichever it
/// is, neither removes the row, nor opens it under the second, nor writes a
/// dead letter.
#[tokio::test(flavor = "multi_thread")]
async fn a_late_sender_changes_nothing_of_a_claim_taken_again() {
    let a = fresh("ordo_att_fence").await;
    let b = Pool::connect(a.config().clone()).await.expect("replica b");
    let ada = tenant_space("spc_b_ada");
    register_for(&a, &a, &ada, "https://localhost:1/attest").await;
    attest_heads(&a, &ada, 1).await;
    webhook::enqueue_due(&a, &a, &ada, 1).await.unwrap();

    let late = claim(&a, 10).await.remove(0);
    // Whatever a replica's own clock says, the claim stands.
    assert!(claim(&b, 1_000_000_000_000).await.is_empty());
    claims_end(&a).await;
    let second = claim(&b, 10).await.remove(0);
    assert_eq!((late.attempts, second.attempts), (1, 2));

    let wait = webhook::AwayWait {
        retry_max: 900,
        give_up_after: 0,
    };
    for retryable in [true, false] {
        let done = webhook::fail_delivery(&a, &late, "x", "timed_out: x", retryable, 10).await;
        assert_eq!(done.unwrap(), webhook::Failed::Withdrawn);
    }
    let done = webhook::postpone_delivery(&a, &late, webhook::Away::Tenant, "x", "x", wait, 10);
    assert_eq!(done.await.unwrap(), webhook::Failed::Withdrawn);
    assert!(!webhook::finish_delivery(&a, &late).await.unwrap());
    assert_eq!(webhook::outbox_depth(&a).await.unwrap(), (1, 0));
    assert!(claim(&a, 10).await.is_empty(), "opened under the second");
    assert!(webhook::finish_delivery(&b, &second).await.unwrap());
}

/// **A delivery none of whose tries ended in time is given up.** It was
/// taken again for ever, and held the tenant's newer heads back with no dead
/// letter. It is not sent a 6th time, and the next head goes out.
#[tokio::test(flavor = "multi_thread")]
async fn a_delivery_whose_every_try_overran_is_a_dead_letter() {
    let control = fresh("ordo_att_overrun").await;
    let ada = tenant_space("spc_b_ada");
    let (at, mut rx) = listener(OK).await;
    let url = format!("https://localhost:{}/attest", at.port());
    register_for(&control, &control, &ada, &url).await;
    attest_heads(&control, &ada, 2).await;
    webhook::enqueue_due(&control, &control, &ada, 1)
        .await
        .unwrap();
    for tried in 1..=5 {
        let claimed = claim(&control, 10).await;
        assert_eq!((claimed[0].upto, claimed[0].attempts), (1, tried));
        claims_end(&control).await;
    }
    let cfg = DeliveryConfig {
        pools: Arc::new(ordo_exec::route::SinglePool::new(control.clone())),
        ..config(space())
    };
    let (metrics, health) = (Metrics::new(), DeliveryHealth::default());
    let pass = run_pass(&control, &metrics, &cfg, &health, 10).await;
    let pass = pass.expect("a pass");
    assert_eq!((pass.dead_lettered, pass.sent), (1, 1));
    let seen = receives(&mut rx, "ada").await;
    assert_eq!(seen.header("x-ordo-position").as_deref(), Some("2"));
    let dead = webhook::dead_letters(&control, &ada).await.unwrap();
    assert_eq!((dead.len(), dead[0].upto, dead[0].attempts), (1, 1, 5));
    assert_eq!(
        ordo_host::attest_ops::failure_kind(&dead[0].reason),
        "out_of_time"
    );
    assert_eq!(dead[0].destination, url);
}

/// A look at a long outbox reads the oldest rows of each space by index, and
/// not the rest.
#[tokio::test(flavor = "multi_thread")]
async fn the_order_of_the_outbox_is_read_from_its_index() {
    let control = fresh("ordo_att_order_index").await;
    control
        .rows(
            "INSERT INTO \"$attestdeliveries\" (\"space\", \"upto\", \"head\") \
             SELECT 'spc_' || n % 50, n, decode(repeat('ab', 32), 'hex') \
             FROM generate_series(1, 5000) n",
        )
        .await
        .unwrap();
    control.rows("ANALYZE \"$attestdeliveries\"").await.unwrap();
    let oldest = webhook::oldest_sql("\"space\" <> 'spc_7'", 1);
    let sql = format!("WITH RECURSIVE {oldest} SELECT * FROM \"oldest\"");
    assert_eq!(control.rows(&sql).await.unwrap().len(), 49);
    let plan = control.rows(&format!("EXPLAIN {sql}")).await.unwrap();
    let plan = format!("{plan:?}");
    assert!(plan.contains("$attestdeliveries_order"), "{plan}");
    assert!(!plan.contains("Seq Scan"), "{plan}");
}

/// Every tenant has a database, and the control database does not say where:
/// it fails at once, or `hangs`.
struct ControlAway {
    hangs: bool,
}

impl PoolResolver for ControlAway {
    fn resolve<'a>(&'a self, space: &'a ordo_crypto::SpaceId) -> Resolving<'a> {
        NoTenants.resolve(space)
    }
    fn locate<'a>(&'a self, _: &'a ordo_crypto::SpaceId) -> ordo_exec::route::Locating<'a> {
        Box::pin(async move {
            if self.hangs {
                std::future::pending::<()>().await;
            }
            Err(ordo_exec::PoolError::db("the control database is away"))
        })
    }
    fn targets<'a>(&'a self) -> Targets<'a> {
        NoTenants.targets()
    }
}

/// **A fault of the control database is its own kind, and never a tenant's.**
/// It costs a delivery no attempt. Time that one database was away does not
/// count toward giving up on the other.
#[tokio::test(flavor = "multi_thread")]
async fn a_control_database_that_is_away_is_not_called_the_tenants() {
    let control = fresh("ordo_att_ctlaway").await;
    let ada = tenant_space("spc_b_ada");
    register_for(&control, &control, &ada, "https://localhost:1/attest").await;
    waits_in_outbox(&control, &ada, 0).await;
    let (metrics, health) = (Metrics::new(), DeliveryHealth::default());
    let with = |pools: Arc<dyn PoolResolver>| DeliveryConfig {
        pools,
        ..config(space())
    };
    let row = || async {
        let sql = "SELECT \"away_kind\", \"away_since\", \"attempts\" FROM \"$attestdeliveries\"";
        control.rows(sql).await.unwrap().remove(0)
    };
    let t = 1_757_003_601u64;
    for (i, hangs) in [false, true].into_iter().enumerate() {
        let cfg = with(Arc::new(ControlAway { hangs }));
        let p = run_pass(&control, &metrics, &cfg, &health, t + 100 * i as u64).await;
        assert_eq!(p.expect("a pass").retrying, 1);
        let row = row().await;
        assert_eq!(row[0].as_deref(), Some("control_database_away"));
        assert_eq!(row[2].as_deref(), Some("0"), "an attempt was used up");
    }
    // The tenant's own goes away as the other comes back, long after.
    let late = t + 3600 * 2;
    let p = run_pass(
        &control,
        &metrics,
        &with(Arc::new(NoTenants)),
        &health,
        late,
    )
    .await;
    assert_eq!(p.expect("a pass").retrying, 1, "given up at once");
    let now = row().await;
    assert_eq!(now[0].as_deref(), Some("tenant_database_away"));
    let since: u64 = now[1].as_deref().unwrap().parse().unwrap();
    assert!(since >= late, "{since}");

    let cfg = DeliveryConfig {
        away: webhook::AwayWait {
            retry_max: 900,
            give_up_after: 0,
        },
        ..with(Arc::new(ControlAway { hangs: false }))
    };
    let p = run_pass(&control, &metrics, &cfg, &health, late + 3600).await;
    assert_eq!(p.expect("a pass").dead_lettered, 1);
    let ops = attest_ops(&control, Arc::new(ordo_secevent::Recorder::default()));
    let dead = ops.dead_letters(&ada.0).await.expect("read").rows;
    assert_eq!(dead[0]["kind"], serde_json::json!("control_database_away"));
}

/// **A leader that is killed part way through a period loses it for no
/// space.** What it had not signed for is written down, so the next leader
/// does those now, and not the ones that were done. The period is not due
/// again for an hour here, and a second replica that asks for it gets nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_period_a_killed_leader_left_is_finished_by_the_next_one() {
    const CONTROL: &str = "ordo_att_killed_control";
    let control = fresh(CONTROL).await;
    ordo_exec::spacedb::ensure_table(&control)
        .await
        .expect("$spacedb");
    let (ada, bea) = (tenant_space("spc_b_ada"), tenant_space("spc_c_bea"));
    let gone = tenant_space("spc_d_gone");
    let ada_db = tenant_with_history(&control, &ada, "ordo_att_killed_ada").await;
    let bea_db = tenant_with_history(&control, &bea, "ordo_att_killed_bea").await;
    let (at, mut rx) = listener(OK).await;
    let url = format!("https://localhost:{}/attest", at.port());
    register_for(&control, &ada_db, &ada, &url).await;
    register_for(&control, &bea_db, &bea, &url).await;
    register_for(&control, &control, &gone, &url).await;
    let now = control.now_secs().await.unwrap() as i64;
    let tx = control.begin().await.unwrap();
    tx.schedule(cadence::ATTEST_SCHEDULE, 0).await.unwrap();
    tx.commit().await.unwrap();

    // The leader claims the period, does the deployment's own and bea, and
    // is killed. Meanwhile a third one's destination is removed.
    let (policy, own) = (LogPolicy::DEFAULT, space());
    let claims = || cadence::claim_attest_tick(&control, &policy, &own, now);
    let (one, two) = tokio::join!(claims(), claims());
    assert!(one.unwrap() ^ two.unwrap(), "2 replicas have one period");
    let owed = cadence::attest_owed(&control).await.unwrap();
    assert_eq!(owed.len(), 4, "{owed:?}");
    for done in [&space(), &bea] {
        cadence::attest_settled(&control, done).await.unwrap();
    }
    webhook::deregister_sink(&control, &gone).await.unwrap();
    assert!(!claims().await.unwrap());

    let pools = attached(&control);
    let cfg = DeliveryConfig {
        pools: pools.clone(),
        ..config(space())
    };
    let sup = workers_as_scheduled(&control, CONTROL, pools, cfg).await;
    assert_attests(&receives(&mut rx, "ada").await, &ada);
    let start = std::time::Instant::now();
    while !cadence::attest_owed(&control).await.unwrap().is_empty() {
        assert!(start.elapsed() < Duration::from_secs(20), "still owed");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    sup.shutdown(Duration::from_secs(5)).await;
    let bea_signed = cadence::attestations(&bea_db, &bea).await.unwrap();
    assert!(bea_signed.is_empty(), "one that was done was done again");
}

/// **A shutdown part way through the tenants loses none of them.** The ones
/// not reached stay owed, so the next leader signs them now and not an hour
/// later.
#[tokio::test(flavor = "multi_thread")]
async fn a_pass_a_shutdown_stopped_is_finished_by_the_next_leader() {
    const CONTROL: &str = "ordo_att_resume_control";
    let control = fresh(CONTROL).await;
    ordo_exec::spacedb::ensure_table(&control)
        .await
        .expect("$spacedb");
    let (slow, ada) = (tenant_space("spc_a_slow"), tenant_space("spc_b_ada"));
    let (dead, _) = silent().await;
    attach_at(
        &control,
        &slow,
        "slow",
        (dead.ip().to_string(), dead.port()),
    )
    .await;
    register_for(&control, &control, &slow, "https://localhost:1/attest").await;
    let ada_db = tenant_with_history(&control, &ada, "ordo_att_resume_ada").await;
    let (at, mut rx) = listener("HTTP/1.1 204 No Content\r\ncontent-length: 0\r\n\r\n").await;
    let url = format!("https://localhost:{}/attest", at.port());
    register_for(&control, &ada_db, &ada, &url).await;
    let workers = || {
        let pools = attached(&control);
        let cfg = DeliveryConfig {
            pools: pools.clone(),
            ..config(space())
        };
        (pools, cfg)
    };
    let due = || async {
        let sql = format!(
            "SELECT \"next_due\" FROM \"$schedules\" WHERE \"name\" = '{}'",
            cadence::ATTEST_SCHEDULE
        );
        let rows = control.rows(&sql).await.unwrap();
        rows[0][0].as_deref().unwrap().parse::<u64>().unwrap()
    };

    let (pools, cfg) = workers();
    let sup = attestation_workers(&control, CONTROL, pools, cfg).await;
    // The pass has the period, and waits for the first tenant's database.
    let start = std::time::Instant::now();
    while due().await == 0 && start.elapsed() < Duration::from_secs(40) {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    sup.shutdown(Duration::from_secs(10)).await;
    assert!(
        cadence::attestations(&ada_db, &ada)
            .await
            .unwrap()
            .is_empty(),
        "the shutdown came too late to stop the walk"
    );

    let (pools, cfg) = workers();
    let sup = workers_as_scheduled(&control, CONTROL, pools, cfg).await;
    assert_attests(&receives(&mut rx, "ada").await, &ada);
    sup.shutdown(Duration::from_secs(5)).await;
}

/// **Setting a destination needs only the control database.** A tenant's
/// database that is away refuses nothing, and neither does one with no table
/// for attestations, which is not made here. Where the series starts is read
/// at the first signing, so the receiver is still sent nothing from before.
#[tokio::test(flavor = "multi_thread")]
async fn a_destination_is_set_while_the_tenants_database_is_away() {
    let control = fresh("ordo_att_setaway_control").await;
    ordo_exec::spacedb::ensure_table(&control)
        .await
        .expect("$spacedb");
    let (gone, ada) = (tenant_space("spc_a_gone"), tenant_space("spc_b_ada"));
    attach(&control, &gone, "ordo_att_setaway_no_such_db").await;
    let ada_db = tenant_with_history(&control, &ada, "ordo_att_setaway_ada").await;
    ada_db
        .rows("DROP TABLE \"$attestations\"")
        .await
        .expect("dropped");
    let ops = ordo_host::attest_ops::AttestOps {
        pools: attached(&control),
        ..attest_ops(&control, Arc::new(ordo_secevent::Recorder::default()))
    };
    let set = |s: SpaceId| {
        let ops = &ops;
        async move {
            let url = "https://hooks.example.invalid/attest";
            let canonical = ordo_egress::HttpsUrl::parse(url).unwrap().canonical();
            let o = owner();
            let sig = o.sign(&webhook::consent_bytes(&s, &canonical));
            let sig: String = sig.iter().map(|b| format!("{b:02x}")).collect();
            let sent = bound(&[
                ("destination", url),
                ("ownerKeyId", o.key_id()),
                ("ownerKey", &o.verifier().public_hex()),
                ("signature", &sig),
            ]);
            ops.attest_to(&s.0, &sent, "usr_owner")
                .await
                .expect("set")
                .rows[0]
                .clone()
        }
    };
    let row = set(ada.clone()).await;
    assert_eq!(row["watchingFrom"], serde_json::json!(0));
    assert!(!ada_db.table_exists("$attestations").await.unwrap());
    let row = set(gone.clone()).await;
    assert_eq!(row["outcome"], "set");
    assert_eq!(row["watchingFrom"], serde_json::Value::Null);

    // The database is back, with a head signed before.
    let chain = fresh("ordo_att_setaway_back").await;
    attest_heads(&chain, &gone, 2).await;
    let none = webhook::enqueue_due(&control, &chain, &gone, 1).await;
    assert_eq!(none.unwrap(), 0, "sent before the start was known");
    webhook::settle_start(&control, &chain, &gone)
        .await
        .unwrap();
    let sink = webhook::read_sink(&control, &gone).await.unwrap().unwrap();
    assert_eq!((sink.cursor, sink.start_known), (2, true));
}

/// **The fan-out reads a long series in pages and misses nothing of it**: an
/// orphan and a dead letter are left out, wherever in a page they are.
#[tokio::test(flavor = "multi_thread")]
async fn a_long_series_is_put_in_the_outbox_whole() {
    let pool = fresh("ordo_att_pages").await;
    register(&pool, "https://localhost:1/attest").await;
    append_n(&pool, 450, 1_757_000_000).await;
    pool.rows(
        "INSERT INTO \"$attestations\" \
         SELECT \"space\", \"idx\" + 1, \"hash\", 1, 'k', '\\x00' FROM \"$commandlog\"",
    )
    .await
    .expect("one for each entry");
    pool.rows(
        "INSERT INTO \"$attestations\" \
         SELECT \"space\", \"upto\", decode(repeat('ab', 32), 'hex'), 1, 'k', '\\x00' \
         FROM \"$attestations\" WHERE \"upto\" IN (1, 200, 201, 450)",
    )
    .await
    .expect("orphans");
    pool.rows(
        "INSERT INTO \"$attestdeadletters\" \
         (\"space\", \"upto\", \"head\", \"destination\", \"attempts\", \"at\", \"reason\") \
         SELECT \"space\", \"idx\" + 1, \"hash\", 'd', 5, 1, 'r' FROM \"$commandlog\" \
         WHERE \"idx\" = 299",
    )
    .await
    .expect("a dead letter");
    let queued = webhook::enqueue_due(&pool, &pool, &space(), 1).await;
    assert_eq!(queued.unwrap(), 449);
    assert_eq!(webhook::outbox_depth(&pool).await.unwrap(), (449, 1));
    let sink = webhook::read_sink(&pool, &space()).await.unwrap().unwrap();
    assert_eq!(sink.cursor, 450);
    let again = webhook::enqueue_due(&pool, &pool, &space(), 1).await;
    assert_eq!(again.unwrap(), 0);
}

/// **A restore of a tenant reopens its destination's window.** The chain is
/// in the tenant's database and the sink in the control database, and the
/// new heads at the positions restored must reach the receiver.
#[tokio::test(flavor = "multi_thread")]
async fn a_restore_of_a_tenant_moves_the_cursor_of_its_sink() {
    use ordo_exec::undo::{self, RestoreRecord};
    let control = fresh("ordo_att_restore_control").await;
    let chain = fresh("ordo_att_restore_tenant").await;
    let ada = tenant_space("spc_b_ada");
    append_for(&chain, &ada, 4).await;
    register_for(&control, &chain, &ada, "https://localhost:1/attest").await;
    control
        .rows("UPDATE \"$attestsinks\" SET \"cursor\" = 99")
        .await
        .unwrap();
    let witness = ordo_exec::witness::Witness::new(control.clone());
    witness.ensure_table().await.expect("$chainwitness");
    let r = undo::record_restore(
        &chain,
        &witness,
        &ada,
        RestoreRecord {
            operator: "ops@example.test".into(),
            source: ordo_commandlog::RestoreSource::Pitr {
                at: Timestamp(1_757_000_100),
            },
            pre_restore_head: None,
            again: false,
            restored_from: None,
        },
    )
    .await
    .expect("recorded");
    assert!(r.cursor_reset, "the sink was not found");
    let sink = webhook::read_sink(&control, &ada).await.unwrap().unwrap();
    assert_eq!(sink.cursor, r.restored_from.0 + 1);
}
