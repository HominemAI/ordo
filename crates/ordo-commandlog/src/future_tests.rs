//! Fixtures "from the future": groups a newer Ordo could write, built byte
//! by byte because this Ordo has no encoder for them. Each must verify,
//! come back byte for byte, and refuse an undo.

use crate::chain::{decode_group, encode_group, hash_bytes, ChainHash, DecodeError, TamperKind};
use crate::command::{
    Actor, Command, CommandGroup, CommandId, CommandKind, CorrelationId, SpaceId, Timestamp,
};
use crate::store::{invert_group, revert_group, InMemoryStore, RevertError, Store};
use crate::stored::{
    read_group, verify_stored_from, NewerForm, StoredGroup, StoredRow, UnknownForm,
};
use crate::value::{Image, Value};

const NOW: Timestamp = Timestamp(9_000);

fn space() -> SpaceId {
    SpaceId("spc_01".into())
}

fn known(correlation: &str) -> CommandGroup {
    CommandGroup {
        correlation: CorrelationId(correlation.into()),
        actor: Actor::User("usr_x".into()),
        commands: vec![Command {
            id: CommandId(format!("cmd-{correlation}")),
            space: space(),
            entity: "notes".into(),
            row_id: "n1".into(),
            kind: CommandKind::Create,
            before: None,
            after: Some(Image::from([("done".to_string(), Value::Bool(true))])),
            at: Timestamp(1_000),
        }],
        owner_administration: false,
        restored_unverified: false,
        restore: None,
        backfill: None,
    }
}

fn put(out: &mut Vec<u8>, s: &str) {
    out.extend_from_slice(&(s.len() as u64).to_be_bytes());
    out.extend_from_slice(s.as_bytes());
}

/// One create of `notes/n1` whose `kind` byte, value and trailer are given
/// raw. `raw("user:usr_x", 0, &[1, 1], &[])` is `known`'s own encoding.
fn raw(actor: &str, kind: u8, value: &[u8], trailer: &[u8]) -> Vec<u8> {
    let mut b = Vec::new();
    put(&mut b, "grp-2");
    put(&mut b, actor);
    b.extend_from_slice(&1u64.to_be_bytes());
    put(&mut b, "cmd-grp-2");
    put(&mut b, "spc_01");
    put(&mut b, "notes");
    put(&mut b, "n1");
    b.push(kind);
    b.push(0);
    b.push(1);
    b.extend_from_slice(&1u64.to_be_bytes());
    put(&mut b, "done");
    b.extend_from_slice(value);
    b.extend_from_slice(&1_000u64.to_be_bytes());
    b.extend_from_slice(trailer);
    b
}

/// `system:restore` with a restore source (`0x02`) that does not exist yet.
fn newer_restore_marker() -> Vec<u8> {
    let mut b = Vec::new();
    put(&mut b, "grp-2");
    put(&mut b, "system:restore");
    b.extend_from_slice(&0u64.to_be_bytes());
    b.push(3);
    put(&mut b, "spc_01");
    b.extend_from_slice(&0u64.to_be_bytes());
    b.extend_from_slice(&[7; 32]);
    b.push(0);
    b.push(2);
    put(&mut b, "a snapshot");
    put(&mut b, "ada");
    b
}

/// Every opaque fixture, with the cause it is kept under.
fn opaque_fixtures() -> Vec<(&'static str, Vec<u8>, DecodeError)> {
    let bool_true = &[1, 1][..];
    let mut skippable = vec![0x80];
    put(&mut skippable, "later");
    vec![
        (
            "a value tag",
            raw("user:usr_x", 0, &[7, 0xAA, 0xBB], &[]),
            DecodeError::BadTag(7),
        ),
        (
            "a command kind",
            raw("user:usr_x", 3, bool_true, &[]),
            DecodeError::BadTag(3),
        ),
        (
            "a bare trailer",
            raw("user:usr_x", 0, bool_true, &[0x05]),
            DecodeError::TrailingBytes,
        ),
        (
            "a trailer with a length",
            raw("user:usr_x", 0, bool_true, &skippable),
            DecodeError::TrailingBytes,
        ),
        (
            "a restore marker's source",
            newer_restore_marker(),
            DecodeError::BadTag(2),
        ),
    ]
}

/// The form open pull request 235 adds: a function its trigger woke.
const FUNCTION: &str = "function:nightlyDigest@1.2.0";

fn function_actor() -> Vec<u8> {
    raw(FUNCTION, 0, &[1, 1], &[])
}

fn chain(bodies: Vec<Vec<u8>>) -> Vec<StoredRow> {
    let mut prev = ChainHash::GENESIS;
    bodies
        .into_iter()
        .map(|body| {
            let hash = hash_bytes(prev, &body);
            let row = StoredRow { prev, hash, body };
            prev = hash;
            row
        })
        .collect()
}

