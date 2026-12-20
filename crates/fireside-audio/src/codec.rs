//! Opus encode and decode at 48 kHz mono, 20 ms frames, tuned from a channel's
//! [`VoiceSettings`].

use fireside_proto::voice::MAX_OPUS_PAYLOAD;
use fireside_proto::{VoiceCodec, VoiceSettings};
use opus_rs::{Application, Bandwidth, OpusDecoder, OpusEncoder, Signal};

use crate::{FRAME_SAMPLES, SAMPLE_RATE};

/// Loss rate the encoder plans in-band FEC for, in percent.
const EXPECTED_LOSS_PERCENT: i32 = 10;

pub struct Encoder {
    inner: OpusEncoder,
    settings: VoiceSettings,
    out: Vec<u8>,
}

impl Encoder {
    pub fn new(settings: VoiceSettings) -> Self {
        let settings = settings.clamped();
        let application = match settings.codec {
            VoiceCodec::OpusVoice => Application::Voip,
            VoiceCodec::OpusMusic => Application::Audio,
        };
        let mut inner = OpusEncoder::new(SAMPLE_RATE as i32, 1, application).expect("48 kHz mono is valid");
        inner.complexity = 10;
        inner.use_cbr = false;
        inner.use_inband_fec = true;
        inner.packet_loss_perc = EXPECTED_LOSS_PERCENT;
        match settings.codec {
            VoiceCodec::OpusVoice => inner.set_signal(Signal::Voice),
            VoiceCodec::OpusMusic => {
                inner.set_signal(Signal::Music);
                inner.set_bandwidth(Bandwidth::Fullband);
            }
        }
        let mut encoder = Self { inner, settings, out: vec![0; MAX_OPUS_PAYLOAD] };
        encoder.set_bitrate(settings.bitrate);
        encoder
    }

    pub fn settings(&self) -> VoiceSettings {
        self.settings
    }

    /// Applies new channel settings. A bitrate change is applied in place; a codec change needs a
    /// fresh encoder.
    pub fn update(&mut self, settings: VoiceSettings) {
        let settings = settings.clamped();
        if settings.codec != self.settings.codec {
            *self = Self::new(settings);
        } else if settings.bitrate != self.settings.bitrate {
            self.set_bitrate(settings.bitrate);
            self.settings = settings;
        }
    }

    fn set_bitrate(&mut self, bitrate: u32) {
        self.inner.bitrate_bps = bitrate as i32;
    }

    /// Encodes one 20 ms frame of [`FRAME_SAMPLES`] samples. Returns `None` if the encoder failed.
    pub fn encode(&mut self, frame: &[f32]) -> Option<&[u8]> {
        debug_assert_eq!(frame.len(), FRAME_SAMPLES);
        match self.inner.encode(frame, FRAME_SAMPLES, &mut self.out) {
            Ok(len) if len > 0 => Some(&self.out[..len]),
            Ok(_) => None,
            Err(e) => {
                tracing::warn!("opus encode failed: {e}");
                None
            }
        }
    }
}

pub struct Decoder {
    inner: OpusDecoder,
}

impl Default for Decoder {
    fn default() -> Self {
        Self::new()
    }
}

impl Decoder {
    pub fn new() -> Self {
        Self { inner: OpusDecoder::new(SAMPLE_RATE as i32, 1).expect("48 kHz mono is valid") }
    }

    /// Decodes one packet into `out` ([`FRAME_SAMPLES`] long). Fills silence on error.
    pub fn decode(&mut self, packet: &[u8], out: &mut [f32]) {
        self.run(out, |d, out| d.decode(packet, FRAME_SAMPLES, out));
    }

    /// Packet loss concealment for one missing frame.
    pub fn conceal(&mut self, out: &mut [f32]) {
        self.run(out, |d, out| d.decode(&[], FRAME_SAMPLES, out));
    }

    /// Rebuilds a missing frame from the in-band FEC carried by the packet after it (falls back to
    /// concealment when that packet has none).
    pub fn recover(&mut self, next: &[u8], out: &mut [f32]) {
        self.run(out, |d, out| d.decode_fec(next, FRAME_SAMPLES, out));
    }

    fn run(&mut self, out: &mut [f32], f: impl FnOnce(&mut OpusDecoder, &mut [f32]) -> Result<usize, &'static str>) {
        match f(&mut self.inner, out) {
            Ok(n) if n == FRAME_SAMPLES => {}
            Ok(n) => {
                let n = n.min(out.len());
                out[n..].fill(0.0);
            }
            Err(e) => {
                tracing::debug!("opus decode failed: {e}");
                out.fill(0.0);
                // Start clean: a corrupt packet can leave the decoder in a bad state.
                *self = Self::new();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vad::level_db;

    pub(crate) fn sine(freq: f32, amplitude: f32, start: usize) -> Vec<f32> {
        (start..start + FRAME_SAMPLES)
            .map(|i| amplitude * (std::f32::consts::TAU * freq * i as f32 / SAMPLE_RATE as f32).sin())
            .collect()
    }

    #[test]
    fn round_trips_speech_band_audio() {
        for codec in VoiceCodec::ALL {
            let mut enc = Encoder::new(VoiceSettings { codec, bitrate: 64_000 });
            let mut dec = Decoder::new();
            let mut out = vec![0.0; FRAME_SAMPLES];
            let mut last_level = crate::vad::SILENCE_DB;
            for n in 0..20 {
                let packet = enc.encode(&sine(440.0, 0.5, n * FRAME_SAMPLES)).expect("encodes").to_vec();
                assert!(packet.len() <= MAX_OPUS_PAYLOAD);
                dec.decode(&packet, &mut out);
                last_level = level_db(&out);
            }
            // A 0.5 amplitude sine is about -9 dBFS; allow for codec gain differences.
            assert!((last_level + 9.0).abs() < 3.0, "{codec:?}: decoded level {last_level}");
        }
    }

    #[test]
    fn bitrate_changes_packet_size() {
        let size = |bitrate| {
            let mut enc = Encoder::new(VoiceSettings { codec: VoiceCodec::OpusMusic, bitrate });
            (0..10).map(|n| enc.encode(&sine(1000.0, 0.5, n * FRAME_SAMPLES)).unwrap().len()).sum::<usize>()
        };
        assert!(size(128_000) > size(16_000) * 3);
    }

    #[test]
    fn update_switches_codec_and_bitrate() {
        let mut enc = Encoder::new(VoiceSettings::default());
        enc.update(VoiceSettings { codec: VoiceCodec::OpusVoice, bitrate: 32_000 });
        assert_eq!(enc.settings().bitrate, 32_000);
        enc.update(VoiceSettings { codec: VoiceCodec::OpusMusic, bitrate: 1_000_000 });
        assert_eq!(enc.settings(), VoiceSettings { codec: VoiceCodec::OpusMusic, bitrate: VoiceSettings::MAX_BITRATE });
        assert!(enc.encode(&sine(440.0, 0.5, 0)).is_some());
    }

    #[test]
    fn concealment_and_garbage_never_panic() {
        let mut dec = Decoder::new();
        let mut out = vec![1.0; FRAME_SAMPLES];
        dec.conceal(&mut out);
        dec.recover(&[0xff, 0x00, 0x12], &mut out);
        dec.decode(&[0xff; 7], &mut out);
        assert!(out.iter().all(|s| s.is_finite()));
    }
}
