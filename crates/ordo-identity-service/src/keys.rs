//! Signing keys: made, sealed, published, rotated
//! (`plan-identity-service.md` 4.2).
//!
//! Two kinds of Ed25519 pair, each in `signing_keys` with its private half
//! sealed with `ORDO_IDENTITY_KEY_FILE`:
//!
//! - **token** keys sign deployment tokens. Their public halves are the
//!   JWKS at `/.well-known/jwks.json`. They rotate.
//! - **audit** keys sign audit checkpoints. Published apart, at
//!   `/.well-known/ordo-audit-keys.json`, so a key that signs checkpoints is
//!   never a key a token verifier accepts. One per deployment, kept: a
//!   checkpoint key is the deployment's history identity, and rotating it
//!   only makes old checkpoints harder to check (the reasoning of
//!   `ordo_commandlog::sign`).
//!
//! Rotation of the token key, every `ORDO_IDENTITY_KEY_ROTATE_DAYS` or by
//! `rotate-keys`:
//!
//! 1. A new pair is published at once and signs from [`ACTIVATE_AFTER_SECS`]
//!    later, so every verifier has read it first (10 minutes at most, by
//!    default).
//! 2. The pair it replaces keeps verifying until 24 hours after the last
//!    token it signed expired ([`RETIRE_AFTER_SECS`] past the new key's
//!    start plus the token life), then is retired. A retired key is out of
//!    the JWKS and verifies nothing.
//!
//! `rotate-keys --now` (compromise) signs with the new pair at once and
//! retires every other token key at once.
//!
//! The database decides, and a running service follows it. Whoever changes a
//! key (a replica on its schedule, or `rotate-keys` in a process of its own)
//! takes one lock, reads the keys as they are, and announces the change on
//! [`CHANGED_CHANNEL`] as it commits. Every replica reads them again on that,
//! and every `ORDO_IDENTITY_KEY_REREAD_SECS` whatever it heard
//! ([`KeyRing::follow`]). One that could not read them for
//! `ORDO_IDENTITY_KEY_MAX_AGE_SECS` stops publishing and signing until it
//! can: a key it holds may be retired ([`KeyRing::fresh`]).
//!
//! A key's id is its RFC 7638 thumbprint
//! (`ordo_identity::deployment_token::key_id`).

use std::sync::RwLock;
use std::time::Duration;

use ed25519_dalek::SigningKey;
use ordo_commandlog::Ed25519Signer;
use ordo_crypto::Moment;
use ordo_identity::deployment_token::{key_id, public_jwk};
use ordo_identity::sealing::SealingKey;
use ordo_identity::webauthn::b64url_encode;
use ordo_pool::jobs::{keep_listening, Heard};
use ordo_pool::{sql_lit, Pool, TextRow, TxConn};
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};

use crate::audit::{self, Entry};
use crate::config::KEY_FILE_ENV;
use crate::error::IdentityError;
use crate::secrets::random_bytes;
use crate::store::{cell, dep, num, text};

/// A new token key signs this long after it is published.
pub const ACTIVATE_AFTER_SECS: u64 = 3600;
/// A replaced token key stays published this long after its last token
/// expired.
pub const RETIRE_AFTER_SECS: u64 = 24 * 3600;

/// The notice that a deployment's signing keys changed. The payload is the
/// deployment's handle.
pub const CHANGED_CHANNEL: &str = "ordo.identity_keys";

/// The least time between two re-reads that notices cause. Anyone who can
/// connect to the database can send one. It is the floor of
/// `ORDO_IDENTITY_KEY_REREAD_SECS`: no faster than a replica may be set to
/// read anyway.
const NOTICE_GAP: Duration = Duration::from_secs(crate::config::KEY_REREAD_SECS.min);

/// What a pair is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    Token,
    Audit,
}

impl Purpose {
    fn as_str(self) -> &'static str {
        match self {
            Purpose::Token => "token",
            Purpose::Audit => "audit",
        }
    }

    /// The seal's entity word: a key sealed as one purpose does not open
    /// as the other.
    fn entity(self) -> &'static str {
        match self {
            Purpose::Token => "identity_token_key",
            Purpose::Audit => "identity_audit_key",
        }
    }
}

/// A live pair: not retired.
#[derive(Clone)]
struct Pair {
    kid: String,
    purpose: Purpose,
    signing: SigningKey,
    created_at: u64,
    active_from: u64,
}

