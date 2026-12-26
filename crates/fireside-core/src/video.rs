//! Video in the client engine (screen shares and cameras): runs a [`Sharer`] per stream you send
//! and uploads its frames, and receives, orders and plays the streams you watch.
//!
//! - **Streams:** you send at most one screen share and a few cameras, all in your voice channel
//!   on one server. Each is a [`StreamId`] the UI picks ([`video::SCREEN_STREAM`] for the screen);
//!   everything about a stream is addressed as `(session, stream)`.
//! - **Upload:** one QUIC unidirectional stream per frame. The sharer only encodes a frame when
//!   the upload isn't backed up, and at a bitrate the connection has room for (see [`Uplink`]), so
//!   a slow uplink costs quality and frames rather than adding delay. While the server says nobody
//!   watches a stream, nothing is encoded or uploaded for it (see [`Sharer::set_watched`]).
//! - **Receive:** frames of one stream can complete out of order (each is its own QUIC stream),
//!   so [`Reorder`] puts them back in sequence. A gap that doesn't fill in time, or a frame the
//!   decoder chokes on, means waiting for a keyframe and asking the sender for one. A keyframe
//!   past a gap is jumped to straight away: the server skips to keyframes when a viewer falls
//!   behind.
//! - **Sound:** a shared window can come with its application's sound (see
//!   [`fireside_audio::app_sound`]), if you asked for it when you started and the server accepted
//!   it. It's captured only while the server says someone watches, and goes in datagrams beside
//!   voice.
//!   Sound you receive is played in step with its pictures (see [`fireside_audio::stream_sound`]).
//! - **Self-view:** your own cameras are shown from captured frames (see [`Preview`]) and your own
//!   screen share from the frames given to the encoder (see [`SharePreview`]), never decoded from
//!   what you send or asked of the server.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use fireside_audio::app_sound::{AppSound, AppSoundSource, AppSoundState};
use fireside_audio::stream_sound::{StreamSound, StreamSounds};
use fireside_net::VoiceLink;
use fireside_proto::stream_sound::{self, SoundPacket};
use fireside_proto::video::{self, Codec, Frame, Limits, ShareRequest, ShareSource, StreamId, VideoStream};
use fireside_proto::{ClientMsg, ServerMsg, SessionId};
use fireside_video::{
    Av1Viewers, CameraPreview, EncodedFrame, FrameSink, PictureSink, Player, Preview, ShareConfig, SharePreview,
    Sharer, SharerEvent,
};
use tokio::sync::mpsc;

pub use fireside_video::{
    CAMERA_FRAME_RATES, CameraDevice, CameraId, CaptureSource, FRAME_RATES, HARDWARE_VIDEO, Large, Mirrored,
    Resolution, ShareStats, SourceId, Thumbnail, set_hardware_decoding, set_hardware_encoding,
};

pub use fireside_audio::stream_sound::SoundStats;

pub use crate::watch::{Picture, VideoOutput, WatchStats};

use crate::store::LocalUser;
use crate::uplink::Uplink;
use crate::voice::local_user;
use crate::watch::{FRAME_TIMEOUT, Key, Reorder, STATS_EVERY};
use crate::{Event, ServerId, Sink};

/// Uploads still unacknowledged after this are abandoned.
const UPLOAD_STALE: Duration = Duration::from_millis(1500);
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

    /// What its sound would be. A monitor has none: that would be everything playing.
    fn sound(&self) -> Option<AppSoundSource> {
        match *self {
            Self::Screen { source: SourceId::Window(window), .. } => Some(AppSoundSource::Window(window)),
            Self::TestPattern { camera: false, .. } => Some(AppSoundSource::Tone),
            _ => None,
        }
    }
}

/// Whether the sound of the application behind a window can be shared right now, or why not.
/// Takes a few milliseconds.
pub fn check_sound(source: SourceId) -> Result<(), String> {
    match source {
        SourceId::Window(window) => fireside_audio::app_sound::check(window),
        SourceId::Monitor(_) => Err("choose a window to share its application's sound".into()),
    }
}

/// The sound of one of your streams.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ShareSound {
    /// You didn't ask for it, or turned it off.
    #[default]
    Off,
    Starting,
    /// It's ready, and is captured once someone could hear it.
    Waiting,
    /// It's being sent. `quiet` while the application plays nothing.
    On {
        quiet: bool,
    },
    /// You asked for it, but there is none, and why.
    Failed(String),
}

/// Where copies of one of your own streams go, and how sharp they need to be.
#[derive(Debug, Clone)]
pub struct SelfView {
    pub output: VideoOutput,
    pub large: Large,
}

/// One start of one of your streams, picked by whoever sends [`Command::StartVideo`]. Stream ids
/// are reused by whatever replaces a stream; these never are, so late news about an earlier start
/// can't be taken for the one running now.
///
/// [`Command::StartVideo`]: crate::Command::StartVideo
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RunId(u64);

impl RunId {
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

/// One of your streams, once a second while it runs.
#[derive(Debug, Clone, PartialEq)]
pub struct SharingStatus {
    pub run: RunId,
    pub stream: StreamId,
    pub stats: ShareStats,
    pub viewers: usize,
    pub sound: ShareSound,
}

// ---------------------------------------------------------------------------------------------
// Upload

/// Sends encoded frames to the server, one stream each, and tells the sharer when to hold off.
struct Uploader {
    tx: mpsc::UnboundedSender<EncodedFrame>,
    link: VoiceLink,
    /// What it's called on the uplink.
    member: u32,
    state: Arc<UploadState>,
}

struct UploadState {
    /// Shared with the other streams on this connection.
    uplink: Arc<Mutex<Uplink>>,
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
        let oldest = {
            let mut in_flight = self.state.in_flight.lock().unwrap();
            while in_flight.front().is_some_and(|(_, done)| done.load(Ordering::Relaxed)) {
                in_flight.pop_front();
            }
            in_flight.front().map(|(sent, _)| sent.elapsed())
        };
        let mut uplink = self.uplink.lock().unwrap();
        let ready = uplink.ready(self.member, self.link.conn().rtt(), oldest, Instant::now());
        if !ready && uplink.measuring() {
            // Too short for a voice packet, so the server ignores it. Its acknowledgement is enough.
            self.link.send(vec![0].into());
        }
        ready
    }

    fn send(&mut self, frame: EncodedFrame) {
        self.queued.fetch_add(1, Ordering::Relaxed);
        let _ = self.tx.send(frame);
    }

    fn bitrate(&mut self, wanted: u32) -> u32 {
        self.uplink.lock().unwrap().bitrate(self.member, wanted)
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

impl Drop for Uploader {
    fn drop(&mut self) {
        self.uplink.lock().unwrap().leave(self.member);
    }
}

impl Uploader {
    fn start(link: VoiceLink, uplink: Arc<Mutex<Uplink>>, runtime: &tokio::runtime::Handle) -> Self {
        let (tx, mut rx) = mpsc::unbounded_channel::<EncodedFrame>();
        let member = uplink.lock().unwrap().join();
        let state = Arc::new(UploadState {
            uplink,
            queued: AtomicU64::new(0),
            in_flight: Mutex::default(),
            lost: AtomicBool::new(false),
        });
        runtime.spawn({
            let (conn, state) = (link.conn().clone(), state.clone());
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
                    let bytes = prefix.len() + frame.data.len();
                    let done = Arc::new(AtomicBool::new(false));
                    state.uplink.lock().unwrap().sent(member, bytes, Instant::now());
                    state.in_flight.lock().unwrap().push_back((Instant::now(), done.clone()));
                    let state = state.clone();
                    tokio::spawn(async move {
                        // Anything but a full acknowledgement (`Ok(None)`) lost the frame.
                        let arrived = matches!(tokio::time::timeout(UPLOAD_STALE, send.stopped()).await, Ok(Ok(None)));
                        if !arrived {
                            let _ = send.reset(0u32.into());
                            state.lost.store(true, Ordering::Relaxed);
                        }
                        state.uplink.lock().unwrap().done(if arrived { bytes } else { 0 }, Instant::now());
                        done.store(true, Ordering::Relaxed);
                    });
                }
            }
        });
        Self { tx, link, member, state }
    }
}

