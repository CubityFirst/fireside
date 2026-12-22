//! Video in the browser: not yet. The server can't send a browser video or take its frames, so
//! the browser build keeps no video state, has no call view and draws no video controls.

use fireside_proto::ServerMsg;

use crate::state::State;

impl State {
    pub fn call_visible(&self) -> bool {
        false
    }

    pub fn chat_visible(&self) -> bool {
        true
    }

    pub fn close_call(&mut self) {}

    pub fn sync_feeds(&mut self) {}

    pub(crate) fn apply_video_message(&mut self, _server: u64, _msg: &ServerMsg) {}

    pub(crate) fn video_disconnected(&mut self, _server: u64) {}

    pub(crate) fn share_disconnected(&mut self, _server: u64) {}

    pub(crate) fn end_share_on(&mut self, _server: u64) -> bool {
        false
    }
}
