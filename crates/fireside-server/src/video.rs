//! Video relay (screen shares and cameras). The server never decodes video: it reads each frame
//! stream from a sender and forwards it to everyone in the sender's voice channel who chose to
//! watch that stream.
//!
//! - **Who gets frames:** [`Registry`] holds the rules. Only someone in a voice channel can send,
//!   only people in that same channel can watch, and moving or leaving ends the streams or the
//!   watching. Each person may send one screen or window share and a few cameras at once; every
//!   stream is addressed as `(session, stream)`.
//! - **Bounded queues:** each viewer has a forwarder with a tiny queue. If a viewer falls behind
//!   (its queue is full, or its oldest unacknowledged frame is too old), the forwarder drops frames
//!   and skips ahead to the next keyframe, asking the sharer for one. Stale streams are reset so
//!   QUIC stops retransmitting them.
//! - **Codecs:** a sharer may send AV1 besides H.264 ([`fireside_proto::video`]). Each viewer gets one
//!   of them, and changes over at a keyframe.
//! - **Limits:** requests are clamped to the screen or camera [`VideoLimits`] from `config.toml`,
//!   and a token bucket per stream and codec drops frames from a sender that goes well over the
//!   bitrate or frame rate cap.
//! - **Sound:** a screen share's sound comes in datagrams ([`fireside_proto::stream_sound`]). It
//!   goes to the viewers that asked for it and aren't deafened, while the sharer may speak in the
//!   channel and no moderator has muted them. Muting themselves doesn't silence it. It has a
//!   bucket of its own, on top of the picture's.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use fireside_proto::stream_sound;
use fireside_proto::video::{
    self, Codec, Frame, FrameHeader, Limits, ShareRequest, StreamId, VideoLimits, VideoStream,
};
use fireside_proto::{Channel, ChannelId, Permissions, Role, ServerMsg, SessionId, UserInfo, voice};
use tokio::sync::{Semaphore, mpsc};

use crate::Ctx;
use crate::hub::Hub;

/// Frames waiting for one viewer's forwarder. Anything more means it's behind.
const VIEWER_QUEUE: usize = 4;
/// A viewer whose oldest unacknowledged frame is older than this (or 3 RTTs, if longer) is
/// behind: skip to the next keyframe.
const MAX_BACKLOG: Duration = Duration::from_millis(400);
/// A frame stream still unacknowledged after this is abandoned (reset), so QUIC stops
/// retransmitting stale video.
const STALE_AFTER: Duration = Duration::from_millis(1500);
/// Longest a sharer may take to deliver one frame stream.
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(5);
/// Frame streams read at once per sharer. Bounds memory to this many frames per connection.
const CONCURRENT_UPLOADS: usize = 6;
/// Keyframe requests passed on to a sharer at most this often.
const KEYFRAME_REQUEST_INTERVAL: Duration = Duration::from_millis(300);
/// Headroom over the bitrate and frame rate caps before frames are dropped, as encoders
/// overshoot briefly (keyframes especially).
const BUDGET_SLACK: f64 = 1.25;
/// Seconds of burst the bitrate bucket holds.
const BUDGET_BURST_SECS: f64 = 2.0;

/// Screen share limits in `config.toml`.
#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(default)]
pub struct ScreenShareConfig {
    pub max_width: u32,
    pub max_height: u32,
    pub max_fps: u32,
    /// Per sharer, in kilobits per second.
    pub max_bitrate_kbps: u32,
    /// For the sound of a shared application, on top of the picture. 0 allows none.
    pub max_sound_kbps: u32,
}

impl Default for ScreenShareConfig {
    fn default() -> Self {
        Self {
            max_width: 1920,
            max_height: 1080,
            max_fps: 60,
            max_bitrate_kbps: 8_000,
            max_sound_kbps: stream_sound::DEFAULT_BITRATE / 1000,
        }
    }
}

impl ScreenShareConfig {
    pub fn limits(&self) -> VideoLimits {
        clamp_limits(self.max_width, self.max_height, self.max_fps, self.max_bitrate_kbps)
    }

    /// Bits per second for a share's sound, 0 for none.
    fn sound_bitrate(&self) -> u32 {
        let (least, most) = stream_sound::BITRATES.into_inner();
        if self.max_sound_kbps == 0 { 0 } else { self.max_sound_kbps.saturating_mul(1000).clamp(least, most) }
    }
}

/// Camera limits in `config.toml` (the `[camera]` table). Each camera counts on its own.
#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(default)]
pub struct CameraConfig {
    pub max_width: u32,
    pub max_height: u32,
    pub max_fps: u32,
    /// Per camera, in kilobits per second.
    pub max_bitrate_kbps: u32,
    /// Cameras one person may have on at once. 0 turns cameras off on this server.
    pub max_per_person: u8,
}

impl Default for CameraConfig {
    fn default() -> Self {
        let camera = Limits::default().camera;
        Self {
            max_width: camera.max_width,
            max_height: camera.max_height,
            max_fps: camera.max_fps,
            max_bitrate_kbps: camera.max_bitrate / 1000,
            max_per_person: Limits::default().max_cameras,
        }
    }
}

impl CameraConfig {
    pub fn limits(&self) -> VideoLimits {
        clamp_limits(self.max_width, self.max_height, self.max_fps, self.max_bitrate_kbps)
    }
}

fn clamp_limits(max_width: u32, max_height: u32, max_fps: u32, max_bitrate_kbps: u32) -> VideoLimits {
    VideoLimits {
        max_width: max_width.clamp(video::MIN_DIMENSION, 3840),
        max_height: max_height.clamp(video::MIN_DIMENSION, 2160),
        max_fps: max_fps.clamp(1, 120),
        max_bitrate: max_bitrate_kbps.clamp(100, 1_000_000) * 1000,
    }
}

/// Everything clients are told about, from the `[screen_share]` and `[camera]` tables.
pub fn limits(screen: &ScreenShareConfig, camera: &CameraConfig) -> Limits {
    Limits {
        screen: screen.limits(),
        camera: camera.limits(),
        max_cameras: camera.max_per_person.min(16),
        max_sound_bitrate: screen.sound_bitrate(),
        browsers: true,
    }
}

// ---------------------------------------------------------------------------------------------
// Rules

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ShareError {
    #[error("join a voice channel to share your screen or camera")]
    NotInVoice,
    #[error("that person isn't sharing that")]
    NotSharing,
    #[error("you can only watch streams in your own voice channel")]
    OtherChannel,
    #[error("you can't watch your own stream")]
    OwnShare,
    #[error("screen sharing and cameras need the Fireside app")]
    NoVideoLink,
    #[error("you're already sharing your screen")]
    AlreadySharingScreen,
    #[error("this server allows {0} {cameras} at once", cameras = if *.0 == 1 { "camera" } else { "cameras" })]
    TooManyCameras(u8),
    #[error("this server doesn't allow cameras")]
    CamerasOff,
    #[error("you're timed out, so you can't share your screen or camera")]
    TimedOut,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ShareState {
    channel: ChannelId,
    request: ShareRequest,
    viewers: BTreeSet<SessionId>,
    /// The viewers that asked for its sound.
    listeners: BTreeSet<SessionId>,
    /// The viewers that can play AV1.
    av1_viewers: BTreeSet<SessionId>,
}

impl ShareState {
    /// Whether they were watching.
    fn remove(&mut self, viewer: SessionId) -> bool {
        self.listeners.remove(&viewer);
        self.av1_viewers.remove(&viewer);
        self.viewers.remove(&viewer)
    }

    /// Which of the stream's codecs a viewer should get.
    fn codec_for(&self, viewer: SessionId) -> Codec {
        if self.request.av1 && self.av1_viewers.contains(&viewer) { Codec::Av1 } else { Codec::H264 }
    }
}

/// One stream: its sender and which of their streams it is.
pub type Key = (SessionId, StreamId);

/// Who's sending what and who's watching. Pure bookkeeping, no I/O.
#[derive(Debug, Default)]
pub struct Registry {
    shares: BTreeMap<Key, ShareState>,
}

/// What a move or a disconnect changed.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Moved {
    /// The session's own streams that ended.
    pub stopped: Vec<StreamId>,
    /// Streams the session stopped watching.
    pub unwatched: Vec<Key>,
}

