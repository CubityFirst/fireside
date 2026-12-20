//! Screen sharing state: the picker, your own share, and the share you're watching. No drawing
//! here; `ui::screen_share` draws it.

use std::collections::HashMap;
use std::sync::Arc;

use fireside_core::video::{
    CaptureSource, FRAME_RATES, Picture, Resolution, ShareTarget, SharingStatus, SourceId, VideoOutput, WatchStats,
};
use fireside_core::{Command, Event};
use fireside_proto::video::{ScreenShare, VideoLimits};
use fireside_proto::{ServerMsg, SessionId};
use rune::Pixels;

use crate::state::{Page, State};

/// Window key of the pop-out stream window.
pub const POPOUT_KEY: &str = "screen-share";

pub struct ScreenState {
    /// Live shares per server (bookmark id).
    pub shares: HashMap<u64, Vec<ScreenShare>>,
    /// What each server allows, from its `ScreenShareLimits`.
    pub limits: HashMap<u64, VideoLimits>,
    pub picker: Option<Picker>,
    pub sharing: Option<MyShare>,
    pub watching: Option<Watching>,
    /// Picker choices, kept for the next share.
    pub fps: u32,
    pub resolution: Resolution,
    /// The stream fills the main window, which is full screen.
    pub theater: bool,
}

impl Default for ScreenState {
    fn default() -> Self {
        Self {
            shares: HashMap::new(),
            limits: HashMap::new(),
            picker: None,
            sharing: None,
            watching: None,
            fps: 30,
            resolution: Resolution::default(),
            theater: false,
        }
    }
}

/// The "share your screen" dialog.
pub struct Picker {
    /// Server whose voice channel you'll share in.
    pub server: u64,
    /// `None` while the list loads.
    pub sources: Option<Result<Vec<CaptureSource>, String>>,
    pub thumbnails: HashMap<SourceId, Pixels>,
    pub selected: Option<SourceId>,
}

impl Picker {
    pub fn selected_source(&self) -> Option<&CaptureSource> {
        let selected = self.selected?;
        self.sources.as_ref()?.as_ref().ok()?.iter().find(|s| s.id == selected)
    }
}

/// Your share.
pub struct MyShare {
    pub server: u64,
    /// What you picked, e.g. "Screen 1" or a window title.
    pub name: String,
    /// Latest numbers; `None` until the first report.
    pub status: Option<SharingStatus>,
}

/// The share you're watching.
pub struct Watching {
    pub server: u64,
    pub session: SessionId,
    /// Decoded pictures land here from the decoder thread.
    pub pixels: Pixels,
    pub stats: Option<WatchStats>,
    /// Showing in its own window instead of the main area.
    pub popped_out: bool,
    /// The server has listed you as a viewer, so dropping off its list means you were removed.
    pub confirmed: bool,
    /// The watch request has gone out. Held back while joining the share's voice channel, since
    /// the server refuses viewers from other channels.
    pub requested: bool,
}

impl ScreenState {
    pub fn share_of(&self, server: u64, session: SessionId) -> Option<&ScreenShare> {
        self.shares.get(&server)?.iter().find(|sh| sh.session == session)
    }

    pub fn limits_for(&self, server: u64) -> VideoLimits {
        self.limits.get(&server).copied().unwrap_or(VideoLimits {
            max_width: 1920,
            max_height: 1080,
            max_fps: 60,
            max_bitrate: 8_000_000,
        })
    }

    /// The watched stream, if it belongs in `server`'s main area.
    pub fn watching_on(&self, server: u64) -> Option<&Watching> {
        self.watching.as_ref().filter(|w| w.server == server && !w.popped_out)
    }
}

impl State {
    // -----------------------------------------------------------------------------------------
    // Sharing

    /// Opens the picker for the server you're in voice on.
    pub fn open_share_picker(&mut self) {
        let Some(server) = self.voice_server().map(|s| s.bookmark.id) else { return };
        self.screen.picker = Some(Picker { server, sources: None, thumbnails: HashMap::new(), selected: None });
        self.command(Command::ListScreenSources);
    }

