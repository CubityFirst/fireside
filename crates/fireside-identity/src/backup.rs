//! Backups of an identity that a server can keep without being able to use them.
//!
//! The secret key is sealed under a **recovery code**: 128 random bits that Fireside picks and the
//! person writes down. Nobody chooses it, so there's nothing to guess, however long a server has
//! the backup for. It's shown as 28 letters and digits (Crockford's base 32, which has no I, L, O
//! or U), of which the last 12 bits are a checksum to catch typing mistakes.
//!
//! ```text
//! key    = HKDF-SHA256(salt = "fireside/backup/kdf/v1", ikm = recovery secret,
//!                      info = "fireside/backup/key/v1" || public key)
//! header = format (1 byte) || public key (32) || made at (8, Unix seconds, big endian)
//! body   = nonce (24) || XChaCha20-Poly1305(key, nonce, seed (32) || counter (8, little endian) || nickname,
//!                                           header || nonce)
//! backup = header || body || ed25519 signature of "fireside/backup/sig/v1" || header || body
//! ```
//!
//! The signature is by the identity itself, so a [`Backup`] is always one its owner made. Devices
//! pass the newest one they hear of on to other servers, which a made-up one would otherwise
//! replace the real ones with. All a server can do is to hold on to an old one.
//!
//! Everything but the body is the same in every format there'll be, so servers and devices can
//! check, compare and pass on backups from newer versions. Only opening one takes knowing its
//! format. An empty body, in any format, says there's no backup any more: like any other, it
//! replaces older ones wherever it gets to.
//!
//! **Limits:** a backup opens with the code it was made with for as long as anyone has a copy.
//! Making a new code replaces it on servers that go along, but can't take it back.

use std::fmt;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use hkdf::Hkdf;
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::{Identity, IdentityError, Uid};

const FORMAT: u8 = 1;
const NONCE_LEN: usize = 24;
const HEADER_LEN: usize = 1 + 32 + 8;
const SIGNATURE_LEN: usize = 64;
/// The seed and the counter, before the nickname.
const KEY_LEN: usize = 32 + 8;
/// No backup is longer than this, in any format.
pub const MAX_LEN: usize = 4096;
/// The end of the year 9999. No backup is from later, so that there's always room for a newer one.
const MAX_MADE_AT: i64 = 253_402_300_799;

const KDF_SALT: &[u8] = b"fireside/backup/kdf/v1";
const KDF_INFO: &[u8] = b"fireside/backup/key/v1";
const SIGNATURE_DOMAIN: &[u8] = b"fireside/backup/sig/v1";
const CHECKSUM_DOMAIN: &[u8] = b"fireside/backup/code/v1";
const TEXT_PREFIX: &str = "fireside-backup:v1:";

const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
const CODE_CHARS: usize = 28;
const GROUP: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CodeError {
    /// Too short or too long, or with characters no code has.
    #[error("a recovery code is 28 letters and digits")]
    NotACode,
    #[error("the recovery code has a typing mistake")]
    Typo,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum BackupError {
    #[error("not a backup of a Fireside identity")]
    Malformed,
    #[error("the backup is from a newer Fireside")]
    Newer,
    #[error("the recovery code is for another backup")]
    WrongCode,
    #[error("the backup was removed")]
    Removed,
}

/// What opens a [`Backup`]. As good as the identity itself to whoever has one.
#[derive(Clone, PartialEq, Eq)]
pub struct RecoveryCode(Zeroizing<[u8; 16]>);

impl fmt::Debug for RecoveryCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RecoveryCode(…)")
    }
}

impl RecoveryCode {
    pub fn generate() -> Result<Self, IdentityError> {
        let mut secret = Zeroizing::new([0u8; 16]);
        getrandom::fill(secret.as_mut()).map_err(|e| IdentityError::Random(e.to_string()))?;
        Ok(Self(secret))
    }

