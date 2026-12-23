//! Cameras: the camera dialog (with a live preview) and your cameras that are on. No drawing
//! here; `ui::call` draws it.
//!
//! Each camera you turn on is its own stream ([`StreamId`] 1, 2, ... ; 0 is the screen share), so
//! you can have several on at once, up to the server's limit.

use fireside_core::video::{
    CAMERA_FRAME_RATES, CameraDevice, CameraId, Large, Mirrored, Resolution, RunId, SelfView, SharingStatus,
    VideoTarget,
};
use fireside_core::{Command, Event};
use fireside_proto::video::{SCREEN_STREAM, StreamId};
use rune::Pixels;

use crate::state::State;
use crate::video::output_to;

/// The camera dialog.
pub struct CameraPicker {
    /// Server whose voice channel your cameras show in.
    pub server: u64,
    /// `None` while the list loads.
    pub devices: Option<Result<Vec<CameraDevice>, String>>,
    pub selected: Option<CameraId>,
    /// The selected camera while it's off (when it's on, its self-view shows instead).
    pub preview: Pixels,
    /// Whether that's flipped.
    mirrored: Mirrored,
    /// Why the preview couldn't open the selected camera.
    pub preview_error: Option<String>,
}

impl CameraPicker {
    pub fn selected_device(&self) -> Option<&CameraDevice> {
        let selected = self.selected.as_ref()?;
        self.devices.as_ref()?.as_ref().ok()?.iter().find(|d| d.id == *selected)
    }
}

/// One of your cameras that's on.
pub struct MyCamera {
    /// New each time it's (re)started.
    pub run: RunId,
    pub server: u64,
    pub stream: StreamId,
    pub device: CameraId,
    /// What Windows calls it, e.g. "HD Pro Webcam C920".
    pub name: String,
    /// Yourself, straight from the camera, the same way round as everyone else sees you.
    pub self_view: Pixels,
    /// It's shown large, so `self_view` is sharper.
    pub large: Large,
    /// It's flipped, in `self_view` and for everyone watching.
    pub mirrored: Mirrored,
    /// Latest numbers; `None` until the first report.
    pub status: Option<SharingStatus>,
}

impl State {
    /// Opens the camera dialog for the server you're in voice on.
    pub fn open_camera_picker(&mut self) {
        let Some(server) = self.voice_server().filter(|s| !s.timed_out()).map(|s| s.bookmark.id) else { return };
        let selected = self.video.cameras.first().map(|c| c.device.clone());
        self.video.camera_picker = Some(CameraPicker {
            server,
            devices: None,
            selected,
            preview: Pixels::new(),
            mirrored: Mirrored::default(),
            preview_error: None,
        });
        self.command(Command::ListCameras);
    }

    pub fn close_camera_picker(&mut self) {
        if self.video.camera_picker.take().is_some() {
            self.command(Command::PreviewCamera(None));
        }
    }

    /// Shows `camera` in the dialog: its self-view if it's on, otherwise a preview.
    pub fn pick_camera(&mut self, camera: CameraId) {
        let on = self.camera_on(&camera);
        let mirrored = Mirrored::new(self.camera_mirrored(&camera));
        let Some(picker) = &mut self.video.camera_picker else { return };
        if picker.selected.as_ref() == Some(&camera) && (on || picker.preview_error.is_none()) {
            return;
        }
        picker.selected = Some(camera.clone());
        picker.preview_error = None;
        // A fresh picture, so the last camera's doesn't linger while this one opens.
        picker.preview = Pixels::new();
        picker.mirrored = mirrored.clone();
        let preview = (!on).then(|| (camera, mirrored, output_to(&picker.preview)));
        self.command(Command::PreviewCamera(preview));
    }

    pub fn camera_on(&self, camera: &CameraId) -> bool {
        self.video.cameras.iter().any(|c| c.device == *camera)
    }

    pub fn set_camera_fps(&mut self, fps: u32) {
        if CAMERA_FRAME_RATES.contains(&fps) && self.video.camera_fps != fps {
            self.video.camera_fps = fps;
            self.restart_cameras();
        }
    }

    pub fn set_camera_resolution(&mut self, resolution: Resolution) {
        if Resolution::CAMERA.contains(&resolution) && self.video.camera_resolution != resolution {
            self.video.camera_resolution = resolution;
            self.restart_cameras();
        }
    }

    pub fn camera_mirrored(&self, camera: &CameraId) -> bool {
        self.settings.mirrored_cameras.contains(&camera.0)
    }

