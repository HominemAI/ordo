//! A database of a service's own, named by one connection string.
//!
//! The console (`ORDO_CONSOLE_DATABASE_URL`) and the identity service
//! (`ORDO_IDENTITY_DATABASE_URL`) each name their database this way, in
//! either form libpq reads: a URL or `key=value` pairs. This is the one
//! reader, so both take the same forms and refuse the same mistakes. Each
//! caller turns a [`DatabaseUrlError`] into its own refusal naming its own
//! setting.

use std::str::FromStr;
use std::time::Duration;

use tokio_postgres::config::ChannelBinding;

use crate::tls::{PgTls, RootCert, SslMode};
use crate::{Password, PoolConfig};

/// What is wrong with a connection string.
#[derive(Debug)]
pub enum DatabaseUrlError {
    /// Neither a URL nor `key=value` pairs.
    NotAConnectionString(tokio_postgres::Error),
    NoHost,
    NoDatabase,
    NoUser,
    /// An `sslmode` that is not one of libpq's.
    SslMode(String),
}

impl std::fmt::Display for DatabaseUrlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DatabaseUrlError::NotAConnectionString(_) => {
                f.write_str("is not a Postgres connection string")
            }
            DatabaseUrlError::NoHost => f.write_str("names no host"),
            DatabaseUrlError::NoDatabase => f.write_str("names no database"),
            DatabaseUrlError::NoUser => f.write_str("names no user"),
            DatabaseUrlError::SslMode(why) => {
                write!(f, "has an sslmode Ordo does not know: {why}")
            }
        }
    }
}

impl std::error::Error for DatabaseUrlError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            DatabaseUrlError::NotAConnectionString(e) => Some(e),
            _ => None,
        }
    }
}

/// Take `sslmode` and `sslrootcert` out of a connection string in either
/// form: what they say, and the string without them. The driver knows 3 of
/// the 5 modes and no root certificate, so these are read here. Anything this
/// cannot follow is left in for the driver to refuse.
fn take_tls(text: &str) -> Result<(PgTls, String), DatabaseUrlError> {
    let mut tls = PgTls::default();
    let mut take = |key: &str, value: &str| {
        match key {
            "sslmode" => tls.mode = Some(SslMode::parse(value).map_err(DatabaseUrlError::SslMode)?),
            "sslrootcert" => tls.root = Some(RootCert::parse(value)),
            _ => return Ok(false),
        }
        Ok(true)
    };
    let url = ["postgres://", "postgresql://"]
        .iter()
        .any(|p| text.starts_with(p));
    let rest = if url {
        // As the driver reads it: the credentials end at the first `@`, and
        // the parameters start at the first `?` after that.
        let from = text.find('@').unwrap_or(0);
        let Some(at) = text[from..].find('?').map(|i| from + i) else {
            return Ok((tls, text.to_string()));
        };
        let mut kept = Vec::new();
        for pair in text[at + 1..].split('&') {
            let taken = match pair.split_once('=') {
                Some((k, v)) => take(&percent_decoded(k), &percent_decoded(v))?,
                None => false,
            };
            if !taken {
                kept.push(pair);
            }
        }
        match kept.is_empty() {
            true => text[..at].to_string(),
            false => format!("{}?{}", &text[..at], kept.join("&")),
        }
    } else {
        let mut kept = String::new();
        let mut left = text.trim_start();
        while !left.is_empty() {
            let Some((key, value, after)) = pair(left) else {
                kept.push_str(left);
                break;
            };
            if !take(key, &value)? {
                kept.push_str(&left[..left.len() - after.len()]);
                kept.push(' ');
            }
            left = after.trim_start();
        }
        kept
    };
    Ok((tls, rest))
}

