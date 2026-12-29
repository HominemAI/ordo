//! `ordo peers key|rotate-key` refuse what they cannot do, by name
//! (`plan-federation-grants.md` G9). That `ordo apply` registers the key and
//! a rotation moves it is proved against a real identity service and 2
//! deployments in `ordo-host/tests/peer_grantee.rs`, which drives the ops
//! these commands call.
//!
//! A regression looks like a command that runs with no host, or accepts a
//! flag it does not read, or an apply that registers a registered key again.

mod support;
use serde_json::json;
use support::deployment;
use support::fake_door::{row, serve};

#[test]
fn peers_refuses_what_it_cannot_do_and_names_the_fix() {
    std::env::remove_var("ORDO_HOST");

    let out = deployment::run("peers", &[]);
    assert_ne!(out.code, 0, "{}", out.report);
    assert!(
        out.report.contains("ordo peers rotate-key"),
        "{}",
        out.report
    );

    // `key` also has a direct path, so its refusal names both.
    let out = deployment::run("peers", &["key".into()]);
    assert_ne!(out.code, 0, "{}", out.report);
    assert!(out.report.contains("--host <url>"), "{}", out.report);
    assert!(out.report.contains("--direct"), "{}", out.report);

    // `--direct` is offered for `key` alone.
    let out = deployment::run("peers", &["rotate-key".into(), "--direct".into()]);
    assert_ne!(out.code, 0, "{}", out.report);
    assert!(
        out.report
            .contains("`--direct` is not offered for `ordo peers rotate-key`"),
        "{}",
        out.report
    );

    let out = deployment::run("peers", &["rotate-key".into()]);
    assert_ne!(out.code, 0, "{}", out.report);
    assert!(out.report.contains("--host <h>"), "{}", out.report);

    let out = deployment::run(
        "peers",
        &[
            "rotate-key".into(),
            "--host".into(),
            "http://127.0.0.1:1".into(),
            "--overlap-secs".into(),
            "soon".into(),
        ],
    );
    assert_ne!(out.code, 0, "{}", out.report);
    assert!(out.report.contains("--overlap-secs"), "{}", out.report);

    let out = deployment::run("peers", &["rotate".into()]);
    assert_ne!(out.code, 0, "{}", out.report);
    assert!(
        out.report
            .contains("`key`, `register-key` and `rotate-key`"),
        "{}",
        out.report
    );
}

/// One HTTP request read off `stream`: its request line and its body.
fn read_request(stream: &mut std::net::TcpStream) -> (String, String) {
    use std::io::Read;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    // Bounded: a client that sends less than a request fails here by name.
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(10)))
        .unwrap();
    let head_end = loop {
        let n = stream.read(&mut chunk).unwrap_or_else(|e| {
            panic!(
                "no whole request within 10s ({e}): {:?}",
                String::from_utf8_lossy(&buf)
            )
        });
        assert!(n > 0, "the request ended early");
        buf.extend_from_slice(&chunk[..n]);
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let lower = head.to_ascii_lowercase();
    let want = lower
        .lines()
        .find_map(|l| l.strip_prefix("content-length:"))
        .and_then(|v| v.trim().parse::<usize>().ok());
    let chunked = lower.contains("transfer-encoding: chunked");
    loop {
        let body = &buf[head_end..];
        let done = match want {
            Some(n) => body.len() >= n,
            None if chunked => body.ends_with(b"0\r\n\r\n"),
            None => true,
        };
        if done {
            break;
        }
        let n = stream.read(&mut chunk).expect("reads");
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let mut body = String::from_utf8_lossy(&buf[head_end..]).to_string();
    if chunked {
        // One chunk: its size line, the data, then the last chunk.
        body = body.split("\r\n").nth(1).unwrap_or_default().to_string();
    }
    (head.lines().next().unwrap_or_default().to_string(), body)
}

/// `ordo peers rotate-key` sends no identity token to the door op: the
/// server signs the rotation with the key registered now (G9). A
/// regression looks like a `token` param in the op's body, which a stolen
/// token could again ride.
#[test]
fn rotate_key_sends_no_identity_token() {
    use std::io::Write;
    std::env::remove_var("ORDO_HOST");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a port");
    let addr = listener.local_addr().unwrap();
    // Bounded: a CLI that never calls ends the wait after 15 seconds, and
    // the test then shows what the CLI said instead.
    listener.set_nonblocking(true).unwrap();
    let door = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        let mut stream = loop {
            match listener.accept() {
                Ok((s, _)) => break s,
                Err(_) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(50))
                }
                Err(_) => return None,
            }
        };
        stream.set_nonblocking(false).unwrap();
        let (line, body) = read_request(&mut stream);
        let answer = serde_json::json!({ "rows": [{
            "handle": "viewer",
            "granteeKey": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "previousGranteeKey": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "version": 2,
            "registered": true,
        }]})
        .to_string();
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
             connection: close\r\n\r\n{answer}",
            answer.len()
        );
        Some((line, body))
    });
    let out = deployment::run(
        "peers",
        &[
            "rotate-key".into(),
            "--host".into(),
            format!("http://{addr}"),
            "--token".into(),
            "door-token".into(),
            "--space".into(),
            "home".into(),
            "--overlap-secs".into(),
            "30".into(),
        ],
    );
    let Some((line, body)) = door.join().expect("the door thread") else {
        panic!("the CLI never called the door: {}", out.report)
    };
    assert!(line.starts_with("POST /op/std.peer.rotateKey"), "{line}");
    let sent: serde_json::Value = serde_json::from_str(&body).expect("a JSON body");
    assert!(sent.get("token").is_none(), "no identity token: {sent}");
    assert_eq!(sent["overlapSecs"], 30, "{sent}");
    assert_eq!(out.code, 0, "{}", out.report);
    assert!(out.report.contains("version     v2"), "{}", out.report);
    assert!(
        out.report.contains("old key     aaaaaaaa"),
        "{}",
        out.report
    );
}

