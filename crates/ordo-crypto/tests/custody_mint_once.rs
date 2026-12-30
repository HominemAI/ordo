//! Custody is minted once per space, and an epoch once per rotation.
//!
//! Two callers that both find a space without custody must end up with the
//! same keys. Until 2026-12-30 the second overwrote the first's, and every
//! value the first had sealed stopped opening. Seen on CI as "sealed payload
//! did not open" and, one step earlier in the same race, as "no key custody
//! for that space".
//!
//! No threads: the store runs the other caller at the exact moment that
//! matters, so each case fails every time when the property is broken.

use std::sync::{Arc, Mutex};

use ordo_crypto::{
    Anchor, Epoch, KeyError, KeyProvider, LocalKeyProvider, MemoryKeyStore, Purpose, SpaceId,
    WrappedKeyStore,
};

const MASTER: &[u8] = b"custody-mint-once-master-key";

type Hook = Mutex<Option<Box<dyn FnOnce() + Send>>>;

/// One shared store, with another caller waiting inside it.
#[derive(Default)]
struct Interleaved {
    rows: Arc<MemoryKeyStore>,
    /// Runs after the first read that finds no SMK, before it answers.
    on_smk_miss: Hook,
    /// Runs after the first write that creates an SMK.
    on_smk_written: Hook,
    /// Runs after the first read of the DEKs, which then answers what it
    /// read before.
    on_deks_read: Hook,
}

fn fire(hook: &Hook) {
    let run = hook.lock().expect("hook").take();
    if let Some(run) = run {
        run();
    }
}

fn hook(f: impl FnOnce() + Send + 'static) -> Hook {
    Mutex::new(Some(Box::new(f)))
}

impl WrappedKeyStore for Interleaved {
    fn smk(&self, s: &SpaceId) -> Result<Option<Vec<u8>>, KeyError> {
        let found = self.rows.smk(s)?;
        if found.is_none() {
            fire(&self.on_smk_miss);
        }
        Ok(found)
    }
    fn mint(&self, s: &SpaceId, smk: &[u8], dek: &[u8]) -> Result<bool, KeyError> {
        let minted = self.rows.mint(s, smk, dek)?;
        fire(&self.on_smk_written);
        Ok(minted)
    }
    fn deks(&self, s: &SpaceId) -> Result<Vec<(Epoch, Vec<u8>)>, KeyError> {
        let found = self.rows.deks(s)?;
        fire(&self.on_deks_read);
        Ok(found)
    }
    fn add_dek(&self, s: &SpaceId, e: Epoch, w: &[u8]) -> Result<bool, KeyError> {
        self.rows.add_dek(s, e, w)
    }
    fn drop_dek(&self, s: &SpaceId, e: Epoch) -> Result<(), KeyError> {
        self.rows.drop_dek(s, e)
    }
    fn drop_space(&self, s: &SpaceId) -> Result<(), KeyError> {
        self.rows.drop_space(s)
    }
}

/// A provider over the shared rows with nothing in the way.
fn plain(rows: &Arc<MemoryKeyStore>) -> LocalKeyProvider {
    over(Interleaved {
        rows: rows.clone(),
        ..Interleaved::default()
    })
}

fn over(store: Interleaved) -> LocalKeyProvider {
    LocalKeyProvider::new(MASTER, Box::new(store))
}

fn acme() -> SpaceId {
    SpaceId("acme".into())
}

fn seal(p: &LocalKeyProvider, value: &[u8]) -> Result<Vec<u8>, KeyError> {
    let lease = p.release(&acme(), Purpose::Write, "mint-once")?;
    p.seal_at(&lease, "note", "body", Anchor::Row("r1"), value)
}

fn open(p: &LocalKeyProvider, sealed: &[u8]) -> Result<Vec<u8>, KeyError> {
    let lease = p.release(&acme(), Purpose::Read, "mint-once")?;
    p.open_at(&lease, "note", "body", Anchor::Row("r1"), sealed)
}

/// The other caller mints and seals between this one's look and its write.
#[test]
fn a_mint_that_lost_keeps_what_the_winner_sealed() {
    let rows = Arc::new(MemoryKeyStore::new());
    let sealed = Arc::new(Mutex::new(Vec::new()));
    let (winner, out) = (plain(&rows), sealed.clone());
    let loser = over(Interleaved {
        rows: rows.clone(),
        on_smk_miss: hook(move || {
            winner.create_space(&acme()).expect("the winner mints");
            *out.lock().unwrap() = seal(&winner, b"first").expect("the winner seals");
        }),
        ..Interleaved::default()
    });

    loser.create_space(&acme()).expect("the loser answers Ok");

    let first = sealed.lock().unwrap().clone();
    assert_eq!(
        open(&plain(&rows), &first).expect("the winner's value still opens"),
        b"first"
    );
    // The loser works under the winner's keys.
    let second = seal(&loser, b"second").expect("the loser seals");
    assert_eq!(open(&plain(&rows), &second).expect("opens"), b"second");
}

