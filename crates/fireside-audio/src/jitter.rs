//! Per-sender jitter buffer.
//!
//! Voice datagrams arrive late, early, out of order or not at all. The buffer holds a few frames
//! keyed by the sender's wrapping `u16` sequence number and plays them out one per 20 ms tick of
//! the playback clock:
//!
//! - **Priming:** playout starts once [`PRIME_FRAMES`] frames are buffered (or after waiting that
//!   long), which absorbs normal network jitter.
//! - **Reordering:** packets are slotted by sequence number; late ones (already played) are
//!   dropped.
//! - **Loss:** a missing frame is concealed. If the next frame is already here its in-band FEC
//!   can rebuild the lost one ([`Playout::Recover`]); otherwise Opus PLC fills in
//!   ([`Playout::Conceal`]).
//! - **Latency cap:** if more than [`MAX_FRAMES`] frames pile up (the sender's clock runs fast,
//!   or a burst arrived at once) the oldest are dropped down to [`TARGET_FRAMES`].
//! - **End of burst:** an empty payload ends playout until the next burst primes again. A sender
//!   that vanishes without one is concealed for [`MAX_CONCEALED`] frames, then goes idle.

use std::collections::BTreeMap;

/// Frames buffered before playout starts (40 ms).
pub const PRIME_FRAMES: u16 = 2;
/// Frames the latency cap trims back to (60 ms).
pub const TARGET_FRAMES: u16 = 3;
/// Most frames held before trimming (100 ms).
pub const MAX_FRAMES: u16 = 5;
/// Consecutive concealed frames with nothing buffered before giving up on a talk burst (100 ms).
pub const MAX_CONCEALED: u32 = 5;
/// A sequence jump bigger than this means the sender restarted; start over rather than wait.
const RESET_DISTANCE: i32 = 250;

/// What to play for one 20 ms tick.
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
    /// Ticks spent priming.
    waited: u16,
    /// Concealed frames in a row with an empty buffer.
    concealed: u32,
    /// Buffered frames by distance from `head`.
    frames: BTreeMap<u16, Vec<u8>>,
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

    /// Frames currently buffered (from the head to the newest, gaps included).
    pub fn depth(&self) -> u16 {
        self.frames.keys().next_back().map_or(0, |&d| d + 1)
    }

    pub fn reset(&mut self) {
        let dropped = self.dropped;
        *self = Self { dropped, ..Self::default() };
    }

    /// Adds a received frame. An empty `opus` marks the end of a talk burst.
    pub fn push(&mut self, seq: u16, opus: Vec<u8>) {
        let Some(head) = self.head else {
            self.head = Some(seq);
            self.frames.insert(0, opus);
            return;
        };
        let distance = seq.wrapping_sub(head) as i16 as i32;
        if distance.abs() > RESET_DISTANCE {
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
        if self.playing && self.depth() > MAX_FRAMES {
            while self.depth() > TARGET_FRAMES {
                if self.frames.contains_key(&0) {
                    self.dropped += 1;
                }
                self.advance();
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

    /// What to play for the next 20 ms tick.
    pub fn pop(&mut self) -> Playout {
        if self.head.is_none() {
            return Playout::Silent;
        }
        if !self.playing {
            self.waited += 1;
            let has_end = self.frames.values().any(Vec::is_empty);
            if self.depth() >= PRIME_FRAMES || self.waited >= PRIME_FRAMES || has_end {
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
                self.concealed += 1;
                if self.concealed > MAX_CONCEALED {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(n: u8) -> Vec<u8> {
        vec![n]
    }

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
}