impl Moved {
    #[cfg(test)]
    pub fn changed(&self) -> bool {
        !self.stopped.is_empty() || !self.unwatched.is_empty()
    }
}

impl Registry {
    /// Starts a stream, or updates the size and frame rate of one already running (keeping its
    /// viewers). Returns the request clamped to the limits for its kind.
    pub fn start(
        &mut self,
        (sharer, stream): Key,
        channel: Option<ChannelId>,
        request: ShareRequest,
        limits: &Limits,
    ) -> Result<ShareRequest, ShareError> {
        let channel = channel.ok_or(ShareError::NotInVoice)?;
        // Count the sender's other streams of the same kind; restarting this one doesn't count.
        let others = self
            .shares
            .range((sharer, 0)..=(sharer, StreamId::MAX))
            .filter(|((_, id), s)| *id != stream && s.request.source.is_camera() == request.source.is_camera())
            .count();
        if request.source.is_camera() {
            if limits.max_cameras == 0 {
                return Err(ShareError::CamerasOff);
            }
            if others >= usize::from(limits.max_cameras) {
                return Err(ShareError::TooManyCameras(limits.max_cameras));
            }
        } else if others > 0 {
            return Err(ShareError::AlreadySharingScreen);
        }
        let mut request = limits.for_source(request.source).clamp(request);
        request.sound &= !request.source.is_camera() && limits.max_sound_bitrate > 0;
        match self.shares.get_mut(&(sharer, stream)) {
            Some(share) if share.channel == channel => share.request = request,
            _ => {
                let (viewers, listeners, av1_viewers) = Default::default();
                let share = ShareState { channel, request, viewers, listeners, av1_viewers };
                self.shares.insert((sharer, stream), share);
            }
        }
        Ok(request)
    }

    /// Ends a stream. Returns its viewers, or `None` if there was no such stream.
    pub fn stop(&mut self, key: Key) -> Option<BTreeSet<SessionId>> {
        self.shares.remove(&key).map(|s| s.viewers)
    }

    fn streams_of(&self, sharer: SessionId) -> Vec<StreamId> {
        self.shares.range((sharer, 0)..=(sharer, StreamId::MAX)).map(|(&(_, stream), _)| stream).collect()
    }

    /// Adds a viewer. `Ok(false)` if they were already watching.
    pub fn watch(
        &mut self,
        viewer: SessionId,
        viewer_channel: Option<ChannelId>,
        key: Key,
    ) -> Result<bool, ShareError> {
        if viewer == key.0 {
            return Err(ShareError::OwnShare);
        }
        let share = self.shares.get_mut(&key).ok_or(ShareError::NotSharing)?;
        if viewer_channel != Some(share.channel) {
            return Err(ShareError::OtherChannel);
        }
        Ok(share.viewers.insert(viewer))
    }

    /// Whether a viewer wants the stream's sound too.
    pub fn listen(&mut self, viewer: SessionId, key: Key, wants: bool) {
        let Some(share) = self.shares.get_mut(&key).filter(|s| s.viewers.contains(&viewer)) else { return };
        if wants {
            share.listeners.insert(viewer);
        } else {
            share.listeners.remove(&viewer);
        }
    }

    /// Whether a viewer can play AV1. Returns whether that's news.
    pub fn plays_av1(&mut self, viewer: SessionId, key: Key, can: bool) -> bool {
        let Some(share) = self.shares.get_mut(&key).filter(|s| s.viewers.contains(&viewer)) else { return false };
        if can { share.av1_viewers.insert(viewer) } else { share.av1_viewers.remove(&viewer) }
    }

    /// Which of a stream's codecs a viewer should get.
    fn codec_for(&self, viewer: SessionId, key: Key) -> Codec {
        self.shares.get(&key).map_or(Codec::H264, |s| s.codec_for(viewer))
    }

    pub fn unwatch(&mut self, viewer: SessionId, key: Key) -> bool {
        self.shares.get_mut(&key).is_some_and(|s| s.remove(viewer))
    }

    /// A session's voice channel is now `channel`. Its streams end if it left their channel, and
    /// it stops watching streams in other channels.
    pub fn moved(&mut self, session: SessionId, channel: Option<ChannelId>) -> Moved {
        let stopped: Vec<StreamId> = self
            .shares
            .range((session, 0)..=(session, StreamId::MAX))
            .filter(|(_, share)| Some(share.channel) != channel)
            .map(|(&(_, stream), _)| stream)
            .collect();
        for &stream in &stopped {
            self.shares.remove(&(session, stream));
        }
        let mut unwatched = Vec::new();
        for (&key, share) in self.shares.iter_mut() {
            if Some(share.channel) != channel && share.remove(session) {
                unwatched.push(key);
            }
        }
        Moved { stopped, unwatched }
    }

    pub fn request(&self, key: Key) -> Option<ShareRequest> {
        self.shares.get(&key).map(|s| s.request)
    }

    /// Who asked for a stream's sound, if it has any.
    pub fn listeners(&self, key: Key) -> Option<&BTreeSet<SessionId>> {
        self.shares.get(&key).filter(|s| s.request.sound).map(|s| &s.listeners)
    }

    /// Who should receive a stream's frames. (The relay keeps its own per-viewer links.)
    #[cfg(test)]
    pub fn viewers(&self, key: Key) -> impl Iterator<Item = SessionId> + '_ {
        self.shares.get(&key).into_iter().flat_map(|s| s.viewers.iter().copied())
    }

    pub fn is_watching(&self, viewer: SessionId, key: Key) -> bool {
        self.shares.get(&key).is_some_and(|s| s.viewers.contains(&viewer))
    }

    pub fn list(&self) -> Vec<VideoStream> {
        self.shares
            .iter()
            .map(|(&(session, stream), s)| VideoStream {
                session,
                stream,
                channel: s.channel,
                source: s.request.source,
                width: s.request.width,
                height: s.request.height,
                fps: s.request.fps,
                sound: s.request.sound,
                viewers: s.viewers.iter().copied().collect(),
                av1: s.request.av1,
                av1_viewers: s.av1_viewers.iter().copied().filter(|_| s.request.av1).collect(),
            })
            .collect()
    }
}

/// Token buckets for one stream's bytes and frames. Generous enough for a well-behaved encoder;
/// only a sharer ignoring the limits loses frames.
#[derive(Debug, Clone)]
pub struct Budget {
    bytes: f64,
    frames: f64,
    byte_rate: f64,
    frame_rate: f64,
    last: Instant,
}

