//! Screen sharing state: the picker and your own share. Watching is in [`crate::video`]; no
//! drawing here, `ui::screen_share` draws it.

use std::collections::HashMap;

use fireside_core::video::{CaptureSource, FRAME_RATES, Resolution, SharingStatus, SourceId, VideoTarget};
use fireside_core::{Command, Event};
use fireside_proto::video::{SCREEN_STREAM, StreamId};
use rune::Pixels;

use crate::state::State;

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
    pub stream: StreamId,
    /// What you picked, e.g. "Screen 1" or a window title.
    pub name: String,
    /// Latest numbers; `None` until the first report.
    pub status: Option<SharingStatus>,
}

impl State {
    /// Opens the picker for the server you're in voice on.
    pub fn open_share_picker(&mut self) {
        let Some(server) = self.voice_server().map(|s| s.bookmark.id) else { return };
        self.video.picker = Some(Picker { server, sources: None, thumbnails: HashMap::new(), selected: None });
        self.command(Command::ListScreenSources);
    }

    pub fn close_share_picker(&mut self) {
        self.video.picker = None;
    }

    pub fn pick_source(&mut self, id: SourceId) {
        if let Some(picker) = &mut self.video.picker {
            picker.selected = Some(id);
        }
    }

    pub fn set_share_fps(&mut self, fps: u32) {
        if FRAME_RATES.contains(&fps) {
            self.video.fps = fps;
        }
    }

    pub fn set_share_resolution(&mut self, resolution: Resolution) {
        self.video.resolution = resolution;
    }

    /// The fps and resolution the picker offers, brought within the server's limits.
    pub fn share_choices(&self, server: u64) -> (u32, Resolution) {
        let limits = self.video.limits_for(server).screen;
        let fps = if self.video.fps <= limits.max_fps {
            self.video.fps
        } else {
            FRAME_RATES.iter().copied().filter(|f| *f <= limits.max_fps).max().unwrap_or(FRAME_RATES[0])
        };
        let resolution = if self.video.resolution.allowed(&limits) {
            self.video.resolution
        } else {
            Resolution::SCREEN.into_iter().rfind(|r| r.allowed(&limits)).unwrap_or(Resolution::P720)
        };
        (fps, resolution)
    }

    /// "Go live" in the picker.
    pub fn start_share(&mut self) {
        let Some(picker) = &self.video.picker else { return };
        let Some(source) = picker.selected_source().cloned() else { return };
        let server = picker.server;
        let (fps, resolution) = self.share_choices(server);
        let target = VideoTarget::Screen { source: source.id, size: (source.width, source.height) };
        let stream = SCREEN_STREAM;
        self.command(Command::StartVideo { server, stream, target, fps, resolution, preview: None });
        self.video.sharing = Some(MyShare { server, stream, name: source.name, status: None });
        self.video.picker = None;
    }

    pub fn stop_share(&mut self) {
        if let Some(share) = self.video.sharing.take() {
            self.command(Command::StopVideo { stream: share.stream });
        }
    }

    pub(crate) fn apply_screen_picker(&mut self, event: Event) {
        let Some(picker) = &mut self.video.picker else { return };
        match event {
            Event::ScreenSources(sources) => {
                if picker.selected.is_none() {
                    picker.selected = sources.as_ref().ok().and_then(|list| list.first()).map(|s| s.id);
                }
                picker.sources = Some(sources);
            }
            Event::ScreenThumbnail { id, thumbnail } => {
                picker.thumbnails.insert(id, Pixels::from_rgba(thumbnail.width, thumbnail.height, thumbnail.rgba));
            }
            _ => {}
        }
    }
}
