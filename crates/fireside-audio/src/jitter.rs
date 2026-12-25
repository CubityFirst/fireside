//! Per-sender jitter buffer.
//!
//! Voice datagrams arrive late, early, out of order or not at all. The buffer holds a few packets
//! keyed by the sender's wrapping `u16` sequence number (one per packet) and hands them out in
//! order, one per [`JitterBuffer::pop`]. Packets are 20 ms, or 10 ms at the highest Opus Music
//! bitrates, and the length can change mid-stream, so the mixer pops until it has a 20 ms tick's
//! worth of audio, and every limit below is a duration: the buffered packets' lengths (read from
//! their Opus TOC bytes) summed, with the latest packet's length standing in for gaps:
//!
//! - **Priming:** playout starts once [`PRIME_MS`] of audio is buffered (or after waiting that
//!   long), which absorbs normal network jitter.
//! - **Reordering:** packets are slotted by sequence number; late ones (already played) are
//!   dropped.
//! - **Loss:** a missing packet is concealed. If the next packet is already here its in-band FEC
//!   can rebuild the lost one ([`Playout::Recover`]); otherwise Opus PLC fills in
//!   ([`Playout::Conceal`]).
//! - **Latency cap:** if more than [`MAX_MS`] piles up (the sender's clock runs fast, or a burst
//!   arrived at once) the oldest packets are dropped down to [`TARGET_MS`].
//! - **End of burst:** an empty payload ends playout until the next burst primes again. A sender
//!   that vanishes without one is concealed for [`MAX_CONCEALED_MS`], then goes idle.

use std::collections::BTreeMap;

use crate::codec::packet_samples;
use crate::{FRAME_MS, FRAME_SAMPLES, SAMPLE_RATE};

/// Audio buffered before playout starts.
pub const PRIME_MS: u32 = 40;
/// What the latency cap trims back to.
pub const TARGET_MS: u32 = 60;
/// Most audio held before trimming.
pub const MAX_MS: u32 = 100;
/// Concealment in a row with nothing buffered before giving up on a talk burst.
pub const MAX_CONCEALED_MS: u32 = 100;
/// A sequence jump bigger than this means the sender restarted; start over rather than wait.
const RESET_DISTANCE: i32 = 250;

/// What to play for the next packet slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Playout {
    /// Nothing to play: idle, priming, or just after the end of a burst.
    Silent,
    /// Decode this frame.
    Packet(Vec<u8>),
    /// This frame was lost; conceal it with packet loss concealment.
    Conceal,
    /// This frame was lost but the next one (given) is here; rebuild it from that packet's FEC.
    Recover(Vec<u8>),
}

#[derive(Debug, Default)]
pub struct JitterBuffer {
    /// Sequence number of the next frame to play. `None` while idle.
    head: Option<u16>,
    playing: bool,
    /// Pops spent priming. Each is one 20 ms mixer tick, since the mixer stops asking for the
    /// tick when it gets [`Playout::Silent`].
    waited: u32,
    /// Samples concealed in a row with an empty buffer.
    concealed: usize,
    /// Buffered packets by distance from `head`.
    frames: BTreeMap<u16, Vec<u8>>,
    /// Length of the latest packet in samples per channel; 0 until one arrives.
    packet_samples: usize,
    /// Frames dropped as late or by the latency cap, for diagnostics.
    pub dropped: u64,
}

impl JitterBuffer {
    pub fn new() -> Self {
        Self::default()
    }

    /// True when nothing is buffered or playing.
    pub fn is_idle(&self) -> bool {
        self.head.is_none()
    }

    pub fn is_playing(&self) -> bool {
        self.playing
    }

    /// Packets currently buffered (from the head to the newest, gaps included).
    pub fn depth(&self) -> u16 {
        self.frames.keys().next_back().map_or(0, |&d| d + 1)
    }

    /// Length of the sender's latest packet, in samples per channel at 48 kHz.
    pub fn packet_samples(&self) -> usize {
        if self.packet_samples == 0 { FRAME_SAMPLES } else { self.packet_samples }
    }

    /// Audio buffered from the head to the newest packet, in samples per channel. A gap (or an
    /// unreadable packet) counts as long as the latest packet.
    fn buffered(&self) -> usize {
        (0..self.depth()).map(|d| self.slot_samples(self.frames.get(&d).map(Vec::as_slice))).sum()
    }

    /// What one slot counts for in [`Self::buffered`].
    fn slot_samples(&self, frame: Option<&[u8]>) -> usize {
        frame.and_then(packet_samples).unwrap_or_else(|| self.packet_samples())
    }

    pub fn reset(&mut self) {
        let dropped = self.dropped;
        let packet_samples = self.packet_samples;
        *self = Self { dropped, packet_samples, ..Self::default() };
    }

