//! The database password, and the one place a connection is opened with it.
//!
//! A password kept in a file can change while the server runs: a secret
//! store rewrites its mount, or the deployment owner replaces the file.
//! [`PoolConfig::open`] is the only opener in this crate, so every
//! connection (the pools', a listener's, a leadership lock's, a tenant's)
//! follows a rotation the same way: when Postgres refuses the password, it
//! is read again from where it came from, and if it changed the connection
//! is tried once more with the new one. Never more than once.
//!
//! **Asked only on a refusal.** A connection the server takes reads no
//! file. A file written before the role is changed in Postgres therefore
//! changes nothing until the old password stops working.
//!
//! **Many refusals, one read.** Clones of a [`Password`] share what they
//! hold. Connections refused together wait for one read and all use its
//! answer. A read that fails keeps the password held, and is logged once
//! until a read succeeds again.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tokio_postgres::tls::NoTlsStream;
use tokio_postgres::{Client, Connection, NoTls, Socket};

use crate::{driver_error, PoolConfig, PoolError};

/// Reads the password again, or says why it could not. The reason is
/// logged, so it never holds the password.
type Reader = dyn Fn() -> Result<String, String> + Send + Sync;

/// A database password. A clone is the same password: one that was read
/// again is read again for every clone.
#[derive(Clone)]
pub struct Password(Arc<Inner>);

struct Inner {
    origin: Origin,
    held: Mutex<Held>,
    /// Held while the password is read again, so refusals that come
    /// together cause one read.
    reading: tokio::sync::Mutex<()>,
}

enum Origin {
    /// Given as a value. It cannot change while the process runs. `hint`
    /// says what would let it, and is logged at the first refusal.
    Value { hint: Option<String> },
    /// Kept in a file, named for the log, and read again with `read`.
    File { name: String, read: Arc<Reader> },
}

struct Held {
    value: Arc<str>,
    /// How many times it has been read again.
    reads: u64,
    /// Whether the log already has the present trouble.
    told: bool,
}

/// What one connection was tried with.
struct Tried {
    value: Arc<str>,
    reads: u64,
}

impl Password {
    fn new(value: &str, origin: Origin) -> Password {
        Password(Arc::new(Inner {
            origin,
            held: Mutex::new(Held {
                value: Arc::from(value),
                reads: 0,
                told: false,
            }),
            reading: tokio::sync::Mutex::new(()),
        }))
    }

    /// `value`, read from the place `name` says, and read again there with
    /// `read` when the server refuses it. `read`'s error is logged: it must
    /// not hold the password.
    pub fn kept_in(
        name: impl Into<String>,
        value: &str,
        read: impl Fn() -> Result<String, String> + Send + Sync + 'static,
    ) -> Password {
        Password::new(
            value,
            Origin::File {
                name: name.into(),
                read: Arc::new(read),
            },
        )
    }

    /// The password the secret setting `name` gives, `value`. `again` reads it
    /// again ([`ordo_env::secret_again`]), when it is in the file form. In the
    /// value form the password is fixed, and the first refusal says so in the
    /// log.
    pub(crate) fn from_setting(
        name: &str,
        value: &str,
        again: Option<impl Fn() -> Result<String, ordo_env::SecretError> + Send + Sync + 'static>,
    ) -> Password {
        let file = format!("{name}_FILE");
        match again {
            Some(read) => Password::kept_in(file, value, move || read().map_err(|e| e.to_string())),
            None => Password::new(
                value,
                Origin::Value {
                    hint: Some(format!(
                        "{name} was given as a value, which cannot change without a restart. \
                         Keep the password in a file named by {file} instead, and a changed \
                         password is picked up with no restart"
                    )),
                },
            ),
        }
    }

    /// This password, followed through `read` when there is one.
    pub(crate) fn followed(
        self,
        name: String,
        read: Option<impl Fn() -> Result<String, String> + Send + Sync + 'static>,
    ) -> Password {
        match read {
            Some(read) => Password::kept_in(name, &self.value(), read),
            None => self,
        }
    }

    fn value(&self) -> Arc<str> {
        self.held().value.clone()
    }

