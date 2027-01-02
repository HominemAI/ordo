//! TLS to Postgres: which connections use it, and what they check.
//!
//! [`crate::PoolConfig::open`] dials through here, so every connection
//! follows one rule: the pools', a listener's, the leadership lock's, a
//! tenant database's, the console's and the identity service's. The client
//! configuration comes from [`ordo_egress::tls`], which every other outgoing
//! connection uses, so a server with a post-quantum group gets it.
//!
//! # Which mode
//!
//! [`SslMode`] has libpq's names and meanings. A connection string's own
//! `sslmode` and `sslrootcert` win. A connection that names none takes the
//! deployment's, [`SSLMODE_ENV`] and [`SSLROOTCERT_ENV`]. Unset, the mode is
//! `prefer`. A Unix socket never uses TLS, whatever the mode, as in libpq.
//!
//! # `prefer` never refuses what plain text would reach
//!
//! When the server has no TLS, the connection goes on without it. When the
//! handshake fails, or the server lets this role in only without TLS (a
//! `hostnossl` line), the connection is tried once more without it. So
//! `prefer` gives no protection from someone who can change the traffic.
//!
//! The first unencrypted connection to a server on another machine is logged,
//! with the setting that would require TLS. [`crate::PoolConfig::encrypted`]
//! says how the last one went.

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use ordo_egress::tls as client_tls;
use ordo_env::BadSetting;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::verify_server_cert_signed_by_trust_anchor;
use rustls::crypto::WebPkiSupportedAlgorithms;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::server::ParsedCertificate;
use rustls::{DigitallySignedStruct, RootCertStore, SignatureScheme};
use tokio_postgres::tls::{MakeTlsConnect, TlsConnect};
use tokio_postgres::{Client, Connection, Socket};
use tokio_postgres_rustls::MakeRustlsConnect;

use crate::{driver_error, PoolConfig, PoolError};

/// The deployment's mode, for every connection that names none.
pub const SSLMODE_ENV: &str = "ORDO_PG_SSLMODE";
/// The deployment's root certificates: a PEM file, or `system`.
pub const SSLROOTCERT_ENV: &str = "ORDO_PG_SSLROOTCERT";

/// How a connection uses TLS. The names and meanings are libpq's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum SslMode {
    /// Never.
    Disable,
    /// When the server has it. Nothing is checked.
    #[default]
    Prefer,
    /// Always. The certificate is checked only when a root file is given, as
    /// `verify-ca` does.
    Require,
    /// Always, and a trusted root must have issued the certificate.
    VerifyCa,
    /// `verify-ca`, and the certificate must name the host.
    VerifyFull,
}

impl SslMode {
    pub const ALL: [SslMode; 5] = [
        SslMode::Disable,
        SslMode::Prefer,
        SslMode::Require,
        SslMode::VerifyCa,
        SslMode::VerifyFull,
    ];

    pub fn word(self) -> &'static str {
        match self {
            SslMode::Disable => "disable",
            SslMode::Prefer => "prefer",
            SslMode::Require => "require",
            SslMode::VerifyCa => "verify-ca",
            SslMode::VerifyFull => "verify-full",
        }
    }

    /// The refusal lists the words, for the caller to print after the name
    /// of the setting it read.
    pub fn parse(word: &str) -> Result<SslMode, String> {
        let w = word.trim();
        SslMode::ALL
            .into_iter()
            .find(|m| m.word() == w)
            .ok_or_else(|| {
                format!(
                    "`{w}` is not one of {}",
                    SslMode::ALL.map(SslMode::word).join(", ")
                )
            })
    }
}

/// Which certificate authorities are trusted.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RootCert {
    /// `system`: the public root program this build carries.
    System,
    /// A PEM file of one or more CA certificates, and no others.
    File(PathBuf),
}

impl RootCert {
    pub fn parse(text: &str) -> RootCert {
        match text.trim() {
            "system" => RootCert::System,
            path => RootCert::File(path.into()),
        }
    }
}

/// What one connection says about TLS. `None` takes the deployment's value,
/// so the default is "as the deployment is set".
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PgTls {
    pub mode: Option<SslMode>,
    pub root: Option<RootCert>,
}

impl PgTls {
    /// A mode of this connection's own.
    pub fn mode(mode: SslMode) -> PgTls {
        PgTls {
            mode: Some(mode),
            root: None,
        }
    }