impl Budget {
    pub fn new(limits: &VideoLimits, fps: u32, now: Instant) -> Self {
        let byte_rate = limits.max_bitrate as f64 / 8.0 * BUDGET_SLACK;
        let frame_rate = fps.min(limits.max_fps).max(1) as f64 * BUDGET_SLACK;
        // Start full, so the first keyframe always fits.
        Self { bytes: byte_rate * BUDGET_BURST_SECS, frames: frame_rate, byte_rate, frame_rate, last: now }
    }

    /// New limits for a running stream: the rates change, but tokens already spent stay spent.
    pub fn update(&mut self, limits: &VideoLimits, fps: u32) {
        let fresh = Budget::new(limits, fps, self.last);
        self.byte_rate = fresh.byte_rate;
        self.frame_rate = fresh.frame_rate;
        self.bytes = self.bytes.min(fresh.bytes);
        self.frames = self.frames.min(fresh.frames);
    }

    /// Takes one frame of `len` bytes if the budget allows it.
    pub fn take(&mut self, len: usize, now: Instant) -> bool {
        let secs = now.saturating_duration_since(self.last).as_secs_f64();
        self.last = now;
        self.bytes = (self.bytes + secs * self.byte_rate).min(self.byte_rate * BUDGET_BURST_SECS);
        self.frames = (self.frames + secs * self.frame_rate).min(self.frame_rate);
        if self.frames < 1.0 || self.bytes < len as f64 {
            return false;
        }
        self.frames -= 1.0;
        self.bytes -= len as f64;
        true
    }
}

/// What a share's sound may use, as a [`Budget`] counts it.
fn sound_limits(limits: &Limits) -> VideoLimits {
    let max_fps = stream_sound::PACKETS_PER_SECOND;
    VideoLimits { max_width: 0, max_height: 0, max_fps, max_bitrate: limits.max_sound_bitrate }
}

// ---------------------------------------------------------------------------------------------
// Relay

/// A frame ready to forward: the relayed stream prefix and the payload.
struct RelayFrame {
    prefix: Bytes,
    payload: Bytes,
    keyframe: bool,
}

/// One viewer's forwarder for one stream.
struct Link {
    tx: mpsc::Sender<Arc<RelayFrame>>,
    /// What it gets now. Changes with a keyframe of what it should get.
    codec: Codec,
    /// Set when this viewer missed a frame: forward nothing until the next keyframe.
    need_key: Arc<AtomicBool>,
}

struct Live {
    /// For each [`Codec`].
    budgets: [Budget; 2],
    sound_budget: Budget,
    links: HashMap<SessionId, Link>,
    /// For each [`Codec`].
    last_key_request: [Option<Instant>; 2],
}

impl Live {
    /// Everyone getting `codec` missed something: they need a keyframe.
    fn need_key(&self, codec: Codec) {
        for link in self.links.values().filter(|link| link.codec == codec) {
            link.need_key.store(true, Ordering::Relaxed);
        }
    }

    /// Who gets a frame, changing over whoever should if it's a keyframe.
    fn takers(&mut self, share: &ShareState, header: &FrameHeader) -> impl Iterator<Item = (SessionId, &mut Link)> {
        let (codec, keyframe) = (header.codec, header.keyframe);
        let for_everyone = header.only && codec == Codec::H264;
        self.links.iter_mut().filter_map(move |(&viewer, link)| {
            if link.codec != codec && keyframe && (for_everyone || share.codec_for(viewer) == codec) {
                link.codec = codec;
            }
            (link.codec == codec).then_some((viewer, link))
        })
    }
}

#[derive(Default)]
struct State {
    registry: Registry,
    live: HashMap<Key, Live>,
}

impl State {
    /// Has `viewer` watch a stream from now on. Returns whether they weren't yet, and whether it's
    /// news that they can (or can't) play AV1.
    fn add_viewer(
        &mut self,
        hub: &Hub,
        viewer: SessionId,
        key: Key,
        sound: bool,
        av1: bool,
    ) -> Result<(bool, bool), ShareError> {
        // Read under the lock, so a voice change can't slip in between and miss this viewer.
        let channel = hub.user(viewer).and_then(|u| u.voice_channel);
        let added = self.registry.watch(viewer, channel, key)?;
        self.registry.listen(viewer, key, sound);
        Ok((added, self.registry.plays_av1(viewer, key, av1)))
    }
}

/// Shared by every connection.
#[derive(Default)]
pub struct Video {
    state: Mutex<State>,
}

/// Whoever is on `session`, unless they're timed out: then they can't share.
fn may_share(ctx: &Ctx, session: SessionId) -> Result<Option<UserInfo>, ShareError> {
    let user = ctx.hub.user(session);
    if user.as_ref().is_some_and(|u| ctx.timeouts.is(&u.uid)) {
        return Err(ShareError::TimedOut);
    }
    Ok(user)
}

impl Video {
    /// Starts or updates one of `sharer`'s streams and announces it.
    pub fn start(&self, ctx: &Ctx, key: Key, request: ShareRequest, limits: &Limits) -> Result<(), ShareError> {
        // Frames arrive on QUIC streams, which browsers and IRC sessions don't have.
        if ctx.hub.handle(key.0).and_then(|(_, link, _)| link?.native().cloned()).is_none() {
            return Err(ShareError::NoVideoLink);
        }
        self.begin(ctx, key, request, limits)
    }

    fn begin(&self, ctx: &Ctx, key: Key, mut request: ShareRequest, limits: &Limits) -> Result<(), ShareError> {
        let hub = &ctx.hub;
        let (accepted, stream_limits) = {
            let mut state = self.state.lock().unwrap();
            // Read under the lock, so a voice change can't slip in between and miss this stream.
            let user = may_share(ctx, key.0)?;
            let channel = user.as_ref().and_then(|u| u.voice_channel);
            request.sound &= user.is_some_and(|u| ctx.may_speak(&u));
            let before = state.registry.request(key);
            let accepted = state.registry.start(key, channel, request, limits)?;
            let stream_limits = limits.for_source(accepted.source);
            let now = Instant::now();
            let live = state.live.entry(key).or_insert_with(|| Live {
                budgets: Codec::ALL.map(|_| Budget::new(&stream_limits, accepted.fps, now)),
                sound_budget: Budget::new(&sound_limits(limits), stream_sound::PACKETS_PER_SECOND, now),
                links: HashMap::new(),
                last_key_request: [None; 2],
            });
            for budget in &mut live.budgets {
                budget.update(&stream_limits, accepted.fps);
            }
            // A restarted encoder begins with a keyframe; until then nobody can decode. Neither
            // turning the sound off nor starting or stopping AV1 restarts one that's running.
            let same_picture =
                before.is_some_and(|b| b != accepted && ShareRequest { sound: b.sound, av1: b.av1, ..accepted } == b);
            if !same_picture {
                for codec in Codec::ALL {
                    live.need_key(codec);
                }
            }
            (accepted, stream_limits)
        };
        if let Some((tx, _, _)) = hub.handle(key.0) {
            let _ = tx.send(ServerMsg::VideoAccepted { stream: key.1, request: accepted, limits: stream_limits });
        }
        self.announce(ctx);
        Ok(())
    }