    /// Reads one as someone typed it: in either case, with or without the dashes, and with the
    /// letters that look like digits taken for them.
    pub fn parse(text: &str) -> Result<Self, CodeError> {
        let mut bits = Zeroizing::new(0u128);
        let mut check = 0u128;
        let mut chars = 0;
        for c in text.chars().filter(|c| !c.is_whitespace() && !matches!(c, '-' | '–' | '—')) {
            let c = match c.to_ascii_uppercase() {
                'O' => '0',
                'I' | 'L' => '1',
                c => c,
            };
            let value = ALPHABET.iter().position(|a| char::from(*a) == c).ok_or(CodeError::NotACode)? as u128;
            // 25 characters are 125 bits of the secret; the 26th has its last 3 and 2 of the checksum.
            match chars {
                0..25 => *bits = *bits << 5 | value,
                25 => {
                    *bits = *bits << 3 | value >> 2;
                    check = value & 0b11;
                }
                _ => check = check << 5 | value,
            }
            chars += 1;
            if chars > CODE_CHARS {
                return Err(CodeError::NotACode);
            }
        }
        if chars != CODE_CHARS {
            return Err(CodeError::NotACode);
        }
        let code = Self(Zeroizing::new(bits.to_be_bytes()));
        if u128::from(code.checksum()) == check { Ok(code) } else { Err(CodeError::Typo) }
    }

    /// 12 bits.
    fn checksum(&self) -> u16 {
        let digest = Sha256::new().chain_update(CHECKSUM_DOMAIN).chain_update(self.0.as_slice()).finalize();
        u16::from_be_bytes([digest[0], digest[1]]) >> 4
    }

    /// To show and write down: `XXXX-XXXX-XXXX-XXXX-XXXX-XXXX-XXXX`.
    pub fn text(&self) -> Zeroizing<String> {
        let bits = Zeroizing::new(u128::from_be_bytes(*self.0));
        let check = u128::from(self.checksum());
        let mut out = Zeroizing::new(String::with_capacity(CODE_CHARS + CODE_CHARS / GROUP));
        for i in 0..CODE_CHARS {
            if i > 0 && i % GROUP == 0 {
                out.push('-');
            }
            let value = match i {
                0..25 => *bits >> (123 - 5 * i),
                25 => (*bits & 0b111) << 2 | check >> 10,
                _ => check >> (5 * (27 - i)),
            };
            out.push(char::from(ALPHABET[(value & 31) as usize]));
        }
        out
    }

    fn cipher(&self, public_key: &[u8]) -> XChaCha20Poly1305 {
        let mut key = Zeroizing::new([0u8; 32]);
        Hkdf::<Sha256>::new(Some(KDF_SALT), self.0.as_slice())
            .expand_multi_info(&[KDF_INFO, public_key], key.as_mut())
            .expect("32 bytes is a valid length");
        XChaCha20Poly1305::new((&*key).into())
    }
}

/// An identity's secret key under a [`RecoveryCode`]. Always one that identity made.
#[derive(Clone, PartialEq, Eq)]
pub struct Backup(Vec<u8>);

impl fmt::Debug for Backup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Backup").field("uid", &self.uid()).field("made_at", &self.made_at()).finish_non_exhaustive()
    }
}

impl Backup {
    /// When to say a backup was made that takes the place of `previous`: `now` (Unix seconds),
    /// unless this device's clock is behind.
    pub fn time_after(previous: Option<&Self>, now: i64) -> i64 {
        now.max(previous.map_or(0, |p| p.made_at() + 1)).clamp(0, MAX_MADE_AT)
    }

    fn header(identity: &Identity, made_at: i64) -> Vec<u8> {
        let mut out = vec![FORMAT];
        out.extend_from_slice(&identity.public_key());
        out.extend_from_slice(&made_at.clamp(0, MAX_MADE_AT).to_be_bytes());
        out
    }

    fn sign(identity: &Identity, mut out: Vec<u8>) -> Self {
        let signature = identity.key.sign(&[SIGNATURE_DOMAIN, &out].concat());
        out.extend_from_slice(&signature.to_bytes());
        Self(out)
    }

    /// Says that `identity` has no backup any more.
    pub fn removed(identity: &Identity, made_at: i64) -> Self {
        Self::sign(identity, Self::header(identity, made_at))
    }