/// How old a read of the keys is, for the verifiers that compare replicas
/// (`ordo_identity::deployment_token::KEY_SET_MARK_HEADER`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Mark {
    /// How many times a token key was made or retired. Rows are never
    /// removed and changes are made under one lock, so it only grows, and it
    /// is the same for every replica that read the same rows.
    changes: u64,
    /// A time at which the keys were these, in seconds by the database's
    /// clock: of a read, when it began; of a change, just after its commit
    /// ([`KeyRing::committed`]). So a read that missed a change is never
    /// later than the change.
    as_of: u64,
}

/// The live keys as read, and when that read began.
#[derive(Clone)]
struct Held {
    pairs: Vec<Pair>,
    read: Moment,
    mark: Mark,
}

impl Held {
    /// A pair this change made.
    fn add(&mut self, pair: Pair) {
        self.mark.changes += u64::from(pair.purpose == Purpose::Token);
        self.pairs.push(pair);
    }

    /// The token keys this change retired.
    fn retire(&mut self, kids: &[String]) {
        self.mark.changes += kids.len() as u64;
        self.pairs.retain(|p| !kids.contains(&p.kid));
    }
}

/// The deployment's live signing keys: held in memory, decided in the
/// database, and followed there while the service runs ([`KeyRing::follow`]).
pub struct KeyRing {
    handle: String,
    sealing: SealingKey,
    rotate_days: u64,
    token_secs: u64,
    /// `ORDO_IDENTITY_KEY_MAX_AGE_SECS`; `None` is no limit.
    max_age: Option<Duration>,
    held: RwLock<Held>,
    /// One read or change of `held` at a time. Taken before a connection,
    /// never while holding one.
    changing: tokio::sync::Mutex<()>,
}

/// What a rotation did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rotated {
    pub kid: String,
    pub active_from: u64,
    /// Keys retired by it: every other token key for `--now`, none
    /// otherwise.
    pub retired: Vec<String>,
}

impl KeyRing {
    /// Load the live keys and, at first boot, make the token key and the
    /// audit key. Then apply any rotation or retirement that is due.
    pub async fn boot(
        pool: &Pool,
        handle: &str,
        sealing: SealingKey,
        rotate_days: u64,
        token_secs: u64,
        max_age: Option<Duration>,
        now: u64,
    ) -> Result<KeyRing, IdentityError> {
        let ring = KeyRing {
            handle: handle.to_string(),
            sealing,
            rotate_days,
            token_secs,
            max_age,
            held: RwLock::new(Held {
                pairs: Vec::new(),
                read: Moment::now(),
                mark: Mark::default(),
            }),
            changing: tokio::sync::Mutex::new(()),
        };
        ring.reload(pool).await?;
        ring.make_missing(pool, now).await?;
        ring.tick(pool, now).await?;
        Ok(ring)
    }

    /// At first boot: the token key and the audit key. Looked for again under
    /// the lock, so replicas that boot together make one of each.
    async fn make_missing(&self, pool: &Pool, now: u64) -> Result<(), IdentityError> {
        let lacks = |held: &[Pair], purpose| !held.iter().any(|p| p.purpose == purpose);
        // The audit key first: the rows below may reach a checkpoint.
        let both = [Purpose::Audit, Purpose::Token];
        let held = self.pairs();
        if !both.iter().any(|p| lacks(&held, *p)) {
            return Ok(());
        }
        let _one = self.changing.lock().await;
        let (tx, mut live) = self.begin(pool).await?;
        let mut made = false;
        for purpose in both {
            if !lacks(&live.pairs, purpose) {
                continue;
            }
            let pair = self.insert(&tx, purpose, now, now).await?;
            live.add(pair.clone());
            // The row may sign a checkpoint, by a key nothing holds before
            // the commit.
            audit::append_signing(
                &tx,
                &self.handle,
                &|| audit_signer(&live.pairs),
                &Entry {
                    actor: "boot",
                    action: "key.made",
                    subject: &pair.kid,
                    outcome: "ok",
                    client: "",
                    detail: purpose.as_str(),
                },
                now,
            )
            .await?;
            made = true;
        }
        if made {
            tx.notify(CHANGED_CHANNEL, &self.handle).await?;
        }
        tx.commit().await?;
        self.committed(live);
        Ok(())
    }

