//! What an outgoing connection's handshake agrees on, against a real rustls
//! server whose key exchange groups each test chooses.

use std::sync::Arc;

use ordo_egress::tls::{self, KeyExchange};
use rustls::crypto::aws_lc_rs::{default_provider, kx_group};
use rustls::crypto::{CryptoProvider, SupportedKxGroup};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::{NamedGroup, RootCertStore, SupportedProtocolVersion};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_rustls::{TlsAcceptor, TlsConnector};

const CA: &[u8] = include_bytes!("fixture/ca.der");
const LEAF: &[u8] = include_bytes!("fixture/leaf.der");
const LEAF_KEY: &[u8] = include_bytes!("fixture/leaf-key.der");
const NAME: &str = "egress.test.invalid";

type Groups = Vec<&'static dyn SupportedKxGroup>;

fn roots() -> RootCertStore {
    let mut r = RootCertStore::empty();
    r.add(CertificateDer::from(CA.to_vec())).expect("anchor");
    r
}

/// The group a client offering `kx` and a server with `groups` agree on,
/// after one byte has crossed each way.
async fn agreed(
    kx: KeyExchange,
    groups: Groups,
    versions: &[&'static SupportedProtocolVersion],
) -> NamedGroup {
    let provider = CryptoProvider {
        kx_groups: groups,
        ..default_provider()
    };
    let server = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(versions)
        .expect("versions")
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(LEAF.to_vec())],
            PrivateKeyDer::try_from(LEAF_KEY.to_vec()).expect("pkcs8 key"),
        )
        .expect("server config");
    let (near, far) = tokio::io::duplex(64 * 1024);
    let served = tokio::spawn(async move {
        let mut s = TlsAcceptor::from(Arc::new(server)).accept(far).await?;
        let b = s.read_u8().await?;
        s.write_u8(b + 1).await?;
        s.flush().await
    });
    let client = tls::client_builder_for(kx)
        .with_root_certificates(roots())
        .with_no_client_auth();
    let mut c = TlsConnector::from(Arc::new(client))
        .connect(ServerName::try_from(NAME).unwrap(), near)
        .await
        .expect("the handshake completes");
    c.write_u8(1).await.unwrap();
    c.flush().await.unwrap();
    assert_eq!(c.read_u8().await.unwrap(), 2);
    served.await.unwrap().expect("the server's side");
    let (_, session) = c.get_ref();
    session
        .negotiated_key_exchange_group()
        .expect("a group")
        .name()
}

fn classical() -> Groups {
    vec![kx_group::X25519, kx_group::SECP256R1, kx_group::SECP384R1]
}

/// The server picks among the classical groups, so a test says only that.
fn is_classical(g: NamedGroup) -> bool {
    classical().iter().any(|c| c.name() == g)
}

fn with(first: &'static dyn SupportedKxGroup) -> Groups {
    let mut g = vec![first];
    g.extend(classical());
    g
}

#[tokio::test]
async fn a_server_with_the_hybrid_gets_it_by_default() {
    let got = agreed(
        KeyExchange::default(),
        with(kx_group::X25519MLKEM768),
        rustls::DEFAULT_VERSIONS,
    )
    .await;
    assert_eq!(got, NamedGroup::X25519MLKEM768);
}

#[tokio::test]
async fn a_server_without_post_quantum_groups_still_connects() {
    for kx in KeyExchange::ALL {
        for group in classical() {
            let got = agreed(kx, vec![group], rustls::DEFAULT_VERSIONS).await;
            assert_eq!(got, group.name(), "{kx:?}");
        }
        // TLS 1.2 has no post-quantum group at all.
        let got = agreed(
            kx,
            with(kx_group::X25519MLKEM768),
            &[&rustls::version::TLS12],
        )
        .await;
        assert!(is_classical(got), "{kx:?}: {got:?}");
    }
}

#[tokio::test]
async fn classical_offers_no_post_quantum_group() {
    let got = agreed(
        KeyExchange::Classical,
        with(kx_group::X25519MLKEM768),
        rustls::DEFAULT_VERSIONS,
    )
    .await;
    assert!(is_classical(got), "{got:?}");
}

#[tokio::test]
async fn the_larger_hybrid_is_used_when_chosen_and_falls_back_to_768() {
    let v = rustls::DEFAULT_VERSIONS;
    let big = agreed(
        KeyExchange::Hybrid1024,
        with(kx_group::SECP384R1MLKEM1024),
        v,
    )
    .await;
    assert_eq!(big, NamedGroup::secp384r1MLKEM1024);
    let small = agreed(KeyExchange::Hybrid1024, vec![kx_group::X25519MLKEM768], v).await;
    assert_eq!(small, NamedGroup::X25519MLKEM768);
}
