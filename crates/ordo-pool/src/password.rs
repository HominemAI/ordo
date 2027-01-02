//! The database password, and the one place a connection is opened with it.
//!
//! A password kept in a file can change while the server runs: a secret
//! store rewrites its mount, or the deployment owner replaces the file.
//! [`PoolConfig::open`] is the only opener in this crate, so every
//! connection (the pools', a listener's, a leadership lock's, a tenant's)
//! follows a rotation the same way: when Postgres refuses the password, it
//! is read again from where it came from, and if the file holds another the
//! connection is tried once more with that one. Never more than once.
//!
//! **Kept only once it has worked.** The new password replaces the one held
//! after a connection has opened with it. A file changed before Postgres is
//! therefore harmless: one refusal (a tenant database with a fault of its
//! own, say) costs that connection a second try, and every other connection
//! goes on with the password that works.
//!
//! **Asked only on a refusal.** A connection the server takes reads no file.
//!
//! **Many refusals, one read.** Clones of a [`Password`] share what they
//! hold. Connections refused together wait for one read and all use its
//! answer. That is per [`Password`], not per process: each
//! [`PoolConfig::from_env`] and each credential label makes its own. A read is waited for at most [`crate::settings::PASSWORD_READ`];
//! one that fails or is late leaves the refusal as it was, and is logged
//! once until a read succeeds again.
//!
//! **Which refusals.** SQLSTATE 28P01 and 28000
//! ([`PoolError::is_auth_failure`]). Postgres answers 28P01 for a password it
//! checks itself, and 28000 when PAM, LDAP or RADIUS refused it. It sends
//! 28000 for other reasons too (no `pg_hba.conf` entry, a role that may not
//! log in); those cost one read and change nothing.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::sync::oneshot;

use crate::tls::{Dialling, Opened};
use crate::{PoolConfig, PoolError};

/// Reads the password again, or says why it could not. The reason is
/// logged, so it never holds the password.
type Reader = dyn Fn() -> Answer + Send + Sync;

type Answer = Result<String, String>;

/// A database password. A clone is the same password: one that was read
/// again is read again for every clone.
#[derive(Clone)]
pub struct Password(Arc<Inner>);

struct Inner {
    origin: Origin,
    held: Mutex<Held>,
    /// Held while the password is read again, so refusals that come
    /// together cause one read. Holds a read that was late, so that a mount
    /// that hangs keeps one thread and not one for each refusal.
    reading: tokio::sync::Mutex<Option<oneshot::Receiver<Answer>>>,
}

enum Origin {
    /// Given as a value. It cannot change while the process runs. `hint`
    /// says what would let it, and is logged at the first refusal.
    Value { hint: Option<String> },
    /// Kept in a file, named for the log, and read again with `read`.
    File { name: String, read: Arc<Reader> },
}

struct Held {
    /// The password in use: the first one, or the last that opened a
    /// connection.
    value: Arc<str>,
    /// What the last read found, whether or not it has worked. `None` before
    /// the first read and after one that failed.
    found: Option<Arc<str>>,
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
                found: None,
                reads: 0,
                told: false,
            }),
            reading: tokio::sync::Mutex::new(None),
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
            Some(read) => Password::kept_in(name, &self.reveal(), read),
            None => self,
        }
    }

    /// The password itself, in plain text. Only for building a URL or a
    /// connection string for another client; never for a log or an error.
    pub fn reveal(&self) -> Arc<str> {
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

    /// Whether this is the first trouble since a read succeeded, for a log
    /// line said once.
    fn first_trouble(&self) -> bool {
        !std::mem::replace(&mut self.held().told, true)
    }

    /// The server refused `tried`. The password to try once more, or `None`
    /// when there is no other.
    async fn after_refusal(&self, tried: &Tried, within: Duration) -> Option<Arc<str>> {
        let (name, read) = match &self.0.origin {
            Origin::File { name, read } => (name, read),
            Origin::Value { hint } => {
                if let (true, Some(hint)) = (self.first_trouble(), hint) {
                    eprintln!("database: the server refused the password. {hint}");
                }
                return None;
            }
        };
        let mut reading = self.0.reading.lock().await;
        {
            let held = self.held();
            if held.value != tried.value {
                return Some(held.value.clone());
            }
            // Read again since this connection was begun: that answer.
            if held.reads != tried.reads {
                return held.found.clone().filter(|f| *f != tried.value);
            }
        }
        let answer = read_within(&mut reading, read, within).await;
        let (found, failed) = match answer {
            Ok(text) => (Some(Arc::<str>::from(text)), None),
            Err(why) => (None, Some(why)),
        };
        {
            let mut held = self.held();
            held.reads += 1;
            held.found = found.clone();
            if failed.is_none() {
                held.told = false;
            }
        }
        if let Some(why) = failed.filter(|_| self.first_trouble()) {
            eprintln!(
                "database: the server refused the password, and {name} could not be read again, \
                 so the password held is kept: {why}"
            );
        }
        found.filter(|f| *f != tried.value)
    }

    /// A connection opened with `new` after `tried` was refused: keep it.
    fn worked(&self, tried: &Tried, new: Arc<str>) {
        let kept = {
            let mut held = self.held();
            // Unless another connection moved it on meanwhile.
            let ours = held.value == tried.value;
            if ours {
                held.value = new;
            }
            ours
        };
        if let (true, Origin::File { name, .. }) = (kept, &self.0.origin) {
            eprintln!(
                "database: the server refused the password held and took the new one in {name}, \
                 which is used from now on"
            );
        }
    }
}

