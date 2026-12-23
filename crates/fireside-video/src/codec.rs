//! H.264 through OpenH264 (Cisco's BSD-licensed codec, compiled from source by the `openh264`
//! crate with just a C/C++ compiler, so every platform builds it without cmake or system
//! libraries). Low-latency settings: real-time mode, no B-frames (OpenH264 never makes them),
//! bitrate rate control, threaded slices, and keyframes on demand.

use openh264::encoder::{
    BitRate, Complexity, EncoderConfig, FrameRate, FrameType, IntraFramePeriod, QpRange, RateControlMode, UsageType,
};
use openh264::formats::{YUVSlices, YUVSource};
use openh264::{OpenH264API, Timestamp};
use openh264_sys2::{ENCODER_OPTION_BITRATE, ENCODER_OPTION_MAX_BITRATE, SBitrateInfo, SPATIAL_LAYER_0};

/// Largest slice the encoder makes. Several slices per frame is what lets it use threads.
const SLICE_BYTES: u32 = 16_000;

/// How finely a camera may be encoded (lower is finer). Below the minimum, the bits mostly go on
/// sensor noise. The maximum is what OpenH264 uses when no range is set, as for screens; it has to
/// be given because setting only a minimum would raise it.
const CAMERA_QP: QpRange = QpRange::new(24, 42);

/// Encoder threads: a quarter of the cores, 1 to 4, leaving room for capture and the app.
fn encoder_threads() -> u16 {
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    (cores / 4).clamp(1, 4) as u16
}

/// One encoded access unit (Annex B NAL units).
#[derive(Debug, Clone)]
pub struct Encoded {
    pub data: Vec<u8>,
    pub keyframe: bool,
}

/// An H.264 encoder for one size and frame rate. Make a new one to change either.
pub struct Encoder {
    inner: openh264::encoder::Encoder,
    width: u32,
    height: u32,
    bitrate: u32,
}

impl Encoder {
    /// An encoder for a screen or window, which may spend the whole bitrate on sharp text.
    pub fn new(width: u32, height: u32, fps: u32, bitrate: u32) -> Result<Self, String> {
        Self::with_qp(width, height, fps, bitrate, QpRange::default())
    }

    /// An encoder for a camera, which stays under the bitrate once the picture is good enough.
    pub fn camera(width: u32, height: u32, fps: u32, bitrate: u32) -> Result<Self, String> {
        Self::with_qp(width, height, fps, bitrate, CAMERA_QP)
    }

