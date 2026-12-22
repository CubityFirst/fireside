//! The call view in the browser: not yet (see `crate::video`), so nothing to draw.

use fireside_proto::SessionId;
use rune::El;

use crate::state::{Server, State};
use crate::theme::Palette;

pub fn view(_s: &State, _server: &Server, _window: (f32, f32), _beside: Option<(El, f32)>, _p: &Palette) -> Option<El> {
    None
}

pub fn video_buttons(_s: &State, _p: &Palette) -> Option<El> {
    None
}

pub fn cameras_row(_s: &State, _p: &Palette) -> Option<El> {
    None
}

pub fn voice_user(_s: &State, _server: &Server, _session: SessionId, r: El, _p: &Palette) -> El {
    r
}

pub fn theater(_s: &State, _trailing: f32, _p: &Palette) -> Option<El> {
    None
}

pub fn camera_picker(_s: &State, _p: &Palette) -> Option<El> {
    None
}
