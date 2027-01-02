//! The client against a stand-in service on a real socket.

use super::*;
use ed25519_dalek::SigningKey;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

const CHECK: Duration = Duration::from_millis(50);
/// No full read comes due in a test that says so.
const NEVER: Duration = Duration::from_secs(3600);
/// Far over a check, for what must happen.
const SOON: Duration = Duration::from_secs(10);

fn key(seed: u8) -> SigningKey {
    SigningKey::from_bytes(&[seed; 32])
}

fn kid(seed: u8) -> String {
    deployment_token::key_id(&key(seed).verifying_key())
}

fn set_of(seeds: &[u8]) -> String {
    let keys: Vec<Value> = seeds
        .iter()
        .map(|s| deployment_token::public_jwk(&kid(*s), &key(*s).verifying_key()))
        .collect();
    serde_json::json!({ "keys": keys }).to_string()
}

/// How the stand-in, or a proxy before it, treats an `ETag`.
#[derive(Clone, Copy, PartialEq)]
enum Tags {
    Kept,
    /// An older service, or a proxy that strips it.
    None,
    /// A proxy that does not pass `If-None-Match` on.
    ConditionLost,
}

struct State {
    seeds: Vec<u8>,
    tags: Tags,
    down: bool,
    /// The sets other replicas behind the address hold, each with its mark:
    /// request N is answered by replica N. Empty, `seeds` is the one.
    replicas: Vec<(Vec<u8>, &'static str)>,
    /// The status each request got, in order.
    answered: Vec<u16>,
    requests: Vec<String>,
}

#[derive(Clone)]
struct Service(Arc<std::sync::Mutex<State>>, String);

impl Service {
    async fn start(seeds: &[u8], tags: Tags) -> Service {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let state = Arc::new(std::sync::Mutex::new(State {
            seeds: seeds.to_vec(),
            tags,
            down: false,
            replicas: Vec::new(),
            answered: Vec::new(),
            requests: Vec::new(),
        }));
        let shared = state.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut request = [0u8; 2048];
                let n = socket.read(&mut request).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&request[..n]).to_lowercase();
                let answer = shared.lock().unwrap().answer(request);
                let _ = socket.write_all(answer.as_bytes()).await;
            }
        });
        Service(state, url)
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.0.lock().unwrap()
    }

    /// Requests answered with the whole set.
    fn whole(&self) -> usize {
        self.state().answered.iter().filter(|s| **s == 200).count()
    }

    fn client(&self, refresh: Duration) -> KeySetClient {
        let limits = KeySetLimits {
            refresh,
            ..limits()
        };
        KeySetClient::new(
            "test",
            DoorUrl::parse(&self.1).unwrap(),
            limits,
            Arc::new(|| 1),
        )
    }
}

