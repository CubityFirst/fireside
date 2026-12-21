//! A server's soundboard: short clips that anyone in a voice channel can play to everyone there
//! ([`ClientMsg::PlaySound`](crate::ClientMsg::PlaySound)), and that each person can pick as
//! their entry sound, played instead of the join chime when they join a voice channel
//! ([`UserInfo::entry_sound`](crate::UserInfo::entry_sound)).
//!
//! The list rides on [`ServerInfo`](crate::ServerInfo). Clips are fetched by hash like images,
//! and played by each client from its own copy, so nothing goes through anyone's microphone.
//!
//! A clip is already Opus, so the server never decodes audio and clients don't need to read
//! audio files to play one: [`MAGIC`], then each packet as a little-endian `u16` length and the
//! packet. The uploading client converts whatever file it was given.

use serde::{Deserialize, Serialize};

use crate::ImageHash;
use crate::voice::{MAX_OPUS_PAYLOAD, packet_samples};

/// Stays with a sound through renames, and isn't given to another one after it's deleted, so an
/// entry sound never turns into a different one.
pub type SoundId = u32;

/// The protocol version that brought the soundboard and entry sounds.
pub const SOUNDBOARD_SINCE: u32 = 26;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Sound {
    pub id: SoundId,
    /// See [`clean_name`].
    pub name: String,
    /// SHA-256 of the clip. Fetch it with [`ClientMsg::FetchSound`](crate::ClientMsg::FetchSound).
    pub clip: ImageHash,
}

/// Most sounds a server keeps.
pub const MAX_SOUNDS: usize = 50;
pub const MAX_NAME_CHARS: usize = 32;
/// Longest clip, in milliseconds.
pub const MAX_CLIP_MS: usize = 5_000;
/// Largest clip a server accepts.
pub const MAX_CLIP_BYTES: usize = 128 * 1024;
/// How soon after playing a sound someone can play another.
pub const PLAY_COOLDOWN_MS: u64 = 1_000;
/// What every clip starts with.
pub const MAGIC: &[u8; 4] = b"FSD1";

/// Trimmed. `None` unless 1..=[`MAX_NAME_CHARS`] characters, none of them control characters.
pub fn clean_name(raw: &str) -> Option<String> {
    crate::clean_name(raw, MAX_NAME_CHARS)
}

/// Packs Opus packets into a clip.
pub fn pack<'a>(packets: impl IntoIterator<Item = &'a [u8]>) -> Vec<u8> {
    let mut out = MAGIC.to_vec();
    for packet in packets {
        out.extend_from_slice(&(packet.len() as u16).to_le_bytes());
        out.extend_from_slice(packet);
    }
    out
}

/// The Opus packets in a clip, or why it isn't one: each packet well formed, and at most
/// [`MAX_CLIP_MS`] of audio and [`MAX_CLIP_BYTES`] in all.
pub fn unpack(clip: &[u8]) -> Result<Vec<&[u8]>, &'static str> {
    if clip.len() > MAX_CLIP_BYTES {
        return Err("sounds can be at most 128 KB");
    }
    let mut rest = clip.strip_prefix(MAGIC).ok_or("that isn't a Fireside sound")?;
    let (mut packets, mut samples) = (Vec::new(), 0);
    while !rest.is_empty() {
        let (len, after) = rest.split_first_chunk::<2>().ok_or("the sound is cut short")?;
        let len = u16::from_le_bytes(*len) as usize;
        if len == 0 || len > MAX_OPUS_PAYLOAD || after.len() < len {
            return Err("the sound is damaged");
        }
        let packet = &after[..len];
        samples += packet_samples(packet).ok_or("the sound is damaged")?;
        packets.push(packet);
        rest = &after[len..];
    }
    if packets.is_empty() {
        return Err("the sound is empty");
    }
    if samples > MAX_CLIP_MS * 48 {
        return Err("sounds can be at most 5 seconds long");
    }
    Ok(packets)
}

/// Checks a clip (see [`unpack`]) and returns its hash.
pub fn validate(clip: &[u8]) -> Result<ImageHash, &'static str> {
    unpack(clip)?;
    Ok(crate::image::hash(clip))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A CELT 20 ms packet.
    const PACKET: [u8; 3] = [31 << 3, 1, 2];

    #[test]
    fn clips_round_trip_and_stay_short() {
        let clip = pack([&PACKET[..], &PACKET[..]]);
        assert_eq!(unpack(&clip), Ok(vec![&PACKET[..], &PACKET[..]]));
        assert_eq!(validate(&clip), Ok(crate::image::hash(&clip)));

        // 5 seconds is fine, a packet more isn't.
        let five = vec![&PACKET[..]; MAX_CLIP_MS / 20];
        assert!(validate(&pack(five.iter().copied())).is_ok());
        let more = vec![&PACKET[..]; MAX_CLIP_MS / 20 + 1];
        assert!(validate(&pack(more.iter().copied())).is_err());
    }

    #[test]
    fn refuses_anything_else() {
        assert!(validate(b"RIFF....WAVE").is_err());
        assert!(validate(MAGIC).is_err(), "empty");
        let mut cut = pack([&PACKET[..]]);
        cut.pop();
        assert!(validate(&cut).is_err());
        assert!(validate(&pack([&[][..]])).is_err(), "empty packet");
        assert_eq!(clean_name("  air horn "), Some("air horn".into()));
        assert_eq!(clean_name(" "), None);
    }
}
