//! Turns microphone audio into voice datagrams: resample to 48 kHz, cut into 20 ms frames, take
//! out echo and noise, apply the microphone volume, gate with voice activity or push-to-talk,
//! encode, and mark the end of each talk burst.
//!
//! Which sound may be sent goes by when it was captured (see [`crate::gate`]).
//!
//! The order matters. The echo canceller learns how the room turns what's played into echo, so
//! it gets the microphone before a volume change can move that. The gate comes after both, so
//! that noise and echo don't open it, and the volume before the gate, so that turning up a quiet
//! microphone does.
//!
//! The microphone arrives mono or stereo. Gating always works on 20 ms frames, whatever the
//! codec sends: the encoder turns each frame into one packet, or two 10 ms packets at the highest
//! Opus Music bitrates, each with its own sequence number.
//!
//! A two-input interface with one mic plugged in (a GoXLR, say) delivers "stereo" with one side
//! dead. [`DeadSide`] spots that, and the live side is copied to both, so that the mic isn't heard
//! from one ear only, or at half its volume once a mono codec has averaged the two.
//!
//! Recording a voice message goes through all of this but the voice activity, and to a
//! [`Recorder`] in place of the call. The microphone has one destination at a time ([`Takes`]),
//! and changing it is like letting go and pressing again: the gate keeps what was captured for
//! one from the other.

use std::sync::Arc;

use fireside_proto::{VoiceSettings, voice};

use crate::codec::Encoder;
#[cfg(not(target_arch = "wasm32"))]
use crate::enhance::Enhancer;
use crate::gate::Gate;
use crate::mixer::Mixer;
use crate::resample::Resampler;
use crate::ring::Ring;
#[cfg(not(target_arch = "wasm32"))]
use crate::strong::Strong;
use crate::vad::{SILENCE_DB, Vad, level_db_interleaved};
use crate::voice_message::{Progress, Recorder, Recording};
use crate::{FRAME_SAMPLES, NoiseSuppression, SAMPLE_RATE, TransmitMode};

/// Frames per input level report (~16 Hz).
const LEVEL_EVERY: u32 = 3;

/// Smoothing of each side's energy per 20 ms frame: about a second's memory, so a passage of
/// genuinely one-sided stereo doesn't collapse to mono straight away.
const DEAD_SIDE_SMOOTHING: f32 = 0.02;
/// A side this far below the other (40 dB, as a power ratio) is taken as dead...
const DEAD_SIDE_ENTER: f32 = 1e-4;
/// ...and as live again once it's back within 30 dB.
const DEAD_SIDE_EXIT: f32 = 1e-3;
/// Below this smoothed power (-80 dBFS) on the louder side there's nothing to judge by, so the
/// last decision stands.
const DEAD_SIDE_FLOOR: f32 = 1e-8;

/// Tracks whether one side of a stereo input is dead (silent or near-silent while the other
/// carries signal).
#[derive(Debug, Default)]
struct DeadSide {
    /// Smoothed mean square of the left and right channels.
    energy: [f32; 2],
    /// The live side (0 left, 1 right) while the other is dead.
    live: Option<usize>,
}

impl DeadSide {
    /// Feeds one interleaved stereo frame. Returns the live side while the other is dead.
    fn update(&mut self, frame: &[f32]) -> Option<usize> {
        let mut sums = [0.0f32; 2];
        for [l, r] in frame.as_chunks::<2>().0 {
            sums[0] += l * l;
            sums[1] += r * r;
        }
        let n = (frame.len() / 2).max(1) as f32;
        for (energy, sum) in self.energy.iter_mut().zip(sums) {
            *energy += (sum / n - *energy) * DEAD_SIDE_SMOOTHING;
        }
        let loud = usize::from(self.energy[1] > self.energy[0]);
        if self.energy[loud] > DEAD_SIDE_FLOOR {
            let ratio = self.energy[1 - loud] / self.energy[loud];
            if ratio < DEAD_SIDE_ENTER {
                self.live = Some(loud);
            } else if ratio > DEAD_SIDE_EXIT {
                self.live = None;
            }
        }
        self.live
    }
}

/// Recording a voice message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Record {
    #[default]
    Off,
    On,
    /// Nothing is recorded, or sent to a call either: the recording ended by itself and you may
    /// still be talking to it, or it's playing where the microphone can hear it.
    Held,
}

/// Where sound captured now goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Takes {
    #[default]
    Nothing,
    Call,
    Recording,
}