    /// Seals `identity` under `code`, as of `made_at` (see [`Self::time_after`]).
    pub fn seal(identity: &Identity, code: &RecoveryCode, made_at: i64) -> Result<Self, IdentityError> {
        let public_key = identity.public_key();
        let mut nonce = [0u8; NONCE_LEN];
        getrandom::fill(&mut nonce).map_err(|e| IdentityError::Random(e.to_string()))?;
        let mut out = Self::header(identity, made_at);
        out.extend_from_slice(&nonce);
        // Room for all of it: growing would leave copies of the key behind.
        let mut secret = Zeroizing::new(Vec::with_capacity(KEY_LEN + identity.nickname.len()));
        secret.extend_from_slice(Zeroizing::new(identity.key.to_bytes()).as_slice());
        secret.extend_from_slice(&identity.counter.to_le_bytes());
        secret.extend_from_slice(identity.nickname.as_bytes());
        let sealed = code
            .cipher(&public_key)
            .encrypt(&XNonce::from(nonce), Payload { msg: &secret, aad: &out })
            .expect("a nickname isn't gigabytes long");
        out.extend_from_slice(&sealed);
        Ok(Self::sign(identity, out))
    }

    /// Reads one from somewhere else, of any format, and checks that its identity made it.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, BackupError> {
        if !(HEADER_LEN + SIGNATURE_LEN..=MAX_LEN).contains(&bytes.len()) || bytes[0] < FORMAT {
            return Err(BackupError::Malformed);
        }
        let (signed, signature) = bytes.split_at(bytes.len() - SIGNATURE_LEN);
        let public_key = signed[1..33].try_into().expect("length checked");
        let key = VerifyingKey::from_bytes(public_key).map_err(|_| BackupError::Malformed)?;
        let signature = Signature::from_slice(signature).map_err(|_| BackupError::Malformed)?;
        key.verify_strict(&[SIGNATURE_DOMAIN, signed].concat(), &signature).map_err(|_| BackupError::Malformed)?;
        let backup = Self(bytes.to_vec());
        if (0..=MAX_MADE_AT).contains(&backup.made_at()) { Ok(backup) } else { Err(BackupError::Malformed) }
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// For a file. [`Self::from_text`] reads it again.
    pub fn to_text(&self) -> String {
        format!("{TEXT_PREFIX}{}", URL_SAFE_NO_PAD.encode(&self.0))
    }

    pub fn from_text(text: &str) -> Result<Self, BackupError> {
        let body = text.trim().strip_prefix(TEXT_PREFIX).ok_or(BackupError::Malformed)?;
        Self::from_bytes(&URL_SAFE_NO_PAD.decode(body).map_err(|_| BackupError::Malformed)?)
    }

    fn public_key(&self) -> [u8; 32] {
        self.0[1..33].try_into().expect("checked when made")
    }

    /// Whose it is.
    pub fn uid(&self) -> Uid {
        Uid::from_public_key(&self.public_key())
    }

    /// Unix seconds, by the clock of the device it was made on.
    pub fn made_at(&self) -> i64 {
        i64::from_be_bytes(self.0[33..41].try_into().expect("checked when made"))
    }

    /// Whether this one counts and `other` doesn't, of two by the same identity. The bytes decide
    /// between two made at the same time, so that everyone settles on the same one.
    pub fn is_newer_than(&self, other: &Self) -> bool {
        (self.made_at(), &self.0) > (other.made_at(), &other.0)
    }

    /// Whether it only says that there's no backup any more.
    pub fn is_removal(&self) -> bool {
        self.0.len() == HEADER_LEN + SIGNATURE_LEN
    }