    /// Adds a received packet. An empty `opus` marks the end of a talk burst.
    pub fn push(&mut self, seq: u16, opus: Vec<u8>) {
        if let Some(samples) = packet_samples(&opus) {
            self.packet_samples = samples;
        }
        let Some(head) = self.head else {
            self.head = Some(seq);
            self.frames.insert(0, opus);
            return;
        };
        let distance = seq.wrapping_sub(head) as i16 as i32;
        // While priming, an earlier packet becomes the head, so what counts is how far it is from the
        // newest one: numbers that keep falling mustn't stretch the buffer without end.
        let moves_head = distance < 0 && !self.playing;
        let span = if moves_head { i32::from(self.depth()) - 1 - distance } else { distance.abs() };
        if span > RESET_DISTANCE {
            self.reset();
            self.head = Some(seq);
            self.frames.insert(0, opus);
            return;
        }
        if distance < 0 {
            if self.playing {
                self.dropped += 1; // Too late, its slot has been played.
                return;
            }
            // Still priming: an earlier packet arrived after a later one. Move the head back.
            let shift = (-distance) as u16;
            self.frames = std::mem::take(&mut self.frames).into_iter().map(|(d, f)| (d + shift, f)).collect();
            self.head = Some(seq);
            self.frames.insert(0, opus);
            return;
        }
        self.frames.entry(distance as u16).or_insert(opus);
        if !self.playing {
            return;
        }
        let mut buffered = self.buffered();
        if buffered > samples(MAX_MS) {
            while buffered > samples(TARGET_MS) {
                let frame = self.advance();
                buffered -= self.slot_samples(frame.as_deref());
                if frame.is_some() {
                    self.dropped += 1;
                }
            }
        }
    }

    /// Moves the head forward one frame, returning what was in its slot.
    fn advance(&mut self) -> Option<Vec<u8>> {
        let frame = self.frames.remove(&0);
        self.frames = std::mem::take(&mut self.frames).into_iter().map(|(d, f)| (d - 1, f)).collect();
        self.head = self.head.map(|h| h.wrapping_add(1));
        frame
    }

    /// What to play next. Called once per packet slot: [`Playout::Silent`] means nothing more
    /// this tick.
    pub fn pop(&mut self) -> Playout {
        if self.head.is_none() {
            return Playout::Silent;
        }
        if !self.playing {
            self.waited += 1;
            let has_end = self.frames.values().any(Vec::is_empty);
            if self.buffered() >= samples(PRIME_MS) || self.waited >= PRIME_MS / FRAME_MS || has_end {
                self.playing = true;
                self.waited = 0;
            } else {
                return Playout::Silent;
            }
        }
        match self.advance() {
            Some(frame) if frame.is_empty() => {
                // End of burst. Anything after it belongs to the next burst, which primes anew.
                self.playing = false;
                self.concealed = 0;
                if self.frames.is_empty() {
                    self.head = None;
                }
                Playout::Silent
            }
            Some(frame) => {
                self.concealed = 0;
                Playout::Packet(frame)
            }
            None if self.frames.is_empty() => {
                self.concealed += self.packet_samples();
                if self.concealed > samples(MAX_CONCEALED_MS) {
                    self.reset();
                    Playout::Silent
                } else {
                    Playout::Conceal
                }
            }
            None => {
                self.concealed = 0;
                match self.frames.get(&0) {
                    Some(next) if !next.is_empty() => Playout::Recover(next.clone()),
                    _ => Playout::Conceal,
                }
            }
        }
    }
}