    pub fn close_share_picker(&mut self) {
        self.screen.picker = None;
    }

    pub fn pick_source(&mut self, id: SourceId) {
        if let Some(picker) = &mut self.screen.picker {
            picker.selected = Some(id);
        }
    }

    pub fn set_share_fps(&mut self, fps: u32) {
        if FRAME_RATES.contains(&fps) {
            self.screen.fps = fps;
        }
    }

    pub fn set_share_resolution(&mut self, resolution: Resolution) {
        self.screen.resolution = resolution;
    }

    /// The fps and resolution the picker offers, brought within the server's limits.
    pub fn share_choices(&self, server: u64) -> (u32, Resolution) {
        let limits = self.screen.limits_for(server);
        let fps = if self.screen.fps <= limits.max_fps {
            self.screen.fps
        } else {
            FRAME_RATES.iter().copied().filter(|f| *f <= limits.max_fps).max().unwrap_or(FRAME_RATES[0])
        };
        let resolution = if self.screen.resolution.allowed(&limits) {
            self.screen.resolution
        } else {
            Resolution::ALL.into_iter().rfind(|r| r.allowed(&limits)).unwrap_or(Resolution::P720)
        };
        (fps, resolution)
    }

    /// "Go live" in the picker.
    pub fn start_share(&mut self) {
        let Some(picker) = &self.screen.picker else { return };
        let Some(source) = picker.selected_source().cloned() else { return };
        let server = picker.server;
        let (fps, resolution) = self.share_choices(server);
        self.command(Command::StartScreenShare {
            server,
            target: ShareTarget::Source(source.id),
            fps,
            resolution,
            source_size: (source.width, source.height),
        });
        self.screen.sharing = Some(MyShare { server, name: source.name, status: None });
        self.screen.picker = None;
    }

    pub fn stop_share(&mut self) {
        if self.screen.sharing.take().is_some() {
            self.command(Command::StopScreenShare);
        }
    }

    // -----------------------------------------------------------------------------------------
    // Watching

    /// Watches `session`'s share on the selected server, joining its voice channel first if
    /// you're not there: only people in the channel can watch.
    pub fn watch_share(&mut self, session: SessionId) {
        let Some(server) = self.current() else { return };
        let id = server.bookmark.id;
        let Some(channel) = self.screen.share_of(id, session).map(|sh| sh.channel) else { return };
        // Your own, from this device or another (joining to watch would end it).
        if server.user(session).is_some_and(|u| server.is_me(u)) {
            return;
        }
        let in_channel = server.my_voice_channel() == Some(channel);
        if !in_channel {
            self.toggle_voice(channel);
        }
        if let Some(w) = &mut self.screen.watching
            && w.server == id
            && w.session == session
        {
            // Already watching: bring it back into the main area.
            w.popped_out = false;
            self.page = Page::Server;
            return;
        }
        self.stop_watching();
        let pixels = Pixels::new();
        if in_channel {
            self.command(Command::WatchScreenShare { server: id, session, output: output_to(&pixels) });
        }
        self.screen.watching = Some(Watching {
            server: id,
            session,
            pixels,
            stats: None,
            popped_out: false,
            confirmed: false,
            requested: in_channel,
        });
        self.page = Page::Server;
    }

    pub fn stop_watching(&mut self) {
        if let Some(w) = self.screen.watching.take() {
            self.command(Command::UnwatchScreenShare { server: w.server, session: w.session });
        }
        self.screen.theater = false;
    }

    // -----------------------------------------------------------------------------------------
    // Core events

