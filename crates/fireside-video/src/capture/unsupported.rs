//! Capture on platforms without an implementation yet (macOS, Linux).

use std::sync::Arc;

use super::{CaptureSource, FrameSlot, SourceId, Thumbnail};

const UNSUPPORTED: &str = "screen sharing isn't supported on this platform yet";

pub fn supported() -> bool {
    false
}

pub fn list_sources() -> Result<Vec<CaptureSource>, String> {
    Err(UNSUPPORTED.into())
}

pub fn thumbnail(_: &CaptureSource, _: u32, _: u32) -> Option<Thumbnail> {
    None
}

pub fn start(_: SourceId, _: u32, _: Arc<FrameSlot>) -> Result<Box<dyn FnOnce() + Send>, String> {
    Err(UNSUPPORTED.into())
}
