//! Turns microphone audio into voice datagrams: resample to 48 kHz, cut into 20 ms frames, gate
//! with voice activity or push-to-talk, encode, and mark the end of each talk burst.
//!
//! The microphone arrives mono or stereo. Gating always works on 20 ms frames, whatever the
//! codec sends: the encoder turns each frame into one packet, or two 10 ms packets at the highest
//! Opus Music bitrates, each with its own sequence number.

use fireside_proto::{VoiceSettings, voice};

use crate::codec::Encoder;
use crate::resample::Resampler;
use crate::vad::{Vad, level_db_interleaved};
use crate::{FRAME_MS, FRAME_SAMPLES, SAMPLE_RATE, TransmitMode};

/// Frames per input level report (~16 Hz).
const LEVEL_EVERY: u32 = 3;
/// Push-to-talk keeps sending this long after release, covering the audio still in the device
/// buffers when the key came up.
const PTT_TAIL_MS: u32 = 40;

/// The switches the processor reads every frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Controls {
    pub mode: TransmitMode,
    pub threshold_db: f32,
    pub push_to_talk: bool,
    /// Allowed to send at all: in a voice channel and not muted or deafened.
    pub transmit: bool,
    /// Report input levels for a settings meter.
    pub monitor: bool,
    /// Codec settings of the channel being transmitted to. Applied from the next frame.
    pub codec: VoiceSettings,
    /// Microphone volume as a linear gain (0.0 to 2.0), applied before the meter and voice
    /// activity see the audio.
    pub input_gain: f32,
}