// ---------------------------------------------------------------------------------------------
// State

/// One stream you're watching.
struct Watch {
    reorder: Reorder,
    player: Player,
    /// The server knows that `player` plays AV1.
    said_av1: bool,
    counters: Arc<WatchCounters>,
    sound: Option<Arc<StreamSound>>,
}

impl Watch {
    /// Decodes and shows frames, once their sound has caught up.
    fn play(&self, frames: Vec<Frame>) {
        for f in frames {
            let hold = self.sound.as_ref().map_or(Duration::ZERO, |s| s.hold());
            self.counters.av1.store(f.header.codec == Codec::Av1, Ordering::Relaxed);
            self.player.push_later(f.payload, f.header.codec, f.header.keyframe, f.header.captured_us, hold);
        }
    }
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
    av1: AtomicBool,
    /// The decoder asked for a keyframe; handled on the next tick.
    decoder_failed: AtomicBool,
}

struct ServerVideo {
    link: VoiceLink,
    /// Our session on this server.
    session: SessionId,
    /// Control messages on this connection.
    control: mpsc::UnboundedSender<ClientMsg>,
    /// What your streams share of this connection.
    uplink: Arc<Mutex<Uplink>>,
    limits: Option<Limits>,
    streams: Vec<VideoStream>,
    watching: HashMap<Key, Watch>,
}

/// One stream you send.
struct ActiveStream {
    run: RunId,
    server: ServerId,
    /// The connection it's sent on ([`quinn::Connection::stable_id`]), and its control messages.
    conn: usize,
    control: mpsc::UnboundedSender<ClientMsg>,
    /// Before `sharer`, so it's dropped first: a capture can take seconds to close on a busy
    /// machine, and the sound mustn't carry on meanwhile.
    sound: OwnSound,
    /// Whether anyone may be watching, for the sound. Unlike the picture (see [`Sharer::set_watched`]),
    /// which starts with a frame for whoever comes, that waits until the server has said so.
    watched: Arc<AtomicBool>,
    sharer: Sharer,
    request: ShareRequest,
    accepted: Option<ShareRequest>,
    /// Its AV1 encoder failed.
    av1_failed: bool,
}

/// The sound of a stream you send.
enum OwnSound {
    Off,
    /// Asked for; starts once the server accepts it.
    Asked(Box<dyn FnOnce() -> AppSound + Send>),
    Running(AppSound),
    /// The server accepted the stream without it.
    Refused,
}

impl OwnSound {
    fn status(&self) -> ShareSound {
        match self {
            Self::Off => ShareSound::Off,
            Self::Asked(_) => ShareSound::Starting,
            Self::Refused => ShareSound::Failed("you aren't allowed to send sound in this channel".into()),
            Self::Running(sound) => match sound.state() {
                AppSoundState::Starting => ShareSound::Starting,
                AppSoundState::Waiting => ShareSound::Waiting,
                AppSoundState::On { quiet } => ShareSound::On { quiet },
                AppSoundState::Failed(why) => ShareSound::Failed(why),
            },
        }
    }

    /// The server's answer. Returns what to drop, which joins a thread.
    fn accepted(&mut self, on: bool) -> Option<Self> {
        match std::mem::replace(self, Self::Refused) {
            Self::Asked(start) if on => *self = Self::Running(start()),
            Self::Running(sound) if !on => return Some(Self::Running(sound)),
            Self::Asked(_) => {}
            same => *self = same,
        }
        None
    }
}

/// The camera picker's preview of a camera that isn't on.
struct ActivePreview {
    camera: CameraId,
    _preview: CameraPreview,
}

/// What you last asked of one of your streams. Known at once, while the worker may still be opening
/// a camera for an earlier one.
struct Wanted {
    /// The run it's to show, or `None` once you stopped it.
    run: Option<RunId>,
    /// You turned that run's sound off.
    silent: bool,
}

/// The video side of the engine.
pub(crate) struct Video {
    servers: Mutex<HashMap<ServerId, ServerVideo>>,
    streams: Mutex<HashMap<StreamId, ActiveStream>>,
    wanted: Mutex<HashMap<StreamId, Wanted>>,
    preview: Mutex<Option<ActivePreview>>,
    sink: Sink,
    /// Where the sounds of streams you watch play.
    sounds: StreamSounds,
    /// Whether the server passes on the sound you send (see [`crate::voice::Voice::passed_on`]).
    passed_on: Arc<AtomicBool>,
    /// Starting, stopping, watching and unwatching block (capture setup, joining threads), so
    /// they run on one worker, in the order they were asked for.
    jobs: std::sync::mpsc::Sender<Box<dyn FnOnce() + Send>>,
}

impl Video {
    pub fn new(sink: Sink, sounds: StreamSounds, passed_on: Arc<AtomicBool>) -> Arc<Self> {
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
            wanted: Mutex::default(),
            preview: Mutex::default(),
            sink,
            sounds,
            passed_on,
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
        link: VoiceLink,
        session: SessionId,
        control: mpsc::UnboundedSender<ClientMsg>,
    ) -> VideoGuard {
        let id = link.conn().stable_id();
        let entry = ServerVideo {
            link,
            session,
            control,
            uplink: Arc::new(Mutex::new(Uplink::new(Instant::now()))),
            limits: None,
            streams: Vec::new(),
            watching: HashMap::new(),
        };
        let replaced = self.servers.lock().unwrap().insert(server, entry);
        let_go(replaced);
        VideoGuard { video: self.clone(), server, conn: id }
    }

    #[cfg(test)]
    pub(crate) fn is_connected(&self, server: ServerId) -> bool {
        self.servers.lock().unwrap().contains_key(&server)
    }

