//! TeamSpeak-style identities.
//!
//! There are no accounts and no central login. Each user owns an **identity**: an ed25519 keypair
//! generated on their machine, plus a proof-of-work **counter**.
//!
//! - The **UID** is derived from the public key, so it's the same on every server. Servers key
//!   permissions and groups on it.
//! - The **security level** is the number of leading zero bits in
//!   `SHA-256(DOMAIN || public_key || counter)`. Raising it costs CPU time, so a server can set a
//!   minimum level to make throwaway identities (ban evasion, spam) expensive. Each extra level
//!   doubles the expected work.
//! - Connecting proves ownership of the key by signing TLS session keying material (see
//!   [`Identity::sign_session`]). Signatures can't be replayed on another connection.
//! - An identity can be exported as a string and imported on another machine. Whoever holds the
//!   export *is* that user, so treat it like a password.

use std::fmt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Domain separation for the security-level hash.
const LEVEL_DOMAIN: &[u8] = b"fireside/identity/level/v1";
/// Domain separation for UID derivation.
const UID_DOMAIN: &[u8] = b"fireside/identity/uid/v1";
/// Domain separation for session-binding signatures.
const AUTH_DOMAIN: &[u8] = b"fireside/identity/auth/v1";
/// Prefix of the portable export string.
const EXPORT_PREFIX: &str = "fireside-identity:v1:";

/// Security level new identities are raised to. Matches TeamSpeak's default of 8 and takes
/// milliseconds to compute.
pub const DEFAULT_SECURITY_LEVEL: u8 = 8;

#[derive(Debug, thiserror::Error)]
pub enum IdentityError {
    #[error("couldn't read random bytes from the OS: {0}")]
    Random(String),
    #[error("not a Fireside identity export")]
    BadExport,
    #[error("invalid public key")]
    BadPublicKey,
    #[error("signature doesn't match")]
    BadSignature,
    #[error("identity file error: {0}")]
    Io(#[from] std::io::Error),
    #[error("identity file is malformed: {0}")]
    Parse(String),
}

/// A user's stable, public identifier: 20 bytes of `SHA-256(UID_DOMAIN || public_key)`, shown as
/// unpadded base64url (27 characters).
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Uid([u8; 20]);

impl Uid {
    pub fn from_public_key(key: &[u8; 32]) -> Self {
        let digest = Sha256::new().chain_update(UID_DOMAIN).chain_update(key).finalize();
        let mut out = [0u8; 20];
        out.copy_from_slice(&digest[..20]);
        Uid(out)
    }

    pub fn as_bytes(&self) -> &[u8; 20] {
        &self.0
    }

    pub fn parse(s: &str) -> Option<Self> {
        let bytes = URL_SAFE_NO_PAD.decode(s).ok()?;
        Some(Uid(bytes.try_into().ok()?))
    }

    /// First 8 characters, for compact display.
    pub fn short(&self) -> String {
        let mut s = self.to_string();
        s.truncate(8);
        s
    }
}

impl fmt::Display for Uid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&URL_SAFE_NO_PAD.encode(self.0))
    }
}

impl fmt::Debug for Uid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Uid({self})")
    }
}

/// Security level of `public_key` at `counter`: leading zero bits of the level hash.
pub fn security_level(public_key: &[u8; 32], counter: u64) -> u8 {
    let digest = Sha256::new()
        .chain_update(LEVEL_DOMAIN)
        .chain_update(public_key)
        .chain_update(counter.to_le_bytes())
        .finalize();
    let mut bits = 0u8;
    for byte in digest.iter() {
        if *byte == 0 {
            bits += 8;
        } else {
            bits += byte.leading_zeros() as u8;
            break;
        }
    }
    bits
}

/// The public half of an identity, as a server sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PublicIdentity {
    key: VerifyingKey,
    counter: u64,
}

impl PublicIdentity {
    pub fn new(public_key: &[u8; 32], counter: u64) -> Result<Self, IdentityError> {
        let key = VerifyingKey::from_bytes(public_key).map_err(|_| IdentityError::BadPublicKey)?;
        Ok(Self { key, counter })
    }

    pub fn public_key(&self) -> [u8; 32] {
        self.key.to_bytes()
    }

    pub fn uid(&self) -> Uid {
        Uid::from_public_key(&self.key.to_bytes())
    }

    pub fn counter(&self) -> u64 {
        self.counter
    }

    pub fn security_level(&self) -> u8 {
        security_level(&self.key.to_bytes(), self.counter)
    }

    /// Checks a signature made by [`Identity::sign_session`] over the same keying material.
    pub fn verify_session(&self, keying_material: &[u8], signature: &[u8]) -> Result<(), IdentityError> {
        let sig = Signature::from_slice(signature).map_err(|_| IdentityError::BadSignature)?;
        self.key.verify_strict(&session_message(keying_material), &sig).map_err(|_| IdentityError::BadSignature)
    }
}

/// A full identity, including the secret key. Lives only on the user's machine.
#[derive(Clone)]
pub struct Identity {
    key: SigningKey,
    counter: u64,
    /// Default nickname offered to servers. Servers may store their own per-UID nickname.
    pub nickname: String,
}

impl fmt::Debug for Identity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Identity")
            .field("uid", &self.uid())
            .field("security_level", &self.security_level())
            .field("nickname", &self.nickname)
            .finish_non_exhaustive()
    }
}

