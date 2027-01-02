//! The one place an outgoing TLS client configuration is built.
//!
//! Every outgoing TLS connection starts from [`client_builder`] or
//! [`web_pki_client`]: deliveries, `fetch` and mail in this crate, the door
//! client, blob storage and Postgres. So the key exchange groups, the crypto
//! provider and the public root program are decided once.
//!
//! The provider is named in each configuration. rustls's process default is
//! never installed or read, so no crate can change what another one gets.
//!
//! # Key exchange
//!
//! [`KeyExchange`] says which groups are offered and in what order. All of
//! them offer the classical groups, so a server without post-quantum support
//! still connects. A post-quantum group needs TLS 1.3; a TLS 1.2 server is
//! reached with a classical group.
//!
//! This crate reads no environment. The process that starts reads
//! [`KEY_EXCHANGE_ENV`] and hands the text to [`install`].

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, OnceLock};

use rustls::client::WantsClientCert;
use rustls::crypto::aws_lc_rs::{self, kx_group};
use rustls::crypto::{CryptoProvider, SupportedKxGroup};
use rustls::{ClientConfig, ConfigBuilder, RootCertStore, WantsVerifier};

/// The setting that says which key exchange groups are offered.
pub const KEY_EXCHANGE_ENV: &str = "ORDO_TLS_KEY_EXCHANGE";

/// Which key exchange groups an outgoing connection offers, preferred first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum KeyExchange {
    /// `hybrid-768`: X25519 with ML-KEM-768 first, then the classical groups.
    #[default]
    Hybrid768,
    /// `hybrid-1024`: P-384 with ML-KEM-1024 first, then
    /// [`KeyExchange::Hybrid768`]'s groups.
    Hybrid1024,
    /// `classical`: no post-quantum group at all. For a server or a network
    /// device that mishandles the larger first message.
    Classical,
}

impl KeyExchange {
    pub const ALL: [KeyExchange; 3] = [
        KeyExchange::Hybrid768,
        KeyExchange::Hybrid1024,
        KeyExchange::Classical,
    ];

    /// The word the setting takes.
    pub fn word(self) -> &'static str {
        match self {
            KeyExchange::Hybrid768 => "hybrid-768",
            KeyExchange::Hybrid1024 => "hybrid-1024",
            KeyExchange::Classical => "classical",
        }
    }

    /// Read the setting. Unset or blank is the default. The refusal names
    /// the accepted words, for the caller to print after the setting's name.
    pub fn parse(raw: Option<&str>) -> Result<KeyExchange, String> {
        let Some(v) = raw.map(str::trim).filter(|v| !v.is_empty()) else {
            return Ok(KeyExchange::default());
        };
        KeyExchange::ALL
            .into_iter()
            .find(|k| k.word().eq_ignore_ascii_case(v))
            .ok_or_else(|| {
                format!(
                    "`{v}` is not one of {}; unset it for the default, {}",
                    KeyExchange::ALL.map(KeyExchange::word).join(", "),
                    KeyExchange::default().word()
                )
            })
    }

    /// The groups offered, preferred first.
    pub fn groups(self) -> Vec<&'static dyn SupportedKxGroup> {
        let mut out: Vec<&'static dyn SupportedKxGroup> = match self {
            KeyExchange::Hybrid768 => vec![kx_group::X25519MLKEM768],
            KeyExchange::Hybrid1024 => vec![kx_group::SECP384R1MLKEM1024, kx_group::X25519MLKEM768],
            KeyExchange::Classical => vec![],
        };
        out.extend([kx_group::X25519, kx_group::SECP256R1, kx_group::SECP384R1]);
        out
    }

    fn provider(self) -> Arc<CryptoProvider> {
        Arc::new(CryptoProvider {
            kx_groups: self.groups(),
            ..aws_lc_rs::default_provider()
        })
    }
}

static INSTALLED: AtomicU8 = AtomicU8::new(0);

/// Set what every configuration built from now on offers, from the text of
/// [`KEY_EXCHANGE_ENV`]. Called once as a process starts, before it dials.
pub fn install(raw: Option<&str>) -> Result<KeyExchange, String> {
    let chosen = KeyExchange::parse(raw)?;
    let at = KeyExchange::ALL.iter().position(|k| *k == chosen);
    INSTALLED.store(at.unwrap_or(0) as u8, Ordering::Release);
    Ok(chosen)
}

/// What this process offers: the value given to [`install`], else the default.
pub fn installed() -> KeyExchange {
    KeyExchange::ALL[INSTALLED.load(Ordering::Acquire) as usize]
}

/// A client configuration with this process's key exchange, still to be told
/// which certificates it trusts.
pub fn client_builder() -> ConfigBuilder<ClientConfig, WantsVerifier> {
    client_builder_for(installed())
}