    fn disconnected(&self, server: ServerId, conn: usize) {
        let gone = {
            let mut servers = self.servers.lock().unwrap();
            // Unless it has been replaced already.
            let current = servers.get(&server).is_some_and(|s| s.link.conn().stable_id() == conn);
            current.then(|| servers.remove(&server))
        };
        // Joins its players' threads; outside the lock.
        drop(gone);
        // Its own streams only: one started since on a new connection stays.
        for (stream, run) in self.runs(|st| st.conn == conn) {
            self.end_run(stream, run, "disconnected from the server".into());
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
                let over = |key: &Key| !list.iter().any(|st| (st.session, st.stream) == *key);
                let ended: Vec<Watch> = s.watching.extract_if(|key, _| over(key)).map(|(_, watch)| watch).collect();
                for (&stream, active) in self.streams.lock().unwrap().iter() {
                    if active.conn == s.link.conn().stable_id() {
                        let watched = !unwatched(list, (s.session, stream));
                        active.sharer.set_watched(watched);
                        active.sharer.set_av1_viewers(av1_viewers(list, (s.session, stream)));
                        active.watched.store(watched, Ordering::Relaxed);
                    }
                }
                drop(servers);
                let_go((!ended.is_empty()).then_some(ended));
            }
            ServerMsg::VideoAccepted { stream, request, limits } => {
                let mut streams = self.streams.lock().unwrap();
                if let Some(active) = streams.get_mut(stream).filter(|st| st.server == server) {
                    active.accepted = Some(*request);
                    let mut config = active.sharer.config();
                    config.limits = *limits;
                    config.fps = request.fps;
                    active.sharer.set_config(config);
                    if let Some(over) = active.sound.accepted(request.sound) {
                        std::thread::spawn(move || drop(over));
                    }
                }
            }
            ServerMsg::KeyframeRequested { stream, av1 } => {
                if let Some(active) = self.streams.lock().unwrap().get(stream).filter(|st| st.server == server) {
                    active.sharer.request_keyframe(if *av1 { Codec::Av1 } else { Codec::H264 });
                }
            }
            ServerMsg::VideoStopped { stream, reason } => {
                self.end_now(*stream, |st| st.server == server, Some(reason.clone()));
            }
            _ => {}
        }
    }

    // -----------------------------------------------------------------------------------------
    // Sending

    /// `stream` is to show `run`, which [`Self::start`] is about to be queued for.
    pub fn want(&self, stream: StreamId, run: RunId) {
        self.wanted.lock().unwrap().insert(stream, Wanted { run: Some(run), silent: false });
    }

    /// Starts sending `target` as `stream` on `server`, replacing whatever that stream showed.
    /// Streams on other servers end: you can only be in voice on one. `sound` sends its
    /// application's sound too, where it has one and the server takes it. `mirrored` flips a camera,
    /// in the preview as well, and can change while it's on.
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        self: &Arc<Self>,
        run: RunId,
        server: ServerId,
        stream: StreamId,
        target: VideoTarget,
        fps: u32,
        resolution: Resolution,
        mirrored: Mirrored,
        preview: Option<SelfView>,
        sound: bool,
    ) -> Result<(), String> {
        if called_off(&self.wanted.lock().unwrap(), stream, run) {
            return Ok(());
        }
        for (id, other) in self.runs(|st| st.server != server) {
            self.end_run(id, other, "you started video on another server".into());
        }
        // Replacing a stream: the UI already shows the new one.
        drop(self.take(stream, |_| true));
        // The picker's preview holds the camera; let go of it first.
        if let VideoTarget::Camera(camera) = &target {
            let mut preview = self.preview.lock().unwrap();
            if preview.as_ref().is_some_and(|p| p.camera == *camera) {
                *preview = None;
            }
        }
        let kind = target.kind();
        let (link, control, uplink, limits, sound_bitrate) = {
            let servers = self.servers.lock().unwrap();
            let s = servers.get(&server).ok_or("not connected to that server")?;
            let limits = s.limits.unwrap_or_default();
            let sound_bitrate = limits.max_sound_bitrate;
            (s.link.clone(), s.control.clone(), s.uplink.clone(), limits.for_source(kind), sound_bitrate)
        };
        let config = ShareConfig { fps: fps.clamp(1, limits.max_fps.max(1)), resolution, limits };
        let planned = match &target {
            VideoTarget::Screen { size, .. } => *size,
            VideoTarget::Camera(_) => fireside_video::camera_size(resolution, &limits),
            VideoTarget::TestPattern { width, height, .. } => (*width, *height),
        };
        let (width, height) = fireside_video::output_size(planned.0, planned.1, resolution, &limits);
        // An older server would take the sound for voice, so it's never sent there.
        let sound = target.sound().filter(|_| sound && sound_bitrate > 0);
        let sound_bitrate = sound_bitrate.clamp(*stream_sound::BITRATES.start(), *stream_sound::BITRATES.end());
        let request = ShareRequest { source: kind, width, height, fps: config.fps, sound: sound.is_some(), av1: false };
        let conn_id = link.conn().stable_id();
        let watched = Arc::new(AtomicBool::new(false));
        let sound = sound.map_or(OwnSound::Off, |source| {
            let (link, passed_on, watched) = (link.clone(), self.passed_on.clone(), watched.clone());
            let heard = move || passed_on.load(Ordering::Relaxed) && watched.load(Ordering::Relaxed);
            OwnSound::Asked(Box::new(move || {
                AppSound::start(source, sound_bitrate, heard.clone(), move |seq, captured_us, opus| {
                    // Fire and forget, like voice.
                    if heard() {
                        link.send(SoundPacket { seq, stream, captured_us, opus }.encode().into());
                    }
                })
            }))
        });
        let uploader = Uploader::start(link, uplink, &tokio::runtime::Handle::current());
        let (say, news) = std::sync::mpsc::channel();
        let on_event = move |event| drop(say.send(event));
        let sharer = match &target {
            VideoTarget::Screen { source, .. } => Sharer::capture(stream, *source, config, uploader, on_event)?,
            VideoTarget::Camera(camera) => Sharer::camera(stream, camera, mirrored, config, uploader, on_event)?,
            VideoTarget::TestPattern { width, height, camera: true } => {
                Sharer::test_camera(stream, (*width, *height), mirrored, config, uploader, on_event)
            }
            VideoTarget::TestPattern { width, height, camera: false } => {
                Sharer::test_pattern(stream, *width, *height, config, uploader, on_event)
            }
        };
        if let Some(SelfView { output, large }) = preview {
            if kind.is_camera() {
                sharer.set_preview(Some(Preview::new(move |p| (output.0)(p)).sized_by(large)));
            } else {
                sharer.set_share_preview(Some(SharePreview::new(move |p| (output.0)(p)).sized_by(large)));
            }
        }
        // Registered before asking, so the server's answer always finds it.
        let mut active = ActiveStream {
            run,
            server,
            conn: conn_id,
            control,
            sharer,
            request,
            accepted: None,
            sound,
            watched,
            av1_failed: false,
        };
        {
            // Held until it's registered: a stop from then on finds it there.
            let wanted = self.wanted.lock().unwrap();
            if called_off(&wanted, stream, run) {
                // Closing the capture can take seconds.
                drop(wanted);
                return Ok(());
            }
            if wanted.get(&stream).is_some_and(|wanted| wanted.silent) {
                active.sound = OwnSound::Off;
                active.request.sound = false;
            }
            self.begin(stream, active, news);
        }
        // Disconnected (or reconnected) while the capture started: nothing would end it otherwise.
        let live = self.servers.lock().unwrap().get(&server).is_some_and(|s| s.link.conn().stable_id() == conn_id);
        if !live {
            self.end_run(stream, run, "disconnected from the server".into());
        }
        Ok(())
    }

    /// Tells the server `run`'s new size.
    fn resized(&self, stream: StreamId, run: RunId, (width, height): (u32, u32)) {
        let mut streams = self.streams.lock().unwrap();
        let Some(active) = streams.get_mut(&stream).filter(|st| st.run == run) else { return };
        if (active.request.width, active.request.height) == (width, height) {
            return;
        }
        active.request.width = width;
        active.request.height = height;
        // Under the lock, like every start and stop: see `take`.
        let _ = active.control.send(ClientMsg::StartVideo { stream, request: active.request });
    }

    /// Offers your screen share in AV1 while this computer can encode that, and takes it back when not.
    fn offer_av1(&self) {
        for (&stream, active) in self.streams.lock().unwrap().iter_mut() {
            let ShareRequest { source, width, height, .. } = active.request;
            // Cameras gain next to nothing.
            let can = !source.is_camera() && !active.av1_failed && fireside_video::offers_av1(width, height);
            // Asking again before the server has answered would only tell it the same later.
            if can != active.request.av1 && active.accepted.is_some() {
                active.request.av1 = can;
                // Under the lock, like every start and stop: see `take`.
                let _ = active.control.send(ClientMsg::StartVideo { stream, request: active.request });
            }
        }
    }

    /// Stops sending a stream's sound and carries on with its picture. One that's still starting
    /// starts without it.
    pub fn stop_sound(&self, stream: StreamId) {
        if let Some(wanted) = self.wanted.lock().unwrap().get_mut(&stream) {
            wanted.silent = true;
        }
        let sound = {
            let mut streams = self.streams.lock().unwrap();
            let Some(active) = streams.get_mut(&stream) else { return };
            active.request.sound = false;
            // Under the lock, like every start and stop: see `take`.
            let _ = active.control.send(ClientMsg::StartVideo { stream, request: active.request });
            std::mem::replace(&mut active.sound, OwnSound::Off)
        };
        let_go(Some(sound));
    }

    /// Stops one of your streams, running or about to, and tells its server.
    pub fn stop(&self, stream: StreamId) {
        self.wanted.lock().unwrap().insert(stream, Wanted { run: None, silent: false });
        self.end_now(stream, |_| true, None);
    }

    /// Ends `stream` if it matches, without waiting for it to close, which can take a camera
    /// seconds. That's on a thread of its own, as the worker may be busy for seconds opening
    /// another. The worker waits for it, so whatever it opens next finds the camera free.
    fn end_now(&self, stream: StreamId, matches: impl Fn(&ActiveStream) -> bool, reason: Option<String>) {
        let (closed, closing) = std::sync::mpsc::channel::<()>();
        // Before the stream is gone, so whoever finds it gone comes after this in the queue.
        self.in_order(move || {
            let _ = closing.recv();
        });
        let Some(active) = self.take(stream, matches) else { return };
        let (run, server, sink) = (active.run, active.server, self.sink.clone());
        std::thread::spawn(move || {
            drop(active);
            drop(closed);
            sink(Event::VideoEnded { run, server, stream, reason });
        });
    }

    /// Ends `run` without you asking, if it's still what `stream` shows.
    fn end_run(&self, stream: StreamId, run: RunId, reason: String) {
        let Some(active) = self.take(stream, |st| st.run == run) else { return };
        let server = active.server;
        drop(active);
        (self.sink)(Event::VideoEnded { run, server, stream, reason: Some(reason) });
    }

    /// The running streams that match.
    fn runs(&self, matches: impl Fn(&ActiveStream) -> bool) -> Vec<(StreamId, RunId)> {
        self.streams.lock().unwrap().iter().filter(|(_, st)| matches(st)).map(|(&id, st)| (id, st.run)).collect()
    }

    /// Registers a stream and asks its server for it, then acts on `news` from its share thread.
    /// What came before that has waited in the channel. A thread of its own does it: ending the
    /// run joins the share thread, and the video worker may be busy for seconds opening a camera.
    /// It ends once the share thread has, which drops the other end, and doesn't keep the engine alive.
    fn begin(
        self: &Arc<Self>,
        stream: StreamId,
        active: ActiveStream,
        news: std::sync::mpsc::Receiver<SharerEvent>,
    ) -> JoinHandle<()> {
        let run = active.run;
        {
            let mut streams = self.streams.lock().unwrap();
            let _ = active.control.send(ClientMsg::StartVideo { stream, request: active.request });
            streams.insert(stream, active);
        }
        let video = Arc::downgrade(self);
        std::thread::spawn(move || {
            for event in news {
                let Some(video) = video.upgrade() else { return };
                match event {
                    SharerEvent::Resized { width, height } => video.resized(stream, run, (width, height)),
                    SharerEvent::Av1Failed(_) => {
                        if let Some(active) = video.streams.lock().unwrap().get_mut(&stream).filter(|st| st.run == run)
                        {
                            active.av1_failed = true;
                        }
                    }
                    SharerEvent::Ended(reason) => video.end_run(stream, run, reason),
                }
            }
        })
    }

    /// Removes `stream` if it matches and tells its server. Both under the lock, as in
    /// [`Self::begin`], so this can't reach the server after the start of what replaces it. The
    /// caller drops the result (which joins the share's thread) outside the lock.
    fn take(&self, stream: StreamId, matches: impl Fn(&ActiveStream) -> bool) -> Option<ActiveStream> {
        let mut streams = self.streams.lock().unwrap();
        if !streams.get(&stream).is_some_and(matches) {
            return None;
        }
        let active = streams.remove(&stream)?;
        let _ = active.control.send(ClientMsg::StopVideo { stream });
        Some(active)
    }

    /// Shows a camera that isn't on (the camera picker), or turns the preview off with `None`.
    pub fn preview(&self, camera: Option<(CameraId, Mirrored, VideoOutput)>) {
        // Let go of the old camera before opening the next.
        drop(self.preview.lock().unwrap().take());
        let Some((camera, mirrored, output)) = camera else { return };
        let preview = Preview::new({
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
        match CameraPreview::start(&camera, PREVIEW_SIZE.0, PREVIEW_SIZE.1, 30, mirrored, preview, on_closed) {
            Ok(running) => *self.preview.lock().unwrap() = Some(ActivePreview { camera, _preview: running }),
            Err(reason) => (self.sink)(Event::CameraPreviewFailed { camera, reason }),
        }
    }

    // -----------------------------------------------------------------------------------------
    // Watching

    pub fn watch(&self, server: ServerId, key: Key, output: VideoOutput, volume: LocalUser) {
        let mut servers = self.servers.lock().unwrap();
        let Some(s) = servers.get_mut(&server) else { return };
        let counters = Arc::new(WatchCounters::default());
        let camera = s.streams.iter().any(|st| (st.session, st.stream) == key && st.source.is_camera());
        let sound = (!camera).then(|| Arc::new(self.sounds.open(local_user(volume))));
        let player = Player::new(Output { output, counters: counters.clone(), sound: sound.clone() });
        let _ =
            s.control.send(ClientMsg::WatchVideo { session: key.0, stream: key.1, sound: sound.is_some(), av1: false });
        let watch = Watch { reorder: Reorder::new(), player, said_av1: false, counters, sound };
        let replaced = s.watching.insert(key, watch);
        drop(servers);
        // Joins its decoder thread; outside the lock.
        drop(replaced);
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

    /// Your volume for a stream you're watching.
    pub fn set_volume(&self, server: ServerId, key: Key, volume: LocalUser) {
        let servers = self.servers.lock().unwrap();
        if let Some(sound) = servers.get(&server).and_then(|s| s.watching.get(&key)?.sound.as_ref()) {
            sound.set_volume(local_user(volume));
        }
    }

    /// A packet of a stream's sound arrived. Dropped unless you're watching it.
    pub fn sound(&self, server: ServerId, sender: SessionId, packet: SoundPacket<'_>) {
        let sound = {
            let servers = self.servers.lock().unwrap();
            servers.get(&server).and_then(|s| s.watching.get(&(sender, packet.stream))?.sound.clone())
        };
        if let Some(sound) = sound {
            sound.push(packet.seq, packet.captured_us, packet.opus);
        }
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
        w.play(ready.frames);
        if ready.request_keyframe {
            w.counters.keyframe_requests.fetch_add(1, Ordering::Relaxed);
            let _ = s.control.send(ClientMsg::RequestKeyframe { session: key.0, stream: key.1 });
        }
    }

    fn tick(&self, now: Instant) {
        let mut servers = self.servers.lock().unwrap();
        for s in servers.values_mut() {
            for (&(session, stream), w) in s.watching.iter_mut() {
                let offered = s.streams.iter().any(|st| (st.session, st.stream) == (session, stream) && st.av1);
                w.player.offer_av1(offered);
                let av1 = w.player.plays_av1();
                if std::mem::replace(&mut w.said_av1, av1) != av1 {
                    let sound = w.sound.is_some();
                    let _ = s.control.send(ClientMsg::WatchVideo { session, stream, sound, av1 });
                }
                let failed = w.counters.decoder_failed.swap(false, Ordering::Relaxed);
                let request = if failed { w.reorder.decoder_failed(now) } else { w.reorder.tick(now) };
                if request {
                    w.counters.keyframe_requests.fetch_add(1, Ordering::Relaxed);
                    let _ = s.control.send(ClientMsg::RequestKeyframe { session, stream });
                }
            }
        }
        drop(servers);
        self.offer_av1();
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
                        av1: c.av1.load(Ordering::Relaxed),
                        hardware: w.player.on_hardware(),
                        sound: w.sound.as_ref().map(|s| s.stats()),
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
                    run: active.run,
                    stream,
                    stats: active.sharer.stats(),
                    viewers,
                    sound: active.sound.status(),
                }));
            }
        }
        for event in events {
            (self.sink)(event);
        }
    }
}

