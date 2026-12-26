//! Direct messages: what servers store and forward, and the plaintext inside.
//!
//! Servers only ever see a [`SealedDm`] plus who it's from and to. The [`DmEnvelope`] inside is
//! encrypted end to end by the clients (see `fireside_identity::dm` for the construction).

use serde::{Deserialize, Serialize};

use crate::MAX_TEXT_LEN;
use crate::attachment::{self, AttachmentId};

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
/// Extension tag for the message's files, a `Vec` of [`DmAttachment`] (postcard).
pub const EXT_ATTACHMENTS: u16 = 2;
/// Extension tag for the previews of those files, in the same order: a `Vec` of
/// `Option<`[`DmPreview`]`>` (postcard).
pub const EXT_PREVIEWS: u16 = 3;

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
    /// Files the message names aren't on this server (any more). Only sent about messages with
    /// files, so clients from before [`crate::attachment::SINCE`] never see it.
    FilesMissing,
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
            Self::FilesMissing => "the server no longer has the files you sent with it",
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
    /// The reply, the files and padding (the `EXT_*` tags), with room for later fields without a
    /// format change. Readers skip tags they don't know.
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

/// A file on a direct message. The servers that hold it only have it encrypted with `key`, under
/// `id`; everything here is inside the encrypted message.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq)]
pub struct DmAttachment {
    pub id: AttachmentId,
    /// Random, for this file only (see `fireside_identity::file`).
    pub key: [u8; 32],
    pub name: String,
    pub media_type: String,
    /// Of the file itself, before padding and encryption.
    pub size: u64,
    /// A small copy of the picture it is, if its sender made one. Travels in [`EXT_PREVIEWS`], as
    /// readers from before there were any know every field of this.
    #[serde(skip)]
    pub preview: Option<DmPreview>,
}

/// The preview of a file on a direct message (see [`crate::attachment`]): another encrypted file.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq)]
pub struct DmPreview {
    pub id: AttachmentId,
    pub key: [u8; 32],
    /// Before padding and encryption.
    pub size: u64,
}

impl std::fmt::Debug for DmPreview {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DmPreview").field("id", &self.id).field("size", &self.size).finish_non_exhaustive()
    }
}

