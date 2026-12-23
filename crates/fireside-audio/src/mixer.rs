//! Mixes every sender's decoded voice into one 48 kHz stereo stream (interleaved), applying
//! per-user local mute and volume. Mono senders come out of the decoder on both channels, so
//! they sit in the centre; Opus Music senders keep their stereo image.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use crate::codec::{Decoder, MAX_PACKET_SAMPLES, OUT_CHANNELS};
use crate::jitter::{JitterBuffer, Playout};
use crate::ring::Ring;
use crate::stream_sound::{StreamSounds, now_us};
use crate::voice_message::{End, Player};
use crate::{FRAME_SAMPLES, LocalUser, Source};

/// Interleaved samples in one 20 ms tick of mixer output.
pub const TICK_LEN: usize = FRAME_SAMPLES * OUT_CHANNELS;
/// A sender idle this long (in 20 ms ticks) has its decoder freed.
const IDLE_TICKS: u32 = 30 * 50;
/// Ticks the echo canceller can fall behind before what's played is no longer kept for it: more
/// than any device's buffers, and less than it matters to keep while no microphone is open.
const PLAYED_TICKS: usize = 25;
/// Ticks of your own microphone queued before it starts playing, and at most.
const HEARD_START: usize = 2;
const HEARD_MOST: usize = 5;

struct Stream {
    jitter: JitterBuffer,
    decoder: Decoder,
    idle_ticks: u32,
    /// Decoded audio not yet mixed, interleaved stereo. Packets don't have to line up with
    /// ticks: two 10 ms packets fill one, and the rest of a long one waits for the next.
    pcm: Vec<f32>,
}

impl Stream {
    fn new() -> Self {
        Self {
            jitter: JitterBuffer::new(),
            decoder: Decoder::new(),
            idle_ticks: 0,
            pcm: Vec::with_capacity(TICK_LEN + MAX_PACKET_SAMPLES * OUT_CHANNELS),
        }
    }

    /// Decodes packets until a tick's worth is ready or the sender has nothing more for now.
    fn fill(&mut self) {
        while self.pcm.len() < TICK_LEN {
            let decoded = match self.jitter.pop() {
                Playout::Silent => break,
                Playout::Packet(packet) => self.decoder.decode(&packet),
                Playout::Conceal => self.decoder.conceal(),
                Playout::Recover(next) => self.decoder.recover(&next),
            };
            self.pcm.extend_from_slice(decoded);
        }
    }
}