/// Whoever sees a space's SMK can seal under it at once: there is no moment
/// with an SMK and no data key.
#[test]
fn custody_is_never_seen_half_made() {
    let rows = Arc::new(MemoryKeyStore::new());
    let seen = Arc::new(Mutex::new(None));
    let (other, out) = (plain(&rows), seen.clone());
    let minting = over(Interleaved {
        rows: rows.clone(),
        on_smk_written: hook(move || {
            *out.lock().unwrap() = Some(seal(&other, b"early").map(|_| ()));
        }),
        ..Interleaved::default()
    });

    minting.create_space(&acme()).expect("custody");

    let seen = seen.lock().unwrap().take().expect("the hook ran");
    seen.expect("a space with an SMK has a data key");
}

/// The state a crash left between the two writes custody used to be: an SMK
/// and no data key. A retry finishes it.
#[test]
fn a_space_with_no_data_key_is_repaired_by_a_retry() {
    let rows = Arc::new(MemoryKeyStore::new());
    let p = plain(&rows);
    p.create_space(&acme()).expect("custody");
    let index = |p: &LocalKeyProvider| {
        p.blind_index(&acme(), "note", "body", ordo_crypto::BlindValue::Text("v"))
            .expect("digest")
    };
    let digest = index(&p);
    rows.drop_dek(&acme(), 1).expect("the crash");
    assert!(seal(&p, b"x").is_err(), "nothing to seal under");

    p.create_space(&acme()).expect("the retry");

    let sealed = seal(&p, b"after").expect("the retry left a data key");
    assert_eq!(open(&p, &sealed).expect("opens"), b"after");
    assert_eq!(index(&p), digest, "the SMK is the one it had");
}

/// Two rotations that both read epoch 1 mint two epochs, never one epoch
/// twice.
#[test]
fn a_rotation_that_lost_takes_the_next_epoch() {
    let rows = Arc::new(MemoryKeyStore::new());
    plain(&rows).create_space(&acme()).expect("custody");
    let sealed = Arc::new(Mutex::new(Vec::new()));
    let (winner, out) = (plain(&rows), sealed.clone());
    let loser = over(Interleaved {
        rows: rows.clone(),
        on_deks_read: hook(move || {
            assert_eq!(winner.rotate(&acme(), "first").expect("rotates"), 2);
            *out.lock().unwrap() = seal(&winner, b"under 2").expect("seals");
        }),
        ..Interleaved::default()
    });

    let minted = loser.rotate(&acme(), "second").expect("rotates");

    let first = sealed.lock().unwrap().clone();
    assert_eq!(
        open(&plain(&rows), &first).expect("the winner's epoch still opens"),
        b"under 2"
    );
    assert_eq!(minted, 3, "each rotation answers an epoch of its own");
}

/// Data keys whose SMK is gone open nothing, and a mint beside them would
/// leave one of them the current epoch. Refused, and nothing is written.
#[test]
fn data_keys_with_no_space_key_are_refused_by_name() {
    /// Custody whose SMK row is lost.
    struct NoSmk(Arc<MemoryKeyStore>);
    impl WrappedKeyStore for NoSmk {
        fn smk(&self, _: &SpaceId) -> Result<Option<Vec<u8>>, KeyError> {
            Ok(None)
        }
        fn mint(&self, s: &SpaceId, smk: &[u8], dek: &[u8]) -> Result<bool, KeyError> {
            self.0.mint(s, smk, dek)
        }
        fn deks(&self, s: &SpaceId) -> Result<Vec<(Epoch, Vec<u8>)>, KeyError> {
            self.0.deks(s)
        }
        fn add_dek(&self, s: &SpaceId, e: Epoch, w: &[u8]) -> Result<bool, KeyError> {
            self.0.add_dek(s, e, w)
        }
        fn drop_dek(&self, s: &SpaceId, e: Epoch) -> Result<(), KeyError> {
            self.0.drop_dek(s, e)
        }
        fn drop_space(&self, s: &SpaceId) -> Result<(), KeyError> {
            self.0.drop_space(s)
        }
    }
    let rows = Arc::new(MemoryKeyStore::new());
    plain(&rows).create_space(&acme()).expect("custody");
    let before = rows.deks(&acme()).expect("deks");

    let refused = LocalKeyProvider::new(MASTER, Box::new(NoSmk(rows.clone())))
        .create_space(&acme())
        .expect_err("nothing to mint beside");

    assert!(
        refused.to_string().contains("no space master key"),
        "{refused}"
    );
    assert_eq!(rows.deks(&acme()).expect("deks"), before);
}
