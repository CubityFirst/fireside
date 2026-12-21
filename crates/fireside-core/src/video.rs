//! Video in the client engine (screen shares and cameras): runs a [`Sharer`] per stream you send
//! and uploads its frames, and receives, orders and plays the streams you watch.
//!
//! - **Streams:** you send at most one screen share and a few cameras, all in your voice channel
//!   on one server. Each is a [`StreamId`] the UI picks ([`video::SCREEN_STREAM`] for the screen);
//!   everything about a stream is addressed as `(session, stream)`.
//! - **Upload:** one QUIC unidirectional stream per frame. The sharer only encodes a frame when
//!   the upload isn't backed up (see [`Uploader`]), so a slow uplink lowers the frame rate rather
//!   than adding delay.
//! - **Receive:** frames of one stream can complete out of order (each is its own QUIC stream),
//!   so [`Reorder`] puts them back in sequence. A gap that doesn't fill in time, or a frame the
//!   decoder chokes on, means waiting for a keyframe and asking the sender for one. A keyframe
//!   past a gap is jumped to straight away: the server skips to keyframes when a viewer falls
//!   behind.
//! - **Self-view:** your own cameras are shown from captured frames (see [`Preview`]), never
//!   decoded from what you send.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use fireside_proto::video::{self, Frame, Limits, ShareRequest, ShareSource, StreamId, VideoStream};
use fireside_proto::{ClientMsg, ServerMsg, SessionId};
use fireside_video::{
    CameraPreview, EncodedFrame, FrameSink, PictureSink, Player, Preview, ShareConfig, Sharer, SharerEvent,
};
use tokio::sync::mpsc;

pub use fireside_video::{
    CAMERA_FRAME_RATES, CameraDevice, CameraId, CaptureSource, FRAME_RATES, Picture, Resolution, ShareStats, SourceId,
    Thumbnail,
};

use crate::{Event, ServerId, Sink};

/// A gap in a stream's frames that hasn't filled after this is a loss: wait for a keyframe.
const GAP_TIMEOUT: Duration = Duration::from_millis(250);
/// Frames held back waiting for a gap to fill before giving up on it.
const MAX_PENDING: usize = 90;
/// A viewer asks for a keyframe at most this often.
const KEYFRAME_RETRY: Duration = Duration::from_millis(500);
/// Longest a relayed frame stream may take to arrive.
const FRAME_TIMEOUT: Duration = Duration::from_secs(3);
/// Uploads still unacknowledged after this are abandoned.
const UPLOAD_STALE: Duration = Duration::from_millis(1500);
/// Encoding pauses while the oldest unacknowledged upload is older than this (or 2 RTTs).
const UPLOAD_BACKLOG: Duration = Duration::from_millis(200);
/// How often stats events go out.
const STATS_EVERY: Duration = Duration::from_secs(1);
/// The camera picker's preview fits this box: small, so it opens fast.
const PREVIEW_SIZE: (u32, u32) = (640, 360);

/// What to send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VideoTarget {
    /// A monitor or window, with its size as listed (to plan the encoded size).
    Screen {
        source: SourceId,
        size: (u32, u32),
    },
    Camera(CameraId),
    /// A generated test picture of this size (tests, the probe and demos), sent as a camera or
    /// as a screen.
    TestPattern {
        width: u32,
        height: u32,
        camera: bool,
    },
}

impl VideoTarget {
    fn kind(&self) -> ShareSource {
        match self {
            Self::Screen { source: SourceId::Window(_), .. } => ShareSource::Window,
            Self::Screen { .. } | Self::TestPattern { camera: false, .. } => ShareSource::Screen,
            Self::Camera(_) | Self::TestPattern { camera: true, .. } => ShareSource::Camera,
        }
    }
}

/// Where decoded pictures of a watched stream go, called on the decoder thread. Return a spent
/// buffer to have it reused.
#[derive(Clone)]
pub struct VideoOutput(pub Arc<dyn Fn(Picture) -> Option<Vec<u8>> + Send + Sync>);

impl std::fmt::Debug for VideoOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("VideoOutput")
    }
}

/// One of your streams, once a second while it runs.
#[derive(Debug, Clone, PartialEq)]
pub struct SharingStatus {
    pub server: ServerId,
    pub stream: StreamId,
    pub stats: ShareStats,
    /// What the server accepted, once it has.
    pub accepted: Option<ShareRequest>,
    pub viewers: usize,
}