/// `read`'s answer, waited for at most `within`. On a thread of its own,
/// since a mount can hang, and a runtime waits for its own threads when it
/// shuts down. A late read stays in `reading` and is waited for again before
/// another is begun.
async fn read_within(
    reading: &mut Option<oneshot::Receiver<Answer>>,
    read: &Arc<Reader>,
    within: Duration,
) -> Answer {
    // One that finished after its wait was given up is old: begin again.
    if let Some(Ok(_) | Err(oneshot::error::TryRecvError::Closed)) =
        reading.as_mut().map(oneshot::Receiver::try_recv)
    {
        *reading = None;
    }
    // Waited for where it is kept: a caller that goes away while it waits
    // leaves the read for the next one.
    let answer = match reading {
        Some(late) => late,
        None => {
            let (tx, rx) = oneshot::channel();
            let read = read.clone();
            std::thread::Builder::new()
                .name("password-read".into())
                .spawn(move || {
                    let _ = tx.send(read());
                })
                .map_err(|e| format!("no thread to read it on: {e}"))?;
            reading.insert(rx)
        }
    };
    let Ok(answer) = tokio::time::timeout(within, answer).await else {
        return Err(format!(
            "no answer in {} ms ({})",
            within.as_millis(),
            crate::settings::PASSWORD_READ.name
        ));
    };
    *reading = None;
    answer.unwrap_or_else(|_| Err("the read did not finish".to_string()))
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

/// Never the password: [`Password::reveal`] is the one way to it.
impl std::fmt::Display for Password {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<redacted>")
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
        self.reveal() == other.reveal()
    }
}

impl Eq for Password {}

impl PoolConfig {
    /// Open a connection with `dial`'s options and this config's password.
    /// The one opener: see the module doc for what it does when the server
    /// refuses the password, and [`crate::tls`] for how it uses TLS.
    pub(crate) async fn open(&self, dial: tokio_postgres::Config) -> Result<Opened, PoolError> {
        // On the heap: a dial happens at the bottom of a request's deepest
        // chain of futures, and a handshake's is large. Held inline it
        // overflowed a worker thread's stack in a debug build.
        Box::pin(self.open_reading(dial, || crate::settings::PASSWORD_READ.checked_duration()))
            .await
    }

    /// [`PoolConfig::open`], waiting at most `within` for the password to be
    /// read again. Asked only after a refusal.
    async fn open_reading(
        &self,
        mut dial: tokio_postgres::Config,
        within: impl Fn() -> Duration,
    ) -> Result<Opened, PoolError> {
        let how = Dialling::of(self)?;
        let Some(password) = &self.password else {
            return how.connect(&dial).await;
        };
        let tried = password.tried();
        dial.password(&*tried.value);
        let refused = match how.connect(&dial).await {
            Ok(open) => return Ok(open),
            Err(e) => e,
        };
        // A failed handshake carries no SQLSTATE, so it is not one of these.
        if !refused.is_auth_failure() {
            return Err(refused);
        }
        let Some(new) = password.after_refusal(&tried, within()).await else {
            return Err(refused);
        };
        dial.password(&*new);
        let open = how.connect(&dial).await?;
        password.worked(&tried, new);
        Ok(open)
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
        faults: Arc<AtomicUsize>,
    }

    impl Server {
        /// Refuse the next connection with 28000, whatever it gives.
        fn refuse_one(&self) {
            self.faults.store(1, Ordering::SeqCst);
        }

