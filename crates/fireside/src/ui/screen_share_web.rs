//! Sending video from the browser: not possible, since the server only takes frames from the app.
//! So there are no controls for it, and nothing here to draw.

use rune::El;

use crate::state::State;
use crate::theme::Palette;

pub fn sharing_row(_s: &State, _p: &Palette) -> Option<El> {
    None
}

pub fn picker(_s: &State, _window: (f32, f32), _p: &Palette) -> Option<El> {
    None
}

pub fn video_buttons(_s: &State, _p: &Palette) -> Option<El> {
    None
}

pub fn cameras_row(_s: &State, _p: &Palette) -> Option<El> {
    None
}

pub fn camera_picker(_s: &State, _p: &Palette) -> Option<El> {
    None
}