    fn held(&self) -> MutexGuard<'_, Held> {
        self.0.held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn tried(&self) -> Tried {
        let held = self.held();
        Tried {
            value: held.value.clone(),
            reads: held.reads,
        }
    }

    /// The server refused `tried`. The password to try once more, or `None`
    /// when there is no other.
    async fn after_refusal(&self, tried: &Tried) -> Option<Arc<str>> {
        let (name, read) = match &self.0.origin {
            Origin::File { name, read } => (name, read.clone()),
            Origin::Value { hint } => {
                let first = !std::mem::replace(&mut self.held().told, true);
                if let (true, Some(hint)) = (first, hint) {
                    eprintln!("database: the server refused the password. {hint}");
                }
                return None;
            }
        };
        let _one = self.0.reading.lock().await;
        {
            let held = self.held();
            if held.value != tried.value {
                return Some(held.value.clone());
            }
            // Read again since this connection was begun, and the same.
            if held.reads != tried.reads {
                return None;
            }
        }
        // Off the runtime's threads: a mount can be slow.
        let answer = match tokio::task::spawn_blocking(move || read()).await {
            Ok(answer) => answer,
            Err(_) => Err("the read did not finish".to_string()),
        };
        let mut held = self.held();
        held.reads += 1;
        match answer {
            Ok(new) => {
                held.told = false;
                if *new == *held.value {
                    return None;
                }
                held.value = Arc::from(new);
                eprintln!(
                    "database: the server refused the password, and {name} holds a new one. \
                     Connecting with it"
                );
                Some(held.value.clone())
            }
            Err(why) => {
                if !std::mem::replace(&mut held.told, true) {
                    eprintln!(
                        "database: the server refused the password, and {name} could not be read \
                         again, so the password held is kept: {why}"
                    );
                }
                None
            }
        }
    }
}

/// A password given as a value, with nowhere to read it from again.
impl From<&str> for Password {
    fn from(value: &str) -> Password {
        Password::new(value, Origin::Value { hint: None })
    }
}

impl From<String> for Password {
    fn from(value: String) -> Password {
        Password::from(value.as_str())
    }
}

/// The password itself, for a connection string handed to another client.
/// `{:?}` is the form for a log, and never shows it.
impl std::fmt::Display for Password {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.value())
    }
}

/// Written by hand so the password cannot reach a log line.
impl std::fmt::Debug for Password {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<redacted>")
    }
}

/// The same password now, wherever each came from.
impl PartialEq for Password {
    fn eq(&self, other: &Password) -> bool {
        self.value() == other.value()
    }
}

impl Eq for Password {}