    fn with_qp(width: u32, height: u32, fps: u32, bitrate: u32, qp: QpRange) -> Result<Self, String> {
        let config = EncoderConfig::new()
            // Screen-content mode compresses text better but encodes 3-6x slower without
            // OpenH264's assembly, too slow for 1080p at 30+ fps. Camera mode keeps up.
            .usage_type(UsageType::CameraVideoRealTime)
            .rate_control_mode(RateControlMode::Bitrate)
            .bitrate(BitRate::from_bps(bitrate))
            .qp(qp)
            .max_frame_rate(FrameRate::from_hz(fps as f32))
            .complexity(Complexity::Low)
            // A safety-net keyframe every 10 seconds; viewers that lose data ask for one sooner.
            .intra_frame_period(IntraFramePeriod::from_num_frames(fps.max(1) * 10))
            // Skipping frames to stay within the bitrate is fine for screens.
            .skip_frames(true)
            .scene_change_detect(true)
            // Size-limited slices let OpenH264 encode on several threads: about 3x faster.
            .num_threads(encoder_threads())
            .max_slice_len(SLICE_BYTES);

        let inner = openh264::encoder::Encoder::with_api_config(OpenH264API::from_source(), config)
            .map_err(|e| format!("couldn't start the H.264 encoder: {e}"))?;
        Ok(Self { inner, width, height, bitrate })
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Bits per second it aims for.
    pub fn bitrate(&self) -> u32 {
        self.bitrate
    }

    /// Changes the bitrate from the next frame on, without a keyframe. An encoder that hasn't
    /// encoded anything yet refuses.
    pub fn set_bitrate(&mut self, bitrate: u32) -> Result<(), String> {
        let bps = i32::try_from(bitrate.max(1)).map_err(|_| format!("{bitrate} bits per second is too many"))?;
        // The most it may send, kept equal to its aim as `new` has it. It must never be the lower
        // of the two, so which goes first depends on the direction.
        let mut order = [ENCODER_OPTION_MAX_BITRATE, ENCODER_OPTION_BITRATE];
        if bitrate < self.bitrate {
            order.reverse();
        }
        for option in order {
            let mut info = SBitrateInfo { iLayer: SPATIAL_LAYER_0, iBitrate: bps };
            // SAFETY: both options read one `SBitrateInfo` through the pointer and keep no copy of
            // it, and `&mut self` means no other call into the encoder is running. OpenH264 checks
            // that it's initialised and that the values are valid, and returns an error if not.
            // `inner` remembers its first bitrate only to set up again for another picture size,
            // which `encode` never gives it.
            let failed = unsafe { self.inner.raw_api().set_option(option, (&raw mut info).cast()) };
            if failed != 0 {
                return Err(format!("the H.264 encoder refused {bitrate} bits per second (error {failed})"));
            }
        }
        self.bitrate = bitrate;
        Ok(())
    }

    /// Encodes one I420 frame (`width * height * 3 / 2` bytes). `None` when the encoder skipped
    /// it to stay within the bitrate.
    pub fn encode(&mut self, i420: &[u8], keyframe: bool, at_ms: u64) -> Result<Option<Encoded>, String> {
        let (w, h) = (self.width as usize, self.height as usize);
        if i420.len() != w * h * 3 / 2 {
            return Err(format!("frame is {} bytes, expected {}", i420.len(), w * h * 3 / 2));
        }
        let (y, uv) = i420.split_at(w * h);
        let (u, v) = uv.split_at(w * h / 4);
        let source = YUVSlices::new((y, u, v), (w, h), (w, w / 2, w / 2));
        if keyframe {
            self.inner.force_intra_frame();
        }
        let stream = self
            .inner
            .encode_at(&source, Timestamp::from_millis(at_ms))
            .map_err(|e| format!("H.264 encode failed: {e}"))?;
        let frame_type = stream.frame_type();
        if matches!(frame_type, FrameType::Skip | FrameType::Invalid) {
            return Ok(None);
        }
        let data = stream.to_vec();
        if data.is_empty() {
            return Ok(None);
        }
        Ok(Some(Encoded { data, keyframe: matches!(frame_type, FrameType::IDR | FrameType::I) }))
    }
}

/// An H.264 decoder producing RGBA.
pub struct Decoder {
    inner: openh264::decoder::Decoder,
}

impl Decoder {
    pub fn new() -> Result<Self, String> {
        let inner = openh264::decoder::Decoder::new().map_err(|e| format!("couldn't start the H.264 decoder: {e}"))?;
        Ok(Self { inner })
    }

