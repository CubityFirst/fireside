//! End-to-end encryption for direct messages.
//!
//! Nobody makes a second key pair. Each identity's ed25519 key converts to an X25519 key the
//! standard way (as libsodium's `crypto_sign_ed25519_*_to_curve25519` does):
//!
//! - **secret:** the first 32 bytes of `SHA-512(ed25519 seed)`, which is the ed25519 signing
//!   scalar before clamping. X25519 clamps it again, which changes nothing.
//! - **public:** the ed25519 point mapped to Montgomery form, `u = (1 + y) / (1 - y)`.
//!
//! Two identities share one key per pair:
//!
//! ```text
//! shared = X25519(my_x25519_secret, peer_x25519_public)          (all-zero output is refused)
//! key    = HKDF-SHA256(salt = "fireside/dm/kdf/v1", ikm = shared,
//!                      info = "fireside/dm/key/v1" || min(uid_a, uid_b) || max(uid_a, uid_b))
//! ```
//!
//! UIDs are their 20 raw bytes, so both sides derive the same key, and it's bound to the pair.
//! Each message is sealed with XChaCha20-Poly1305 under that key, a fresh random 24-byte nonce,
//! and associated data naming the direction:
//!
//! ```text
//! aad = "fireside/dm/msg/v1" || format (1 byte) || sender_uid || recipient_uid
//! ```
//!
//! The direction in the associated data stops a server from reflecting your own message back to
//! you as if your peer had sent it. Both ends hold the key, so the sender can read their own
//! sent messages too.
//!
//! **Limits:** the key is static, so there's no forward secrecy: whoever later steals either
//! identity file can decrypt every stored or recorded message between that pair. Messages are
//! authenticated to the recipient but deniable (either party could have made any of them).

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use curve25519_dalek::montgomery::MontgomeryPoint;
use ed25519_dalek::VerifyingKey;
use hkdf::Hkdf;
use sha2::Sha256;
use zeroize::{Zeroize, Zeroizing};

use crate::{Identity, Uid};

/// Sealed-message format this module produces. Bumped if the construction ever changes (a
/// ratchet, say), so old clients can tell they can't read a message.
pub const FORMAT: u8 = 1;
/// Length of the random XChaCha20 nonce.
pub const NONCE_LEN: usize = 24;
/// Bytes the Poly1305 tag adds to every ciphertext.
pub const TAG_LEN: usize = 16;

const KDF_SALT: &[u8] = b"fireside/dm/kdf/v1";
const KDF_INFO: &[u8] = b"fireside/dm/key/v1";
const AAD_DOMAIN: &[u8] = b"fireside/dm/msg/v1";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DmError {
    #[error("that public key doesn't belong to that UID")]
    KeyMismatch,
    #[error("unusable public key")]
    BadPublicKey,
    #[error("message from a newer client (format {0})")]
    UnknownFormat(u8),
    #[error("message failed to decrypt")]
    Decrypt,
    #[error("couldn't read random bytes from the OS: {0}")]
    Random(String),
}

/// Checks that `public_key` really is the key behind `uid`. Run this on every key a server
/// hands you: the UID is what people know each other by, and only its own key hashes to it.
pub fn verify_key(uid: &Uid, public_key: &[u8; 32]) -> Result<(), DmError> {
    if Uid::from_public_key(public_key) == *uid { Ok(()) } else { Err(DmError::KeyMismatch) }
}

/// The X25519 public key that goes with an ed25519 identity key. Refuses keys that aren't valid
/// points or have small order, since those give a guessable shared secret.
pub fn x25519_public(public_key: &[u8; 32]) -> Result<[u8; 32], DmError> {
    let key = VerifyingKey::from_bytes(public_key).map_err(|_| DmError::BadPublicKey)?;
    if key.is_weak() {
        return Err(DmError::BadPublicKey);
    }
    Ok(key.to_montgomery().to_bytes())
}

impl Identity {
    /// This identity's X25519 secret, derived from the ed25519 seed.
    fn x25519_secret(&self) -> Zeroizing<[u8; 32]> {
        Zeroizing::new(self.key.to_scalar_bytes())
    }

    /// The X25519 public key matching [`Identity::x25519_secret`].
    pub fn x25519_public(&self) -> [u8; 32] {
        self.key.verifying_key().to_montgomery().to_bytes()
    }