impl PoolConfig {
    /// Open a connection with `dial`'s options and this config's password.
    /// The one opener: see the module doc for what it does when the server
    /// refuses the password.
    pub(crate) async fn open(
        &self,
        mut dial: tokio_postgres::Config,
    ) -> Result<(Client, Connection<Socket, NoTlsStream>), PoolError> {
        let Some(password) = &self.password else {
            return dial.connect(NoTls).await.map_err(driver_error);
        };
        let tried = password.tried();
        dial.password(&*tried.value);
        let refused = match dial.connect(NoTls).await {
            Ok(open) => return Ok(open),
            Err(e) => driver_error(e),
        };
        if !refused.is_auth_failure() {
            return Err(refused);
        }
        match password.after_refusal(&tried).await {
            Some(new) => {
                dial.password(&*new);
                dial.connect(NoTls).await.map_err(driver_error)
            }
            None => Err(refused),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    /// A server that speaks just enough Postgres to ask for a password and
    /// take it or refuse it with 28P01.
    struct Server {
        port: u16,
        takes: Arc<Mutex<String>>,
        asked: Arc<AtomicUsize>,
    }

    impl Server {
        /// `together`: no connection is answered until this many have sent
        /// their password. Only the first that many wait.
        async fn start(takes: &str, together: usize) -> Server {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let port = listener.local_addr().expect("address").port();
            let takes = Arc::new(Mutex::new(takes.to_string()));
            let asked = Arc::new(AtomicUsize::new(0));
            let gate = Arc::new(tokio::sync::Barrier::new(together));
            let (t, a) = (takes.clone(), asked.clone());
            tokio::spawn(async move {
                while let Ok((socket, _)) = listener.accept().await {
                    tokio::spawn(answer(socket, t.clone(), a.clone(), gate.clone(), together));
                }
            });
            Server { port, takes, asked }
        }

        fn now_takes(&self, password: &str) {
            *self.takes.lock().unwrap() = password.to_string();
        }

        fn asked(&self) -> usize {
            self.asked.load(Ordering::SeqCst)
        }

        fn config(&self, password: Password) -> PoolConfig {
            PoolConfig {
                host: "127.0.0.1".into(),
                port: self.port,
                user: "ordo".into(),
                db: "ordo".into(),
                password: Some(password),
                size: 2,
                acquire_timeout: std::time::Duration::from_secs(10),
                schema: crate::DEFAULT_SCHEMA.into(),
            }
        }
    }

    async fn body(socket: &mut TcpStream) -> Vec<u8> {
        let len = socket.read_i32().await.expect("length") as usize;
        let mut body = vec![0; len - 4];
        socket.read_exact(&mut body).await.expect("body");
        body
    }

    async fn answer(
        mut socket: TcpStream,
        takes: Arc<Mutex<String>>,
        asked: Arc<AtomicUsize>,
        gate: Arc<tokio::sync::Barrier>,
        together: usize,
    ) {
        body(&mut socket).await;
        // AuthenticationCleartextPassword.
        socket
            .write_all(&[b'R', 0, 0, 0, 8, 0, 0, 0, 3])
            .await
            .expect("ask");
        assert_eq!(socket.read_u8().await.expect("tag"), b'p');
        let mut given = body(&mut socket).await;
        given.pop();
        if asked.fetch_add(1, Ordering::SeqCst) < together {
            gate.wait().await;
        }
        let good = given == takes.lock().unwrap().as_bytes();
        let reply: Vec<u8> = if good {
            // AuthenticationOk, ReadyForQuery.
            vec![b'R', 0, 0, 0, 8, 0, 0, 0, 0, b'Z', 0, 0, 0, 5, b'I']
        } else {
            let fields = b"SFATAL\0VFATAL\0C28P01\0Mpassword authentication failed\0\0";
            let mut m = vec![b'E'];
            m.extend((fields.len() as i32 + 4).to_be_bytes());
            m.extend(fields);
            m
        };
        socket.write_all(&reply).await.expect("reply");
        // Keep the connection until the client closes it.
        let _ = socket.read_to_end(&mut Vec::new()).await;
    }

    async fn open(cfg: &PoolConfig) -> Result<(), PoolError> {
        cfg.open(cfg.pg()).await.map(|_| ())
    }

    /// A file of this test's own, removed when the test ends.
    struct File(PathBuf);

    impl File {
        fn holding(name: &str, text: &str) -> File {
            let path =
                std::env::temp_dir().join(format!("ordo-password-{}-{name}", std::process::id()));
            std::fs::write(&path, text).expect("write");
            File(path)
        }

        fn password(&self) -> Password {
            let path = self.0.display().to_string();
            let get = |k: &str| (k == "ORDO_PG_PASSWORD_FILE").then(|| path.clone());
            let read = ordo_env::secret_again_from("ORDO_PG_PASSWORD", &get).expect("a file");
            let value = read().expect("read");
            Password::from_setting("ORDO_PG_PASSWORD", &value, Some(read))
        }
    }

    impl Drop for File {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[tokio::test]
    async fn a_password_changed_in_its_file_is_picked_up_with_one_retry() {
        let server = Server::start("old", 1).await;
        let file = File::holding("changed", "old\n");
        let cfg = server.config(file.password());
        // A clone made before the change, as a listener's or a tenant's is.
        let clone = cfg.clone();
        open(&cfg).await.expect("the first password");
        assert_eq!(server.asked(), 1);

        // The file first: the old password still works, so nothing is read.
        std::fs::write(&file.0, "new\n").expect("write");
        open(&cfg).await.expect("the old password is still good");
        assert_eq!(server.asked(), 2);

        server.now_takes("new");
        open(&cfg).await.expect("the new password");
        assert_eq!(server.asked(), 4, "one refusal and one retry");
        open(&clone).await.expect("a clone holds it too");
        assert_eq!(server.asked(), 5, "no second refusal");
    }

    #[tokio::test]
    async fn a_wrong_password_that_did_not_change_fails_once() {
        let server = Server::start("right", 1).await;
        let file = File::holding("unchanged", "wrong");
        let e = open(&server.config(file.password())).await.unwrap_err();
        assert!(e.is_auth_failure(), "{e}");
        assert_eq!(server.asked(), 1);

        // A value with nowhere to read it from again is the same.
        let e = open(&server.config("wrong".into())).await.unwrap_err();
        assert!(e.is_auth_failure(), "{e}");
        assert_eq!(server.asked(), 2);
    }

    #[tokio::test]
    async fn a_new_password_the_server_also_refuses_is_tried_once() {
        let server = Server::start("right", 1).await;
        let file = File::holding("both-wrong", "wrong");
        let cfg = server.config(file.password());
        std::fs::write(&file.0, "wrong too").expect("write");
        let e = open(&cfg).await.unwrap_err();
        assert!(e.is_auth_failure(), "{e}");
        assert_eq!(server.asked(), 2);
    }

    #[tokio::test]
    async fn a_file_that_cannot_be_read_again_keeps_the_password() {
        let server = Server::start("other", 1).await;
        let file = File::holding("gone", "held");
        let cfg = server.config(file.password());
        std::fs::remove_file(&file.0).expect("remove");
        assert!(open(&cfg).await.unwrap_err().is_auth_failure());
        assert_eq!(server.asked(), 1);
        server.now_takes("held");
        open(&cfg).await.expect("the password held");
    }

    #[tokio::test]
    async fn a_password_in_a_connection_strings_file_is_followed() {
        let server = Server::start("new", 1).await;
        let url = |p: &str| format!("postgres://ordo:{p}@127.0.0.1:{}/ordo", server.port);
        let file = File::holding("url", &url("old"));
        let path = file.0.display().to_string();
        let cfg = crate::dburl::parse_database_url(&url("old"), 1).expect("parses");
        let follow = |var: &'static str| {
            let get = |k: &str| (k == var).then(|| path.clone());
            crate::dburl::follow_password(cfg.clone(), "ORDO_CONSOLE_DATABASE_URL", &get)
        };
        std::fs::write(&file.0, url("new")).expect("write");
        // Given as a value: nothing to read again.
        let fixed = follow("ORDO_CONSOLE_DATABASE_URL");
        assert!(open(&fixed).await.unwrap_err().is_auth_failure());
        open(&follow("ORDO_CONSOLE_DATABASE_URL_FILE"))
            .await
            .expect("the password the file holds now");
    }

    /// Every connection is refused before any is answered, so all of them
    /// were begun with the same password.
    async fn refused_together(new: &'static str) -> (usize, usize, usize) {
        const MANY: usize = 20;
        let server = Server::start("new", MANY).await;
        let reads = Arc::new(AtomicUsize::new(0));
        let counted = reads.clone();
        let cfg = server.config(Password::kept_in("a test", "old", move || {
            counted.fetch_add(1, Ordering::SeqCst);
            Ok(new.to_string())
        }));
        let tasks: Vec<_> = (0..MANY)
            .map(|_| {
                let cfg = cfg.clone();
                tokio::spawn(async move { open(&cfg).await.is_ok() })
            })
            .collect();
        let mut opened = 0;
        for t in tasks {
            opened += usize::from(t.await.expect("task"));
        }
        (opened, reads.load(Ordering::SeqCst), server.asked())
    }

    #[tokio::test]
    async fn many_refusals_at_once_read_the_password_once() {
        assert_eq!(refused_together("new").await, (20, 1, 40));
        assert_eq!(refused_together("old").await, (0, 1, 20));
    }

    #[test]
    fn a_password_is_never_shown() {
        assert_eq!(format!("{:?}", Password::from("hunter2")), "<redacted>");
    }
}
