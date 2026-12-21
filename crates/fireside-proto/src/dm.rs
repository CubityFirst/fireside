//! Direct messages: what servers store and forward, and the plaintext inside.
//!
//! Servers only ever see a [`SealedDm`] plus who it's from and to. The [`DmEnvelope`] inside is
//! encrypted end to end by the clients (see `fireside_identity::dm` for the construction).

use serde::{Deserialize, Serialize};

use crate::MAX_TEXT_LEN;

/// Envelopes are padded to a multiple of this many bytes, so the ciphertext length only gives
/// away the message length roughly.
pub const PAD_TO: usize = 256;
/// Largest sealed message a server accepts: the longest body, padded, plus the tag, with room
/// for future envelope fields.
pub const MAX_SEALED_DM: usize = 8 * 1024;
/// Most DMs a server puts in one [`crate::ServerMsg::DirectMessages`] frame.
pub const DM_BATCH: usize = 64;
/// Most ids a server acts on in one [`crate::ClientMsg::AckDms`]; it ignores the rest, which
/// come again on the next connect. Clients with more to acknowledge send several.
pub const MAX_DM_ACKS: usize = 4 * DM_BATCH;
/// Extension tag for padding (ignored by readers).
pub const EXT_PADDING: u16 = 0;
/// Extension tag for a [`DmReply`] (postcard).
pub const EXT_REPLY: u16 = 1;

/// An encrypted direct message, as the sender hands it to servers. Opaque to the server.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct SealedDm {
    /// Encryption format (`fireside_identity::dm::FORMAT`).
    pub format: u8,
    /// Random XChaCha20 nonce. Also tells the sender which message a server's reply is about.
    #[serde(with = "serde_bytes")]
    pub nonce: [u8; 24],
    /// Encrypted [`DmEnvelope`] (postcard) followed by the 16-byte Poly1305 tag.
    #[serde(with = "serde_bytes")]
    pub ciphertext: Vec<u8>,
}

/// A stored direct message on its way to you.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Dm {
    /// The server's id for it. Acknowledge with [`crate::ClientMsg::AckDms`] once it's safe.
    pub id: i64,
    pub from_uid: String,
    /// The sender's identity key, as the server knows it. Clients check it hashes to
    /// `from_uid` before using it; the server can't vouch for anything.
    #[serde(with = "serde_bytes")]
    pub from_public_key: [u8; 32],
    pub sealed: SealedDm,
    /// When the server stored it, Unix seconds.
    pub stored_at: i64,
}

/// Why a server didn't take a DM.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum DmRejectReason {
    /// The server has direct messages turned off.
    Disabled,
    /// The recipient has never connected to this server (or is banned from it).
    UnknownRecipient,
    /// The recipient already has the most queued messages the server keeps.
    InboxFull,
    /// Sending too fast. Try again in a little while.
    RateLimited,
    /// Too big, empty, or addressed to yourself.
    Invalid,
    /// You already have the most undelivered messages one person may leave for the recipient.
    TooManyFromYou,
}

impl std::fmt::Display for DmRejectReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Disabled => "direct messages are turned off on this server",
            Self::UnknownRecipient => "they've never been on this server",
            Self::InboxFull => "their inbox on this server is full",
            Self::RateLimited => "sending too fast",
            Self::Invalid => "the server refused the message",
            Self::TooManyFromYou => "too many of your messages are already waiting for them here",
        })
    }
}

/// The plaintext of a direct message.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct DmEnvelope {
    /// Random, chosen by the sender. The same message can arrive through several servers;
    /// recipients keep the first and drop the rest.
    pub id: [u8; 16],
    /// Sender's clock, Unix seconds.
    pub sent_at: i64,
    /// At most [`MAX_TEXT_LEN`] bytes.
    pub body: String,
    /// Room for later fields (replies, edits, attachments) without a format change. Readers skip
    /// tags they don't know.
    pub extensions: Vec<DmExtension>,
}

/// The message a direct message answers, with a preview of it, as in [`crate::reply`]. Clients
/// show their own copy of the original when they have it, and this preview otherwise (another of
/// your devices sent it before this one existed, say).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct DmReply {
    /// [`DmEnvelope::id`] of the original.
    pub id: [u8; 16],
    /// Who wrote it: the sender or the recipient.
    pub author_uid: String,
    /// See [`crate::reply::Original::snippet`].
    pub snippet: String,
    pub images: u8,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct DmExtension {
    pub tag: u16,
    pub data: Vec<u8>,
}