/// The switches the processor reads every frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Controls {
    pub mode: TransmitMode,
    pub threshold_db: f32,
    pub push_to_talk: bool,
    /// Allowed to send at all: in a voice channel and not muted or deafened.
    pub transmit: bool,
    /// Testing the microphone: report input levels for a settings meter, and send nothing.
    pub monitor: bool,
    /// While monitoring, also play what would be sent on the speakers.
    pub hear: bool,
    /// Recording a voice message, which nothing is sent to a call during.
    pub record: Record,
    /// Echo cancellation and noise suppression. Not in browsers, which are asked for them when
    /// the microphone opens.
    pub echo_cancellation: bool,
    pub noise_suppression: NoiseSuppression,
    /// Codec settings of the channel being transmitted to. Applied from the next frame.
    pub codec: VoiceSettings,
    /// Microphone volume as a linear gain (0.0 to 2.0), applied before the meter and voice
    /// activity see the audio.
    pub input_gain: f32,
}

impl Controls {
    /// Whether anything may be sent now. Testing the microphone or recording a voice message
    /// rules it out, whatever else says.
    pub fn may_send(&self) -> bool {
        self.transmit && !self.monitor && self.record == Record::Off
    }

    /// Whether sound captured now may be sent. Once it may not, nor may any from before.
    pub fn may_capture(&self) -> bool {
        self.may_send() && (self.mode == TransmitMode::VoiceActivity || self.push_to_talk)
    }

    /// Whether the microphone has to be open.
    pub fn wants_input(&self) -> bool {
        self.transmit || self.monitor || self.record == Record::On
    }

    /// Where sound captured now goes.
    pub fn takes(&self) -> Takes {
        if self.may_capture() {
            Takes::Call
        } else if self.record == Record::On && !self.monitor {
            Takes::Recording
        } else {
            Takes::Nothing
        }
    }
}

