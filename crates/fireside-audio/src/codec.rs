//! Opus encode and decode at 48 kHz, tuned from a channel's [`VoiceSettings`].
//!
//! - **Encoding** takes 20 ms of audio at a time. Opus Voice codes it mono, Opus Music stereo.
//!   Up to [`VoiceSettings::MAX_20MS_BITRATE`] that's one 20 ms packet; above it, two 10 ms
//!   packets, so no packet outgrows [`MAX_OPUS_PAYLOAD`].
//! - **Loss:** Opus Voice packets can carry in-band FEC, a rough copy of the one before, to rebuild
//!   a lost one from. Only Opus's speech modes can do that, so Opus Music goes without: it's coded
//!   in CELT, Opus's music mode, and a lost packet is concealed.
//! - **Decoding** is always to stereo. Each packet's TOC byte says how long it is and how many
//!   channels it has, so the decoder needs no settings: mono packets play on both channels, and
//!   10 and 20 ms packets can follow each other freely.

use fireside_proto::voice::MAX_OPUS_PAYLOAD;
use fireside_proto::{VoiceCodec, VoiceSettings};
use opus_rs::{Application, Bandwidth, OpusDecoder, OpusEncoder, Signal};

use crate::{FRAME_SAMPLES, SAMPLE_RATE};

/// Loss rate the encoder plans for, in percent.
const EXPECTED_LOSS_PERCENT: i32 = 10;
/// Channels the decoder outputs (and the mixer and playback work in).
pub const OUT_CHANNELS: usize = 2;
pub use fireside_proto::voice::{MAX_PACKET_SAMPLES, packet_samples};

/// Channels in an Opus packet (1 or 2), from its TOC byte.
pub fn packet_channels(packet: &[u8]) -> Option<usize> {
    packet.first().map(|toc| if toc & 0x04 != 0 { 2 } else { 1 })
}

pub struct Encoder {
    inner: OpusEncoder,
    settings: VoiceSettings,
    channels: usize,
    out: Vec<u8>,
    /// The frame converted to the encoder's channel count, when the input's differs.
    convert: Vec<f32>,
}

impl Encoder {
    pub fn new(settings: VoiceSettings) -> Self {
        Self::build(settings.clamped())
    }

    /// An encoder for a stream's sound: Opus Music's settings, at any bitrate.
    pub fn stereo(bitrate: u32) -> Self {
        Self::build(VoiceSettings { codec: VoiceCodec::OpusMusic, bitrate })
    }

    fn build(settings: VoiceSettings) -> Self {
        let application = match settings.codec {
            VoiceCodec::OpusVoice => Application::Voip,
            VoiceCodec::OpusMusic => Application::Audio,
        };
        let channels = settings.codec.channels();
        let mut inner = OpusEncoder::new(SAMPLE_RATE as i32, channels, application).expect("48 kHz is valid");
        inner.complexity = 10;
        inner.use_cbr = false;
        inner.packet_loss_perc = EXPECTED_LOSS_PERCENT;
        match settings.codec {
            VoiceCodec::OpusVoice => {
                inner.set_signal(Signal::Voice);
                inner.use_inband_fec = true;
            }
            VoiceCodec::OpusMusic => {
                // With FEC, the encoder would code music in a speech mode at any bitrate.
                inner.use_inband_fec = false;
                inner.set_signal(Signal::Music);
                inner.set_bandwidth(Bandwidth::Fullband);
            }
        }
        let mut encoder = Self {
            inner,
            settings,
            channels,
            out: vec![0; MAX_OPUS_PAYLOAD],
            convert: Vec::with_capacity(FRAME_SAMPLES * 2),
        };
        encoder.set_bitrate(settings.bitrate);
        encoder
    }

    pub fn settings(&self) -> VoiceSettings {
        self.settings
    }

    /// Channels coded: 1 for Opus Voice, 2 for Opus Music.
    pub fn channels(&self) -> usize {
        self.channels
    }

    /// Samples per channel in each packet: 960 (20 ms), or 480 (10 ms) at the highest bitrates.
    pub fn packet_samples(&self) -> usize {
        (SAMPLE_RATE * self.settings.frame_ms() / 1000) as usize
    }