impl std::fmt::Debug for DmAttachment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Not the key, which would end up in logs.
        f.debug_struct("DmAttachment").field("id", &self.id).field("size", &self.size).finish_non_exhaustive()
    }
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

    /// The files in the [`EXT_ATTACHMENTS`] extension with their previews, and with their names and
    /// types made safe to use. Leaves out what no client would have sent: too many, or too big.
    pub fn attachments(&self) -> Vec<DmAttachment> {
        let Some(ext) = self.extensions.iter().find(|e| e.tag == EXT_ATTACHMENTS) else { return Vec::new() };
        let mut files: Vec<DmAttachment> = postcard::from_bytes(&ext.data).unwrap_or_default();
        files.truncate(attachment::MAX_PER_MESSAGE);
        let previews = self.extensions.iter().find(|e| e.tag == EXT_PREVIEWS);
        let previews: Vec<Option<DmPreview>> =
            previews.and_then(|ext| postcard::from_bytes(&ext.data).ok()).unwrap_or_default();
        // Files are told apart by their ids, so none may pass for another.
        let mut ids: Vec<AttachmentId> = files.iter().map(|f| f.id).collect();
        for (file, preview) in files.iter_mut().zip(previews) {
            file.preview = preview.filter(|p| attachment::preview_fits(p.size, file.size) && !ids.contains(&p.id));
            ids.extend(file.preview.as_ref().map(|p| p.id));
        }
        files.retain(|f| f.size <= attachment::MAX_FILE_BYTES);
        for file in &mut files {
            file.name = attachment::clean_name(&file.name);
            file.media_type = attachment::clean_media_type(&file.media_type);
        }
        files
    }

    /// Adds (or replaces) the [`EXT_ATTACHMENTS`] and [`EXT_PREVIEWS`] extensions.
    pub fn set_attachments(&mut self, files: &[DmAttachment]) {
        self.extensions.retain(|e| e.tag != EXT_ATTACHMENTS && e.tag != EXT_PREVIEWS);
        if files.iter().any(|f| f.preview.is_some()) {
            let previews: Vec<&Option<DmPreview>> = files.iter().map(|f| &f.preview).collect();
            let data = postcard::to_stdvec(&previews).expect("previews always serialize");
            self.extensions.push(DmExtension { tag: EXT_PREVIEWS, data });
        }
        if !files.is_empty() {
            let data = postcard::to_stdvec(files).expect("attachments always serialize");
            self.extensions.push(DmExtension { tag: EXT_ATTACHMENTS, data });
        }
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
    }

    fn file(n: u8) -> DmAttachment {
        DmAttachment {
            id: AttachmentId([n; 16]),
            key: [n; 32],
            name: format!("{n}.png"),
            media_type: "image/png".into(),
            size: 1234,
            preview: None,
        }
    }

    fn with_preview(n: u8, preview: u8) -> DmAttachment {
        let preview = DmPreview { id: AttachmentId([preview; 16]), key: [preview; 32], size: 99 };
        DmAttachment { preview: Some(preview), ..file(n) }
    }

    #[test]
    fn files_ride_in_an_extension() {
        let mut envelope = DmEnvelope { id: [1; 16], sent_at: 5, body: String::new(), extensions: vec![] };
        assert_eq!(envelope.attachments(), []);
        envelope.set_attachments(&[file(1), file(2)]);
        let back = DmEnvelope::from_bytes(&envelope.to_padded_bytes()).unwrap();
        assert_eq!(back.attachments(), [file(1), file(2)]);
        assert!(!format!("{back:?} {:?}", back.attachments()).contains("1.png"), "nothing private in a log line");

        // Everything at its longest at once still fits what servers take.
        let mut big = DmEnvelope { id: [1; 16], sent_at: i64::MAX, body: "x".repeat(MAX_TEXT_LEN), extensions: vec![] };
        big.set_reply(&DmReply {
            id: [9; 16],
            author_uid: "x".repeat(64),
            snippet: "\u{1F525}".repeat(crate::reply::SNIPPET_CHARS),
            images: 4,
        });
        let longest = DmAttachment {
            name: "n".repeat(attachment::MAX_NAME),
            media_type: "t".repeat(attachment::MAX_MEDIA_TYPE),
            size: attachment::MAX_FILE_BYTES,
            ..with_preview(3, 4)
        };
        let longest = DmAttachment {
            preview: longest.preview.clone().map(|p| DmPreview { size: attachment::MAX_PREVIEW_BYTES, ..p }),
            ..longest
        };
        big.set_attachments(&vec![longest; attachment::MAX_PER_MESSAGE]);
        assert!(big.to_padded_bytes().len() + 16 <= MAX_SEALED_DM);
    }

    #[test]
    fn previews_ride_beside_the_files() {
        let mut envelope = DmEnvelope { id: [1; 16], sent_at: 5, body: String::new(), extensions: vec![] };
        let files = [file(1), with_preview(2, 9), file(3)];
        envelope.set_attachments(&files);
        let back = DmEnvelope::from_bytes(&envelope.to_padded_bytes()).unwrap();
        assert_eq!(back.attachments(), files);
        assert!(!format!("{:?}", back.attachments()).contains("key"));

        // An app from before previews reads the files as it always did.
        #[derive(Deserialize)]
        struct Old {
            id: AttachmentId,
            _key: [u8; 32],
            _name: String,
            _media_type: String,
            size: u64,
        }
        let ext = envelope.extensions.iter().find(|e| e.tag == EXT_ATTACHMENTS).unwrap();
        let (old, rest): (Vec<Old>, _) = postcard::take_from_bytes(&ext.data).unwrap();
        assert!(rest.is_empty());
        assert!(old.iter().map(|f| (f.id, f.size)).eq(files.iter().map(|f| (f.id, f.size))));

        // Without any there's nothing extra.
        envelope.set_attachments(&[file(1)]);
        assert_eq!(envelope.extensions.len(), 1);
    }

    #[test]
    fn a_peers_previews_arent_trusted() {
        let mut envelope = DmEnvelope { id: [1; 16], sent_at: 5, body: String::new(), extensions: vec![] };
        let sized = |n, size| {
            let of = with_preview(n, n + 100);
            DmAttachment { preview: of.preview.clone().map(|p| DmPreview { size, ..p }), size: 1 << 20, ..of }
        };
        let kept = |envelope: &DmEnvelope| -> Vec<bool> {
            envelope.attachments().iter().map(|f| f.preview.is_some()).collect()
        };
        envelope.set_attachments(&[
            sized(1, 5),
            sized(2, attachment::MAX_PREVIEW_BYTES + 1),
            sized(3, u64::MAX),
            sized(4, 0),
        ]);
        assert_eq!(kept(&envelope), [true, false, false, false]);
        // One that says it's a file of the message, itself, or another's preview.
        envelope.set_attachments(&[with_preview(1, 2), with_preview(2, 2), with_preview(3, 9), with_preview(4, 9)]);
        assert_eq!(kept(&envelope), [false, false, true, false]);
        // A file that's left out takes its preview along, not the next one's.
        let huge = DmAttachment { size: u64::MAX, ..with_preview(1, 8) };
        envelope.set_attachments(&[huge, with_preview(2, 9)]);
        assert_eq!(envelope.attachments(), [with_preview(2, 9)]);
        // Garbage, or more of them than files.
        for data in [vec![0xFF; 9], postcard::to_stdvec(&vec![with_preview(1, 9).preview; 50]).unwrap()] {
            envelope.set_attachments(&[file(1)]);
            envelope.extensions.push(DmExtension { tag: EXT_PREVIEWS, data });
            assert_eq!(envelope.attachments().len(), 1);
        }
    }

    #[test]
    fn a_peers_file_details_arent_trusted() {
        let mut envelope = DmEnvelope { id: [1; 16], sent_at: 5, body: String::new(), extensions: vec![] };
        let nasty = DmAttachment { name: "../../run\u{202e}gpj.exe".into(), media_type: "<b>".into(), ..file(1) };
        let huge = DmAttachment { size: u64::MAX, ..file(2) };
        envelope.set_attachments(&[nasty, huge]);
        let files = envelope.attachments();
        assert_eq!(files.len(), 1);
        assert_eq!((files[0].name.as_str(), files[0].media_type.as_str()), ("rungpj.exe", attachment::UNKNOWN_TYPE));
        envelope.set_attachments(&vec![file(1); 50]);
        assert_eq!(envelope.attachments().len(), attachment::MAX_PER_MESSAGE);
        envelope.extensions = vec![DmExtension { tag: EXT_ATTACHMENTS, data: vec![0xFF; 9] }];
        assert_eq!(envelope.attachments(), []);
    }

    #[test]
    fn overlong_bodies_are_refused() {
        let envelope = DmEnvelope { id: [0; 16], sent_at: 0, body: "x".repeat(MAX_TEXT_LEN + 1), extensions: vec![] };
        assert_eq!(DmEnvelope::from_bytes(&postcard::to_stdvec(&envelope).unwrap()), None);
    }
}
