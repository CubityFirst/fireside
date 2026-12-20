//! Self-signed server certificate, generated once and persisted.
//!
//! Clients don't use certificate authorities. They pin the certificate's SHA-256 fingerprint,
//! which travels inside the invite link (`fireside://host:port?fp=...`).

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use sha2::{Digest, Sha256};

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

pub fn quic_server_config(tls: &ServerTls) -> anyhow::Result<quinn::ServerConfig> {
    // ring builds anywhere with just a C compiler. rustls now prefers aws-lc-rs for its
    // post-quantum key exchange; switching is a follow-up (it needs extra build tooling on Windows).
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut crypto = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_no_client_auth()
        .with_single_cert(vec![tls.cert.clone()], tls.key.clone_key())?;
    crypto.alpn_protocols = vec![fireside_proto::ALPN.to_vec()];
    let crypto = quinn::crypto::rustls::QuicServerConfig::try_from(crypto)?;

    let mut transport = quinn::TransportConfig::default();
    transport
        .keep_alive_interval(Some(Duration::from_secs(10)))
        .max_idle_timeout(Some(Duration::from_secs(30).try_into()?));

    let mut config = quinn::ServerConfig::with_crypto(Arc::new(crypto));
    config.transport_config(Arc::new(transport));
    Ok(config)
}