/// The first `key = value` of `s`, and what follows it. A value may be in
/// single quotes, and a backslash takes the next character as it is.
fn pair(s: &str) -> Option<(&str, String, &str)> {
    let (key, after) = s.split_once('=')?;
    let after = after.trim_start();
    let quoted = after.starts_with('\'');
    let mut value = String::new();
    let mut chars = after.char_indices().skip(usize::from(quoted));
    let end = loop {
        match chars.next() {
            Some((_, '\\')) => value.extend(chars.next().map(|(_, c)| c)),
            Some((i, '\'')) if quoted => break i + 1,
            Some((i, c)) if !quoted && c.is_whitespace() => break i,
            Some((_, c)) => value.push(c),
            None if quoted => return None,
            None => break after.len(),
        }
    };
    Some((key.trim_end(), value, &after[end..]))
}

fn percent_decoded(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = (b[i] == b'%')
            .then(|| s.get(i + 1..i + 3))
            .flatten()
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        out.push(hex.unwrap_or(b[i]));
        i += if hex.is_some() { 3 } else { 1 };
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Read a connection string into a pool's settings, `size` connections.
/// `sslmode` and `sslrootcert` in it win over the deployment's settings, and
/// `channel_binding` is kept. Other parameters the driver knows are read and
/// not used (`docs/deploying.md`, "TLS to Postgres", lists them).
pub fn parse_database_url(url: &str, size: usize) -> Result<PoolConfig, DatabaseUrlError> {
    let (mut tls, url) = take_tls(url.trim())?;
    let parsed =
        tokio_postgres::Config::from_str(&url).map_err(DatabaseUrlError::NotAConnectionString)?;
    tls.channel_binding =
        Some(parsed.get_channel_binding()).filter(|b| *b != ChannelBinding::Prefer);
    let host = match parsed.get_hosts().first() {
        Some(tokio_postgres::config::Host::Tcp(h)) => h.clone(),
        #[cfg(unix)]
        Some(tokio_postgres::config::Host::Unix(p)) => p.display().to_string(),
        None => return Err(DatabaseUrlError::NoHost),
    };
    let db = parsed
        .get_dbname()
        .map(str::to_string)
        .ok_or(DatabaseUrlError::NoDatabase)?;
    let user = parsed
        .get_user()
        .map(str::to_string)
        .ok_or(DatabaseUrlError::NoUser)?;
    Ok(PoolConfig {
        host,
        port: parsed.get_ports().first().copied().unwrap_or(5432),
        user,
        db,
        password: parsed
            .get_password()
            .map(|p| Password::from(String::from_utf8_lossy(p).into_owned())),
        size,
        acquire_timeout: Duration::from_secs(2),
        // A connection string names a database of a service's own (the
        // console's, the identity service's), not a deployment's, so the
        // deployment's schema setting does not reach it.
        schema: crate::DEFAULT_SCHEMA.to_string(),
        tls,
    })
}

/// `cfg`, read from the connection string in the secret setting `name`, with
/// its password read from the setting's file again when the server refuses
/// it. Only the password follows the file: another host, database or user in
/// it waits for a restart. A setting not in the file form has no password to
/// read again. Either way a TLS refusal now names the setting.
pub fn follow_password(
    cfg: PoolConfig,
    name: &'static str,
    get: &dyn Fn(&str) -> Option<String>,
) -> PoolConfig {
    let read = ordo_env::secret_again_from(name, get).map(|read| {
        move || {
            parse_database_url(&read().map_err(|e| e.to_string())?, 1)
                .map_err(|e| format!("what it holds {e}"))?
                .password
                .map(|p| p.reveal().to_string())
                .ok_or_else(|| "the connection string in it has no password".to_string())
        }
    });
    PoolConfig {
        password: cfg
            .password
            .map(|p| p.followed(format!("{name}_FILE"), read)),
        tls: PgTls {
            set_in: Some(name),
            ..cfg.tls
        },
        ..cfg
    }
}

/// Whether two settings name the same database: the same name, on the same
/// host and port. A loopback host is one host whatever it is called.
pub fn same_database(a_db: &str, a_host: &str, a_port: u16, b: &PoolConfig) -> bool {
    a_db.trim() == b.db && same_host(a_host, &b.host) && a_port == b.port
}

/// Whether `host` is this machine's own loopback address.
fn loopback(host: &str) -> bool {
    let h = host.trim().trim_end_matches('/');
    h.eq_ignore_ascii_case("localhost") || matches!(h, "127.0.0.1" | "::1" | "[::1]")
}

fn same_host(a: &str, b: &str) -> bool {
    fn norm(h: &str) -> String {
        let h = h.trim().trim_end_matches('/').to_ascii_lowercase();
        match loopback(&h) {
            true => "loopback".to_string(),
            false => h,
        }
    }
    norm(a) == norm(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_connection_string_says_its_own_sslmode_and_root() {
        let tls = |mode, root: Option<&str>| PgTls {
            mode: Some(mode),
            root: root.map(RootCert::parse),
            ..PgTls::default()
        };
        for (text, want) in [
            ("postgres://u:p@db/x", PgTls::default()),
            (
                "postgres://u:p@db/x?sslmode=require",
                tls(SslMode::Require, None),
            ),
            (
                "postgresql://u:p%3F@db/x?sslrootcert=%2Fetc%2Fca.pem&connect_timeout=3&sslmode=verify-full",
                tls(SslMode::VerifyFull, Some("/etc/ca.pem")),
            ),
            (
                "host=db user=u dbname=x sslmode = 'verify-ca' sslrootcert='/a b/c\\'s.pem' password='p w'",
                tls(SslMode::VerifyCa, Some("/a b/c's.pem")),
            ),
            (
                "sslmode=disable host=db user=u dbname=x",
                tls(SslMode::Disable, None),
            ),
            (
                "postgres://u@db/x?sslmode=verify-full&sslrootcert=system",
                tls(SslMode::VerifyFull, Some("system")),
            ),
        ] {
            let c = parse_database_url(text, 1).unwrap_or_else(|e| panic!("{text}: {e}"));
            assert_eq!(c.tls, want, "{text}");
            assert_eq!((c.host.as_str(), c.db.as_str()), ("db", "x"), "{text}");
        }
        let c = parse_database_url("sslmode=require host=db user=u dbname=x password='p w'", 1);
        assert_eq!(c.unwrap().password, Some("p w".into()));
        let e = parse_database_url("postgres://u@db/x?sslmode=on", 1).unwrap_err();
        assert!(e.to_string().contains("verify-full"), "{e}");
        let c = parse_database_url("postgres://u@db/x?channel_binding=require", 1).unwrap();
        assert_eq!(c.tls.channel_binding, Some(ChannelBinding::Require));
        // What the driver refused before, it still refuses.
        assert!(matches!(
            parse_database_url("postgres://u@db/x?sslcert=a", 1),
            Err(DatabaseUrlError::NotAConnectionString(_))
        ));
    }

    #[test]
    fn both_forms_read_and_each_gap_is_named() {
        let a = parse_database_url("postgres://svc:pw@db:5433/ordo_x", 3).unwrap();
        assert_eq!(
            (a.host.as_str(), a.port, a.user.as_str(), a.db.as_str()),
            ("db", 5433, "svc", "ordo_x")
        );
        assert_eq!(a.password, Some("pw".into()));
        let b = parse_database_url("host=/tmp user=svc dbname=x", 3).unwrap();
        assert_eq!((b.host.as_str(), b.port), ("/tmp", 5432));
        assert!(matches!(
            parse_database_url("host=/tmp user=svc", 1),
            Err(DatabaseUrlError::NoDatabase)
        ));
        assert!(matches!(
            parse_database_url("host=/tmp dbname=x", 1),
            Err(DatabaseUrlError::NoUser)
        ));
        assert!(matches!(
            parse_database_url("user=svc dbname=x", 1),
            Err(DatabaseUrlError::NoHost)
        ));
        assert!(same_database("ordo_x", "db", 5433, &a));
        assert!(!same_database("ordo_x", "db", 5432, &a));
        let local = parse_database_url("postgres://svc@localhost/x", 1).unwrap();
        assert!(same_database("x", "127.0.0.1", 5432, &local));
    }
}