    /// The deployment's values, from any lookup.
    pub fn from_vars(get: &dyn Fn(&str) -> Option<String>) -> Result<PgTls, BadSetting> {
        let text = |k| get(k).filter(|v| !v.trim().is_empty());
        let mode = text(SSLMODE_ENV)
            .map(|v| SslMode::parse(&v))
            .transpose()
            .map_err(|e| BadSetting {
                name: SSLMODE_ENV,
                detail: format!(
                    "{e}; unset it for the default, {}",
                    SslMode::default().word()
                ),
            })?;
        let root = text(SSLROOTCERT_ENV).map(|v| RootCert::parse(&v));
        Ok(PgTls { mode, root })
    }

    /// This connection's own values over `below`'s.
    fn over(&self, below: &PgTls) -> PgTls {
        PgTls {
            mode: self.mode.or(below.mode),
            root: self.root.clone().or_else(|| below.root.clone()),
        }
    }
}

/// Refuse settings no connection could be made with: an unknown mode, a root
/// file that cannot be read or holds no certificate. For a boot, before it
/// dials.
pub fn check(get: &dyn Fn(&str) -> Option<String>) -> Result<(), BadSetting> {
    let given = PgTls::from_vars(get)?;
    if let Some(root @ RootCert::File(_)) = &given.root {
        load(root).map_err(|detail| BadSetting {
            name: SSLROOTCERT_ENV,
            detail,
        })?;
    }
    Checks::of(&given).map_err(|detail| BadSetting {
        name: SSLROOTCERT_ENV,
        detail,
    })?;
    Ok(())
}

/// The deployment's values, read once.
fn deployment() -> Result<&'static PgTls, PoolError> {
    static READ: OnceLock<Result<PgTls, BadSetting>> = OnceLock::new();
    READ.get_or_init(|| PgTls::from_vars(&ordo_env::text))
        .as_ref()
        .map_err(|e| PoolError::db(e.to_string()))
}

/// What is asked of the server's certificate.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Checks {
    Nothing,
    Issuer(RootCert),
    IssuerAndName(RootCert),
}

impl Checks {
    fn of(tls: &PgTls) -> Result<Checks, String> {
        let mode = tls.mode.unwrap_or_default();
        if tls.root == Some(RootCert::System)
            && !matches!(mode, SslMode::Disable | SslMode::VerifyFull)
        {
            // libpq's rule: anyone can get a certificate from a public
            // authority, so trusting one without the name checks nothing.
            return Err(format!(
                "`system` needs the mode verify-full, and the mode is {}: set \
                 {SSLMODE_ENV}=verify-full, or name the PEM file of your database's own \
                 certificate authority",
                mode.word()
            ));
        }
        let root = || tls.root.clone().unwrap_or(RootCert::System);
        Ok(match mode {
            SslMode::Disable | SslMode::Prefer => Checks::Nothing,
            SslMode::Require => match &tls.root {
                Some(file) => Checks::Issuer(file.clone()),
                None => Checks::Nothing,
            },
            SslMode::VerifyCa => Checks::Issuer(root()),
            SslMode::VerifyFull => Checks::IssuerAndName(root()),
        })
    }
}

fn load(root: &RootCert) -> Result<RootCertStore, String> {
    match root {
        RootCert::System => Ok(client_tls::web_pki_roots()),
        RootCert::File(path) => {
            let pem = std::fs::read(path)
                .map_err(|e| format!("the file `{}` cannot be read: {e}", path.display()))?;
            let mut store = RootCertStore::empty();
            client_tls::add_pem(&mut store, &pem)
                .map_err(|e| format!("the file `{}`: {e}", path.display()))?;
            Ok(store)
        }
    }
}

