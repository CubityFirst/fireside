//! Cameras on platforms without an implementation yet (macOS, Linux).

use std::sync::Arc;

use super::{CameraDevice, CameraId};
use crate::capture::FrameSlot;

const UNSUPPORTED: &str = "cameras aren't supported on this platform yet";

pub fn supported() -> bool {
    false
}

pub fn list() -> Result<Vec<CameraDevice>, String> {
    Err(UNSUPPORTED.into())
}

pub fn start(_: &CameraId, _: (u32, u32), _: u32, _: Arc<FrameSlot>) -> Result<Box<dyn FnOnce() + Send>, String> {
    Err(UNSUPPORTED.into())
}
