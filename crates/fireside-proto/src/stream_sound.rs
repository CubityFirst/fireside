//! The sound of a screen share: the shared application's own, for the people watching it.
//!
//! It travels in datagrams beside [`voice`], as Opus, 20 ms to a packet, laid out as a voice
//! packet whose payload starts with [`TAG`], which no Opus packet can (RFC 6716 calls a packet of
//! no frames invalid):
//!
//! ```text
//! client -> server:                    [seq: u16 LE][TAG][stream: u8][captured: u64 LE][opus ...]
//! server -> client:  [session: u32 LE][seq: u16 LE][TAG][stream: u8][captured: u64 LE][opus ...]
//! ```
//!
//! `captured` is on the same clock as [`FrameHeader::captured_us`], so a viewer can keep the sound
//! in step with the picture. `seq` counts this stream's packets. An empty Opus payload says the
//! application went quiet; nothing is sent until it makes a sound again.
//!
//! # Who gets it
//!
//! Only viewers, and only those that asked ([`crate::ClientMsg::WatchVideo`]'s `sound`), so
//! clients from before this never see one of these packets. Servers from before it would take one
//! for voice, so clients send them only where [`Limits::max_sound_bitrate`] allows some.
//!
//! [`voice`]: crate::voice
//! [`FrameHeader::captured_us`]: crate::video::FrameHeader::captured_us
//! [`Limits::max_sound_bitrate`]: crate::video::Limits::max_sound_bitrate

use crate::video::StreamId;
use crate::voice::{self, MAX_OPUS_PAYLOAD};

/// A stereo CELT packet with a frame count of zero.
pub const TAG: [u8; 2] = [0xff, 0x00];
/// Bytes before the Opus payload in the client-to-server form.
pub const HEADER_LEN: usize = 2 + TAG.len() + 1 + 8;
/// Packets a second.
pub const PACKETS_PER_SECOND: u32 = 50;
/// What servers allow unless configured otherwise, in bits per second.
pub const DEFAULT_BITRATE: u32 = 128_000;
/// The least and most a server can allow, other than none. The most still fits 20 ms in
/// [`MAX_OPUS_PAYLOAD`].
pub const BITRATES: std::ops::RangeInclusive<u32> = 32_000..=256_000;

/// One packet of a stream's sound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SoundPacket<'a> {
    pub seq: u16,
    pub stream: StreamId,
    /// When its first sample was captured: the sharer's wall clock, microseconds since the Unix
    /// epoch.
    pub captured_us: u64,
    pub opus: &'a [u8],
}

impl<'a> SoundPacket<'a> {
    /// The client-to-server form. The server prefixes the sender with [`voice::relay`].
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(HEADER_LEN + self.opus.len());
        out.extend_from_slice(&self.seq.to_le_bytes());
        out.extend_from_slice(&TAG);
        out.push(self.stream);
        out.extend_from_slice(&self.captured_us.to_le_bytes());
        out.extend_from_slice(self.opus);
        out
    }

    /// Reads a voice packet's payload as this, if that's what it is.
    pub fn from_payload(seq: u16, payload: &'a [u8]) -> Option<Self> {
        let (&[stream, ref captured @ ..], opus) = payload.strip_prefix(&TAG)?.split_first_chunk::<9>()?;
        let captured_us = u64::from_le_bytes(*captured);
        (opus.len() <= MAX_OPUS_PAYLOAD).then_some(Self { seq, stream, captured_us, opus })
    }
}

/// Whether a voice packet's payload is meant as a stream's sound, readable or not. It's never voice.
pub fn is_sound(payload: &[u8]) -> bool {
    payload.starts_with(&TAG)
}

/// Splits a client-to-server datagram, if it's a stream's sound.
pub fn decode_outgoing(packet: &[u8]) -> Option<SoundPacket<'_>> {
    let (seq, payload) = voice::decode_outgoing(packet)?;
    SoundPacket::from_payload(seq, payload)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packets_round_trip_through_the_server() {
        let packet = SoundPacket { seq: 65_535, stream: 3, captured_us: 1_700_000_000_123_456, opus: b"opus" };
        let sent = packet.encode();
        assert_eq!(sent.len(), HEADER_LEN + 4);
        assert_eq!(decode_outgoing(&sent), Some(packet));
        let relayed = voice::relay(42, &sent);
        let (sender, seq, payload) = voice::decode_relayed(&relayed).unwrap();
        assert_eq!((sender, SoundPacket::from_payload(seq, payload)), (42, Some(packet)));
        let quiet = SoundPacket { opus: b"", ..packet };
        assert_eq!(decode_outgoing(&quiet.encode()), Some(quiet));
    }

    #[test]
    fn voice_and_sound_cant_be_mistaken_for_each_other() {
        // Every Opus packet that can be voice, by its first two bytes.
        for toc in 0..=255u8 {
            for second in 0..=255u8 {
                let packet = voice::encode_outgoing(1, &[toc, second, 1, 2, 3, 4, 5, 6, 7, 8, 9]);
                let readable = voice::packet_samples(&packet[2..]).is_some();
                assert!(!(readable && decode_outgoing(&packet).is_some()), "{toc} {second}");
            }
        }
        assert_eq!(decode_outgoing(&voice::encode_outgoing(1, &[])), None);
        // Cut short, or too long: not sound to play, and not voice either.
        let sent = SoundPacket { seq: 1, stream: 0, captured_us: 5, opus: &[0; MAX_OPUS_PAYLOAD + 1] }.encode();
        for bad in [&sent[..], &sent[..HEADER_LEN - 1]] {
            assert_eq!(decode_outgoing(bad), None);
            assert!(is_sound(&bad[2..]));
            assert_eq!(voice::packet_samples(&bad[2..]), None);
        }
    }
}