/// The driver's TLS connector for `checks`. Built once for each and shared; a
/// root file is read when it is first needed, and a changed one waits for a
/// restart.
fn connector(checks: &Checks) -> Result<MakeRustlsConnect, String> {
    type Key = (Checks, client_tls::KeyExchange);
    static BUILT: LazyLock<Mutex<HashMap<Key, MakeRustlsConnect>>> = LazyLock::new(Mutex::default);
    let key = (checks.clone(), client_tls::installed());
    if let Some(c) = lock(&BUILT).get(&key) {
        return Ok(c.clone());
    }
    let builder = client_tls::client_builder();
    let lenient = |roots| {
        let signatures = client_tls::client_builder()
            .crypto_provider()
            .signature_verification_algorithms;
        Arc::new(WithoutName { roots, signatures })
    };
    let config = match checks {
        Checks::Nothing => builder
            .dangerous()
            .with_custom_certificate_verifier(lenient(None)),
        Checks::Issuer(root) => builder
            .dangerous()
            .with_custom_certificate_verifier(lenient(Some(load(root)?))),
        Checks::IssuerAndName(root) => builder.with_root_certificates(load(root)?),
    }
    .with_no_client_auth();
    let made = MakeRustlsConnect::new(config);
    lock(&BUILT).insert(key, made.clone());
    Ok(made)
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The modes below `verify-full`, which rustls has no setting for: no check
/// of the name, and none of the issuer without `roots`. The server still
/// proves it holds the key of the certificate it sent.
#[derive(Debug)]
struct WithoutName {
    roots: Option<RootCertStore>,
    signatures: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for WithoutName {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if let Some(roots) = &self.roots {
            verify_server_cert_signed_by_trust_anchor(
                &ParsedCertificate::try_from(end_entity)?,
                roots,
                intermediates,
                now,
                self.signatures.all,
            )?;
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.signatures)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.signatures)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.signatures.supported_schemes()
    }
}

/// An open connection, and the task that drives it.
pub(crate) type Opened = (
    Client,
    Connection<Socket, <Connector as MakeTlsConnect<Socket>>::Stream>,
);

/// How far a connection's handshake came. The driver's errors do not say.
#[derive(Clone, Default)]
struct Seen(Arc<AtomicU8>);

const STARTED: u8 = 1;
const FINISHED: u8 = 2;

impl Seen {
    fn set(&self, to: u8) {
        self.0.store(to, Ordering::Release);
    }
    fn failed(&self) -> bool {
        self.0.load(Ordering::Acquire) == STARTED
    }
    fn finished(&self) -> bool {
        self.0.load(Ordering::Acquire) == FINISHED
    }
}

/// [`MakeRustlsConnect`], noting in `seen` how the handshake went, and giving
/// it at most `within`: a device on the way that drops the handshake must not
/// hold a connection for ever.
#[derive(Clone)]
pub(crate) struct Connector {
    inner: MakeRustlsConnect,
    seen: Seen,
    within: Duration,
}

impl MakeTlsConnect<Socket> for Connector {
    type Stream = <MakeRustlsConnect as MakeTlsConnect<Socket>>::Stream;
    type TlsConnect = Handshake;
    type Error = std::convert::Infallible;

    fn make_tls_connect(&mut self, host: &str) -> Result<Handshake, Self::Error> {
        let inner =
            <MakeRustlsConnect as MakeTlsConnect<Socket>>::make_tls_connect(&mut self.inner, host)?;
        Ok(Handshake {
            inner,
            seen: self.seen.clone(),
            within: self.within,
        })
    }
}

pub(crate) struct Handshake {
    inner: <MakeRustlsConnect as MakeTlsConnect<Socket>>::TlsConnect,
    seen: Seen,
    within: Duration,
}

impl TlsConnect<Socket> for Handshake {
    type Stream = <MakeRustlsConnect as MakeTlsConnect<Socket>>::Stream;
    type Error = io::Error;
    type Future = Pin<Box<dyn Future<Output = io::Result<Self::Stream>> + Send>>;

    fn connect(self, socket: Socket) -> Self::Future {
        self.seen.set(STARTED);
        let handshake = self.inner.connect(socket);
        Box::pin(async move {
            let stream = tokio::time::timeout(self.within, handshake)
                .await
                .map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!("no answer within {} ms", self.within.as_millis()),
                    )
                })??;
            self.seen.set(FINISHED);
            Ok(stream)
        })
    }
}

/// How one connection is dialled: its own values over the deployment's.
pub(crate) struct Dialling {
    mode: SslMode,
    inner: MakeRustlsConnect,
    within: Duration,
    /// `host:port`, for the log and for what was seen.
    server: String,
    /// On this machine: a socket, or a loopback address.
    local: bool,
}

impl Dialling {
    pub(crate) fn of(cfg: &PoolConfig) -> Result<Dialling, PoolError> {
        let mut tls = cfg.tls.over(deployment()?);
        if on_a_socket(&cfg.host) {
            tls.mode = Some(SslMode::Disable);
        }
        let refuse = |e| PoolError::db(format!("TLS to the database at {}: {e}", server(cfg)));
        let checks = Checks::of(&tls).map_err(refuse)?;
        Ok(Dialling {
            mode: tls.mode.unwrap_or_default(),
            inner: connector(&checks).map_err(refuse)?,
            within: cfg.acquire_timeout,
            server: server(cfg),
            local: on_a_socket(&cfg.host) || crate::dburl::loopback(&cfg.host),
        })
    }