/// A stream you watch, once a second.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct WatchStats {
    pub width: u32,
    pub height: u32,
    /// Pictures shown per second.
    pub fps: f32,
    /// Bits per second received.
    pub bitrate: u32,
    /// Capture-to-screen delay. Only right when both clocks agree (same machine, or both synced).
    pub latency_ms: Option<f32>,
    pub frames: u64,
    pub keyframe_requests: u64,
}

// ---------------------------------------------------------------------------------------------
// Ordering

/// Puts one stream's frames back in sequence and decides when a keyframe is needed.
#[derive(Debug)]
pub(crate) struct Reorder {
    /// Sequence number expected next. `None` until the first keyframe.
    next: Option<u32>,
    /// Frames that arrived ahead of `next`.
    pending: Vec<Frame>,
    /// When the current gap opened.
    gap_since: Option<Instant>,
    /// Waiting for a keyframe: nothing can be decoded until one arrives.
    waiting_key: bool,
    last_request: Option<Instant>,
}

/// What [`Reorder`] wants done.
#[derive(Debug, Default)]
pub(crate) struct Ready {
    /// Frames to decode, in order.
    pub frames: Vec<Frame>,
    pub request_keyframe: bool,
}

/// How far `seq` is past `next`, allowing for wrapping. Negative means older.
fn ahead(seq: u32, next: u32) -> i32 {
    seq.wrapping_sub(next) as i32
}

impl Reorder {
    pub fn new() -> Self {
        Self { next: None, pending: Vec::new(), gap_since: None, waiting_key: true, last_request: None }
    }

    pub fn push(&mut self, frame: Frame, now: Instant) -> Ready {
        let mut ready = Ready::default();
        let seq = frame.header.seq;
        let offset = self.next.map(|next| ahead(seq, next));
        if frame.header.keyframe && offset.is_none_or(|a| a >= 0) {
            // A keyframe at or past where we are: (re)start from it, dropping anything older.
            self.jump(frame, &mut ready);
        } else if offset.is_some_and(|a| a < 0) {
            // Late or duplicate.
        } else if offset == Some(0) && !self.waiting_key {
            ready.frames.push(frame);
            self.next = Some(seq.wrapping_add(1));
            self.drain(&mut ready, now);
        } else {
            // Ahead of a gap, or useless until a keyframe shows up. Hold it in case the frames
            // before it (or the keyframe it follows) are still on their way.
            if !self.pending.iter().any(|f| f.header.seq == seq) {
                self.pending.push(frame);
            }
            if !self.waiting_key && self.next.is_some() {
                self.gap_since.get_or_insert(now);
            }
            if self.pending.len() > MAX_PENDING {
                self.lose();
            }
        }
        ready.request_keyframe = self.should_request(now);
        ready
    }

    /// Call regularly: a gap that didn't fill in time means waiting for a keyframe.
    pub fn tick(&mut self, now: Instant) -> Ready {
        let mut ready = Ready::default();
        if self.gap_since.is_some_and(|t| now.duration_since(t) >= GAP_TIMEOUT) {
            self.lose();
        }
        ready.request_keyframe = self.should_request(now);
        ready
    }

    /// The decoder lost track: wait for a keyframe. Returns whether to ask for one now.
    pub fn decoder_failed(&mut self, now: Instant) -> bool {
        self.waiting_key = true;
        self.pending.clear();
        self.gap_since = None;
        self.should_request(now)
    }

    fn jump(&mut self, key: Frame, ready: &mut Ready) {
        let seq = key.header.seq;
        self.pending.retain(|f| ahead(f.header.seq, seq) > 0);
        ready.frames.push(key);
        self.next = Some(seq.wrapping_add(1));
        self.waiting_key = false;
        self.gap_since = None;
        self.drain(ready, Instant::now());
    }

    /// Moves frames that are now in sequence from `pending` to `ready`.
    fn drain(&mut self, ready: &mut Ready, now: Instant) {
        let Some(mut next) = self.next else { return };
        while let Some(i) = self.pending.iter().position(|f| f.header.seq == next) {
            ready.frames.push(self.pending.swap_remove(i));
            next = next.wrapping_add(1);
        }
        self.next = Some(next);
        self.pending.retain(|f| ahead(f.header.seq, next) > 0);
        self.gap_since = if self.pending.is_empty() { None } else { Some(self.gap_since.unwrap_or(now)) };
    }

    /// Gives up on the gap and waits for a keyframe. (Held frames are never keyframes: `push`
    /// jumps to each one as it arrives.)
    fn lose(&mut self) {
        self.gap_since = None;
        self.waiting_key = true;
        self.pending.clear();
    }