    /// The keys held, however old: to look at, never to publish or sign by.
    fn pairs(&self) -> Vec<Pair> {
        // A poisoned lock means a panic mid-write; the list is still a
        // list, so take it.
        let held = self.held.read().unwrap_or_else(|e| e.into_inner());
        held.pairs.clone()
    }

    fn hold(&self, held: Held) {
        *self.held.write().unwrap_or_else(|e| e.into_inner()) = held;
    }

    /// Hold `live` after the change that made it was committed, and as of
    /// then. As of its own read, a change whose transaction stayed open would
    /// look older than another replica's read from before the commit.
    fn committed(&self, mut live: Held) {
        // Rounded up: the database's second was rounded down.
        live.mark.as_of += live.read.elapsed().as_secs() + 1;
        self.hold(live);
    }

    /// Refuses once the last read that worked is older than
    /// `ORDO_IDENTITY_KEY_MAX_AGE_SECS`: a key held here may have been retired
    /// since, by `rotate-keys --now` after a breach, and publishing it would
    /// keep every verifier that asks this replica accepting it.
    pub fn fresh(&self) -> Result<(), IdentityError> {
        let read = self.held.read().unwrap_or_else(|e| e.into_inner()).read;
        self.fresh_since(read)
    }

    fn fresh_since(&self, read: Moment) -> Result<(), IdentityError> {
        let Some(limit) = self.max_age else {
            return Ok(());
        };
        let age = read.elapsed();
        if age <= limit {
            return Ok(());
        }
        Err(IdentityError::KeysNotRead {
            age_secs: age.as_secs(),
            limit_secs: limit.as_secs(),
        })
    }

    /// The live token keys, while they are [`KeyRing::fresh`], and their
    /// mark: of one moment, under one lock.
    fn tokens(&self) -> Result<(Vec<Pair>, Mark), IdentityError> {
        let Held {
            mut pairs,
            read,
            mark,
        } = self.held.read().unwrap_or_else(|e| e.into_inner()).clone();
        self.fresh_since(read)?;
        pairs.retain(|p| p.purpose == Purpose::Token);
        Ok((pairs, mark))
    }

    /// Begin a change: the keys' lock, then the live keys as they are under
    /// it. A change is decided from these, never from what is held: another
    /// replica or a host command may have changed them since. The caller
    /// holds `changing`.
    async fn begin(&self, pool: &Pool) -> Result<(TxConn, Held), IdentityError> {
        let tx = pool.begin().await?;
        tx.rows(&format!(
            "SELECT pg_advisory_xact_lock(hashtext({}))",
            sql_lit(&format!("ordo-identity-keys:{}", self.handle))
        ))
        .await?;
        let read = Moment::now();
        let live = self.opened(&tx.rows(&self.live_sql()).await?, read)?;
        Ok((tx, live))
    }

    fn anchor(&self, kid: &str) -> String {
        format!("{}/{kid}", self.handle)
    }

    /// Read every live key from the database again and hold those. A failure
    /// leaves what is held as it was.
    pub async fn reload(&self, pool: &Pool) -> Result<(), IdentityError> {
        // Held across the read: one that began before a change here must not
        // land after it.
        let _one = self.changing.lock().await;
        let read = Moment::now();
        let live = self.opened(&pool.rows(&self.live_sql()).await?, read)?;
        self.hold(live);
        Ok(())
    }

    fn live_sql(&self) -> String {
        format!(
            "SELECT kid, purpose, sealed, created_at, active_from, \
             (SELECT count(*) + count(retired_at) FROM signing_keys \
              WHERE {dep} AND purpose = 'token'), \
             floor(extract(epoch FROM statement_timestamp()))::bigint FROM signing_keys \
             WHERE {dep} AND retired_at IS NULL ORDER BY active_from, created_at",
            dep = dep(&self.handle)
        )
    }

