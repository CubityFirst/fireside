//! Video state shared by screen shares and cameras: everyone's streams, the ones this client
//! receives ("feeds"), the call view, and the stream in focus. `ui::call` and `ui::screen_share`
//! draw it.
//!
//! What to receive follows from what's on screen, so it's worked out again after every change
//! ([`State::sync_feeds`]) rather than tracked by hand:
//!
//! - **Cameras** in your voice channel, while the call view is showing.
//! - **The stream in focus**, a screen share or a camera you clicked, in the call view or full
//!   screen. Focusing a stream in another channel joins that channel first; the server only sends
//!   video to people in the channel. Your own can be in focus too: its pictures come straight from
//!   this device, sharper while they're large.
//! - **Popped-out streams**, each in a window of its own, as many as you like. A window closes
//!   when its stream ends or you leave its channel.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
#[cfg(target_arch = "wasm32")]
use std::sync::atomic::Ordering::Relaxed;

use fireside_core::Event;
use fireside_core::store::LocalUser;
use fireside_core::video::{Picture, VideoOutput, WatchStats};
#[cfg(not(target_arch = "wasm32"))]
use fireside_core::video::{Resolution, SharingStatus};
use fireside_proto::video::{Limits, ShareSource, StreamId, VideoStream};
use fireside_proto::{ServerMsg, SessionId};
use rune::{El, Pixels, SurfaceFit, WindowHandle};

#[cfg(not(target_arch = "wasm32"))]
use crate::camera::{CameraPicker, MyCamera};
#[cfg(not(target_arch = "wasm32"))]
use crate::screen_share::{MyShare, Picker};
use crate::state::{Page, State};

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
    /// Streams in windows of their own.
    pub popouts: Vec<Popout>,
    /// How many there have been, to name the next one's window.
    popout_count: u64,
    /// The server whose call view replaces its chat (the one you're in voice on).
    pub call_open: Option<u64>,
    /// The focused stream fills the main window, which is full screen.
    pub theater: bool,
    /// Whether the chat was in sight after the last update.
    chat_shown: bool,

    /// The "share your screen" dialog.
    #[cfg(not(target_arch = "wasm32"))]
    pub picker: Option<Picker>,
    /// Your screen share.
    #[cfg(not(target_arch = "wasm32"))]
    pub sharing: Option<MyShare>,
    /// Screen share picker choices, kept for the next share.
    #[cfg(not(target_arch = "wasm32"))]
    pub fps: u32,
    #[cfg(not(target_arch = "wasm32"))]
    pub resolution: Resolution,

    /// The camera dialog.
    #[cfg(not(target_arch = "wasm32"))]
    pub camera_picker: Option<CameraPicker>,
    /// Your cameras that are on.
    #[cfg(not(target_arch = "wasm32"))]
    pub cameras: Vec<MyCamera>,
    /// Camera choices, for every camera.
    #[cfg(not(target_arch = "wasm32"))]
    pub camera_fps: u32,
    #[cfg(not(target_arch = "wasm32"))]
    pub camera_resolution: Resolution,
}

// Only some of it is left in the browser, which could be derived.
#[cfg_attr(target_arch = "wasm32", allow(clippy::derivable_impls))]
impl Default for VideoState {
    fn default() -> Self {
        Self {
            streams: HashMap::new(),
            limits: HashMap::new(),
            feeds: HashMap::new(),
            focus: None,
            popouts: Vec::new(),
            popout_count: 0,
            call_open: None,
            theater: false,
            chat_shown: false,
            #[cfg(not(target_arch = "wasm32"))]
            picker: None,
            #[cfg(not(target_arch = "wasm32"))]
            sharing: None,
            #[cfg(not(target_arch = "wasm32"))]
            fps: 30,
            #[cfg(not(target_arch = "wasm32"))]
            resolution: Resolution::default(),
            #[cfg(not(target_arch = "wasm32"))]
            camera_picker: None,
            #[cfg(not(target_arch = "wasm32"))]
            cameras: Vec::new(),
            #[cfg(not(target_arch = "wasm32"))]
            camera_fps: 30,
            #[cfg(not(target_arch = "wasm32"))]
            camera_resolution: Resolution::P720,
        }
    }
}