    fn should_request(&mut self, now: Instant) -> bool {
        if !self.waiting_key {
            return false;
        }
        let due = self.last_request.is_none_or(|t| now.duration_since(t) >= KEYFRAME_RETRY);
        if due {
            self.last_request = Some(now);
        }
        due
    }
}

// ---------------------------------------------------------------------------------------------
// Upload

/// Sends encoded frames to the server, one stream each, and tells the sharer when to hold off.
struct Uploader {
    tx: mpsc::UnboundedSender<EncodedFrame>,
    conn: quinn::Connection,
    state: Arc<UploadState>,
}

#[derive(Default)]
struct UploadState {
    /// Frames handed over but not yet written.
    queued: AtomicU64,
    /// Send time of each frame not yet acknowledged, oldest first.
    in_flight: Mutex<VecDeque<(Instant, Arc<AtomicBool>)>>,
    /// A frame was abandoned since the sharer last asked.
    lost: AtomicBool,
}

impl FrameSink for Uploader {
    fn ready(&mut self) -> bool {
        if self.queued.load(Ordering::Relaxed) > 1 {
            return false;
        }
        let mut in_flight = self.state.in_flight.lock().unwrap();
        while in_flight.front().is_some_and(|(_, done)| done.load(Ordering::Relaxed)) {
            in_flight.pop_front();
        }
        let backlog = UPLOAD_BACKLOG.max(self.conn.rtt() * 2);
        in_flight.front().is_none_or(|(sent, _)| sent.elapsed() < backlog)
    }

    fn send(&mut self, frame: EncodedFrame) {
        self.queued.fetch_add(1, Ordering::Relaxed);
        let _ = self.tx.send(frame);
    }

    fn take_lost(&mut self) -> bool {
        self.lost.swap(false, Ordering::Relaxed)
    }
}

impl std::ops::Deref for Uploader {
    type Target = UploadState;
    fn deref(&self) -> &UploadState {
        &self.state
    }
}

impl Uploader {
    fn start(conn: quinn::Connection, runtime: &tokio::runtime::Handle) -> Self {
        let (tx, mut rx) = mpsc::unbounded_channel::<EncodedFrame>();
        let state = Arc::new(UploadState::default());
        runtime.spawn({
            let (conn, state) = (conn.clone(), state.clone());
            async move {
                while let Some(frame) = rx.recv().await {
                    state.queued.fetch_sub(1, Ordering::Relaxed);
                    // A server that stops granting streams mustn't pin this task forever.
                    let mut send = match tokio::time::timeout(UPLOAD_STALE, conn.open_uni()).await {
                        Ok(Ok(send)) => send,
                        Ok(Err(_)) => break,
                        Err(_) => {
                            state.lost.store(true, Ordering::Relaxed);
                            continue;
                        }
                    };
                    // Below the control stream.
                    let _ = send.set_priority(-1);
                    let prefix = video::outgoing_prefix(&frame.header);
                    let ok = send.write_all(&prefix).await.is_ok()
                        && send.write_all(&frame.data).await.is_ok()
                        && send.finish().is_ok();
                    if !ok {
                        state.lost.store(true, Ordering::Relaxed);
                        continue;
                    }
                    let done = Arc::new(AtomicBool::new(false));
                    state.in_flight.lock().unwrap().push_back((Instant::now(), done.clone()));
                    let state = state.clone();
                    tokio::spawn(async move {
                        // Anything but a full acknowledgement (`Ok(None)`) lost the frame.
                        if !matches!(tokio::time::timeout(UPLOAD_STALE, send.stopped()).await, Ok(Ok(None))) {
                            let _ = send.reset(0u32.into());
                            state.lost.store(true, Ordering::Relaxed);
                        }
                        done.store(true, Ordering::Relaxed);
                    });
                }
            }
        });
        Self { tx, conn, state }
    }
}

// ---------------------------------------------------------------------------------------------
// State

/// One stream you're watching.
struct Watch {
    reorder: Reorder,
    player: Player,
    counters: Arc<WatchCounters>,
}

#[derive(Default)]
struct WatchCounters {
    frames: AtomicU64,
    bytes: AtomicU64,
    shown: AtomicU64,
    width: AtomicU64,
    height: AtomicU64,
    /// Latest capture-to-screen delay in microseconds, plus one (0 = unknown).
    latency_us: AtomicU64,
    keyframe_requests: AtomicU64,
    /// The decoder asked for a keyframe; handled on the next tick.
    decoder_failed: AtomicBool,
}

/// A stream, as `(sender, stream id)`.
type Key = (SessionId, StreamId);

