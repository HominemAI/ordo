//! TLS to a real Postgres 18 that `scripts/ci-pg-tls.sh` starts. It allows
//! one key exchange group, X25519MLKEM768, so every encrypted connection here
//! agreed on the post-quantum hybrid. Skipped without that server; CI sets
//! ORDO_REQUIRE_PG_TLS_TESTS, which makes a skip a failure.
//!
//! What each mode checks, and `prefer` against a server without TLS, are
//! tested in `src/tls.rs` with a stand-in.

use std::time::Duration;

use ordo_pool::tls::{PgTls, RootCert, SslMode};
use ordo_pool::{Pool, PoolConfig, PoolError};
use tokio_postgres::config::ChannelBinding;

fn server(tls: PgTls) -> Option<PoolConfig> {
    let var = |k: &str| std::env::var(k).ok();
    let (Some(host), Some(port)) = (var("ORDO_TEST_PG_TLS_HOST"), var("ORDO_TEST_PG_TLS_PORT"))
    else {
        assert!(
            var("ORDO_REQUIRE_PG_TLS_TESTS").is_none(),
            "ORDO_REQUIRE_PG_TLS_TESTS is set and ORDO_TEST_PG_TLS_HOST, _PORT are not"
        );
        eprintln!("SKIPPED: no Postgres with TLS (scripts/ci-pg-tls.sh)");
        return None;
    };
    Some(PoolConfig {
        host,
        port: port.parse().expect("a port"),
        user: "ordo".into(),
        db: "postgres".into(),
        password: Some("ordo".into()),
        size: 2,
        acquire_timeout: Duration::from_secs(10),
        schema: "public".into(),
        tls,
    })
}

fn with(mode: SslMode, root: bool) -> PgTls {
    // Empty without the server, and then nothing reads it.
    let file = || std::env::var("ORDO_TEST_PG_TLS_ROOT").unwrap_or_default();
    PgTls {
        mode: Some(mode),
        root: root.then(|| RootCert::File(file().into())),
        ..PgTls::default()
    }
}

/// What Postgres says of the connection it is asked on.
const MINE: &str = "SELECT ssl, version FROM pg_stat_ssl WHERE pid = pg_backend_pid()";

#[tokio::test]
async fn every_kind_of_connection_is_encrypted_with_the_hybrid() {
    for tls in [
        with(SslMode::VerifyFull, true),
        with(SslMode::VerifyCa, true),
        with(SslMode::Require, false),
        PgTls::default(),
        // SCRAM bound to this TLS connection.
        PgTls {
            channel_binding: Some(ChannelBinding::Require),
            ..with(SslMode::VerifyFull, true)
        },
    ] {
        let Some(cfg) = server(tls.clone()) else {
            return;
        };
        let pool = Pool::connect_without_ddl(cfg.clone())
            .await
            .unwrap_or_else(|e| panic!("{tls:?}: {e}"));
        let said = pool.rows(MINE).await.expect("rows");
        let want = vec![vec![Some("t".to_string()), Some("TLSv1.3".to_string())]];
        assert_eq!(said, want, "{tls:?}");
        assert_eq!(cfg.encrypted(), Some(true));
    }

    // A listener's own connection, and a cancel's.
    let cfg = server(with(SslMode::VerifyFull, true)).expect("the server");
    let (_listener, _heard) = ordo_pool::jobs::listen(&cfg, &["a_channel"])
        .await
        .expect("listens over TLS");
    let pool = Pool::connect_without_ddl(cfg).await.expect("connects");
    let all = pool
        .rows("SELECT bool_and(ssl)::text FROM pg_stat_ssl JOIN pg_stat_activity USING (pid) WHERE usename = 'ordo' AND client_addr IS NOT NULL")
        .await
        .expect("rows");
    assert_eq!(all, vec![vec![Some("true".to_string())]]);
    let tx = pool.begin().await.expect("begins");
    let cancel = tx.canceller();
    let (slept, sent) = tokio::join!(tx.rows("SELECT pg_sleep(60)"), async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        cancel.cancel().await
    });
    sent.expect("the cancel is sent over TLS");
    assert!(
        matches!(slept, Err(PoolError::StatementTimeout(_))),
        "{slept:?}"
    );
}

#[tokio::test]
async fn a_server_no_trusted_root_vouches_for_is_refused() {
    let Some(cfg) = server(with(SslMode::VerifyFull, false)) else {
        return;
    };
    let e = match Pool::connect_without_ddl(cfg).await {
        Ok(_) => panic!("the public roots do not vouch for this server"),
        Err(e) => e.to_string(),
    };
    assert!(
        e.contains("UnknownIssuer") && e.contains("ORDO_PG_SSLROOTCERT"),
        "{e}"
    );
}