    /// [`KeyRing::live_sql`]'s rows, private halves opened, from a read that
    /// began at `read`.
    fn opened(&self, rows: &[TextRow], read: Moment) -> Result<Held, IdentityError> {
        // No live key is a first boot, before any was made.
        let mark = rows.first().map_or(Mark::default(), |r| Mark {
            changes: num(r, 5).unwrap_or(0),
            as_of: num(r, 6).unwrap_or(0),
        });
        let mut pairs = Vec::with_capacity(rows.len());
        for r in rows {
            let kid = text(r, 0);
            let purpose = match cell(r, 1) {
                Some("audit") => Purpose::Audit,
                _ => Purpose::Token,
            };
            let seed = self
                .sealing
                .open(
                    purpose.entity(),
                    &self.anchor(&kid),
                    cell(r, 2).unwrap_or(""),
                )
                .ok()
                .and_then(|b| <[u8; 32]>::try_from(b).ok())
                .ok_or_else(|| {
                    IdentityError::setting(
                        KEY_FILE_ENV,
                        format!("does not open the {} signing key `{kid}`", purpose.as_str()),
                        format!(
                            "Point {KEY_FILE_ENV} at the key file this database's signing keys \
                             were sealed with (restore it from the backup made with the \
                             database). A new key file opens none of them"
                        ),
                    )
                })?;
            pairs.push(Pair {
                kid,
                purpose,
                signing: SigningKey::from_bytes(&seed),
                created_at: num(r, 3).unwrap_or(0),
                active_from: num(r, 4).unwrap_or(0),
            });
        }
        Ok(Held { pairs, read, mark })
    }

    /// Make and store a pair. The caller holds the key lock.
    async fn insert(
        &self,
        tx: &TxConn,
        purpose: Purpose,
        active_from: u64,
        now: u64,
    ) -> Result<Pair, IdentityError> {
        let signing = SigningKey::from_bytes(&random_bytes::<32>());
        let public = signing.verifying_key();
        let kid = key_id(&public);
        let sealed = self
            .sealing
            .seal(purpose.entity(), &self.anchor(&kid), &signing.to_bytes());
        tx.rows(&format!(
            "INSERT INTO signing_keys (deployment, kid, purpose, public_key, sealed, created_at, \
             active_from) VALUES ({}, {}, {}, {}, {}, {now}, {active_from})",
            sql_lit(&self.handle),
            sql_lit(&kid),
            sql_lit(purpose.as_str()),
            sql_lit(&b64url_encode(public.as_bytes())),
            sql_lit(&sealed),
        ))
        .await?;
        Ok(Pair {
            kid,
            purpose,
            signing,
            created_at: now,
            active_from,
        })
    }

    /// The token key that signs at `now`: the live one that started last.
    /// With none started, the first that will: after `rotate-keys --now` on a
    /// host whose clock is ahead, the one live key starts later than now here.
    pub fn token_signer(&self, now: u64) -> Result<(String, SigningKey), IdentityError> {
        let (tokens, _) = self.tokens()?;
        let started = tokens
            .iter()
            .filter(|p| p.active_from <= now)
            .max_by_key(|p| (p.active_from, p.created_at));
        started
            .or_else(|| tokens.iter().min_by_key(|p| (p.active_from, p.created_at)))
            .map(|p| (p.kid.clone(), p.signing.clone()))
            .ok_or_else(|| IdentityError::Internal("no token key is held".into()))
    }

    /// The audit key, as `ordo_commandlog`'s signer.
    pub fn audit_signer(&self) -> Result<Ed25519Signer, IdentityError> {
        audit_signer(&self.pairs())
    }

    /// The JWKS: every live token key, oldest first.
    pub fn jwks(&self) -> Result<Value, IdentityError> {
        Ok(self.published()?.0)
    }

    /// The [`KeyRing::jwks`] and how old it is, `KEY_SET_MARK_HEADER`'s
    /// value.
    pub fn published(&self) -> Result<(Value, String), IdentityError> {
        let (tokens, mark) = self.tokens()?;
        let keys: Vec<Value> = tokens
            .iter()
            .map(|p| public_jwk(&p.kid, &p.signing.verifying_key()))
            .collect();
        let mark = format!("{} {}", mark.changes, mark.as_of);
        Ok((json!({ "keys": keys }), mark))
    }

    /// The `ETag` of a [`KeyRing::jwks`]: the same for the same keys on every
    /// replica, in whatever order each holds them.
    pub fn revision(jwks: &Value) -> String {
        let keys = jwks["keys"].as_array().map_or(&[][..], Vec::as_slice);
        let mut keys: Vec<String> = keys.iter().map(Value::to_string).collect();
        keys.sort();
        format!(
            "\"{}\"",
            b64url_encode(&Sha256::digest(keys.join("\n").as_bytes()))
        )
    }