        /// `together`: no connection is answered until this many have sent
        /// their password. Only the first that many wait.
        async fn start(takes: &str, together: usize) -> Server {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let port = listener.local_addr().expect("address").port();
            let takes = Arc::new(Mutex::new(takes.to_string()));
            let asked = Arc::new(AtomicUsize::new(0));
            let gate = Arc::new(tokio::sync::Barrier::new(together));
            let faults = Arc::new(AtomicUsize::new(0));
            let (t, a, f) = (takes.clone(), asked.clone(), faults.clone());
            tokio::spawn(async move {
                while let Ok((socket, _)) = listener.accept().await {
                    tokio::spawn(answer(
                        socket,
                        t.clone(),
                        a.clone(),
                        f.clone(),
                        gate.clone(),
                        together,
                    ));
                }
            });
            Server {
                port,
                takes,
                asked,
                faults,
            }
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
                tls: crate::tls::PgTls::mode(crate::tls::SslMode::Disable),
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
        faults: Arc<AtomicUsize>,
        gate: Arc<tokio::sync::Barrier>,
        together: usize,
    ) {
        // The driver asks for TLS first (`prefer`): this server has none.
        if body(&mut socket).await == crate::tls::SSL_REQUEST {
            socket.write_all(b"N").await.expect("no TLS");
            body(&mut socket).await;
        }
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
        let fault = faults.swap(0, Ordering::SeqCst) > 0;
        let good = !fault && given == takes.lock().unwrap().as_bytes();
        let reply: Vec<u8> = if good {
            // AuthenticationOk, ReadyForQuery.
            vec![b'R', 0, 0, 0, 8, 0, 0, 0, 0, b'Z', 0, 0, 0, 5, b'I']
        } else {
            let code = if fault { "28000" } else { "28P01" };
            let fields = format!("SFATAL\0VFATAL\0C{code}\0Mrefused\0\0").into_bytes();
            let mut m = vec![b'E'];
            m.extend((fields.len() as i32 + 4).to_be_bytes());
            m.extend(&fields);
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
        let url = |p: &str| {
            format!(
                "postgres://ordo:{p}@127.0.0.1:{}/ordo?sslmode=disable",
                server.port
            )
        };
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

    /// The file is changed first, and one connection is refused for a reason
    /// of its own. The others go on with the password that works.
    #[tokio::test]
    async fn a_new_password_is_kept_only_once_it_has_worked() {
        let server = Server::start("old", 1).await;
        let file = File::holding("early", "old");
        let cfg = server.config(file.password());
        std::fs::write(&file.0, "new").expect("write");
        server.refuse_one();
        assert!(open(&cfg).await.unwrap_err().is_auth_failure());
        assert_eq!(server.asked(), 2, "the new one was tried");

        open(&cfg).await.expect("the old password still works");
        assert_eq!(server.asked(), 3, "at the first try");

        server.now_takes("new");
        open(&cfg).await.expect("the new password");
        open(&cfg).await.expect("and it is kept");
        assert_eq!(server.asked(), 6);
    }

    /// 28000 is how a server that asks PAM, LDAP or RADIUS refuses one.
    #[tokio::test]
    async fn a_28000_refusal_reads_the_password_again() {
        let server = Server::start("new", 1).await;
        let file = File::holding("28000", "old");
        let cfg = server.config(file.password());
        std::fs::write(&file.0, "new").expect("write");
        server.refuse_one();
        open(&cfg).await.expect("the new password");
        assert_eq!(server.asked(), 2);
    }

    #[tokio::test]
    async fn a_half_written_or_empty_file_is_passed_over() {
        let server = Server::start("new", 1).await;
        let file = File::holding("half", "old");
        let cfg = server.config(file.password());
        for text in ["ne", ""] {
            std::fs::write(&file.0, text).expect("write");
            assert!(open(&cfg).await.unwrap_err().is_auth_failure());
        }
        assert_eq!(server.asked(), 3, "the empty one was not tried");
        std::fs::write(&file.0, "new").expect("write");
        open(&cfg).await.expect("the whole password");
    }

    #[tokio::test]
    async fn a_read_that_hangs_is_given_up_and_not_begun_twice() {
        let server = Server::start("new", 1).await;
        let begun = Arc::new(AtomicUsize::new(0));
        let (release, hang) = std::sync::mpsc::channel::<()>();
        let (counted, hang) = (begun.clone(), Mutex::new(hang));
        let cfg = server.config(Password::kept_in("a test", "old", move || {
            counted.fetch_add(1, Ordering::SeqCst);
            let _ = hang.lock().unwrap().recv();
            Ok("new".to_string())
        }));
        let short = || Duration::from_millis(20);
        for _ in 0..2 {
            let e = cfg
                .open_reading(cfg.pg(), short)
                .await
                .map(|_| ())
                .unwrap_err();
            assert!(e.is_auth_failure(), "{e}");
        }
        // A caller that goes away while it waits leaves that read in place.
        let long = || Duration::from_secs(60);
        let gone = cfg.open_reading(cfg.pg(), long);
        assert!(tokio::time::timeout(Duration::from_millis(200), gone)
            .await
            .is_err());
        assert_eq!(server.asked(), 3, "it was refused, and waited");
        let e = cfg.open_reading(cfg.pg(), short).await.map(|_| ());
        assert!(e.unwrap_err().is_auth_failure());
        assert_eq!(begun.load(Ordering::SeqCst), 1);
        // Every later read answers at once.
        drop(release);
        open(&cfg).await.expect("the mount is back");
    }

    #[tokio::test]
    async fn a_value_says_once_that_it_needs_a_restart() {
        let none = None::<fn() -> Result<String, ordo_env::SecretError>>;
        let p = Password::from_setting("ORDO_PG_PASSWORD", "x", none);
        let Origin::Value { hint: Some(hint) } = &p.0.origin else {
            panic!("a value has a hint");
        };
        assert!(hint.contains("ORDO_PG_PASSWORD_FILE"), "{hint}");
        let within = Duration::from_secs(1);
        assert!(p.after_refusal(&p.tried(), within).await.is_none());
        assert!(!p.first_trouble(), "said at the first refusal");
    }

    #[test]
    fn a_password_is_never_shown() {
        let p = Password::from("hunter2");
        assert_eq!(format!("{p:?} {p}"), "<redacted> <redacted>");
        assert_eq!(&*p.reveal(), "hunter2");
    }
}