/// `ordo apply --host` of a file with a `peer` block registers the grantee
/// key with the token it holds when the deployment says it is not
/// registered, and a later apply only asks (G9).
#[test]
fn apply_registers_the_grantee_key_once() {
    std::env::remove_var("ORDO_HOST");
    let dir = std::env::temp_dir().join(format!("ordo-peers-apply-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let file = dir.join("viewer.ordo");
    std::fs::write(
        &file,
        "domain viewer @ 1.0.0\n\npeer journal {\n  std.notes.list\n}\n",
    )
    .expect("write program");

    let registered = std::sync::atomic::AtomicBool::new(false);
    let door = serve(move |c| {
        use std::sync::atomic::Ordering::SeqCst;
        if c.op() == ordo_host::peer_ops::KEY_STATUS {
            row(json!({ "registered": registered.load(SeqCst) }))
        } else if c.op() == ordo_host::peer_ops::REGISTER_KEY {
            registered.store(true, SeqCst);
            row(json!({
                "granteeKey": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                "version": 1,
                "registered": true,
            }))
        } else if c.op() == ordo_host::apply_op::APPLY {
            row(json!({
                "version": "1.0.0", "ordinal": 1, "notes": [],
                "schema": { "state": "matches", "pending": 0 }, "stored": "written",
                "activation": { "state": "alreadyActive", "version": "1.0.0" },
                "tenants": { "advanced": 0, "current": 0, "held": [] },
            }))
        } else {
            row(json!({}))
        }
    });
    let apply = || deployment::run("apply", &door.args(&[file.to_str().unwrap(), "--no-wait"]));
    let registrations = || {
        door.seen()
            .into_iter()
            .filter(|c| c.op() == ordo_host::peer_ops::REGISTER_KEY)
            .collect::<Vec<_>>()
    };

    let out = apply();
    assert_eq!(out.code, 0, "{}", out.report);
    assert!(
        out.report.starts_with(
            "peer key    registered grantee key v1 (bbbbbbbb) at the identity service\n"
        ),
        "{}",
        out.report
    );
    let sent = registrations();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].body["token"], "t", "{}", sent[0].body);

    let out = apply();
    assert_eq!(out.code, 0, "{}", out.report);
    assert!(!out.report.contains("peer key"), "{}", out.report);
    assert_eq!(registrations().len(), 1, "a registered key is only asked");

    let out = deployment::run("peers", &door.args(&["register-key"]));
    assert_eq!(out.code, 0, "{}", out.report);
    assert_eq!(
        out.report,
        "peer key    already registered at the identity service\n"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