    /// The key for messages between this identity and `peer`. Checks the peer's key against
    /// their UID first, so a substituted key fails here rather than producing a wrong key.
    pub fn dm_key(&self, peer: &Uid, peer_public_key: &[u8; 32]) -> Result<PairKey, DmError> {
        verify_key(peer, peer_public_key)?;
        let peer_x = MontgomeryPoint(x25519_public(peer_public_key)?);
        let mut shared = peer_x.mul_clamped(*self.x25519_secret()).to_bytes();
        if shared == [0u8; 32] {
            return Err(DmError::BadPublicKey);
        }
        let me = self.uid();
        let (lo, hi) = if me.as_bytes() <= peer.as_bytes() { (me, *peer) } else { (*peer, me) };
        let mut info = Vec::with_capacity(KDF_INFO.len() + 40);
        info.extend_from_slice(KDF_INFO);
        info.extend_from_slice(lo.as_bytes());
        info.extend_from_slice(hi.as_bytes());
        let mut key = [0u8; 32];
        Hkdf::<Sha256>::new(Some(KDF_SALT), &shared)
            .expand(&info, &mut key)
            .expect("32 bytes is a valid HKDF-SHA256 output length");
        shared.zeroize();
        Ok(PairKey { key: Zeroizing::new(key), me, peer: *peer })
    }
}

/// A nonce and ciphertext (with its tag) produced by [`PairKey::seal`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sealed {
    pub format: u8,
    pub nonce: [u8; NONCE_LEN],
    pub ciphertext: Vec<u8>,
}

/// The symmetric key shared by two identities (see the module docs). Wiped from memory when
/// dropped.
pub struct PairKey {
    key: Zeroizing<[u8; 32]>,
    me: Uid,
    peer: Uid,
}

impl std::fmt::Debug for PairKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PairKey").field("me", &self.me).field("peer", &self.peer).finish_non_exhaustive()
    }
}

impl PairKey {
    pub fn peer(&self) -> Uid {
        self.peer
    }

    fn cipher(&self) -> XChaCha20Poly1305 {
        XChaCha20Poly1305::new(&(*self.key).into())
    }

    fn aad(sender: &Uid, recipient: &Uid) -> Vec<u8> {
        let mut aad = Vec::with_capacity(AAD_DOMAIN.len() + 41);
        aad.extend_from_slice(AAD_DOMAIN);
        aad.push(FORMAT);
        aad.extend_from_slice(sender.as_bytes());
        aad.extend_from_slice(recipient.as_bytes());
        aad
    }

    /// Encrypts a message from this identity to the peer, with a fresh random nonce.
    pub fn seal(&self, plaintext: &[u8]) -> Result<Sealed, DmError> {
        let mut nonce = [0u8; NONCE_LEN];
        getrandom::fill(&mut nonce).map_err(|e| DmError::Random(e.to_string()))?;
        let aad = Self::aad(&self.me, &self.peer);
        let ciphertext = self
            .cipher()
            .encrypt(&XNonce::from(nonce), Payload { msg: plaintext, aad: &aad })
            .map_err(|_| DmError::Decrypt)?;
        Ok(Sealed { format: FORMAT, nonce, ciphertext })
    }