    /// The identity, with the nickname and security level it had back then.
    pub fn open(&self, code: &RecoveryCode) -> Result<Identity, BackupError> {
        if self.is_removal() {
            return Err(BackupError::Removed);
        }
        if self.0[0] != FORMAT {
            return Err(BackupError::Newer);
        }
        let public_key = self.public_key();
        let signed = &self.0[..self.0.len() - SIGNATURE_LEN];
        let (header, sealed) = signed.split_at_checked(HEADER_LEN + NONCE_LEN).ok_or(BackupError::Malformed)?;
        let nonce = XNonce::try_from(&header[HEADER_LEN..]).expect("24 bytes");
        let secret = code
            .cipher(&public_key)
            .decrypt(&nonce, Payload { msg: sealed, aad: header })
            .map(Zeroizing::new)
            .map_err(|_| BackupError::WrongCode)?;
        let (seed, rest) = secret.split_first_chunk::<32>().ok_or(BackupError::Malformed)?;
        let (counter, nickname) = rest.split_first_chunk::<8>().ok_or(BackupError::Malformed)?;
        let key = SigningKey::from_bytes(seed);
        if key.verifying_key().to_bytes() != public_key {
            return Err(BackupError::Malformed);
        }
        let nickname = std::str::from_utf8(nickname).map_err(|_| BackupError::Malformed)?.to_owned();
        Ok(Identity { key, counter: u64::from_le_bytes(*counter), nickname })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sealed() -> (Identity, RecoveryCode, Backup) {
        let identity = Identity::generate("Ash 🔥").unwrap();
        let code = RecoveryCode::generate().unwrap();
        let backup = Backup::seal(&identity, &code, 1_700_000_000).unwrap();
        (identity, code, backup)
    }

    #[test]
    fn the_code_brings_the_identity_back() {
        let (identity, code, backup) = sealed();
        assert_eq!((backup.uid(), backup.made_at()), (identity.uid(), 1_700_000_000));
        for copy in [Backup::from_bytes(backup.as_bytes()).unwrap(), Backup::from_text(&backup.to_text()).unwrap()] {
            let back = copy.open(&RecoveryCode::parse(&code.text()).unwrap()).unwrap();
            assert_eq!(back.export_string(), identity.export_string());
            assert_eq!(back.nickname, "Ash 🔥");
        }
        assert_eq!(backup.open(&RecoveryCode::generate().unwrap()).unwrap_err(), BackupError::WrongCode);
    }

    #[test]
    fn nothing_in_a_backup_gives_the_key_away() {
        let (identity, code, backup) = sealed();
        let has = |secret: &[u8]| backup.as_bytes().windows(secret.len()).any(|w| w == secret);
        assert!(!has(&identity.key.to_bytes()) && !has(code.0.as_slice()));
        let again = Backup::seal(&identity, &code, 1_700_000_000).unwrap();
        assert_ne!(again, backup, "a fresh nonce each time");
        for said in [format!("{backup:?}"), format!("{code:?}")] {
            assert!(!said.contains(code.text().as_str()) && said.len() < 100, "{said}");
        }
    }

    #[test]
    fn only_the_identity_itself_makes_backups_of_it() {
        let (_, code, backup) = sealed();
        for at in 0..backup.as_bytes().len() {
            let mut bad = backup.as_bytes().to_vec();
            bad[at] ^= 1;
            assert!(Backup::from_bytes(&bad).is_err(), "byte {at}");
        }
        // Somebody else's signature under the same header.
        let other = Identity::generate("Misty").unwrap();
        let mut forged = backup.as_bytes()[..backup.as_bytes().len() - SIGNATURE_LEN].to_vec();
        let signature = other.key.sign(&[SIGNATURE_DOMAIN, &forged].concat());
        forged.extend_from_slice(&signature.to_bytes());
        assert_eq!(Backup::from_bytes(&forged), Err(BackupError::Malformed));
        // Their own key, sealed as if it were this one's: signed by them, so it says it's theirs.
        assert_eq!(Backup::seal(&other, &code, 1).unwrap().uid(), other.uid());
    }

    #[test]
    fn what_isnt_a_backup_is_refused() {
        let (_, _, backup) = sealed();
        for len in [0, 1, HEADER_LEN, HEADER_LEN + SIGNATURE_LEN, 150, backup.as_bytes().len() - 1] {
            assert_eq!(Backup::from_bytes(&backup.as_bytes()[..len]), Err(BackupError::Malformed), "cut to {len}");
        }
        assert_eq!(Backup::from_bytes(&[FORMAT; MAX_LEN + 1]), Err(BackupError::Malformed));
        assert_eq!(Backup::from_bytes(&[FORMAT; 200]), Err(BackupError::Malformed));
        assert_eq!(Backup::from_text("fireside-identity:v1:AAAA"), Err(BackupError::Malformed));
        let mut longest = Identity::generate("").unwrap();
        longest.nickname = "🔥".repeat(64);
        let longest = Backup::seal(&longest, &RecoveryCode::generate().unwrap(), 0).unwrap();
        assert!(Backup::from_bytes(longest.as_bytes()).is_ok(), "{}", longest.as_bytes().len());
    }

    #[test]
    fn newer_formats_can_be_kept_and_passed_on() {
        let (identity, code, backup) = sealed();
        let mut future = Backup::header(&identity, 1_800_000_000);
        future[0] = 9;
        future.extend_from_slice(b"something else entirely");
        let future = Backup::sign(&identity, future);
        let read = Backup::from_bytes(future.as_bytes()).unwrap();
        assert_eq!((read.uid(), read.made_at()), (identity.uid(), 1_800_000_000));
        assert!(read.is_newer_than(&backup) && !read.is_removal());
        assert_eq!(read.open(&code).unwrap_err(), BackupError::Newer);
        // Of this format, but with nothing like a sealed key in it.
        let mut odd = Backup::header(&identity, 1);
        odd.push(0);
        assert_eq!(Backup::sign(&identity, odd).open(&code).unwrap_err(), BackupError::Malformed);
    }

    #[test]
    fn everyone_settles_on_the_same_one() {
        let (identity, code, old) = sealed();
        let time = |previous, now| Backup::time_after(previous, now);
        assert_eq!(time(None, 5), 5);
        assert_eq!(time(Some(&old), 5), 1_700_000_001, "a clock that's behind");
        assert_eq!(time(Some(&old), i64::MAX), MAX_MADE_AT);
        assert_eq!(time(None, -5), 0);
        // Made on two devices that hadn't heard of each other's.
        let [a, b] = [0, 1].map(|_| Backup::seal(&identity, &code, 1_700_000_001).unwrap());
        assert!(a.is_newer_than(&old) && b.is_newer_than(&old) && !old.is_newer_than(&a));
        assert_ne!(a.is_newer_than(&b), b.is_newer_than(&a));
        assert!(!a.is_newer_than(&a));
        // One from after the end of time would have the last word.
        let mut late = Backup::header(&identity, 0);
        late[33..41].copy_from_slice(&(MAX_MADE_AT + 1).to_be_bytes());
        assert!(Backup::from_bytes(Backup::sign(&identity, late).as_bytes()).is_err());
    }

    #[test]
    fn a_removal_replaces_what_was_there() {
        let (identity, code, old) = sealed();
        let gone = Backup::removed(&identity, Backup::time_after(Some(&old), 0));
        let gone = Backup::from_text(&gone.to_text()).unwrap();
        assert!(gone.is_removal() && gone.is_newer_than(&old) && !old.is_removal());
        assert_eq!(gone.uid(), identity.uid());
        assert_eq!(gone.open(&code).unwrap_err(), BackupError::Removed);
    }

    #[test]
    fn codes_survive_being_written_down() {
        for secret in [[0; 16], [0xFF; 16], *b"0123456789abcdef"] {
            let code = RecoveryCode(Zeroizing::new(secret));
            let text = code.text();
            assert_eq!(text.len(), 34);
            assert!(text.split('-').all(|g| g.len() == 4) && !text.contains(['I', 'L', 'O', 'U']), "{}", *text);
            let sloppy = text.to_lowercase().replace('-', " ").replace('0', "o").replace('1', "l");
            assert_eq!(RecoveryCode::parse(&sloppy), Ok(code.clone()));
            assert_eq!(RecoveryCode::parse(&format!("\n {} \r\n", text.replace('-', ""))), Ok(code));
        }
        // Pinned: codes people have written down have to go on working.
        let known = RecoveryCode(Zeroizing::new(*b"0123456789abcdef"));
        assert_eq!(known.text().as_str(), PINNED);
    }

    const PINNED: &str = "60RK-4CSM-6MV3-EE1S-C5H6-6S35-CR75";

    #[test]
    fn typing_mistakes_are_told_apart_from_a_wrong_code() {
        let text = RecoveryCode(Zeroizing::new([7; 16])).text();
        for (at, c) in text.char_indices().filter(|(_, c)| *c != '-') {
            let mut wrong = text.to_string();
            wrong.replace_range(at..=at, if c == 'Z' { "Y" } else { "Z" });
            assert_eq!(RecoveryCode::parse(&wrong), Err(CodeError::Typo), "{wrong}");
        }
        for not in [
            "",
            "hello",
            &text[1..],
            &format!("{}0", *text),
            &text.replacen(&text[..1], "U", 1),
            "0".repeat(200).as_str(),
        ] {
            assert_eq!(RecoveryCode::parse(not), Err(CodeError::NotACode), "{not}");
        }
    }
}
