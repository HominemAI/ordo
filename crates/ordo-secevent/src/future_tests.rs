//! Fixtures "from the future": entries a newer Ordo could write, built byte
//! by byte. Each must verify, come back byte for byte, and refuse an act
//! that needs its meaning. The command log's own are in
//! `ordo_commandlog`'s `future_tests.rs`.

use ordo_commandlog::{
    hash_bytes, ChainHash, CorrelationId, DecodeError as Cause, NewerForm, SpaceId, StoredRow,
    TamperKind, Timestamp, UnknownForm,
};

use crate::chain::{
    decode_entry, encode_entry, read_entry, verify_stored_stream_from, DecodeError, StoredEntry,
    DOMAIN,
};
use crate::event::{EventKind, Scope, StreamEntry, Subject};

fn scope() -> Scope {
    Scope::Space(SpaceId("spc_alpha".into()))
}

fn known(cor: &str) -> StreamEntry {
    StreamEntry::single(
        scope(),
        Subject::member("usr_1"),
        "openTasks",
        EventKind::StepUpDemanded,
        Timestamp(5),
        CorrelationId(cor.into()),
    )
}

fn put(out: &mut Vec<u8>, s: &str) {
    out.extend_from_slice(&(s.len() as u64).to_be_bytes());
    out.extend_from_slice(s.as_bytes());
}

/// `known("cor_2")` with its subject tag, actor, kind bytes and trailer
/// given raw.
fn raw(subject_tag: u8, actor: &str, kind: &[u8], trailer: &[u8]) -> Vec<u8> {
    let mut b = DOMAIN.to_vec();
    b.push(1);
    put(&mut b, "spc_alpha");
    b.push(subject_tag);
    put(&mut b, actor);
    b.push(0);
    put(&mut b, "openTasks");
    b.extend_from_slice(kind);
    for n in [5u64, 5, 1, 1] {
        b.extend_from_slice(&n.to_be_bytes());
    }
    put(&mut b, "cor_2");
    b.extend_from_slice(trailer);
    b
}

const FUNCTION: &str = "function:nightlyDigest@1.2.0";
const STEP_UP: &[u8] = &[3];

/// Every fixture with the form it is reported under.
fn fixtures() -> Vec<(&'static str, Vec<u8>, UnknownForm)> {
    let cause = UnknownForm::Encoding;
    let function = raw(1, FUNCTION, STEP_UP, &[]);
    let Ok(ordo_commandlog::Actor::Unknown(actor)) = ordo_commandlog::Actor::read(FUNCTION) else {
        panic!("`{FUNCTION}` is this Ordo's future");
    };
    vec![
        ("a function actor", function, UnknownForm::Actor(actor)),
        (
            "an event kind",
            raw(1, "user:usr_1", &[200, 1, 2], &[]),
            cause(Cause::BadTag(200)),
        ),
        (
            "a subject tag",
            raw(9, "user:usr_1", STEP_UP, &[]),
            cause(Cause::BadTag(9)),
        ),
        (
            "a trailer",
            raw(1, "user:usr_1", STEP_UP, &[0x02]),
            cause(Cause::TrailingBytes),
        ),
    ]
}

/// `body` as index 1, with an ordinary entry on either side.
fn around(body: Vec<u8>) -> Vec<StoredRow> {
    let mut prev = ChainHash::GENESIS;
    [
        encode_entry(&known("cor_1")),
        body,
        encode_entry(&known("cor_3")),
    ]
    .into_iter()
    .map(|body| {
        let hash = hash_bytes(prev, &body);
        let row = StoredRow { prev, hash, body };
        prev = hash;
        row
    })
    .collect()
}

fn verify(rows: &[StoredRow]) -> Result<Vec<(usize, NewerForm)>, (usize, TamperKind)> {
    verify_stored_stream_from(&scope(), rows, ChainHash::GENESIS, 0)
        .map(|i| {
            assert_eq!(i.checked, rows.len());
            assert_eq!(i.head, rows.last().expect("rows").hash);
            i.newer
        })
        .map_err(|t| (t.index, t.kind))
}