    /// Ends every stream `sharer` has, telling them `why`. They go on watching other people's.
    pub fn stop_all(&self, ctx: &Ctx, sharer: SessionId, why: &str) {
        let streams = self.state.lock().unwrap().registry.streams_of(sharer);
        for stream in streams {
            self.stop(ctx, (sharer, stream), Some(why));
        }
    }

    /// Ends one of `sharer`'s streams, telling them `why` if the server ended it.
    pub fn stop(&self, ctx: &Ctx, key: Key, why: Option<&str>) {
        let stopped = {
            let mut state = self.state.lock().unwrap();
            state.live.remove(&key);
            state.registry.stop(key).is_some()
        };
        if stopped {
            if let (Some(reason), Some((tx, _, _))) = (why, ctx.hub.handle(key.0)) {
                let _ = tx.send(ServerMsg::VideoStopped { stream: key.1, reason: reason.to_owned() });
            }
            self.announce(ctx);
        }
    }

    pub fn watch(&self, ctx: &Arc<Ctx>, viewer: SessionId, key: Key, sound: bool, av1: bool) -> Result<(), ShareError> {
        let hub = &ctx.hub;
        // IRC sessions have no connection to send video on.
        let Some(conn) = hub.handle(viewer).and_then(|(_, link, _)| link) else { return Ok(()) };
        let changed = {
            let mut state = self.state.lock().unwrap();
            let (added, changed) = state.add_viewer(hub, viewer, key, sound, av1)?;
            if added {
                let (tx, rx) = mpsc::channel(VIEWER_QUEUE);
                let need_key = Arc::new(AtomicBool::new(true));
                let link = Link { tx, codec: state.registry.codec_for(viewer, key), need_key: need_key.clone() };
                if let Some(live) = state.live.get_mut(&key) {
                    live.links.insert(viewer, link);
                }
                let ctx = ctx.clone();
                tokio::spawn(forward(conn, rx, need_key, move || ctx.video.want_keyframe(&ctx.hub, viewer, key)));
            }
            added || changed
        };
        if changed {
            self.want_keyframe(hub, viewer, key);
            self.announce_viewers(ctx, [key.0]);
        }
        Ok(())
    }

    pub fn unwatch(&self, ctx: &Ctx, viewer: SessionId, key: Key) {
        let removed = {
            let mut state = self.state.lock().unwrap();
            if let Some(live) = state.live.get_mut(&key) {
                live.links.remove(&viewer);
            }
            state.registry.unwatch(viewer, key)
        };
        if removed {
            self.announce_viewers(ctx, [key.0]);
        }
    }

    /// `session`'s voice channel changed (or it disconnected, with `None`).
    pub fn moved(&self, ctx: &Ctx, session: SessionId, channel: Option<ChannelId>) {
        let moved = {
            let mut state = self.state.lock().unwrap();
            let moved = state.registry.moved(session, channel);
            for &stream in &moved.stopped {
                state.live.remove(&(session, stream));
            }
            for key in &moved.unwatched {
                if let Some(live) = state.live.get_mut(key) {
                    live.links.remove(&session);
                }
            }
            moved
        };
        if let Some((tx, _, _)) = ctx.hub.handle(session) {
            for &stream in &moved.stopped {
                let _ = tx.send(ServerMsg::VideoStopped { stream, reason: "you left the voice channel".into() });
            }
        }
        if !moved.stopped.is_empty() {
            self.announce(ctx);
        } else {
            self.announce_viewers(ctx, moved.unwatched.iter().map(|key| key.0));
        }
    }

    /// A viewer asked for a keyframe.
    pub fn viewer_wants_keyframe(&self, hub: &Hub, viewer: SessionId, key: Key) {
        let watching = self.state.lock().unwrap().registry.is_watching(viewer, key);
        if watching {
            self.want_keyframe(hub, viewer, key);
        }
    }

    /// Asks the sender for a keyframe in the codec `viewer` should get, each at most every
    /// [`KEYFRAME_REQUEST_INTERVAL`].
    fn want_keyframe(&self, hub: &Hub, viewer: SessionId, key: Key) {
        let codec = {
            let mut state = self.state.lock().unwrap();
            let codec = state.registry.codec_for(viewer, key);
            let Some(live) = state.live.get_mut(&key) else { return };
            let now = Instant::now();
            let last = &mut live.last_key_request[codec as usize];
            if last.is_some_and(|t| now.duration_since(t) < KEYFRAME_REQUEST_INTERVAL) {
                return;
            }
            *last = Some(now);
            codec
        };
        if let Some((tx, _, _)) = hub.handle(key.0) {
            let _ = tx.send(ServerMsg::KeyframeRequested { stream: key.1, av1: codec == Codec::Av1 });
        }
    }

    /// Whether `sharer` is sending any stream at all.
    pub fn is_sharing(&self, sharer: SessionId) -> bool {
        self.state.lock().unwrap().live.keys().any(|(session, _)| *session == sharer)
    }

    /// Sends every session (or just those of identity `only`) the streams in channels it can
    /// see. Holds the lock while sending so concurrent announcements can't arrive out of order.
    pub fn announce_to(&self, ctx: &Ctx, only: Option<&str>) {
        let state = self.state.lock().unwrap();
        // Read under the lock, so an announcement waiting for it can't send what someone may no
        // longer see after a newer one went out.
        let (channels, roles) = (ctx.channels(), ctx.roles());
        let streams = state.registry.list();
        ctx.hub.send_each(only, |u| ServerMsg::VideoStreams(visible_streams(&streams, &channels, &roles, u)));
    }

    fn announce(&self, ctx: &Ctx) {
        self.announce_to(ctx, None);
    }

    /// Tells `sharers` who's watching them, when that's all that changed. Only their apps go by it.
    /// Under the lock, as in [`Self::announce_to`].
    fn announce_viewers(&self, ctx: &Ctx, sharers: impl IntoIterator<Item = SessionId>) {
        let sharers: BTreeSet<_> = sharers.into_iter().collect();
        if sharers.is_empty() {
            return;
        }
        let state = self.state.lock().unwrap();
        let (channels, roles) = (ctx.channels(), ctx.roles());
        let streams = state.registry.list();
        for sharer in sharers {
            if let Some((tx, _, user)) = ctx.hub.handle(sharer) {
                let _ = tx.send(ServerMsg::VideoStreams(visible_streams(&streams, &channels, &roles, &user)));
            }
        }
    }

    /// [`Self::start`] for a test session, which has no connection to send frames on.
    #[cfg(test)]
    pub fn start_unlinked(&self, ctx: &Ctx, key: Key, request: ShareRequest) -> Result<(), ShareError> {
        self.begin(ctx, key, request, &ctx.video_limits())
    }

    /// [`Self::watch`] for a test session, which has no connection to send frames on.
    #[cfg(test)]
    pub fn watch_unlinked(&self, ctx: &Ctx, viewer: SessionId, key: Key) -> Result<(), ShareError> {
        self.state.lock().unwrap().add_viewer(&ctx.hub, viewer, key, true, false)?;
        self.announce_viewers(ctx, [key.0]);
        Ok(())
    }

    /// Who a stream's sound goes to.
    #[cfg(test)]
    pub fn heard_by(&self, ctx: &Ctx, key: Key) -> Vec<SessionId> {
        let state = self.state.lock().unwrap();
        state.registry.listeners(key).map_or_else(Vec::new, |l| ctx.hub.hears_stream(key.0, l))
    }