    /// Applies new channel settings. A bitrate change is applied in place (including a change of
    /// packet length, which Opus allows between any two packets); a codec change needs a fresh
    /// encoder.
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

    /// Encodes one 20 ms frame: [`FRAME_SAMPLES`] per channel, `channels` (1 or 2) interleaved.
    /// Stereo input is averaged for a mono codec and mono input is copied to both sides for a
    /// stereo one. Calls `emit` with each packet, one or two of them. Returns how many were
    /// emitted (fewer if the encoder failed).
    pub fn encode(&mut self, frame: &[f32], channels: usize, mut emit: impl FnMut(&[u8])) -> usize {
        debug_assert_eq!(frame.len(), FRAME_SAMPLES * channels);
        let pcm: &[f32] = match (channels, self.channels) {
            (a, b) if a == b => frame,
            (2, 1) => {
                self.convert.clear();
                self.convert.extend(frame.as_chunks::<2>().0.iter().map(|[l, r]| (l + r) * 0.5));
                &self.convert
            }
            _ => {
                self.convert.clear();
                self.convert.extend(frame.iter().flat_map(|&s| [s, s]));
                &self.convert
            }
        };
        let samples = self.packet_samples();
        let mut sent = 0;
        for chunk in pcm.chunks_exact(samples * self.channels) {
            match self.inner.encode(chunk, samples, &mut self.out) {
                Ok(len) if len > 0 => {
                    emit(&self.out[..len]);
                    sent += 1;
                }
                Ok(_) => {}
                Err(e) => tracing::warn!("opus encode failed: {e}"),
            }
        }
        sent
    }
}

/// A stereo Opus decoder for one sender.
pub struct Decoder {
    inner: OpusDecoder,
    /// Interleaved stereo output of the last call.
    pcm: Vec<f32>,
    /// Length of the last packet, in samples per channel: what concealment fills.
    last_samples: usize,
}

impl Default for Decoder {
    fn default() -> Self {
        Self::new()
    }
}

impl Decoder {
    pub fn new() -> Self {
        Self {
            inner: OpusDecoder::new(SAMPLE_RATE as i32, OUT_CHANNELS).expect("48 kHz stereo is valid"),
            pcm: vec![0.0; MAX_PACKET_SAMPLES * OUT_CHANNELS],
            last_samples: FRAME_SAMPLES,
        }
    }

    /// Decodes one packet to interleaved stereo, as long as the packet says it is. Gives silence
    /// as long as the last packet on error.
    pub fn decode(&mut self, packet: &[u8]) -> &[f32] {
        let Some(samples) = packet_samples(packet) else {
            return self.silence();
        };
        self.last_samples = samples;
        self.run(samples, |d, out| d.decode(packet, samples, out))
    }

    /// Packet loss concealment for one missing packet, as long as the last one.
    pub fn conceal(&mut self) -> &[f32] {
        let samples = self.last_samples;
        self.run(samples, |d, out| d.decode(&[], samples, out))
    }

    /// Rebuilds a missing packet from the in-band FEC carried by the packet after it (falls back
    /// to concealment when that packet has none). The lost packet is taken to be as long as
    /// `next`.
    pub fn recover(&mut self, next: &[u8]) -> &[f32] {
        let Some(samples) = packet_samples(next) else {
            return self.conceal();
        };
        self.last_samples = samples;
        self.run(samples, |d, out| d.decode_fec(next, samples, out))
    }

    fn silence(&mut self) -> &[f32] {
        let len = self.last_samples * OUT_CHANNELS;
        self.pcm[..len].fill(0.0);
        &self.pcm[..len]
    }