impl Identity {
    /// Generates a fresh keypair and raises it to [`DEFAULT_SECURITY_LEVEL`].
    pub fn generate(nickname: impl Into<String>) -> Result<Self, IdentityError> {
        let mut seed = [0u8; 32];
        getrandom::fill(&mut seed).map_err(|e| IdentityError::Random(e.to_string()))?;
        let mut id = Self { key: SigningKey::from_bytes(&seed), counter: 0, nickname: nickname.into() };
        id.improve_to(DEFAULT_SECURITY_LEVEL, &AtomicBool::new(false));
        Ok(id)
    }

    pub fn public(&self) -> PublicIdentity {
        PublicIdentity { key: self.key.verifying_key(), counter: self.counter }
    }

    pub fn public_key(&self) -> [u8; 32] {
        self.key.verifying_key().to_bytes()
    }

    pub fn uid(&self) -> Uid {
        Uid::from_public_key(&self.public_key())
    }

    pub fn counter(&self) -> u64 {
        self.counter
    }

    pub fn security_level(&self) -> u8 {
        security_level(&self.public_key(), self.counter)
    }

    /// Searches counters upward until the level reaches `target` or `stop` is set. Keeps the
    /// counter only if it improves the level, so cancelling never makes an identity worse.
    /// Returns the resulting level. CPU-bound: run it off the UI thread.
    pub fn improve_to(&mut self, target: u8, stop: &AtomicBool) -> u8 {
        let key = self.public_key();
        let mut best = security_level(&key, self.counter);
        let mut counter = self.counter;
        while best < target {
            if counter & 0xFFFF == 0 && stop.load(Ordering::Relaxed) {
                break;
            }
            counter = counter.wrapping_add(1);
            let level = security_level(&key, counter);
            if level > best {
                best = level;
                self.counter = counter;
            }
        }
        best
    }

    /// Signs TLS exported keying material for this connection, proving key ownership without a
    /// separate challenge round trip. The server derives the same bytes from its side of the
    /// session, so a signature is useless on any other connection.
    pub fn sign_session(&self, keying_material: &[u8]) -> [u8; 64] {
        self.key.sign(&session_message(keying_material)).to_bytes()
    }

    /// Portable export: `fireside-identity:v1:<base64url(seed || counter_le)>`. Contains the secret
    /// key. The nickname isn't included.
    pub fn export_string(&self) -> String {
        let mut raw = Vec::with_capacity(40);
        raw.extend_from_slice(&self.key.to_bytes());
        raw.extend_from_slice(&self.counter.to_le_bytes());
        format!("{EXPORT_PREFIX}{}", URL_SAFE_NO_PAD.encode(raw))
    }

    pub fn import_string(s: &str, nickname: impl Into<String>) -> Result<Self, IdentityError> {
        let body = s.trim().strip_prefix(EXPORT_PREFIX).ok_or(IdentityError::BadExport)?;
        let raw = URL_SAFE_NO_PAD.decode(body).map_err(|_| IdentityError::BadExport)?;
        if raw.len() != 40 {
            return Err(IdentityError::BadExport);
        }
        let seed: [u8; 32] = raw[..32].try_into().expect("length checked");
        let counter = u64::from_le_bytes(raw[32..].try_into().expect("length checked"));
        Ok(Self { key: SigningKey::from_bytes(&seed), counter, nickname: nickname.into() })
    }

    /// Loads an identity file written by [`Identity::save`].
    pub fn load(path: &Path) -> Result<Self, IdentityError> {
        let text = std::fs::read_to_string(path)?;
        let file: IdentityFile = toml::from_str(&text).map_err(|e| IdentityError::Parse(e.to_string()))?;
        Self::import_string(&file.identity, file.nickname)
    }

    /// Writes the identity as TOML. The file contains the secret key.
    pub fn save(&self, path: &Path) -> Result<(), IdentityError> {
        let file = IdentityFile { nickname: self.nickname.clone(), identity: self.export_string() };
        let text = toml::to_string_pretty(&file).map_err(|e| IdentityError::Parse(e.to_string()))?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        // Write then rename so a crash never leaves a half-written identity behind.
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, text)?;
        std::fs::rename(tmp, path)?;
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
struct IdentityFile {
    nickname: String,
    /// Export string. Secret: anyone holding it can act as this user.
    identity: String,
}

fn session_message(keying_material: &[u8]) -> Vec<u8> {
    let mut msg = Vec::with_capacity(AUTH_DOMAIN.len() + keying_material.len());
    msg.extend_from_slice(AUTH_DOMAIN);
    msg.extend_from_slice(keying_material);
    msg
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_identities_reach_the_default_level() {
        let id = Identity::generate("tester").unwrap();
        assert!(id.security_level() >= DEFAULT_SECURITY_LEVEL);
        assert_eq!(id.public().security_level(), id.security_level());
    }

    #[test]
    fn export_round_trips_and_keeps_the_uid() {
        let id = Identity::generate("tester").unwrap();
        let back = Identity::import_string(&id.export_string(), "other").unwrap();
        assert_eq!(back.uid(), id.uid());
        assert_eq!(back.counter(), id.counter());
        assert_eq!(Uid::parse(&id.uid().to_string()), Some(id.uid()));
    }

    #[test]
    fn session_signatures_are_bound_to_keying_material() {
        let id = Identity::generate("tester").unwrap();
        let sig = id.sign_session(b"session-a");
        assert!(id.public().verify_session(b"session-a", &sig).is_ok());
        assert!(id.public().verify_session(b"session-b", &sig).is_err());
    }

    #[test]
    fn improving_never_lowers_the_level() {
        let mut id = Identity::generate("tester").unwrap();
        let before = id.security_level();
        let after = id.improve_to(before + 2, &AtomicBool::new(false));
        assert!(after >= before + 2);
        assert_eq!(after, id.security_level());
    }
}
