//! A door that answers what the test tells it to, on a loopback port, with
//! no database behind it. For the tests of what a command prints for each
//! answer the door can give: the success text and every refusal. The real
//! door, over Postgres, is `door.rs`.
//!
//! One request per connection. The server runs on plain threads, so the
//! command under test keeps its own runtime.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

/// One request the door received.
#[derive(Clone, Debug)]
pub struct Call {
    pub method: String,
    /// The path with its query, `/op/std.deployment.status?id=3`.
    pub path: String,
    /// The JSON body of a `POST`, `Null` for a `GET`.
    pub body: Value,
    /// The bearer token it carried, when it carried one.
    pub bearer: Option<String>,
}

impl Call {
    /// The op's name, from the path.
    pub fn op(&self) -> &str {
        let p = self.path.strip_prefix("/op/").unwrap_or(&self.path);
        p.split('?').next().unwrap_or(p)
    }
}

pub struct FakeDoor {
    pub host: String,
    pub calls: Arc<Mutex<Vec<Call>>>,
}

impl FakeDoor {
    /// The door flags every command takes, after the command's own words.
    pub fn args(&self, rest: &[&str]) -> Vec<String> {
        let mut args: Vec<String> = rest.iter().map(|s| s.to_string()).collect();
        args.extend(
            ["--host", &self.host, "--token", "t", "--space", "system"]
                .iter()
                .map(|s| s.to_string()),
        );
        args
    }

    /// Every request so far.
    pub fn seen(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }

    /// The last request.
    pub fn last(&self) -> Call {
        self.seen().last().expect("a request").clone()
    }
}

/// An answer: one result row.
pub fn row(r: Value) -> (u16, Value) {
    (200, json!({ "rows": [r] }))
}

/// An answer: a refusal with a class and a message.
pub fn refusal(status: u16, code: &str, message: &str) -> (u16, Value) {
    (
        status,
        json!({ "error": { "code": code, "message": message } }),
    )
}

/// Serve `answer` for every request.
pub fn serve(answer: impl Fn(&Call) -> (u16, Value) + Send + Sync + 'static) -> FakeDoor {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let calls: Arc<Mutex<Vec<Call>>> = Arc::default();
    let seen = calls.clone();
    let answer = Arc::new(answer);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let (seen, answer) = (seen.clone(), answer.clone());
            std::thread::spawn(move || {
                let Some(call) = read_call(&mut stream) else {
                    return;
                };
                seen.lock().unwrap().push(call.clone());
                let (status, body) = answer(&call);
                let body = body.to_string();
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\n\
                     content-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.flush();
            });
        }
    });
    FakeDoor {
        host: format!("http://{addr}"),
        calls,
    }
}

fn read_call(stream: &mut std::net::TcpStream) -> Option<Call> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let mut lines = head.lines();
    let mut first = lines.next()?.split(' ');
    let method = first.next()?.to_string();
    let path = first.next()?.to_string();
    let bearer = head
        .lines()
        .filter_map(|l| l.split_once(':'))
        .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
        .and_then(|(_, v)| v.trim().strip_prefix("Bearer "))
        .map(str::to_string);
    let len: usize = lines
        .filter_map(|l| l.split_once(':'))
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.trim().parse().ok())
        .unwrap_or(0);
    while buf.len() < head_end + len {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let body = serde_json::from_slice(&buf[head_end..]).unwrap_or(Value::Null);
    Some(Call {
        method,
        path,
        body,
        bearer,
    })
}
