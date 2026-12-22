//! Video state shared by screen shares and cameras: everyone's streams, the ones this client
//! receives ("feeds"), the call view, and the stream in focus. No drawing here; `ui::call` and
//! `ui::screen_share` draw it.
//!
//! What to receive follows from what's on screen, so it's worked out again after every change
//! ([`State::sync_feeds`]) rather than tracked by hand:
//!
//! - **Cameras** in your voice channel, while the call view is showing.
//! - **The stream in focus**, a screen share or a camera you clicked, wherever it's shown (the
//!   call view, full screen or its own window). Focusing a stream in another channel joins that
//!   channel first; the server only sends video to people in the channel.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use fireside_core::Event;
use fireside_core::video::{Picture, Resolution, SharingStatus, VideoOutput, WatchStats};
use fireside_proto::video::{Limits, ShareSource, StreamId, VideoStream};
use fireside_proto::{ServerMsg, SessionId};
use rune::Pixels;

use crate::camera::{CameraPicker, MyCamera};
use crate::screen_share::{MyShare, Picker};
use crate::state::{Page, State};

/// Window key of the pop-out stream window.
pub const POPOUT_KEY: &str = "screen-share";

/// A stream on a server: (server bookmark id, sender, stream id).
pub type FeedKey = (u64, SessionId, StreamId);

pub struct VideoState {
    /// Live streams (screen shares and cameras) per server (bookmark id).
    pub streams: HashMap<u64, Vec<VideoStream>>,
    /// What each server allows, from its `VideoLimits`.
    pub limits: HashMap<u64, Limits>,
    /// Streams being received, and their pictures.
    pub feeds: HashMap<FeedKey, Feed>,
    /// The stream shown large.
    pub focus: Option<Focus>,
    /// The server whose call view replaces its chat (the one you're in voice on).
    pub call_open: Option<u64>,
    /// The focused stream fills the main window, which is full screen.
    pub theater: bool,
    /// Whether the chat was in sight after the last update.
    chat_shown: bool,

    /// The "share your screen" dialog.
    pub picker: Option<Picker>,
    /// Your screen share.
    pub sharing: Option<MyShare>,
    /// Screen share picker choices, kept for the next share.
    pub fps: u32,
    pub resolution: Resolution,

    /// The camera dialog.
    pub camera_picker: Option<CameraPicker>,
    /// Your cameras that are on.
    pub cameras: Vec<MyCamera>,
    /// Camera choices, for every camera.
    pub camera_fps: u32,
    pub camera_resolution: Resolution,
}

impl Default for VideoState {
    fn default() -> Self {
        Self {
            streams: HashMap::new(),
            limits: HashMap::new(),
            feeds: HashMap::new(),
            focus: None,
            call_open: None,
            theater: false,
            chat_shown: false,
            picker: None,
            sharing: None,
            fps: 30,
            resolution: Resolution::default(),
            camera_picker: None,
            cameras: Vec::new(),
            camera_fps: 30,
            camera_resolution: Resolution::P720,
        }
    }
}

/// A stream this client receives.
pub struct Feed {
    /// Decoded pictures land here from the decoder thread.
    pub pixels: Pixels,
    pub stats: Option<WatchStats>,
}

/// The stream shown large.
pub struct Focus {
    pub key: FeedKey,
    /// Showing in its own window instead of the main area.
    pub popped_out: bool,
    /// Focusing it opened the call view, so unfocusing closes it again (back to the chat).
    pub opened_call: bool,
    /// You've been in the stream's channel since focusing it. Leaving afterwards unfocuses it;
    /// before that you're still on your way in.
    pub arrived: bool,
}

impl VideoState {
    pub fn stream(&self, server: u64, session: SessionId, stream: StreamId) -> Option<&VideoStream> {
        self.streams.get(&server)?.iter().find(|st| st.session == session && st.stream == stream)
    }

    /// `session`'s streams on `server`.
    pub fn streams_of(&self, server: u64, session: SessionId) -> impl Iterator<Item = &VideoStream> {
        self.streams.get(&server).into_iter().flatten().filter(move |st| st.session == session)
    }

    /// `session`'s screen or window share on `server`, if any.
    pub fn share_of(&self, server: u64, session: SessionId) -> Option<&VideoStream> {
        self.streams_of(server, session).find(|st| !st.source.is_camera())
    }

    pub fn limits_for(&self, server: u64) -> Limits {
        self.limits.get(&server).copied().unwrap_or_default()
    }

    pub fn is_focused(&self, key: FeedKey) -> bool {
        self.focus.as_ref().is_some_and(|f| f.key == key)
    }

    /// The focused stream, if it belongs in `server`'s main area.
    pub fn focus_on(&self, server: u64) -> Option<&Focus> {
        self.focus.as_ref().filter(|f| f.key.0 == server && !f.popped_out)
    }
}