/// Drops something whose threads have to be waited for, on a thread of its own: the async runtime
/// mustn't wait, nor anyone who needs a lock.
fn let_go(what: Option<impl Send + 'static>) {
    if let Some(what) = what {
        std::thread::spawn(move || drop(what));
    }
}

/// Whether `run` was stopped or replaced before it got to start.
fn called_off(wanted: &HashMap<StreamId, Wanted>, stream: StreamId, run: RunId) -> bool {
    wanted.get(&stream).is_some_and(|wanted| wanted.run != Some(run))
}

/// Whether `list` says for certain that nobody watches `key`. A stream that isn't in it (the server
/// hasn't started it yet, or won't show it to us) may well have viewers.
fn unwatched(list: &[VideoStream], key: Key) -> bool {
    list.iter().any(|st| (st.session, st.stream) == key && st.viewers.is_empty())
}

/// Which of the viewers of `key` get AV1, going by `list`.
fn av1_viewers(list: &[VideoStream], key: Key) -> Av1Viewers {
    let Some(st) = list.iter().find(|st| (st.session, st.stream) == key) else { return Av1Viewers::None };
    if st.av1_viewers.is_empty() {
        Av1Viewers::None
    } else if st.viewers.iter().all(|viewer| st.av1_viewers.contains(viewer)) {
        Av1Viewers::All
    } else {
        Av1Viewers::Some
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
    /// Waits for the pictures.
    sound: Option<Arc<StreamSound>>,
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
        if let Some(sound) = self.sound.as_ref().filter(|_| picture.captured_us > 0) {
            sound.picture_shown(picture.captured_us);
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
    use crate::watch::{GAP_TIMEOUT, KEYFRAME_RETRY, Ready};

    fn frame(seq: u32, keyframe: bool) -> Frame {
        Frame {
            header: FrameHeader {
                codec: Codec::H264,
                only: false,
                keyframe,
                stream: 0,
                seq,
                captured_us: 0,
                width: 64,
                height: 64,
            },
            payload: vec![seq as u8],
        }
    }

    fn seqs(ready: &Ready) -> Vec<u32> {
        ready.frames.iter().map(|f| f.header.seq).collect()
    }

    /// An upload with nobody at the other end.
    struct Nowhere;
    impl FrameSink for Nowhere {
        fn ready(&mut self) -> bool {
            true
        }
        fn send(&mut self, _: EncodedFrame) {}
    }

    type News = std::sync::mpsc::Receiver<SharerEvent>;

    /// A share for server 1 over connection `conn`, not registered yet. Its thread says `script`
    /// once it's running.
    fn sharing(
        stream: StreamId,
        conn: usize,
        script: Vec<SharerEvent>,
    ) -> (ActiveStream, News, mpsc::UnboundedReceiver<ClientMsg>) {
        let (control, sent) = mpsc::unbounded_channel();
        let (say, news) = std::sync::mpsc::channel();
        let mut script = Some(script);
        let on_event = move |_| script.take().into_iter().flatten().for_each(|event| drop(say.send(event)));
        let limits = Limits::default().screen;
        let config = ShareConfig { fps: 15, resolution: Resolution::P720, limits };
        let sharer = Sharer::test_pattern(stream, 64, 64, config, Nowhere, on_event);
        let request =
            ShareRequest { source: ShareSource::Screen, width: 64, height: 64, fps: 15, sound: false, av1: false };
        let run = RunId::new();
        (
            ActiveStream {
                run,
                server: 1,
                conn,
                control,
                sharer,
                request,
                accepted: None,
                sound: OwnSound::Off,
                watched: Arc::default(),
                av1_failed: false,
            },
            news,
            sent,
        )
    }

    /// Starts `stream` on server 1 over connection `conn`, as [`Video::start`] does.
    fn begin(video: &Arc<Video>, stream: StreamId, conn: usize) -> (RunId, mpsc::UnboundedReceiver<ClientMsg>) {
        let (active, news, sent) = sharing(stream, conn, Vec::new());
        let run = active.run;
        video.begin(stream, active, news);
        (run, sent)
    }

    /// A window that changes size, then closes.
    fn resize_and_end() -> Vec<SharerEvent> {
        vec![SharerEvent::Resized { width: 32, height: 48 }, SharerEvent::Ended("the window closed".into())]
    }

    /// The next stream reported ended.
    fn wait_ended(events: &std::sync::mpsc::Receiver<Event>) -> (RunId, Option<String>) {
        loop {
            let event = events.recv_timeout(Duration::from_secs(10)).expect("nothing was reported ended");
            if let Event::VideoEnded { run, reason, .. } = event {
                return (run, reason);
            }
        }
    }

    /// The sizes asked for, and `None` for a stop.
    fn sizes(control: &mut mpsc::UnboundedReceiver<ClientMsg>) -> Vec<Option<(u32, u32)>> {
        std::iter::from_fn(|| control.try_recv().ok())
            .map(|msg| match msg {
                ClientMsg::StartVideo { request, .. } => Some((request.width, request.height)),
                _ => None,
            })
            .collect()
    }

    fn wait_finished(what: &str, thread: &JoinHandle<()>) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !thread.is_finished() {
            assert!(Instant::now() < deadline, "{what}: the run's thread is still there");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn sent(control: &mut mpsc::UnboundedReceiver<ClientMsg>) -> Vec<&'static str> {
        std::iter::from_fn(|| control.try_recv().ok())
            .map(|msg| match msg {
                ClientMsg::StartVideo { .. } => "start",
                ClientMsg::StopVideo { .. } => "stop",
                _ => "other",
            })
            .collect()
    }

    fn engine() -> (Arc<Video>, std::sync::mpsc::Receiver<Event>) {
        let (tx, events) = std::sync::mpsc::channel();
        (Video::new(Arc::new(move |e| drop(tx.send(e))), StreamSounds::default(), Arc::default()), events)
    }

    /// The runs reported ended, and why.
    fn ended(events: &std::sync::mpsc::Receiver<Event>) -> Vec<(RunId, Option<String>)> {
        let ended = |e| if let Event::VideoEnded { run, reason, .. } = e { Some((run, reason)) } else { None };
        events.try_iter().filter_map(ended).collect()
    }

    #[tokio::test]
    async fn a_late_failure_leaves_what_replaced_the_stream_alone() {
        // The screen share, and a camera restarted with new settings.
        for stream in [video::SCREEN_STREAM, 1] {
            let (video, events) = engine();
            let (first, mut old) = begin(&video, stream, 7);
            drop(video.take(stream, |_| true));
            assert_eq!(sent(&mut old), ["start", "stop"]);
            let (second, mut new) = begin(&video, stream, 7);
            video.end_run(stream, first, "the window closed".into());
            assert_eq!(video.runs(|_| true), [(stream, second)]);
            assert_eq!(sent(&mut new), ["start"], "the server was told to stop the new one");
            assert_eq!(ended(&events), []);
            // Its own failure does end it.
            video.end_run(stream, second, "gone".into());
            assert_eq!(video.runs(|_| true), []);
            assert_eq!(sent(&mut new), ["stop"]);
            assert_eq!(ended(&events), [(second, Some("gone".into()))]);
        }
    }

    #[tokio::test]
    async fn news_from_before_a_stream_is_registered_is_kept() {
        let (video, events) = engine();
        let (active, news, mut told) = sharing(1, 7, resize_and_end());
        let run = active.run;
        // Long enough for anything not waiting for the registration to come and go.
        std::thread::sleep(Duration::from_millis(200));
        video.begin(1, active, news);
        assert_eq!(wait_ended(&events), (run, Some("the window closed".into())));
        assert_eq!(sizes(&mut told), [Some((64, 64)), Some((32, 48)), None], "started, resized, stopped");
        assert_eq!(video.runs(|_| true), []);
    }

    #[tokio::test]
    async fn a_busy_worker_holds_up_no_news() {
        let (video, events) = engine();
        // Opening a camera, say.
        let (release, busy) = std::sync::mpsc::channel::<()>();
        video.in_order(move || {
            let _ = busy.recv();
        });
        let (active, news, mut resized) = sharing(1, 7, vec![SharerEvent::Resized { width: 32, height: 48 }]);
        video.begin(1, active, news);
        let mut asked = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(10);
        while asked.len() < 2 {
            assert!(Instant::now() < deadline, "the server wasn't told the new size: {asked:?}");
            asked.extend(sizes(&mut resized));
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(asked, [Some((64, 64)), Some((32, 48))]);

        let (active, news, _told) = sharing(video::SCREEN_STREAM, 7, resize_and_end());
        let run = active.run;
        video.begin(video::SCREEN_STREAM, active, news);
        assert_eq!(wait_ended(&events), (run, Some("the window closed".into())));
        drop(release);
    }

    #[tokio::test]
    async fn no_thread_outlives_its_run() {
        let (video, events) = engine();
        let start = |script| {
            let (active, news, _told) = sharing(1, 7, script);
            (active.run, video.begin(1, active, news))
        };
        let (_, thread) = start(resize_and_end());
        wait_finished("ended", &thread);
        let (_, thread) = start(Vec::new());
        drop(video.take(1, |_| true));
        wait_finished("replaced", &thread);
        // The connection went away while the capture started.
        let (run, thread) = start(Vec::new());
        video.end_run(1, run, "disconnected from the server".into());
        wait_finished("failed start", &thread);
        // Given up on before it was registered: the share thread is all there was.
        let (active, news, _told) = sharing(1, 7, resize_and_end());
        drop(active);
        assert!(news.into_iter().count() <= 2, "the share thread is gone, so this ends");
        let (_, thread) = start(Vec::new());
        drop((video, events));
        wait_finished("shut down", &thread);
    }

    #[tokio::test]
    async fn a_stream_the_server_stops_holds_nothing_up_as_it_closes() {
        /// Is busy until the other end of the channel is gone.
        struct Busy(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>);
        impl FrameSink for Busy {
            fn ready(&mut self) -> bool {
                let _ = self.0.send(());
                let _ = self.1.recv_timeout(Duration::from_secs(10));
                true
            }
            fn send(&mut self, _: EncodedFrame) {}
        }
        let (video, events) = engine();
        let ((busy, is_busy), (release, until)) = (std::sync::mpsc::channel(), std::sync::mpsc::channel());
        let (mut active, news, mut told) = sharing(1, 7, Vec::new());
        active.sharer = Sharer::test_pattern(1, 64, 64, active.sharer.config(), Busy(busy, until), |_| {});
        let run = active.run;
        video.begin(1, active, news);
        is_busy.recv_timeout(Duration::from_secs(10)).unwrap();
        video.message(1, &ServerMsg::VideoStopped { stream: 1, reason: "you were moved".into() });
        assert_eq!(video.runs(|_| true), []);
        assert_eq!(sent(&mut told), ["start", "stop"]);
        assert_eq!(ended(&events), [], "it waited for it to close");
        // Opening the same camera again, say.
        let (say, next) = std::sync::mpsc::channel();
        video.in_order(move || {
            let _ = say.send(());
        });
        assert!(next.recv_timeout(Duration::from_millis(200)).is_err(), "the worker went on while it was closing");
        drop(release);
        assert_eq!(wait_ended(&events), (run, Some("you were moved".into())));
        next.recv_timeout(Duration::from_secs(10)).expect("the worker is stuck");
    }

    /// As when a camera is turned on again while the last one is closing.
    #[tokio::test]
    async fn an_upload_that_ends_late_doesnt_take_the_next_one_off_the_uplink() {
        let (link, _endpoints) = crate::voice::tests::link().await;
        let uplink = Arc::new(Mutex::new(Uplink::new(Instant::now())));
        let start = || Uploader::start(link.clone(), uplink.clone(), &tokio::runtime::Handle::current());
        let (old, _new) = (start(), start());
        drop(old);
        assert_eq!(uplink.lock().unwrap().streams(), 1);
    }

    #[tokio::test]
    async fn a_lost_connection_ends_its_own_streams_only() {
        let (video, events) = engine();
        // A camera from before a reconnect, and a share started after it.
        let (camera, mut old) = begin(&video, 1, 7);
        let (share, mut new) = begin(&video, video::SCREEN_STREAM, 8);
        video.disconnected(1, 7);
        assert_eq!(video.runs(|_| true), [(video::SCREEN_STREAM, share)]);
        assert_eq!((sent(&mut old), sent(&mut new)), (vec!["start", "stop"], vec!["start"]));
        assert_eq!(ended(&events), [(camera, Some("disconnected from the server".into()))]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_stream_turned_off_while_a_camera_opens_isnt_live() {
        let (video, events) = engine();
        let (link, _server, _endpoints) = crate::voice::tests::link_and_far_end().await;
        let (control, mut asked) = mpsc::unbounded_channel();
        let _connected = video.connected(1, link, 7, control);
        let (done, finished) = std::sync::mpsc::channel();
        let start = |stream| {
            let (video, run, done) = (video.clone(), RunId::new(), done.clone());
            video.want(stream, run);
            let target = VideoTarget::TestPattern { width: 64, height: 64, camera: true };
            video.clone().in_order(move || {
                let _ = done.send(video.start(
                    run,
                    1,
                    stream,
                    target,
                    15,
                    Resolution::P720,
                    Mirrored::default(),
                    None,
                    false,
                ));
            });
        };
        let wait = || finished.recv_timeout(Duration::from_secs(10)).expect("the worker is stuck").unwrap();

        // One is on, and the worker is busy with another. A third waits its turn.
        let (on, mut told) = begin(&video, 1, 7);
        let (release, busy) = std::sync::mpsc::channel::<()>();
        video.in_order(move || {
            let _ = busy.recv();
        });
        start(2);
        video.stop(1);
        video.stop(2);
        assert_eq!(sent(&mut told), ["start", "stop"], "it stayed live until the worker was free");
        assert_eq!(wait_ended(&events), (on, None), "it closes without the worker");
        drop(release);
        wait();
        assert!(sent(&mut asked).is_empty(), "it went live after it was turned off");

        // Turned off when its own start is under way.
        let hold = video.servers.lock().unwrap();
        start(2);
        std::thread::sleep(Duration::from_millis(200));
        video.stop(2);
        drop(hold);
        wait();
        assert!(sent(&mut asked).is_empty(), "it went live after it was turned off");
        assert_eq!(video.runs(|_| true), []);

        // Turned on again, it's as wanted as ever.
        start(2);
        wait();
        assert_eq!(sent(&mut asked).first(), Some(&"start"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn only_a_camera_is_flipped() {
        let (video, _events) = engine();
        let (link, _server, _endpoints) = crate::voice::tests::link_and_far_end().await;
        let (control, _asked) = mpsc::unbounded_channel();
        let _connected = video.connected(1, link, 7, control);
        let first_picture = |stream, camera, mirrored| {
            let run = RunId::new();
            video.want(stream, run);
            let (tx, rx) = std::sync::mpsc::channel();
            let output = VideoOutput(Arc::new(move |p: Picture| {
                let _ = tx.send(p.rgba);
                None
            }));
            let view = SelfView { output, large: Large::default() };
            let target = VideoTarget::TestPattern { width: 64, height: 64, camera };
            let mirrored = Mirrored::new(mirrored);
            video.start(run, 1, stream, target, 15, Resolution::P720, mirrored, Some(view), false).unwrap();
            rx.recv_timeout(Duration::from_secs(10)).expect("no picture")
        };
        // Its "windows" start a little in from the left and go over the right edge, and they're
        // brighter than what's behind them.
        let flipped = |rgba: Vec<u8>| {
            let side = |from: usize| {
                let rows = rgba.as_chunks::<{ 64 * 4 }>().0.iter();
                rows.flat_map(|row| &row[from..from + 4 * 4]).map(|b| u32::from(*b)).sum::<u32>()
            };
            side(0) > side(60 * 4)
        };
        assert!(!flipped(first_picture(1, true, false)));
        assert!(flipped(first_picture(1, true, true)));
        assert!(!flipped(first_picture(video::SCREEN_STREAM, false, true)));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sound_turned_off_while_a_share_starts_stays_off() {
        let (video, _events) = engine();
        let (link, _server, _endpoints) = crate::voice::tests::link_and_far_end().await;
        let (control, mut asked) = mpsc::unbounded_channel();
        let _connected = video.connected(1, link, 7, control);
        video.message(1, &ServerMsg::VideoLimits(Limits { max_sound_bitrate: 64_000, ..Default::default() }));
        let stream = video::SCREEN_STREAM;
        let mut share = |turned_off: bool| {
            let run = RunId::new();
            video.want(stream, run);
            if turned_off {
                video.stop_sound(stream);
            }
            // What the last share was told.
            while asked.try_recv().is_ok() {}
            let target = VideoTarget::TestPattern { width: 64, height: 64, camera: false };
            video.start(run, 1, stream, target, 15, Resolution::P720, Mirrored::default(), None, true).unwrap();
            std::iter::from_fn(|| asked.try_recv().ok()).find_map(|msg| match msg {
                ClientMsg::StartVideo { request, .. } => Some(request.sound),
                _ => None,
            })
        };
        assert_eq!(share(true), Some(false));
        assert_eq!(share(false), Some(true), "the next one has its own say");
    }

    #[test]
    fn a_stream_is_unwatched_only_when_the_server_lists_it_without_viewers() {
        let stream = |session, stream, viewers| VideoStream {
            session,
            stream,
            channel: 3,
            source: ShareSource::Camera,
            width: 64,
            height: 64,
            fps: 30,
            viewers,
            av1: false,
            av1_viewers: Vec::new(),
            sound: false,
        };
        let list = [stream(1, 0, vec![]), stream(1, 1, vec![2]), stream(2, 1, vec![])];
        assert!(unwatched(&list, (1, 0)));
        assert!(!unwatched(&list, (1, 1)));
        assert!(!unwatched(&list, (1, 2)), "not listed (yet)");
        assert!(!unwatched(&[], (1, 0)));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sound_is_only_sent_while_someone_may_hear_it() {
        let passed_on = Arc::new(AtomicBool::new(true));
        let video = Video::new(Arc::new(|_| {}), StreamSounds::default(), passed_on.clone());
        let (link, server, _endpoints) = crate::voice::tests::link_and_far_end().await;
        let (control, mut asked) = mpsc::unbounded_channel();
        let _connected = video.connected(1, link, 7, control);
        let stream = video::SCREEN_STREAM;
        let limits = Limits { max_sound_bitrate: 64_000, ..Default::default() };
        video.message(1, &ServerMsg::VideoLimits(limits));
        let target = VideoTarget::TestPattern { width: 64, height: 64, camera: false };
        video.start(RunId::new(), 1, stream, target, 15, Resolution::P720, Mirrored::default(), None, true).unwrap();
        let Some(ClientMsg::StartVideo { request, .. }) = asked.recv().await else { panic!("not asked for") };
        assert!(request.sound);
        video.message(1, &ServerMsg::VideoAccepted { stream, request, limits: limits.screen });

        let listed = |viewers| {
            let ShareRequest { source, width, height, fps, sound, av1 } = request;
            let av1_viewers = Vec::new();
            let listed = VideoStream {
                session: 7,
                stream,
                channel: 3,
                source,
                width,
                height,
                fps,
                viewers,
                sound,
                av1,
                av1_viewers,
            };
            video.message(1, &ServerMsg::VideoStreams(vec![listed]));
        };
        // What arrives in half a second, once what was on its way has.
        let arriving = async || {
            tokio::time::sleep(Duration::from_millis(300)).await;
            while tokio::time::timeout(Duration::ZERO, server.read_datagram()).await.is_ok() {}
            let mut count = 0;
            let until = tokio::time::Instant::now() + Duration::from_millis(500);
            while tokio::time::timeout_at(until, server.read_datagram()).await.is_ok() {
                count += 1;
            }
            count
        };
        let state = || video.streams.lock().unwrap()[&stream].sound.status();
        assert_eq!(arriving().await, 0, "before the server has said who watches");
        listed(vec![]);
        assert_eq!(arriving().await, 0, "nobody watches");
        assert_eq!(state(), ShareSound::Waiting);
        listed(vec![8]);
        assert!(arriving().await > 5, "someone came");
        assert_eq!(state(), ShareSound::On { quiet: false });
        listed(vec![]);
        assert_eq!(arriving().await, 0, "they left");
        assert_eq!(state(), ShareSound::Waiting);
        listed(vec![8]);
        assert!(arriving().await > 5, "someone came again");
        passed_on.store(false, Ordering::Relaxed);
        assert_eq!(arriving().await, 0, "a moderator muted you");
        assert_eq!(state(), ShareSound::Waiting);
    }

    /// A slow decoder mustn't hold up the control messages of every server.
    #[tokio::test(flavor = "multi_thread")]
    async fn ending_a_watch_holds_nothing_up() {
        /// Is busy until the other end of the channel says.
        struct Busy(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>);
        impl PictureSink for Busy {
            fn show(&mut self, _: Picture) -> Option<Vec<u8>> {
                let _ = self.0.send(());
                let _ = self.1.recv_timeout(Duration::from_secs(20));
                None
            }
            fn need_keyframe(&mut self) {}
        }
        struct Tap(std::sync::mpsc::Sender<Vec<u8>>);
        impl FrameSink for Tap {
            fn ready(&mut self) -> bool {
                true
            }
            fn send(&mut self, frame: EncodedFrame) {
                let _ = self.0.send(frame.data);
            }
        }
        let (tap, frames) = std::sync::mpsc::channel();
        let config = ShareConfig { fps: 15, resolution: Resolution::P720, limits: Limits::default().screen };
        let sharer = Sharer::test_pattern(0, 64, 64, config, Tap(tap), |_| {});
        let keyframe = frames.recv_timeout(Duration::from_secs(10)).unwrap();
        drop(sharer);
        let video = Video::new(Arc::new(|_| {}), StreamSounds::default(), Arc::default());
        let (link, _server, _endpoints) = crate::voice::tests::link_and_far_end().await;
        let (control, _asked) = mpsc::unbounded_channel();
        let _connected = video.connected(1, link.clone(), 7, control.clone());
        let watching = || {
            let ((busy, is_busy), (done, until)) = (std::sync::mpsc::channel(), std::sync::mpsc::channel());
            let sound = Some(Arc::new(video.sounds.open(Default::default())));
            let player = Player::new(Busy(busy, until));
            player.push_later(keyframe.clone(), Codec::H264, true, 1, Duration::ZERO);
            is_busy.recv_timeout(Duration::from_secs(10)).unwrap();
            let watch = Watch { reorder: Reorder::new(), player, said_av1: false, counters: Arc::default(), sound };
            video.servers.lock().unwrap().get_mut(&1).unwrap().watching.insert((8, 0), watch);
            done
        };
        // The stream ends, or the connection is replaced.
        let _busy = watching();
        let began = Instant::now();
        video.message(1, &ServerMsg::VideoStreams(Vec::new()));
        assert!(video.servers.lock().unwrap()[&1].watching.is_empty());
        let _busy_too = watching();
        let _replaced = video.connected(1, link, 7, control);
        assert!(video.servers.lock().unwrap()[&1].watching.is_empty());
        assert!(began.elapsed() < Duration::from_secs(5), "{:?}", began.elapsed());
    }

    #[test]
    fn sound_starts_and_stops_as_the_server_says() {
        let (tx, packets) = std::sync::mpsc::channel();
        let asked = || {
            let tx = tx.clone();
            OwnSound::Asked(Box::new(move || {
                AppSound::start(
                    AppSoundSource::Tone,
                    64_000,
                    || true,
                    move |seq, _, _| {
                        let _ = tx.send(seq);
                    },
                )
            }))
        };
        // Nothing is captured before the answer, or without its consent.
        let mut refused = asked();
        assert_eq!(refused.status(), ShareSound::Starting);
        assert!(refused.accepted(false).is_none());
        assert!(matches!(refused.status(), ShareSound::Failed(_)));
        assert!(refused.accepted(true).is_none(), "a later yes doesn't start what was given up on");
        assert!(matches!(refused.status(), ShareSound::Failed(_)));
        assert!(packets.recv_timeout(Duration::from_millis(100)).is_err());
        // A stream that never asked doesn't start either.
        let mut off = OwnSound::Off;
        assert!(off.accepted(true).is_none());
        assert_eq!(off.status(), ShareSound::Off);

        let mut sound = asked();
        assert!(sound.accepted(true).is_none());
        packets.recv_timeout(Duration::from_secs(5)).expect("no sound");
        // The same answer again (after a resize) leaves it running.
        assert!(sound.accepted(true).is_none());
        // Taken back: dropping what's left joins the capture's thread.
        drop(sound.accepted(false).expect("still running"));
        assert!(matches!(sound.status(), ShareSound::Failed(_)));
        packets.try_iter().count();
        assert!(packets.recv_timeout(Duration::from_millis(100)).is_err(), "still sending");
    }

    #[test]
    fn a_browsers_queue_holds_only_so_much_and_starts_again_at_a_keyframe() {
        let (queue, mut rx) = crate::watch::Queue::new(3);
        let push = |seq, keyframe| queue.push(frame(seq, keyframe), Instant::now());
        let mut waiting = || std::iter::from_fn(|| rx.try_recv().ok()).map(|(f, _)| f.header.seq).collect::<Vec<_>>();
        assert!(push(0, true) && push(1, false) && push(2, false));
        assert!(!push(3, false), "there was no room");
        // Useless without the one that was dropped, and there's nothing more to ask for.
        assert!(push(4, false));
        assert_eq!(waiting(), [0, 1, 2]);
        assert!(push(5, false));
        assert_eq!(waiting(), Vec::<u32>::new());
        assert!(push(6, true) && push(7, false));
        assert_eq!(waiting(), [6, 7]);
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
        assert!(!r.tick(t + GAP_TIMEOUT * 2), "no gap left, nothing to ask for");
    }

    #[test]
    fn a_gap_that_never_fills_asks_for_a_keyframe() {
        let t = Instant::now();
        let mut r = Reorder::new();
        r.push(frame(0, true), t);
        r.push(frame(2, false), t);
        assert!(!r.tick(t + GAP_TIMEOUT / 2));
        assert!(r.tick(t + GAP_TIMEOUT), "gap timed out without a keyframe request");
        // Asked once, then not again until the retry interval passes.
        assert!(!r.tick(t + GAP_TIMEOUT + Duration::from_millis(10)));
        assert!(r.tick(t + GAP_TIMEOUT + KEYFRAME_RETRY));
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
        assert!(!r.tick(t + GAP_TIMEOUT * 3));
    }

    #[test]
    fn going_on_in_another_codec_takes_a_keyframe_and_leaves_late_frames_behind() {
        let (mut r, t) = (Reorder::new(), Instant::now());
        let at = |codec, seq, keyframe, captured_us| {
            let mut f = frame(seq, keyframe);
            (f.header.codec, f.header.captured_us) = (codec, captured_us);
            f
        };
        let (h264, av1) = (Codec::H264, Codec::Av1);
        assert_eq!(seqs(&r.push(at(h264, 100, true, 1000), t)), [100]);
        assert_eq!(seqs(&r.push(at(h264, 101, false, 1100), t)), [101]);
        // Its own numbers are lower, and what follows the keyframe came first.
        assert!(seqs(&r.push(at(av1, 6, false, 1300), t)).is_empty());
        assert_eq!(seqs(&r.push(at(av1, 5, true, 1200), t)), [5, 6]);
        // From before that. Its number would even fit.
        assert!(seqs(&r.push(at(h264, 102, false, 1150), t)).is_empty());
        assert!(seqs(&r.push(at(h264, 102, true, 1150), t)).is_empty());
        assert_eq!(seqs(&r.push(at(av1, 7, false, 1400), t)), [7]);
        assert!(!r.tick(t + GAP_TIMEOUT * 2), "nothing is missing");
        // And back.
        assert_eq!(seqs(&r.push(at(h264, 103, true, 1500), t)), [103]);
        assert_eq!(seqs(&r.push(at(h264, 104, false, 1600), t)), [104]);
        // The keyframe to go on from got lost.
        assert!(seqs(&r.push(at(av1, 9, false, 1800), t)).is_empty());
        assert!(r.tick(t + GAP_TIMEOUT * 2));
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
