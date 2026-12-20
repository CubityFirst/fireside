//! Mixes every sender's decoded voice into one 48 kHz mono stream, applying per-user local mute
//! and volume.

use std::collections::{HashMap, VecDeque};

use crate::codec::Decoder;
use crate::jitter::{JitterBuffer, Playout};
use crate::{FRAME_SAMPLES, LocalUser, Source};

/// A sender idle this long (in 20 ms ticks) has its decoder freed.
const IDLE_TICKS: u32 = 30 * 50;

struct Stream {
    jitter: JitterBuffer,
    decoder: Decoder,
    idle_ticks: u32,
}

impl Stream {
    fn new() -> Self {
        Self { jitter: JitterBuffer::new(), decoder: Decoder::new(), idle_ticks: 0 }
    }
}

pub struct Mixer {
    streams: HashMap<Source, Stream>,
    /// Who each sender is, for the per-UID settings.
    uids: HashMap<Source, String>,
    users: HashMap<String, LocalUser>,
    /// Speaker volume applied on top of everyone's own, 0.0 to 2.0.
    volume: f32,
    /// Join/leave chimes still to play.
    cue: VecDeque<f32>,
    scratch: Vec<f32>,
}

impl Default for Mixer {
    fn default() -> Self {
        Self::with_volume(1.0)
    }
}

impl Mixer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_volume(volume: f32) -> Self {
        Self {
            streams: HashMap::new(),
            uids: HashMap::new(),
            users: HashMap::new(),
            volume: volume.clamp(0.0, 2.0),
            cue: VecDeque::new(),
            scratch: Vec::new(),
        }
    }

    /// Speaker volume, 0.0 to 2.0.
    pub fn set_volume(&mut self, volume: f32) {
        self.volume = volume.clamp(0.0, 2.0);
    }

    /// Mixes a chime into the output, on top of any still playing.
    pub fn play_cue(&mut self, samples: &[f32]) {
        for (i, s) in samples.iter().enumerate() {
            match self.cue.get_mut(i) {
                Some(queued) => *queued += s,
                None => self.cue.push_back(*s),
            }
        }
    }

    /// Drops chimes that haven't played (the speakers closed).
    pub fn clear_cues(&mut self) {
        self.cue.clear();
    }

    /// Queues a received frame. An empty `opus` ends the sender's talk burst.
    pub fn push(&mut self, source: Source, seq: u16, opus: &[u8]) {
        let stream = self.streams.entry(source).or_insert_with(Stream::new);
        stream.idle_ticks = 0;
        stream.jitter.push(seq, opus.to_vec());
    }

    pub fn set_uid(&mut self, source: Source, uid: String) {
        self.uids.insert(source, uid);
    }

    pub fn set_user(&mut self, uid: String, user: LocalUser) {
        if user == LocalUser::default() {
            self.users.remove(&uid);
        } else {
            self.users.insert(uid, user);
        }
    }

    /// Forgets a sender (they left).
    pub fn remove(&mut self, source: Source) {
        self.streams.remove(&source);
        self.uids.remove(&source);
    }

    /// Forgets every sender on one server (the connection ended).
    pub fn remove_server(&mut self, server: u64) {
        self.streams.retain(|s, _| s.server != server);
        self.uids.retain(|s, _| s.server != server);
    }

    /// Drops all buffered audio, keeping who's who and the per-user settings.
    pub fn clear_audio(&mut self) {
        self.streams.clear();
    }

    fn user(&self, source: &Source) -> LocalUser {
        self.uids.get(source).and_then(|uid| self.users.get(uid)).copied().unwrap_or_default()
    }

    /// Senders currently playing audio.
    pub fn active(&self) -> usize {
        self.streams.values().filter(|s| s.jitter.is_playing()).count()
    }

    /// Renders the next 20 ms into `out` ([`FRAME_SAMPLES`] long).
    pub fn render(&mut self, out: &mut [f32]) {
        debug_assert_eq!(out.len(), FRAME_SAMPLES);
        out.fill(0.0);
        self.scratch.resize(FRAME_SAMPLES, 0.0);
        let mut scratch = std::mem::take(&mut self.scratch);
        let gains: Vec<(Source, f32)> = self
            .streams
            .keys()
            .map(|source| {
                let user = self.user(source);
                (*source, if user.muted { 0.0 } else { user.volume.clamp(0.0, 2.0) * self.volume })
            })
            .collect();
        for (source, gain) in gains {
            let Some(stream) = self.streams.get_mut(&source) else { continue };
            // Decode even when muted so the decoder state stays in step with the sender.
            match stream.jitter.pop() {
                Playout::Silent => {
                    stream.idle_ticks += 1;
                    continue;
                }
                Playout::Packet(packet) => stream.decoder.decode(&packet, &mut scratch),
                Playout::Conceal => stream.decoder.conceal(&mut scratch),
                Playout::Recover(next) => stream.decoder.recover(&next, &mut scratch),
            }
            if gain > 0.0 {
                for (o, s) in out.iter_mut().zip(&scratch) {
                    *o += s * gain;
                }
            }
        }
        self.scratch = scratch;
        for o in out.iter_mut() {
            match self.cue.pop_front() {
                Some(c) => *o += c * self.volume,
                None => break,
            }
        }
        self.streams.retain(|_, s| s.idle_ticks < IDLE_TICKS || !s.jitter.is_idle());
        for s in out.iter_mut() {
            *s = soft_clip(*s);
        }
    }
}