    /// For a cancel, which goes the way its connection went: the driver
    /// keeps that connection's own mode.
    pub(crate) fn connector(&self) -> Connector {
        self.noting(&Seen::default())
    }

    fn noting(&self, seen: &Seen) -> Connector {
        Connector {
            inner: self.inner.clone(),
            seen: seen.clone(),
            within: self.within,
        }
    }

    /// Open one connection with `dial`'s options. Under `prefer`, once more
    /// without TLS when that may be what stood in the way.
    pub(crate) async fn connect(&self, dial: &tokio_postgres::Config) -> Result<Opened, PoolError> {
        use tokio_postgres::config::SslMode as Driver;
        let mut dial = dial.clone();
        dial.ssl_mode(match self.mode {
            SslMode::Disable => Driver::Disable,
            SslMode::Prefer => Driver::Prefer,
            _ => Driver::Require,
        });
        let seen = Seen::default();
        let first = match Box::pin(dial.connect(self.noting(&seen))).await {
            Ok(open) => {
                self.note(seen.finished(), "the server offers no TLS");
                return Ok(open);
            }
            Err(e) => e,
        };
        if self.mode != SslMode::Prefer || !plain_may_work(&first, &seen) {
            return Err(self.explained(first, &seen));
        }
        dial.ssl_mode(Driver::Disable);
        match Box::pin(dial.connect(self.noting(&Seen::default()))).await {
            Ok(open) => {
                self.note(false, &format!("TLS did not work: {}", driver_error(first)));
                Ok(open)
            }
            // With TLS the server had already answered, and that answer is
            // the better one.
            Err(_) if seen.finished() => Err(driver_error(first)),
            Err(second) => Err(driver_error(second)),
        }
    }

    /// A failed handshake is the one error here that a setting explains.
    fn explained(&self, e: tokio_postgres::Error, seen: &Seen) -> PoolError {
        let none = e.as_db_error().is_none()
            && std::error::Error::source(&e)
                .is_some_and(|s| s.to_string() == "server does not support TLS");
        if !none && !seen.failed() {
            return driver_error(e);
        }
        let said = if none {
            "the server offers no TLS".to_string()
        } else {
            crate::described(&e)
        };
        let text = format!(
            "TLS to the database at {} failed: {said}. The mode is {} ({SSLMODE_ENV}, or sslmode \
             in the connection string), and the trusted certificates are {SSLROOTCERT_ENV}'s, or \
             sslrootcert's",
            self.server,
            self.mode.word()
        );
        PoolError::from_driver(e, text)
    }

    /// Keep how this connection went, and log the first unencrypted one to
    /// this server.
    fn note(&self, encrypted: bool, why: &str) {
        let before = lock(&LAST).insert(self.server.clone(), encrypted);
        if encrypted || self.local || before == Some(false) {
            return;
        }
        let why = match self.mode {
            SslMode::Disable => "the mode is disable",
            _ => why,
        };
        eprintln!(
            "database: the connection to {} is not encrypted ({why}). To require it, set \
             {SSLMODE_ENV}=verify-full, and {SSLROOTCERT_ENV} to the PEM file of the \
             certificate authority the server uses",
            self.server
        );
    }
}

/// Whether the last connection to each server was encrypted.
static LAST: LazyLock<Mutex<HashMap<String, bool>>> = LazyLock::new(Mutex::default);

impl PoolConfig {
    /// Whether the last connection opened to this server was encrypted.
    /// `None` before the first. Always false on a Unix socket, which does not
    /// leave the machine.
    pub fn encrypted(&self) -> Option<bool> {
        lock(&LAST).get(&server(self)).copied()
    }

    /// The mode this config's connections are dialled with.
    pub fn sslmode(&self) -> Result<SslMode, PoolError> {
        Dialling::of(self).map(|d| d.mode)
    }
}

fn server(cfg: &PoolConfig) -> String {
    format!("{}:{}", cfg.host, cfg.port)
}

fn on_a_socket(host: &str) -> bool {
    Path::new(host).is_absolute()
}