/// "screen", "window" or "camera".
pub fn noun(source: ShareSource) -> &'static str {
    match source {
        ShareSource::Screen => "screen",
        ShareSource::Window => "window",
        ShareSource::Camera => "camera",
    }
}

impl State {
    /// Whether the call view is in the main window right now.
    pub fn call_visible(&self) -> bool {
        let Some(server) = self.current() else { return false };
        self.page == Page::Server
            && server.my_voice_channel().is_some()
            && (self.video.call_open == Some(server.bookmark.id) || self.video.focus_on(server.bookmark.id).is_some())
    }

    /// Whether the chat is in the main window right now: in the call's place, or beside it.
    pub fn chat_visible(&self) -> bool {
        !self.call_visible()
            || self.call_chat_open() && !self.video.theater && !self.search_open() && !self.mentions_open()
    }

    /// Opens the call view for the voice channel you're in.
    pub fn open_call(&mut self) {
        let Some(index) = self.servers.iter().position(|s| s.my_voice_channel().is_some()) else { return };
        self.select(index);
        self.video.call_open = Some(self.servers[index].bookmark.id);
    }

    /// Back to the chat.
    pub fn close_call(&mut self) {
        self.video.call_open = None;
        if self.video.focus.as_ref().is_some_and(|f| !f.popped_out) {
            self.unfocus();
        }
        self.mark_read();
    }

    /// Shows `session`'s `stream` on the selected server large, joining its voice channel first
    /// if you're not there: only people in the channel can watch.
    pub fn focus_stream(&mut self, session: SessionId, stream: StreamId) {
        let Some(server) = self.current() else { return };
        let id = server.bookmark.id;
        let Some(channel) = self.video.stream(id, session, stream).map(|st| st.channel) else { return };
        let mine = server.user(session).is_some_and(|u| server.is_me(u));
        // Another device's streams: joining to watch would end its call (and its streams).
        if mine && server.session != Some(session) {
            return;
        }
        if server.my_voice_channel() != Some(channel) {
            let allowed = server.can_in(channel, fireside_proto::Permissions::CONNECT_VOICE);
            self.toggle_voice(channel);
            // Refused (toggle_voice said why): the call would wait for a stream that never comes.
            if !allowed {
                return;
            }
        }
        let key = (id, session, stream);
        self.page = Page::Server;
        if let Some(focus) = self.video.focus.as_mut().filter(|f| f.key == key) {
            // Already focused: bring it back into the main area.
            focus.popped_out = false;
            self.video.call_open = Some(id);
            return;
        }
        self.unfocus();
        let opened_call = self.video.call_open != Some(id);
        self.video.call_open = Some(id);
        self.video.focus = Some(Focus { key, popped_out: false, opened_call, arrived: false });
    }

    /// Stops showing the focused stream large.
    pub fn unfocus(&mut self) {
        // Only the call it opened: by now another server's may be open instead.
        if let Some(focus) = self.video.focus.take()
            && focus.opened_call
            && self.video.call_open == Some(focus.key.0)
        {
            self.video.call_open = None;
        }
        self.video.theater = false;
    }

    /// Starts and stops receiving streams to match what's on screen. Cheap, and does nothing when
    /// nothing changed, so it runs after every update.
    pub fn sync_feeds(&mut self) {
        self.check_focus();
        // Back in sight, as when full screen ends.
        let shown = self.chat_visible();
        if shown && !std::mem::replace(&mut self.video.chat_shown, shown) {
            self.mark_read();
        }
        self.video.chat_shown = shown;
        let mut want: HashSet<FeedKey> = HashSet::new();
        if let Some(server) = self.voice_server()
            && let Some(channel) = server.my_voice_channel()
        {
            let id = server.bookmark.id;
            // Full screen shows only the focused stream.
            let visible =
                self.call_visible() && !self.video.theater && self.current().is_some_and(|c| c.bookmark.id == id);
            for st in self.video.streams.get(&id).into_iter().flatten() {
                // Yours, from this device or another, never come back from the server.
                let mine = server.user(st.session).is_none_or(|u| server.is_me(u));
                if st.channel != channel || mine {
                    continue;
                }
                let key = (id, st.session, st.stream);
                if (visible && st.source.is_camera()) || self.video.is_focused(key) {
                    want.insert(key);
                }
            }
        }
        let gone: Vec<FeedKey> = self.video.feeds.keys().filter(|k| !want.contains(k)).copied().collect();
        for key in gone {
            self.video.feeds.remove(&key);
            self.command(fireside_core::Command::UnwatchVideo { server: key.0, session: key.1, stream: key.2 });
        }
        for key in want {
            if self.video.feeds.contains_key(&key) {
                continue;
            }
            let pixels = Pixels::new();
            let output = output_to(&pixels);
            self.video.feeds.insert(key, Feed { pixels, stats: None });
            self.command(fireside_core::Command::WatchVideo { server: key.0, session: key.1, stream: key.2, output });
        }
    }

