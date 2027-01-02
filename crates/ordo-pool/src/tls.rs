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
//! `require`: a server without TLS is refused until the deployment owner says
//! otherwise (owner, 2027-01-02). A Unix socket never uses TLS, whatever the
//! mode, as in libpq.
//!
//! # The refusal says whether plain text would work
//!
//! When a server answers that it has no TLS, the mode is `require` and no
//! certificate is checked, it is asked once more, without TLS, whether it
//! would take this login ([`would_take_plain`]). That sends no password and
//! runs no statement.
//!
//! Only then. A failed handshake or a certificate that does not verify can be
//! someone between Ordo and the server. Nothing is sent in plain text to
//! them, and the refusal says what to check, not how to go without. The same
//! holds wherever a certificate is checked: under `verify-ca` and
//! `verify-full`, and under `require` with a root certificate. That
//! deployment owner asked to know who the server is.
//!
//! # `prefer`, set on purpose, goes on without TLS
//!
//! When the server has no TLS, the connection goes on without it. When the
//! handshake fails, or the server refuses the login over TLS, the connection
//! is tried once more without it: `pg_hba.conf` can have one line for TLS
//! (`hostssl`) and another for none (`hostnossl`), with different methods and
//! passwords. libpq does the same. So `prefer` gives no protection from
//! someone who can change the traffic. No other mode ever goes on without.
//!
//! The first unencrypted connection to a server on another machine is logged,
//! with the setting that would require TLS. [`crate::PoolConfig::encrypted`]
//! says how the last one went, and [`not_encrypted`] lists every server
//! reached without.
//!
//! # A refusal names the setting
//!
//! [`Refused`] is the cause of every error here. It says which mode was in
//! force and where that mode was set ([`SetBy`]), so its words name the
//! setting to change.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::io;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use ordo_egress::tls as client_tls;
use ordo_env::BadSetting;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::verify_server_cert_signed_by_trust_anchor;
use rustls::crypto::WebPkiSupportedAlgorithms;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::server::ParsedCertificate;
use rustls::{DigitallySignedStruct, RootCertStore, SignatureScheme};
use tokio_postgres::config::ChannelBinding;
use tokio_postgres::tls::{MakeTlsConnect, TlsConnect};
use tokio_postgres::{Client, Connection, Socket};
use tokio_postgres_rustls::MakeRustlsConnect;

use crate::{driver_error, DbDetail, PoolConfig, PoolError};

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
    Prefer,
    /// Always. The certificate is checked only when a root file is given, as
    /// `verify-ca` does.
    #[default]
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
    /// A connection string's `channel_binding`. `None` is the driver's
    /// `prefer`. The deployment has no setting for it.
    pub channel_binding: Option<ChannelBinding>,
    /// The setting the connection string was read from, for a refusal to
    /// name ([`crate::dburl::follow_password`]).
    pub set_in: Option<&'static str>,
}

impl PgTls {
    /// A mode of this connection's own.
    pub fn mode(mode: SslMode) -> PgTls {
        PgTls {
            mode: Some(mode),
            ..PgTls::default()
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
        Ok(PgTls {
            mode,
            root,
            ..PgTls::default()
        })
    }

    /// This connection's own values over the deployment's.
    fn over(&self, deployment: &PgTls) -> InForce {
        let own = SetBy::ConnectionString(self.set_in);
        InForce {
            mode: self.mode.or(deployment.mode).unwrap_or_default(),
            mode_by: match (self.mode, deployment.mode) {
                (Some(_), _) => own,
                (None, Some(_)) => SetBy::Deployment,
                (None, None) => SetBy::Default,
            },
            root: self.root.clone().or_else(|| deployment.root.clone()),
            root_by: match self.root {
                Some(_) => own,
                None => SetBy::Deployment,
            },
            channel_binding: self.channel_binding,
            set_in: self.set_in,
        }
    }
}

/// Where a value in force was set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetBy {
    /// Nowhere: the default.
    Default,
    /// The deployment's setting, [`SSLMODE_ENV`] or [`SSLROOTCERT_ENV`].
    Deployment,
    /// The connection string, read from this setting when it is known.
    ConnectionString(Option<&'static str>),
}

impl SetBy {
    /// Where `key` of a connection string, or the deployment's `env`, was set.
    fn place(self, key: &str, env: &str) -> String {
        match self {
            SetBy::Default => format!("{env} is unset"),
            SetBy::Deployment => env.to_string(),
            SetBy::ConnectionString(Some(name)) => format!("{key} in {name}"),
            SetBy::ConnectionString(None) => format!("{key} in the connection string"),
        }
    }