/// The hand-written bytes are the real layout, and a stream of known forms
/// verifies with nothing reported as newer.
#[test]
fn the_fixture_builder_writes_the_real_layout() {
    let body = raw(1, "user:usr_1", STEP_UP, &[]);
    assert_eq!(body, encode_entry(&known("cor_2")));
    assert_eq!(verify(&around(body)), Ok(vec![]));
}

#[test]
fn an_entry_from_the_future_verifies_round_trips_and_refuses_to_be_acted_on() {
    for (what, body, form) in fixtures() {
        let stored = read_entry(&body).unwrap_or_else(|e| panic!("{what}: {e}"));
        assert_eq!(stored.encode(), body, "{what}");
        let refused = stored.understood().unwrap_err();
        assert_eq!(refused.form, form, "{what}");
        assert_eq!(verify(&around(body)), Ok(vec![(1, refused)]), "{what}");
    }
}

/// An actor form this Ordo does not know is shown as it was written.
#[test]
fn an_unknown_actor_is_shown_as_written() {
    let StoredEntry::Known(e) = read_entry(&fixtures()[0].1).expect("reads") else {
        panic!("the rest of the entry is understood");
    };
    assert_eq!(e.subject.render(), FUNCTION);
}

#[test]
fn a_changed_byte_in_a_future_entry_is_tampering() {
    for (_, body, _) in fixtures() {
        for at in 0..body.len() {
            let mut rows = around(body.clone());
            rows[1].body[at] ^= 1;
            // A change to the length that opens the body leaves no entry at
            // all, which has its own name.
            let kind = match read_entry(&rows[1].body) {
                Ok(_) => TamperKind::HashMismatch,
                Err(_) => TamperKind::Unreadable,
            };
            assert_eq!(verify(&rows), Err((1, kind)));
        }
    }
}

/// Domain separation holds with a good hash: a command group moved into the
/// security stream is unreadable there, never "from a newer Ordo".
#[test]
fn a_body_without_the_domain_is_not_a_newer_form() {
    let mut group = Vec::new();
    put(&mut group, "cg_1");
    put(&mut group, "user:usr_1");
    group.extend_from_slice(&0u64.to_be_bytes());
    for body in [group, DOMAIN[..8].to_vec(), Vec::new()] {
        assert!(read_entry(&body).is_err());
        assert_eq!(verify(&around(body)), Err((1, TamperKind::Unreadable)));
    }
    assert_eq!(decode_entry(&[0; 40]), Err(DecodeError::WrongDomain));
}

/// As in the command log: only a tag this Ordo does not have is a newer
/// form.
#[test]
fn garbage_with_a_good_hash_is_unreadable_and_never_newer() {
    let good = raw(1, "user:usr_1", STEP_UP, &[]);
    let zeros = [DOMAIN.as_slice(), &[0; 16]].concat();
    // `authenticator-linked` with an option byte that is neither 0 nor 1.
    let mut option = vec![9];
    put(&mut option, "passkey");
    option.push(7);
    let mut bad_text = vec![2];
    bad_text.extend_from_slice(&1u64.to_be_bytes());
    bad_text.push(0xFF);
    for (what, body) in [
        ("16 zero bytes", vec![0; 16]),
        ("the domain and 16 zero bytes", zeros),
        ("an empty actor", raw(1, "", STEP_UP, &[])),
        (
            "a known actor tag of another shape",
            raw(1, "agent:e on behalf of space:s", STEP_UP, &[]),
        ),
        ("a body cut short", good[..good.len() - 1].to_vec()),
        ("bad text", raw(1, "user:usr_1", &bad_text, &[])),
        ("an option byte", raw(1, "user:usr_1", &option, &[])),
        ("a zero trailer", raw(1, "user:usr_1", STEP_UP, &[0])),
    ] {
        assert!(read_entry(&body).is_err(), "{what}");
        assert_eq!(
            verify(&around(body)),
            Err((1, TamperKind::Unreadable)),
            "{what}"
        );
    }
}
