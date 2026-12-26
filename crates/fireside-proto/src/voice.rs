//! Voice datagram layout.
//!
//! The server never decodes audio. It reads the sender's session from the connection, prepends
//! it, and forwards the packet to everyone else in the sender's voice channel (an SFU, like
//! Mumble's server). Server CPU stays tiny no matter how many people talk.
//!
//! ```text
//! client -> server:  [seq: u16 LE][opus frame ...]
//! server -> client:  [session: u32 LE][seq: u16 LE][opus frame ...]
//! ```
//!
//! `seq` increments per packet, wrapping, so receivers can reorder and spot loss in the jitter
//! buffer. A packet is 20 ms of audio, or 10 ms at the highest Opus Music bitrates; receivers read
//! the length and channel count from the Opus TOC byte. An empty Opus payload marks the end of a
//! talk burst.

use crate::SessionId;

/// From here on an app and its server send each other datagrams of one byte, which aren't voice, to find
/// out sooner that the network is back after dropping out (fireside-net's `nudge.rs`). Neither does to an
/// older one, or if it's a browser: that would have it come back later.
pub const NUDGES_SINCE: u32 = crate::automod::SINCE;

/// Largest Opus payload we send in one datagram. Well under typical QUIC datagram limits, and
/// the reason the highest bitrates use 10 ms packets (see `VoiceSettings::MAX_20MS_BITRATE`).
pub const MAX_OPUS_PAYLOAD: usize = 1000;
/// Longest Opus packet, in samples per channel at 48 kHz (120 ms).
pub const MAX_PACKET_SAMPLES: usize = 5760;

/// Samples per channel in an Opus packet at 48 kHz, from its TOC byte and frame count
/// (RFC 6716 section 3.1, like `opus_packet_get_nb_samples`). `None` for an empty or malformed
/// packet.
pub fn packet_samples(packet: &[u8]) -> Option<usize> {
    let &toc = packet.first()?;
    let config = toc >> 3;
    // Per frame, in 48 kHz samples.
    let frame = match config {
        // SILK: 10, 20, 40, 60 ms.
        0..=11 => [480, 960, 1920, 2880][config as usize % 4],
        // Hybrid: 10, 20 ms.
        12..=15 => [480, 960][config as usize % 2],
        // CELT: 2.5, 5, 10, 20 ms.
        _ => [120, 240, 480, 960][config as usize % 4],
    };
    let frames = match toc & 3 {
        0 => 1,
        1 | 2 => 2,
        _ => (*packet.get(1)? & 0x3f) as usize,
    };
    let samples = frame * frames;
    (frames > 0 && samples <= MAX_PACKET_SAMPLES).then_some(samples)
}

/// Builds a client-to-server packet.
pub fn encode_outgoing(seq: u16, opus: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(2 + opus.len());
    out.extend_from_slice(&seq.to_le_bytes());
    out.extend_from_slice(opus);
    out
}

/// Splits a client-to-server packet into `(seq, opus)`.
pub fn decode_outgoing(packet: &[u8]) -> Option<(u16, &[u8])> {
    let (seq, opus) = packet.split_first_chunk::<2>()?;
    Some((u16::from_le_bytes(*seq), opus))
}

/// Turns a client-to-server packet into the server-to-client form by prefixing the sender.
pub fn relay(sender: SessionId, packet: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + packet.len());
    out.extend_from_slice(&sender.to_le_bytes());
    out.extend_from_slice(packet);
    out
}

/// Splits a server-to-client packet into `(sender, seq, opus)`.
pub fn decode_relayed(packet: &[u8]) -> Option<(SessionId, u16, &[u8])> {
    let (sender, rest) = packet.split_first_chunk::<4>()?;
    let (seq, opus) = decode_outgoing(rest)?;
    Some((SessionId::from_le_bytes(*sender), seq, opus))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What finds out whether the network is back is one of these (see [`NUDGES_SINCE`]).
    #[test]
    fn a_single_byte_is_no_voice_packet() {
        assert_eq!(decode_outgoing(&[0]), None);
        assert_eq!(decode_relayed(&[0]), None);
    }

    #[test]
    fn relay_round_trips() {
        let packet = encode_outgoing(65535, b"opus");
        let relayed = relay(42, &packet);
        assert_eq!(decode_relayed(&relayed), Some((42, 65535, &b"opus"[..])));
        assert_eq!(decode_outgoing(&[1]), None);
    }
}