pub struct Mixer {
    streams: HashMap<Source, Stream>,
    /// Who each sender is, for the per-UID settings.
    uids: HashMap<Source, String>,
    users: HashMap<String, LocalUser>,
    /// Speaker volume applied on top of everyone's own, 0.0 to 2.0.
    volume: f32,
    /// Chimes and soundboard sounds still to play, interleaved stereo.
    cue: VecDeque<f32>,
    /// The voice message being played.
    message: Option<Player>,
    /// Everything rendered, for the echo canceller.
    played: Arc<Ring>,
    /// Your own microphone, while you're listening to it, and whether it's playing yet.
    heard: Arc<Ring>,
    hearing: bool,
    /// The sounds of the screen shares being watched, and whether they may be heard.
    streams_sound: StreamSounds,
    streams_on: bool,
    /// How long until the next tick is heard, in microseconds.
    delay: i64,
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
            message: None,
            played: Arc::new(Ring::new(TICK_LEN * PLAYED_TICKS)),
            heard: Arc::new(Ring::new(TICK_LEN * HEARD_MOST * 2)),
            hearing: false,
            streams_sound: StreamSounds::default(),
            streams_on: false,
            delay: 0,
        }
    }

    /// What this plays, exactly as [`Self::render`] returned it: 48 kHz interleaved stereo.
    pub fn played(&self) -> Arc<Ring> {
        self.played.clone()
    }

    /// Whole ticks of 48 kHz interleaved stereo queued here are played along with everything
    /// else. For hearing your own microphone.
    pub fn heard(&self) -> Arc<Ring> {
        self.heard.clone()
    }

    /// Drops your own microphone's audio that hasn't played.
    pub fn clear_heard(&mut self) {
        self.heard.clear();
        self.hearing = false;
    }

    /// The sounds of the screen shares being watched, which this mixes in.
    pub fn stream_sounds(&self) -> StreamSounds {
        self.streams_sound.clone()
    }

    /// Whether screen shares may be heard: with voice, not while deafened. (The speakers can be
    /// open for a chime even then.)
    pub fn play_stream_sounds(&mut self, on: bool) {
        self.streams_on = on;
        if !on {
            self.streams_sound.pause();
        }
    }

    /// How long until what's rendered next is heard, to keep screen shares' sound with their
    /// pictures.
    pub fn set_delay(&mut self, delay: std::time::Duration) {
        self.delay = delay.as_micros() as i64;
    }

    /// Speaker volume, 0.0 to 2.0.
    pub fn set_volume(&mut self, volume: f32) {
        self.volume = volume.clamp(0.0, 2.0);
    }

    /// Mixes a chime (mono) into the output, on top of anything still playing.
    pub fn play_cue(&mut self, samples: &[f32]) {
        let stereo: Vec<f32> = samples.iter().flat_map(|&s| [s, s]).collect();
        self.mix_in(&stereo, 1.0);
    }

    /// Mixes a soundboard sound (interleaved stereo) into the output, at the local volume of
    /// whoever played it (`from`), or as it is for your own. False if they're muted here, so
    /// it isn't heard.
    pub fn play_sound(&mut self, stereo: &[f32], from: Option<Source>) -> bool {
        let gain = from.map_or(1.0, |source| self.gain(source));
        if gain > 0.0 {
            self.mix_in(stereo, gain);
        }
        gain > 0.0
    }

    fn mix_in(&mut self, stereo: &[f32], gain: f32) {
        for (i, s) in stereo.iter().enumerate() {
            match self.cue.get_mut(i) {
                Some(queued) => *queued += s * gain,
                None => self.cue.push_back(s * gain),
            }
        }
    }

    /// A sender's local volume, 0 if muted here.
    fn gain(&self, source: Source) -> f32 {
        let user = self.uids.get(&source).and_then(|uid| self.users.get(uid)).copied().unwrap_or_default();
        if user.muted { 0.0 } else { user.volume.clamp(0.0, 2.0) }
    }

    /// Plays a voice message, or with `None` stops. Returns the one that was playing, which is
    /// best dropped after letting go of the mixer.
    pub fn set_message(&mut self, player: Option<Player>) -> Option<Player> {
        std::mem::replace(&mut self.message, player)
    }

    /// The voice message being played: its run, how many ms in it is, and how it ended if it has.
    pub fn message(&self) -> Option<(u64, u32, Option<End>)> {
        self.message.as_ref().map(|player| {
            let (ms, end) = player.status();
            (player.run, ms, end)
        })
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

    /// Senders currently playing audio.
    pub fn active(&self) -> usize {
        self.streams.values().filter(|s| s.jitter.is_playing()).count()
    }

    /// Renders the next 20 ms into `out` ([`TICK_LEN`] long, interleaved stereo).
    pub fn render(&mut self, out: &mut [f32]) {
        self.render_at(now_us(), out);
    }

    /// [`Self::render`] at a moment of a test's choosing.
    pub(crate) fn render_at(&mut self, now: i64, out: &mut [f32]) {
        debug_assert_eq!(out.len(), TICK_LEN);
        out.fill(0.0);
        let master = self.volume;
        for (source, stream) in self.streams.iter_mut() {
            let user = self.uids.get(source).and_then(|uid| self.users.get(uid)).copied().unwrap_or_default();
            let gain = if user.muted { 0.0 } else { user.volume.clamp(0.0, 2.0) * master };
            // Decode even when muted so the decoder state stays in step with the sender.
            stream.fill();
            if stream.pcm.is_empty() {
                stream.idle_ticks += 1;
                continue;
            }
            stream.idle_ticks = 0;
            let n = stream.pcm.len().min(TICK_LEN);
            if gain > 0.0 {
                for (o, s) in out.iter_mut().zip(&stream.pcm[..n]) {
                    *o += s * gain;
                }
            }
            stream.pcm.drain(..n);
        }
        for o in out.iter_mut() {
            match self.cue.pop_front() {
                Some(c) => *o += c * master,
                None => break,
            }
        }
        if let Some(player) = &mut self.message {
            player.mix(out, master);
        }
        self.streams.retain(|_, s| s.idle_ticks < IDLE_TICKS || !s.jitter.is_idle());
        if self.streams_on {
            self.streams_sound.mix(out, master, now, self.delay);
        }
        self.mix_heard(out);
        for s in out.iter_mut() {
            *s = soft_clip(*s);
        }
        self.played.push(out);
    }

    fn mix_heard(&mut self, out: &mut [f32]) {
        let queued = self.heard.len() / TICK_LEN;
        self.hearing = if self.hearing { queued > 0 } else { queued >= HEARD_START };
        if !self.hearing {
            return;
        }
        if queued > HEARD_MOST {
            self.heard.skip((queued - HEARD_START) * TICK_LEN);
        }
        let mut tick = [0.0; TICK_LEN];
        self.heard.pop(&mut tick);
        for (o, s) in out.iter_mut().zip(&tick) {
            *o += s * self.volume;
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
    use crate::codec::tests::stereo_sines;
    use crate::vad::level_db;
    use fireside_proto::{VoiceCodec, VoiceSettings};

    fn sine(freq: f32, amplitude: f32, frame: usize) -> Vec<f32> {
        (frame * FRAME_SAMPLES..(frame + 1) * FRAME_SAMPLES)
            .map(|i| amplitude * (std::f32::consts::TAU * freq * i as f32 / crate::SAMPLE_RATE as f32).sin())
            .collect()
    }

    fn packets(freq: f32, amplitude: f32, n: usize) -> Vec<Vec<u8>> {
        let mut enc = Encoder::new(VoiceSettings::default());
        let mut out = Vec::new();
        for i in 0..n {
            enc.encode(&sine(freq, amplitude, i), 1, |p| out.push(p.to_vec()));
        }
        out
    }

    /// `n` 20 ms frames of [`stereo_sines`] as Opus Music packets at `kbps`.
    fn music(kbps: u32, n: usize) -> Vec<Vec<u8>> {
        let mut enc = Encoder::new(VoiceSettings { codec: VoiceCodec::OpusMusic, bitrate: kbps * 1000 });
        let mut out = Vec::new();
        for i in 0..n {
            enc.encode(&stereo_sines(i), 2, |p| out.push(p.to_vec()));
        }
        out
    }

    fn side(tick: &[f32], side: usize) -> Vec<f32> {
        tick.iter().skip(side).step_by(2).copied().collect()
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
                let mut out = vec![0.0; TICK_LEN];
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
        for i in 0..TICK_LEN {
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
        for i in 0..TICK_LEN {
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
        for i in 0..TICK_LEN {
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

    #[test]
    fn mono_senders_sit_in_the_centre() {
        let p = packets(440.0, 0.3, 10);
        let out = run(&mut Mixer::new(), &[(A, &p)], 10);
        assert!(level_db(&out[8]) > -20.0);
        assert_eq!(side(&out[8], 0), side(&out[8], 1));
    }

    #[test]
    fn stereo_senders_keep_their_sides() {
        let p = music(256, 10);
        let out = run(&mut Mixer::new(), &[(A, &p)], 10);
        let (left, right) = (level_db(&side(&out[8], 0)), level_db(&side(&out[8], 1)));
        assert!((left + 9.0).abs() < 2.0 && (right + 23.0).abs() < 2.0, "left {left}, right {right}");
    }

    #[test]
    fn mixes_stereo_with_mono() {
        let voice = packets(660.0, 0.2, 10);
        let stereo = music(128, 10);
        let both = run(&mut Mixer::new(), &[(A, &voice), (B, &stereo)], 10);
        let only_voice = run(&mut Mixer::new(), &[(A, &voice)], 10);
        let only_music = run(&mut Mixer::new(), &[(B, &stereo)], 10);
        for i in 0..TICK_LEN {
            assert!((both[8][i] - (only_voice[8][i] + only_music[8][i])).abs() < 1e-5);
        }
    }

    /// 10 ms packets fill each 20 ms tick with two of them, with no gaps, and a sender switching
    /// between 10 and 20 ms mid-stream plays on without a hiccup.
    #[test]
    fn ten_ms_packets_play_continuously() {
        let mut short = music(510, 20);
        assert_eq!(short.len(), 40);
        short.push(Vec::new()); // End of burst, so concealment doesn't run on afterwards.
        let out = run(&mut Mixer::new(), &[(A, &short)], 22);
        let playing: Vec<usize> = (0..22).filter(|&t| level_db(&side(&out[t], 0)) > -15.0).collect();
        // Priming takes the first tick or two, then all twenty frames play back to back.
        assert_eq!(playing.len(), 20, "{playing:?}");
        assert!(playing.windows(2).all(|w| w[1] == w[0] + 1), "{playing:?}");
        for t in &playing[1..] {
            assert!(level_db(&side(&out[*t][..TICK_LEN / 2], 0)) > -15.0, "first half of tick {t}");
            assert!(level_db(&side(&out[*t][TICK_LEN / 2..], 0)) > -15.0, "second half of tick {t}");
        }

        let mut mixed = music(510, 6);
        mixed.extend(music(128, 6));
        mixed.extend(music(448, 6));
        mixed.push(Vec::new());
        let mut mixer = Mixer::new();
        let out = run(&mut mixer, &[(A, &mixed)], 4 + 6 + 3 + 6);
        let playing = (0..out.len()).filter(|&t| level_db(&side(&out[t], 0)) > -15.0).count();
        assert_eq!(playing, 18);
        assert_eq!(mixer.streams[&A].jitter.dropped, 0);
    }

    #[test]
    fn cues_play_on_both_channels() {
        let mut mixer = Mixer::new();
        mixer.play_cue(&crate::cues::samples(crate::Cue::Join));
        let mut out = vec![0.0; TICK_LEN];
        mixer.render(&mut out);
        assert!(level_db(&out) > -40.0);
        assert_eq!(side(&out, 0), side(&out, 1));
    }

    #[test]
    fn sounds_play_at_the_senders_volume() {
        let sound: Vec<f32> = sine(440.0, 0.3, 0).iter().flat_map(|&s| [s, -s]).collect();
        let mut mixer = Mixer::new();
        mixer.set_uid(A, "a".into());
        let tick = |mixer: &mut Mixer| {
            let mut out = vec![0.0; TICK_LEN];
            mixer.render(&mut out);
            out
        };

        // Your own plays as it is, in stereo.
        assert!(mixer.play_sound(&sound, None));
        let out = tick(&mut mixer);
        assert_eq!(out, sound);

        mixer.set_user("a".into(), LocalUser { muted: false, volume: 0.5 });
        assert!(mixer.play_sound(&sound, Some(A)));
        let half: Vec<f32> = sound.iter().map(|s| s * 0.5).collect();
        assert_eq!(tick(&mut mixer), half);

        mixer.set_user("a".into(), LocalUser { muted: true, volume: 1.0 });
        assert!(!mixer.play_sound(&sound, Some(A)));
        assert!(tick(&mut mixer).iter().all(|&s| s == 0.0));
    }
}