/// [`client_builder`] with the key exchange named.
pub fn client_builder_for(kx: KeyExchange) -> ConfigBuilder<ClientConfig, WantsVerifier> {
    // The default versions are 1.2 and 1.3, the only two rustls has. The
    // provider has suites for both, so this cannot fail.
    ClientConfig::builder_with_provider(kx.provider())
        .with_safe_default_protocol_versions()
        .expect("the provider has cipher suites for TLS 1.2 and 1.3")
}

/// A client configuration that trusts `roots` and sends no certificate.
pub fn client_config(roots: RootCertStore) -> Arc<ClientConfig> {
    finish(client_builder().with_root_certificates(roots))
}

fn finish(b: ConfigBuilder<ClientConfig, WantsClientCert>) -> Arc<ClientConfig> {
    Arc::new(b.with_no_client_auth())
}

/// Mozilla's root program, via `webpki-roots`.
pub fn web_pki_roots() -> RootCertStore {
    let mut store = RootCertStore::empty();
    store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    store
}

/// The configuration for a server the public root program vouches for. Built
/// once for each [`KeyExchange`] and shared.
pub fn web_pki_client() -> Arc<ClientConfig> {
    static BUILT: [OnceLock<Arc<ClientConfig>>; 3] = [const { OnceLock::new() }; 3];
    let kx = installed();
    let at = KeyExchange::ALL.iter().position(|k| *k == kx).unwrap_or(0);
    BUILT[at]
        .get_or_init(|| finish(client_builder_for(kx).with_root_certificates(web_pki_roots())))
        .clone()
}

/// Add each `CERTIFICATE` block of `pem` to `store`. Refuses text that holds
/// no certificate, or one that is not a usable trust anchor, so a wrong file
/// is a refusal and never a silent no-op.
pub fn add_pem(store: &mut RootCertStore, pem: &[u8]) -> Result<(), String> {
    use rustls::pki_types::pem::PemObject;
    let mut added = 0usize;
    for cert in rustls::pki_types::CertificateDer::pem_slice_iter(pem) {
        let cert = cert.map_err(|e| format!("not PEM certificate text: {e}"))?;
        store
            .add(cert)
            .map_err(|e| format!("not a usable trust anchor: {e}"))?;
        added += 1;
    }
    if added == 0 {
        return Err("holds no PEM CERTIFICATE block".into());
    }
    Ok(())
}

/// A server for a test on loopback, with one DER certificate and its PKCS#8
/// key. Ordo itself serves plain HTTP, so no build of a deployment has it.
#[cfg(feature = "test-pin")]
pub fn acceptor_for_tests(leaf: &[u8], key: &[u8]) -> tokio_rustls::TlsAcceptor {
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};
    let cfg = rustls::ServerConfig::builder_with_provider(KeyExchange::default().provider())
        .with_safe_default_protocol_versions()
        .expect("the provider has cipher suites for TLS 1.2 and 1.3")
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(leaf.to_vec())],
            PrivateKeyDer::try_from(key.to_vec()).expect("a PKCS#8 key"),
        )
        .expect("the key fits the certificate");
    Arc::new(cfg).into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::NamedGroup;

    fn names(kx: KeyExchange) -> Vec<NamedGroup> {
        client_builder_for(kx)
            .with_root_certificates(RootCertStore::empty())
            .with_no_client_auth()
            .crypto_provider()
            .kx_groups
            .iter()
            .map(|g| g.name())
            .collect()
    }

    #[test]
    fn the_hybrid_is_first_and_the_classical_groups_stay() {
        let classical = [
            NamedGroup::X25519,
            NamedGroup::secp256r1,
            NamedGroup::secp384r1,
        ];
        assert_eq!(names(KeyExchange::Classical), classical);
        let h768 = names(KeyExchange::default());
        assert_eq!(h768[0], NamedGroup::X25519MLKEM768);
        assert_eq!(h768[1..], classical);
        let h1024 = names(KeyExchange::Hybrid1024);
        assert_eq!(h1024[0], NamedGroup::secp384r1MLKEM1024);
        assert_eq!(h1024[1..], h768);
    }

    #[test]
    fn the_setting_reads_its_words_and_a_refusal_lists_them() {
        assert_eq!(KeyExchange::parse(None), Ok(KeyExchange::Hybrid768));
        assert_eq!(KeyExchange::parse(Some(" ")), Ok(KeyExchange::Hybrid768));
        for k in KeyExchange::ALL {
            assert_eq!(KeyExchange::parse(Some(k.word())), Ok(k));
        }
        assert_eq!(
            KeyExchange::parse(Some(" Classical ")),
            Ok(KeyExchange::Classical)
        );
        let e = KeyExchange::parse(Some("off")).unwrap_err();
        assert!(e.contains("`off`"), "{e}");
        assert!(e.contains("hybrid-768, hybrid-1024, classical"), "{e}");
    }
}