    /// Every stream and who's watching it.
    #[cfg(test)]
    pub fn streams(&self) -> Vec<VideoStream> {
        self.state.lock().unwrap().registry.list()
    }

    /// Forwards a packet of a share's sound to the viewers that should hear it.
    pub fn relay_sound(&self, ctx: &Ctx, sharer: SessionId, packet: &[u8]) {
        let Some(sound) = stream_sound::decode_outgoing(packet) else { return };
        let key = (sharer, sound.stream);
        let listeners = {
            let mut state = self.state.lock().unwrap();
            let State { registry, live } = &mut *state;
            let (Some(listeners), Some(live)) = (registry.listeners(key), live.get_mut(&key)) else { return };
            if !live.sound_budget.take(sound.opus.len(), Instant::now()) {
                return;
            }
            ctx.hub.stream_listeners(sharer, listeners, |u| ctx.may_speak(u))
        };
        if !listeners.is_empty() {
            let relayed = Bytes::from(voice::relay(sharer, packet));
            for link in listeners {
                link.send_datagram(relayed.clone());
            }
        }
    }

    /// Forwards one frame from `sharer` to the viewers of the stream it belongs to.
    fn relay(&self, hub: &Hub, sharer: SessionId, frame: Frame, limits: &Limits) {
        let key = (sharer, frame.header.stream);
        let frame_header = frame.header;
        let codec = frame_header.codec;
        let mut behind = None;
        {
            let mut state = self.state.lock().unwrap();
            let State { registry, live } = &mut *state;
            let (Some(share), Some(live)) = (registry.shares.get(&key), live.get_mut(&key)) else { return };
            let request = share.request;
            // Not agreed (any more).
            if codec == Codec::Av1 && !request.av1 {
                return;
            }
            let limits = limits.for_source(request.source);
            let (w, h) = (u32::from(frame.header.width), u32::from(frame.header.height));
            let fits = w <= limits.max_width && h <= limits.max_height;
            if !fits || !live.budgets[codec as usize].take(frame.payload.len(), Instant::now()) {
                // Everyone just lost a frame: they need a keyframe once the sender is back
                // within limits.
                live.need_key(codec);
                tracing::debug!(
                    sharer,
                    stream = key.1,
                    w,
                    h,
                    len = frame.payload.len(),
                    "dropped a frame over the limits"
                );
                return;
            }
            if live.links.is_empty() {
                return;
            }
            let relayed = Arc::new(RelayFrame {
                prefix: Bytes::copy_from_slice(&video::relayed_prefix(sharer, &frame.header)),
                payload: Bytes::from(frame.payload),
                keyframe: frame_header.keyframe,
            });
            for (viewer, link) in live.takers(share, &frame_header) {
                if link.tx.try_send(relayed.clone()).is_err() {
                    // Its forwarder is behind: drop to the next keyframe.
                    link.need_key.store(true, Ordering::Relaxed);
                    behind = Some(viewer);
                }
            }
        }
        if let Some(viewer) = behind {
            self.want_keyframe(hub, viewer, key);
        }
    }
}

/// Reads frame streams from one connection and relays them. Runs for the connection's life.
pub async fn receive(conn: quinn::Connection, sharer: SessionId, ctx: Arc<crate::Ctx>) {
    let uploads = Arc::new(Semaphore::new(CONCURRENT_UPLOADS));
    while let Ok(mut recv) = conn.accept_uni().await {
        let Ok(permit) = uploads.clone().acquire_owned().await else { break };
        let ctx = ctx.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let mut kind = [0u8; 1];
            let ok = recv.read_exact(&mut kind).await.is_ok();
            if !ok || kind[0] != video::STREAM_VIDEO_FRAME || !ctx.video.is_sharing(sharer) {
                let _ = recv.stop(0u32.into());
                return;
            }
            match tokio::time::timeout(UPLOAD_TIMEOUT, video::read_outgoing(&mut recv)).await {
                Ok(Ok(frame)) => {
                    let limits = ctx.video_limits();
                    ctx.video.relay(&ctx.hub, sharer, frame, &limits);
                }
                Ok(Err(e)) => tracing::debug!(sharer, "bad frame stream: {e}"),
                Err(_) => {
                    let _ = recv.stop(0u32.into());
                }
            }
        });
    }
}

/// The streams in `streams` that `user` can see: those in channels it may view. Who watches is only
/// said of its own, as only the sender's app goes by it.
fn visible_streams(streams: &[VideoStream], channels: &[Channel], roles: &[Role], user: &UserInfo) -> Vec<VideoStream> {
    let sees = |id| {
        channels
            .iter()
            .find(|c| c.id == id)
            .is_some_and(|c| user.channel_permissions(roles, c).has(Permissions::VIEW_CHANNELS))
    };
    let seen = streams.iter().filter(|s| sees(s.channel));
    seen.map(|s| {
        let own = |sessions: &[SessionId]| if s.session == user.session { sessions.to_vec() } else { Vec::new() };
        VideoStream { viewers: own(&s.viewers), av1_viewers: own(&s.av1_viewers), ..s.clone() }
    })
    .collect()
}

/// Sends one stream's frames to one viewer until the link is dropped.
async fn forward(
    conn: crate::link::Link,
    mut rx: mpsc::Receiver<Arc<RelayFrame>>,
    need_key: Arc<AtomicBool>,
    want_keyframe: impl Fn() + Send + Sync + 'static,
) {
    let want_keyframe = Arc::new(want_keyframe);
    // Send time of each frame not yet acknowledged, oldest first.
    let mut in_flight: VecDeque<(Instant, Arc<AtomicBool>)> = VecDeque::new();
    loop {
        // Wakes up now and then while the screen is still, so a keyframe request that was
        // throttled or whose keyframe had to be skipped is retried instead of freezing the viewer.
        let frame = match tokio::time::timeout(KEYFRAME_REQUEST_INTERVAL, rx.recv()).await {
            Ok(Some(frame)) => frame,
            Ok(None) => break,
            Err(_) => {
                if need_key.load(Ordering::Relaxed) {
                    want_keyframe();
                }
                continue;
            }
        };
        while in_flight.front().is_some_and(|(_, done)| done.load(Ordering::Relaxed)) {
            in_flight.pop_front();
        }
        let backlog = MAX_BACKLOG.max(conn.rtt() * 3);
        if in_flight.front().is_some_and(|(sent, _)| sent.elapsed() > backlog) {
            need_key.store(true, Ordering::Relaxed);
            want_keyframe();
            continue;
        }
        if need_key.load(Ordering::Relaxed) {
            if !frame.keyframe {
                want_keyframe();
                continue;
            }
            need_key.store(false, Ordering::Relaxed);
        }
        // A viewer that stops granting streams mustn't pin this task (and its queue) forever.
        let mut send = match tokio::time::timeout(STALE_AFTER, conn.open_uni()).await {
            Ok(Ok(send)) => send,
            Ok(Err(_)) => break,
            Err(_) => {
                need_key.store(true, Ordering::Relaxed);
                want_keyframe();
                continue;
            }
        };
        // Below the control stream, so chat and moderation never wait behind video.
        let _ = send.set_priority(-1);
        let written = async {
            send.write_all(&frame.prefix).await?;
            send.write_all(&frame.payload).await?;
            send.finish()?;
            anyhow::Ok(())
        };
        if tokio::time::timeout(STALE_AFTER, written).await.map_or(true, |r| r.is_err()) {
            let _ = send.reset(0u32.into());
            need_key.store(true, Ordering::Relaxed);
            want_keyframe();
            continue;
        }
        let done = Arc::new(AtomicBool::new(false));
        in_flight.push_back((Instant::now(), done.clone()));
        let (need_key, want_keyframe) = (need_key.clone(), want_keyframe.clone());
        tokio::spawn(async move {
            // Acknowledged in full is `Ok(None)`; a timeout or the viewer stopping the stream
            // means the frame never made it, and if the screen then stays still nothing else
            // would replace it.
            if !matches!(tokio::time::timeout(STALE_AFTER, send.stopped()).await, Ok(Ok(None))) {
                let _ = send.reset(0u32.into());
                need_key.store(true, Ordering::Relaxed);
                want_keyframe();
            }
            done.store(true, Ordering::Relaxed);
        });
    }
}