impl State {
    fn answer(&mut self, request: String) -> String {
        let turn = self.answered.len() % self.replicas.len().max(1);
        let mark = match self.replicas.get(turn).cloned() {
            Some((seeds, mark)) => {
                self.seeds = seeds;
                format!("{KEY_SET_MARK_HEADER}: {mark}\r\n")
            }
            None => String::new(),
        };
        let tag = format!("\"{:?}\"", self.seeds).replace(", ", "-");
        let named = request.contains(&format!("if-none-match: {tag}"));
        self.requests.push(request);
        let (status, body) = if self.down {
            (503, String::new())
        } else if named && self.tags == Tags::Kept {
            (304, String::new())
        } else {
            (200, set_of(&self.seeds))
        };
        self.answered.push(status);
        let etag = match self.tags {
            Tags::None => String::new(),
            _ => format!("etag: {tag}\r\n"),
        };
        format!(
            "HTTP/1.1 {status} X\r\n{etag}{mark}content-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
    }
}

fn limits() -> KeySetLimits {
    KeySetLimits {
        refresh: NEVER,
        check: CHECK,
        unknown_kid_gap_secs: UNKNOWN_KID_GAP_SECS,
        restored_after_secs: RESTORED_AFTER_SECS,
        tries: TRIES,
        timeout: Duration::from_secs(5),
        timeout_setting: "TEST_TIMEOUT",
        max_bytes: 1024,
        max_bytes_setting: "TEST_MAX_BYTES",
    }
}

fn has(c: &KeySetClient, seed: u8) -> bool {
    c.held().is_some_and(|j| j.has(&kid(seed)))
}

async fn until(what: &str, mut is: impl FnMut() -> bool) {
    let begun = tokio::time::Instant::now();
    while !is() {
        assert!(begun.elapsed() < SOON, "not in time: {what}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Follow in a task that ends with the test.
fn follow(c: KeySetClient) -> Arc<KeySetClient> {
    let c = Arc::new(c);
    let following = c.clone();
    tokio::spawn(async move { following.follow().await });
    c
}

#[tokio::test]
async fn a_retired_key_is_gone_at_the_next_check_and_an_unchanged_set_is_not_read_again() {
    let s = Service::start(&[1, 2], Tags::Kept).await;
    let c = s.client(NEVER);
    c.refresh().await.unwrap();
    let c = follow(c);
    until("5 checks", || s.state().answered.len() > 5).await;
    assert_eq!(s.whole(), 1, "the boot's: every check was a 304");
    assert!(has(&c, 1) && has(&c, 2));

    s.state().seeds = vec![2];
    until("the retired key is gone", || !has(&c, 1)).await;
    assert!(has(&c, 2));
    assert_eq!(s.whole(), 2, "one read for one change");
    // So that no proxy on the way answers from its own copy.
    let every = s.state().requests.clone();
    assert!(every.iter().all(|r| r.contains("cache-control: no-cache")));
}

#[tokio::test]
async fn without_an_etag_each_check_reads_the_set_whole_and_says_so() {
    let s = Service::start(&[1, 2], Tags::None).await;
    let c = s.client(NEVER);
    c.refresh().await.unwrap();
    assert!(c.told_no_tag.load(Ordering::SeqCst));
    let c = follow(c);
    s.state().seeds = vec![2];
    until("the retired key is gone", || !has(&c, 1)).await;
    // The service is upgraded: the checks ask with a tag again.
    s.state().tags = Tags::Kept;
    until("a 304", || s.state().answered.contains(&304)).await;
}

/// A replica of an older release, in the middle of an upgrade.
#[tokio::test]
async fn one_answer_without_an_etag_does_not_stop_the_checks() {
    let s = Service::start(&[1, 2], Tags::Kept).await;
    let c = s.client(NEVER);
    c.refresh().await.unwrap();
    s.state().tags = Tags::None;
    s.state().seeds = vec![1, 2, 3];
    c.check().await.unwrap();
    assert!(has(&c, 3));
    s.state().tags = Tags::Kept;
    s.state().seeds = vec![2];
    c.check().await.unwrap();
    assert!(!has(&c, 1));
}

/// Two replicas behind one address, one of which has not heard.
#[tokio::test]
async fn a_replica_that_is_behind_never_takes_the_client_back() {
    let s = Service::start(&[], Tags::Kept).await;
    let old = (vec![1], "1 100");
    let new = (vec![2], "3 130");
    s.state().replicas = vec![old.clone(), new.clone()];
    let c = s.client(NEVER);
    c.refresh().await.unwrap();
    assert!(has(&c, 1), "all that replica knows");
    for _ in 0..9 {
        c.check().await.unwrap();
        assert!(has(&c, 2) && !has(&c, 1));
        c.refresh().await.unwrap();
        assert!(has(&c, 2) && !has(&c, 1));
    }
    // With that replica alone answering, it is said and the set stays.
    s.state().replicas = vec![old];
    let e = c.check().await.unwrap_err();
    assert!(e.to_string().contains("older key set"), "{e}");
    assert!(has(&c, 2) && !has(&c, 1));

    // A database restored from a backup counts fewer changes, and was read
    // well after the set held: it is the service's set now. Not at the 60 s.
    s.state().replicas = vec![(vec![3], "2 190")];
    c.check().await.unwrap_err();
    assert!(has(&c, 2) && !has(&c, 3));
    s.state().replicas = vec![(vec![3], "2 191")];
    c.check().await.unwrap();
    assert!(has(&c, 3) && !has(&c, 2));
}

/// The same keys under a higher count: then a replica with the count held
/// before is behind.
#[tokio::test]
async fn a_304_raises_the_count_held_and_the_copy_gets_it() {
    let s = Service::start(&[], Tags::Kept).await;
    let copy = Arc::new(Copy::default());
    copy.0.lock().unwrap().push("the first write fails".into());
    let c = s.client(NEVER).keeping(copy.clone());
    s.state().replicas = vec![(vec![2], "1 100")];
    c.refresh().await.unwrap();
    s.state().replicas = vec![(vec![2], "3 130")];
    c.check().await.unwrap();
    assert_eq!(s.state().answered, [200, 304]);
    assert!(copy.0.lock().unwrap().last().unwrap().contains("3 130"));
    s.state().replicas = vec![(vec![1], "1 190")];
    c.check().await.unwrap_err();
    assert!(has(&c, 2) && !has(&c, 1));
}

/// The same keys under a lower count: a replica that is behind, until it is
/// a restored database's.
#[test]
fn a_304_from_behind_moves_nothing() {
    let held = Mark {
        changes: 5,
        as_of: 100,
    };
    let now = |changes, as_of| held.confirmed(Mark { changes, as_of }, 60).to_string();
    assert_eq!(now(3, 160), "5 100");
    assert_eq!(now(3, 161), "3 161");
    assert_eq!(now(5, 90), "5 100");
    assert_eq!(now(7, 90), "7 100");
}

/// The service is rolled back to a release that sends no count, and then
/// upgraded again.
#[tokio::test]
async fn a_service_with_no_count_is_believed() {
    let s = Service::start(&[], Tags::Kept).await;
    let c = s.client(NEVER);
    s.state().replicas = vec![(vec![1, 2], "3 130")];
    c.refresh().await.unwrap();
    s.state().replicas = vec![];
    s.state().seeds = vec![2];
    c.check().await.unwrap();
    assert!(has(&c, 2) && !has(&c, 1));
    s.state().replicas = vec![(vec![3], "4 140")];
    c.check().await.unwrap();
    assert!(has(&c, 3) && !has(&c, 2));
}

#[tokio::test]
async fn a_stored_copy_keeps_its_mark_across_a_restart() {
    let s = Service::start(&[], Tags::Kept).await;
    s.state().replicas = vec![(vec![2], "3 130")];
    let copy = Arc::new(Copy::default());
    copy.0.lock().unwrap().push("the first write fails".into());
    let c = s.client(NEVER).keeping(copy.clone());
    c.refresh().await.unwrap();
    let stored = copy.0.lock().unwrap().last().unwrap().clone();

    s.state().replicas = vec![(vec![1], "1 100")];
    let c = s.client(NEVER);
    c.hold_copy(&stored, 7);
    c.refresh().await.unwrap_err();
    assert!(has(&c, 2) && !has(&c, 1));
}

/// A token that names key `seed`, signed by nobody.
fn token(seed: u8) -> String {
    let header = serde_json::json!({"alg": "EdDSA", "kid": kid(seed)}).to_string();
    let b64 = ordo_identity::webauthn::b64url_encode;
    format!(
        "{}.{}.{}",
        b64(header.as_bytes()),
        b64(b"{}"),
        b64(&[0; 64])
    )
}

#[tokio::test]
async fn a_read_that_failed_does_not_spend_the_gap_of_a_new_key() {
    let s = Service::start(&[1], Tags::Kept).await;
    let now = Arc::new(AtomicU64::new(100));
    let clock = now.clone();
    let limits = KeySetLimits {
        check: Duration::from_secs(10),
        ..limits()
    };
    let url = DoorUrl::parse(&s.1).unwrap();
    let read = Arc::new(move || clock.load(Ordering::SeqCst));
    let c = KeySetClient::new("test", url, limits, read);
    c.refresh().await.unwrap();
    s.state().down = true;
    c.prepare(&token(2)).await;
    let asked = s.state().answered.len();
    c.prepare(&token(2)).await;
    assert_eq!(s.state().answered.len(), asked, "not again at once");
    s.state().down = false;
    s.state().seeds = vec![1, 2];
    now.store(110, Ordering::SeqCst);
    c.prepare(&token(2)).await;
    assert!(has(&c, 2));
    // That one could bring a key, so the next waits out the whole gap.
    let asked = s.state().answered.len();
    now.store(130, Ordering::SeqCst);
    c.prepare(&token(9)).await;
    assert_eq!(s.state().answered.len(), asked);
}

/// A store that never ends.
struct Stuck;

#[async_trait::async_trait]
impl KeepSet for Stuck {
    async fn keep(&self, _: &str, _: &str, _: u64) -> Result<(), StoreFault> {
        std::future::pending().await
    }
}

#[tokio::test]
async fn a_store_that_hangs_holds_up_no_check() {
    let s = Service::start(&[1, 2], Tags::Kept).await;
    let c = follow(s.client(NEVER).keeping(Arc::new(Stuck)));
    until("the first set", || has(&c, 1)).await;
    s.state().seeds = vec![2];
    until("the retired key is gone", || !has(&c, 1)).await;
}

#[tokio::test]
async fn a_store_that_hangs_holds_a_request_no_longer_than_one_read_may_take() {
    let s = Service::start(&[1], Tags::Kept).await;
    let limits = KeySetLimits {
        timeout: Duration::from_secs(1),
        ..limits()
    };
    let url = DoorUrl::parse(&s.1).unwrap();
    let c = KeySetClient::new("test", url, limits, Arc::new(|| 1)).keeping(Arc::new(Stuck));
    tokio::time::timeout(SOON, c.prepare(&token(1)))
        .await
        .expect("the request goes on");
    assert!(has(&c, 1), "with the new key");
}

#[tokio::test]
async fn a_proxy_that_drops_the_condition_still_lets_a_change_through() {
    let s = Service::start(&[1, 2], Tags::ConditionLost).await;
    let c = s.client(NEVER);
    c.refresh().await.unwrap();
    c.check().await.unwrap();
    assert!(has(&c, 1));
    s.state().seeds = vec![2];
    c.check().await.unwrap();
    assert!(!has(&c, 1) && has(&c, 2));
}

#[tokio::test]
async fn a_service_that_is_down_keeps_the_set_and_is_read_when_it_is_back() {
    let s = Service::start(&[1, 2], Tags::Kept).await;
    let c = s.client(NEVER);
    c.refresh().await.unwrap();
    s.state().down = true;
    let c = follow(c);
    until("failed checks", || {
        s.state().answered.iter().filter(|a| **a == 503).count() > 2
    })
    .await;
    assert!(has(&c, 1) && has(&c, 2));
    {
        let mut state = s.state();
        state.down = false;
        state.seeds = vec![2];
    }
    until("the retired key is gone", || !has(&c, 1)).await;
}

#[tokio::test]
async fn a_boot_that_read_nothing_is_made_good_by_the_next_check() {
    let s = Service::start(&[2], Tags::Kept).await;
    s.state().down = true;
    let c = s.client(NEVER);
    c.hold_copy(&set_of(&[1, 2]), 7);
    assert!(c.refresh().await.unwrap_err().retryable());
    assert!(has(&c, 1), "the stored copy");
    assert_eq!(c.confirmed_at(), 7);
    s.state().down = false;
    c.check().await.unwrap();
    assert!(!has(&c, 1) && has(&c, 2));
    assert_eq!(c.confirmed_at(), 1);
}

/// A copy that refuses its first write.
#[derive(Default)]
struct Copy(std::sync::Mutex<Vec<String>>);

#[async_trait::async_trait]
impl KeepSet for Copy {
    async fn keep(&self, _: &str, jwks: &str, _: u64) -> Result<(), StoreFault> {
        let mut kept = self.0.lock().unwrap();
        kept.push(jwks.to_string());
        if kept.len() == 1 {
            return Err(StoreFault::unavailable("not now"));
        }
        Ok(())
    }
}

#[tokio::test]
async fn a_copy_that_was_not_stored_is_stored_at_the_next_check_and_then_left() {
    let s = Service::start(&[1], Tags::Kept).await;
    let copy = Arc::new(Copy::default());
    let c = s.client(NEVER).keeping(copy.clone());
    let e = c.refresh().await.unwrap_err();
    assert!(matches!(e, KeySetError::Store(_)), "{e}");
    assert!(has(&c, 1), "held all the same");
    for _ in 0..3 {
        c.check().await.unwrap();
    }
    assert_eq!(copy.0.lock().unwrap().len(), 2);
}

// ── each failure of one read ─────────────────────────────────────────────

/// One connection answered with `raw`, then closed.
async fn answering(raw: String) -> KeySetError {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = [0u8; 1024];
        let _ = socket.read(&mut request).await;
        let _ = socket.write_all(raw.as_bytes()).await;
    });
    let url = DoorUrl::parse(&url).unwrap();
    KeySetClient::new("test", url, limits(), Arc::new(|| 1))
        .refresh()
        .await
        .unwrap_err()
}

/// An answer cut off part way can be read whole next time. It was once
/// answered as larger than the limit, which no retry helps and which names a
/// setting that is not at fault.
#[tokio::test]
async fn an_answer_cut_off_part_way_is_worth_a_retry() {
    let e = answering("HTTP/1.1 200 OK\r\ncontent-length: 100\r\n\r\n{".into()).await;
    assert!(e.retryable(), "{e}");
    assert!(!e.to_string().contains("TEST_MAX_BYTES"), "{e}");
}

#[tokio::test]
async fn a_set_past_the_limit_names_its_setting_and_a_status_is_kept() {
    let long = "x".repeat(2000);
    let e = answering(format!(
        "HTTP/1.1 200 OK\r\ncontent-length: 2000\r\n\r\n{long}"
    ))
    .await;
    assert!(e.to_string().contains("TEST_MAX_BYTES"), "{e}");
    assert!(!e.retryable());

    let e = answering("HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n".into()).await;
    assert!(
        e.to_string().contains("answered 404") && e.to_string().contains(URL_ENV),
        "{e}"
    );
    assert!(!e.retryable());

    // A 304 to a request that named no set is no answer.
    let e = answering("HTTP/1.1 304 Not Modified\r\n\r\n".into()).await;
    assert!(e.to_string().contains("304"), "{e}");
}

#[test]
fn a_key_whose_kid_is_not_its_thumbprint_is_dropped() {
    let key = key(3);
    let good = deployment_token::public_jwk(&kid(3), &key.verifying_key());
    let liar = deployment_token::public_jwk("chosen-by-me", &key.verifying_key());
    let body = serde_json::json!({ "keys": [good, liar] }).to_string();
    let (jwks, text) = usable_set(body.as_bytes()).unwrap();
    assert_eq!(jwks.len(), 1);
    assert!(jwks.has(&kid(3)) && !jwks.has("chosen-by-me"));
    assert!(usable_set(text.as_bytes()).is_ok());
    let only_liar = serde_json::json!({
        "keys": [deployment_token::public_jwk("x", &key.verifying_key())]
    });
    assert!(usable_set(only_liar.to_string().as_bytes()).is_err());
}