    /// How to set the mode where it was set before.
    fn with_mode(self, mode: SslMode) -> String {
        let mode = mode.word();
        match self {
            SetBy::Default | SetBy::Deployment => format!("{SSLMODE_ENV}={mode}"),
            SetBy::ConnectionString(name) => {
                format!(
                    "sslmode={mode} in {}",
                    name.unwrap_or("the connection string")
                )
            }
        }
    }
}

/// What one connection is dialled with.
#[derive(Debug, Clone, PartialEq, Eq)]
struct InForce {
    mode: SslMode,
    mode_by: SetBy,
    root: Option<RootCert>,
    root_by: SetBy,
    channel_binding: Option<ChannelBinding>,
    /// The setting that names the host, when a connection string does.
    set_in: Option<&'static str>,
}

/// Why a connection to Postgres was not made as its TLS settings ask. The
/// cause of the [`PoolError`] that holds it ([`PoolError::tls_refused`]).
#[derive(Debug)]
pub struct Refused {
    /// `host:port`. `None` for a deployment's settings, before any server.
    pub server: Option<String>,
    pub mode: SslMode,
    pub mode_by: SetBy,
    pub why: Why,
    /// Whether the server would take the connection without TLS, when it has
    /// none and was asked.
    pub plain: Option<Plain>,
    root_by: Option<SetBy>,
    set_in: Option<&'static str>,
    source: Option<tokio_postgres::Error>,
}

/// A server's answer to a login without TLS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Plain {
    /// It asked for a password, or for nothing.
    Accepted,
    /// It refused, or nothing came back. In these words.
    Refused(String),
    /// Not asked: [`MOST_ASKED`] others were within [`ASK_AGAIN`].
    NotAsked,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Why {
    /// The mode requires TLS, and the server has none.
    NoTlsOffered,
    /// The handshake failed before a certificate was judged, as these words
    /// say.
    Handshake(String),
    /// The server's certificate did not verify.
    Certificate(String),
    /// The certificate verified, and names another host.
    HostName(String),
    /// `system` trusts anyone a public authority gave a certificate, so it
    /// says nothing without the name. libpq's rule.
    SystemWithoutTheName,
    /// `verify-ca` with no root certificate named. The public authorities
    /// would be `system` without the name, so they are not the default here.
    NoRootNamed,
    /// The root file cannot be used.
    RootFile(String),
    /// `channel_binding=require`, and the server did not use it.
    NoChannelBinding,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(server) = &self.server {
            write!(f, "TLS to the database at {server}: ")?;
        }
        let mode = format!(
            "the mode is {} ({})",
            self.mode.word(),
            self.mode_by.place("sslmode", SSLMODE_ENV)
        );
        let set = |mode| self.mode_by.with_mode(mode);
        let root = self
            .root_by
            .unwrap_or(SetBy::Deployment)
            .place("sslrootcert", SSLROOTCERT_ENV);
        match &self.why {
            Why::NoTlsOffered => {
                write!(
                    f,
                    "the server offers no TLS, and {mode}. Turn TLS on at the server. Someone \
                     between Ordo and the server can also cause this answer"
                )?;
                if self.mode < SslMode::VerifyFull {
                    write!(
                        f,
                        ". To be sure who the server is, set {}, and {} to the PEM file of the \
                         certificate authority it uses",
                        set(SslMode::VerifyFull),
                        match self.mode_by {
                            SetBy::ConnectionString(_) => "sslrootcert beside it",
                            _ => SSLROOTCERT_ENV,
                        }
                    )?;
                }
                Ok(())
            }
            Why::Handshake(said) => write!(
                f,
                "the handshake failed: {said}. {}. Nothing was sent without TLS. Check the \
                 server's TLS settings, and what is between Ordo and the server",
                capital(&mode)
            ),
            Why::Certificate(said) => {
                write!(
                    f,
                    "the server's certificate did not verify: {said}. {}. Nothing was sent \
                     without TLS. Check the certificate, and that ",
                    capital(&mode)
                )?;
                match self.root_by {
                    Some(_) => write!(f, "{root} holds the certificate authority that issued it"),
                    None => write!(
                        f,
                        "a public authority issued it: {SSLROOTCERT_ENV} is unset. For an \
                         authority of your own, set it to that authority's PEM file"
                    ),
                }
            }
            Why::HostName(said) => write!(
                f,
                "the server's certificate names another host: {said}. {}. Nothing was sent \
                 without TLS. Check the certificate, and the host in {}",
                capital(&mode),
                self.set_in
                    .unwrap_or("ORDO_PG_HOST or the tenant's own address")
            ),
            Why::SystemWithoutTheName => write!(
                f,
                "`system` ({root}) needs the mode verify-full, and {mode}. Set {}, or name the \
                 PEM file of your database's own certificate authority",
                set(SslMode::VerifyFull)
            ),
            Why::NoRootNamed => write!(
                f,
                "{mode}, and no root certificate is named. Set {SSLROOTCERT_ENV}{} to the PEM \
                 file of the certificate authority your database uses, or set {} to trust the \
                 public ones",
                match self.mode_by {
                    SetBy::ConnectionString(_) => ", or sslrootcert beside that sslmode,",
                    _ => "",
                },
                set(SslMode::VerifyFull)
            ),
            Why::RootFile(said) => write!(f, "{root}: {said}"),
            Why::NoChannelBinding => write!(
                f,
                "the connection string says channel_binding=require, and the server, or \
                 something between Ordo and the server, did not offer it. It needs TLS and a \
                 SCRAM password at the server ({mode}). Check those first. To connect without \
                 that protection is your choice to make: only then remove channel_binding"
            ),
        }?;
        match &self.plain {
            None => {}
            Some(Plain::Accepted) => write!(
                f,
                ". The server accepts connections without TLS. To allow that, set {}",
                set(SslMode::Prefer)
            )?,
            Some(Plain::Refused(cause)) => {
                write!(f, ". The server did not answer without TLS either: {cause}")?
            }
            Some(Plain::NotAsked) => write!(
                f,
                ". Ordo did not ask whether the server accepts connections without TLS. To \
                 allow that, set {}",
                set(SslMode::Prefer)
            )?,
        }
        match (&self.why, self.mode_by) {
            (Why::NoTlsOffered, SetBy::Default | SetBy::Deployment) => write!(
                f,
                ". These are set in the environment Ordo starts with: in a container, the \
                 container's"
            ),
            _ => Ok(()),
        }
    }
}

impl std::error::Error for Refused {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source.as_ref().map(|e| e as _)
    }
}

impl From<Refused> for PoolError {
    fn from(e: Refused) -> PoolError {
        PoolError::Db(DbDetail::caused_by(e.to_string(), e))
    }
}

fn capital(s: &str) -> String {
    let (first, rest) = s.split_at(1);
    first.to_uppercase() + rest
}

impl InForce {
    fn refused(&self, why: Why) -> Refused {
        Refused {
            server: None,
            mode: self.mode,
            mode_by: self.mode_by,
            why,
            plain: None,
            root_by: self.root.as_ref().map(|_| self.root_by),
            set_in: self.set_in,
            source: None,
        }
    }

    /// What is asked of the certificate, and the file it needs read.
    fn usable(&self) -> Result<Checks, Box<Refused>> {
        let checks = Checks::of(self)?;
        if let Some(root @ RootCert::File(_)) = &self.root {
            load(root).map_err(|e| Box::new(self.refused(Why::RootFile(e))))?;
        }
        Ok(checks)
    }

    /// A root certificate no connection checks anything against.
    fn unused_root(&self) -> Option<String> {
        let unused = self.root.is_some() && self.mode < SslMode::Require;
        unused.then(|| {
            format!(
                "database: {} is not used. The mode is {} ({}), which checks no certificate. Set \
                 {} to check it",
                self.root_by.place("sslrootcert", SSLROOTCERT_ENV),
                self.mode.word(),
                self.mode_by.place("sslmode", SSLMODE_ENV),
                self.mode_by.with_mode(SslMode::VerifyFull)
            )
        })
    }

    /// For a boot: refuse what no connection could be made with, and say
    /// once what is set and does nothing. `named` is the setting a refusal
    /// is filed under.
    fn check(&self, named: &'static str) -> Result<(), BadSetting> {
        static SAID: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Mutex::default);
        self.usable().map_err(|e| BadSetting {
            name: named,
            detail: e.to_string(),
        })?;
        if let Some(line) = self.unused_root() {
            if lock(&SAID).insert(line.clone()) {
                eprintln!("{line}");
            }
        }
        Ok(())
    }
}