    /// Flips the camera selected in the dialog, or back, for you and everyone watching. At once if
    /// it's on, and kept for the next time.
    pub fn toggle_camera_mirrored(&mut self) {
        let Some(picker) = &self.video.camera_picker else { return };
        let Some(camera) = picker.selected.clone() else { return };
        let mirrored = !self.camera_mirrored(&camera);
        picker.mirrored.set(mirrored);
        for on in self.video.cameras.iter().filter(|c| c.device == camera) {
            on.mirrored.set(mirrored);
        }
        if mirrored {
            self.settings.mirrored_cameras.insert(camera.0);
        } else {
            self.settings.mirrored_cameras.remove(&camera.0);
        }
        self.save_settings();
    }

    /// The fps and resolution for cameras, brought within the server's limits.
    pub fn camera_choices(&self, server: u64) -> (u32, Resolution) {
        let limits = self.video.limits_for(server).camera;
        let fps = if self.video.camera_fps <= limits.max_fps {
            self.video.camera_fps
        } else {
            CAMERA_FRAME_RATES.iter().copied().filter(|f| *f <= limits.max_fps).max().unwrap_or(CAMERA_FRAME_RATES[0])
        };
        let resolution = if self.video.camera_resolution.allowed(&limits) {
            self.video.camera_resolution
        } else {
            Resolution::CAMERA.into_iter().rfind(|r| r.allowed(&limits)).unwrap_or(Resolution::P480)
        };
        (fps, resolution)
    }

    /// The stream id for another camera on `server`, if the server allows one more.
    pub fn free_camera_stream(&self, server: u64) -> Option<StreamId> {
        let max = self.video.limits_for(server).max_cameras;
        (SCREEN_STREAM + 1..=SCREEN_STREAM.saturating_add(max))
            .find(|id| !self.video.cameras.iter().any(|c| c.stream == *id))
    }

    /// Turns on the camera selected in the dialog.
    pub fn turn_camera_on(&mut self) {
        let Some(picker) = &self.video.camera_picker else { return };
        let Some(device) = picker.selected_device().cloned() else { return };
        let server = picker.server;
        if self.camera_on(&device.id) || !self.can_start_video(server) {
            return;
        }
        let Some(stream) = self.free_camera_stream(server) else { return };
        let self_view = Pixels::new();
        let run = RunId::new();
        let mirrored = Mirrored::new(self.camera_mirrored(&device.id));
        let camera = MyCamera {
            run,
            server,
            stream,
            device: device.id,
            name: device.name,
            self_view,
            large: Large::default(),
            mirrored,
            status: None,
        };
        self.start_camera(&camera);
        self.video.cameras.push(camera);
        // Your camera on screen, among everyone else's.
        self.video.call_open = Some(server);
    }

    fn start_camera(&self, camera: &MyCamera) {
        let (fps, resolution) = self.camera_choices(camera.server);
        self.command(Command::StartVideo {
            run: camera.run,
            server: camera.server,
            stream: camera.stream,
            target: VideoTarget::Camera(camera.device.clone()),
            fps,
            resolution,
            mirrored: camera.mirrored.clone(),
            preview: Some(SelfView { output: output_to(&camera.self_view), large: camera.large.clone() }),
            sound: false,
        });
    }

    /// New settings apply to cameras already on, too.
    fn restart_cameras(&mut self) {
        for i in 0..self.video.cameras.len() {
            self.video.cameras[i].run = RunId::new();
            self.start_camera(&self.video.cameras[i]);
        }
    }

    pub fn turn_camera_off(&mut self, camera: &CameraId) {
        let Some(i) = self.video.cameras.iter().position(|c| c.device == *camera) else { return };
        let camera = self.video.cameras.remove(i);
        self.command(Command::StopVideo { stream: camera.stream });
        // Still selected in the dialog: back to a preview, once the camera's been let go of.
        if let Some(picker) = &mut self.video.camera_picker
            && picker.selected.as_ref() == Some(&camera.device)
        {
            picker.preview = Pixels::new();
            picker.preview_error = None;
            picker.mirrored = camera.mirrored;
            let preview = (camera.device, picker.mirrored.clone(), output_to(&picker.preview));
            self.command(Command::PreviewCamera(Some(preview)));
        }
    }

    pub fn turn_cameras_off(&mut self) {
        for camera in std::mem::take(&mut self.video.cameras) {
            self.command(Command::StopVideo { stream: camera.stream });
        }
    }