    /// Decrypts a message. `outgoing` is true for one this identity sent (reading back your own
    /// history), false for one the peer sent.
    pub fn open(&self, sealed: &Sealed, outgoing: bool) -> Result<Vec<u8>, DmError> {
        if sealed.format != FORMAT {
            return Err(DmError::UnknownFormat(sealed.format));
        }
        let aad = if outgoing { Self::aad(&self.me, &self.peer) } else { Self::aad(&self.peer, &self.me) };
        self.cipher()
            .decrypt(&XNonce::from(sealed.nonce), Payload { msg: &sealed.ciphertext, aad: &aad })
            .map_err(|_| DmError::Decrypt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair() -> (Identity, Identity) {
        (Identity::generate("alice").unwrap(), Identity::generate("bob").unwrap())
    }

    #[test]
    fn x25519_conversion_matches_the_standard_map() {
        let id = Identity::generate("alice").unwrap();
        // The converted public key is the converted secret times the base point.
        let from_secret = MontgomeryPoint::mul_base_clamped(*id.x25519_secret()).to_bytes();
        assert_eq!(id.x25519_public(), from_secret);
        assert_eq!(x25519_public(&id.public_key()).unwrap(), from_secret);
    }

    #[test]
    fn known_answer_for_ed25519_to_x25519() {
        // RFC 8032 test 1 key; the X25519 values match libsodium's
        // crypto_sign_ed25519_pk_to_curve25519 / crypto_sign_ed25519_sk_to_curve25519.
        let seed: [u8; 32] =
            hex_bytes("9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60").try_into().unwrap();
        let id = Identity { key: ed25519_dalek::SigningKey::from_bytes(&seed), counter: 0, nickname: String::new() };
        assert_eq!(
            id.public_key().to_vec(),
            hex_bytes("d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a")
        );
        assert_eq!(
            id.x25519_public().to_vec(),
            hex_bytes("d85e07ec22b0ad881537c2f44d662d1a143cf830c57aca4305d85c7a90f6b62e")
        );
        // libsodium returns the secret clamped; X25519 clamps on use, so compare clamped.
        let mut secret = *id.x25519_secret();
        secret[0] &= 248;
        secret[31] = (secret[31] & 127) | 64;
        assert_eq!(secret.to_vec(), hex_bytes("307c83864f2833cb427a2ef1c00a013cfdff2768d980c0a3a520f006904de94f"));
    }

    fn hex_bytes(s: &str) -> Vec<u8> {
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    }

    #[test]
    fn both_sides_derive_the_same_key_and_round_trip() {
        let (alice, bob) = pair();
        let a = alice.dm_key(&bob.uid(), &bob.public_key()).unwrap();
        let b = bob.dm_key(&alice.uid(), &alice.public_key()).unwrap();
        assert_eq!(*a.key, *b.key);

        let sealed = a.seal(b"hello bob").unwrap();
        assert_eq!(sealed.ciphertext.len(), b"hello bob".len() + TAG_LEN);
        assert_eq!(b.open(&sealed, false).unwrap(), b"hello bob");
        // The sender reads their own sent message back.
        assert_eq!(a.open(&sealed, true).unwrap(), b"hello bob");
        // Fresh nonce every time.
        assert_ne!(a.seal(b"hello bob").unwrap().nonce, sealed.nonce);
    }

    #[test]
    fn a_wrong_key_fails() {
        let (alice, bob) = pair();
        let mallory = Identity::generate("mallory").unwrap();
        let sealed = alice.dm_key(&bob.uid(), &bob.public_key()).unwrap().seal(b"for bob only").unwrap();
        // Mallory's key with Alice is a different key.
        let m = mallory.dm_key(&alice.uid(), &alice.public_key()).unwrap();
        assert_eq!(m.open(&sealed, false), Err(DmError::Decrypt));
        // Tampering with the ciphertext or nonce fails too.
        let b = bob.dm_key(&alice.uid(), &alice.public_key()).unwrap();
        let mut bad = sealed.clone();
        bad.ciphertext[0] ^= 1;
        assert_eq!(b.open(&bad, false), Err(DmError::Decrypt));
        let mut bad = sealed.clone();
        bad.nonce[0] ^= 1;
        assert_eq!(b.open(&bad, false), Err(DmError::Decrypt));
        let mut bad = sealed;
        bad.format = 2;
        assert_eq!(b.open(&bad, false), Err(DmError::UnknownFormat(2)));
    }

    #[test]
    fn a_reflected_message_fails() {
        // A server bouncing Alice's own message back to her as if Bob sent it.
        let (alice, bob) = pair();
        let a = alice.dm_key(&bob.uid(), &bob.public_key()).unwrap();
        let sealed = a.seal(b"hi").unwrap();
        assert_eq!(a.open(&sealed, false), Err(DmError::Decrypt));
    }

    #[test]
    fn a_substituted_key_is_rejected() {
        let (alice, bob) = pair();
        let mallory = Identity::generate("mallory").unwrap();
        // A server claims Bob's UID has Mallory's key.
        assert_eq!(verify_key(&bob.uid(), &mallory.public_key()), Err(DmError::KeyMismatch));
        assert_eq!(alice.dm_key(&bob.uid(), &mallory.public_key()).unwrap_err(), DmError::KeyMismatch);
        assert!(verify_key(&bob.uid(), &bob.public_key()).is_ok());
    }

    #[test]
    fn small_order_keys_are_refused() {
        // The identity point (y = 1) has small order.
        let mut identity_point = [0u8; 32];
        identity_point[0] = 1;
        assert_eq!(x25519_public(&identity_point), Err(DmError::BadPublicKey));
    }
}