#[cfg(test)]
mod tests {
    use fireside_proto::video::ShareSource;
    use fireside_proto::{ChannelKind, ClientMsg};

    use super::*;
    use crate::conn::tests::{Device, server};

    const LIMITS: VideoLimits = VideoLimits { max_width: 1920, max_height: 1080, max_fps: 30, max_bitrate: 4_000_000 };
    const CAMERA: VideoLimits = VideoLimits { max_width: 1280, max_height: 720, max_fps: 30, max_bitrate: 2_000_000 };
    const ALL: Limits =
        Limits { screen: LIMITS, camera: CAMERA, max_cameras: 2, max_sound_bitrate: 128_000, browsers: true };

    fn request(width: u32, height: u32, fps: u32) -> ShareRequest {
        ShareRequest { source: ShareSource::Screen, width, height, fps, sound: false, av1: false }
    }

    fn camera(width: u32, height: u32, fps: u32) -> ShareRequest {
        ShareRequest { source: ShareSource::Camera, width, height, fps, sound: false, av1: false }
    }

    /// What `device` was told about streams since last time: for each list, the streams in it and who
    /// watches them.
    fn told(device: &mut Device) -> Vec<Vec<(Key, Vec<SessionId>)>> {
        let lists = device.received().into_iter().filter_map(|m| match m {
            ServerMsg::VideoStreams(list) => Some(list),
            _ => None,
        });
        lists.map(|list| list.into_iter().map(|s| ((s.session, s.stream), s.viewers)).collect()).collect()
    }

    #[tokio::test]
    async fn only_the_sharer_hears_who_is_watching() {
        let s = server().await;
        let ctx = &s.ctx;
        let lounge = ctx.channels().iter().find(|c| c.kind == ChannelKind::Voice).unwrap().id;
        // Ash shares from their PC. Dee isn't in the call.
        let mut pc = Device::connect(ctx, "ash", true).await;
        let mut phone = Device::connect(ctx, "ash", true).await;
        let mut bo = Device::connect(ctx, "bo", false).await;
        let mut cy = Device::connect(ctx, "cy", false).await;
        let mut dee = Device::connect(ctx, "dee", false).await;
        for device in [&mut pc, &mut bo, &mut cy] {
            device.send(ClientMsg::JoinVoice { channel: lounge }).await;
        }
        let (screen, cam, theirs) = ((pc.session(), 0), (pc.session(), 1), (cy.session(), 0));
        let (b, c) = (bo.session(), cy.session());
        let nobody = |keys: &[Key]| vec![keys.iter().map(|&key| (key, vec![])).collect::<Vec<_>>()];
        let quiet = Vec::<Vec<(Key, Vec<SessionId>)>>::new();

        ctx.video.start_unlinked(ctx, screen, request(1280, 720, 30)).unwrap();
        for device in [&mut pc, &mut phone, &mut bo, &mut cy, &mut dee] {
            assert_eq!(told(device), nobody(&[screen]), "it started");
        }
        ctx.video.watch_unlinked(ctx, b, screen).unwrap();
        ctx.video.watch_unlinked(ctx, c, screen).unwrap();
        assert_eq!(told(&mut pc), [[(screen, vec![b])], [(screen, vec![b, c])]]);
        for device in [&mut phone, &mut bo, &mut cy, &mut dee] {
            assert_eq!(told(device), quiet, "someone watches");
        }

        // Someone who connects meanwhile, and the sharer's own list sent again.
        let mut eve = Device::connect(ctx, "eve", false).await;
        ctx.video.announce_to(ctx, Some("eve"));
        assert_eq!(told(&mut eve), nobody(&[screen]));
        ctx.video.announce_to(ctx, Some("ash"));
        assert_eq!(told(&mut pc), [[(screen, vec![b, c])]]);
        assert_eq!(told(&mut phone), nobody(&[screen]));

        // A change to the share, and a camera: news for everyone, but not who watches.
        ctx.video.start_unlinked(ctx, screen, request(640, 360, 30)).unwrap();
        ctx.video.start_unlinked(ctx, cam, camera(640, 360, 30)).unwrap();
        let watched = (screen, vec![b, c]);
        assert_eq!(told(&mut pc), [vec![watched.clone()], vec![watched, (cam, vec![])]]);
        for device in [&mut phone, &mut bo, &mut cy, &mut dee, &mut eve] {
            assert_eq!(told(device), [nobody(&[screen]), nobody(&[screen, cam])].concat());
        }

        // Each sharer hears once that Bo left, however many of their streams Bo watched.
        ctx.video.start_unlinked(ctx, theirs, request(1280, 720, 30)).unwrap();
        ctx.video.watch_unlinked(ctx, b, cam).unwrap();
        ctx.video.watch_unlinked(ctx, b, theirs).unwrap();
        for device in [&mut pc, &mut phone, &mut bo, &mut cy, &mut dee, &mut eve] {
            told(device);
        }
        bo.send(ClientMsg::LeaveVoice).await;
        assert_eq!(told(&mut pc), [[(screen, vec![c]), (cam, vec![]), (theirs, vec![])]]);
        assert_eq!(told(&mut cy), nobody(&[screen, cam, theirs]));
        for device in [&mut phone, &mut bo, &mut dee, &mut eve] {
            assert_eq!(told(device), quiet, "someone left");
        }
        ctx.video.unwatch(ctx, c, screen);
        // They weren't watching any more: no news.
        ctx.video.unwatch(ctx, c, screen);
        assert_eq!(told(&mut pc), nobody(&[screen, cam, theirs]));
        assert_eq!(told(&mut cy), quiet);

        // Cy leaves, whose own share ends with that: news for everyone.
        ctx.video.watch_unlinked(ctx, c, screen).unwrap();
        told(&mut pc);
        cy.send(ClientMsg::LeaveVoice).await;
        for device in [&mut pc, &mut phone, &mut bo, &mut cy, &mut dee, &mut eve] {
            assert_eq!(told(device), nobody(&[screen, cam]));
        }
    }

    #[test]
    fn updating_a_share_does_not_refill_its_budget() {
        let now = Instant::now();
        let mut budget = Budget::new(&LIMITS, 30, now);
        while budget.take(10_000, now) {}
        // A resize (or a client re-sending Start) mustn't buy more bandwidth.
        budget.update(&LIMITS, 30);
        assert!(!budget.take(10_000, now));
    }