/// Refuse settings no connection could be made with: an unknown mode, a root
/// file that cannot be read or holds no certificate, a mode that needs one
/// and has none. For a boot, before it dials.
pub fn check(get: &dyn Fn(&str) -> Option<String>) -> Result<(), BadSetting> {
    let deployment = PgTls::from_vars(get)?;
    PgTls::default().over(&deployment).check(SSLROOTCERT_ENV)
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
    fn of(tls: &InForce) -> Result<Checks, Box<Refused>> {
        if tls.root == Some(RootCert::System)
            && !matches!(tls.mode, SslMode::Disable | SslMode::VerifyFull)
        {
            return Err(Box::new(tls.refused(Why::SystemWithoutTheName)));
        }
        let root = tls.root.clone();
        Ok(match (tls.mode, root) {
            (SslMode::Disable | SslMode::Prefer, _) | (SslMode::Require, None) => Checks::Nothing,
            (SslMode::Require | SslMode::VerifyCa, Some(root)) => Checks::Issuer(root),
            (SslMode::VerifyCa, None) => return Err(Box::new(tls.refused(Why::NoRootNamed))),
            (SslMode::VerifyFull, root) => Checks::IssuerAndName(root.unwrap_or(RootCert::System)),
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
    tls: InForce,
    inner: MakeRustlsConnect,
    within: Duration,
    host: String,
    port: u16,
    user: String,
    /// `host:port`, for the log and for what was seen.
    server: String,
}

impl Dialling {
    pub(crate) fn of(cfg: &PoolConfig) -> Result<Dialling, PoolError> {
        let mut tls = cfg.tls.over(deployment()?);
        if on_a_socket(&cfg.host) {
            tls.mode = SslMode::Disable;
        }
        let refuse = |mut e: Box<Refused>| {
            e.server = Some(server(cfg));
            PoolError::from(*e)
        };
        let checks = Checks::of(&tls).map_err(refuse)?;
        let inner =
            connector(&checks).map_err(|e| refuse(Box::new(tls.refused(Why::RootFile(e)))))?;
        Ok(Dialling {
            tls,
            inner,
            within: cfg.acquire_timeout,
            host: cfg.host.clone(),
            port: cfg.port,
            user: cfg.user.clone(),
            server: server(cfg),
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
    /// without TLS when that may be what stood in the way. So at most 2
    /// dials, and at most 4 for a caller that reads its password again after
    /// a refusal ([`PoolConfig::open`]).
    pub(crate) async fn connect(&self, dial: &tokio_postgres::Config) -> Result<Opened, PoolError> {
        use tokio_postgres::config::SslMode as Driver;
        let mut dial = dial.clone();
        if let Some(binding) = self.tls.channel_binding {
            dial.channel_binding(binding);
        }
        let db = dial.get_dbname().unwrap_or_default().to_string();
        dial.ssl_mode(match self.tls.mode {
            SslMode::Disable => Driver::Disable,
            SslMode::Prefer => Driver::Prefer,
            _ => Driver::Require,
        });
        let seen = Seen::default();
        let first = match Box::pin(dial.connect(self.noting(&seen))).await {
            Ok(open) => {
                self.note(&db, seen.finished(), "the server offers no TLS")
                    .await;
                return Ok(open);
            }
            Err(e) => e,
        };
        if self.tls.mode != SslMode::Prefer || !plain_may_work(&first, &seen) {
            return Err(self.explained(first, &seen, &db).await);
        }
        dial.ssl_mode(Driver::Disable);
        match Box::pin(dial.connect(self.noting(&Seen::default()))).await {
            Ok(open) => {
                let why = format!("TLS did not work: {}", driver_error(first));
                self.note(&db, false, &why).await;
                Ok(open)
            }
            // With TLS the server had already answered, and that answer is
            // the better one.
            Err(_) if seen.finished() => Err(self.explained(first, &seen, &db).await),
            Err(second) => Err(driver_error(second)),
        }
    }

    /// A driver error, as a [`Refused`] when a TLS setting explains it.
    async fn explained(&self, e: tokio_postgres::Error, seen: &Seen, db: &str) -> PoolError {
        let why = if cause_reads(&e, "server does not support TLS") {
            Why::NoTlsOffered
        } else if cause_reads(&e, "server did not use channel binding") {
            Why::NoChannelBinding
        } else if seen.failed() {
            handshake_failure(&e)
        } else {
            return driver_error(e);
        };
        // A root certificate makes `require` a check of who the server is.
        let unchecked = self.tls.mode == SslMode::Require && self.tls.root.is_none();
        let plain = match why {
            Why::NoTlsOffered if unchecked => Some(self.plain(db, Instant::now()).await),
            _ => None,
        };
        PoolError::from(Refused {
            server: Some(self.server.clone()),
            source: Some(e),
            plain,
            ..self.tls.refused(why)
        })
    }

    /// Whether the server would take this login without TLS, as [`ask`] keeps
    /// it.
    async fn plain(&self, db: &str, now: Instant) -> Plain {
        static ASKED: LazyLock<Mutex<HashMap<Login, Asked>>> = LazyLock::new(Mutex::default);
        let login = (self.server.clone(), self.user.clone(), db.to_string());
        let Some(answer) = ask(&mut lock(&ASKED), login, now) else {
            return Plain::NotAsked;
        };
        let asking = async {
            let asking = would_take_plain(&self.host, self.port, &self.user, db);
            match tokio::time::timeout(self.within, asking).await {
                Ok(Ok(said)) => said,
                Ok(Err(e)) => (Plain::Refused(e.to_string()), false),
                Err(_) => {
                    let ms = self.within.as_millis();
                    (Plain::Refused(format!("no answer within {ms} ms")), false)
                }
            }
        };
        answer.get_or_init(|| asking).await.0.clone()
    }

    /// Keep how this connection went, and log the first unencrypted one to
    /// this server.
    async fn note(&self, db: &str, encrypted: bool, why: &str) {
        let before = lock(&LAST).get(&self.server).cloned().unwrap_or_default();
        // Asked only for the first: the answer does not change a connection.
        let local = match (encrypted, before.encrypted) {
            (false, None | Some(true)) => on_this_machine(&self.host, self.within).await,
            _ => before.local,
        };
        {
            let mut all = lock(&LAST);
            let went = all.entry(self.server.clone()).or_default();
            (went.encrypted, went.local) = (Some(encrypted), local);
            match encrypted {
                true => went.plain.remove(db),
                false => went.plain.insert(db.to_string()),
            };
        }
        if encrypted || local || before.encrypted == Some(false) {
            return;
        }
        let why = match self.tls.mode {
            SslMode::Disable => "the mode is disable",
            _ => why,
        };
        eprintln!(
            "database: the connection to {} is not encrypted ({why}). To require it, set {}, and \
             {SSLROOTCERT_ENV} to the PEM file of the certificate authority the server uses",
            self.server,
            self.tls.mode_by.with_mode(SslMode::VerifyFull)
        );
    }
}

/// How long an answer that was not definite is repeated before the server is
/// asked again, and how long any answer is safe from a newer one.
const ASK_AGAIN: Duration = Duration::from_secs(60);

/// The most logins whose answer is kept, and so the most that are asked about
/// in one [`ASK_AGAIN`]. When a server with 100,000 tenants' databases loses
/// its TLS, 64 of them are asked about in a minute and the rest are refused
/// without the question. The answer is only advice, so there is no setting.
const MOST_ASKED: usize = 64;

/// A login: the server, the user and the database. All three, because
/// `pg_hba.conf` decides by user and database: what a server says of one
/// login does not hold for another.
type Login = (String, String, String);

/// What a server said of a login without TLS, and whether that is definite:
/// the server judged the login. Not so for no answer, and for a server that is
/// starting or full.
type Answer = Arc<tokio::sync::OnceCell<(Plain, bool)>>;

struct Asked {
    at: Instant,
    answer: Answer,
}

/// Where the answer about this login is kept, for the caller to read or to
/// fill. One that is not definite is replaced after [`ASK_AGAIN`]. With
/// [`MOST_ASKED`] kept, the oldest makes room once it is that old, and until
/// then `None`.
fn ask(asked: &mut HashMap<Login, Asked>, login: Login, now: Instant) -> Option<Answer> {
    let recent = |a: &Asked| now.duration_since(a.at) < ASK_AGAIN;
    if let Some(a) = asked.get(&login) {
        if recent(a) || a.answer.get().is_some_and(|(_, definite)| *definite) {
            return Some(a.answer.clone());
        }
        asked.remove(&login);
    }
    if asked.len() >= MOST_ASKED {
        let (oldest, a) = asked.iter().min_by_key(|(_, a)| a.at)?;
        if recent(a) {
            return None;
        }
        let oldest = oldest.clone();
        asked.remove(&oldest);
    }
    let answer = Answer::default();
    let kept = answer.clone();
    asked.insert(login, Asked { at: now, answer });
    Some(kept)
}

/// Ask a server, without TLS, whether it would take this login: the startup
/// message, and the first answer to it, and whether that answer is definite.
/// On a socket of its own, because the driver goes on to log in, and to open a
/// session when no password is asked for. There is no password here to send.
///
/// The message names the user and the database in plain text. It has to:
/// Postgres refuses one with no user before it reads `pg_hba.conf`, whose
/// lines choose by both, so an answer without them says nothing of this login.
///
/// It leaves as Postgres expects. Asked for a password, a client that only
/// hangs up is ordinary and is not logged, and a Terminate there is logged as
/// a protocol violation (`recv_password_packet` in its `auth.c`). Once logged
/// in, which is what `trust` does, it says Terminate.
async fn would_take_plain(
    host: &str,
    port: u16,
    user: &str,
    db: &str,
) -> io::Result<(Plain, bool)> {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    /// No answer worth reading is longer. What sends one is not Postgres.
    const MOST: usize = 4096;

    let host = host.trim_start_matches('[').trim_end_matches(']');
    let mut socket = tokio::net::TcpStream::connect((host, port)).await?;
    // Protocol 3.0.
    let mut body = 196_608_i32.to_be_bytes().to_vec();
    for part in ["user", user, "database", db, ""] {
        body.extend_from_slice(part.as_bytes());
        body.push(0);
    }
    socket.write_i32(body.len() as i32 + 4).await?;
    socket.write_all(&body).await?;
    let kind = socket.read_u8().await?;
    let len = socket.read_i32().await?;
    Ok(match kind {
        b'R' => {
            // AuthenticationOk. Nothing after it changes the answer.
            if socket.read_i32().await? == 0 {
                let _ = socket.write_all(b"X\0\0\0\x04").await;
                let _ = socket.shutdown().await;
                // Read what it still says, so that closing does not reset.
                let mut nowhere = tokio::io::sink();
                let rest = tokio::io::copy(&mut socket, &mut nowhere);
                let _ = tokio::time::timeout(Duration::from_secs(1), rest).await;
            }
            (Plain::Accepted, true)
        }
        b'E' => {
            let len = usize::try_from(len).unwrap_or(0).saturating_sub(4);
            let mut fields = vec![0; len.min(MOST)];
            socket.read_exact(&mut fields).await?;
            // Class 28 is pg_hba.conf's.
            let definite = field(&fields, b'C').starts_with("28");
            let (said, code) = (field(&fields, b'M'), field(&fields, b'C'));
            (Plain::Refused(format!("{said} ({code})")), definite)
        }
        _ => {
            let said = "what answered does not speak Postgres".to_string();
            (Plain::Refused(said), false)
        }
    })
}

/// One field of a server's error.
fn field(fields: &[u8], kind: u8) -> String {
    let found = fields.split(|b| *b == 0).find(|f| f.first() == Some(&kind));
    let text = String::from_utf8_lossy(found.map_or(&[][..], |f| &f[1..]));
    // From a server nothing has identified, on its way to a log.
    text.chars().filter(|c| !c.is_control()).take(300).collect()
}

/// What failed in a handshake: the certificate, its name, or the rest.
fn handshake_failure(e: &tokio_postgres::Error) -> Why {
    use rustls::CertificateError::{NotValidForName, NotValidForNameContext};
    let rustls = std::error::Error::source(e)
        .and_then(|s| s.downcast_ref::<io::Error>())
        .and_then(|e| e.get_ref())
        .and_then(|e| e.downcast_ref::<rustls::Error>());
    match rustls {
        Some(rustls::Error::InvalidCertificate(
            NotValidForName | NotValidForNameContext { .. },
        )) => Why::HostName(crate::described(e)),
        Some(rustls::Error::InvalidCertificate(_)) => Why::Certificate(crate::described(e)),
        _ => Why::Handshake(crate::described(e)),
    }
}

/// Whether the driver's error has this cause. It has no type for these.
fn cause_reads(e: &tokio_postgres::Error, text: &str) -> bool {
    e.as_db_error().is_none() && std::error::Error::source(e).is_some_and(|s| s.to_string() == text)
}

/// How the connections to one server went.
#[derive(Debug, Clone, Default)]
struct Went {
    /// The last one.
    encrypted: Option<bool>,
    /// On this machine, for a server reached without TLS.
    local: bool,
    /// The databases whose last connection was not encrypted.
    plain: HashSet<String>,
}

/// A server this process reached without encryption.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotEncrypted {
    /// `host:port`. Never a credential.
    pub server: String,
    /// How many of its databases were last reached so.
    pub databases: usize,
    /// A socket or a loopback address: the traffic does not leave the machine.
    pub on_this_machine: bool,
}

/// Every server this process last reached without encryption, by address.
pub fn not_encrypted() -> Vec<NotEncrypted> {
    let mut all: Vec<NotEncrypted> = lock(&LAST)
        .iter()
        .filter(|(_, w)| !w.plain.is_empty())
        .map(|(server, w)| NotEncrypted {
            server: server.clone(),
            databases: w.plain.len(),
            on_this_machine: w.local,
        })
        .collect();
    all.sort_by(|a, b| a.server.cmp(&b.server));
    all
}

/// How the connections to each server went, by `host:port`.
static LAST: LazyLock<Mutex<HashMap<String, Went>>> = LazyLock::new(Mutex::default);

impl PoolConfig {
    /// Whether the last connection opened to this server was encrypted.
    /// `None` before the first. Always false on a Unix socket, which does not
    /// leave the machine.
    pub fn encrypted(&self) -> Option<bool> {
        lock(&LAST).get(&server(self))?.encrypted
    }

    /// The mode this config's connections are dialled with.
    pub fn sslmode(&self) -> Result<SslMode, PoolError> {
        Dialling::of(self).map(|d| d.tls.mode)
    }

    /// [`check`], for this connection's own values over the deployment's in
    /// `get`. For a boot that knows the connection string.
    pub fn check_tls(&self, get: &dyn Fn(&str) -> Option<String>) -> Result<(), BadSetting> {
        if on_a_socket(&self.host) {
            return Ok(());
        }
        let own = self.tls.mode.is_some() || self.tls.root.is_some();
        let named = self.tls.set_in.filter(|_| own).unwrap_or(SSLROOTCERT_ENV);
        self.tls.over(&PgTls::from_vars(get)?).check(named)
    }
}

fn server(cfg: &PoolConfig) -> String {
    format!("{}:{}", cfg.host, cfg.port)
}

fn on_a_socket(host: &str) -> bool {
    Path::new(host).is_absolute()
}

/// Whether `host` is this machine: a socket, or a name or address that is
/// loopback wherever it leads. `localhost` can be another machine's address in
/// a hosts file, so the name is not enough. One that does not resolve is not.
async fn on_this_machine(host: &str, within: Duration) -> bool {
    if on_a_socket(host) {
        return true;
    }
    let host = host.trim_start_matches('[').trim_end_matches(']');
    match tokio::time::timeout(within, tokio::net::lookup_host((host, 0))).await {
        Ok(Ok(found)) => all_loopback(found.map(|a| a.ip())),
        _ => false,
    }
}

fn all_loopback(found: impl Iterator<Item = IpAddr>) -> bool {
    let mut found = found.peekable();
    found.peek().is_some() && found.all(|a| a.to_canonical().is_loopback())
}

/// Whether the same connection without TLS could get further: the handshake
/// failed; the server dropped the connection at the question; or it refused
/// the login over TLS.
///
/// After a handshake libpq goes on without TLS for any error the server
/// answers before the login is complete, but 57P03 (`fe-connect.c`,
/// `CONNECTION_AWAITING_RESPONSE`). Here it is the two that `pg_hba.conf`'s
/// choice of line decides, 28000 and 28P01. The others say the same either
/// way. A password asked for and not configured is one more, which libpq
/// does not try: a `hostnossl` line may ask for none, and that worked before
/// this version used TLS.
fn plain_may_work(e: &tokio_postgres::Error, seen: &Seen) -> bool {
    if seen.finished() {
        return matches!(e.code().map(|c| c.code()), Some("28000" | "28P01"))
            || cause_reads(e, "password missing");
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
    use crate::dburl::{follow_password, parse_database_url};
    use crate::Password;
    use rustls::NamedGroup;
    use std::sync::atomic::AtomicUsize;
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

    /// The `pg_hba.conf` line a login meets.
    #[derive(Clone, Copy)]
    enum Hba {
        /// None: 28000.
        NoLine,
        /// 57P03: the server is starting.
        Starting,
        /// `trust`: no password is asked for.
        Trust,
        /// One that takes this password, and answers 28P01 to another.
        Password(&'static str),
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
        dials: Arc<AtomicUsize>,
        /// The startup messages that came without TLS and after which
        /// nothing did, without the protocol number.
        startups: Arc<Mutex<Vec<String>>>,
        /// What it does with a login without TLS, from now on.
        without_tls: Arc<Mutex<Hba>>,
        /// How many sessions ended with a Terminate.
        terminated: Arc<AtomicUsize>,
    }

    impl Server {
        /// `takes` is the password it accepts without TLS, `""` for a
        /// `trust` line, and `over_tls`
        /// what its `pg_hba.conf` does with a login over TLS.
        async fn start(offers: Offers, takes: &'static str, over_tls: Hba) -> Server {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let port = listener.local_addr().expect("address").port();
            let logins = Arc::new(Mutex::new(Vec::new()));
            let seen = logins.clone();
            let dials = Arc::new(AtomicUsize::new(0));
            let dialled = dials.clone();
            let startups = Arc::new(Mutex::new(Vec::new()));
            let acceptor = client_tls::acceptor_for_tests(LEAF, LEAF_KEY);
            let plain = match takes {
                "" => Hba::Trust,
                takes => Hba::Password(takes),
            };
            let without_tls = Arc::new(Mutex::new(plain));
            let terminated = Arc::new(AtomicUsize::new(0));
            let (left, line) = (startups.clone(), without_tls.clone());
            let ended = terminated.clone();
            tokio::spawn(async move {
                while let Ok((mut socket, _)) = listener.accept().await {
                    dialled.fetch_add(1, Ordering::SeqCst);
                    let (seen, acceptor) = (seen.clone(), acceptor.clone());
                    let (left, ended, plain) = (left.clone(), ended.clone(), *lock(&line));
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
                                    return login(tls, None, group, &seen, over_tls)
                                        .await
                                        .map(|_| ());
                                }
                                Offers::No => first = body(&mut socket).await?,
                            }
                        }
                        let said = String::from_utf8_lossy(&first[4..]).into_owned();
                        let out = login(socket, Some(first), None, &seen, plain).await;
                        match &out {
                            Err(_) => lock(&left).push(said),
                            Ok(rest) if rest.ends_with(&[b'X', 0, 0, 0, 4]) => {
                                ended.fetch_add(1, Ordering::SeqCst);
                            }
                            Ok(_) => {}
                        }
                        out.map(|_| ())
                    });
                }
            });
            Server {
                port,
                logins,
                dials,
                startups,
                without_tls,
                terminated,
            }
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

        fn dials(&self) -> usize {
            self.dials.load(Ordering::SeqCst)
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
        line: Hba,
    ) -> io::Result<Vec<u8>> {
        if startup.is_none() {
            body(&mut s).await?;
        }
        let mut refusal = Some(match line {
            Hba::Starting => "57P03",
            _ => "28000",
        });
        if let Hba::Trust = line {
            refusal = None;
            let password = String::new();
            lock(seen).push(Login { group, password });
        }
        if let Hba::Password(takes) = line {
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
        let mut rest = Vec::new();
        let _ = s.read_to_end(&mut rest).await;
        Ok(rest)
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
        let none = PgTls::default();
        let unset = PgTls::from_vars(&env(&[])).unwrap();
        assert_eq!(unset, none);
        let default = none.over(&unset);
        assert_eq!(default.mode, SslMode::Require);
        assert_eq!(default.mode_by, SetBy::Default);
        assert_eq!(Checks::of(&default).unwrap(), Checks::Nothing);

        let deployment = PgTls::from_vars(&env(&[
            (SSLMODE_ENV, " verify-full "),
            (SSLROOTCERT_ENV, "/etc/ca.pem"),
        ]))
        .unwrap();
        let file = RootCert::File("/etc/ca.pem".into());
        let taken = none.over(&deployment);
        assert_eq!(taken.mode, SslMode::VerifyFull);
        assert_eq!(taken.mode_by, SetBy::Deployment);
        let own = PgTls::mode(SslMode::Disable).over(&deployment);
        assert_eq!(own.mode, SslMode::Disable);
        assert_eq!(own.mode_by, SetBy::ConnectionString(None));
        assert_eq!(own.root, Some(file.clone()));

        // `require` with a root file checks the issuer, as in libpq.
        let require = PgTls::mode(SslMode::Require);
        assert_eq!(Checks::of(&require.over(&none)).unwrap(), Checks::Nothing);
        assert_eq!(
            Checks::of(&require.over(&deployment)).unwrap(),
            Checks::Issuer(file)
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
        // The public authorities are trusted with the name, never without.
        assert_eq!(with("verify-full", ""), Ok(()));
        let e = with("verify-ca", "").unwrap_err();
        assert_eq!(e.name, SSLROOTCERT_ENV);
        assert!(e.detail.contains("Set ORDO_PG_SSLROOTCERT to"), "{e}");
    }

    /// The console's and the identity service's boot: what the connection
    /// string says is checked then, and the refusal names its setting.
    #[test]
    fn a_boot_refuses_a_connection_strings_own_values_and_names_its_setting() {
        const URL: &str = "ORDO_CONSOLE_DATABASE_URL";
        let with = |query: &str, deployment: &'static [(&str, &str)]| {
            let get = move |k: &str| {
                let found = deployment.iter().find(|(n, _)| *n == k);
                found.map(|(_, v)| v.to_string())
            };
            let url = format!("postgres://u:p@db.example/x?{query}");
            follow_password(parse_database_url(&url, 1).unwrap(), URL, &get).check_tls(&get)
        };
        for (query, deployment, says) in [
            (
                "sslmode=verify-full&sslrootcert=/no/such.pem",
                &[][..],
                "sslrootcert in ORDO_CONSOLE_DATABASE_URL: the file `/no/such.pem`",
            ),
            (
                "sslmode=verify-ca",
                &[],
                "the mode is verify-ca (sslmode in ORDO_CONSOLE_DATABASE_URL)",
            ),
            (
                "sslmode=require&sslrootcert=system",
                &[],
                "Set sslmode=verify-full in ORDO_CONSOLE_DATABASE_URL",
            ),
            (
                "sslmode=require",
                &[(SSLROOTCERT_ENV, "system")],
                "Set sslmode=verify-full in ORDO_CONSOLE_DATABASE_URL",
            ),
        ] {
            let e = with(query, deployment).unwrap_err();
            assert_eq!(e.name, URL, "{e}");
            assert!(e.detail.contains(says), "{query}: {e}");
        }
        // The deployment's own fault is filed under the deployment's setting.
        let e = with("", &[(SSLMODE_ENV, "verify-ca")]).unwrap_err();
        assert_eq!(e.name, SSLROOTCERT_ENV);
        assert_eq!(with("sslmode=verify-full", &[]), Ok(()));
        assert_eq!(with("sslmode=require", &[]), Ok(()));
    }

    #[test]
    fn a_root_file_no_connection_checks_against_is_said() {
        let given = |mode| PgTls {
            root: Some(ca()),
            ..PgTls::mode(mode)
        };
        for (mode, said) in [
            (SslMode::Disable, true),
            (SslMode::Prefer, true),
            (SslMode::Require, false),
            (SslMode::VerifyFull, false),
        ] {
            let line = PgTls::default().over(&given(mode)).unused_root();
            assert_eq!(line.is_some(), said, "{mode:?}");
            if let Some(line) = line {
                assert!(line.contains("Set ORDO_PG_SSLMODE=verify-full"), "{line}");
            }
        }
    }

    #[tokio::test]
    async fn a_server_with_tls_is_reached_over_it_and_gets_the_hybrid() {
        for tls in [PgTls::default(), PgTls::mode(SslMode::Prefer)] {
            let s = Server::start(Offers::Yes, "right", Hba::Password("right")).await;
            let cfg = s.config(tls);
            assert_eq!(cfg.encrypted(), None);
            open(&cfg).await.expect("opens");
            assert_eq!(cfg.encrypted(), Some(true));
            let group = Some(NamedGroup::X25519MLKEM768);
            assert_eq!(s.logins()[0].group, group);
            assert_eq!(s.dials(), 1);
        }
    }

    /// The default refuses a server without TLS, and says what would let it
    /// in. The one question it asks without TLS carries no password.
    #[tokio::test]
    async fn the_default_refuses_a_server_without_tls_and_says_plain_would_work() {
        let s = Server::start(Offers::No, "right", Hba::NoLine).await;
        let cfg = s.config(PgTls::default());
        let e = open(&cfg).await.expect_err("refused");
        let why = e.tls_refused().expect("a TLS refusal");
        assert_eq!(why.why, Why::NoTlsOffered);
        assert_eq!(why.mode_by, SetBy::Default);
        assert_eq!(why.plain, Some(Plain::Accepted));
        let text = e.to_string();
        for part in [
            "the server offers no TLS, and the mode is require (ORDO_PG_SSLMODE is unset)",
            "Turn TLS on at the server. Someone between Ordo and the server can also cause",
            "set ORDO_PG_SSLMODE=verify-full, and ORDO_PG_SSLROOTCERT to the PEM file",
            "The server accepts connections without TLS. To allow that, set \
             ORDO_PG_SSLMODE=prefer. These are set in the environment Ordo starts with: in a \
             container, the container's",
        ] {
            assert!(text.contains(part), "{part}: {text}");
        }
        assert_eq!(s.dials(), 2, "the connection and one question");
        // Said again, and not asked again.
        let again = open(&cfg).await.expect_err("refused");
        assert_eq!(again.to_string(), text);
        assert_eq!(s.dials(), 3);
        assert_eq!(s.logins(), [], "no password was sent");
        // The stand-in notes it once it sees the socket closed.
        for _ in 0..200 {
            if !lock(&s.startups).is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(*lock(&s.startups), ["user\0ordo\0database\0ordo\0\0"]);
        assert_eq!(cfg.encrypted(), None);
    }

    /// `hostssl` lines alone.
    #[tokio::test]
    async fn a_server_that_takes_no_plain_login_either_is_said() {
        let s = Server::start(Offers::No, "right", Hba::NoLine).await;
        *lock(&s.without_tls) = Hba::NoLine;
        let e = open(&s.config(PgTls::default()))
            .await
            .expect_err("refused");
        let text = e.to_string();
        assert!(
            text.contains("The server did not answer without TLS either: refused (28000)"),
            "{text}"
        );
        assert!(!text.contains("prefer"), "{text}");
    }

    /// What answers a failed handshake or shows a bad certificate may be
    /// someone in the way: one dial, which opened with the question for TLS,
    /// and no advice to go without it. Nor is the question asked of a server
    /// without TLS when a certificate is checked, which `require` does too
    /// once a root certificate is set.
    #[tokio::test]
    async fn nothing_goes_out_in_plain_text_after_tls_failed_or_when_a_certificate_is_checked() {
        let verify = |mode, root| PgTls {
            root,
            ..PgTls::mode(mode)
        };
        let handshake: fn(&Why) -> bool = |w| matches!(w, Why::Handshake(_));
        let certificate: fn(&Why) -> bool = |w| matches!(w, Why::Certificate(_));
        let name: fn(&Why) -> bool = |w| matches!(w, Why::HostName(_));
        let none: fn(&Why) -> bool = |w| *w == Why::NoTlsOffered;
        let (ca_file, full) = (Some(ca()), SslMode::VerifyFull);
        for (offers, tls, is, says) in [
            (
                Offers::Broken,
                PgTls::default(),
                handshake,
                "Check the server's TLS settings",
            ),
            (
                Offers::Yes,
                verify(full, None),
                certificate,
                "ORDO_PG_SSLROOTCERT is unset",
            ),
            (
                Offers::Yes,
                verify(full, ca_file.clone()),
                name,
                "the host in ORDO_PG_HOST",
            ),
            (
                Offers::No,
                verify(SslMode::VerifyCa, ca_file.clone()),
                none,
                "the mode is verify-ca",
            ),
            (
                Offers::No,
                verify(full, None),
                none,
                "the mode is verify-full",
            ),
            (
                Offers::No,
                verify(SslMode::Require, ca_file.clone()),
                none,
                "the mode is require",
            ),
        ] {
            let s = Server::start(offers, "right", Hba::Password("right")).await;
            let e = open(&s.config(tls)).await.expect_err("refused");
            let why = e.tls_refused().expect("a TLS refusal");
            assert!(is(&why.why), "{e}");
            assert_eq!(why.plain, None);
            let text = e.to_string();
            assert!(text.contains(says), "{says}: {text}");
            assert!(!text.contains("prefer"), "{text}");
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(s.dials(), 1, "{text}");
            assert_eq!(s.logins(), []);
            assert!(lock(&s.startups).is_empty());
        }
    }

    /// A server that is starting has not judged the login, so it is asked
    /// again after [`ASK_AGAIN`]. What it says then is definite, and kept.
    #[tokio::test]
    async fn a_failure_to_answer_is_asked_again_and_an_answer_is_kept() {
        let s = Server::start(Offers::No, "right", Hba::NoLine).await;
        *lock(&s.without_tls) = Hba::Starting;
        let dialling = Dialling::of(&s.config(PgTls::default())).expect("usable");
        let first = Instant::now();
        let starting = Plain::Refused("refused (57P03)".into());
        assert_eq!(dialling.plain("ordo", first).await, starting);
        *lock(&s.without_tls) = Hba::Password("right");
        let soon = first + ASK_AGAIN - Duration::from_secs(1);
        assert_eq!(dialling.plain("ordo", soon).await, starting);
        assert_eq!(s.dials(), 1, "not asked again yet");
        let later = first + ASK_AGAIN;
        assert_eq!(dialling.plain("ordo", later).await, Plain::Accepted);
        assert_eq!(s.dials(), 2, "asked again");
        *lock(&s.without_tls) = Hba::NoLine;
        let much_later = later + ASK_AGAIN * 100;
        assert_eq!(dialling.plain("ordo", much_later).await, Plain::Accepted);
        assert_eq!(s.dials(), 2, "kept");
    }

    /// 100,000 databases on a server that lost its TLS.
    #[test]
    fn what_is_kept_and_asked_does_not_grow_with_the_databases() {
        let mut asked = HashMap::new();
        let start = Instant::now();
        let login = |i: usize| ("db:5432".to_string(), "ordo".to_string(), format!("t{i}"));
        for minute in 0..3 {
            let now = start + ASK_AGAIN * minute;
            let mut questions = 0;
            for i in 0..100_000 {
                if let Some(answer) = ask(&mut asked, login(i), now) {
                    questions += usize::from(answer.set((Plain::Accepted, true)).is_ok());
                }
                assert!(asked.len() <= MOST_ASKED);
            }
            assert!(questions <= MOST_ASKED, "{questions}");
        }
        // One left out is refused without the question, and still told how.
        let all = PgTls::default().over(&PgTls::default());
        let text = Refused {
            plain: Some(Plain::NotAsked),
            ..all.refused(Why::NoTlsOffered)
        }
        .to_string();
        assert!(text.contains("did not ask"), "{text}");
        assert!(text.contains("set ORDO_PG_SSLMODE=prefer"), "{text}");
    }

    /// Logged in with no password, the question ends its session as a client
    /// does. Asked for a password, it hangs up, which Postgres does not log.
    #[tokio::test]
    async fn the_question_says_terminate_once_it_is_logged_in() {
        for (takes, ends) in [("", 1), ("right", 0)] {
            let s = Server::start(Offers::No, takes, Hba::NoLine).await;
            let asked = would_take_plain("127.0.0.1", s.port, "ordo", "ordo").await;
            assert_eq!(asked.expect("an answer"), (Plain::Accepted, true));
            for _ in 0..200 {
                if s.terminated.load(Ordering::SeqCst) + lock(&s.startups).len() > 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(s.terminated.load(Ordering::SeqCst), ends, "{takes}");
        }
    }

    #[tokio::test]
    async fn prefer_goes_on_without_tls_when_tls_is_what_stands_in_the_way() {
        for (offers, over_tls) in [
            (Offers::No, Hba::NoLine),
            (Offers::Broken, Hba::NoLine),
            (Offers::Yes, Hba::NoLine),
        ] {
            let s = Server::start(offers, "right", over_tls).await;
            let cfg = s.config(PgTls::mode(SslMode::Prefer));
            open(&cfg).await.expect("opens");
            assert_eq!(s.logins(), plain("right"));
            assert_eq!(cfg.encrypted(), Some(false));
        }
    }

    /// `hostssl` with one password and `hostnossl` with another: 28P01 over
    /// TLS, and the plain line takes what is configured.
    #[tokio::test]
    async fn prefer_goes_on_without_tls_when_the_login_over_tls_is_refused() {
        let s = Server::start(Offers::Yes, "right", Hba::Password("other")).await;
        let cfg = s.config(PgTls::mode(SslMode::Prefer));
        open(&cfg).await.expect("opens");
        let logins = s.logins();
        assert_eq!(logins.len(), 2, "{logins:?}");
        assert!(logins[0].group.is_some());
        assert_eq!(logins[1].group, None);
        assert_eq!(cfg.encrypted(), Some(false));

        // `hostssl` asks for a password, `hostnossl` is `trust`, and no
        // password is configured.
        let s = Server::start(Offers::Yes, "", Hba::Password("x")).await;
        let mut cfg = s.config(PgTls::mode(SslMode::Prefer));
        cfg.password = None;
        open(&cfg).await.expect("opens without a password");
        assert_eq!(s.logins(), plain(""));
        // `require` stays with the refusal.
        cfg.tls = PgTls::mode(SslMode::Require);
        let e = open(&cfg).await.expect_err("a password is asked for");
        assert!(e.to_string().contains("password missing"), "{e}");
        assert_eq!(s.logins(), []);
    }

    /// A wrong password costs 2 dials for each time it is tried: 4 in all.
    #[tokio::test]
    async fn a_password_read_again_is_at_most_4_dials() {
        let s = Server::start(Offers::Yes, "right", Hba::Password("right")).await;
        let mut cfg = s.config(PgTls::mode(SslMode::Prefer));
        cfg.password = Some(Password::kept_in("a test", "old", || Ok("new".to_string())));
        let e = open(&cfg).await.expect_err("neither password");
        assert!(e.is_auth_failure(), "{e}");
        let sent: Vec<(String, bool)> = s
            .logins()
            .into_iter()
            .map(|l| (l.password, l.group.is_some()))
            .collect();
        let want = [("old", true), ("old", false), ("new", true), ("new", false)];
        assert_eq!(sent, want.map(|(p, t)| (p.to_string(), t)));
    }

    #[tokio::test]
    async fn require_and_above_never_log_in_without_tls() {
        for mode in [SslMode::Require, SslMode::VerifyCa] {
            for over_tls in [Hba::NoLine, Hba::Password("other")] {
                let s = Server::start(Offers::Yes, "right", over_tls).await;
                let cfg = s.config(PgTls {
                    root: Some(ca()),
                    ..PgTls::mode(mode)
                });
                let e = open(&cfg).await.expect_err("refused over TLS");
                assert!(e.is_auth_failure(), "{e}");
                assert_eq!(s.dials(), 1, "{mode:?}");
                assert!(s.logins().iter().all(|l| l.group.is_some()), "{mode:?}");
            }
        }
    }

    /// A server that does no SCRAM cannot bind the login to the channel.
    #[tokio::test]
    async fn channel_binding_require_sends_no_password_without_it() {
        for offers in [Offers::Yes, Offers::No] {
            let s = Server::start(offers, "right", Hba::Password("right")).await;
            let cfg = s.config(PgTls {
                channel_binding: Some(ChannelBinding::Require),
                ..PgTls::mode(SslMode::Prefer)
            });
            let e = open(&cfg).await.expect_err("refused");
            let why = &e.tls_refused().expect("a TLS refusal").why;
            assert_eq!(*why, Why::NoChannelBinding);
            let text = e.to_string();
            let (check, choice) = (text.find("Check those first"), text.find("your choice"));
            assert!(check.is_some() && check < choice, "{text}");
            assert_eq!(s.logins(), []);
        }
    }

    #[tokio::test]
    async fn a_server_reached_without_encryption_is_listed_with_its_databases() {
        let s = Server::start(Offers::No, "right", Hba::NoLine).await;
        let mut cfg = s.config(PgTls::mode(SslMode::Prefer));
        let listed = || {
            let server = format!("127.0.0.1:{}", s.port);
            not_encrypted().into_iter().find(|n| n.server == server)
        };
        assert_eq!(listed(), None);
        for (db, databases) in [("a", 1), ("b", 2), ("a", 2)] {
            cfg.db = db.into();
            open(&cfg).await.expect("opens");
            let n = listed().expect("listed");
            assert_eq!((n.databases, n.on_this_machine), (databases, true));
        }
        // An encrypted server is not.
        let s = Server::start(Offers::Yes, "right", Hba::Password("right")).await;
        open(&s.config(PgTls::mode(SslMode::Prefer)))
            .await
            .expect("opens");
        let server = format!("127.0.0.1:{}", s.port);
        assert!(not_encrypted().iter().all(|n| n.server != server));
    }

    #[tokio::test]
    async fn this_machine_is_decided_by_where_the_name_leads() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        assert!(all_loopback([ip("127.0.0.1"), ip("::1")].into_iter()));
        assert!(all_loopback([ip("::ffff:127.0.0.1")].into_iter()));
        // `localhost` in a hosts file that says otherwise.
        assert!(!all_loopback([ip("127.0.0.1"), ip("10.0.0.5")].into_iter()));
        assert!(!all_loopback([].into_iter()));
        let within = Duration::from_secs(5);
        assert!(on_this_machine("/var/run/postgresql", within).await);
        assert!(on_this_machine("[::1]", within).await);
        assert!(!on_this_machine("192.0.2.1", within).await);
    }

    #[tokio::test]
    async fn disable_never_asks_for_tls() {
        let s = Server::start(Offers::Yes, "right", Hba::Password("right")).await;
        open(&s.config(PgTls::mode(SslMode::Disable)))
            .await
            .unwrap();
        assert_eq!(s.logins(), plain("right"));
    }

    #[tokio::test]
    async fn require_sends_no_password_without_tls_and_names_the_setting() {
        for offers in [Offers::No, Offers::Broken] {
            let s = Server::start(offers, "right", Hba::Password("right")).await;
            let e = open(&s.config(PgTls {
                set_in: Some("ORDO_CONSOLE_DATABASE_URL"),
                ..PgTls::mode(SslMode::Require)
            }))
            .await
            .unwrap_err();
            let why = e.tls_refused().expect("a TLS refusal");
            assert_eq!(
                why.mode_by,
                SetBy::ConnectionString(Some("ORDO_CONSOLE_DATABASE_URL"))
            );
            let e = e.to_string();
            assert!(
                e.contains("mode is require (sslmode in ORDO_CONSOLE_DATABASE_URL)"),
                "{e}"
            );
            assert_eq!(
                e.contains("set sslmode=prefer in ORDO_CONSOLE_DATABASE_URL"),
                offers == Offers::No,
                "{e}"
            );
            assert_eq!(s.logins(), []);
        }
    }

    /// The test server's certificate names one host, and the connections here
    /// go to 127.0.0.1.
    #[tokio::test]
    async fn each_mode_checks_what_libpqs_does() {
        let s = Server::start(Offers::Yes, "right", Hba::Password("right")).await;
        let with = |mode, root| PgTls {
            root,
            ..PgTls::mode(mode)
        };
        for (tls, refused_for) in [
            (with(SslMode::Require, None), None),
            (with(SslMode::Require, Some(ca())), None),
            (with(SslMode::VerifyCa, Some(ca())), None),
            (with(SslMode::VerifyCa, None), Some("no root certificate")),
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
        let reads = Arc::new(AtomicUsize::new(0));
        let counted = reads.clone();
        let kept = Password::kept_in("a test", "old", move || {
            counted.fetch_add(1, Ordering::SeqCst);
            Ok("right".to_string())
        });
        let s = Server::start(Offers::Yes, "right", Hba::Password("right")).await;
        let mut cfg = s.config(PgTls {
            root: Some(RootCert::System),
            ..PgTls::mode(SslMode::VerifyFull)
        });
        cfg.password = Some(kept);
        open(&cfg).await.expect_err("no trusted root");
        assert_eq!(reads.load(Ordering::SeqCst), 0);

        cfg.tls = PgTls {
            root: Some(ca()),
            ..PgTls::mode(SslMode::VerifyCa)
        };
        open(&cfg).await.expect("opens with the new password");
        assert_eq!(reads.load(Ordering::SeqCst), 1);
        let logins = s.logins();
        let sent: Vec<&str> = logins.iter().map(|l| l.password.as_str()).collect();
        assert_eq!(sent, ["old", "right"]);
        assert!(logins.iter().all(|l| l.group.is_some()));
    }
}
