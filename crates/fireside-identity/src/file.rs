//! Encryption for files sent with direct messages.
//!
//! Each file gets its own random 256-bit key, which travels inside the encrypted message
//! ([`crate::dm`]), so whoever can read the message can open the file and nobody else can. The
//! file, padded with zeros to hide its exact size, is sealed whole:
//!
//! ```text
//! blob = nonce (24 random bytes) || XChaCha20-Poly1305(key, nonce, padded file, aad)
//! aad  = "fireside/dm/file/v1" || id (16 bytes) || size (8 bytes, big endian)
//! ```
//!
//! The id and size are also in the message. Binding them here means a server can't answer one
//! file's id with another's bytes, and a file can't be passed off as longer or shorter than it
//! was.

use chacha20poly1305::aead::{AeadInOut, KeyInit};
use chacha20poly1305::{Tag, XChaCha20Poly1305, XNonce};

use crate::dm::{DmError, NONCE_LEN, TAG_LEN};

const AAD_DOMAIN: &[u8] = b"fireside/dm/file/v1";

fn aad(id: &[u8; 16], size: u64) -> Vec<u8> {
    [AAD_DOMAIN, id, &size.to_be_bytes()].concat()
}

/// Encrypts `file` under a fresh key, padded with zeros to `padded_len` bytes (at least its own
/// length). Returns the key and what to give the server.
pub fn seal(id: &[u8; 16], file: &[u8], padded_len: usize) -> Result<([u8; 32], Vec<u8>), DmError> {
    let mut key = [0u8; 32];
    let mut nonce = [0u8; NONCE_LEN];
    getrandom::fill(&mut key).map_err(|e| DmError::Random(e.to_string()))?;
    getrandom::fill(&mut nonce).map_err(|e| DmError::Random(e.to_string()))?;
    let padded_len = padded_len.max(file.len());
    let mut blob = Vec::with_capacity(NONCE_LEN + padded_len + TAG_LEN);
    blob.extend_from_slice(&nonce);
    blob.extend_from_slice(file);
    blob.resize(NONCE_LEN + padded_len, 0);
    let tag = XChaCha20Poly1305::new(&key.into())
        .encrypt_inout_detached(&XNonce::from(nonce), &aad(id, file.len() as u64), (&mut blob[NONCE_LEN..]).into())
        .map_err(|_| DmError::Decrypt)?;
    blob.extend_from_slice(&tag);
    Ok((key, blob))
}

/// Decrypts what [`seal`] made. `id` and `size` are what the message said.
pub fn open(key: &[u8; 32], id: &[u8; 16], size: u64, mut blob: Vec<u8>) -> Result<Vec<u8>, DmError> {
    let end = blob.len().checked_sub(TAG_LEN).filter(|end| *end >= NONCE_LEN).ok_or(DmError::Decrypt)?;
    let nonce = XNonce::try_from(&blob[..NONCE_LEN]).map_err(|_| DmError::Decrypt)?;
    let tag = Tag::try_from(&blob[end..]).map_err(|_| DmError::Decrypt)?;
    blob.truncate(end);
    XChaCha20Poly1305::new(key.into())
        .decrypt_inout_detached(&nonce, &aad(id, size), (&mut blob[NONCE_LEN..]).into(), &tag)
        .map_err(|_| DmError::Decrypt)?;
    blob.drain(..NONCE_LEN);
    let size = usize::try_from(size).ok().filter(|size| *size <= blob.len()).ok_or(DmError::Decrypt)?;
    blob.truncate(size);
    Ok(blob)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: [u8; 16] = [3; 16];

    #[test]
    fn files_round_trip_padded() {
        for file in [&b""[..], b"x", b"a whole file"] {
            let (key, blob) = seal(&ID, file, 256).unwrap();
            assert_eq!(blob.len(), NONCE_LEN + 256 + TAG_LEN, "the length says nothing");
            assert!(file.len() < 2 || !blob.windows(file.len()).any(|w| w == file));
            assert_eq!(open(&key, &ID, file.len() as u64, blob).unwrap(), file);
        }
        // Too little padding asked for never cuts the file.
        let (key, blob) = seal(&ID, b"longer", 2).unwrap();
        assert_eq!(open(&key, &ID, 6, blob).unwrap(), b"longer");
    }

    #[test]
    fn every_file_has_its_own_key() {
        let ((a, sealed_a), (b, sealed_b)) = (seal(&ID, b"same", 256).unwrap(), seal(&ID, b"same", 256).unwrap());
        assert_ne!(a, b);
        assert_ne!(sealed_a, sealed_b);
        assert_eq!(open(&b, &ID, 4, sealed_a), Err(DmError::Decrypt));
    }

    #[test]
    fn tampering_is_caught() {
        let (key, blob) = seal(&ID, b"the file", 256).unwrap();
        for at in [0, NONCE_LEN, blob.len() - 1] {
            let mut bad = blob.clone();
            bad[at] ^= 1;
            assert_eq!(open(&key, &ID, 8, bad), Err(DmError::Decrypt), "byte {at}");
        }
        assert_eq!(open(&key, &[4; 16], 8, blob.clone()), Err(DmError::Decrypt), "another file's id");
        assert_eq!(open(&key, &ID, 7, blob.clone()), Err(DmError::Decrypt), "another size");
        for len in [0, 10, NONCE_LEN + TAG_LEN - 1, blob.len() - 1] {
            assert_eq!(open(&key, &ID, 8, blob[..len].to_vec()), Err(DmError::Decrypt), "cut to {len}");
        }
    }
}
