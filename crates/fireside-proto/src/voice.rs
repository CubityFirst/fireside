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

/// Largest Opus payload we send in one datagram. Well under typical QUIC datagram limits, and
/// the reason the highest bitrates use 10 ms packets (see `VoiceSettings::MAX_20MS_BITRATE`).
pub const MAX_OPUS_PAYLOAD: usize = 1000;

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

    #[test]
    fn relay_round_trips() {
        let packet = encode_outgoing(65535, b"opus");
        let relayed = relay(42, &packet);
        assert_eq!(decode_relayed(&relayed), Some((42, 65535, &b"opus"[..])));
        assert_eq!(decode_outgoing(&[1]), None);
    }
}
