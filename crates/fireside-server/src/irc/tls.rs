//! TLS for the IRC port.
//!
//! IRC clients check certificates the normal way (a CA and the host name), unlike Fireside
//! clients, which pin a fingerprint. So this is a separate certificate from the QUIC one: either
//! one the operator points at (e.g. Let's Encrypt), or a self-signed one for the public host
//! name that people pin by fingerprint in their client.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, bail};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use sha2::{Digest, Sha256};
use tokio_rustls::TlsAcceptor;

use crate::config::IrcConfig;

pub fn acceptor(config: &IrcConfig, data: &Path, host: Option<String>) -> anyhow::Result<TlsAcceptor> {
    let resolve = |p: &PathBuf| if p.is_absolute() { p.clone() } else { data.join(p) };
    let (cert_path, key_path) = match (&config.tls_cert, &config.tls_key) {
        (Some(cert), Some(key)) => (resolve(cert), resolve(key)),
        (None, None) => self_signed(data, host)?,
        _ => bail!("set both irc.tls_cert and irc.tls_key in config.toml, or neither"),
    };
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(&cert_path)
        .and_then(Iterator::collect)
        .map_err(|e| anyhow::anyhow!("reading {}: {e:?}", cert_path.display()))?;
    let Some(first) = certs.first() else { bail!("no certificate in {}", cert_path.display()) };
    let key = PrivateKeyDer::from_pem_file(&key_path)
        .map_err(|e| anyhow::anyhow!("reading {}: {e:?}", key_path.display()))?;
    tracing::info!("IRC certificate SHA-256 fingerprint: {}", hex::encode(Sha256::digest(first)));

    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .context("IRC certificate and key don't match")?;
    Ok(TlsAcceptor::from(Arc::new(tls)))
}

/// `irc-cert.pem` and `irc-key.pem` in the data directory, made on first use.
fn self_signed(data: &Path, host: Option<String>) -> anyhow::Result<(PathBuf, PathBuf)> {
    let cert_path = data.join("irc-cert.pem");
    let key_path = data.join("irc-key.pem");
    if cert_path.exists() && key_path.exists() {
        return Ok((cert_path, key_path));
    }
    let host = host.unwrap_or_else(|| "localhost".to_owned());
    let generated = rcgen::generate_simple_self_signed(vec![host.clone()]).context("generating IRC certificate")?;
    std::fs::write(&cert_path, generated.cert.pem())?;
    write_private(&key_path, generated.signing_key.serialize_pem().as_bytes())?;
    tracing::info!(
        "generated a self-signed IRC certificate for '{host}' in {}. IRC clients will need to trust its \
         fingerprint, or set irc.tls_cert and irc.tls_key to a real certificate",
        data.display()
    );
    Ok((cert_path, key_path))
}

fn write_private(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path)?;
        file.write_all(bytes)?;
    }
    #[cfg(not(unix))]
    std::fs::write(path, bytes)?;
    Ok(())
}
