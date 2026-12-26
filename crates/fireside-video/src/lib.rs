//! Fireside video (screen sharing and cameras): capture, scaling, H.264 and AV1 encode and decode. No UI
//! code and no networking: a [`Sharer`] hands encoded frames to a [`FrameSink`], and a [`Player`]
//! turns frames back into RGBA pictures for a [`PictureSink`].
//!
//! - **Capture** ([`capture`], [`camera`]): Windows.Graphics.Capture for screens and Media
//!   Foundation for cameras, on Windows. Other platforms can't send video yet, but can watch.
//! - **Codec** ([`codec`]): H.264, encoded by the graphics card on Windows where that works, and
//!   otherwise with OpenH264, built from source (C/C++ only, no cmake or system libraries). Tuned
//!   for screen content and low latency. AV1 besides, where the graphics cards at both ends can.
//! - **Pixels** ([`convert`]): area-averaging downscale and BGRA to I420 in integer arithmetic.

pub mod camera;
pub mod capture;
pub mod codec;
pub mod convert;
#[cfg(windows)]
mod media_foundation;
mod player;
mod preview;
mod share_preview;
mod sharer;
mod shrink;
pub mod synthetic;

pub use camera::{CameraDevice, CameraId};
pub use capture::{CaptureSource, SourceId, Thumbnail};
pub use codec::{HARDWARE_VIDEO, offers_av1, set_hardware_decoding, set_hardware_encoding};
use fireside_proto::video::{VideoLimits, fit_within};
pub use player::{Picture, PictureSink, Player};
pub use preview::{CameraPreview, Large, Mirrored, Preview};
pub use share_preview::SharePreview;
pub use sharer::{Av1Viewers, EncodedFrame, FrameSink, ShareConfig, ShareStats, Sharer, SharerEvent, camera_size};

/// Frame rates offered in the share picker.
pub const FRAME_RATES: [u32; 3] = [15, 30, 60];
/// Frame rates offered for cameras.
pub const CAMERA_FRAME_RATES: [u32; 2] = [15, 30];

/// Resolution presets in the share picker. Each is a 16:9 box the picture is scaled down to fit,
/// keeping its aspect ratio.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Resolution {
    /// Cameras only.
    P480,
    P720,
    #[default]
    P1080,
    P1440,
    /// As captured (still within the server's limits).
    Source,
}

impl Resolution {
    /// Offered for screen shares.
    pub const SCREEN: [Self; 4] = [Self::P720, Self::P1080, Self::P1440, Self::Source];
    /// Offered for cameras.
    pub const CAMERA: [Self; 3] = [Self::P480, Self::P720, Self::P1080];

    pub fn label(self) -> &'static str {
        match self {
            Self::P480 => "480p",
            Self::P720 => "720p",
            Self::P1080 => "1080p",
            Self::P1440 => "1440p",
            Self::Source => "Source",
        }
    }

    /// The box this preset fits into, if any.
    pub fn bounds(self) -> Option<(u32, u32)> {
        match self {
            Self::P480 => Some((854, 480)),
            Self::P720 => Some((1280, 720)),
            Self::P1080 => Some((1920, 1080)),
            Self::P1440 => Some((2560, 1440)),
            Self::Source => None,
        }
    }

    /// Whether the server allows this preset at full size.
    pub fn allowed(self, limits: &VideoLimits) -> bool {
        self.bounds().is_none_or(|(w, h)| w <= limits.max_width && h <= limits.max_height)
    }
}

/// The encoded size for a `width` x `height` source: fitted inside the preset and the server's
/// limits, keeping the aspect ratio, never upscaled, even-sized.
pub fn output_size(width: u32, height: u32, resolution: Resolution, limits: &VideoLimits) -> (u32, u32) {
    let (bw, bh) = resolution.bounds().unwrap_or((u32::MAX, u32::MAX));
    let (w, h) = fit_within(width, height, bw.min(limits.max_width), bh.min(limits.max_height));
    // The OpenH264 encoder tops out at 4K.
    fit_within(w, h, 3840, 2160)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_sizes_follow_preset_and_limits() {
        let limits = VideoLimits { max_width: 1920, max_height: 1080, max_fps: 60, max_bitrate: 8_000_000 };
        assert_eq!(output_size(2560, 1440, Resolution::P720, &limits), (1280, 720));
        assert_eq!(output_size(2560, 1440, Resolution::P1440, &limits), (1920, 1080));
        assert_eq!(output_size(2560, 1440, Resolution::Source, &limits), (1920, 1080));
        assert_eq!(output_size(1024, 768, Resolution::P1080, &limits), (1024, 768));
        assert_eq!(output_size(801, 601, Resolution::Source, &limits), (800, 600));
        assert!(!Resolution::P1440.allowed(&limits));
        assert!(Resolution::P1080.allowed(&limits));
        let big = VideoLimits { max_width: 8000, max_height: 8000, ..limits };
        assert_eq!(output_size(7680, 4320, Resolution::Source, &big), (3840, 2160));
    }
}
