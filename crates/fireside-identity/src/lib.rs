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
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub mod backup;
pub mod dm;
pub mod file;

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
    level_with(&level_hasher(public_key), counter)
}

/// The level hash with the fixed prefix already absorbed, so a search only hashes the counter.
fn level_hasher(public_key: &[u8; 32]) -> Sha256 {
    Sha256::new().chain_update(LEVEL_DOMAIN).chain_update(public_key)
}

fn level_with(prefix: &Sha256, counter: u64) -> u8 {
    let digest = prefix.clone().chain_update(counter.to_le_bytes()).finalize();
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

/// Counters each search thread claims at a time.
const SEARCH_CHUNK: u64 = 1 << 16;

/// Shared state of a running [`search`], readable from other threads for progress display.
#[derive(Debug, Default)]
pub struct SearchProgress {
    /// Counters hashed so far.
    pub tried: AtomicU64,
    /// Set to stop early.
    pub stop: AtomicBool,
}

/// Result of a [`search`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchOutcome {
    /// Best level found (at least the level the search started with).
    pub level: u8,
    /// Counter for `level`. Equal to the starting counter if nothing better turned up.
    pub counter: u64,
    /// Where to continue from next time. Counters below this have been tried (give or take the
    /// chunks in flight when it stopped, which doesn't matter for a random search).
    pub resume_from: u64,
}

/// Multi-threaded proof-of-work search for a counter reaching `target`, starting at counter
/// `from`. `best` is the identity's current `(level, counter)`. Calls `on_improve` from a worker
/// thread each time a better counter turns up, so callers can save progress as it goes. Returns
/// when the target is reached or `progress.stop` is set.
pub fn search(
    public_key: &[u8; 32],
    best: (u8, u64),
    from: u64,
    target: u8,
    threads: usize,
    progress: &SearchProgress,
    on_improve: impl Fn(u8, u64) + Sync,
) -> SearchOutcome {
    let prefix = level_hasher(public_key);
    let next = AtomicU64::new(from);
    let best = Mutex::new(best);
    let done = AtomicBool::new(best.lock().unwrap().0 >= target);
    std::thread::scope(|scope| {
        for _ in 0..threads.max(1) {
            scope.spawn(|| {
                while !done.load(Ordering::Relaxed) && !progress.stop.load(Ordering::Relaxed) {
                    let start = next.fetch_add(SEARCH_CHUNK, Ordering::Relaxed);
                    // Track the best within the chunk locally; only touch the mutex on improvement.
                    let mut floor = best.lock().unwrap().0;
                    for counter in start..start.saturating_add(SEARCH_CHUNK) {
                        let level = level_with(&prefix, counter);
                        if level > floor {
                            let mut b = best.lock().unwrap();
                            if level > b.0 {
                                *b = (level, counter);
                                on_improve(level, counter);
                                if level >= target {
                                    done.store(true, Ordering::Relaxed);
                                }
                            }
                            floor = b.0;
                        }
                    }
                    progress.tried.fetch_add(SEARCH_CHUNK, Ordering::Relaxed);
                }
            });
        }
    });
    let (level, counter) = *best.lock().unwrap();
    SearchOutcome { level, counter, resume_from: next.load(Ordering::Relaxed) }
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
    /// Switches to `counter` if it gives a higher security level. Returns whether it did.
    pub fn adopt_counter(&mut self, counter: u64) -> bool {
        let better = security_level(&self.public_key(), counter) > self.security_level();
        if better {
            self.counter = counter;
        }
        better
    }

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

    /// Reads an identity someone pasted or picked: either an identity file (as written by
    /// [`Identity::save`], which keeps the nickname) or a bare export string, which gets
    /// `nickname`.
    pub fn parse(text: &str, nickname: impl Into<String>) -> Result<Self, IdentityError> {
        let text = text.trim();
        if text.starts_with(EXPORT_PREFIX) {
            return Self::import_string(text, nickname);
        }
        Self::parse_file(text).map_err(|_| IdentityError::BadExport)
    }

    fn parse_file(text: &str) -> Result<Self, IdentityError> {
        let file: IdentityFile = toml::from_str(text).map_err(|e| IdentityError::Parse(e.to_string()))?;
        Self::import_string(&file.identity, file.nickname)
    }

    /// Loads an identity file written by [`Identity::save`].
    pub fn load(path: &Path) -> Result<Self, IdentityError> {
        Self::parse_file(&std::fs::read_to_string(path)?)
    }

    /// The identity file's contents: nickname and export string, as TOML. Contains the secret key.
    pub fn to_file_string(&self) -> String {
        let file = IdentityFile { nickname: self.nickname.clone(), identity: self.export_string() };
        toml::to_string_pretty(&file).expect("two strings always serialize")
    }

    /// Writes the identity as TOML. The file contains the secret key.
    pub fn save(&self, path: &Path) -> Result<(), IdentityError> {
        let text = self.to_file_string();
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
    fn parse_takes_files_and_bare_strings() {
        let id = Identity::generate("tester").unwrap();
        let from_file = Identity::parse(&id.to_file_string(), "fallback").unwrap();
        assert_eq!((from_file.uid(), from_file.nickname.as_str()), (id.uid(), "tester"));
        let from_string = Identity::parse(&format!("  {}\n", id.export_string()), "fallback").unwrap();
        assert_eq!((from_string.uid(), from_string.nickname.as_str()), (id.uid(), "fallback"));
        assert!(matches!(Identity::parse("hello", "x"), Err(IdentityError::BadExport)));
        assert!(matches!(Identity::parse("nickname = \"a\"", "x"), Err(IdentityError::BadExport)));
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

    #[test]
    fn parallel_search_reaches_target_and_resumes() {
        // About one new identity in 64 is lucky enough to be at the target already, with nothing to search for.
        let id =
            std::iter::repeat_with(|| Identity::generate("ash").unwrap()).find(|id| id.security_level() < 14).unwrap();
        let progress = SearchProgress::default();
        let found = std::sync::Mutex::new(Vec::new());
        let start = (id.security_level(), id.counter());
        let out = search(&id.public_key(), start, 0, 14, 4, &progress, |l, c| found.lock().unwrap().push((l, c)));
        assert!(out.level >= 14);
        assert_eq!(security_level(&id.public_key(), out.counter), out.level);
        assert!(out.resume_from > 0);
        assert!(progress.tried.load(Ordering::Relaxed) > 0);
        let mut better = id.clone();
        assert!(better.adopt_counter(out.counter));
        assert!(!better.adopt_counter(0) || security_level(&id.public_key(), 0) > out.level);
    }
}
