//! Camera capture.
//!
//! - **Windows:** Media Foundation's source reader. It picks the camera format closest to what
//!   was asked for, and decodes MJPEG and converts YUV to BGRA for us, so every camera looks the
//!   same to the rest of the pipeline.
//! - **macOS and Linux:** not supported yet. [`list`] returns an error; watching other people's
//!   cameras works everywhere.
//!
//! A running camera fills the same [`FrameSlot`](crate::capture::FrameSlot) a screen capture
//! does, so the [`Sharer`](crate::Sharer) encodes both the same way.

use std::sync::Arc;

use crate::capture::{Capture, FrameSlot};

#[cfg(windows)]
mod windows;
#[cfg(windows)]
use self::windows as platform;

#[cfg(not(windows))]
mod unsupported;
#[cfg(not(windows))]
use self::unsupported as platform;

/// Identifies a camera across runs (on Windows, its device symbolic link).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CameraId(pub String);

/// A camera the user can turn on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CameraDevice {
    pub id: CameraId,
    /// What Windows calls it, e.g. `"Logitech BRIO"`.
    pub name: String,
}

/// Whether this platform can use cameras at all.
pub fn supported() -> bool {
    platform::supported()
}

/// The cameras plugged in right now.
pub fn list() -> Result<Vec<CameraDevice>, String> {
    platform::list()
}

/// Starts `camera`, choosing the format closest to `width` x `height` at `fps`. Frames arrive as
/// BGRA, tightly packed. Dropping the [`Capture`] turns the camera off.
pub fn start(camera: &CameraId, width: u32, height: u32, fps: u32) -> Result<Capture, String> {
    let slot = Arc::new(FrameSlot::default());
    let stop = platform::start(camera, (width, height), fps, slot.clone())?;
    Ok(Capture::new(slot, stop))
}

/// One format a camera offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Format {
    pub width: u32,
    pub height: u32,
    /// Frames per second, rounded (29.97 is 30).
    pub fps: u32,
    /// Lower is better: formats that need less work to turn into BGRA.
    pub cost: u8,
}

/// The format to ask a camera for: one that keeps up with `fps` if any does, then the smallest
/// that covers `want` (or the largest, if none does), then the cheapest to decode.
pub(crate) fn choose(formats: &[Format], want: (u32, u32), fps: u32) -> Option<usize> {
    let area = |f: &Format| u64::from(f.width) * u64::from(f.height);
    let covers = |f: &Format| f.width >= want.0 && f.height >= want.1;
    let fast = |f: &Format| f.fps >= fps.min(30);
    formats
        .iter()
        .enumerate()
        .max_by_key(|(_, f)| {
            let size = if covers(f) { u64::MAX - area(f) } else { area(f) };
            (fast(f), covers(f), size, std::cmp::Reverse(f.cost), f.fps.min(fps))
        })
        .map(|(i, _)| i)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(width: u32, height: u32, fps: u32, cost: u8) -> Format {
        Format { width, height, fps, cost }
    }

    #[test]
    fn picks_the_smallest_format_that_covers_the_request_at_full_speed() {
        let formats =
            [f(640, 480, 30, 1), f(1280, 720, 10, 1), f(1280, 720, 30, 2), f(1920, 1080, 30, 2), f(1920, 1080, 5, 1)];
        // 720p raw only manages 10 fps, so MJPEG 720p wins.
        assert_eq!(choose(&formats, (1280, 720), 30), Some(2));
        // Nothing covers 4K: the biggest that keeps up.
        assert_eq!(choose(&formats, (3840, 2160), 30), Some(3));
        assert_eq!(choose(&formats, (640, 360), 30), Some(0));
        // The cheaper format wins a tie.
        assert_eq!(choose(&[f(1280, 720, 30, 2), f(1280, 720, 30, 0)], (1280, 720), 30), Some(1));
        // A slow camera is still better than none.
        assert_eq!(choose(&[f(1280, 720, 15, 1)], (1280, 720), 30), Some(0));
        assert_eq!(choose(&[], (1280, 720), 30), None);
    }
}
