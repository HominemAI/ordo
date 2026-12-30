//! Ports for the servers the tests start, shared by every test file that
//! starts one (ordo-console's and ordo-supervisor's include it by path).
//!
//! A test hands its child a port number, so the port is free between the
//! pick and the child's bind. nextest runs each test in its own process,
//! so a list kept in one process does not stop another test being handed
//! the same number. Its server then answers this test's requests.

#![allow(dead_code)]

use std::io::{Read, Seek, SeekFrom};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::path::Path;
use std::process::Child;
use std::sync::Mutex;
use std::time::Duration;

/// Claim `port` against every test process on this machine, until this one
/// exits. The claim is a UDP socket: the child can still bind the TCP port,
/// and a second claim of it fails.
pub fn claim(port: u16) -> bool {
    static HELD: Mutex<Vec<UdpSocket>> = Mutex::new(Vec::new());
    let Ok(socket) = UdpSocket::bind(("127.0.0.1", port)) else {
        return false;
    };
    HELD.lock().unwrap_or_else(|p| p.into_inner()).push(socket);
    true
}

/// A free port no other test holds.
pub fn free_port() -> u16 {
    for _ in 0..1000 {
        let l = TcpListener::bind("127.0.0.1:0").expect("a port");
        let port = l.local_addr().expect("addr").port();
        if claim(port) {
            return port;
        }
    }
    panic!("no port free of another test's claim in 1000 tries");
}

/// The line `ordo-host` prints once it holds its port. A server that could
/// not bind never prints it, so an answer on the port without it is some
/// other process's.
pub const BOUND: &str = "  boot        revision=";

/// The log's length now: take it before the spawn, since logs are appended
/// to and an earlier server's [`BOUND`] line stays in them.
pub fn log_len(log: &Path) -> u64 {
    std::fs::metadata(log).map_or(0, |m| m.len())
}

fn said_since(log: &Path, from: u64) -> String {
    let mut said = Vec::new();
    if let Ok(mut f) = std::fs::File::open(log) {
        if f.seek(SeekFrom::Start(from)).is_ok() {
            let _ = f.read_to_end(&mut said);
        }
    }
    String::from_utf8_lossy(&said).into_owned()
}

/// Wait until the child itself serves on `port`. `log` takes the child's
/// stdout, and `from` is [`log_len`] before the spawn.
///
/// 60 s: under nextest several deployments boot at once on one node
/// (run 41294339083 ran out at 15 s).
pub fn wait_for_live(port: u16, child: &mut Child, log: &Path, from: u64) {
    for _ in 0..1200 {
        if let Ok(Some(status)) = child.try_wait() {
            let said = said_since(log, from);
            panic!("the binary exited before serving: {status}\n{said}");
        }
        if said_since(log, from).contains(BOUND) && TcpStream::connect(("127.0.0.1", port)).is_ok()
        {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let said = said_since(log, from);
    panic!("the binary never bound {port} in 60 s\n{said}");
}