    #[test]
    fn only_people_in_voice_can_share_and_requests_are_clamped() {
        let mut r = Registry::default();
        assert_eq!(r.start((1, 0), None, request(1920, 1080, 30), &ALL), Err(ShareError::NotInVoice));
        let accepted = r.start((1, 0), Some(10), request(2560, 1440, 60), &ALL).unwrap();
        assert_eq!(accepted, request(1920, 1080, 30));
        assert_eq!(r.list().len(), 1);
        assert_eq!(r.list()[0].channel, 10);
        // Cameras get the camera limits.
        assert_eq!(r.start((1, 1), Some(10), camera(1920, 1080, 60), &ALL).unwrap(), camera(1280, 720, 30));
    }

    #[test]
    fn one_screen_and_a_few_cameras_per_person() {
        let mut r = Registry::default();
        r.start((1, 0), Some(10), request(1280, 720, 30), &ALL).unwrap();
        assert_eq!(r.start((1, 5), Some(10), request(1280, 720, 30), &ALL), Err(ShareError::AlreadySharingScreen));
        // Restarting the same stream is an update, not a second share.
        assert!(r.start((1, 0), Some(10), request(1920, 1080, 30), &ALL).is_ok());
        r.start((1, 1), Some(10), camera(640, 480, 30), &ALL).unwrap();
        r.start((1, 2), Some(10), camera(640, 480, 30), &ALL).unwrap();
        assert_eq!(r.start((1, 3), Some(10), camera(640, 480, 30), &ALL), Err(ShareError::TooManyCameras(2)));
        assert!(r.start((1, 2), Some(10), camera(1280, 720, 30), &ALL).is_ok());
        // Someone else's cameras don't count against yours.
        r.start((2, 1), Some(10), camera(640, 480, 30), &ALL).unwrap();
        assert_eq!(r.list().len(), 4);
        let off = Limits { max_cameras: 0, ..ALL };
        assert_eq!(r.start((3, 1), Some(10), camera(640, 480, 30), &off), Err(ShareError::CamerasOff));
        assert_eq!(ShareError::TooManyCameras(1).to_string(), "this server allows 1 camera at once");
        assert_eq!(ShareError::TooManyCameras(2).to_string(), "this server allows 2 cameras at once");
    }

    #[test]
    fn viewers_get_av1_only_if_they_can_play_it_and_change_over_at_a_keyframe() {
        let mut state = State::default();
        let key = (1, 0);
        let start = |state: &mut State, av1| {
            state.registry.start(key, Some(10), ShareRequest { av1, ..request(1280, 720, 30) }, &ALL).unwrap();
        };
        start(&mut state, false);
        let now = Instant::now();
        let mut live = Live {
            budgets: Codec::ALL.map(|_| Budget::new(&LIMITS, 30, now)),
            sound_budget: Budget::new(&LIMITS, 30, now),
            links: HashMap::new(),
            last_key_request: [None; 2],
        };
        for (viewer, av1) in [(2, true), (3, false)] {
            state.registry.watch(viewer, Some(10), key).unwrap();
            assert_eq!(state.registry.plays_av1(viewer, key, av1), av1);
            let link = Link { tx: mpsc::channel(1).0, codec: Codec::H264, need_key: Arc::default() };
            live.links.insert(viewer, link);
        }
        let header = |codec, keyframe| FrameHeader {
            codec,
            only: false,
            keyframe,
            stream: 0,
            seq: 0,
            captured_us: 0,
            width: 1280,
            height: 720,
        };
        let mut take = |state: &State, header| {
            let mut got: Vec<_> =
                live.takers(&state.registry.shares[&key], &header).map(|(viewer, _)| viewer).collect();
            got.sort();
            got
        };
        let mut get = |state: &State, codec, keyframe| take(state, header(codec, keyframe));
        let (h264, av1) = (Codec::H264, Codec::Av1);
        assert_eq!(get(&state, h264, true), [2, 3]);
        assert!(state.registry.list()[0].av1_viewers.is_empty(), "there's no AV1 to have");
        // Offered: whoever can play it stays with H.264 until there's a keyframe.
        start(&mut state, true);
        assert!(get(&state, av1, false).is_empty());
        assert_eq!(get(&state, h264, false), [2, 3]);
        assert_eq!(get(&state, av1, true), [2]);
        assert_eq!((get(&state, h264, true), get(&state, av1, false)), (vec![3], vec![2]));
        // It turns out not to play for them, and then it does.
        assert!(state.registry.plays_av1(2, key, false) && !state.registry.plays_av1(2, key, false));
        assert_eq!(get(&state, av1, false), [2]);
        assert_eq!(get(&state, h264, true), [2, 3]);
        assert!(get(&state, av1, true).is_empty());
        assert!(state.registry.plays_av1(2, key, true));
        assert_eq!(get(&state, av1, true), [2]);
        assert_eq!(state.registry.list()[0].av1_viewers, [2]);
        // The sharer's AV1 is gone for now, and later back.
        let only = FrameHeader { only: true, ..header(h264, true) };
        assert_eq!(take(&state, FrameHeader { keyframe: false, ..only }), [3]);
        assert_eq!(take(&state, only), [2, 3]);
        assert_eq!(take(&state, header(h264, false)), [2, 3]);
        assert_eq!(take(&state, header(av1, true)), [2]);
        let mut get = |state: &State, codec, keyframe| take(state, header(codec, keyframe));
        // Taken back, by the sharer.
        start(&mut state, false);
        assert_eq!(get(&state, h264, false), [3]);
        assert_eq!(get(&state, h264, true), [2, 3]);
        // Nobody who isn't watching can play anything.
        state.registry.unwatch(2, key);
        assert!(!state.registry.plays_av1(2, key, true));
        assert!(state.registry.list()[0].av1_viewers.is_empty());
    }

    #[test]
    fn viewers_must_be_in_the_same_channel() {
        let mut r = Registry::default();
        r.start((1, 0), Some(10), request(1280, 720, 30), &ALL).unwrap();
        assert_eq!(r.watch(2, Some(11), (1, 0)), Err(ShareError::OtherChannel));
        assert_eq!(r.watch(2, None, (1, 0)), Err(ShareError::OtherChannel));
        assert_eq!(r.watch(1, Some(10), (1, 0)), Err(ShareError::OwnShare));
        assert_eq!(r.watch(3, Some(10), (9, 0)), Err(ShareError::NotSharing));
        assert_eq!(r.watch(3, Some(10), (1, 1)), Err(ShareError::NotSharing));
        assert_eq!(r.watch(2, Some(10), (1, 0)), Ok(true));
        assert_eq!(r.watch(2, Some(10), (1, 0)), Ok(false));
        assert_eq!(r.viewers((1, 0)).collect::<Vec<_>>(), vec![2]);
        // Nobody else gets frames: not the sharer, not people who didn't ask.
        assert!(!r.is_watching(1, (1, 0)));
        assert!(!r.is_watching(3, (1, 0)));
        assert!(r.unwatch(2, (1, 0)));
        assert_eq!(r.viewers((1, 0)).count(), 0);
    }

    #[test]
    fn watching_one_stream_is_not_watching_the_others() {
        let mut r = Registry::default();
        r.start((1, 0), Some(10), request(1280, 720, 30), &ALL).unwrap();
        r.start((1, 1), Some(10), camera(640, 480, 30), &ALL).unwrap();
        r.watch(2, Some(10), (1, 1)).unwrap();
        assert!(r.is_watching(2, (1, 1)));
        assert!(!r.is_watching(2, (1, 0)));
        assert_eq!(r.stop((1, 1)).map(|v| v.len()), Some(1));
        assert!(r.request((1, 0)).is_some());
    }