impl Default for Controls {
    fn default() -> Self {
        Self {
            mode: TransmitMode::VoiceActivity,
            threshold_db: -50.0,
            push_to_talk: false,
            transmit: false,
            monitor: false,
            hear: false,
            record: Record::Off,
            echo_cancellation: false,
            noise_suppression: NoiseSuppression::Off,
            codec: VoiceSettings::default(),
            input_gain: 1.0,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Output {
    /// A client-to-server voice datagram ([`voice::encode_outgoing`] layout).
    Datagram(Vec<u8>),
    /// Started or stopped transmitting.
    Speaking(bool),
    /// Input levels in dBFS, for a meter: what would be sent, and what the device delivered.
    Level { db: f32, raw_db: f32 },
    /// Strong noise suppression gave up, so it's on standard until there's another
    /// [`Processor::set_strong`].
    #[cfg(not(target_arch = "wasm32"))]
    StrongGaveUp { too_slow: bool },
    /// How the recording is going.
    Recording(Progress),
    /// The recording ended.
    Recorded(Recording),
}

pub struct Processor {
    /// Resampler for the current device rate and channel count.
    resampler: Option<(u32, Resampler)>,
    /// Resampled audio not yet cut into frames, interleaved.
    pending: Vec<f32>,
    /// Where in the stream `pending` starts, in samples per channel.
    at: u64,
    gate: Gate,
    /// What the gate is or was last open for.
    takes: Takes,
    recorder: Option<Recorder>,
    /// The frame being processed, reused.
    frame: Vec<f32>,
    dead_side: DeadSide,
    #[cfg(not(target_arch = "wasm32"))]
    enhancer: Option<Enhancer>,
    /// Strong noise suppression from an enhancer that's gone, for someone else to drop.
    #[cfg(not(target_arch = "wasm32"))]
    spent: Option<Box<Strong>>,
    /// What the speakers play, for the echo canceller.
    #[cfg(not(target_arch = "wasm32"))]
    played: Arc<Ring>,
    /// To the speakers, for hearing yourself.
    heard: Arc<Ring>,
    hearing: bool,
    /// Scratch for `heard`.
    stereo: Vec<f32>,
    vad: Vad,
    encoder: Encoder,
    /// The encoder has been given sound, some of which it still holds.
    encoder_used: bool,
    /// The encoder was replaced since the last packet.
    encoder_new: bool,
    seq: u16,
    in_burst: bool,
    /// The previous frame, sent first when voice activity opens so the onset isn't clipped.
    preroll: Vec<f32>,
    /// There's something in `preroll` that may be sent, and nothing that mayn't.
    preroll_allowed: bool,
    level_peak: f32,
    raw_peak: f32,
    level_frames: u32,
}

impl Processor {
    /// `mixer` plays on the speakers this microphone can hear.
    pub fn new(settings: VoiceSettings, threshold_db: f32, mixer: &Mixer) -> Self {
        Self {
            resampler: None,
            pending: Vec::with_capacity(FRAME_SAMPLES * 8),
            at: 0,
            gate: Gate::default(),
            takes: Takes::Nothing,
            recorder: None,
            frame: Vec::with_capacity(FRAME_SAMPLES * 2),
            dead_side: DeadSide::default(),
            #[cfg(not(target_arch = "wasm32"))]
            enhancer: None,
            #[cfg(not(target_arch = "wasm32"))]
            spent: None,
            #[cfg(not(target_arch = "wasm32"))]
            played: mixer.played(),
            heard: mixer.heard(),
            hearing: false,
            stereo: Vec::with_capacity(FRAME_SAMPLES * 2),
            vad: Vad::new(threshold_db),
            encoder: Encoder::new(settings),
            encoder_used: false,
            encoder_new: false,
            seq: 0,
            in_burst: false,
            preroll: Vec::with_capacity(FRAME_SAMPLES * 2),
            preroll_allowed: false,
            level_peak: SILENCE_DB,
            raw_peak: SILENCE_DB,
            level_frames: 0,
        }
    }

    pub fn set_codec(&mut self, settings: VoiceSettings) {
        self.encoder.update(settings);
    }

    /// Hands over an [`Enhancer`] made for a stream about to start, so that its callback doesn't
    /// have to make one.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn set_enhancer(&mut self, enhancer: Enhancer) {
        self.replace_enhancer(Some(enhancer));
    }

    /// Keeps what's too large to free here, see [`Self::take_idle_strong`].
    #[cfg(not(target_arch = "wasm32"))]
    fn replace_enhancer(&mut self, enhancer: Option<Enhancer>) {
        let old = std::mem::replace(&mut self.enhancer, enhancer);
        if let Some(strong) = old.and_then(Enhancer::into_strong) {
            self.spent = Some(strong);
        }
    }

    /// Hands over strong noise suppression, see [`Enhancer::set_strong`]. Gives back what isn't
    /// needed: the last one, or this one if there's no stream it fits.
    #[cfg(not(target_arch = "wasm32"))]
    #[must_use = "drop it off the audio callback"]
    pub fn set_strong(&mut self, strong: Box<Strong>) -> Option<Box<Strong>> {
        match &mut self.enhancer {
            Some(enhancer) => enhancer.set_strong(strong),
            None => Some(strong),
        }
    }

    /// See [`Enhancer::strong_state`].
    #[cfg(not(target_arch = "wasm32"))]
    pub fn strong_state(&self) -> (bool, bool) {
        self.enhancer.as_ref().map_or((false, false), Enhancer::strong_state)
    }

    /// Takes back strong noise suppression that's no longer in use, to be dropped somewhere
    /// that may take its time.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn take_idle_strong(&mut self) -> Option<Box<Strong>> {
        self.spent.take().or_else(|| self.enhancer.as_mut()?.take_idle_strong())
    }

    /// What [`Takes::Recording`] goes to from now on, in place of any other.
    pub fn record(&mut self, recorder: Option<Recorder>) {
        self.recorder = recorder;
    }

    /// Ends the recording, if it hasn't yet, and hands over what there is.
    pub fn finish_recording(&mut self, out: &mut impl FnMut(Output)) {
        if let Some(recorder) = self.recorder.take() {
            out(Output::Recorded(recorder.finish()));
        }
    }

    pub fn is_transmitting(&self) -> bool {
        self.in_burst
    }

    /// Feeds samples captured at `rate` under these `controls`: mono, or stereo interleaved when
    /// `channels` is 2.
    pub fn push(
        &mut self,
        rate: u32,
        channels: usize,
        samples: &[f32],
        controls: &Controls,
        out: &mut impl FnMut(Output),
    ) {
        self.push_captured((rate, channels), samples, 0, controls, out);
    }

    /// [`Self::push`] when the first `refused` samples (per channel) were captured before sending
    /// was allowed.
    pub fn push_captured(
        &mut self,
        (rate, channels): (u32, usize),
        samples: &[f32],
        refused: usize,
        controls: &Controls,
        out: &mut impl FnMut(Output),
    ) {
        let takes = controls.takes();
        if takes != self.takes || takes == Takes::Nothing {
            self.close(out);
        }
        self.takes = takes;
        if samples.is_empty() {
            return;
        }
        let channels = channels.clamp(1, 2);
        let resampler = match &mut self.resampler {
            Some((r, resampler)) if *r == rate && resampler.channels() == channels => resampler,
            slot => {
                // New device or format: start the stream over.
                self.pending.clear();
                self.preroll.clear();
                self.dead_side = DeadSide::default();
                self.gate.close();
                &mut slot.insert((rate, Resampler::with_channels(rate, SAMPLE_RATE, channels))).1
            }
        };
        let (before, samples) = samples.split_at((refused * channels).min(samples.len()));
        resampler.process(before, &mut self.pending);
        if takes == Takes::Nothing || samples.is_empty() {
            self.gate.close();
        } else if !before.is_empty() || !self.gate.is_open() {
            // The next few resampled ones are still partly made from what came before.
            self.gate.open(self.at + (self.pending.len() / channels + resampler.leftover()) as u64);
        }
        resampler.process(samples, &mut self.pending);
        let len = FRAME_SAMPLES * channels;
        let gain = controls.input_gain.clamp(0.0, 2.0);
        let mut frame = std::mem::take(&mut self.frame);
        let mut start = 0;
        while self.pending.len() - start >= len {
            frame.clear();
            frame.extend_from_slice(&self.pending[start..start + len]);
            start += len;
            let raw_db = if takes == Takes::Recording { level_db_interleaved(&frame, channels) } else { SILENCE_DB };
            if controls.monitor {
                self.raw_peak = self.raw_peak.max(level_db_interleaved(&frame, channels));
            }
            let live = if channels == 2 { self.dead_side.update(&frame) } else { None };
            #[cfg(not(target_arch = "wasm32"))]
            let reach = self.enhance(&mut frame, channels, controls, out);
            #[cfg(target_arch = "wasm32")]
            let reach = 0;
            if let Some(live) = live {
                for side in frame.as_chunks_mut::<2>().0 {
                    side[1 - live] = side[live];
                }
            }
            if gain != 1.0 {
                for sample in &mut frame {
                    *sample = (*sample * gain).clamp(-1.0, 1.0);
                }
            }
            self.frame(&mut frame, channels, reach, raw_db, controls, out);
            self.at += FRAME_SAMPLES as u64;
        }
        self.frame = frame;
        self.pending.drain(..start);
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn enhance(
        &mut self,
        frame: &mut [f32],
        channels: usize,
        controls: &Controls,
        out: &mut impl FnMut(Output),
    ) -> u64 {
        let (echo, noise) = (controls.echo_cancellation, controls.noise_suppression);
        if self.enhancer.as_ref().is_none_or(|e| e.channels() != channels) && (echo || noise.is_on()) {
            self.replace_enhancer(Some(Enhancer::new(channels, self.played.clone())));
        }
        let Some(enhancer) = self.enhancer.as_mut().filter(|e| e.channels() == channels) else { return 0 };
        let reach = enhancer.process(frame, echo, noise);
        if let Some(too_slow) = enhancer.strong_gave_up() {
            out(Output::StrongGaveUp { too_slow });
        }
        reach
    }

    /// As if strong noise suppression had taken far too long for a while, and that was found out
    /// in the last block of a frame: it's still to fade out.
    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub(crate) fn strong_gives_up_last(&mut self) {
        let enhancer = self.enhancer.as_mut().unwrap();
        enhancer.slow_strong_down();
        let mut block = vec![0.0; crate::enhance::BLOCK * enhancer.channels()];
        enhancer.process(&mut block, true, NoiseSuppression::Strong);
        assert_eq!(enhancer.strong_gave_up(), Some(true));
    }

    /// Ends a talk burst in progress, e.g. because the microphone closed, so receivers' speaking
    /// indicators clear. Also drops partial audio so the next stream starts clean.
    pub fn stop(&mut self, out: &mut impl FnMut(Output)) {
        self.close(out);
        self.resampler = None;
        self.pending.clear();
        self.preroll.clear();
        self.at = 0;
        self.hearing = false;
        #[cfg(not(target_arch = "wasm32"))]
        self.replace_enhancer(None);
    }

    /// Nothing may be sent any more. Ends a talk burst in progress right away, and lets go of
    /// all sound on its way: the encoder holds some of the last packet's too, so that's replaced.
    pub fn close(&mut self, out: &mut impl FnMut(Output)) {
        if self.in_burst {
            self.end_burst(out);
        }
        self.gate.close();
        self.preroll_allowed = false;
        if self.encoder_used {
            self.encoder = Encoder::new(self.encoder.settings());
            self.encoder_used = false;
            self.encoder_new = true;
        }
    }

    fn frame(
        &mut self,
        frame: &mut [f32],
        channels: usize,
        reach: u64,
        raw_db: f32,
        controls: &Controls,
        out: &mut impl FnMut(Output),
    ) {
        if controls.codec.clamped() != self.encoder.settings() {
            self.encoder.update(controls.codec);
        }
        let level = level_db_interleaved(frame, channels);
        if controls.monitor {
            self.level_peak = self.level_peak.max(level);
            self.level_frames += 1;
            if self.level_frames >= LEVEL_EVERY {
                out(Output::Level { db: self.level_peak, raw_db: self.raw_peak });
                self.level_peak = SILENCE_DB;
                self.raw_peak = SILENCE_DB;
                self.level_frames = 0;
            }
        }
        if self.vad.threshold() != controls.threshold_db {
            self.vad.set_threshold(controls.threshold_db);
        }
        let voice = self.vad.update(level);
        self.hear(frame, channels, controls, voice);
        if controls.monitor {
            // Kept as it is, for hearing yourself.
            self.preroll.clear();
            self.preroll.extend_from_slice(frame);
            self.preroll_allowed = false;
            return;
        }
        let allowed = self.gate.pass(frame, channels, self.at, reach);
        if self.takes == Takes::Recording {
            // None of it is for the call, not even the moment before it's back.
            self.preroll.clear();
            self.preroll_allowed = false;
            if allowed && let Some(recorder) = &mut self.recorder {
                if let Some(progress) = recorder.push(frame, channels, raw_db) {
                    out(Output::Recording(progress));
                }
                if recorder.is_full() {
                    self.finish_recording(out);
                }
            }
            return;
        }
        if allowed && (voice || controls.mode == TransmitMode::PushToTalk) {
            if !self.in_burst {
                self.in_burst = true;
                out(Output::Speaking(true));
                if std::mem::take(&mut self.encoder_new) {
                    // Starting with silence brings the listeners' decoders in step with it, or
                    // something quiet could come out as loud as what they heard last.
                    self.send(&[0.0; FRAME_SAMPLES], 1, out);
                }
                if controls.mode == TransmitMode::VoiceActivity
                    && self.preroll.len() == frame.len()
                    && self.preroll_allowed
                {
                    let preroll = std::mem::take(&mut self.preroll);
                    self.send(&preroll, channels, out);
                    self.preroll = preroll;
                }
            }
            self.send(frame, channels, out);
        } else if self.in_burst {
            self.end_burst(out);
        }
        self.preroll.clear();
        self.preroll.extend_from_slice(frame);
        self.preroll_allowed = allowed;
    }

    /// Sends the frame to the speakers if you're listening to yourself: what others would hear,
    /// so only while voice activity is open. Push-to-talk has no such gate to test.
    fn hear(&mut self, frame: &[f32], channels: usize, controls: &Controls, voice: bool) {
        let hearing = controls.monitor && controls.hear && (voice || controls.mode == TransmitMode::PushToTalk);
        if hearing {
            let mono = controls.codec.clamped().codec.channels() == 1;
            if !self.hearing && self.preroll.len() == frame.len() {
                let preroll = std::mem::take(&mut self.preroll);
                self.play(&preroll, channels, mono);
                self.preroll = preroll;
            }
            self.play(frame, channels, mono);
        }
        self.hearing = hearing;
    }

    /// Queues a frame for the speakers, mixed down first if it would be for sending.
    fn play(&mut self, frame: &[f32], channels: usize, mono: bool) {
        self.stereo.clear();
        match channels {
            2 if mono => self.stereo.extend(frame.as_chunks::<2>().0.iter().flat_map(|[l, r]| [(l + r) * 0.5; 2])),
            2 => self.stereo.extend_from_slice(frame),
            _ => self.stereo.extend(frame.iter().flat_map(|&s| [s, s])),
        }
        self.heard.push(&self.stereo);
    }

    fn send(&mut self, frame: &[f32], channels: usize, out: &mut impl FnMut(Output)) {
        self.encoder_used = true;
        let seq = &mut self.seq;
        self.encoder.encode(frame, channels, |opus| {
            out(Output::Datagram(voice::encode_outgoing(*seq, opus)));
            *seq = seq.wrapping_add(1);
        });
    }

    fn end_burst(&mut self, out: &mut impl FnMut(Output)) {
        out(Output::Datagram(voice::encode_outgoing(self.seq, &[])));
        self.seq = self.seq.wrapping_add(1);
        self.in_burst = false;
        out(Output::Speaking(false));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn processor(settings: VoiceSettings) -> Processor {
        Processor::new(settings, -40.0, &Mixer::new())
    }

    fn tone(amplitude: f32, frames: usize) -> Vec<f32> {
        (0..frames * FRAME_SAMPLES).map(|i| amplitude * (i as f32 * 0.06).sin()).collect()
    }

    fn collect(p: &mut Processor, rate: u32, samples: &[f32], controls: &Controls) -> Vec<Output> {
        let mut outputs = Vec::new();
        p.push(rate, 1, samples, controls, &mut |o| outputs.push(o));
        outputs
    }

    fn datagrams(outputs: &[Output]) -> Vec<(u16, usize)> {
        outputs
            .iter()
            .filter_map(|o| match o {
                Output::Datagram(d) => voice::decode_outgoing(d).map(|(seq, opus)| (seq, opus.len())),
                _ => None,
            })
            .collect()
    }

    fn vad_on() -> Controls {
        Controls { transmit: true, threshold_db: -40.0, ..Controls::default() }
    }

    #[test]
    fn silence_sends_nothing() {
        let mut p = processor(VoiceSettings::default());
        let out = collect(&mut p, SAMPLE_RATE, &tone(0.0, 10), &vad_on());
        assert!(out.is_empty());
    }

    #[test]
    fn voice_activity_burst_with_preroll_hangover_and_end_marker() {
        let mut p = processor(VoiceSettings::default());
        let c = vad_on();
        let mut out = collect(&mut p, SAMPLE_RATE, &tone(0.0, 2), &c);
        out.extend(collect(&mut p, SAMPLE_RATE, &tone(0.3, 10), &c));
        out.extend(collect(&mut p, SAMPLE_RATE, &tone(0.0, 40), &c));
        assert_eq!(out.iter().filter(|o| matches!(o, Output::Speaking(true))).count(), 1);
        assert_eq!(out.last(), Some(&Output::Speaking(false)));
        let d = datagrams(&out);
        // Sequence numbers run without gaps; the last packet is the empty end marker.
        assert!(d.windows(2).all(|w| w[1].0 == w[0].0.wrapping_add(1)));
        assert_eq!(d.last().unwrap().1, 0);
        assert!(d[..d.len() - 1].iter().all(|&(_, len)| len > 0));
        // Preroll + 10 voiced frames + at least the hangover.
        let hangover = (crate::vad::HANGOVER_MS / crate::FRAME_MS) as usize;
        assert!(d.len() > 10 + hangover, "{} packets", d.len());
    }

    #[test]
    fn not_allowed_to_transmit_means_silence_but_level_still_reported() {
        let mut p = processor(VoiceSettings::default());
        let c = Controls { transmit: false, monitor: true, ..vad_on() };
        let out = collect(&mut p, SAMPLE_RATE, &tone(0.3, 9), &c);
        assert!(datagrams(&out).is_empty());
        let levels: Vec<f32> =
            out.iter().filter_map(|o| if let Output::Level { db, .. } = o { Some(*db) } else { None }).collect();
        assert_eq!(levels.len(), 3);
        assert!(levels.iter().all(|&l| l > -20.0));
    }

    #[test]
    fn muting_mid_burst_ends_it() {
        let mut p = processor(VoiceSettings::default());
        let mut c = vad_on();
        collect(&mut p, SAMPLE_RATE, &tone(0.3, 3), &c);
        assert!(p.is_transmitting());
        c.transmit = false;
        let out = collect(&mut p, SAMPLE_RATE, &tone(0.3, 1), &c);
        assert_eq!(datagrams(&out).len(), 1);
        assert_eq!(datagrams(&out)[0].1, 0);
        assert!(!p.is_transmitting());
    }

    #[test]
    fn stopping_the_microphone_ends_the_burst() {
        let mut p = processor(VoiceSettings::default());
        collect(&mut p, SAMPLE_RATE, &tone(0.3, 3), &vad_on());
        let mut out = Vec::new();
        p.stop(&mut |o| out.push(o));
        assert_eq!(datagrams(&out), vec![(datagrams(&out)[0].0, 0)]);
        assert_eq!(out.last(), Some(&Output::Speaking(false)));
        out.clear();
        p.stop(&mut |o| out.push(o));
        assert!(out.is_empty());
    }

    #[test]
    fn follows_codec_changes() {
        let mut p = processor(VoiceSettings::default());
        let music = VoiceSettings { codec: fireside_proto::VoiceCodec::OpusMusic, bitrate: 128_000 };
        let c = Controls { mode: TransmitMode::PushToTalk, push_to_talk: true, codec: music, ..vad_on() };
        collect(&mut p, SAMPLE_RATE, &tone(0.3, 1), &c);
        assert_eq!(p.encoder.settings(), music);
    }

    #[test]
    fn push_to_talk_sends_only_while_held() {
        let mut p = processor(VoiceSettings::default());
        let mut c = Controls { mode: TransmitMode::PushToTalk, ..vad_on() };
        // Loud but not held: nothing.
        assert!(collect(&mut p, SAMPLE_RATE, &tone(0.3, 5), &c).is_empty());
        // Held, even in silence: sends every frame.
        c.push_to_talk = true;
        let held = collect(&mut p, SAMPLE_RATE, &tone(0.0, 5), &c);
        assert_eq!(datagrams(&held).len(), 5);
        c.push_to_talk = false;
        let released = collect(&mut p, SAMPLE_RATE, &tone(0.0, 10), &c);
        let d = datagrams(&released);
        assert_eq!(d.len(), 1, "only the end");
        assert_eq!(d[0].1, 0);
        assert_eq!(released.last(), Some(&Output::Speaking(false)));
        // Again: one of silence first, for the new encoder.
        c.push_to_talk = true;
        let again = collect(&mut p, SAMPLE_RATE, &tone(0.0, 5), &c);
        assert_eq!(datagrams(&again).len(), 6);
    }

    #[test]
    fn resamples_other_device_rates() {
        let mut p = processor(VoiceSettings::default());
        let c = Controls { mode: TransmitMode::PushToTalk, push_to_talk: true, ..vad_on() };
        // One second at 44.1 kHz is fifty 20 ms frames at 48 kHz (give or take the last one).
        let samples = vec![0.0; 44_100];
        let out = collect(&mut p, 44_100, &samples, &c);
        let n = datagrams(&out).len();
        assert!((49..=50).contains(&n), "{n} frames");
    }

    fn music(kbps: u32) -> VoiceSettings {
        VoiceSettings { codec: fireside_proto::VoiceCodec::OpusMusic, bitrate: kbps * 1000 }
    }

    fn stereo(left: f32, right: f32, frames: usize) -> Vec<f32> {
        tone(1.0, frames).into_iter().flat_map(|s| [s * left, s * right]).collect()
    }

    #[test]
    fn stereo_input_is_sent_as_stereo_packets() {
        let mut p = processor(music(128));
        let c = Controls { mode: TransmitMode::PushToTalk, push_to_talk: true, codec: music(128), ..vad_on() };
        let mut out = Vec::new();
        p.push(SAMPLE_RATE, 2, &stereo(0.3, 0.1, 5), &c, &mut |o| out.push(o));
        let packets: Vec<Vec<u8>> = out
            .iter()
            .filter_map(|o| match o {
                Output::Datagram(d) => voice::decode_outgoing(d).map(|(_, opus)| opus.to_vec()),
                _ => None,
            })
            .collect();
        assert_eq!(packets.len(), 5);
        assert!(packets.iter().all(|p| crate::codec::packet_channels(p) == Some(2)));
    }

    #[test]
    fn highest_bitrates_send_two_packets_per_frame() {
        let mut p = processor(music(510));
        let c = Controls { mode: TransmitMode::PushToTalk, push_to_talk: true, codec: music(510), ..vad_on() };
        let mut out = Vec::new();
        p.push(44_100, 2, &stereo(0.3, 0.3, 5), &c, &mut |o| out.push(o));
        let d = datagrams(&out);
        // Five 20 ms frames at 44.1 kHz resample to four or five at 48 kHz; two packets each.
        assert!(d.len() == 8 || d.len() == 10, "{} packets", d.len());
        assert!(d.windows(2).all(|w| w[1].0 == w[0].0.wrapping_add(1)));
        assert!(d.iter().all(|&(_, len)| len > 0 && len <= voice::MAX_OPUS_PAYLOAD));
    }

    #[test]
    fn a_sound_on_one_side_opens_voice_activity() {
        let mut p = processor(VoiceSettings::default());
        p.push(SAMPLE_RATE, 2, &stereo(0.0, 0.3, 6), &vad_on(), &mut |_| {});
        assert!(p.is_transmitting());
        let c = Controls { monitor: true, ..vad_on() };
        let mut out = Vec::new();
        p.push(SAMPLE_RATE, 2, &stereo(0.0, 0.3, 6), &c, &mut |o| out.push(o));
        assert!(!p.is_transmitting(), "testing sends nothing");
        let levels: Vec<f32> =
            out.iter().filter_map(|o| if let Output::Level { db, .. } = o { Some(*db) } else { None }).collect();
        assert!(levels.iter().all(|&l| l > -20.0), "{levels:?}");
    }

    #[test]
    fn switching_between_mono_and_stereo_devices_starts_clean() {
        let mut p = processor(VoiceSettings::default());
        let c = Controls { mode: TransmitMode::PushToTalk, push_to_talk: true, ..vad_on() };
        let mut out = Vec::new();
        // Half a frame in stereo, then a mono device: the stereo leftovers are dropped.
        p.push(SAMPLE_RATE, 2, &stereo(0.3, 0.3, 1)[..FRAME_SAMPLES], &c, &mut |o| out.push(o));
        p.push(SAMPLE_RATE, 1, &tone(0.3, 2), &c, &mut |o| out.push(o));
        assert_eq!(datagrams(&out).len(), 2);
    }

    /// Decodes the processor's packets and returns the last 20 ms's (left, right) levels.
    fn decoded_sides(out: &[Output]) -> (f32, f32) {
        let mut dec = crate::codec::Decoder::new();
        let mut pcm = Vec::new();
        for o in out {
            if let Output::Datagram(d) = o
                && let Some((_, opus)) = voice::decode_outgoing(d)
                && !opus.is_empty()
            {
                pcm.extend_from_slice(dec.decode(opus));
            }
        }
        let tail = &pcm[pcm.len() - FRAME_SAMPLES * 2..];
        let side = |s: usize| crate::vad::level_db(&tail.iter().skip(s).step_by(2).copied().collect::<Vec<_>>());
        (side(0), side(1))
    }

    #[test]
    fn a_dead_second_input_is_filled_from_the_live_one() {
        // An older server may still call a 128 kbps channel Opus Voice; it's coded stereo anyway.
        let legacy = VoiceSettings { codec: fireside_proto::VoiceCodec::OpusVoice, bitrate: 128_000 };
        // Mic on input 1; input 2 digital silence, or a -90 dBFS noise floor.
        for (codec, floor) in [(music(128), 0.0), (music(128), 3e-5), (legacy, 0.0)] {
            let c = Controls { mode: TransmitMode::PushToTalk, push_to_talk: true, codec, ..vad_on() };
            let mut p = processor(music(128));
            let mut seed = 7u32;
            let input: Vec<f32> = tone(0.3, 20)
                .into_iter()
                .flat_map(|s| {
                    seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    [s, floor * ((seed >> 8) as f32 / (1 << 24) as f32 - 0.5)]
                })
                .collect();
            let mut out = Vec::new();
            p.push(SAMPLE_RATE, 2, &input, &c, &mut |o| out.push(o));
            assert_eq!(p.dead_side.live, Some(0), "floor {floor}");
            let (left, right) = decoded_sides(&out);
            assert!((left - right).abs() < 1.0, "floor {floor}: left {left}, right {right}");
        }
    }

    /// A mono codec averages the sides, and with a dead one that would be half the volume.
    #[test]
    fn a_dead_second_input_doesnt_halve_the_volume_in_mono() {
        let c = Controls { mode: TransmitMode::PushToTalk, push_to_talk: true, ..vad_on() };
        assert_eq!(c.codec.clamped().codec.channels(), 1);
        let level = |channels: usize, input: &[f32]| {
            let mut p = processor(c.codec);
            let mut out = Vec::new();
            p.push(SAMPLE_RATE, channels, input, &c, &mut |o| out.push(o));
            decoded_sides(&out).0
        };
        let mono = level(1, &tone(0.3, 20));
        for (what, sides) in [("left", [0.3, 0.0]), ("right", [0.0, 0.3]), ("both", [0.3, 0.3])] {
            let stereo = level(2, &stereo(sides[0], sides[1], 20));
            assert!((stereo - mono).abs() < 0.5, "mic on {what}: {stereo:.1} dB, {mono:.1} as mono");
        }
    }

    #[test]
    fn true_stereo_is_kept() {
        let c = Controls { mode: TransmitMode::PushToTalk, push_to_talk: true, codec: music(128), ..vad_on() };
        let mut p = processor(music(128));
        let mut out = Vec::new();
        // Right 10 dB below the left: quieter, but plainly carrying signal.
        p.push(SAMPLE_RATE, 2, &stereo(0.3, 0.095, 20), &c, &mut |o| out.push(o));
        assert_eq!(p.dead_side.live, None);
        let (left, right) = decoded_sides(&out);
        assert!((left - right - 10.0).abs() < 2.0, "left {left}, right {right}");
    }

    #[test]
    fn dead_side_detection_has_hysteresis_and_ignores_silence() {
        let frame = |l: f32, r: f32| stereo(l, r, 1);
        let mut d = DeadSide::default();
        assert_eq!(d.update(&frame(0.0, 0.0)), None); // Nothing to judge by.
        assert_eq!(d.update(&frame(0.0, 0.3)), Some(1));
        for _ in 0..500 {
            d.update(&frame(0.0, 0.0)); // Silence keeps the decision.
        }
        assert_eq!(d.live, Some(1));
        // The left comes alive: back to stereo once it's within 30 dB.
        let mut frames = 0;
        while d.update(&frame(0.3, 0.3)).is_some() {
            frames += 1;
            assert!(frames < 100, "never went back to stereo");
        }
    }
}
