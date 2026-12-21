//! Screen sharing in the browser: not yet (see `crate::screen_share`), so nothing to draw.

use fireside_proto::SessionId;
use rune::El;

use crate::state::{Server, State};
use crate::theme::Palette;

pub fn sharing_row(_s: &State, _p: &Palette) -> Option<El> {
    None
}

pub fn voice_user(_s: &State, _server: &Server, _session: SessionId, r: El, _p: &Palette) -> El {
    r
}

pub fn picker(_s: &State, _window: (f32, f32), _p: &Palette) -> Option<El> {
    None
}