/// Whether the same connection without TLS could get further: the handshake
/// failed; the server dropped the connection at the question; or it refused
/// the role over TLS with 28000, which is what no matching `pg_hba.conf` line
/// answers. 28P01 is a wrong password, and no TLS would not make it right.
fn plain_may_work(e: &tokio_postgres::Error, seen: &Seen) -> bool {
    if seen.finished() {
        return e.code().is_some_and(|c| c.code() == "28000");
    }
    seen.failed() || dropped(e)
}

fn dropped(e: &tokio_postgres::Error) -> bool {
    use io::ErrorKind::{BrokenPipe, ConnectionReset, UnexpectedEof};
    std::error::Error::source(e)
        .and_then(|s| s.downcast_ref::<io::Error>())
        .is_some_and(|e| matches!(e.kind(), BrokenPipe | ConnectionReset | UnexpectedEof))
}

/// What follows the length of the driver's first question: "is there TLS?"
#[cfg(test)]
pub(crate) const SSL_REQUEST: [u8; 4] = 80_877_103_i32.to_be_bytes();

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Password;
    use rustls::NamedGroup;
    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
    use tokio::net::TcpListener;

    const LEAF: &[u8] = include_bytes!("../../ordo-egress/tests/fixture/leaf.der");
    const LEAF_KEY: &[u8] = include_bytes!("../../ordo-egress/tests/fixture/leaf-key.der");
    /// The one name the certificate has.
    const NAME: &str = "egress.test.invalid";

    fn ca() -> RootCert {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        RootCert::File(dir.join("../ordo-egress/tests/fixture/ca.pem"))
    }

    /// What the server answers to "is there TLS?".
    #[derive(Clone, Copy, PartialEq)]
    enum Offers {
        No,
        Yes,
        /// It says yes and then closes.
        Broken,
    }

    /// One login the server saw.
    #[derive(Debug, PartialEq)]
    struct Login {
        /// The key exchange of its TLS, or `None` without TLS.
        group: Option<NamedGroup>,
        password: String,
    }

    /// Enough of Postgres to offer TLS, ask for a password and answer it.
    struct Server {
        port: u16,
        logins: Arc<Mutex<Vec<Login>>>,
    }

    impl Server {
        /// `takes` is the password it accepts. `only_plain` refuses a login
        /// over TLS with 28000, as a `hostnossl` line does.
        async fn start(offers: Offers, takes: &'static str, only_plain: bool) -> Server {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let port = listener.local_addr().expect("address").port();
            let logins = Arc::new(Mutex::new(Vec::new()));
            let seen = logins.clone();
            let acceptor = client_tls::acceptor_for_tests(LEAF, LEAF_KEY);
            tokio::spawn(async move {
                while let Ok((mut socket, _)) = listener.accept().await {
                    let (seen, acceptor) = (seen.clone(), acceptor.clone());
                    tokio::spawn(async move {
                        let mut first = body(&mut socket).await?;
                        if first == SSL_REQUEST {
                            let yes = offers != Offers::No;
                            socket.write_all(if yes { b"S" } else { b"N" }).await?;
                            match offers {
                                Offers::Broken => return Ok(()),
                                Offers::Yes => {
                                    let tls = acceptor.accept(socket).await?;
                                    let group = tls.get_ref().1.negotiated_key_exchange_group();
                                    let group = Some(group.expect("a group").name());
                                    return login(tls, None, group, &seen, !only_plain, takes)
                                        .await;
                                }
                                Offers::No => first = body(&mut socket).await?,
                            }
                        }
                        login(socket, Some(first), None, &seen, true, takes).await
                    });
                }
            });
            Server { port, logins }
        }

        fn config(&self, tls: PgTls) -> PoolConfig {
            PoolConfig {
                host: "127.0.0.1".into(),
                port: self.port,
                user: "ordo".into(),
                db: "ordo".into(),
                password: Some("right".into()),
                size: 1,
                acquire_timeout: Duration::from_secs(5),
                schema: crate::DEFAULT_SCHEMA.into(),
                tls,
            }
        }

        fn logins(&self) -> Vec<Login> {
            std::mem::take(&mut *lock(&self.logins))
        }
    }

    async fn body<S: AsyncRead + Unpin>(s: &mut S) -> io::Result<Vec<u8>> {
        let len = s.read_i32().await? as usize;
        let mut body = vec![0; len - 4];
        s.read_exact(&mut body).await?;
        Ok(body)
    }

    async fn login<S: AsyncRead + AsyncWrite + Unpin>(
        mut s: S,
        startup: Option<Vec<u8>>,
        group: Option<NamedGroup>,
        seen: &Mutex<Vec<Login>>,
        lets_in: bool,
        takes: &str,
    ) -> io::Result<()> {
        if startup.is_none() {
            body(&mut s).await?;
        }
        let mut refusal = Some("28000");
        if lets_in {
            // AuthenticationCleartextPassword.
            s.write_all(&[b'R', 0, 0, 0, 8, 0, 0, 0, 3]).await?;
            s.read_u8().await?;
            let mut given = body(&mut s).await?;
            given.pop();
            let password = String::from_utf8(given).expect("text");
            refusal = (password != takes).then_some("28P01");
            lock(seen).push(Login { group, password });
        }
        match refusal {
            Some(code) => {
                let fields = format!("SFATAL\0VFATAL\0C{code}\0Mrefused\0\0").into_bytes();
                s.write_u8(b'E').await?;
                s.write_i32(fields.len() as i32 + 4).await?;
                s.write_all(&fields).await?;
            }
            // AuthenticationOk, ReadyForQuery.
            None => {
                let ok = [b'R', 0, 0, 0, 8, 0, 0, 0, 0, b'Z', 0, 0, 0, 5, b'I'];
                s.write_all(&ok).await?;
            }
        }
        s.flush().await?;
        // Keep the connection until the client closes it.
        let _ = s.read_to_end(&mut Vec::new()).await;
        Ok(())
    }

    async fn open(cfg: &PoolConfig) -> Result<(), PoolError> {
        cfg.open(cfg.pg()).await.map(|_| ())
    }

    fn plain(password: &str) -> Vec<Login> {
        vec![Login {
            group: None,
            password: password.into(),
        }]
    }

    #[test]
    fn a_connections_own_values_win_and_the_rest_are_the_deployments() {
        let env = |pairs: &'static [(&str, &str)]| {
            move |k: &str| {
                let found = pairs.iter().find(|(n, _)| *n == k);
                found.map(|(_, v)| v.to_string())
            }
        };
        let unset = PgTls::from_vars(&env(&[])).unwrap();
        assert_eq!(unset, PgTls::default());
        assert_eq!(Checks::of(&unset), Ok(Checks::Nothing));
        assert_eq!(SslMode::default(), SslMode::Prefer);

        let deployment = PgTls::from_vars(&env(&[
            (SSLMODE_ENV, " verify-full "),
            (SSLROOTCERT_ENV, "/etc/ca.pem"),
        ]))
        .unwrap();
        let file = RootCert::File("/etc/ca.pem".into());
        assert_eq!(PgTls::default().over(&deployment), deployment);
        let own = PgTls::mode(SslMode::Disable).over(&deployment);
        assert_eq!(own.mode, Some(SslMode::Disable));
        assert_eq!(own.root, Some(file.clone()));

        // `require` with a root file checks the issuer, as in libpq.
        let require = PgTls::mode(SslMode::Require);
        assert_eq!(Checks::of(&require), Ok(Checks::Nothing));
        assert_eq!(
            Checks::of(&require.over(&deployment)),
            Ok(Checks::Issuer(file))
        );

        let bad = PgTls::from_vars(&env(&[(SSLMODE_ENV, "on")])).unwrap_err();
        assert_eq!(bad.name, SSLMODE_ENV);
        assert!(bad.detail.contains("disable, prefer, require"), "{bad}");
    }

    #[test]
    fn a_boot_refuses_a_root_file_it_cannot_use_and_system_without_the_name() {
        let with = |mode: &'static str, root: &'static str| {
            check(&move |k: &str| match k {
                SSLMODE_ENV => Some(mode.to_string()),
                _ => Some(root.to_string()),
            })
        };
        let e = with("verify-full", "/no/such.pem").unwrap_err();
        assert_eq!(e.name, SSLROOTCERT_ENV);
        assert!(e.detail.contains("/no/such.pem"), "{e}");
        let e = with("require", "system").unwrap_err();
        assert!(e.detail.contains("ORDO_PG_SSLMODE=verify-full"), "{e}");
        assert_eq!(with("verify-full", "system"), Ok(()));
    }

    #[tokio::test]
    async fn prefer_uses_tls_when_the_server_has_it_and_gets_the_hybrid() {
        let s = Server::start(Offers::Yes, "right", false).await;
        let cfg = s.config(PgTls::default());
        assert_eq!(cfg.encrypted(), None);
        open(&cfg).await.expect("opens");
        assert_eq!(cfg.encrypted(), Some(true));
        let group = Some(NamedGroup::X25519MLKEM768);
        assert_eq!(s.logins()[0].group, group);
    }

    #[tokio::test]
    async fn prefer_goes_on_without_tls_when_tls_is_what_stands_in_the_way() {
        for (offers, only_plain) in [
            (Offers::No, false),
            (Offers::Broken, false),
            (Offers::Yes, true),
        ] {
            let s = Server::start(offers, "right", only_plain).await;
            let cfg = s.config(PgTls::default());
            open(&cfg).await.expect("opens");
            assert_eq!(s.logins(), plain("right"));
            assert_eq!(cfg.encrypted(), Some(false));
        }
    }

    #[tokio::test]
    async fn disable_never_asks_for_tls() {
        let s = Server::start(Offers::Yes, "right", false).await;
        open(&s.config(PgTls::mode(SslMode::Disable)))
            .await
            .unwrap();
        assert_eq!(s.logins(), plain("right"));
    }

    #[tokio::test]
    async fn require_sends_no_password_without_tls_and_names_the_setting() {
        for offers in [Offers::No, Offers::Broken] {
            let s = Server::start(offers, "right", false).await;
            let e = open(&s.config(PgTls::mode(SslMode::Require)))
                .await
                .unwrap_err()
                .to_string();
            assert!(e.contains("The mode is require (ORDO_PG_SSLMODE"), "{e}");
            assert_eq!(s.logins(), []);
        }
    }

    /// The test server's certificate names one host, and the connections here
    /// go to 127.0.0.1.
    #[tokio::test]
    async fn each_mode_checks_what_libpqs_does() {
        let s = Server::start(Offers::Yes, "right", false).await;
        let with = |mode, root| PgTls {
            mode: Some(mode),
            root,
        };
        for (tls, refused_for) in [
            (with(SslMode::Require, None), None),
            (with(SslMode::Require, Some(ca())), None),
            (with(SslMode::VerifyCa, Some(ca())), None),
            (with(SslMode::VerifyCa, None), Some("UnknownIssuer")),
            (
                with(SslMode::VerifyFull, Some(RootCert::System)),
                Some("UnknownIssuer"),
            ),
            (with(SslMode::VerifyFull, Some(ca())), Some("not valid for")),
        ] {
            let got = open(&s.config(tls.clone())).await;
            match refused_for {
                None => {
                    got.unwrap_or_else(|e| panic!("{tls:?}: {e}"));
                    assert!(s.logins()[0].group.is_some());
                }
                Some(why) => {
                    let e = got.expect_err("refused").to_string();
                    assert!(e.contains(why), "{tls:?}: {e}");
                    assert_eq!(s.logins(), [], "{tls:?}");
                }
            }
        }
        // The name the certificate has, at the same address.
        let mut cfg = s.config(with(SslMode::VerifyFull, Some(ca())));
        cfg.host = NAME.into();
        let mut dial = cfg.pg();
        dial.hostaddr("127.0.0.1".parse().unwrap());
        let _open = cfg.open(dial).await.expect("the name is the certificate's");
    }

    #[tokio::test]
    async fn a_refused_password_is_read_again_over_tls_and_a_failed_handshake_reads_nothing() {
        use std::sync::atomic::AtomicUsize;
        let reads = Arc::new(AtomicUsize::new(0));
        let counted = reads.clone();
        let kept = Password::kept_in("a test", "old", move || {
            counted.fetch_add(1, Ordering::SeqCst);
            Ok("right".to_string())
        });
        let s = Server::start(Offers::Yes, "right", false).await;
        let mut cfg = s.config(PgTls::mode(SslMode::VerifyCa));
        cfg.password = Some(kept);
        open(&cfg).await.expect_err("no trusted root");
        assert_eq!(reads.load(Ordering::SeqCst), 0);

        cfg.tls.root = Some(ca());
        open(&cfg).await.expect("opens with the new password");
        assert_eq!(reads.load(Ordering::SeqCst), 1);
        let logins = s.logins();
        let sent: Vec<&str> = logins.iter().map(|l| l.password.as_str()).collect();
        assert_eq!(sent, ["old", "right"]);
        assert!(logins.iter().all(|l| l.group.is_some()));
    }
}
