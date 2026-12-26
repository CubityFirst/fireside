//! Cameras: the camera dialog (with a live preview) and your cameras that are on. No drawing
//! here; `ui::call` draws it.
//!
//! Each camera you turn on is its own stream ([`StreamId`] 1, 2, ... ; 0 is the screen share), so
//! you can have several on at once, up to the server's limit.

use fireside_core::video::{
    CAMERA_FRAME_RATES, CameraDevice, CameraId, Large, Resolution, RunId, SelfView, SharingStatus, VideoTarget,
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
    /// Yourself, mirrored, straight from the camera.
    pub self_view: Pixels,
    /// It's shown large, so `self_view` is sharper.
    pub large: Large,
    /// Latest numbers; `None` until the first report.
    pub status: Option<SharingStatus>,
}

impl State {
    /// Opens the camera dialog for the server you're in voice on.
    pub fn open_camera_picker(&mut self) {
        let Some(server) = self.voice_server().map(|s| s.bookmark.id) else { return };
        let selected = self.video.cameras.first().map(|c| c.device.clone());
        self.video.camera_picker =
            Some(CameraPicker { server, devices: None, selected, preview: Pixels::new(), preview_error: None });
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
        let Some(picker) = &mut self.video.camera_picker else { return };
        if picker.selected.as_ref() == Some(&camera) && (on || picker.preview_error.is_none()) {
            return;
        }
        picker.selected = Some(camera.clone());
        picker.preview_error = None;
        // A fresh picture, so the last camera's doesn't linger while this one opens.
        picker.preview = Pixels::new();
        let preview = (!on).then(|| (camera, output_to(&picker.preview)));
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
        let camera = MyCamera {
            run,
            server,
            stream,
            device: device.id,
            name: device.name,
            self_view,
            large: Large::default(),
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
            let output = output_to(&picker.preview);
            self.command(Command::PreviewCamera(Some((camera.device, output))));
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