/// `body` as index 1, with an ordinary group on either side.
fn around(body: Vec<u8>) -> Vec<StoredRow> {
    chain(vec![
        encode_group(&known("grp-1")),
        body,
        encode_group(&known("grp-3")),
    ])
}

fn verify(rows: &[StoredRow]) -> Result<Vec<(usize, NewerForm)>, (usize, TamperKind)> {
    verify_stored_from(&space(), rows, ChainHash::GENESIS, 0)
        .map(|i| {
            assert_eq!(i.checked, rows.len());
            assert_eq!(i.head, rows.last().expect("rows").hash);
            i.newer
        })
        .map_err(|t| (t.index, t.kind))
}

/// The hand-written bytes are the real layout, so a fixture differs from a
/// group this Ordo writes only where it says it does.
#[test]
fn the_fixture_builder_writes_the_real_layout() {
    assert_eq!(
        raw("user:usr_x", 0, &[1, 1], &[]),
        encode_group(&known("grp-2"))
    );
}

#[test]
fn a_function_actor_from_the_future_verifies_round_trips_and_refuses_undo() {
    let body = function_actor();
    let newer = verify(&around(body.clone())).expect("intact");
    assert_eq!(newer.len(), 1);
    assert_eq!(newer[0].0, 1);

    let group = decode_group(&body).expect("decodes, with its actor kept");
    assert_eq!(group.actor.to_string(), FUNCTION);
    assert_eq!(encode_group(&group), body);

    let refused = invert_group(&group, &Actor::User("usr_y".into()), NOW);
    assert_eq!(refused, Err(RevertError::NewerForm(newer[0].1.clone())));

    // The same through a store, which is how a revert is asked for.
    let mut store = InMemoryStore::new();
    store.append(group.clone()).expect("appends");
    store.verify(&space()).expect("verifies");
    assert!(matches!(
        revert_group(
            &store,
            &space(),
            &group.correlation,
            &Actor::User("usr_y".into()),
            NOW
        ),
        Err(RevertError::NewerForm(_))
    ));
}

#[test]
fn an_opaque_group_from_the_future_verifies_round_trips_and_refuses_undo() {
    for (what, body, cause) in opaque_fixtures() {
        assert_eq!(decode_group(&body), Err(cause.clone()), "{what}");
        let stored = read_group(&body).unwrap_or_else(|e| panic!("{what}: {e}"));
        assert_eq!(stored.encode(), body, "{what}");
        let StoredGroup::Opaque(o) = &stored else {
            panic!("{what} must be opaque");
        };
        assert_eq!((o.bytes(), o.cause()), (&body[..], &cause), "{what}");
        assert_eq!(o.correlation().0, "grp-2", "{what}");

        let undo = stored
            .understood()
            .map_err(RevertError::from)
            .and_then(|g| invert_group(g, &Actor::User("usr_y".into()), NOW));
        let newer = NewerForm {
            entry: "command group `grp-2`".into(),
            form: UnknownForm::Encoding(cause),
        };
        assert_eq!(undo, Err(RevertError::NewerForm(newer.clone())), "{what}");
        assert_eq!(verify(&around(body)), Ok(vec![(1, newer)]), "{what}");
    }
}

/// Keeping an unknown form does not weaken the chain: every byte of it is
/// still covered.
#[test]
fn a_changed_byte_in_a_future_group_is_tampering() {
    let bodies = opaque_fixtures()
        .into_iter()
        .map(|(_, b, _)| b)
        .chain([function_actor()]);
    for body in bodies {
        for at in 0..body.len() {
            let mut rows = around(body.clone());
            rows[1].body[at] ^= 1;
            // A change to the length that opens the body leaves no entry at
            // all, which has its own name.
            let kind = match read_group(&rows[1].body) {
                Ok(_) => TamperKind::HashMismatch,
                Err(_) => TamperKind::Unreadable,
            };
            assert_eq!(verify(&rows), Err((1, kind)));
        }
        let mut rows = around(body);
        rows.remove(1);
        assert_eq!(verify(&rows), Err((1, TamperKind::BrokenLink)));
    }
}

/// Over a log of known forms, hashing the stored bytes and hashing the
/// re-encoding give one answer, and nothing is reported as newer.
#[test]
fn a_log_of_known_forms_verifies_as_it_did() {
    let mut store = InMemoryStore::new();
    let mut flagged = known("grp-2");
    flagged.owner_administration = true;
    for g in [known("grp-1"), flagged, known("grp-3")] {
        store.append(g).expect("appends");
    }
    let rows: Vec<StoredRow> = store
        .entries(&space(), 0, 10)
        .iter()
        .map(|e| StoredRow {
            prev: e.prev,
            hash: e.hash,
            body: encode_group(&e.group),
        })
        .collect();
    assert_eq!(verify(&rows), Ok(vec![]));

    // A suffix after a prune, against its anchor, keeps full-chain indices.
    let suffix = verify_stored_from(&space(), &rows[1..], rows[0].hash, 1).expect("intact");
    assert_eq!((suffix.checked, suffix.head), (2, rows[2].hash));
    let wrong = verify_stored_from(&space(), &rows[1..], ChainHash::GENESIS, 1).unwrap_err();
    assert_eq!((wrong.index, wrong.kind), (1, TamperKind::BrokenLink));
}