struct ServerVideo {
    conn: quinn::Connection,
    /// Our session on this server.
    session: SessionId,
    /// Control messages on this connection.
    control: mpsc::UnboundedSender<ClientMsg>,
    limits: Option<Limits>,
    streams: Vec<VideoStream>,
    watching: HashMap<Key, Watch>,
}

/// One stream you send.
struct ActiveStream {
    server: ServerId,
    sharer: Sharer,
    request: ShareRequest,
    accepted: Option<ShareRequest>,
}

/// The camera picker's preview of a camera that isn't on.
struct ActivePreview {
    camera: CameraId,
    _preview: CameraPreview,
}

/// The video side of the engine.
pub(crate) struct Video {
    servers: Mutex<HashMap<ServerId, ServerVideo>>,
    streams: Mutex<HashMap<StreamId, ActiveStream>>,
    preview: Mutex<Option<ActivePreview>>,
    sink: Sink,
    /// Starting, stopping, watching and unwatching block (capture setup, joining threads), so
    /// they run on one worker, in the order they were asked for.
    jobs: std::sync::mpsc::Sender<Box<dyn FnOnce() + Send>>,
}

impl Video {
    pub fn new(sink: Sink) -> Arc<Self> {
        let (jobs, queue) = std::sync::mpsc::channel::<Box<dyn FnOnce() + Send>>();
        let runtime = tokio::runtime::Handle::current();
        std::thread::Builder::new()
            .name("fireside-video".into())
            .spawn(move || {
                let _runtime = runtime.enter();
                for job in queue {
                    job();
                }
            })
            .expect("spawn video thread");
        let video = Arc::new(Self {
            servers: Mutex::default(),
            streams: Mutex::default(),
            preview: Mutex::default(),
            sink,
            jobs,
        });
        // One ticker for gap timeouts and stats; it ends with the engine.
        let weak = Arc::downgrade(&video);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(50));
            let mut last_stats = Instant::now();
            let mut snapshots: HashMap<(ServerId, Key), (u64, u64)> = HashMap::new();
            loop {
                tick.tick().await;
                let Some(video) = weak.upgrade() else { break };
                video.tick(Instant::now());
                if last_stats.elapsed() >= STATS_EVERY {
                    let secs = last_stats.elapsed().as_secs_f32();
                    last_stats = Instant::now();
                    video.report(secs, &mut snapshots);
                }
            }
        });
        video
    }

    /// Runs `job` on the video worker, after everything queued before it.
    pub fn in_order(&self, job: impl FnOnce() + Send + 'static) {
        let _ = self.jobs.send(Box::new(job));
    }

    /// A connection was established. Dropping the guard unregisters it.
    pub fn connected(
        self: &Arc<Self>,
        server: ServerId,
        conn: quinn::Connection,
        session: SessionId,
        control: mpsc::UnboundedSender<ClientMsg>,
    ) -> VideoGuard {
        let id = conn.stable_id();
        let entry = ServerVideo { conn, session, control, limits: None, streams: Vec::new(), watching: HashMap::new() };
        self.servers.lock().unwrap().insert(server, entry);
        VideoGuard { video: self.clone(), server, conn: id }
    }

    fn disconnected(&self, server: ServerId, conn: usize) {
        {
            let mut servers = self.servers.lock().unwrap();
            if servers.get(&server).is_none_or(|s| s.conn.stable_id() != conn) {
                return;
            }
            servers.remove(&server);
        }
        let ids: Vec<StreamId> =
            self.streams.lock().unwrap().iter().filter(|(_, st)| st.server == server).map(|(&id, _)| id).collect();
        for stream in ids {
            self.end_stream_on(server, stream, Some("disconnected from the server".into()));
        }
    }

    /// Watches control messages for anything about video.
    pub fn message(&self, server: ServerId, msg: &ServerMsg) {
        match msg {
            ServerMsg::VideoLimits(limits) => {
                if let Some(s) = self.servers.lock().unwrap().get_mut(&server) {
                    s.limits = Some(*limits);
                }
            }
            ServerMsg::VideoStreams(list) => {
                let mut servers = self.servers.lock().unwrap();
                let Some(s) = servers.get_mut(&server) else { return };
                s.streams = list.clone();
                // Streams that ended take their players with them.
                s.watching.retain(|key, _| list.iter().any(|st| (st.session, st.stream) == *key));
            }
            ServerMsg::VideoAccepted { stream, request, limits } => {
                let mut streams = self.streams.lock().unwrap();
                if let Some(active) = streams.get_mut(stream).filter(|st| st.server == server) {
                    active.accepted = Some(*request);
                    let mut config = active.sharer.config();
                    config.limits = *limits;
                    config.fps = request.fps;
                    active.sharer.set_config(config);
                }
            }
            ServerMsg::KeyframeRequested { stream } => {
                if let Some(active) = self.streams.lock().unwrap().get(stream).filter(|st| st.server == server) {
                    active.sharer.request_keyframe();
                }
            }
            ServerMsg::VideoStopped { stream, reason } => self.end_stream_on(server, *stream, Some(reason.clone())),
            _ => {}
        }
    }

    // -----------------------------------------------------------------------------------------
    // Sending

    /// Starts sending `target` as `stream` on `server`, replacing whatever that stream showed.
    /// Streams on other servers end: you can only be in voice on one.
    pub fn start(
        self: &Arc<Self>,
        server: ServerId,
        stream: StreamId,
        target: VideoTarget,
        fps: u32,
        resolution: Resolution,
        preview: Option<VideoOutput>,
    ) -> Result<(), String> {
        let elsewhere: Vec<(ServerId, StreamId)> = self
            .streams
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, st)| st.server != server)
            .map(|(&id, st)| (st.server, id))
            .collect();
        for (other, id) in elsewhere {
            self.end_stream_on(other, id, Some("you started video on another server".into()));
        }
        // Replacing a stream: the UI already shows the new one.
        self.end_own(stream, Some(server));
        // The picker's preview holds the camera; let go of it first.
        if let VideoTarget::Camera(camera) = &target {
            let mut preview = self.preview.lock().unwrap();
            if preview.as_ref().is_some_and(|p| p.camera == *camera) {
                *preview = None;
            }
        }
        let kind = target.kind();
        let (conn, control, limits) = {
            let servers = self.servers.lock().unwrap();
            let s = servers.get(&server).ok_or("not connected to that server")?;
            (s.conn.clone(), s.control.clone(), s.limits.unwrap_or_default().for_source(kind))
        };
        let config = ShareConfig { fps: fps.clamp(1, limits.max_fps.max(1)), resolution, limits };
        let planned = match &target {
            VideoTarget::Screen { size, .. } => *size,
            VideoTarget::Camera(_) => fireside_video::camera_size(resolution, &limits),
            VideoTarget::TestPattern { width, height, .. } => (*width, *height),
        };
        let (width, height) = fireside_video::output_size(planned.0, planned.1, resolution, &limits);
        let request = ShareRequest { source: kind, width, height, fps: config.fps };
        let conn_id = conn.stable_id();
        let uploader = Uploader::start(conn, &tokio::runtime::Handle::current());
        let on_event = {
            let (video, control) = (Arc::downgrade(self), control.clone());
            move |event: SharerEvent| {
                let Some(video) = video.upgrade() else { return };
                match event {
                    SharerEvent::Resized { width, height } => {
                        let request = {
                            let mut streams = video.streams.lock().unwrap();
                            let Some(active) = streams.get_mut(&stream).filter(|st| st.server == server) else {
                                return;
                            };
                            if (active.request.width, active.request.height) == (width, height) {
                                return;
                            }
                            active.request.width = width;
                            active.request.height = height;
                            active.request
                        };
                        let _ = control.send(ClientMsg::StartVideo { stream, request });
                    }
                    // Not from this thread: stopping joins the share thread we're on.
                    SharerEvent::Ended(reason) => {
                        std::thread::spawn(move || video.end_stream_on(server, stream, Some(reason)));
                    }
                }
            }
        };
        let sharer = match &target {
            VideoTarget::Screen { source, .. } => Sharer::capture(stream, *source, config, uploader, on_event)?,
            VideoTarget::Camera(camera) => Sharer::camera(stream, camera, config, uploader, on_event)?,
            VideoTarget::TestPattern { width, height, .. } => {
                Sharer::test_pattern(stream, *width, *height, config, uploader, on_event)
            }
        };
        if let Some(output) = preview {
            sharer.set_preview(Some(Preview::new(kind.is_camera(), move |p| (output.0)(p))));
        }
        // Registered before asking, so the server's answer always finds it.
        self.streams.lock().unwrap().insert(stream, ActiveStream { server, sharer, request, accepted: None });
        let _ = control.send(ClientMsg::StartVideo { stream, request });
        // Disconnected (or reconnected) while the capture started: nothing would end it otherwise.
        let live = self.servers.lock().unwrap().get(&server).is_some_and(|s| s.conn.stable_id() == conn_id);
        if !live {
            self.end_stream_on(server, stream, Some("disconnected from the server".into()));
        }
        Ok(())
    }

    /// Stops one of your streams, if it's running, and tells its server.
    pub fn stop(&self, stream: StreamId) {
        self.end_own(stream, None);
    }

    /// Stops a stream and tells its server; reports it ended unless it's being replaced on
    /// `replacing`.
    fn end_own(&self, stream: StreamId, replacing: Option<ServerId>) {
        let Some(active) = self.streams.lock().unwrap().remove(&stream) else { return };
        if let Some(s) = self.servers.lock().unwrap().get(&active.server) {
            let _ = s.control.send(ClientMsg::StopVideo { stream });
        }
        let server = active.server;
        drop(active);
        if replacing != Some(server) {
            (self.sink)(Event::VideoEnded { server, stream, reason: None });
        }
    }

    /// Ends a stream on `server` without asking it (it already knows, or is gone).
    fn end_stream_on(&self, server: ServerId, stream: StreamId, reason: Option<String>) {
        let active = {
            let mut streams = self.streams.lock().unwrap();
            if streams.get(&stream).is_none_or(|st| st.server != server) {
                return;
            }
            streams.remove(&stream)
        };
        if let Some(active) = active {
            if let Some(s) = self.servers.lock().unwrap().get(&server) {
                let _ = s.control.send(ClientMsg::StopVideo { stream });
            }
            drop(active);
        }
        (self.sink)(Event::VideoEnded { server, stream, reason });
    }

    /// Shows a camera that isn't on (the camera picker), or turns the preview off with `None`.
    pub fn preview(&self, camera: Option<(CameraId, VideoOutput)>) {
        // Let go of the old camera before opening the next.
        drop(self.preview.lock().unwrap().take());
        let Some((camera, output)) = camera else { return };
        let preview = Preview::new(true, {
            let (sink, camera) = (self.sink.clone(), camera.clone());
            let mut started = false;
            move |p| {
                let spent = (output.0)(p);
                if !std::mem::replace(&mut started, true) {
                    sink(Event::CameraPreviewStarted { camera: camera.clone() });
                }
                spent
            }
        });
        let on_closed = {
            let (sink, camera) = (self.sink.clone(), camera.clone());
            move || {
                let reason = "the camera stopped (unplugged, or taken by another app)".to_owned();
                sink(Event::CameraPreviewFailed { camera, reason })
            }
        };
        match CameraPreview::start(&camera, PREVIEW_SIZE.0, PREVIEW_SIZE.1, 30, preview, on_closed) {
            Ok(running) => *self.preview.lock().unwrap() = Some(ActivePreview { camera, _preview: running }),
            Err(reason) => (self.sink)(Event::CameraPreviewFailed { camera, reason }),
        }
    }

    // -----------------------------------------------------------------------------------------
    // Watching

    pub fn watch(&self, server: ServerId, key: Key, output: VideoOutput) {
        let mut servers = self.servers.lock().unwrap();
        let Some(s) = servers.get_mut(&server) else { return };
        let counters = Arc::new(WatchCounters::default());
        let player = Player::new(Output { output, counters: counters.clone() });
        s.watching.insert(key, Watch { reorder: Reorder::new(), player, counters });
        let _ = s.control.send(ClientMsg::WatchVideo { session: key.0, stream: key.1 });
    }

    pub fn unwatch(&self, server: ServerId, key: Key) {
        let watch = {
            let mut servers = self.servers.lock().unwrap();
            let Some(s) = servers.get_mut(&server) else { return };
            let _ = s.control.send(ClientMsg::UnwatchVideo { session: key.0, stream: key.1 });
            s.watching.remove(&key)
        };
        // Joins the decoder thread; outside the lock.
        drop(watch);
    }

    /// A relayed frame arrived.
    fn frame(&self, server: ServerId, sender: SessionId, frame: Frame) {
        let now = Instant::now();
        let key = (sender, frame.header.stream);
        let mut servers = self.servers.lock().unwrap();
        let Some(s) = servers.get_mut(&server) else { return };
        let Some(w) = s.watching.get_mut(&key) else { return };
        w.counters.frames.fetch_add(1, Ordering::Relaxed);
        w.counters.bytes.fetch_add(frame.payload.len() as u64, Ordering::Relaxed);
        let ready = w.reorder.push(frame, now);
        for f in ready.frames {
            w.player.push(f.payload, f.header.keyframe, f.header.captured_us);
        }
        if ready.request_keyframe {
            w.counters.keyframe_requests.fetch_add(1, Ordering::Relaxed);
            let _ = s.control.send(ClientMsg::RequestKeyframe { session: key.0, stream: key.1 });
        }
    }

    fn tick(&self, now: Instant) {
        let mut servers = self.servers.lock().unwrap();
        for s in servers.values_mut() {
            for (&(session, stream), w) in s.watching.iter_mut() {
                let failed = w.counters.decoder_failed.swap(false, Ordering::Relaxed);
                let request = if failed {
                    w.reorder.decoder_failed(now)
                } else {
                    let ready = w.reorder.tick(now);
                    for f in ready.frames {
                        w.player.push(f.payload, f.header.keyframe, f.header.captured_us);
                    }
                    ready.request_keyframe
                };
                if request {
                    w.counters.keyframe_requests.fetch_add(1, Ordering::Relaxed);
                    let _ = s.control.send(ClientMsg::RequestKeyframe { session, stream });
                }
            }
        }
    }

    fn report(&self, secs: f32, snapshots: &mut HashMap<(ServerId, Key), (u64, u64)>) {
        let mut events = Vec::new();
        {
            let servers = self.servers.lock().unwrap();
            let mut seen = Vec::new();
            for (&server, s) in servers.iter() {
                for (&key, w) in &s.watching {
                    let c = &w.counters;
                    let (bytes, shown) = (c.bytes.load(Ordering::Relaxed), c.shown.load(Ordering::Relaxed));
                    let (b0, s0) = snapshots.insert((server, key), (bytes, shown)).unwrap_or((0, 0));
                    let latency = c.latency_us.load(Ordering::Relaxed);
                    let stats = WatchStats {
                        width: c.width.load(Ordering::Relaxed) as u32,
                        height: c.height.load(Ordering::Relaxed) as u32,
                        fps: shown.saturating_sub(s0) as f32 / secs,
                        bitrate: (bytes.saturating_sub(b0) as f32 * 8.0 / secs) as u32,
                        latency_ms: (latency > 0).then(|| (latency - 1) as f32 / 1000.0),
                        frames: c.frames.load(Ordering::Relaxed),
                        keyframe_requests: c.keyframe_requests.load(Ordering::Relaxed),
                    };
                    seen.push((server, key));
                    events.push(Event::WatchStats { server, session: key.0, stream: key.1, stats });
                }
            }
            snapshots.retain(|k, _| seen.contains(k));
            for (&stream, active) in self.streams.lock().unwrap().iter() {
                let viewers = servers
                    .get(&active.server)
                    .and_then(|s| s.streams.iter().find(|st| st.session == s.session && st.stream == stream))
                    .map_or(0, |st| st.viewers.len());
                events.push(Event::Sharing(SharingStatus {
                    server: active.server,
                    stream,
                    stats: active.sharer.stats(),
                    accepted: active.accepted,
                    viewers,
                }));
            }
        }
        for event in events {
            (self.sink)(event);
        }
    }
}