    fn run(
        &mut self,
        samples: usize,
        f: impl FnOnce(&mut OpusDecoder, &mut [f32]) -> Result<usize, &'static str>,
    ) -> &[f32] {
        let len = samples * OUT_CHANNELS;
        match f(&mut self.inner, &mut self.pcm[..len]) {
            Ok(n) if n >= samples => {}
            Ok(n) => self.pcm[n * OUT_CHANNELS..len].fill(0.0),
            Err(e) => {
                tracing::debug!("opus decode failed: {e}");
                self.pcm[..len].fill(0.0);
                // Start clean: a corrupt packet can leave the decoder in a bad state.
                self.inner = OpusDecoder::new(SAMPLE_RATE as i32, OUT_CHANNELS).expect("48 kHz stereo is valid");
            }
        }
        &self.pcm[..len]
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::vad::level_db;

    pub(crate) fn sine(freq: f32, amplitude: f32, start: usize) -> Vec<f32> {
        (start..start + FRAME_SAMPLES)
            .map(|i| amplitude * (std::f32::consts::TAU * freq * i as f32 / SAMPLE_RATE as f32).sin())
            .collect()
    }

    /// Interleaved stereo: a tone on the left, a different, quieter one on the right.
    pub(crate) fn stereo_sines(frame: usize) -> Vec<f32> {
        let left = sine(440.0, 0.5, frame * FRAME_SAMPLES);
        let right = sine(1250.0, 0.1, frame * FRAME_SAMPLES);
        left.into_iter().zip(right).flat_map(|(l, r)| [l, r]).collect()
    }

    /// Deterministic white noise at full scale: the hardest content to compress.
    pub(crate) fn noise(channels: usize, seed: &mut u32) -> Vec<f32> {
        (0..FRAME_SAMPLES * channels)
            .map(|_| {
                *seed ^= *seed << 13;
                *seed ^= *seed >> 17;
                *seed ^= *seed << 5;
                (*seed as f32 / u32::MAX as f32) * 2.0 - 1.0
            })
            .collect()
    }

    fn encode(enc: &mut Encoder, frame: &[f32], channels: usize) -> Vec<Vec<u8>> {
        let mut packets = Vec::new();
        enc.encode(frame, channels, |p| packets.push(p.to_vec()));
        packets
    }

    fn channel(pcm: &[f32], side: usize) -> Vec<f32> {
        pcm.iter().skip(side).step_by(2).copied().collect()
    }

    #[test]
    fn round_trips_speech_band_audio() {
        for bitrate in [64_000, 128_000] {
            let codec = VoiceSettings::new(bitrate).codec;
            let mut enc = Encoder::new(VoiceSettings::new(bitrate));
            let mut dec = Decoder::new();
            let mut out = Vec::new();
            for n in 0..20 {
                for packet in encode(&mut enc, &sine(440.0, 0.5, n * FRAME_SAMPLES), 1) {
                    assert!(packet.len() <= MAX_OPUS_PAYLOAD);
                    assert_eq!(packet_channels(&packet), Some(codec.channels()));
                    out = dec.decode(&packet).to_vec();
                }
            }
            assert_eq!(out.len(), FRAME_SAMPLES * 2);
            // A 0.5 amplitude sine is about -9 dBFS; mono lands on both sides alike.
            for side in 0..2 {
                let level = level_db(&channel(&out, side));
                assert!((level + 9.0).abs() < 3.0, "{codec:?} side {side}: decoded level {level}");
            }
        }
    }

    #[test]
    fn stereo_round_trip_keeps_the_sides_apart() {
        let mut enc = Encoder::new(VoiceSettings { codec: VoiceCodec::OpusMusic, bitrate: 256_000 });
        let mut dec = Decoder::new();
        let mut out = Vec::new();
        for n in 0..20 {
            for packet in encode(&mut enc, &stereo_sines(n), 2) {
                assert_eq!(packet_channels(&packet), Some(2));
                out = dec.decode(&packet).to_vec();
            }
        }
        // Left: 0.5 amplitude (-9 dBFS). Right: 0.1 (-23 dBFS).
        let (left, right) = (level_db(&channel(&out, 0)), level_db(&channel(&out, 1)));
        assert!((left + 9.0).abs() < 2.0, "left {left}");
        assert!((right + 23.0).abs() < 2.0, "right {right}");
    }

    #[test]
    fn voice_codec_downmixes_stereo_input() {
        let mut enc = Encoder::new(VoiceSettings::default());
        let packets = encode(&mut enc, &stereo_sines(0), 2);
        assert_eq!(packets.len(), 1);
        assert_eq!(packet_channels(&packets[0]), Some(1));
    }

    #[test]
    fn frame_length_follows_bitrate() {
        for (bitrate, packets, samples) in [(64_000, 1, 960), (384_000, 1, 960), (448_000, 2, 480), (510_000, 2, 480)] {
            let mut enc = Encoder::new(VoiceSettings { codec: VoiceCodec::OpusMusic, bitrate });
            assert_eq!(enc.packet_samples(), samples);
            let out = encode(&mut enc, &stereo_sines(0), 2);
            assert_eq!(out.len(), packets, "{bitrate}");
            assert!(out.iter().all(|p| packet_samples(p) == Some(samples)), "{bitrate}");
        }
        // Switching in place between the two lengths.
        let mut enc = Encoder::new(VoiceSettings { codec: VoiceCodec::OpusMusic, bitrate: 320_000 });
        assert_eq!(encode(&mut enc, &stereo_sines(0), 2).len(), 1);
        enc.update(VoiceSettings { codec: VoiceCodec::OpusMusic, bitrate: 510_000 });
        assert_eq!(encode(&mut enc, &stereo_sines(1), 2).len(), 2);
    }

    /// Whether a packet is coded in CELT, rather than SILK or a hybrid of the two (RFC 6716
    /// section 3.1).
    fn is_celt(packet: &[u8]) -> bool {
        packet[0] >> 3 >= 16
    }

    #[test]
    fn music_channels_are_coded_in_music_mode() {
        for kbps in VoiceSettings::BITRATE_CHOICES {
            let settings = VoiceSettings::new(kbps * 1000);
            let mut enc = Encoder::new(settings);
            let mut seed = 0x1234_5678;
            for n in 0..60 {
                let frame = match n / 20 {
                    0 => stereo_sines(n),
                    1 => noise(2, &mut seed),
                    _ => vec![0.0; FRAME_SAMPLES * 2],
                };
                for packet in encode(&mut enc, &frame, 2) {
                    assert_eq!(is_celt(&packet), settings.codec == VoiceCodec::OpusMusic, "{kbps} kbps, frame {n}");
                }
            }
        }
    }

    /// Mid-call, listeners keep one decoder through every change, whatever mode it was in.
    #[test]
    fn changing_bitrate_mid_call_keeps_the_sound() {
        let mut enc = Encoder::new(VoiceSettings::new(64_000));
        let mut dec = Decoder::new();
        let mut frames = 0..;
        for kbps in [64, 96, 384, 510, 64, 510, 128, 95, 96] {
            let settings = VoiceSettings::new(kbps * 1000);
            enc.update(settings);
            for n in 0..20 {
                let frame = sine(440.0, 0.5, frames.next().unwrap() * FRAME_SAMPLES);
                let mut heard = Vec::new();
                for packet in encode(&mut enc, &frame, 1) {
                    assert_eq!(is_celt(&packet), settings.codec == VoiceCodec::OpusMusic, "{kbps} kbps");
                    heard.extend_from_slice(dec.decode(&packet));
                }
                let peak = heard.iter().fold(0.0f32, |most, s| most.max(s.abs()));
                assert!(peak < 0.7, "{kbps} kbps, frame {n}: peak {peak}");
                // A new encoder takes a moment to get going.
                if n >= 2 {
                    let level = level_db(&channel(&heard, 0));
                    assert!((level + 9.0).abs() < 1.5, "{kbps} kbps, frame {n}: level {level}");
                }
            }
        }
    }

    /// Worst case: full-scale white noise at every preset, long enough for VBR to settle and
    /// overshoot where it will. Prints the table with `--nocapture`.
    #[test]
    fn every_preset_fits_the_datagram_payload() {
        for kbps in VoiceSettings::BITRATE_CHOICES {
            let settings = VoiceSettings::new(kbps * 1000);
            let codec = settings.codec;
            let mut enc = Encoder::new(settings);
            let mut seed = 0x1234_5678;
            let (mut max, mut total, mut count) = (0, 0, 0);
            for _ in 0..100 {
                for p in encode(&mut enc, &noise(2, &mut seed), 2) {
                    max = max.max(p.len());
                    total += p.len();
                    count += 1;
                }
            }
            let ms = settings.frame_ms();
            println!(
                "{:<10} {kbps:>3} kbps  {ms:>2} ms  {}ch  max {max:>4} B  avg {:>4} B",
                codec.label(),
                codec.channels(),
                total / count
            );
            assert!(max <= MAX_OPUS_PAYLOAD, "{codec:?} {kbps} kbps: {max} bytes");
            assert_eq!(count, 100 * (20 / ms) as usize);
        }
    }

    #[test]
    fn decodes_mixed_lengths() {
        let mut short = Encoder::new(VoiceSettings { codec: VoiceCodec::OpusMusic, bitrate: 510_000 });
        let mut long = Encoder::new(VoiceSettings { codec: VoiceCodec::OpusMusic, bitrate: 128_000 });
        let mut dec = Decoder::new();
        let ten = encode(&mut short, &stereo_sines(0), 2);
        let twenty = encode(&mut long, &stereo_sines(1), 2);
        assert_eq!(dec.decode(&ten[0]).len(), 480 * 2);
        assert_eq!(dec.conceal().len(), 480 * 2);
        assert_eq!(dec.decode(&twenty[0]).len(), 960 * 2);
        assert_eq!(dec.conceal().len(), 960 * 2);
        assert_eq!(dec.recover(&ten[1]).len(), 480 * 2);
    }

    #[test]
    fn reads_packet_headers() {
        assert_eq!(packet_samples(&[]), None);
        assert_eq!(packet_samples(&[31 << 3]), Some(960)); // CELT 20 ms, one frame.
        assert_eq!(packet_samples(&[30 << 3 | 4]), Some(480)); // CELT 10 ms, stereo.
        assert_eq!(packet_samples(&[1 << 3 | 1]), Some(1920)); // SILK 20 ms, two frames.
        assert_eq!(packet_samples(&[3 << 3 | 3, 2]), Some(5760)); // SILK 60 ms, two frames.
        assert_eq!(packet_samples(&[3 << 3 | 3, 3]), None); // 180 ms: too long.
        assert_eq!(packet_samples(&[16 << 3 | 3, 0]), None); // No frames.
        assert_eq!(packet_samples(&[16 << 3 | 3]), None); // Count byte missing.
        assert_eq!(packet_channels(&[31 << 3 | 4]), Some(2));
        assert_eq!(packet_channels(&[31 << 3]), Some(1));
    }

    #[test]
    fn bitrate_changes_packet_size() {
        let size = |bitrate| {
            let mut enc = Encoder::new(VoiceSettings { codec: VoiceCodec::OpusMusic, bitrate });
            (0..10).flat_map(|n| encode(&mut enc, &stereo_sines(n), 2)).map(|p| p.len()).sum::<usize>()
        };
        assert!(size(128_000) > size(16_000) * 3);
    }

    #[test]
    fn update_switches_codec_and_bitrate() {
        let mut enc = Encoder::new(VoiceSettings::default());
        enc.update(VoiceSettings { codec: VoiceCodec::OpusVoice, bitrate: 32_000 });
        assert_eq!(enc.settings().bitrate, 32_000);
        assert_eq!(enc.channels(), 1);
        enc.update(VoiceSettings { codec: VoiceCodec::OpusMusic, bitrate: 1_000_000 });
        assert_eq!(enc.settings(), VoiceSettings { codec: VoiceCodec::OpusMusic, bitrate: VoiceSettings::MAX_BITRATE });
        assert_eq!(enc.channels(), 2);
        assert_eq!(encode(&mut enc, &sine(440.0, 0.5, 0), 1).len(), 2);
    }

    #[test]
    fn concealment_and_garbage_never_panic() {
        let mut dec = Decoder::new();
        assert!(dec.conceal().iter().all(|s| s.is_finite()));
        assert!(dec.recover(&[0xff, 0x00, 0x12]).iter().all(|s| s.is_finite()));
        assert!(dec.decode(&[0xff; 7]).iter().all(|s| s.is_finite()));
        assert!(dec.decode(&[0xfb, 0xff, 0xff]).iter().all(|s| s.is_finite()));
        assert!(dec.decode(&[]).iter().all(|s| s.is_finite()));
    }
}
