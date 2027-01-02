//! The verifier is offline, and this is where that is a fact rather than a
//! claim.
//!
//! §7's documentation obligation is *"a reference verifier shipped with the
//! SDKs, so the common case is a library call rather than an implementation
//! project"*, and `implementation.md` wants a chain proof *"verifiable
//! offline by a published verifier"*. The word doing the work is **offline**:
//! this binary is handed to somebody whose whole reason for running it is
//! that they do not trust the deployment, so "it does not phone home" has to
//! be checkable in less time than reading the source.
//!
//! It is checkable in the time it takes to read one dependency list.

use std::path::Path;

fn manifest() -> String {
    std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"))
        .expect("this crate's own manifest")
}

fn dependency_names() -> Vec<String> {
    let src = manifest();
    let mut out = Vec::new();
    let mut inside = false;
    for line in src.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            inside = t == "[dependencies]";
            continue;
        }
        if !inside || t.starts_with('#') || t.is_empty() {
            continue;
        }
        if let Some((name, _)) = t.split_once('=') {
            out.push(name.trim().trim_matches('"').to_string());
        }
    }
    out
}

#[test]
fn the_verifier_cannot_reach_a_deployment() {
    let deps = dependency_names();
    assert!(!deps.is_empty(), "the parser found no dependencies at all");
    for forbidden in [
        // A driver, a pool, a connection string.
        "ordo-exec",
        "ordo-pool",
        "tokio-postgres",
        "postgres",
        "sqlx",
        // A socket of any kind.
        "ordo-egress",
        "reqwest",
        "ureq",
        "hyper",
        "axum",
        "tokio",
        // Key material.
        "ordo-crypto",
        "ordo-host",
        "ordo-identity",
    ] {
        assert!(
            !deps.iter().any(|d| d == forbidden),
            "`{forbidden}` would give the published verifier a way to reach the very \
             deployment its user is refusing to trust"
        );
    }
}

#[test]
fn the_dependency_set_is_the_one_that_was_argued_for() {
    let mut deps = dependency_names();
    deps.sort();
    assert_eq!(
        deps,
        vec!["ordo-commandlog", "serde_json"],
        "the verifier's dependency set changed; if that was deliberate, say so here and \
         in the manifest's comment — this list is what a recipient reads instead of \
         auditing a call graph"
    );
}

#[test]
fn nothing_in_the_source_opens_a_socket_or_reads_the_environment() {
    // The manifest is the strong check; this is the cheap second one, and it
    // catches the case where a forbidden capability arrives through a
    // dependency that was already allowed.
    for file in [
        "src/lib.rs",
        "src/proof.rs",
        "src/attestation.rs",
        "src/main.rs",
    ] {
        let body =
            std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join(file)).unwrap();
        let code = body
            .lines()
            .filter(|l| {
                let t = l.trim_start();
                !t.starts_with("//") && !t.starts_with("//!")
            })
            .collect::<Vec<_>>()
            .join("\n");
        for forbidden in ["TcpStream", "std::net", "tokio::", "var(", "var_os("] {
            assert!(
                !code.contains(forbidden),
                "{file} contains `{forbidden}`; the verifier reads its input and does \
                 arithmetic, and nothing else"
            );
        }
    }
}

/// A proof over a change of the signing key holds a marker by each key. Both
/// keys, each given as a pair, check it; one of them alone does not.
#[test]
fn a_proof_across_a_key_change_takes_both_keys() {
    use ordo_commandlog::{ChainHash, Checkpoint, Ed25519Signer, Signer as _, SpaceId, Timestamp};
    let hex = |b: &[u8]| b.iter().map(|b| format!("{b:02x}")).collect::<String>();
    let hash = |n: u8| ChainHash([n; 32]);
    let space = SpaceId("spc_proof".into());
    let (a, b) = (
        Ed25519Signer::from_seed("chk-a", &[1u8; 32]),
        Ed25519Signer::from_seed("chk-b", &[2u8; 32]),
    );
    let marker = |signer: &Ed25519Signer, upto: u64, head: ChainHash| {
        let bytes = Checkpoint::signed_bytes(&space, upto, head, Timestamp(upto));
        serde_json::json!({
            "kind": "checkpoint", "upto": upto, "head": hex(&head.0), "at": upto,
            "keyId": signer.key_id(), "signature": hex(&signer.sign(&bytes)),
        })
    };
    let doc = serde_json::json!({
        "schema": "ordo.chainproof/1", "space": space.0, "from": 0, "to": 1,
        "verifiableFrom": 0, "genesis": true, "anchor": hex(&[0; 32]),
        "links": [
            { "idx": 0, "prev": hex(&[0; 32]), "hash": hex(&hash(1).0) },
            { "idx": 1, "prev": hex(&hash(1).0), "hash": hex(&hash(2).0) },
        ],
        "head": hex(&hash(2).0),
        "anchors": [marker(&a, 1, hash(1)), marker(&b, 2, hash(2))],
    });
    let file = std::env::temp_dir().join(format!("ordo-two-keys-{}.json", std::process::id()));
    std::fs::write(&file, doc.to_string()).unwrap();
    let run = |keys: &[&Ed25519Signer], more: &[&str]| {
        let mut c = std::process::Command::new(env!("CARGO_BIN_EXE_ordo-verify-proof"));
        c.arg("proof").arg("--file").arg(&file).args(more);
        for k in keys {
            let v = k.verifier();
            c.args(["--key", &v.public_hex(), "--key-id", v.key_id()]);
        }
        let out = c.output().unwrap();
        let said = String::from_utf8_lossy(&out.stdout).into_owned()
            + &String::from_utf8_lossy(&out.stderr);
        (out.status.code(), said)
    };
    let (both, one) = (run(&[&b, &a], &[]), run(&[&b], &[]));
    let unpaired = run(&[&b], &["--key-id", "chk-a"]);
    let shadow = run(&[&Ed25519Signer::from_seed("chk-a", &[3u8; 32]), &a], &[]);
    std::fs::remove_file(&file).unwrap();
    assert_eq!(both.0, Some(0), "{}", both.1);
    assert!(both.1.contains("2 signed markers checked"), "{}", both.1);
    assert_eq!(one.0, Some(3), "{}", one.1);
    assert!(one.1.contains("signed by key `chk-a`"), "{}", one.1);
    assert_eq!(unpaired.0, Some(2), "{}", unpaired.1);
    assert_eq!(shadow.0, Some(2), "{}", shadow.1);
    assert!(
        shadow.1.contains("two different public keys"),
        "{}",
        shadow.1
    );
}