/// Samples per channel at 48 kHz in `ms`.
fn samples(ms: u32) -> usize {
    (SAMPLE_RATE / 1000 * ms) as usize
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 20 ms packet (CELT fullband TOC) tagged `n`.
    fn frame(n: u8) -> Vec<u8> {
        vec![31 << 3, n]
    }

    /// A 10 ms packet tagged `n`.
    fn short(n: u8) -> Vec<u8> {
        vec![30 << 3, n]
    }

    /// The limits in 20 ms packets.
    const MAX_FRAMES: u16 = (MAX_MS / FRAME_MS) as u16;
    const MAX_CONCEALED: u32 = MAX_CONCEALED_MS / FRAME_MS;

    fn drain(jb: &mut JitterBuffer, ticks: usize) -> Vec<Playout> {
        (0..ticks).map(|_| jb.pop()).collect()
    }

    #[test]
    fn primes_then_plays_in_order() {
        let mut jb = JitterBuffer::new();
        assert_eq!(jb.pop(), Playout::Silent);
        jb.push(10, frame(10));
        jb.push(11, frame(11));
        jb.push(12, frame(12));
        assert_eq!(
            drain(&mut jb, 3),
            vec![Playout::Packet(frame(10)), Playout::Packet(frame(11)), Playout::Packet(frame(12))]
        );
    }

    #[test]
    fn waits_before_playing_a_lone_packet() {
        let mut jb = JitterBuffer::new();
        jb.push(0, frame(0));
        assert_eq!(jb.pop(), Playout::Silent);
        assert_eq!(jb.pop(), Playout::Packet(frame(0)));
    }

    #[test]
    fn reorders() {
        let mut jb = JitterBuffer::new();
        jb.push(5, frame(5));
        jb.push(4, frame(4)); // Arrived late while priming: becomes the head.
        jb.push(7, frame(7));
        jb.push(6, frame(6));
        let out = drain(&mut jb, 4);
        assert_eq!(out, (4..8).map(|n| Playout::Packet(frame(n))).collect::<Vec<_>>());
    }

    #[test]
    fn conceals_loss_with_fec_when_the_next_frame_is_here() {
        let mut jb = JitterBuffer::new();
        jb.push(1, frame(1));
        jb.push(3, frame(3));
        jb.push(4, frame(4));
        assert_eq!(
            drain(&mut jb, 4),
            vec![
                Playout::Packet(frame(1)),
                Playout::Recover(frame(3)),
                Playout::Packet(frame(3)),
                Playout::Packet(frame(4)),
            ]
        );
    }

    #[test]
    fn conceals_with_plc_when_two_in_a_row_are_lost() {
        let mut jb = JitterBuffer::new();
        jb.push(1, frame(1));
        jb.push(4, frame(4));
        assert_eq!(
            drain(&mut jb, 4),
            vec![Playout::Packet(frame(1)), Playout::Conceal, Playout::Recover(frame(4)), Playout::Packet(frame(4))]
        );
    }

    #[test]
    fn drops_late_packets() {
        let mut jb = JitterBuffer::new();
        jb.push(1, frame(1));
        jb.push(2, frame(2));
        assert_eq!(jb.pop(), Playout::Packet(frame(1)));
        jb.push(1, frame(1));
        assert_eq!(jb.dropped, 1);
        assert_eq!(jb.pop(), Playout::Packet(frame(2)));
    }

    #[test]
    fn wraps_around() {
        let mut jb = JitterBuffer::new();
        jb.push(65534, frame(1));
        jb.push(65535, frame(2));
        jb.push(0, frame(3));
        jb.push(1, frame(4));
        assert_eq!(drain(&mut jb, 4), (1..=4).map(|n| Playout::Packet(frame(n))).collect::<Vec<_>>());
    }

    #[test]
    fn end_of_burst_stops_playout_and_next_burst_primes_again() {
        let mut jb = JitterBuffer::new();
        jb.push(1, frame(1));
        jb.push(2, Vec::new());
        assert_eq!(drain(&mut jb, 3), vec![Playout::Packet(frame(1)), Playout::Silent, Playout::Silent]);
        assert!(jb.is_idle());
        jb.push(3, frame(3));
        assert_eq!(jb.pop(), Playout::Silent); // Priming.
        jb.push(4, frame(4));
        assert_eq!(drain(&mut jb, 2), vec![Playout::Packet(frame(3)), Playout::Packet(frame(4))]);
    }

    #[test]
    fn a_short_burst_with_its_end_marker_plays_immediately() {
        let mut jb = JitterBuffer::new();
        jb.push(9, frame(9));
        jb.push(10, Vec::new());
        assert_eq!(jb.pop(), Playout::Packet(frame(9)));
    }

    #[test]
    fn caps_latency() {
        let mut jb = JitterBuffer::new();
        jb.push(0, frame(0));
        jb.push(1, frame(1));
        assert_eq!(jb.pop(), Playout::Packet(frame(0)));
        // A pile-up beyond the cap is trimmed back to the target depth, oldest first.
        for n in 2..=10 {
            jb.push(n, frame(n as u8));
        }
        assert!(jb.depth() <= MAX_FRAMES, "depth {}", jb.depth());
        // Trimmed at 6 (to 4..=6) and again at 9 (to 7..=9).
        assert_eq!(jb.pop(), Playout::Packet(frame(7)));
        assert!(jb.dropped > 0);
    }

    #[test]
    fn gives_up_after_the_sender_vanishes() {
        let mut jb = JitterBuffer::new();
        jb.push(0, frame(0));
        jb.push(1, frame(1));
        let out = drain(&mut jb, 2 + MAX_CONCEALED as usize + 1);
        assert_eq!(&out[..2], &[Playout::Packet(frame(0)), Playout::Packet(frame(1))]);
        assert!(out[2..2 + MAX_CONCEALED as usize].iter().all(|p| *p == Playout::Conceal));
        assert_eq!(out.last(), Some(&Playout::Silent));
        assert!(jb.is_idle());
    }

    #[test]
    fn a_big_sequence_jump_restarts() {
        let mut jb = JitterBuffer::new();
        jb.push(100, frame(1));
        jb.push(101, frame(2));
        assert_eq!(jb.pop(), Playout::Packet(frame(1)));
        jb.push(30000, frame(9));
        assert!(!jb.is_playing());
        assert_eq!(jb.pop(), Playout::Silent);
        assert_eq!(jb.pop(), Playout::Packet(frame(9)));
    }

    /// Someone's sequence numbers keep falling while they prime, each by less than a restart.
    #[test]
    fn falling_sequence_numbers_dont_stretch_the_buffer() {
        let mut jb = JitterBuffer::new();
        for n in (0..100u16).rev() {
            jb.push(n * 250, frame(n as u8));
            assert!(i32::from(jb.depth()) <= RESET_DISTANCE + 1, "depth {}", jb.depth());
        }
        // Reordering as far as a restart is told apart still works.
        let mut jb = JitterBuffer::new();
        jb.push(250, frame(2));
        jb.push(0, frame(1));
        assert_eq!(jb.depth(), 251);
        assert_eq!(jb.pop(), Playout::Packet(frame(1)));
        // Trimmed in one go: gaps count, but only packets are dropped.
        jb.push(251, frame(3));
        assert_eq!((jb.buffered(), jb.depth(), jb.dropped), (samples(TARGET_MS), 3, 0));
        assert_eq!(jb.pop(), Playout::Recover(frame(2)));
    }

    #[test]
    fn ten_ms_packets_prime_and_cap_by_duration() {
        let mut jb = JitterBuffer::new();
        // 40 ms of priming is four 10 ms packets.
        for n in 0..3 {
            jb.push(n, short(n as u8));
        }
        assert_eq!(jb.packet_samples(), 480);
        assert!(!jb.is_playing() && jb.depth() == 3);
        jb.push(3, short(3));
        assert_eq!(jb.pop(), Playout::Packet(short(0)));
        // The cap is 100 ms (ten packets); trimming goes back to 60 ms (six).
        for n in 4..=10 {
            jb.push(n, short(n as u8));
        }
        assert_eq!(jb.depth(), 10); // 1..=10: at the cap, not over it.
        jb.push(11, short(11));
        assert_eq!(jb.depth(), 6);
        assert_eq!(jb.pop(), Playout::Packet(short(6)));
    }

    #[test]
    fn plays_mixed_lengths_in_order() {
        let mut jb = JitterBuffer::new();
        jb.push(0, frame(0));
        jb.push(1, short(1));
        jb.push(2, short(2));
        jb.push(4, frame(4));
        assert_eq!(
            drain(&mut jb, 5),
            vec![
                Playout::Packet(frame(0)),
                Playout::Packet(short(1)),
                Playout::Packet(short(2)),
                Playout::Recover(frame(4)),
                Playout::Packet(frame(4)),
            ]
        );
        assert_eq!(jb.packet_samples(), 960);
    }

    #[test]
    fn gives_up_after_100_ms_of_ten_ms_concealment() {
        let mut jb = JitterBuffer::new();
        for n in 0..4 {
            jb.push(n, short(n as u8));
        }
        let out = drain(&mut jb, 4 + 10 + 1);
        assert!(out[4..14].iter().all(|p| *p == Playout::Conceal), "{out:?}");
        assert_eq!(out[14], Playout::Silent);
        assert!(jb.is_idle());
    }

    /// The limits count what's actually buffered across a change of packet length, in both
    /// directions.
    #[test]
    fn limits_follow_mixed_lengths() {
        // 10 ms then 20 ms: four short and two long packets are 80 ms, under the 100 ms cap.
        let mut jb = JitterBuffer::new();
        jb.push(0, frame(0));
        jb.push(1, frame(1));
        assert_eq!(jb.pop(), Playout::Packet(frame(0)));
        for n in 2..6 {
            jb.push(n, short(n as u8));
        }
        jb.push(6, frame(6));
        assert_eq!((jb.buffered(), jb.depth()), (3840, 6)); // 1 long + 4 short + 1 long.
        jb.push(7, frame(7));
        assert_eq!((jb.buffered(), jb.depth(), jb.dropped), (4800, 7, 0)); // At the cap, not over.
        jb.push(8, frame(8));
        assert_eq!(jb.buffered(), 2880); // Over: trimmed back to 60 ms.

        // 20 ms then 10 ms: priming waits for 40 ms, not four packets' worth of the latest.
        let mut jb = JitterBuffer::new();
        jb.push(0, frame(0));
        jb.push(1, short(1));
        assert_eq!(jb.buffered(), 1440);
        jb.push(2, short(2));
        assert_eq!(jb.pop(), Playout::Packet(frame(0)));
    }
}
