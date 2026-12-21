//! Screen and window capture.
//!
//! - **Windows:** Windows.Graphics.Capture (through the `windows-capture` crate): the API OBS and
//!   Discord use. Captures a monitor or a single window, including hardware-accelerated content,
//!   and only delivers frames when something changed. Thumbnails for the picker come from GDI,
//!   so opening the picker doesn't start a capture session (and its yellow border) on every
//!   window.
//! - **macOS and Linux:** not supported yet. [`list_sources`] returns an error; everything else
//!   (watching other people's shares) works.
//!
//! A running capture puts frames in a [`FrameSlot`] that only keeps the newest one: if the
//! encoder is slower than the screen, old frames are dropped, never queued.

use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use fireside_proto::video::ShareSource;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
use self::windows as platform;

#[cfg(not(windows))]
mod unsupported;
#[cfg(not(windows))]
use self::unsupported as platform;

/// Identifies something to capture. Handles are only valid while that monitor or window exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SourceId {
    Monitor(usize),
    Window(usize),
}

/// A monitor or window the user can pick.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureSource {
    pub id: SourceId,
    pub name: String,
    /// For windows, the program it belongs to (e.g. `"firefox.exe"`).
    pub detail: String,
    pub width: u32,
    pub height: u32,
}

impl CaptureSource {
    pub fn kind(&self) -> ShareSource {
        match self.id {
            SourceId::Monitor(_) => ShareSource::Screen,
            SourceId::Window(_) => ShareSource::Window,
        }
    }
}

/// A small RGBA preview of a source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Thumbnail {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// One captured frame, BGRA.
#[derive(Debug, Clone)]
pub struct CapturedFrame {
    pub width: u32,
    pub height: u32,
    /// Bytes per row.
    pub stride: usize,
    pub bgra: Vec<u8>,
    /// Wall clock at capture, microseconds since the Unix epoch.
    pub captured_us: u64,
}

/// Whether this platform can capture at all.
pub fn supported() -> bool {
    platform::supported()
}

/// Monitors first, then windows, front to back.
pub fn list_sources() -> Result<Vec<CaptureSource>, String> {
    platform::list_sources()
}

/// A preview of `source` fitting in `max_w` x `max_h`. `None` if it can't be captured now
/// (minimised windows, say).
pub fn thumbnail(source: &CaptureSource, max_w: u32, max_h: u32) -> Option<Thumbnail> {
    platform::thumbnail(source, max_w, max_h)
}

/// Starts capturing `source` at up to `max_fps`.
pub fn start(source: SourceId, max_fps: u32) -> Result<Capture, String> {
    let slot = Arc::new(FrameSlot::default());
    let stop = platform::start(source, max_fps, slot.clone())?;
    Ok(Capture::new(slot, stop))
}

/// A running capture. Dropping it stops capturing.
pub struct Capture {
    slot: Arc<FrameSlot>,
    stop: Option<Box<dyn FnOnce() + Send>>,
}

impl Capture {
    /// A capture filling `slot`, ended by calling `stop`.
    pub(crate) fn new(slot: Arc<FrameSlot>, stop: Box<dyn FnOnce() + Send>) -> Self {
        Self { slot, stop: Some(stop) }
    }

    pub fn slot(&self) -> &Arc<FrameSlot> {
        &self.slot
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            stop();
        }
    }
}

/// What [`FrameSlot::wait`] found.
pub enum Next {
    Frame(CapturedFrame),
    /// Nothing new within the timeout (the screen didn't change).
    Idle,
    /// The capture ended: the window closed, or the monitor went away.
    Closed,
}

#[derive(Default)]
struct SlotState {
    frame: Option<CapturedFrame>,
    /// A used buffer handed back for the next frame, to avoid reallocating 10+ MB per frame.
    spare: Option<Vec<u8>>,
    closed: bool,
}

/// The newest captured frame, shared between the capture thread and the encoder.
#[derive(Default)]
pub struct FrameSlot {
    state: Mutex<SlotState>,
    ready: Condvar,
}

impl FrameSlot {
    /// Replaces whatever frame is waiting.
    pub fn put(&self, frame: CapturedFrame) {
        let mut state = self.state.lock().unwrap();
        if let Some(old) = state.frame.replace(frame) {
            state.spare = Some(old.bgra);
        }
        self.ready.notify_one();
    }

    /// A buffer to fill for the next frame (possibly a recycled one).
    pub fn buffer(&self) -> Vec<u8> {
        self.state.lock().unwrap().spare.take().unwrap_or_default()
    }

    /// Hands a frame's buffer back once it's been used.
    pub fn recycle(&self, buffer: Vec<u8>) {
        self.state.lock().unwrap().spare = Some(buffer);
    }

    pub fn close(&self) {
        self.state.lock().unwrap().closed = true;
        self.ready.notify_all();
    }

    /// Waits up to `timeout` for a new frame.
    pub fn wait(&self, timeout: Duration) -> Next {
        let state = self.state.lock().unwrap();
        let (mut state, _) = self.ready.wait_timeout_while(state, timeout, |s| s.frame.is_none() && !s.closed).unwrap();
        match state.frame.take() {
            Some(frame) => Next::Frame(frame),
            None if state.closed => Next::Closed,
            None => Next::Idle,
        }
    }
}

/// Microseconds since the Unix epoch.
pub fn now_us() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_micros() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(n: u8) -> CapturedFrame {
        CapturedFrame { width: 1, height: 1, stride: 4, bgra: vec![n; 4], captured_us: n as u64 }
    }

    #[test]
    fn slot_keeps_only_the_newest_frame() {
        let slot = FrameSlot::default();
        slot.put(frame(1));
        slot.put(frame(2));
        match slot.wait(Duration::ZERO) {
            Next::Frame(f) => assert_eq!(f.captured_us, 2),
            _ => panic!("expected a frame"),
        }
        // The dropped frame's buffer is reused.
        assert_eq!(slot.buffer(), vec![1; 4]);
        assert!(matches!(slot.wait(Duration::from_millis(5)), Next::Idle));
        slot.close();
        assert!(matches!(slot.wait(Duration::from_secs(5)), Next::Closed));
    }
}