/// A stream this client receives.
pub struct Feed {
    /// Decoded pictures land here from the decoder thread.
    pub pixels: Shown,
    pub stats: Option<WatchStats>,
    /// Why it can't be shown here at all (in a browser without the decoder).
    pub failed: Option<String>,
}

/// The stream shown large.
pub struct Focus {
    pub key: FeedKey,
    /// Focusing it opened the call view, so unfocusing closes it again (back to the chat).
    pub opened_call: bool,
    /// You've been in the stream's channel since focusing it. Leaving afterwards unfocuses it;
    /// before that you're still on your way in.
    pub arrived: bool,
}

/// A stream in a window of its own, rather than the main area.
pub struct Popout {
    pub key: FeedKey,
    /// The window's key. Never used twice, so a window that's still closing isn't taken for the
    /// one opened after it.
    pub window_key: String,
    /// `None` until it opens, and in headless scenes.
    pub window: Option<WindowHandle>,
    /// As for [`Focus::arrived`].
    arrived: bool,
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

    #[cfg(not(target_arch = "wasm32"))]
    pub fn limits_for(&self, server: u64) -> Limits {
        self.limits.get(&server).copied().unwrap_or_default()
    }

    pub fn is_focused(&self, key: FeedKey) -> bool {
        self.focus.as_ref().is_some_and(|f| f.key == key)
    }

    /// The focused stream, if it's on `server`.
    pub fn focus_on(&self, server: u64) -> Option<&Focus> {
        self.focus.as_ref().filter(|f| f.key.0 == server)
    }

    pub fn is_popped_out(&self, key: FeedKey) -> bool {
        self.popouts.iter().any(|w| w.key == key)
    }

    /// The stream in the window keyed `window`, if that's a pop-out.
    pub fn popout_in(&self, window: Option<&str>) -> Option<FeedKey> {
        self.popouts.iter().find(|w| Some(w.window_key.as_str()) == window).map(|w| w.key)
    }
}