    /// Decodes one access unit. With `rgba`, also converts the picture into it (resized to
    /// `w * h * 4`); skip that for frames nobody will see. Returns the picture size, or `None`
    /// if the decoder has no picture yet.
    pub fn decode(&mut self, data: &[u8], rgba: Option<&mut Vec<u8>>) -> Result<Option<(u32, u32)>, String> {
        let Some(picture) = self.inner.decode(data).map_err(|e| format!("H.264 decode failed: {e}"))? else {
            return Ok(None);
        };
        let (w, h) = picture.dimensions();
        if let Some(rgba) = rgba {
            rgba.resize(w * h * 4, 0);
            picture.write_rgba8(rgba);
        }
        Ok(Some((w as u32, h as u32)))
    }
}

/// A sensible bitrate for screen content at this size and frame rate, capped at `max`.
pub fn bitrate_for(width: u32, height: u32, fps: u32, max: u32) -> u32 {
    // About 0.07 bits per pixel per frame: crisp text at 30 fps, a little soft in fast motion.
    let ideal = (width as f64 * height as f64 * fps.max(1) as f64 * 0.07) as u32;
    // Stay a little under the server's cap so its bucket never has to drop frames.
    ideal.clamp(300_000, 50_000_000).min(max / 10 * 9).max(100_000)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::convert;
    use crate::synthetic::TestPattern;

    #[test]
    fn encodes_and_decodes_a_moving_pattern() {
        let (w, h) = (320u32, 192u32);
        let mut pattern = TestPattern::new(w, h);
        let mut enc = Encoder::new(w, h, 30, 1_000_000).unwrap();
        let mut dec = Decoder::new().unwrap();
        let mut i420 = Vec::new();
        let mut rgba = Vec::new();
        let mut keyframes = 0;
        for i in 0..20u64 {
            let frame = pattern.render(i * 33);
            convert::bgra_to_i420(&frame, w, h, w as usize * 4, &mut i420);
            let Some(out) = enc.encode(&i420, i == 10, i * 33).unwrap() else { continue };
            keyframes += out.keyframe as u32;
            if i == 0 || i == 10 {
                assert!(out.keyframe, "frame {i} should be a keyframe");
            }
            let size = dec.decode(&out.data, Some(&mut rgba)).unwrap();
            assert_eq!(size, Some((w, h)));
        }
        assert!(keyframes >= 2);
        // The decoded picture looks like the source (lossy, so roughly).
        let mut src = pattern.render(19 * 33);
        convert::bgra_to_rgba(&mut src);
        let err: u64 = src.iter().zip(&rgba).map(|(a, b)| (*a as i64 - *b as i64).unsigned_abs()).sum();
        let mean = err as f64 / src.len() as f64;
        assert!(mean < 12.0, "mean error {mean}");
    }

    #[test]
    fn the_bitrate_changes_while_running_without_a_keyframe() {
        let (w, h, fps) = (640u32, 360u32, 30u32);
        let mut enc = Encoder::new(w, h, fps, 2_000_000).unwrap();
        assert!(enc.set_bitrate(1_000_000).is_err(), "nothing to change before the first frame");
        assert_eq!(enc.bitrate(), 2_000_000);
        let mut dec = Decoder::new().unwrap();
        // Coarse noise that changes every frame, so the encoder always wants more than it has.
        let mut seed = 1u32;
        let (mut frame, mut encoded) = (0u64, 0u32);
        let mut second = |enc: &mut Encoder| {
            let mut bytes = 0;
            for _ in 0..fps {
                let mut i420 = vec![128u8; (w * h * 3 / 2) as usize];
                for y in 0..h as usize {
                    for x in (0..w as usize).step_by(8) {
                        if y % 8 == 0 {
                            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                            i420[y * w as usize + x..][..8].fill(96 + (seed >> 26) as u8);
                        } else {
                            let at = y * w as usize + x;
                            i420.copy_within(at - w as usize..at - w as usize + 8, at);
                        }
                    }
                }
                if let Some(out) = enc.encode(&i420, false, frame * 1000 / u64::from(fps)).unwrap() {
                    // Only the first and the safety net's.
                    assert_eq!(out.keyframe, encoded.is_multiple_of(fps * 10), "frame {frame}, {encoded} encoded");
                    encoded += 1;
                    assert_eq!(dec.decode(&out.data, None).unwrap(), Some((w, h)));
                    bytes += out.data.len() as u32;
                }
                frame += 1;
            }
            bytes * 8
        };
        // Down, down to a crawl, and back up to more than it started with.
        for bitrate in [2_000_000, 1_000_000, 300_000, 3_000_000] {
            if bitrate != enc.bitrate() {
                enc.set_bitrate(bitrate).unwrap();
            }
            assert_eq!(enc.bitrate(), bitrate);
            second(&mut enc);
            // Few frames fit in a second at the lowest one, so it's only right on average.
            let sent = (0..3).map(|_| second(&mut enc)).sum::<u32>() / 3;
            assert!((bitrate / 2..bitrate / 4 * 5).contains(&sent), "sent {sent} aiming for {bitrate}");
        }
    }

    #[test]
    fn viewers_can_join_after_the_bitrate_went_up() {
        // Started small, then far past what its H.264 level was picked for.
        let (w, h) = (320u32, 192u32);
        let mut pattern = TestPattern::new(w, h);
        let mut enc = Encoder::new(w, h, 30, 100_000).unwrap();
        let mut early = Decoder::new().unwrap();
        let mut late = Decoder::new().unwrap();
        let mut i420 = Vec::new();
        for i in 0..12u64 {
            convert::bgra_to_i420(&pattern.render(i * 33), w, h, w as usize * 4, &mut i420);
            if i == 4 {
                enc.set_bitrate(20_000_000).unwrap();
            }
            let Some(out) = enc.encode(&i420, i == 8, i * 33).unwrap() else { continue };
            assert_eq!(early.decode(&out.data, None).unwrap(), Some((w, h)), "frame {i}");
            if i >= 8 {
                assert_eq!(late.decode(&out.data, None).unwrap(), Some((w, h)), "frame {i}, joined late");
            }
        }
    }

    #[test]
    fn a_new_decoder_starts_at_a_keyframe() {
        let (w, h) = (160u32, 96u32);
        let mut pattern = TestPattern::new(w, h);
        let mut enc = Encoder::new(w, h, 30, 500_000).unwrap();
        let mut i420 = Vec::new();
        let mut frames = Vec::new();
        for i in 0..6u64 {
            convert::bgra_to_i420(&pattern.render(i * 33), w, h, w as usize * 4, &mut i420);
            if let Some(out) = enc.encode(&i420, i == 4, i * 33).unwrap() {
                frames.push(out);
            }
        }
        // Joining late: start from the forced keyframe and everything decodes.
        let start = frames.iter().rposition(|f| f.keyframe).unwrap();
        assert!(start > 0);
        let mut dec = Decoder::new().unwrap();
        for f in &frames[start..] {
            assert_eq!(dec.decode(&f.data, None).unwrap(), Some((w, h)));
        }
    }

    /// Bytes `enc` makes of a still picture with sensor noise, given far more bitrate than it needs.
    fn noise_bytes(mut enc: Encoder) -> usize {
        let (w, h) = enc.size();
        let mut rng = 1u32;
        let mut i420 = vec![128u8; (w * h * 3 / 2) as usize];
        let mut bytes = 0;
        for i in 0..30u64 {
            for (at, y) in i420[..(w * h) as usize].iter_mut().enumerate() {
                rng = rng.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                *y = (60 + at as u32 % w / 4 + (rng >> 24) % 9) as u8;
            }
            bytes += enc.encode(&i420, false, i * 33).unwrap().map_or(0, |out| out.data.len());
        }
        bytes
    }

    #[test]
    fn cameras_dont_spend_the_bitrate_on_noise() {
        let screen = noise_bytes(Encoder::new(320, 192, 30, 4_000_000).unwrap());
        let camera = noise_bytes(Encoder::camera(320, 192, 30, 4_000_000).unwrap());
        assert!(camera * 2 < screen, "camera {camera} bytes, screen {screen}");
    }

    #[test]
    fn bitrate_scales_with_size_and_respects_the_cap() {
        assert!(bitrate_for(1920, 1080, 60, 50_000_000) > bitrate_for(1280, 720, 30, 50_000_000));
        assert_eq!(bitrate_for(3840, 2160, 60, 8_000_000), 7_200_000);
        assert!(bitrate_for(16, 16, 1, 8_000_000) >= 100_000);
    }
}
