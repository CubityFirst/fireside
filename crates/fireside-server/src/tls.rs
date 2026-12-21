//! Self-signed server certificate, generated once and persisted.
//!
//! Clients don't use certificate authorities. They pin the certificate's SHA-256 fingerprint,
//! which travels inside the invite link (`fireside://host:port?fp=...`). Browsers get short-lived
//! certificates of their own (see [`crate::web::certs`]).

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use sha2::{Digest, Sha256};

use crate::web::certs::WebCerts;

pub struct ServerTls {
    pub cert: CertificateDer<'static>,
    pub key: PrivateKeyDer<'static>,
    /// Lowercase hex SHA-256 of the certificate DER.
    pub fingerprint: String,
}

pub fn load_or_create(dir: &Path) -> anyhow::Result<ServerTls> {
    let cert_path = dir.join("cert.der");
    let key_path = dir.join("key.der");
    let (cert, key) = if cert_path.exists() && key_path.exists() {
        (std::fs::read(&cert_path)?, std::fs::read(&key_path)?)
    } else {
        let generated = rcgen::generate_simple_self_signed(vec![fireside_proto::TLS_SERVER_NAME.to_owned()])
            .context("generating certificate")?;
        let cert = generated.cert.der().to_vec();
        let key = generated.signing_key.serialize_der();
        std::fs::write(&cert_path, &cert)?;
        std::fs::write(&key_path, &key)?;
        tracing::info!("generated a new server certificate in {}", dir.display());
        (cert, key)
    };
    let fingerprint = hex::encode(Sha256::digest(&cert));
    Ok(ServerTls {
        cert: CertificateDer::from(cert),
        key: PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key)),
        fingerprint,
    })
}

/// The crypto provider for every TLS config on the server.
pub fn provider() -> Arc<CryptoProvider> {
    // ring builds anywhere with just a C compiler. rustls now prefers aws-lc-rs for its
    // post-quantum key exchange; switching is a follow-up (it needs extra build tooling on Windows).
    #[allow(deprecated)]
    Arc::new(rustls::crypto::ring::default_provider())
}

/// One QUIC endpoint serves both kinds of client, told apart by ALPN. The app offers
/// [`fireside_proto::ALPN`] and gets the pinned self-signed certificate. A browser offers HTTP/3
/// and gets the current short-lived WebTransport certificate.
pub fn quic_server_config(tls: &ServerTls, web: Option<&WebCerts>) -> anyhow::Result<quinn::ServerConfig> {
    let provider = provider();
    let pinned = CertifiedKey::from_der(vec![tls.cert.clone()], tls.key.clone_key(), &provider)
        .context("loading the server key")?;
    let pinned = Arc::new(pinned);
    let resolver = ByAlpn { pinned, web: web.cloned() };
    let mut crypto = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(resolver));
    // The legacy protocol is only accepted to tell old clients to update (see conn.rs).
    crypto.alpn_protocols = vec![fireside_proto::ALPN.to_vec(), fireside_proto::LEGACY_ALPN.to_vec()];
    if web.is_some() {
        crypto.alpn_protocols.push(fireside_proto::H3_ALPN.to_vec());
    }
    let crypto = quinn::crypto::rustls::QuicServerConfig::try_from(crypto)?;

    let mut transport = quinn::TransportConfig::default();
    transport
        .keep_alive_interval(Some(Duration::from_secs(10)))
        .max_idle_timeout(Some(Duration::from_secs(30).try_into()?));

    let mut config = quinn::ServerConfig::with_crypto(Arc::new(crypto));
    config.transport_config(Arc::new(transport));
    Ok(config)
}

/// Chooses a certificate by the protocol the client wants.
struct ByAlpn {
    pinned: Arc<CertifiedKey>,
    web: Option<WebCerts>,
}

impl std::fmt::Debug for ByAlpn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ByAlpn").field("web", &self.web.is_some()).finish_non_exhaustive()
    }
}

impl ResolvesServerCert for ByAlpn {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        let offers = |protocol: &[u8]| hello.alpn().is_some_and(|mut offered| offered.any(|p| p == protocol));
        let browser = offers(fireside_proto::H3_ALPN) && !offers(fireside_proto::ALPN);
        match &self.web {
            Some(web) if browser => Some(web.current()),
            _ => Some(self.pinned.clone()),
        }
    }
}
