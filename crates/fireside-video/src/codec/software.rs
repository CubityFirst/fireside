//! Encoding and decoding on the processor, with OpenH264. Low-latency settings: real-time mode, no B-frames
//! (OpenH264 never makes them), bitrate rate control, threaded slices, and keyframes on demand.

use openh264::encoder::{
    BitRate, Complexity, EncoderConfig, FrameRate, FrameType, IntraFramePeriod, QpRange, RateControlMode, UsageType,
};
use openh264::formats::{YUVSlices, YUVSource};
use openh264::{OpenH264API, Timestamp};
use openh264_sys2::{ENCODER_OPTION_BITRATE, ENCODER_OPTION_MAX_BITRATE, SBitrateInfo, SPATIAL_LAYER_0};

use super::{CAMERA_MIN_QP, Content, Encoded, Format};

/// Largest slice the encoder makes. Several slices per frame is what lets it use threads.
const SLICE_BYTES: u32 = 16_000;

/// How finely a camera may be encoded. The maximum is what OpenH264 uses when no range is set, as
/// for screens; it has to be given because setting only a minimum would raise it.
const CAMERA_QP: QpRange = QpRange::new(CAMERA_MIN_QP as u8, 42);

/// Encoder threads: a quarter of the cores, 1 to 4, leaving room for capture and the app.
fn encoder_threads() -> u16 {
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    (cores / 4).clamp(1, 4) as u16
}

pub struct Software {
    inner: openh264::encoder::Encoder,
    width: u32,
    height: u32,
    bitrate: u32,
}

impl Software {
    pub fn new(format: Format, bitrate: u32) -> Result<Self, String> {
        let Format { width, height, fps, content } = format;
        let qp = match content {
            Content::Screen => QpRange::default(),
            Content::Camera => CAMERA_QP,
        };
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

/// An H.264 decoder.
pub struct SoftwareDecoder {
    inner: openh264::decoder::Decoder,
}

impl SoftwareDecoder {
    pub fn new() -> Result<Self, String> {
        let inner = openh264::decoder::Decoder::new().map_err(|e| format!("couldn't start the H.264 decoder: {e}"))?;
        Ok(Self { inner })
    }

    /// Decodes one access unit. With `rgba`, also converts the picture into it (resized to
    /// `w * h * 4`), and with `luma`, copies just its brightness there. Returns the picture size,
    /// or `None` if there's no picture yet.
    pub fn decode(
        &mut self,
        data: &[u8],
        rgba: Option<&mut Vec<u8>>,
        luma: Option<&mut Vec<u8>>,
    ) -> Result<Option<(u32, u32)>, String> {
        let Some(picture) = self.inner.decode(data).map_err(|e| format!("H.264 decode failed: {e}"))? else {
            return Ok(None);
        };
        let (w, h) = picture.dimensions();
        if let Some(rgba) = rgba {
            rgba.resize(w * h * 4, 0);
            picture.write_rgba8(rgba);
        }
        if let Some(luma) = luma {
            luma.clear();
            for row in picture.y().chunks(picture.strides().0).take(h) {
                luma.extend_from_slice(&row[..w]);
            }
        }
        Ok(Some((w as u32, h as u32)))
    }
}