    pub(crate) fn apply_screen(&mut self, event: Event) {
        match event {
            Event::ScreenSources(sources) => {
                let Some(picker) = &mut self.screen.picker else { return };
                if picker.selected.is_none() {
                    picker.selected = sources.as_ref().ok().and_then(|list| list.first()).map(|s| s.id);
                }
                picker.sources = Some(sources);
            }
            Event::ScreenThumbnail { id, thumbnail } => {
                if let Some(picker) = &mut self.screen.picker {
                    picker.thumbnails.insert(id, Pixels::from_rgba(thumbnail.width, thumbnail.height, thumbnail.rgba));
                }
            }
            Event::Sharing(status) => {
                if let Some(share) = self.screen.sharing.as_mut().filter(|sh| sh.server == status.server) {
                    share.status = Some(status);
                }
            }
            // Without a reason it's the echo of your own Stop, already reflected here (and maybe
            // already replaced by a new share). Otherwise it's news, unless you left voice.
            Event::ShareEnded { server, reason: Some(reason) } => {
                if self.screen.sharing.as_ref().is_some_and(|sh| sh.server == server) {
                    self.screen.sharing = None;
                    self.error = Some(format!("Your screen share ended: {reason}"));
                }
            }
            Event::WatchStats { server, session, stats } => {
                if let Some(w) = self.screen.watching.as_mut().filter(|w| w.server == server && w.session == session) {
                    w.stats = Some(stats);
                }
            }
            _ => {}
        }
    }

    /// Screen-share messages from `server`, before the rest of the state sees them.
    pub(crate) fn apply_screen_message(&mut self, server: u64, msg: &ServerMsg) {
        match msg {
            ServerMsg::ScreenShareLimits(limits) => {
                self.screen.limits.insert(server, *limits);
            }
            ServerMsg::ScreenShares(list) => {
                self.screen.shares.insert(server, list.clone());
                self.check_watching(server);
            }
            // Leaving or switching voice channels ends your share; the server says so next.
            // Arriving in a share's channel sends the watch request held back for it.
            ServerMsg::UserUpdated(user) => {
                let me = self.servers.iter().any(|s| s.bookmark.id == server && s.session == Some(user.session));
                if me
                    && let Some(w) = self.screen.watching.as_mut().filter(|w| w.server == server && !w.requested)
                    && let Some(share) =
                        self.screen.shares.get(&server).and_then(|l| l.iter().find(|sh| sh.session == w.session))
                    && user.voice_channel == Some(share.channel)
                {
                    w.requested = true;
                    let output = output_to(&w.pixels);
                    let session = w.session;
                    self.command(Command::WatchScreenShare { server, session, output });
                }
                let mine = self.servers.iter().any(|s| s.bookmark.id == server && s.session == Some(user.session));
                let moved = self.servers.iter().find(|s| s.bookmark.id == server).and_then(|s| s.my_voice_channel())
                    != user.voice_channel;
                if mine && moved && self.screen.sharing.as_ref().is_some_and(|sh| sh.server == server) {
                    self.screen.sharing = None;
                }
            }
            _ => {}
        }
    }

    /// The server went away: its shares with it.
    pub(crate) fn screen_disconnected(&mut self, server: u64) {
        self.screen.shares.remove(&server);
        if self.screen.watching.as_ref().is_some_and(|w| w.server == server) {
            self.stop_watching();
        }
        if self.screen.picker.as_ref().is_some_and(|p| p.server == server) {
            self.screen.picker = None;
        }
    }

    /// Stops watching once the share ends, or once the server stops listing you as a viewer
    /// (you left its voice channel).
    fn check_watching(&mut self, server: u64) {
        let me = self.servers.iter().find(|s| s.bookmark.id == server).and_then(|s| s.session);
        let Some(w) = self.screen.watching.as_ref().filter(|w| w.server == server) else { return };
        let listed =
            self.screen.share_of(server, w.session).map(|share| me.is_some_and(|me| share.viewers.contains(&me)));
        match listed {
            Some(true) => {
                if let Some(w) = &mut self.screen.watching {
                    w.confirmed = true;
                }
            }
            Some(false) if !w.confirmed => {}
            _ => self.stop_watching(),
        }
    }
}

/// Decoded pictures go straight into `pixels`, handing the previous buffer back to the decoder.
fn output_to(pixels: &Pixels) -> VideoOutput {
    let target = pixels.clone();
    VideoOutput(Arc::new(move |picture: Picture| Some(target.replace(picture.width, picture.height, picture.rgba))))
}