/// Unregisters a connection when dropped.
pub(crate) struct VideoGuard {
    video: Arc<Video>,
    server: ServerId,
    conn: usize,
}

impl Drop for VideoGuard {
    fn drop(&mut self) {
        let video = self.video.clone();
        let (server, conn) = (self.server, self.conn);
        // Dropping players and sharers joins their threads: not on the async runtime.
        std::thread::spawn(move || video.disconnected(server, conn));
    }
}

/// Feeds a watched stream's pictures to the UI and counts them.
struct Output {
    output: VideoOutput,
    counters: Arc<WatchCounters>,
}

impl PictureSink for Output {
    fn show(&mut self, picture: Picture) -> Option<Vec<u8>> {
        let c = &self.counters;
        c.shown.fetch_add(1, Ordering::Relaxed);
        c.width.store(picture.width as u64, Ordering::Relaxed);
        c.height.store(picture.height as u64, Ordering::Relaxed);
        let now = fireside_video::capture::now_us();
        if picture.captured_us > 0 && now >= picture.captured_us {
            c.latency_us.store(now - picture.captured_us + 1, Ordering::Relaxed);
        }
        (self.output.0)(picture)
    }

    fn need_keyframe(&mut self) {
        self.counters.decoder_failed.store(true, Ordering::Relaxed);
    }
}