    pub(crate) fn apply_camera_picker(&mut self, event: Event) {
        match event {
            Event::Cameras(devices) => {
                let Some(picker) = &self.video.camera_picker else { return };
                let first = devices.as_ref().ok().and_then(|list| {
                    // The one already chosen if it's still plugged in, else one that's off.
                    let still = |id: &CameraId| list.iter().any(|d| d.id == *id);
                    let off = list.iter().find(|d| !self.camera_on(&d.id));
                    picker
                        .selected
                        .clone()
                        .filter(still)
                        .or_else(|| off.map(|d| d.id.clone()))
                        .or_else(|| list.first().map(|d| d.id.clone()))
                });
                if let Some(picker) = &mut self.video.camera_picker {
                    picker.devices = Some(devices);
                    picker.selected = None;
                }
                if let Some(camera) = first {
                    self.pick_camera(camera);
                }
            }
            Event::CameraPreviewFailed { camera, reason } => {
                if let Some(picker) = &mut self.video.camera_picker
                    && picker.selected.as_ref() == Some(&camera)
                {
                    picker.preview_error = Some(reason);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use fireside_core::store::{Bookmark, Settings};

    use super::*;
    use crate::state::Server;
    use crate::test_support::{summary, user};

    fn id(camera: &str) -> CameraId {
        CameraId(camera.into())
    }

    /// In voice with the camera dialog open on "face", one of two cameras, and the commands sent.
    fn choosing(settings: Settings, path: std::path::PathBuf) -> (State, impl FnMut() -> Vec<Command>) {
        let mut s = State::new(summary("me"), Vec::new(), settings, None, None, Some(path));
        let mut server =
            Server::new(Bookmark { id: 1, name: "x".into(), address: "x.example".into(), fingerprint: None });
        server.session = Some(1);
        server.users = vec![fireside_proto::UserInfo { voice_channel: Some(3), ..user(1, "me") }];
        s.servers.push(server);
        s.selected = Some(0);
        let (core, mut rx) = fireside_core::CoreHandle::detached();
        s.core = Some(core);
        s.open_camera_picker();
        let devices = ["face", "desk"].map(|name| CameraDevice { id: id(name), name: name.into() });
        s.apply(Event::Cameras(Ok(devices.into())));
        (s, move || std::iter::from_fn(|| rx.try_recv().ok()).collect())
    }

    /// The switch each preview (`None`) and start of a camera (its stream) was sent with.
    fn switches(commands: Vec<Command>) -> Vec<(Option<StreamId>, Mirrored)> {
        let switch = |command| match command {
            Command::PreviewCamera(Some((_, mirrored, _))) => Some((None, mirrored)),
            Command::StartVideo { stream, mirrored, .. } => Some((Some(stream), mirrored)),
            _ => None,
        };
        commands.into_iter().filter_map(switch).collect()
    }

    #[test]
    fn flipping_a_camera_reaches_it_at_once_and_is_remembered_for_that_one() {
        let dir = crate::test_support::Scratch::new("mirrored-cameras");
        let path = dir.0.join("settings.toml");
        let (mut s, mut sent) = choosing(Settings::default(), path.clone());
        let [(None, preview)] = &switches(sent())[..] else { panic!("one preview") };
        assert!(!preview.get(), "off to begin with");

        // While choosing.
        s.toggle_camera_mirrored();
        assert!(preview.get() && s.camera_mirrored(&id("face")));
        s.turn_camera_on();
        let [(Some(1), on)] = &switches(sent())[..] else { panic!("one start") };
        assert!(on.get(), "it starts as it was in the preview");

        // While it's on, without starting it again.
        for flipped in [false, true] {
            s.toggle_camera_mirrored();
            assert_eq!(on.get(), flipped);
        }
        assert!(sent().is_empty());

        // The other one keeps its own, whichever is on.
        s.pick_camera(id("desk"));
        assert!(!switches(sent())[0].1.get());
        s.toggle_camera_mirrored();
        s.toggle_camera_mirrored();
        assert!(on.get() && !s.camera_mirrored(&id("desk")));

        // A new quality starts it again, and turning it off shows its preview.
        s.pick_camera(id("face"));
        s.set_camera_resolution(Resolution::P480);
        assert!(switches(sent()).iter().any(|(stream, mirrored)| *stream == Some(1) && mirrored.get()));
        s.turn_camera_off(&id("face"));
        let [(None, preview)] = &switches(sent())[..] else { panic!("one preview") };
        assert!(preview.get());
        s.toggle_camera_mirrored();
        assert!(!preview.get(), "the switch still reaches it");
        s.toggle_camera_mirrored();

        // The next time Fireside starts.
        let (mut s, mut sent) = choosing(Settings::load(&path).unwrap(), path);
        assert!(switches(sent())[0].1.get());
        s.turn_camera_on();
        assert!(switches(sent())[0].1.get());
        assert!(!s.camera_mirrored(&id("desk")));
    }
}