    /// The audit keys' public halves, for `audit verify` elsewhere.
    pub fn audit_keys(&self) -> Value {
        let keys: Vec<Value> = self
            .pairs()
            .iter()
            .filter(|p| p.purpose == Purpose::Audit)
            .map(|p| {
                json!({
                    "kid": p.kid,
                    "alg": "EdDSA",
                    "x": b64url_encode(p.signing.verifying_key().as_bytes()),
                })
            })
            .collect();
        json!({ "keys": keys })
    }

    /// Is a scheduled rotation due at `now`, with `live` the live keys?
    fn rotation_due(&self, live: &[Pair], now: u64) -> bool {
        self.rotate_days > 0
            && live
                .iter()
                .filter(|p| p.purpose == Purpose::Token)
                .map(|p| p.created_at)
                .max()
                .is_some_and(|newest| now >= newest + self.rotate_days * 86_400)
    }

    /// The token keys of `live` whose last tokens expired a day ago.
    fn replaced(&self, live: &[Pair], now: u64) -> Vec<String> {
        let tokens = || live.iter().filter(|p| p.purpose == Purpose::Token);
        tokens()
            .filter(|old| {
                // The key that replaced it: the first to start after it.
                tokens()
                    .filter(|n| n.active_from > old.active_from)
                    .map(|n| n.active_from)
                    .min()
                    .is_some_and(|start| now >= start + self.token_secs + RETIRE_AFTER_SECS)
            })
            .map(|p| p.kid.clone())
            .collect()
    }

    /// Apply what is due at `now`: a scheduled rotation, and the
    /// retirement of keys whose last tokens expired a day ago. What is held
    /// says whether to look; the database, read under the lock, decides. So
    /// of the replicas that reach the day together one makes the key and the
    /// others take it up.
    pub async fn tick(&self, pool: &Pool, now: u64) -> Result<(), IdentityError> {
        let held = self.pairs();
        if !self.rotation_due(&held, now) && self.replaced(&held, now).is_empty() {
            return Ok(());
        }
        let _one = self.changing.lock().await;
        let (tx, mut live) = self.begin(pool).await?;
        let rotate = self.rotation_due(&live.pairs, now);
        if rotate {
            live.add(self.add_token_key(&tx, now, false, "service").await?);
        }
        let retired = self.replaced(&live.pairs, now);
        for kid in &retired {
            self.retire(&tx, kid, now, "service", "replaced").await?;
        }
        if rotate || !retired.is_empty() {
            tx.notify(CHANGED_CHANNEL, &self.handle).await?;
        }
        tx.commit().await?;
        live.retire(&retired);
        self.committed(live);
        Ok(())
    }

    /// Keep what is held the same as the database for as long as the service
    /// runs: read again when a change is announced, and every `every`
    /// whatever was heard, so a notice that was missed costs at most that
    /// long. Never returns.
    ///
    /// The pattern of the tenants' data keys (`ordo_pool::keystore`), on the
    /// same listener. A read that fails keeps what is held, is logged, and is
    /// tried again at the listener's own pace; what is held may be used only
    /// while it is [`KeyRing::fresh`]. Notices that arrive together are one
    /// read, and [`NOTICE_GAP`] spaces the reads they cause.
    pub async fn follow(&self, pool: &Pool, every: Duration) {
        let retry = every.min(ordo_pool::settings::LISTEN_CHECK.checked_duration());
        let mut heard = keep_listening(&pool.config(), &[CHANGED_CHANNEL]).await;
        let mut listening = true;
        // The first tick is at once: it reads what changed between the boot
        // and the first moment of listening.
        let mut next = tokio::time::interval(every);
        next.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut last: Option<tokio::time::Instant> = None;
        loop {
            tokio::select! {
                h = heard.recv(), if listening => match h {
                    // Another deployment's keys in the same database.
                    Some(Heard::Notice(n)) if n.payload != self.handle => continue,
                    Some(_) => {
                        if let Some(last) = last {
                            tokio::time::sleep_until(last + NOTICE_GAP).await;
                        }
                        // This read answers every notice sent before it.
                        while heard.try_recv().is_ok() {}
                    }
                    None => {
                        listening = false;
                        continue;
                    }
                },
                _ = next.tick() => {}
            }
            last = Some(tokio::time::Instant::now());
            // A read that hangs (a peer that vanished) must not end the
            // following: it is given up after the time between two reads.
            let failed = match tokio::time::timeout(every, self.reload(pool)).await {
                Ok(Ok(())) => continue,
                Ok(Err(e)) => e.to_string(),
                Err(_) => format!("no answer in {} s", every.as_secs()),
            };
            let state = match self.fresh() {
                Ok(()) => "The ones held stay in use, a retired one among them if a rotation \
                           was missed"
                    .to_string(),
                Err(e) => e.to_string(),
            };
            eprintln!(
                "ordo-identity-service: the signing keys were not read again ({failed}). \
                 {state}. Tried again in {} s",
                retry.as_secs()
            );
            next.reset_after(retry);
        }
    }

