//! Screen sharing in the browser: not yet. The server can't send a browser video or take its
//! frames, so the browser build keeps no share state and draws no share controls.

use fireside_proto::ServerMsg;

use crate::state::State;

impl State {
    pub(crate) fn apply_screen_message(&mut self, _server: u64, _msg: &ServerMsg) {}

    pub(crate) fn screen_disconnected(&mut self, _server: u64) {}
}