/// Leaves normal levels alone and bends peaks above 0.9 smoothly towards 1.0, so several loud
/// speakers at once distort gently instead of wrapping or hard-clipping.
pub fn soft_clip(x: f32) -> f32 {
    const KNEE: f32 = 0.9;
    let a = x.abs();
    if a <= KNEE {
        x
    } else {
        let over = a - KNEE;
        let headroom = 1.0 - KNEE;
        (KNEE + headroom * (over / headroom).tanh()).copysign(x)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::Encoder;
    use crate::vad::level_db;
    use fireside_proto::VoiceSettings;

    fn sine(freq: f32, amplitude: f32, frame: usize) -> Vec<f32> {
        (frame * FRAME_SAMPLES..(frame + 1) * FRAME_SAMPLES)
            .map(|i| amplitude * (std::f32::consts::TAU * freq * i as f32 / crate::SAMPLE_RATE as f32).sin())
            .collect()
    }

    fn packets(freq: f32, amplitude: f32, n: usize) -> Vec<Vec<u8>> {
        let mut enc = Encoder::new(VoiceSettings::default());
        (0..n).map(|i| enc.encode(&sine(freq, amplitude, i)).unwrap().to_vec()).collect()
    }

    const A: Source = Source { server: 1, session: 1 };
    const B: Source = Source { server: 1, session: 2 };

    /// Pushes all packets for each source then renders `ticks` frames.
    fn run(mixer: &mut Mixer, feeds: &[(Source, &[Vec<u8>])], ticks: usize) -> Vec<Vec<f32>> {
        for (source, packets) in feeds {
            for (seq, p) in packets.iter().enumerate() {
                mixer.push(*source, seq as u16, p);
            }
        }
        (0..ticks)
            .map(|_| {
                let mut out = vec![0.0; FRAME_SAMPLES];
                mixer.render(&mut out);
                out
            })
            .collect()
    }

    #[test]
    fn silent_with_no_senders() {
        let mut mixer = Mixer::new();
        let out = run(&mut mixer, &[], 3);
        assert!(out.iter().flatten().all(|&s| s == 0.0));
    }

    #[test]
    fn plays_a_sender() {
        let p = packets(440.0, 0.3, 10);
        let mut mixer = Mixer::new();
        let out = run(&mut mixer, &[(A, &p)], 10);
        assert!(level_db(&out[8]) > -20.0);
        assert_eq!(mixer.active(), 1);
    }

    #[test]
    fn sums_senders() {
        let a = packets(440.0, 0.2, 10);
        let b = packets(660.0, 0.2, 10);
        let single = run(&mut Mixer::new(), &[(A, &a)], 10);
        let both = run(&mut Mixer::new(), &[(A, &a), (B, &b)], 10);
        let only_b = run(&mut Mixer::new(), &[(B, &b)], 10);
        // Below the soft-clip knee, mixing is plain addition.
        for i in 0..FRAME_SAMPLES {
            assert!((both[8][i] - (single[8][i] + only_b[8][i])).abs() < 1e-5);
        }
    }

    #[test]
    fn applies_volume_and_mute_by_uid() {
        let p = packets(440.0, 0.2, 10);
        let reference = run(&mut Mixer::new(), &[(A, &p)], 10);

        let mut half = Mixer::new();
        half.set_uid(A, "alice".into());
        half.set_user("alice".into(), LocalUser { muted: false, volume: 0.5 });
        let halved = run(&mut half, &[(A, &p)], 10);
        for i in 0..FRAME_SAMPLES {
            assert!((halved[8][i] - reference[8][i] * 0.5).abs() < 1e-6);
        }

        let mut muted = Mixer::new();
        muted.set_uid(A, "alice".into());
        muted.set_user("alice".into(), LocalUser { muted: true, volume: 1.0 });
        let silent = run(&mut muted, &[(A, &p)], 10);
        assert!(silent.iter().flatten().all(|&s| s == 0.0));

        // Settings for someone else don't apply.
        let mut other = Mixer::new();
        other.set_uid(A, "alice".into());
        other.set_user("bob".into(), LocalUser { muted: true, volume: 0.0 });
        assert_eq!(run(&mut other, &[(A, &p)], 10), reference);
    }

    #[test]
    fn volume_is_capped_at_two() {
        let p = packets(440.0, 0.1, 10);
        let reference = run(&mut Mixer::new(), &[(A, &p)], 10);
        let mut loud = Mixer::new();
        loud.set_uid(A, "a".into());
        loud.set_user("a".into(), LocalUser { muted: false, volume: 50.0 });
        let out = run(&mut loud, &[(A, &p)], 10);
        for i in 0..FRAME_SAMPLES {
            assert!((out[8][i] - soft_clip(reference[8][i] * 2.0)).abs() < 1e-5);
        }
    }

    #[test]
    fn soft_clips_peaks() {
        assert_eq!(soft_clip(0.5), 0.5);
        assert_eq!(soft_clip(-0.9), -0.9);
        assert!(soft_clip(3.0) <= 1.0 && soft_clip(3.0) > 0.99);
        assert!(soft_clip(-3.0) >= -1.0 && soft_clip(-3.0) < -0.99);
        assert!(soft_clip(0.95) > 0.9 && soft_clip(0.95) < 0.95);
    }

    #[test]
    fn forgets_senders() {
        let p = packets(440.0, 0.2, 10);
        let mut mixer = Mixer::new();
        run(&mut mixer, &[(A, &p), (B, &p)], 3);
        mixer.remove(A);
        assert_eq!(mixer.streams.len(), 1);
        mixer.remove_server(1);
        assert!(mixer.streams.is_empty());
    }
}