impl DmEnvelope {
    /// Serializes the envelope, padded with an [`EXT_PADDING`] extension to a multiple of
    /// [`PAD_TO`] bytes.
    pub fn to_padded_bytes(&self) -> Vec<u8> {
        let mut padded = self.clone();
        padded.extensions.retain(|e| e.tag != EXT_PADDING);
        let base = postcard::to_stdvec(&padded).expect("envelopes always serialize").len();
        padded.extensions.push(DmExtension { tag: EXT_PADDING, data: Vec::new() });
        // The padding extension costs a few bytes of framing itself (its tag and length, and
        // maybe a longer extension count). Try each plausible overhead; if a varint length step
        // makes the boundary unreachable, aim for the next one.
        let mut target = (base + 8).div_ceil(PAD_TO) * PAD_TO;
        loop {
            for overhead in 2..=6 {
                let Some(fill) = target.checked_sub(base + overhead) else { continue };
                padded.extensions.last_mut().expect("just pushed").data = vec![0; fill];
                let bytes = postcard::to_stdvec(&padded).expect("envelopes always serialize");
                if bytes.len() == target {
                    return bytes;
                }
            }
            target += PAD_TO;
        }
    }

    /// The [`EXT_REPLY`] extension, if there is a readable one.
    pub fn reply(&self) -> Option<DmReply> {
        let ext = self.extensions.iter().find(|e| e.tag == EXT_REPLY)?;
        let mut reply: DmReply = postcard::from_bytes(&ext.data).ok()?;
        // A sender's client cuts the snippet; don't trust it to.
        if reply.snippet.chars().count() > crate::reply::SNIPPET_CHARS
            || reply.snippet.contains(|c: char| c != ' ' && c.is_whitespace())
        {
            reply.snippet = crate::reply::snippet(&reply.snippet).0;
        }
        Some(reply)
    }

    /// Adds (or replaces) the [`EXT_REPLY`] extension.
    pub fn set_reply(&mut self, reply: &DmReply) {
        self.extensions.retain(|e| e.tag != EXT_REPLY);
        let data = postcard::to_stdvec(reply).expect("replies always serialize");
        self.extensions.push(DmExtension { tag: EXT_REPLY, data });
    }

    /// Parses a decrypted envelope and checks the body length.
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let mut envelope: Self = postcard::from_bytes(bytes).ok()?;
        if envelope.body.len() > MAX_TEXT_LEN {
            return None;
        }
        envelope.extensions.retain(|e| e.tag != EXT_PADDING);
        Some(envelope)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn envelopes_pad_to_the_boundary_and_round_trip() {
        for len in [0, 1, 100, 230, 240, 250, 255, 256, 1000, MAX_TEXT_LEN] {
            let envelope =
                DmEnvelope { id: [7; 16], sent_at: 1_766_000_000, body: "x".repeat(len), extensions: vec![] };
            let bytes = envelope.to_padded_bytes();
            assert_eq!(bytes.len() % PAD_TO, 0, "body of {len}");
            assert!(bytes.len() + 16 <= MAX_SEALED_DM);
            assert_eq!(DmEnvelope::from_bytes(&bytes), Some(envelope));
        }
    }

    #[test]
    fn replies_ride_in_an_extension() {
        let mut envelope = DmEnvelope { id: [1; 16], sent_at: 5, body: "yes".into(), extensions: vec![] };
        assert_eq!(envelope.reply(), None);
        let reply = DmReply { id: [9; 16], author_uid: "uid".into(), snippet: "you coming?".into(), images: 0 };
        envelope.set_reply(&reply);
        let back = DmEnvelope::from_bytes(&envelope.to_padded_bytes()).unwrap();
        assert_eq!(back.reply(), Some(reply));
        // Even the longest body with the longest snippet fits.
        let mut big =
            DmEnvelope { id: [1; 16], sent_at: 5, body: "\u{1F525}".repeat(MAX_TEXT_LEN / 4), extensions: vec![] };
        big.set_reply(&DmReply {
            id: [9; 16],
            author_uid: "x".repeat(64),
            snippet: "\u{1F525}".repeat(crate::reply::SNIPPET_CHARS),
            images: 4,
        });
        assert!(big.to_padded_bytes().len() + 16 <= MAX_SEALED_DM);
    }

    #[test]
    fn overlong_bodies_are_refused() {
        let envelope = DmEnvelope { id: [0; 16], sent_at: 0, body: "x".repeat(MAX_TEXT_LEN + 1), extensions: vec![] };
        assert_eq!(DmEnvelope::from_bytes(&postcard::to_stdvec(&envelope).unwrap()), None);
    }
}
