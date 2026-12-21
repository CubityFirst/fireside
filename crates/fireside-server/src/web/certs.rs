//! Short-lived certificates for WebTransport, checked by hash instead of by a certificate
//! authority.
//!
//! The site itself sits behind an HTTPS proxy such as a Cloudflare tunnel, but a proxy like that
//! can't carry WebTransport, so browsers reach the server's UDP port directly. Rather than a
//! CA-issued certificate for that, the server makes its own and publishes its SHA-256 in
//! `/api/info`, which browsers fetch over the proxy's HTTPS. The page then passes the hash to
//! `new WebTransport(url, { serverCertificateHashes })`.
//!
//! Browsers only take such a certificate if it's ECDSA and valid for at most 14 days, so a fresh
//! one is made every [`ROTATE_EVERY`]. `/api/info` lists the next one too, so a page that fetched
//! the hashes just before a switch still connects just after it.

use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::Context;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::sign::CertifiedKey;
use sha2::{Digest, Sha256};
use time::OffsetDateTime;

use crate::tls;

/// How long a certificate is valid. Browsers refuse more than 14 days.
const LIFETIME: Duration = Duration::from_secs(13 * 24 * 3600);
/// How far back a certificate's validity starts, for clocks running a little behind.
const BACKDATE: Duration = Duration::from_secs(3600);
/// How often the presented certificate changes. The next one is made at the previous switch, so
/// by the time it's retired it has `LIFETIME - 2 * ROTATE_EVERY` left.
const ROTATE_EVERY: Duration = Duration::from_secs(6 * 24 * 3600);

/// The certificate browsers get, plus the one that replaces it.
#[derive(Clone)]
pub struct WebCerts {
    inner: Arc<RwLock<Pair>>,
    /// Host name or IP put in each certificate.
    host: String,
}

struct Pair {
    current: Cert,
    next: Cert,
}

struct Cert {
    key: Arc<CertifiedKey>,
    /// Lowercase hex SHA-256 of the certificate DER.
    hash: String,
}

impl WebCerts {
    /// Makes the first two certificates and switches to a fresh one every [`ROTATE_EVERY`].
    pub fn start(host: &str) -> anyhow::Result<Self> {
        let host = host.to_owned();
        let pair = Pair { current: generate(&host)?, next: generate(&host)? };
        let certs = Self { inner: Arc::new(RwLock::new(pair)), host };
        let rotating = certs.clone();
        tokio::spawn(async move {
            let mut ticks = tokio::time::interval(ROTATE_EVERY);
            // The first tick is immediate.
            ticks.tick().await;
            loop {
                ticks.tick().await;
                if let Err(e) = rotating.rotate() {
                    tracing::error!("couldn't make a new WebTransport certificate: {e:#}");
                }
            }
        });
        Ok(certs)
    }

    fn rotate(&self) -> anyhow::Result<()> {
        let fresh = generate(&self.host)?;
        let mut pair = self.inner.write().unwrap();
        let next = std::mem::replace(&mut pair.next, fresh);
        pair.current = next;
        tracing::info!("switched to a new WebTransport certificate ({})", pair.current.hash);
        Ok(())
    }

    /// The certificate to present right now.
    pub fn current(&self) -> Arc<CertifiedKey> {
        self.inner.read().unwrap().current.key.clone()
    }

    /// Hex SHA-256 of the current and next certificate, for `serverCertificateHashes`.
    pub fn hashes(&self) -> [String; 2] {
        let pair = self.inner.read().unwrap();
        [pair.current.hash.clone(), pair.next.hash.clone()]
    }
}

fn generate(host: &str) -> anyhow::Result<Cert> {
    let key_pair = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).context("making a key")?;
    let mut params = rcgen::CertificateParams::new(vec![host.to_owned()]).context("certificate name")?;
    let now = OffsetDateTime::now_utc();
    params.not_before = now - BACKDATE;
    params.not_after = now + LIFETIME;
    let cert = params.self_signed(&key_pair).context("signing the certificate")?;
    let der = CertificateDer::from(cert.der().to_vec());
    let hash = hex::encode(Sha256::digest(&der));
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_pair.serialize_der()));
    let signing_key = tls::provider().key_provider.load_private_key(key).context("loading the key")?;
    Ok(Cert { key: Arc::new(CertifiedKey::new(vec![der], signing_key)), hash })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browsers_accept_the_validity_period() {
        // Hash-checked certificates must be valid for no more than 14 days in total.
        assert!(LIFETIME + BACKDATE <= Duration::from_secs(14 * 24 * 3600));
        // The next certificate is still valid for a whole period when it takes over.
        assert!(LIFETIME > ROTATE_EVERY * 2);
    }

    #[tokio::test]
    async fn rotation_promotes_the_published_next_certificate() {
        let certs = WebCerts::start("fireside.example.com").unwrap();
        let [current, next] = certs.hashes();
        assert_ne!(current, next);
        assert_eq!(hex::encode(Sha256::digest(&certs.current().cert[0])), current);
        certs.rotate().unwrap();
        let [now_current, now_next] = certs.hashes();
        assert_eq!(now_current, next);
        assert_ne!(now_next, next);
        assert_eq!(hex::encode(Sha256::digest(&certs.current().cert[0])), next);
    }

    #[test]
    fn ip_addresses_make_certificates_too() {
        generate("203.0.113.7").unwrap();
        generate("::1").unwrap();
    }
}
