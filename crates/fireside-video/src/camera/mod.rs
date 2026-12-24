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
#[cfg(any(windows, test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Format {
    pub width: u32,
    pub height: u32,
    /// Frames per second, rounded (29.97 is 30).
    pub fps: u32,
    /// Lower is better: formats that need less work to turn into BGRA.
    pub cost: u8,
}

/// The format to ask a camera for: one that keeps up with `fps` if any does, then one that covers
/// `want`, then one the same shape as `want`, then the smallest (or the largest, if none covers
/// `want`), then the cheapest to decode.
///
/// The shape matters because a camera's other shapes are often its picture squeezed to fit: a
/// capture card like the Elgato Cam Link offers 640x480 alongside 640x360, and 640x480 is the
/// whole 16:9 picture squashed into 4:3.
#[cfg(any(windows, test))]
pub(crate) fn choose(formats: &[Format], want: (u32, u32), fps: u32) -> Option<usize> {
    let area = |f: &Format| u64::from(f.width) * u64::from(f.height);
    let covers = |f: &Format| f.width >= want.0 && f.height >= want.1;
    let fast = |f: &Format| f.fps >= fps.min(30);
    // Within 2%, so 1366x768 counts as 16:9.
    let same_shape = |f: &Format| {
        let (a, b) = (u64::from(f.width) * u64::from(want.1), u64::from(f.height) * u64::from(want.0));
        a.abs_diff(b) * 50 <= a.max(b)
    };
    formats
        .iter()
        .enumerate()
        .max_by_key(|(_, f)| {
            let size = if covers(f) { u64::MAX - area(f) } else { area(f) };
            (fast(f), covers(f), same_shape(f), size, std::cmp::Reverse(f.cost), f.fps.min(fps))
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
        assert_eq!(choose(&formats, (640, 480), 30), Some(0));
        // The cheaper format wins a tie.
        assert_eq!(choose(&[f(1280, 720, 30, 2), f(1280, 720, 30, 0)], (1280, 720), 30), Some(1));
        // A slow camera is still better than none.
        assert_eq!(choose(&[f(1280, 720, 15, 1)], (1280, 720), 30), Some(0));
        assert_eq!(choose(&[], (1280, 720), 30), None);
    }

    #[test]
    fn prefers_the_shape_asked_for() {
        // What an Elgato Cam Link 4K offers (in part): 640x480 is its 16:9 input squashed.
        let formats = [f(640, 480, 30, 0), f(640, 360, 30, 0), f(1280, 720, 30, 0), f(1920, 1080, 30, 2)];
        assert_eq!(choose(&formats, (640, 360), 30), Some(1));
        // No 640x360: a bigger 16:9 beats the smaller 4:3.
        assert_eq!(choose(&[formats[0], formats[2], formats[3]], (640, 360), 30), Some(1));
        // A 4:3-only camera still gets the smallest 4:3 that covers.
        assert_eq!(choose(&[f(1280, 960, 30, 0), f(640, 480, 30, 0)], (640, 360), 30), Some(1));
        // Covering the request still beats the shape: 1280x960 over an upscaled 640x360.
        assert_eq!(choose(&[f(640, 360, 30, 0), f(1280, 960, 30, 0)], (1280, 720), 30), Some(1));
        // Near enough counts, even when it's bigger.
        assert_eq!(choose(&[f(1280, 800, 30, 0), f(1366, 768, 30, 0)], (1280, 720), 30), Some(1));
    }
}