    async fn retire(
        &self,
        tx: &TxConn,
        kid: &str,
        now: u64,
        actor: &str,
        why: &str,
    ) -> Result<(), IdentityError> {
        tx.rows(&format!(
            "UPDATE signing_keys SET retired_at = {now} WHERE {} AND kid = {} \
             AND retired_at IS NULL",
            dep(&self.handle),
            sql_lit(kid)
        ))
        .await?;
        audit::append(
            tx,
            &self.handle,
            self,
            &Entry {
                actor,
                action: "key.retired",
                subject: kid,
                outcome: "ok",
                client: "",
                detail: why,
            },
            now,
        )
        .await?;
        Ok(())
    }

    /// Make a token key and its audit row. The caller holds the key lock.
    async fn add_token_key(
        &self,
        tx: &TxConn,
        now: u64,
        immediate: bool,
        actor: &str,
    ) -> Result<Pair, IdentityError> {
        let active_from = if immediate {
            now
        } else {
            now + ACTIVATE_AFTER_SECS
        };
        let pair = self.insert(tx, Purpose::Token, active_from, now).await?;
        audit::append(
            tx,
            &self.handle,
            self,
            &Entry {
                actor,
                action: "key.rotated",
                subject: &pair.kid,
                outcome: "ok",
                client: "",
                detail: if immediate { "now" } else { "scheduled" },
            },
            now,
        )
        .await?;
        Ok(pair)
    }

    /// Add a new token key. `immediate` (compromise) signs with it at once and
    /// retires every other token key; otherwise it signs from
    /// [`ACTIVATE_AFTER_SECS`] later and the old key retires on schedule.
    /// Every running replica hears of it ([`KeyRing::follow`]).
    pub async fn rotate(
        &self,
        pool: &Pool,
        now: u64,
        immediate: bool,
        actor: &str,
    ) -> Result<Rotated, IdentityError> {
        let _one = self.changing.lock().await;
        let (tx, mut live) = self.begin(pool).await?;
        // Every token key the database has, a replica's newest among them.
        let retired: Vec<String> = live
            .pairs
            .iter()
            .filter(|p| immediate && p.purpose == Purpose::Token)
            .map(|p| p.kid.clone())
            .collect();
        let pair = self.add_token_key(&tx, now, immediate, actor).await?;
        for kid in &retired {
            self.retire(&tx, kid, now, actor, "rotated-now").await?;
        }
        tx.notify(CHANGED_CHANNEL, &self.handle).await?;
        tx.commit().await?;
        let rotated = Rotated {
            kid: pair.kid.clone(),
            active_from: pair.active_from,
            retired,
        };
        live.retire(&rotated.retired);
        live.add(pair);
        self.committed(live);
        Ok(rotated)
    }
}

/// The newest audit key of `pairs`, as a signer.
fn audit_signer(pairs: &[Pair]) -> Result<Ed25519Signer, IdentityError> {
    pairs
        .iter()
        .filter(|p| p.purpose == Purpose::Audit)
        .max_by_key(|p| (p.active_from, p.created_at))
        .map(|p| Ed25519Signer::from_seed(p.kid.clone(), &p.signing.to_bytes()))
        .ok_or_else(|| IdentityError::Internal("no audit key is held".into()))
}

/// Every token key ever made, public halves only: for tests and a later
/// `keys` command.
pub async fn all_token_kids(
    pool: &Pool,
    handle: &str,
) -> Result<Vec<(String, bool)>, IdentityError> {
    Ok(pool
        .rows(&format!(
            "SELECT kid, retired_at IS NOT NULL FROM signing_keys WHERE {} AND purpose = 'token' \
             ORDER BY created_at, active_from",
            dep(handle)
        ))
        .await?
        .iter()
        .map(|r| (text(r, 0), cell(r, 1) == Some("t")))
        .collect())
}