impl Default for Controls {
    fn default() -> Self {
        Self {
            mode: TransmitMode::VoiceActivity,
            threshold_db: -50.0,
            push_to_talk: false,
            transmit: false,
            monitor: false,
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
    /// Input level in dBFS, for a meter.
    Level(f32),
}

pub struct Processor {
    /// Resampler for the current device rate and channel count.
    resampler: Option<(u32, Resampler)>,
    /// Resampled audio not yet cut into frames, interleaved.
    pending: Vec<f32>,
    /// The frame being processed, reused.
    frame: Vec<f32>,
    vad: Vad,
    encoder: Encoder,
    seq: u16,
    in_burst: bool,
    ptt_tail: u32,
    /// The previous frame, sent first when voice activity opens so the onset isn't clipped.
    preroll: Vec<f32>,
    level_peak: f32,
    level_frames: u32,
}

impl Processor {
    pub fn new(settings: VoiceSettings, threshold_db: f32) -> Self {
        Self {
            resampler: None,
            pending: Vec::with_capacity(FRAME_SAMPLES * 8),
            frame: Vec::with_capacity(FRAME_SAMPLES * 2),
            vad: Vad::new(threshold_db),
            encoder: Encoder::new(settings),
            seq: 0,
            in_burst: false,
            ptt_tail: 0,
            preroll: Vec::new(),
            level_peak: crate::vad::SILENCE_DB,
            level_frames: 0,
        }
    }

    pub fn set_codec(&mut self, settings: VoiceSettings) {
        self.encoder.update(settings);
    }

    pub fn is_transmitting(&self) -> bool {
        self.in_burst
    }

    /// Feeds samples captured at `rate`: mono, or stereo interleaved when `channels` is 2.
    pub fn push(
        &mut self,
        rate: u32,
        channels: usize,
        samples: &[f32],
        controls: &Controls,
        out: &mut impl FnMut(Output),
    ) {
        let channels = channels.clamp(1, 2);
        let resampler = match &mut self.resampler {
            Some((r, resampler)) if *r == rate && resampler.channels() == channels => resampler,
            slot => {
                // New device or format: start the stream over.
                self.pending.clear();
                self.preroll.clear();
                &mut slot.insert((rate, Resampler::with_channels(rate, SAMPLE_RATE, channels))).1
            }
        };
        resampler.process(samples, &mut self.pending);
        let len = FRAME_SAMPLES * channels;
        let gain = controls.input_gain.clamp(0.0, 2.0);
        let mut frame = std::mem::take(&mut self.frame);
        let mut start = 0;
        while self.pending.len() - start >= len {
            frame.clear();
            frame.extend_from_slice(&self.pending[start..start + len]);
            start += len;
            if gain != 1.0 {
                for sample in &mut frame {
                    *sample = (*sample * gain).clamp(-1.0, 1.0);
                }
            }
            self.frame(&frame, channels, controls, out);
        }
        self.frame = frame;
        self.pending.drain(..start);
    }

    /// Ends a talk burst in progress, e.g. because the microphone closed, so receivers' speaking
    /// indicators clear. Also drops partial audio so the next stream starts clean.
    pub fn stop(&mut self, out: &mut impl FnMut(Output)) {
        self.end(out);
        self.resampler = None;
        self.pending.clear();
        self.preroll.clear();
    }

    /// Ends a talk burst in progress right away (transmitting was just disallowed).
    pub fn end(&mut self, out: &mut impl FnMut(Output)) {
        if self.in_burst {
            self.end_burst(out);
        }
    }

    fn frame(&mut self, frame: &[f32], channels: usize, controls: &Controls, out: &mut impl FnMut(Output)) {
        if controls.codec.clamped() != self.encoder.settings() {
            self.encoder.update(controls.codec);
        }
        let level = level_db_interleaved(frame, channels);
        if controls.monitor {
            self.level_peak = self.level_peak.max(level);
            self.level_frames += 1;
            if self.level_frames >= LEVEL_EVERY {
                out(Output::Level(self.level_peak));
                self.level_peak = crate::vad::SILENCE_DB;
                self.level_frames = 0;
            }
        }
        if self.vad.threshold() != controls.threshold_db {
            self.vad.set_threshold(controls.threshold_db);
        }
        let voice = self.vad.update(level);
        let want = controls.transmit
            && match controls.mode {
                TransmitMode::VoiceActivity => voice,
                TransmitMode::PushToTalk => {
                    if controls.push_to_talk {
                        self.ptt_tail = PTT_TAIL_MS / FRAME_MS;
                        true
                    } else if self.ptt_tail > 0 {
                        self.ptt_tail -= 1;
                        self.in_burst
                    } else {
                        false
                    }
                }
            };
        if want {
            if !self.in_burst {
                self.in_burst = true;
                out(Output::Speaking(true));
                if controls.mode == TransmitMode::VoiceActivity && self.preroll.len() == frame.len() {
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
    }

    fn send(&mut self, frame: &[f32], channels: usize, out: &mut impl FnMut(Output)) {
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
        self.ptt_tail = 0;
        out(Output::Speaking(false));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let mut p = Processor::new(VoiceSettings::default(), -40.0);
        let out = collect(&mut p, SAMPLE_RATE, &tone(0.0, 10), &vad_on());
        assert!(out.is_empty());
    }

    #[test]
    fn voice_activity_burst_with_preroll_hangover_and_end_marker() {
        let mut p = Processor::new(VoiceSettings::default(), -40.0);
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
        let hangover = (crate::vad::HANGOVER_MS / FRAME_MS) as usize;
        assert!(d.len() > 10 + hangover, "{} packets", d.len());
    }

    #[test]
    fn not_allowed_to_transmit_means_silence_but_level_still_reported() {
        let mut p = Processor::new(VoiceSettings::default(), -40.0);
        let c = Controls { transmit: false, monitor: true, ..vad_on() };
        let out = collect(&mut p, SAMPLE_RATE, &tone(0.3, 9), &c);
        assert!(datagrams(&out).is_empty());
        let levels: Vec<f32> =
            out.iter().filter_map(|o| if let Output::Level(l) = o { Some(*l) } else { None }).collect();
        assert_eq!(levels.len(), 3);
        assert!(levels.iter().all(|&l| l > -20.0));
    }

    #[test]
    fn muting_mid_burst_ends_it() {
        let mut p = Processor::new(VoiceSettings::default(), -40.0);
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
        let mut p = Processor::new(VoiceSettings::default(), -40.0);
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
        let mut p = Processor::new(VoiceSettings::default(), -40.0);
        let music = VoiceSettings { codec: fireside_proto::VoiceCodec::OpusMusic, bitrate: 128_000 };
        let c = Controls { mode: TransmitMode::PushToTalk, push_to_talk: true, codec: music, ..vad_on() };
        collect(&mut p, SAMPLE_RATE, &tone(0.3, 1), &c);
        assert_eq!(p.encoder.settings(), music);
    }

    #[test]
    fn push_to_talk_sends_only_while_held_plus_tail() {
        let mut p = Processor::new(VoiceSettings::default(), -40.0);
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
        let tail = (PTT_TAIL_MS / FRAME_MS) as usize;
        assert_eq!(d.len(), tail + 1);
        assert_eq!(d.last().unwrap().1, 0);
        assert_eq!(released.last(), Some(&Output::Speaking(false)));
    }

    #[test]
    fn resamples_other_device_rates() {
        let mut p = Processor::new(VoiceSettings::default(), -40.0);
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
        let mut p = Processor::new(music(128), -40.0);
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
        let mut p = Processor::new(music(510), -40.0);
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
        let mut p = Processor::new(VoiceSettings::default(), -40.0);
        let c = Controls { monitor: true, ..vad_on() };
        let mut out = Vec::new();
        p.push(SAMPLE_RATE, 2, &stereo(0.0, 0.3, 6), &c, &mut |o| out.push(o));
        assert!(p.is_transmitting());
        let levels: Vec<f32> =
            out.iter().filter_map(|o| if let Output::Level(l) = o { Some(*l) } else { None }).collect();
        assert!(levels.iter().all(|&l| l > -20.0), "{levels:?}");
    }

    #[test]
    fn switching_between_mono_and_stereo_devices_starts_clean() {
        let mut p = Processor::new(VoiceSettings::default(), -40.0);
        let c = Controls { mode: TransmitMode::PushToTalk, push_to_talk: true, ..vad_on() };
        let mut out = Vec::new();
        // Half a frame in stereo, then a mono device: the stereo leftovers are dropped.
        p.push(SAMPLE_RATE, 2, &stereo(0.3, 0.3, 1)[..FRAME_SAMPLES], &c, &mut |o| out.push(o));
        p.push(SAMPLE_RATE, 1, &tone(0.3, 2), &c, &mut |o| out.push(o));
        assert_eq!(datagrams(&out).len(), 2);
    }
}