    #[test]
    fn sound_goes_only_to_viewers_that_asked_for_it() {
        let loud = ShareRequest { sound: true, ..request(1280, 720, 30) };
        let mut r = Registry::default();
        assert_eq!(r.start((1, 0), Some(10), loud, &ALL), Ok(loud));
        assert!(r.list()[0].sound);
        // Watching doesn't bring the sound by itself (older apps don't ask), and asking for it
        // without watching doesn't either.
        r.watch(2, Some(10), (1, 0)).unwrap();
        r.watch(3, Some(10), (1, 0)).unwrap();
        r.listen(3, (1, 0), true);
        r.listen(4, (1, 0), true);
        let listeners = |r: &Registry| r.listeners((1, 0)).map(|l| l.iter().copied().collect::<Vec<_>>());
        assert_eq!(listeners(&r), Some(vec![3]));
        // It ends with the watching, however that ends.
        r.unwatch(3, (1, 0));
        assert_eq!(listeners(&r), Some(vec![]));
        r.listen(2, (1, 0), true);
        r.moved(2, Some(20));
        r.watch(2, Some(10), (1, 0)).unwrap();
        assert_eq!(listeners(&r), Some(vec![]));
        // Turned off while sharing: there's none to pass on, though they still ask for it.
        r.listen(2, (1, 0), true);
        r.start((1, 0), Some(10), request(1280, 720, 30), &ALL).unwrap();
        assert_eq!(listeners(&r), None);
        assert_eq!(r.viewers((1, 0)).count(), 1);
    }

    #[test]
    fn sound_needs_a_screen_share_and_a_server_that_allows_it() {
        let mut r = Registry::default();
        let with_sound = |r: ShareRequest| ShareRequest { sound: true, ..r };
        let camera = r.start((1, 1), Some(10), with_sound(camera(640, 480, 30)), &ALL).unwrap();
        assert!(!camera.sound);
        let off = ScreenShareConfig { max_sound_kbps: 0, ..Default::default() };
        let off = limits(&off, &CameraConfig::default());
        assert_eq!(off.max_sound_bitrate, 0);
        assert!(!r.start((1, 0), Some(10), with_sound(request(640, 480, 30)), &off).unwrap().sound);
        // On by default, and kept to what fits a packet.
        let rate =
            |kbps| limits(&ScreenShareConfig { max_sound_kbps: kbps, ..Default::default() }, &CameraConfig::default());
        assert_eq!(limits(&ScreenShareConfig::default(), &CameraConfig::default()).max_sound_bitrate, 128_000);
        assert_eq!((rate(1).max_sound_bitrate, rate(u32::MAX).max_sound_bitrate), (32_000, 256_000));
        // An older config file has no such setting.
        let old: ScreenShareConfig = toml::from_str("max_bitrate_kbps = 5000").unwrap();
        assert_eq!((old.max_bitrate_kbps, old.max_sound_kbps), (5000, 128));
    }

    #[test]
    fn sound_has_a_budget_of_its_own() {
        let start = Instant::now();
        let packets = |len: usize, per_second: u64| {
            let mut b = Budget::new(&sound_limits(&ALL), stream_sound::PACKETS_PER_SECOND, start);
            let sent =
                (0..per_second * 10).filter(|i| b.take(len, start + Duration::from_micros(i * 1_000_000 / per_second)));
            sent.count()
        };
        // What an app sends at the full rate all gets through; four times that doesn't.
        assert_eq!(packets(320, 50), 500);
        assert!((500..800).contains(&packets(320, 200)));
        assert!((125..200).contains(&packets(1000 + 280, 50)));
    }

    #[test]
    fn moving_away_ends_watching_and_sharing() {
        let mut r = Registry::default();
        r.start((1, 0), Some(10), request(1280, 720, 30), &ALL).unwrap();
        r.start((1, 1), Some(10), camera(640, 480, 30), &ALL).unwrap();
        r.start((4, 0), Some(20), request(1280, 720, 30), &ALL).unwrap();
        r.watch(2, Some(10), (1, 0)).unwrap();
        r.watch(2, Some(10), (1, 1)).unwrap();
        r.watch(3, Some(10), (1, 0)).unwrap();

        // A viewer moves to another channel: they stop watching, the streams go on.
        assert_eq!(r.moved(2, Some(20)), Moved { stopped: vec![], unwatched: vec![(1, 0), (1, 1)] });
        assert_eq!(r.viewers((1, 0)).collect::<Vec<_>>(), vec![3]);
        // Staying in the same channel changes nothing.
        assert!(!r.moved(3, Some(10)).changed());
        // The sender moves: all their streams end.
        assert_eq!(r.moved(1, Some(20)), Moved { stopped: vec![0, 1], unwatched: vec![] });
        assert_eq!(r.request((1, 0)), None);
        assert_eq!(r.request((1, 1)), None);
        // A disconnect ends both.
        r.watch(2, Some(20), (4, 0)).unwrap();
        assert_eq!(r.moved(2, None), Moved { stopped: vec![], unwatched: vec![(4, 0)] });
        assert_eq!(r.moved(4, None), Moved { stopped: vec![0], unwatched: vec![] });
        assert!(r.list().is_empty());
    }

    #[test]
    fn restarting_a_share_keeps_viewers() {
        let mut r = Registry::default();
        r.start((1, 0), Some(10), request(1920, 1080, 30), &ALL).unwrap();
        r.watch(2, Some(10), (1, 0)).unwrap();
        r.start((1, 0), Some(10), request(1280, 720, 15), &ALL).unwrap();
        assert_eq!(r.viewers((1, 0)).collect::<Vec<_>>(), vec![2]);
        assert_eq!(r.request((1, 0)), Some(request(1280, 720, 15)));
        assert_eq!(r.stop((1, 0)).map(|v| v.len()), Some(1));
        assert_eq!(r.stop((1, 0)), None);
    }
    #[test]
    fn budget_caps_bitrate_and_frame_rate() {
        let start = Instant::now();
        let mut b = Budget::new(&LIMITS, 30, start);
        // Over a simulated 10 seconds a sharer sending 3x the cap gets roughly the cap through.
        let frame = (LIMITS.max_bitrate / 8 / 30 * 3) as usize;
        let mut sent = 0usize;
        for i in 0..300u64 {
            let now = start + Duration::from_millis(i * 1000 / 30);
            if b.take(frame, now) {
                sent += frame;
            }
        }
        let bps = sent as f64 * 8.0 / 10.0;
        let cap = LIMITS.max_bitrate as f64;
        // At most the slack over the cap, plus the initial burst spread over the 10 seconds.
        assert!(bps <= cap * BUDGET_SLACK * (1.0 + BUDGET_BURST_SECS / 10.0) + 1.0, "{bps} over {cap}");
        assert!(bps >= cap, "{bps} far under {cap}");

        // Frames: 120 fps of tiny frames gets ~30 * slack through per second.
        let mut b = Budget::new(&LIMITS, 30, start);
        let passed = (0..120u64).filter(|i| b.take(10, start + Duration::from_micros(i * 1_000_000 / 120))).count();
        assert!((30..=80).contains(&passed), "{passed}");
    }
}