/// Reads relayed frame streams for the life of a connection.
pub(crate) async fn receive(conn: quinn::Connection, video: Arc<Video>, server: ServerId) {
    while let Ok(mut recv) = conn.accept_uni().await {
        let video = video.clone();
        tokio::spawn(async move {
            match tokio::time::timeout(FRAME_TIMEOUT, video::read_relayed(&mut recv)).await {
                Ok(Ok((sender, frame))) => video.frame(server, sender, frame),
                Ok(Err(e)) => tracing::debug!("dropped a video stream: {e}"),
                Err(_) => {
                    let _ = recv.stop(0u32.into());
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use fireside_proto::video::FrameHeader;

    use super::*;

    fn frame(seq: u32, keyframe: bool) -> Frame {
        Frame {
            header: FrameHeader { keyframe, stream: 0, seq, captured_us: 0, width: 64, height: 64 },
            payload: vec![seq as u8],
        }
    }

    fn seqs(ready: &Ready) -> Vec<u32> {
        ready.frames.iter().map(|f| f.header.seq).collect()
    }

    #[test]
    fn waits_for_a_keyframe_then_plays_in_order() {
        let t = Instant::now();
        let mut r = Reorder::new();
        assert!(seqs(&r.push(frame(3, false), t)).is_empty());
        assert_eq!(seqs(&r.push(frame(4, true), t)), vec![4]);
        assert_eq!(seqs(&r.push(frame(5, false), t)), vec![5]);
        // Late and duplicate frames are dropped.
        assert!(seqs(&r.push(frame(5, false), t)).is_empty());
        assert!(seqs(&r.push(frame(2, false), t)).is_empty());
    }

    #[test]
    fn out_of_order_frames_are_put_back_in_sequence() {
        let t = Instant::now();
        let mut r = Reorder::new();
        r.push(frame(10, true), t);
        assert!(seqs(&r.push(frame(12, false), t)).is_empty());
        assert!(seqs(&r.push(frame(13, false), t)).is_empty());
        let ready = r.push(frame(11, false), t);
        assert_eq!(seqs(&ready), vec![11, 12, 13]);
        assert!(!ready.request_keyframe);
        assert!(!r.tick(t + GAP_TIMEOUT * 2).request_keyframe, "no gap left, nothing to ask for");
    }

    #[test]
    fn a_gap_that_never_fills_asks_for_a_keyframe() {
        let t = Instant::now();
        let mut r = Reorder::new();
        r.push(frame(0, true), t);
        r.push(frame(2, false), t);
        assert!(!r.tick(t + GAP_TIMEOUT / 2).request_keyframe);
        assert!(r.tick(t + GAP_TIMEOUT).request_keyframe, "gap timed out without a keyframe request");
        // Asked once, then not again until the retry interval passes.
        assert!(!r.tick(t + GAP_TIMEOUT + Duration::from_millis(10)).request_keyframe);
        assert!(r.tick(t + GAP_TIMEOUT + KEYFRAME_RETRY).request_keyframe);
        // P-frames are useless now; the keyframe resumes playback.
        assert!(seqs(&r.push(frame(3, false), t + GAP_TIMEOUT)).is_empty());
        assert_eq!(seqs(&r.push(frame(9, true), t + GAP_TIMEOUT)), vec![9]);
        assert_eq!(seqs(&r.push(frame(10, false), t + GAP_TIMEOUT)), vec![10]);
    }

    #[test]
    fn a_keyframe_past_a_gap_is_jumped_to() {
        // The server skipped frames for a slow viewer and resumed at a keyframe.
        let t = Instant::now();
        let mut r = Reorder::new();
        r.push(frame(0, true), t);
        r.push(frame(1, false), t);
        let ready = r.push(frame(40, true), t);
        assert_eq!(seqs(&ready), vec![40]);
        assert!(!ready.request_keyframe);
        assert!(!r.tick(t + GAP_TIMEOUT * 3).request_keyframe);
    }

    #[test]
    fn frames_after_a_late_keyframe_are_kept() {
        let t = Instant::now();
        let mut r = Reorder::new();
        r.push(frame(100, true), t);
        // 102 and 103 overtake 101.
        r.push(frame(102, false), t);
        r.push(frame(103, false), t);
        assert_eq!(seqs(&r.push(frame(101, false), t)), vec![101, 102, 103]);
        // Sequence numbers wrap.
        let mut r = Reorder::new();
        r.push(frame(u32::MAX, true), t);
        assert_eq!(seqs(&r.push(frame(0, false), t)), vec![0]);
    }

    #[test]
    fn decoder_failure_waits_for_the_next_keyframe() {
        let t = Instant::now();
        let mut r = Reorder::new();
        r.push(frame(0, true), t);
        assert!(r.decoder_failed(t));
        assert!(seqs(&r.push(frame(1, false), t)).is_empty());
        assert_eq!(seqs(&r.push(frame(2, true), t)), vec![2]);
    }
}