/// One of your own streams, from this device: shown as it's sent, never received back.
pub struct MyStream<'a> {
    pub camera: bool,
    /// The camera, screen or window it shows.
    pub name: &'a str,
    pub pixels: &'a Shown,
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
        self.unfocus();
        self.mark_read();
    }

    /// Shows `session`'s `stream` on the selected server large, joining its voice channel first
    /// if you're not there: only people in the channel can watch. One in a window of its own stays
    /// there, and its window comes to the front.
    pub fn focus_stream(&mut self, session: SessionId, stream: StreamId) {
        let Some(server) = self.current() else { return };
        let id = server.bookmark.id;
        let key = (id, session, stream);
        // From this device's own state: it may not be on the server's list yet.
        let mine = self.my_stream(key).is_some();
        let my_channel = server.my_voice_channel();
        let channel = self.video.stream(id, session, stream).map(|st| st.channel);
        let Some(channel) = (if mine { my_channel } else { channel }) else { return };
        if let Some(popout) = self.video.popouts.iter().find(|w| w.key == key) {
            if let Some(window) = &popout.window {
                window.focus();
            }
            return;
        }
        // Another device's streams: joining to watch would end its call (and its streams). Or one of
        // yours that just ended.
        if !mine && server.user(session).is_some_and(|u| server.is_me(u)) {
            return;
        }
        if server.voice_destination() != Some(channel) {
            let allowed = server.can_in(channel, fireside_proto::Permissions::CONNECT_VOICE);
            self.toggle_voice(channel);
            // Refused (toggle_voice said why): the call would wait for a stream that never comes.
            if !allowed {
                return;
            }
        }
        self.page = Page::Server;
        if self.video.is_focused(key) {
            self.video.call_open = Some(id);
            return;
        }
        self.unfocus();
        let opened_call = self.video.call_open != Some(id);
        self.video.call_open = Some(id);
        self.video.focus = Some(Focus { key, opened_call, arrived: false });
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

    /// Back to everyone in the call, all the same size. Unlike [`State::unfocus`] the call view stays,
    /// even if focusing the stream opened it.
    pub fn show_everyone(&mut self) {
        self.video.focus = None;
        self.video.theater = false;
    }

    /// Your own camera or share behind `key`, while it's on. A browser sends neither.
    pub fn my_stream(&self, _key: FeedKey) -> Option<MyStream<'_>> {
        #[cfg(target_arch = "wasm32")]
        return None;
        #[cfg(not(target_arch = "wasm32"))]
        {
            let (id, session, stream) = _key;
            let server = self.servers.iter().find(|s| s.bookmark.id == id)?;
            if server.session != Some(session) {
                return None;
            }
            let share = self.video.sharing.as_ref().filter(|sh| (sh.server, sh.stream) == (id, stream));
            let camera = || self.video.cameras.iter().find(|c| (c.server, c.stream) == (id, stream));
            share
                .map(|sh| MyStream { camera: false, name: &sh.name, pixels: &sh.preview })
                .or_else(|| camera().map(|c| MyStream { camera: true, name: &c.name, pixels: &c.self_view }))
        }
    }

    /// Your own stream is made sharper while it's shown large.
    #[cfg(not(target_arch = "wasm32"))]
    fn size_my_streams(&self) {
        let focus = self.video.focus.as_ref().filter(|_| self.call_visible()).map(|f| f.key);
        let large = |server, stream| {
            focus.is_some_and(|key| (key.0, key.2) == (server, stream) && self.my_stream(key).is_some())
        };
        for camera in &self.video.cameras {
            camera.large.set(large(camera.server, camera.stream));
        }
        if let Some(share) = &self.video.sharing {
            share.large.set(large(share.server, share.stream));
        }
    }

    /// Moves a stream out of the main area, if it's there, for a window of its own: returns the
    /// key for that window. `None` if it has one or the stream ended.
    pub fn add_popout(&mut self, key: FeedKey) -> Option<String> {
        if self.video.is_popped_out(key) {
            return None;
        }
        self.video.stream(key.0, key.1, key.2)?;
        let mut arrived = false;
        // The call view stays open, now with everyone in it.
        if let Some(focus) = self.video.focus.take_if(|f| f.key == key) {
            arrived = focus.arrived;
            self.video.theater = false;
        }
        self.video.popout_count += 1;
        let window_key = format!("stream-{}", self.video.popout_count);
        self.video.popouts.push(Popout { key, window_key: window_key.clone(), window: None, arrived });
        Some(window_key)
    }

    /// The window keyed `window` closed: stop receiving its stream, unless it's shown elsewhere.
    pub fn popout_closed(&mut self, window: Option<&str>) {
        self.video.popouts.retain(|w| Some(w.window_key.as_str()) != window);
        self.sync_feeds();
    }

    /// Moves a popped-out stream back into the main window. Its own window is the caller's to close.
    pub fn pop_in(&mut self, key: FeedKey) {
        self.video.popouts.retain(|w| w.key != key);
        // Another server may be on screen by now.
        if let Some(index) = self.servers.iter().position(|s| s.bookmark.id == key.0) {
            if self.selected != Some(index) {
                self.select(index);
            }
            self.focus_stream(key.1, key.2);
        }
    }

    /// Closes every pop-out, as when the main window closes: on their own they'd keep the app (and
    /// the call) going with no way back to it.
    pub fn close_popouts(&mut self) {
        for popout in self.video.popouts.drain(..) {
            if let Some(window) = popout.window {
                window.close();
            }
        }
    }

    /// Starts and stops receiving streams to match what's on screen. Cheap, and does nothing when
    /// nothing changed, so it runs after every update.
    pub fn sync_feeds(&mut self) {
        self.check_focus();
        self.check_popouts();
        #[cfg(not(target_arch = "wasm32"))]
        self.size_my_streams();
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
            // Full screen shows only the focused stream (pop-outs have their own windows).
            let visible =
                self.call_visible() && !self.video.theater && self.current().is_some_and(|c| c.bookmark.id == id);
            for st in self.video.streams.get(&id).into_iter().flatten() {
                // Yours, from this device or another, never come back from the server.
                let mine = server.user(st.session).is_none_or(|u| server.is_me(u));
                if st.channel != channel || mine {
                    continue;
                }
                let key = (id, st.session, st.stream);
                if (visible && st.source.is_camera()) || self.video.is_focused(key) || self.video.is_popped_out(key) {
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
            let pixels = Shown::default();
            #[cfg(not(target_arch = "wasm32"))]
            let output = output_to(&pixels);
            #[cfg(target_arch = "wasm32")]
            let output = output_to(&pixels, self.app.clone());
            self.video.feeds.insert(key, Feed { pixels, stats: None, failed: None });
            let volume = self.stream_volume(key);
            let (server, session, stream) = key;
            self.command(fireside_core::Command::WatchVideo { server, session, stream, output, volume });
        }
    }

    /// Whether any of your own cameras is on, on `server`.
    pub fn any_camera_on(&self, _server: u64) -> bool {
        #[cfg(not(target_arch = "wasm32"))]
        return self.video.cameras.iter().any(|c| c.server == _server);
        #[cfg(target_arch = "wasm32")]
        false
    }

    /// Whose stream it is.
    fn streamer(&self, (server, session, _): FeedKey) -> Option<&str> {
        let server = self.servers.iter().find(|s| s.bookmark.id == server)?;
        Some(server.user(session)?.uid.as_str())
    }

    /// Your volume for a stream's sound: remembered for each person, apart from their voice's.
    pub fn stream_volume(&self, key: FeedKey) -> LocalUser {
        self.streamer(key).map(|uid| self.settings.stream_volume(uid)).unwrap_or_default()
    }

    /// Changes it. `done` saves it, once the slider is let go.
    pub fn set_stream_volume(&mut self, key: FeedKey, volume: LocalUser, done: bool) {
        let Some(uid) = self.streamer(key).map(str::to_owned) else { return };
        if self.settings.stream_volume(&uid) != volume {
            if volume == LocalUser::default() {
                self.settings.stream_volumes.remove(&uid);
            } else {
                self.settings.stream_volumes.insert(uid, volume);
            }
            let (server, session, stream) = key;
            self.command(fireside_core::Command::SetStreamVolume { server, session, stream, volume });
        }
        if done {
            self.save_settings();
        }
    }

    /// Whether you're in the channel of a stream: `None` if it ended, or you left after having
    /// `arrived` there and aren't on your way back.
    fn at_stream(&self, (server, session, stream): FeedKey, arrived: bool) -> Option<bool> {
        if self.my_stream((server, session, stream)).is_some() {
            return Some(true);
        }
        let channel = self.video.stream(server, session, stream)?.channel;
        let server = self.servers.iter().find(|s| s.bookmark.id == server);
        let there = server.and_then(|s| s.my_voice_channel()) == Some(channel);
        let coming = server.and_then(|s| s.voice_destination()) == Some(channel);
        (there || coming || !arrived).then_some(there)
    }

    /// Unfocuses a stream that ended, or whose channel you left after arriving in it.
    fn check_focus(&mut self) {
        let Some(focus) = &self.video.focus else { return };
        match self.at_stream(focus.key, focus.arrived) {
            Some(arrived) => self.video.focus.as_mut().expect("just looked").arrived = arrived,
            None => self.unfocus(),
        }
    }

    /// Closes the windows of streams that ended, or whose channel you left after arriving in it.
    fn check_popouts(&mut self) {
        for mut popout in std::mem::take(&mut self.video.popouts) {
            match self.at_stream(popout.key, popout.arrived) {
                Some(arrived) => {
                    popout.arrived = arrived;
                    self.video.popouts.push(popout);
                }
                None => {
                    if let Some(window) = &popout.window {
                        window.close();
                    }
                }
            }
        }
    }

    // -----------------------------------------------------------------------------------------
    // Core events

    pub(crate) fn apply_video(&mut self, event: Event) {
        match event {
            #[cfg(not(target_arch = "wasm32"))]
            Event::ScreenSources(_) | Event::ScreenThumbnail { .. } => self.apply_screen_picker(event),
            #[cfg(not(target_arch = "wasm32"))]
            Event::Cameras(_) | Event::CameraPreviewStarted { .. } | Event::CameraPreviewFailed { .. } => {
                self.apply_camera_picker(event)
            }
            #[cfg(not(target_arch = "wasm32"))]
            Event::Sharing(status) => self.apply_sharing(status),
            // Without a reason it's the echo of your own Stop, already reflected here (and maybe
            // already replaced by a new stream). Otherwise it's news.
            #[cfg(not(target_arch = "wasm32"))]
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
            #[cfg(target_arch = "wasm32")]
            Event::WatchFailed { server, session, stream, reason } => {
                if let Some(feed) = self.video.feeds.get_mut(&(server, session, stream)) {
                    feed.failed = Some(reason);
                }
            }
            _ => {}
        }
        self.sync_feeds();
    }

    #[cfg(not(target_arch = "wasm32"))]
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
            // Leaving or switching voice channels ends your streams.
            ServerMsg::UserUpdated(user) => {
                let Some(s) = self.servers.iter().find(|s| s.bookmark.id == server) else { return };
                let moved = s.session == Some(user.session) && s.my_voice_channel() != user.voice_channel;
                // Not on your way to another channel, whose call you may have opened.
                let left =
                    user.voice_channel.is_none() && s.voice_asked.as_ref().is_none_or(|asked| asked.to.is_none());
                if moved {
                    self.end_streams_on(server);
                    if left && self.video.call_open == Some(server) {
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
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.streams_disconnected(server);
            if self.video.picker.as_ref().is_some_and(|p| p.server == server) {
                self.video.picker = None;
            }
        }
        self.sync_feeds();
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl State {
    /// The connection to `server` is gone or being replaced, and your streams there with it. Doesn't
    /// wait for the core to say so: a connection closed on purpose (switching identities) ends
    /// without a word, and the picture would stay up meanwhile.
    pub(crate) fn streams_disconnected(&mut self, server: u64) {
        // First, or it would go back to a preview of the camera that's turned off.
        if self.video.camera_picker.as_ref().is_some_and(|p| p.server == server) {
            self.close_camera_picker();
        }
        if let Some(ended) = self.end_streams_on(server) {
            self.error = Some(format!("{ended}: disconnected from the server"));
        }
    }

    /// Stops your share and cameras on `server`. Also when the server ends them itself: one that's
    /// still starting it hasn't heard of, and would let you send wherever you are by then. Returns
    /// what ended, if anything did.
    pub(crate) fn end_streams_on(&mut self, server: u64) -> Option<String> {
        let mut ended = None;
        if self.video.sharing.as_ref().is_some_and(|sh| sh.server == server) {
            self.stop_share();
            ended = Some("Your screen share ended".to_owned());
        }
        while let Some(camera) = self.video.cameras.iter().find(|c| c.server == server) {
            let device = camera.device.clone();
            ended = Some(format!("{} turned off", camera.name));
            self.turn_camera_off(&device);
        }
        ended
    }
}

/// Nothing of yours is ever sent from the browser.
#[cfg(target_arch = "wasm32")]
impl State {
    pub(crate) fn streams_disconnected(&mut self, _server: u64) {}

    pub(crate) fn end_streams_on(&mut self, _server: u64) {}
}

/// The newest picture of a stream.
#[cfg(not(target_arch = "wasm32"))]
pub type Shown = Pixels;

/// The newest picture of a stream: in `canvas` if WebGPU draws the page, or else in `pixels`, since
/// Rune then draws canvases over everything else.
#[cfg(target_arch = "wasm32")]
#[derive(Clone, Default)]
pub struct Shown {
    canvas: rune::NativeSurface,
    pixels: Pixels,
    /// The newest is in `canvas`.
    in_canvas: Arc<std::sync::atomic::AtomicBool>,
}

/// Whether there's been a picture yet.
pub fn has_picture(shown: &Shown) -> bool {
    #[cfg(target_arch = "wasm32")]
    if shown.in_canvas.load(Relaxed) {
        return true;
    }
    #[cfg(target_arch = "wasm32")]
    let shown = &shown.pixels;
    shown.size().0 > 0
}

/// Draws the picture in `el`.
pub fn draw_picture(el: El, shown: &Shown, fit: SurfaceFit) -> El {
    #[cfg(target_arch = "wasm32")]
    if shown.in_canvas.load(Relaxed) {
        return el.native_surface(&shown.canvas, fit);
    }
    #[cfg(target_arch = "wasm32")]
    let shown = &shown.pixels;
    el.pixels_fit(shown, fit)
}

#[cfg(target_arch = "wasm32")]
fn output_to(shown: &Shown, app: Option<rune::AppHandle<State>>) -> VideoOutput {
    // Unlike `Pixels`, a canvas doesn't have the page drawn by itself.
    if let Some(app) = app.clone() {
        shown.canvas.set_waker(Arc::new(move || app.wake()));
    }
    let shown = shown.clone();
    VideoOutput(Arc::new(move |picture| {
        let looks = || (has_picture(&shown), shown.in_canvas.load(Relaxed));
        let before = looks();
        let spent = match picture {
            Picture::Rgba { width, height, rgba } => {
                shown.in_canvas.store(false, Relaxed);
                Some(shown.pixels.replace(width, height, rgba))
            }
            Picture::Canvas(canvas) => {
                let image = rune::native_surface::web::WebExternalImage::from_offscreen_canvas(canvas);
                match image.and_then(|image| shown.canvas.push_web_external(image, 0)) {
                    Ok(()) => shown.in_canvas.store(true, Relaxed),
                    Err(e) => tracing::debug!("couldn't show a picture: {e}"),
                }
                None
            }
        };
        // The first picture, or the first in the other form, needs a new view to be seen.
        if looks() != before
            && let Some(app) = &app
        {
            app.update(|_, _| {});
        }
        spent
    }))
}

/// Decoded pictures go straight into `pixels`, handing the previous buffer back to the decoder.
#[cfg(not(target_arch = "wasm32"))]
pub fn output_to(pixels: &Pixels) -> VideoOutput {
    let target = pixels.clone();
    VideoOutput(Arc::new(move |picture: Picture| Some(target.replace(picture.width, picture.height, picture.rgba))))
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use fireside_core::Command;
    use fireside_proto::UserInfo;

    use super::*;
    use crate::state::Server;

    #[test]
    fn a_streams_volume_is_its_own_and_remembered_for_the_person() {
        let user = |session, uid: &str| UserInfo { voice_channel: Some(3), ..crate::test_support::user(session, uid) };
        let mut s = crate::test_support::state();
        let bookmark =
            fireside_core::store::Bookmark { id: 1, name: "x".into(), address: "x.example".into(), fingerprint: None };
        let mut server = Server::new(bookmark);
        server.session = Some(1);
        server.users = vec![user(1, "me"), user(2, "juniper")];
        s.servers.push(server);
        s.selected = Some(0);
        let (core, mut rx) = fireside_core::CoreHandle::detached();
        s.core = Some(core);
        let stream = VideoStream {
            session: 2,
            stream: 0,
            channel: 3,
            source: ShareSource::Window,
            width: 1920,
            height: 1080,
            fps: 30,
            sound: true,
            viewers: Vec::new(),
            av1: false,
            av1_viewers: Vec::new(),
        };
        s.video.streams.insert(1, vec![stream]);

        let quiet = LocalUser { muted: true, volume: 0.4 };
        s.set_stream_volume((1, 2, 0), quiet, true);
        assert!(matches!(
            rx.try_recv(),
            Ok(Command::SetStreamVolume { server: 1, session: 2, stream: 0, volume }) if volume == quiet
        ));
        assert!(s.settings.local_users.is_empty(), "their voice isn't touched");

        // They reconnect as someone else's session, and share again.
        s.servers[0].users[1].session = 9;
        let streams = s.video.streams.get_mut(&1).unwrap();
        streams[0].session = 9;
        s.focus_stream(9, 0);
        s.sync_feeds();
        let watched = std::iter::from_fn(|| rx.try_recv().ok()).find_map(|c| match c {
            Command::WatchVideo { session: 9, volume, .. } => Some(volume),
            _ => None,
        });
        assert_eq!(watched, Some(quiet));

        // Back to normal leaves nothing behind.
        s.set_stream_volume((1, 9, 0), LocalUser::default(), true);
        assert!(s.settings.stream_volumes.is_empty());
    }
}