    /// Unfocuses a stream that ended, or whose channel you left after arriving in it.
    fn check_focus(&mut self) {
        let Some(focus) = &self.video.focus else { return };
        let (server, session, stream) = focus.key;
        let Some(channel) = self.video.stream(server, session, stream).map(|st| st.channel) else {
            self.unfocus();
            return;
        };
        let here = self.servers.iter().find(|s| s.bookmark.id == server).and_then(|s| s.my_voice_channel());
        if here == Some(channel) {
            if let Some(focus) = &mut self.video.focus {
                focus.arrived = true;
            }
        } else if focus.arrived {
            self.unfocus();
        }
    }

    // -----------------------------------------------------------------------------------------
    // Core events

    pub(crate) fn apply_video(&mut self, event: Event) {
        match event {
            Event::ScreenSources(_) | Event::ScreenThumbnail { .. } => self.apply_screen_picker(event),
            Event::Cameras(_) | Event::CameraPreviewStarted { .. } | Event::CameraPreviewFailed { .. } => {
                self.apply_camera_picker(event)
            }
            Event::Sharing(status) => self.apply_sharing(status),
            // Without a reason it's the echo of your own Stop, already reflected here (and maybe
            // already replaced by a new stream). Otherwise it's news.
            Event::VideoEnded { run, reason: Some(reason), .. } => {
                if self.video.sharing.as_ref().is_some_and(|sh| sh.run == run) {
                    self.video.sharing = None;
                    self.error = Some(format!("Your screen share ended: {reason}"));
                }
                if let Some(i) = self.video.cameras.iter().position(|c| c.run == run) {
                    let camera = self.video.cameras.remove(i);
                    self.error = Some(format!("{} turned off: {reason}", camera.name));
                    // Its preview was let go to turn it on; picking it again retries.
                    if let Some(picker) = &mut self.video.camera_picker
                        && picker.selected.as_ref() == Some(&camera.device)
                    {
                        picker.preview_error = Some(reason);
                    }
                }
            }
            Event::WatchStats { server, session, stream, stats } => {
                if let Some(feed) = self.video.feeds.get_mut(&(server, session, stream)) {
                    feed.stats = Some(stats);
                }
            }
            _ => {}
        }
        self.sync_feeds();
    }

    fn apply_sharing(&mut self, status: SharingStatus) {
        if let Some(share) = self.video.sharing.as_mut().filter(|sh| sh.run == status.run) {
            share.status = Some(status);
        } else if let Some(camera) = self.video.cameras.iter_mut().find(|c| c.run == status.run) {
            camera.status = Some(status);
        }
    }

    /// Video messages from `server`, before the rest of the state sees them.
    pub(crate) fn apply_video_message(&mut self, server: u64, msg: &ServerMsg) {
        match msg {
            ServerMsg::VideoLimits(limits) => {
                self.video.limits.insert(server, *limits);
            }
            ServerMsg::VideoStreams(list) => {
                self.video.streams.insert(server, list.clone());
            }
            // Leaving or switching voice channels ends your streams; the server says so next.
            ServerMsg::UserUpdated(user) => {
                let Some(s) = self.servers.iter().find(|s| s.bookmark.id == server) else { return };
                let moved = s.session == Some(user.session) && s.my_voice_channel() != user.voice_channel;
                if moved {
                    if self.video.sharing.as_ref().is_some_and(|sh| sh.server == server) {
                        self.video.sharing = None;
                    }
                    self.video.cameras.retain(|c| c.server != server);
                    if user.voice_channel.is_none() && self.video.call_open == Some(server) {
                        self.video.call_open = None;
                    }
                }
            }
            _ => {}
        }
    }

    /// The server went away (or reconnected): its streams with it.
    pub(crate) fn video_disconnected(&mut self, server: u64) {
        self.video.streams.remove(&server);
        self.share_disconnected(server);
        if self.video.picker.as_ref().is_some_and(|p| p.server == server) {
            self.video.picker = None;
        }
        if self.video.camera_picker.as_ref().is_some_and(|p| p.server == server) {
            self.close_camera_picker();
        }
        self.sync_feeds();
    }
}

/// Decoded pictures go straight into `pixels`, handing the previous buffer back to the decoder.
pub fn output_to(pixels: &Pixels) -> VideoOutput {
    let target = pixels.clone();
    VideoOutput(Arc::new(move |picture: Picture| Some(target.replace(picture.width, picture.height, picture.rgba))))
}