/// Bytes with a good hash that are no group of any version stay unreadable.
/// A security-stream body starts with its domain, which reads here as an
/// impossible length.
#[test]
fn bytes_that_are_no_group_are_not_a_newer_form() {
    for body in [
        Vec::new(),
        vec![0xFF; 40],
        b"ordo.secevent.v1\0\0and the rest of an entry".to_vec(),
    ] {
        assert!(read_group(&body).is_err());
        assert_eq!(verify(&around(body)), Err((1, TamperKind::Unreadable)));
    }
}

/// `true` is stored as 1. A 2 also decodes as `true`, so the group has a
/// second spelling, and that is a finding rather than a newer form.
#[test]
fn a_second_spelling_with_a_good_hash_is_not_canonical() {
    let body = raw("user:usr_x", 0, &[1, 2], &[]);
    assert_eq!(decode_group(&body), Ok(known("grp-2")));
    assert_eq!(verify(&around(body)), Err((1, TamperKind::NotCanonical)));
}

#[test]
fn a_stored_actor_with_an_unknown_tag_is_kept_and_a_malformed_one_is_not() {
    for s in [FUNCTION, "x-1:a:b"] {
        let Ok(Actor::Unknown(a)) = Actor::read(s) else {
            panic!("`{s}` must be kept");
        };
        assert_eq!((a.as_str(), a.to_string().as_str()), (s, s));
    }
    for s in [
        "",
        "usr_1",
        ":x",
        "user:",
        "function:",
        "agent:",
        "agent:ellanor",
        "System:restore",
        "system :restore",
    ] {
        assert_eq!(Actor::read(s), Err(DecodeError::BadActor(s.into())), "{s}");
    }
    assert_eq!(
        Actor::read("system:restore"),
        Ok(Actor::System("restore".into()))
    );
}

/// Rule 9: the error keeps its cause and says what the caller can do.
#[test]
fn the_newer_form_error_keeps_its_cause_and_names_the_way_out() {
    use std::error::Error;
    let (_, body, cause) = opaque_fixtures().remove(0);
    let e = read_group(&body).unwrap().understood().unwrap_err();
    assert_eq!(e.source().map(|s| s.to_string()), Some(cause.to_string()));
    let said = e.to_string();
    for part in [
        "`grp-2`",
        "unknown tag 7",
        "run that version",
        "ordo verify",
    ] {
        assert!(said.contains(part), "{part}: {said}");
    }
    let undo = RevertError::from(e.clone());
    assert_eq!(undo.source().map(|s| s.to_string()), Some(said));
}

/// Bytes no version of Ordo writes are not "newer", however good their hash:
/// a known tag never changes its shape, so only a tag this Ordo does not
/// have can be a later version's.
#[test]
fn garbage_with_a_good_hash_is_unreadable_and_never_newer() {
    let bool_true = &[1, 1][..];
    let good = raw("user:usr_x", 0, bool_true, &[]);
    let text = |bytes: &[u8]| {
        let mut v = vec![3];
        v.extend_from_slice(&(bytes.len() as u64).to_be_bytes());
        v.extend_from_slice(bytes);
        v
    };
    let mut decimal = text(b"0.0800");
    decimal[0] = 6;
    let mut huge = vec![3];
    huge.extend_from_slice(&u64::MAX.to_be_bytes());
    // `known`'s `before` option byte, right after its `kind`.
    let mut option = good.clone();
    let at = option.len() - (8 + 2 + 4 + 8 + 8 + 1 + 1);
    assert_eq!(option[at], 0);
    option[at] = 9;
    for (what, body) in [
        ("16 zero bytes", vec![0; 16]),
        ("nothing", vec![]),
        ("an empty actor", raw("", 0, bool_true, &[])),
        (
            "a known actor tag of another shape",
            raw("agent:ellanor on behalf of space:spc_9", 0, bool_true, &[]),
        ),
        ("a body cut short", good[..good.len() - 1].to_vec()),
        ("an impossible length", raw("user:usr_x", 0, &huge, &[])),
        ("bad text", raw("user:usr_x", 0, &text(&[0xFF]), &[])),
        (
            "a decimal's other spelling",
            raw("user:usr_x", 0, &decimal, &[]),
        ),
        ("an option byte", option),
        ("a zero trailer", raw("user:usr_x", 0, bool_true, &[0])),
        (
            "a repeated trailer",
            raw("user:usr_x", 0, bool_true, &[1, 1]),
        ),
    ] {
        assert!(read_group(&body).is_err(), "{what}");
        assert_eq!(
            verify(&around(body)),
            Err((1, TamperKind::Unreadable)),
            "{what}"
        );
    }
}
