//! The sending pipeline (screen shares and cameras): capture, pace to the frame rate, scale,
//! convert, encode, hand off.
//!
//! Runs on its own thread. Latency stays low because nothing queues: capture keeps only the newest
//! frame, the pipeline takes one per frame interval, and when the network says it's backed up
//! ([`FrameSink::ready`]) the frame isn't encoded at all. That lowers the frame rate instead of
//! adding delay, and the encoder's references stay intact, so no keyframe is needed afterwards.
//! The network also says how many bits per second it has room for ([`FrameSink::bitrate`]).
//!
//! Everyone gets H.264, except viewers that can play AV1 if the graphics card can make it
//! ([`Sharer::set_av1_viewers`]). While there are viewers for both, each picture is encoded twice,
//! and the two share the bitrate there's room for.
//!
//! While nobody is watching ([`Sharer::set_watched`]) nothing is encoded or sent either, once a
//! first frame has gone out. Capture and your own preview carry on, and the newest picture is kept,
//! so whoever comes next starts with a keyframe of what's there now.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use fireside_proto::video::{Codec, FrameHeader, SCREEN_STREAM, StreamId, VideoLimits};

use crate::camera::{self, CameraId};
use crate::capture::{self, Capture, CapturedFrame, Next, SourceId};
use crate::codec::{self, Av1Encoder, Av1Outcome, Encoded, Encoder};
use crate::convert;
use crate::preview::{Mirrored, Preview};
use crate::share_preview::SharePreview;
use crate::synthetic::TestPattern;
use crate::{Resolution, output_size};

/// Keyframes are forced at most this often, however many viewers ask.
const MIN_KEYFRAME_INTERVAL: Duration = Duration::from_millis(300);
/// Sequence number of the next frame sent on each stream id in each [`Codec`]. One counter for the
/// whole process, so a later share on the same id is always ahead of an earlier one and viewers never
/// take its frames for stale ones, while streams running side by side each count without gaps.
static NEXT_SEQ: [[AtomicU32; 256]; 2] = [const { [const { AtomicU32::new(0) }; 256] }; 2];

/// How long to wait for a changed frame before checking for stop and keyframe requests.
const IDLE_WAIT: Duration = Duration::from_millis(100);
/// A keyframe request means someone is watching, whatever [`Sharer::set_watched`] last said, for
/// this long. The news that they are is right behind it, unless they've left again.
const REQUEST_COUNTS_FOR: Duration = Duration::from_secs(3);

/// How long the encoder may go on skipping the last picture of a still screen. After that it's
/// made a keyframe, which is never skipped.
const MAX_SKIPPING: Duration = Duration::from_millis(300);

/// Size and frame rate choices for a share.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShareConfig {
    pub fps: u32,
    pub resolution: Resolution,
    /// The server's limits (from `ScreenShareLimits` or `ScreenShareAccepted`).
    pub limits: VideoLimits,
}

/// One encoded frame, ready to send.
#[derive(Debug, Clone)]
pub struct EncodedFrame {
    pub header: FrameHeader,
    pub data: Vec<u8>,
}

/// Where encoded frames go (the network).
pub trait FrameSink: Send + 'static {
    /// `false` while the network is backed up. The frame is then skipped before encoding.
    fn ready(&mut self) -> bool;
    fn send(&mut self, frame: EncodedFrame);
    /// Bits per second there's room for now, for a stream that would use `wanted` if it could.
    /// Asked before each frame is encoded.
    fn bitrate(&mut self, wanted: u32) -> u32 {
        wanted
    }
    /// A frame sent earlier was abandoned. The sharer then sends a keyframe, so viewers recover
    /// even if nothing on screen changes again.
    fn take_lost(&mut self) -> bool {
        false
    }
}

/// The share's numbers, for the sharer's stats.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ShareStats {
    /// Encoded size.
    pub width: u32,
    pub height: u32,
    /// Captured size.
    pub source_width: u32,
    pub source_height: u32,
    /// Frames sent per second, over the last second.
    pub fps: f32,
    /// Bits per second sent, over the last second.
    pub bitrate: u32,
    /// What the encoder aims for.
    pub target_bitrate: u32,
    pub frames: u64,
    pub keyframes: u64,
    /// Frames not encoded because the network was backed up.
    pub skipped: u64,
    /// Average time to scale, convert and encode one frame, over the last second.
    pub encode_ms: f32,
    /// The graphics card encoded the last frame, not the processor.
    pub hardware: bool,
    /// What the last frame was encoded as. Both while there are viewers for both.
    pub h264: bool,
    pub av1: bool,
    /// Nobody is watching, so nothing is encoded or sent.
    pub paused: bool,
}

/// What happened to a running share.
#[derive(Debug, Clone, PartialEq)]
pub enum SharerEvent {
    /// The encoded size is now this: the first frame's, or a new one (a window was resized). Also
    /// reported while nobody is watching.
    Resized { width: u32, height: u32 },
    /// Encoding AV1 failed, so there won't be any (more). The share goes on in H.264.
    Av1Failed(String),
    /// The share can't go on: the window closed, the camera was unplugged, or encoding failed.
    Ended(String),
}

/// Which of the viewers get AV1 as soon as there is some.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Av1Viewers {
    #[default]
    None,
    Some,
    All,
}

/// What the server said about who's watching.
#[derive(Default)]
struct Audience {
    /// It's certain that nobody is.
    empty: bool,
    /// The last time a viewer needed a keyframe.
    asked: Option<Instant>,
    av1: Av1Viewers,
}

impl Audience {
    fn gone(&self) -> bool {
        self.empty && self.asked.is_none_or(|t| t.elapsed() >= REQUEST_COUNTS_FOR)
    }
}

struct Control {
    stop: AtomicBool,
    /// For each [`Codec`].
    keyframe: [AtomicBool; 2],
    audience: Mutex<Audience>,
    config: Mutex<ShareConfig>,
    stats: Mutex<ShareStats>,
    /// Self-view: a small copy of each captured frame.
    preview: Mutex<Option<Preview>>,
    /// The same for a screen share, made from the frames sent.
    share_preview: Mutex<Option<SharePreview>>,
}

impl Control {
    fn ask_key(&self, codec: Codec) {
        self.keyframe[codec as usize].store(true, Ordering::Relaxed);
    }

    fn wants_key(&self, codec: Codec) -> bool {
        self.keyframe[codec as usize].load(Ordering::Relaxed)
    }
}

/// What has been sent in one codec.
#[derive(Default)]
struct Lane {
    last_key: Option<Instant>,
    /// Its viewers have the last picture.
    up_to_date: bool,
}

/// A running share. Dropping it stops capturing and encoding.
pub struct Sharer {
    control: Arc<Control>,
    thread: Option<JoinHandle<()>>,
}

enum Source {
    /// A screen, window or camera. `gone` says why it ended if it closes by itself.
    Capture {
        capture: Capture,
        gone: &'static str,
    },
    Pattern {
        pattern: TestPattern,
        started: Instant,
        buffer: Vec<u8>,
    },
}

impl Source {
    fn next(&mut self, wait: Duration) -> Next {
        match self {
            Source::Capture { capture, .. } => capture.slot().wait(wait),
            Source::Pattern { pattern, started, buffer } => {
                let (width, height) = pattern.size();
                let mut bgra = std::mem::take(buffer);
                pattern.render_into(started.elapsed().as_millis() as u64, &mut bgra);
                Next::Frame(CapturedFrame {
                    width,
                    height,
                    stride: width as usize * 4,
                    bgra,
                    captured_us: capture::now_us(),
                })
            }
        }
    }

    fn recycle(&mut self, bgra: Vec<u8>) {
        match self {
            Source::Capture { capture, .. } => capture.slot().recycle(bgra),
            Source::Pattern { buffer, .. } => *buffer = bgra,
        }
    }
}

impl Sharer {
    /// Starts sharing a monitor or window as `stream`.
    pub fn capture(
        stream: StreamId,
        source: SourceId,
        config: ShareConfig,
        sink: impl FrameSink,
        on_event: impl FnMut(SharerEvent) + Send + 'static,
    ) -> Result<Self, String> {
        let capture = capture::start(source, config.fps)?;
        let source = Source::Capture { capture, gone: "the shared window or screen went away" };
        Ok(Self::spawn(stream, source, Mirrored::default(), config, sink, on_event))
    }

    /// Turns on a camera and sends it as `stream`, flipped while `mirrored` says so.
    pub fn camera(
        stream: StreamId,
        camera: &CameraId,
        mirrored: Mirrored,
        config: ShareConfig,
        sink: impl FrameSink,
        on_event: impl FnMut(SharerEvent) + Send + 'static,
    ) -> Result<Self, String> {
        let (width, height) = camera_size(config.resolution, &config.limits);
        let capture = camera::start(camera, width, height, config.fps)?;
        let source = Source::Capture { capture, gone: "the camera stopped (unplugged, or taken by another app)" };
        Ok(Self::spawn(stream, source, mirrored, config, sink, on_event))
    }

    /// Shares a generated test picture of `width` x `height` (for tests and the probe).
    pub fn test_pattern(
        stream: StreamId,
        width: u32,
        height: u32,
        config: ShareConfig,
        sink: impl FrameSink,
        on_event: impl FnMut(SharerEvent) + Send + 'static,
    ) -> Self {
        Self::test_camera(stream, (width, height), Mirrored::default(), config, sink, on_event)
    }

    /// The same as if it came from a camera, flipped while `mirrored` says so.
    pub fn test_camera(
        stream: StreamId,
        (width, height): (u32, u32),
        mirrored: Mirrored,
        config: ShareConfig,
        sink: impl FrameSink,
        on_event: impl FnMut(SharerEvent) + Send + 'static,
    ) -> Self {
        let source =
            Source::Pattern { pattern: TestPattern::new(width, height), started: Instant::now(), buffer: Vec::new() };
        Self::spawn(stream, source, mirrored, config, sink, on_event)
    }

    fn spawn(
        stream: StreamId,
        source: Source,
        mirrored: Mirrored,
        config: ShareConfig,
        sink: impl FrameSink,
        on_event: impl FnMut(SharerEvent) + Send + 'static,
    ) -> Self {
        let control = Arc::new(Control {
            stop: AtomicBool::new(false),
            keyframe: Default::default(),
            audience: Mutex::default(),
            config: Mutex::new(config),
            stats: Mutex::default(),
            preview: Mutex::default(),
            share_preview: Mutex::default(),
        });
        let thread = std::thread::Builder::new()
            .name("fireside-share".into())
            .spawn({
                let control = control.clone();
                move || run(stream, source, &mirrored, &control, sink, on_event)
            })
            .expect("spawn share thread");
        Self { control, thread: Some(thread) }
    }

    /// Shows a small copy of every captured frame (your own camera), or stops with `None`.
    pub fn set_preview(&self, preview: Option<Preview>) {
        *self.control.preview.lock().unwrap() = preview;
    }

    /// Shows a small copy of the frames sent (your own screen share), or of the ones captured
    /// while nobody is watching. `None` stops it.
    pub fn set_share_preview(&self, preview: Option<SharePreview>) {
        *self.control.share_preview.lock().unwrap() = preview;
    }

    /// A viewer needs a keyframe. Sent with the next frame (at most every 300 ms).
    pub fn request_keyframe(&self, codec: Codec) {
        self.control.ask_key(codec);
        self.control.audience.lock().unwrap().asked = Some(Instant::now());
    }

    /// Whether anyone is watching. Assumed until told otherwise: say `false` only when that's
    /// certain, as nothing is encoded or sent then (after the first frame).
    pub fn set_watched(&self, watched: bool) {
        self.control.audience.lock().unwrap().empty = !watched;
    }

    /// Who gets AV1. None until told otherwise.
    pub fn set_av1_viewers(&self, viewers: Av1Viewers) {
        self.control.audience.lock().unwrap().av1 = viewers;
    }

    /// New frame rate, resolution or server limits. Takes effect on the next frame.
    pub fn set_config(&self, config: ShareConfig) {
        *self.control.config.lock().unwrap() = config;
    }

    pub fn config(&self) -> ShareConfig {
        *self.control.config.lock().unwrap()
    }

    pub fn stats(&self) -> ShareStats {
        *self.control.stats.lock().unwrap()
    }
}

impl Drop for Sharer {
    fn drop(&mut self) {
        self.control.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Counters for the current one-second stats window.
struct Window {
    started: Instant,
    frames: u32,
    bytes: u64,
    encode: Duration,
}

impl Window {
    fn new() -> Self {
        Self { started: Instant::now(), frames: 0, bytes: 0, encode: Duration::ZERO }
    }

    /// Once the second is over, puts its numbers in `stats` and starts the next one.
    fn roll(&mut self, stats: &mut ShareStats) {
        let elapsed = self.started.elapsed();
        if elapsed < Duration::from_secs(1) {
            return;
        }
        let secs = elapsed.as_secs_f32();
        stats.fps = self.frames as f32 / secs;
        stats.bitrate = (self.bytes as f32 * 8.0 / secs) as u32;
        stats.encode_ms = if self.frames == 0 { 0.0 } else { self.encode.as_secs_f32() * 1000.0 / self.frames as f32 };
        *self = Self::new();
    }
}

/// The size to ask a camera for: the preset's box within the server's limits. (The camera may
/// send something else; the sharer reports the real size with [`SharerEvent::Resized`].)
pub fn camera_size(resolution: Resolution, limits: &VideoLimits) -> (u32, u32) {
    let (w, h) = resolution.bounds().unwrap_or((limits.max_width, limits.max_height));
    (w.min(limits.max_width), h.min(limits.max_height))
}

fn run(
    stream: StreamId,
    mut source: Source,
    mirrored: &Mirrored,
    control: &Control,
    mut sink: impl FrameSink,
    mut on_event: impl FnMut(SharerEvent),
) {
    let started = Instant::now();
    // Neither exists while it has no viewers.
    let mut encoder: Option<(Encoder, ShareConfig)> = None;
    let mut av1: Option<(Av1Encoder, ShareConfig)> = None;
    // AV1 frames are being sent. It takes the encoder about a second to get there.
    let mut av1_runs = false;
    let mut av1_failed = false;
    let mut lanes: [Lane; 2] = Default::default();
    let mut scratch = Vec::new();
    let mut i420 = Vec::new();
    // The last converted picture: its size and when it was captured. While the screen is still
    // (capture only delivers frames when something changes) it's encoded again if the encoder
    // skipped it, or as a keyframe if someone asks.
    let mut last: Option<(u32, u32, u64)> = None;
    // The last picture sent, for the preview: `last`, unless the encoder skipped that one. Then
    // it's still in `before`, which only screen shares keep: cameras show a self-view instead.
    let mut sent: Option<(u32, u32, u64)> = None;
    let mut before = Vec::new();
    let mut last_sent = false;
    // Since when the encoder has been skipping `last`, if it did.
    let mut skipping: Option<Instant> = None;
    // A capture that arrived while the upload was backed up. Kept (replaced by newer ones) so the
    // final picture still goes out if the screen then stays still. The same goes for one that
    // arrived while nobody was watching.
    let mut held: Option<CapturedFrame> = None;
    let mut paused = false;
    // The size last reported with `Resized`.
    let mut reported: Option<(u32, u32)> = None;

    let mut any_key = false;
    let mut next_at = Instant::now();
    let mut window = Window::new();
    let mut stats = ShareStats::default();

    while !control.stop.load(Ordering::Relaxed) {
        let config = *control.config.lock().unwrap();
        let interval = Duration::from_secs_f64(1.0 / config.fps.max(1) as f64);
        let now = Instant::now();
        if next_at > now {
            std::thread::sleep(next_at - now);
        }
        // Pace without bursting to catch up after a stall.
        next_at = (next_at + interval).max(Instant::now() - interval);

        // A skipped picture gets another try every frame interval, unless a newer one comes first.
        // To the encoder each try is a frame's worth of bitrate saved, so faster would overspend.
        let wait = if skipping.is_some() { interval.min(IDLE_WAIT) } else { IDLE_WAIT };
        let mut new = false;
        let mut frame = match source.next(wait) {
            Next::Frame(mut frame) => {
                new = true;
                mirrored.apply(&mut frame);
                if let Some(preview) = control.preview.lock().unwrap().as_mut() {
                    preview.show(&frame);
                }
                if let Some(old) = held.take() {
                    // Never sent: the network stayed backed up until something newer came, or
                    // nobody was watching.
                    source.recycle(old.bgra);
                    if !paused {
                        stats.skipped += 1;
                        control.stats.lock().unwrap().skipped = stats.skipped;
                    }
                }
                Some(frame)
            }
            Next::Idle => held.take(),
            Next::Closed => {
                let gone = match &source {
                    Source::Capture { gone, .. } => gone,
                    Source::Pattern { .. } => "the test pattern ended",
                };
                on_event(SharerEvent::Ended((*gone).into()));
                return;
            }
        };
        if sink.take_lost() {
            if encoder.is_some() {
                control.ask_key(Codec::H264);
            }
            if av1_runs {
                control.ask_key(Codec::Av1);
            }
        }
        // Also while nobody is watching: it's what they're offered. A camera's real size is only
        // known from its frames.
        let size = frame.as_ref().map(|f| output_size(f.width, f.height, config.resolution, &config.limits));
        if let Some((width, height)) = size.filter(|_| size != reported) {
            reported = size;
            on_event(SharerEvent::Resized { width, height });
        }
        // Never before the first keyframe: starting the encoder and sending over a connection that
        // hasn't carried much yet are slow, and the first viewer would have to wait for both.
        let was_paused = std::mem::replace(&mut paused, any_key && control.audience.lock().unwrap().gone());
        if paused {
            if let (Some(frame), Some((width, height))) = (&frame, size) {
                (stats.width, stats.height) = (width, height);
                (stats.source_width, stats.source_height) = (frame.width, frame.height);
                // Newer than anything sent, so the preview mustn't go back to that.
                sent = None;
            }
            // Nobody needs the picture the encoder skipped any more, but your own preview does.
            if skipping.take().is_some() && frame.is_none() {
                (sent, last_sent) = (last, true);
                if let (Some((w, h, at)), Some(preview)) = (last, control.share_preview.lock().unwrap().as_mut()) {
                    preview.sent(&i420, (w, h), at, Duration::ZERO, interval);
                }
            }
            (stats.fps, stats.bitrate, stats.encode_ms, stats.paused) = (0.0, 0, 0.0, true);
            *control.stats.lock().unwrap() = stats;
            if let Some(preview) = control.share_preview.lock().unwrap().as_mut() {
                match (&frame, size, sent) {
                    // One held back by the network until now hasn't been shown either.
                    (Some(frame), Some(size), _) => preview.unsent(frame, size, new || !was_paused),
                    (_, _, Some((w, h, at))) => preview.idle(if last_sent { &i420 } else { &before }, (w, h), at),
                    _ => {}
                }
            }
            // Whoever comes next starts with H.264.
            (av1, av1_runs) = (None, false);
            held = frame;
            continue;
        }
        if was_paused {
            // Whoever came starts from a keyframe. Their request for one may not have come through:
            // the server passes on only so many.
            control.ask_key(Codec::H264);
            if let Some(frame) = frame.as_mut().filter(|_| !new) {
                // Still what's on screen, not that old.
                frame.captured_us = capture::now_us();
            }
            stats.paused = false;
            control.stats.lock().unwrap().paused = false;
            window = Window::new();
        }
        if !av1_runs && control.keyframe[Codec::Av1 as usize].swap(false, Ordering::Relaxed) {
            // They still get H.264.
            control.ask_key(Codec::H264);
        }
        let want_key = Codec::ALL.iter().any(|&codec| control.wants_key(codec));
        let resend = skipping.is_some() || (want_key && last.is_some());
        if (frame.is_none() && !resend) || !sink.ready() {
            held = frame;
            window.roll(&mut stats);
            *control.stats.lock().unwrap() = stats;
            // Time to spare: the preview catches up with the last frame sent.
            if let (Some((w, h, at)), Some(preview)) = (sent, control.share_preview.lock().unwrap().as_mut()) {
                preview.idle(if last_sent { &i420 } else { &before }, (w, h), at);
            }
            continue;
        }
        let t0 = Instant::now();
        let captured_us;
        let (ow, oh);
        if let Some(frame) = frame {
            if std::mem::take(&mut last_sent) {
                if stream == SCREEN_STREAM {
                    std::mem::swap(&mut i420, &mut before);
                } else {
                    sent = None;
                }
            }
            (ow, oh) = size.expect("there's a frame");
            let from = (frame.width, frame.height);
            convert::bgra_to_scaled_i420(&frame.bgra, from, frame.stride, (ow, oh), &mut scratch, &mut i420);
            captured_us = frame.captured_us;
            stats.source_width = frame.width;
            stats.source_height = frame.height;
            source.recycle(frame.bgra);
            last = Some((ow, oh, captured_us));
            skipping = None;
            lanes.iter_mut().for_each(|lane| lane.up_to_date = false);
        } else {
            let at;
            (ow, oh, at) = last.expect("checked above");
            captured_us = if skipping.is_some() { at } else { capture::now_us() };
        }

        // A new size, frame rate or server cap needs new encoders (which start with a keyframe).
        let outdated = |size: (u32, u32), made_with: &ShareConfig| {
            size != (ow, oh) || made_with.fps != config.fps || made_with.limits != config.limits
        };
        let av1_viewers = control.audience.lock().unwrap().av1;
        let ran = av1_runs;
        if av1_viewers == Av1Viewers::None || stream != SCREEN_STREAM || av1_failed || !codec::offers_av1(ow, oh) {
            (av1, av1_runs) = (None, false);
        } else if av1.as_ref().is_none_or(|(enc, made_with)| outdated(enc.size(), made_with)) {
            let wanted = codec::bitrate_for(ow, oh, config.fps, config.limits.max_bitrate);
            av1 = Some((Av1Encoder::start(ow, oh, config.fps, wanted), config));
            av1_runs = false;
        }
        let mut in_h264 = !av1_runs || av1_viewers != Av1Viewers::All || control.wants_key(Codec::H264);

        // Shared evenly between the two, if there's a pair.
        let share = u32::from(in_h264) + u32::from(av1_runs);
        let wanted = codec::bitrate_for(ow, oh, config.fps, config.limits.max_bitrate);
        let bitrate = (sink.bitrate(wanted.saturating_mul(share)) / share).min(wanted);
        let overdue = skipping.is_some_and(|since| since.elapsed() >= MAX_SKIPPING);
        // Whether to encode this picture in a codec, and if so, whether as a keyframe.
        let plan = |codec: Codec, lane: &Lane, fresh: bool| {
            let key_due = lane.last_key.is_none_or(|t| t.elapsed() >= MIN_KEYFRAME_INTERVAL);
            let force = fresh || ((control.wants_key(codec) || (overdue && !lane.up_to_date)) && key_due);
            (force || !lane.up_to_date).then_some(force)
        };
        let at_ms = started.elapsed().as_millis() as u64;
        let mut went = false;
        let mut send = |codec: Codec, only: bool, lane: &mut Lane, out: Encoded, stats: &mut ShareStats| {
            lane.up_to_date = true;
            went = true;
            if out.keyframe {
                lane.last_key = Some(Instant::now());
                any_key = true;
                control.keyframe[codec as usize].store(false, Ordering::Relaxed);
                stats.keyframes += 1;
            }
            window.bytes += out.data.len() as u64;
            let header = FrameHeader {
                codec,
                only: only && out.keyframe,
                keyframe: out.keyframe,
                stream,
                seq: NEXT_SEQ[codec as usize][usize::from(stream)].fetch_add(1, Ordering::Relaxed),
                captured_us,
                width: ow.min(u16::MAX as u32) as u16,
                height: oh.min(u16::MAX as u32) as u16,
            };
            sink.send(EncodedFrame { header, data: out.data });
        };

        let [h264_lane, av1_lane] = &mut lanes;
        if let Some((enc, _)) = &mut av1
            // While it starts, each picture asks whether it's ready.
            && let Some(force) = plan(Codec::Av1, av1_lane, !av1_runs)
        {
            match enc.encode(&i420, force, at_ms, bitrate) {
                Ok(Av1Outcome::NotReady) => {}
                Ok(Av1Outcome::Done(Some(out))) => {
                    av1_runs = true;
                    send(Codec::Av1, false, av1_lane, out, &mut stats);
                }
                // To stay within the bitrate.
                Ok(Av1Outcome::Done(None)) => {}
                Err(e) => {
                    tracing::info!("no AV1: {e}");
                    (av1, av1_runs, av1_failed) = (None, false, true);
                    on_event(SharerEvent::Av1Failed(e));
                }
            }
        }
        if ran && !av1_runs {
            // Back to H.264 for everyone, from a keyframe.
            in_h264 = true;
            h264_lane.up_to_date = false;
            control.ask_key(Codec::H264);
        }
        if in_h264 {
            // Turning the graphics card's on or off takes a new one too.
            let fresh =
                encoder.as_ref().is_none_or(|(enc, made_with)| outdated(enc.size(), made_with) || enc.outdated());
            if fresh {
                let new_encoder = if stream == SCREEN_STREAM { Encoder::new } else { Encoder::camera };
                match new_encoder(ow, oh, config.fps, bitrate) {
                    Ok(enc) => encoder = Some((enc, config)),
                    Err(e) => {
                        on_event(SharerEvent::Ended(e));
                        return;
                    }
                }
            }
            let (enc, _) = encoder.as_mut().expect("made above");
            if enc.bitrate() != bitrate
                && let Err(e) = enc.set_bitrate(bitrate)
            {
                tracing::warn!("kept the old bitrate: {e}");
            }
            if let Some(force) = plan(Codec::H264, h264_lane, fresh) {
                match enc.encode(&i420, force, at_ms) {
                    Ok(Some(out)) => send(Codec::H264, !av1_runs, h264_lane, out, &mut stats),
                    // Skipped to stay within the bitrate.
                    Ok(None) => {}
                    Err(e) => {
                        on_event(SharerEvent::Ended(e));
                        return;
                    }
                }
            }
            stats.target_bitrate = enc.bitrate() + if av1_runs { bitrate } else { 0 };
            stats.hardware = enc.on_hardware();
        } else {
            encoder = None;
            (stats.target_bitrate, stats.hardware) = (bitrate, true);
        }
        (stats.h264, stats.av1) = (in_h264, av1_runs);
        if went {
            sent = Some((ow, oh, captured_us));
            last_sent = true;
            window.frames += 1;
            stats.frames += 1;
        }
        let behind = (in_h264 && !lanes[0].up_to_date) || (av1_runs && !lanes[1].up_to_date);
        skipping = if behind { skipping.or(Some(t0)) } else { None };
        let busy = t0.elapsed();
        window.encode += busy;

        (stats.width, stats.height) = (ow, oh);
        window.roll(&mut stats);
        *control.stats.lock().unwrap() = stats;
        // Last, so it never delays the frame it shows.
        if went && let Some(preview) = control.share_preview.lock().unwrap().as_mut() {
            preview.sent(&i420, (ow, oh), captured_us, busy, interval);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;

    struct Collect {
        tx: mpsc::Sender<EncodedFrame>,
        ready: Arc<AtomicBool>,
    }

    impl FrameSink for Collect {
        fn ready(&mut self) -> bool {
            self.ready.load(Ordering::Relaxed)
        }
        fn send(&mut self, frame: EncodedFrame) {
            let _ = self.tx.send(frame);
        }
    }

    /// Takes this many tries at encoding a frame, then says the network is backed up.
    struct Limited {
        tx: mpsc::Sender<EncodedFrame>,
        tries: Arc<AtomicU32>,
        /// Changes its mind about the bitrate at every frame.
        swings: bool,
    }

    impl FrameSink for Limited {
        fn ready(&mut self) -> bool {
            self.tries.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1)).is_ok()
        }
        fn bitrate(&mut self, wanted: u32) -> u32 {
            let low = self.swings && self.tries.load(Ordering::Relaxed).is_multiple_of(2);
            if low { wanted / 2 } else { wanted }
        }
        fn send(&mut self, frame: EncodedFrame) {
            let _ = self.tx.send(frame);
        }
    }

    fn config() -> ShareConfig {
        ShareConfig {
            fps: 30,
            resolution: Resolution::P720,
            limits: VideoLimits { max_width: 1920, max_height: 1080, max_fps: 60, max_bitrate: 4_000_000 },
        }
    }

    #[test]
    fn shares_a_test_pattern_with_keyframes_on_request() {
        let (tx, rx) = mpsc::channel();
        let ready = Arc::new(AtomicBool::new(true));
        let sharer = Sharer::test_pattern(7, 1600, 900, config(), Collect { tx, ready: ready.clone() }, |_| {});
        let first = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(first.header.keyframe);
        assert_eq!(first.header.stream, 7);
        // Scaled to fit 720p, keeping the aspect ratio.
        assert_eq!((first.header.width, first.header.height), (1280, 720));
        // Wait out the keyframe interval, then ask for one.
        std::thread::sleep(MIN_KEYFRAME_INTERVAL);
        sharer.request_keyframe(Codec::H264);
        let mut seqs = vec![first.header.seq];
        let got_key = (0..30).any(|_| {
            let f = rx.recv_timeout(Duration::from_secs(5)).unwrap();
            seqs.push(f.header.seq);
            f.header.keyframe
        });
        assert!(got_key, "no keyframe after a request");
        // Sequence numbers run without gaps.
        assert!(seqs.windows(2).all(|w| w[1] == w[0].wrapping_add(1)), "{seqs:?}");

        // A backed-up network gets no frames, and nothing piles up for later.
        ready.store(false, Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(200));
        while rx.try_recv().is_ok() {}
        std::thread::sleep(Duration::from_millis(300));
        assert!(rx.try_recv().is_err());
        assert!(sharer.stats().skipped > 0);
        drop(sharer);
    }

    #[test]
    fn streams_side_by_side_each_count_without_gaps() {
        let mut streams = Vec::new();
        for id in [20u8, 21] {
            let (tx, rx) = mpsc::channel();
            let ready = Arc::new(AtomicBool::new(true));
            let sharer = Sharer::test_pattern(id, 320, 180, config(), Collect { tx, ready }, |_| {});
            streams.push((sharer, rx));
        }
        for (_, rx) in &streams {
            let seqs: Vec<u32> = (0..10).map(|_| rx.recv_timeout(Duration::from_secs(5)).unwrap().header.seq).collect();
            assert!(seqs.windows(2).all(|w| w[1] == w[0].wrapping_add(1)), "{seqs:?}");
        }
    }

    #[test]
    fn only_cameras_get_the_camera_encoder() {
        // Side by side, so both see the same load.
        let streams = [SCREEN_STREAM, SCREEN_STREAM + 1].map(|id| {
            let (tx, rx) = mpsc::channel();
            let sink = Collect { tx, ready: Arc::new(AtomicBool::new(true)) };
            (Sharer::test_pattern(id, 320, 180, config(), sink, |_| {}), rx)
        });
        let [screen, camera] = streams.map(|(_sharer, rx)| {
            (0..40).map(|_| rx.recv_timeout(Duration::from_secs(5)).unwrap().data.len()).sum::<usize>()
        });
        // About a quarter less. The same encoder twice would differ by a few percent.
        assert!(camera * 10 < screen * 9, "camera {camera} bytes, screen {screen}");
    }

    #[test]
    fn camera_sizes_follow_the_preset_and_limits() {
        let limits = VideoLimits { max_width: 1280, max_height: 720, max_fps: 30, max_bitrate: 2_500_000 };
        assert_eq!(camera_size(Resolution::P480, &limits), (854, 480));
        assert_eq!(camera_size(Resolution::P720, &limits), (1280, 720));
        assert_eq!(camera_size(Resolution::P1080, &limits), (1280, 720));
    }

    #[test]
    fn a_still_screen_ends_on_its_last_picture_when_the_encoder_skipped_it() {
        let (w, h) = (640u32, 360u32);
        for (ask, swings) in [(false, false), (true, false), (false, true)] {
            let slot = Arc::new(capture::FrameSlot::default());
            let source = Source::Capture { capture: Capture::new(slot.clone(), Box::new(|| {})), gone: "" };
            let (tx, rx) = mpsc::channel();
            let mut config = config();
            config.limits.max_bitrate = 100_000;
            let tries = Arc::new(AtomicU32::new(100_000));
            let sink = Limited { tx, tries: tries.clone(), swings };
            let sharer = Sharer::spawn(SCREEN_STREAM, source, Mirrored::default(), config, sink, |_| {});
            let mut viewer = codec::Decoder::new().unwrap();
            let mut seen = Vec::new();

            // Noise, which uses up the bitrate. Then the last change, a plain light page.
            let mut seed = 1u32;
            let mut bgra = vec![0u8; (w * h * 4) as usize];
            for px in bgra.as_chunks_mut::<4>().0 {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                px[..3].fill((seed >> 25) as u8);
            }
            let stride = w as usize * 4;
            slot.put(CapturedFrame { width: w, height: h, stride, bgra, captured_us: 1 });
            let first = rx.recv_timeout(Duration::from_secs(5)).unwrap();
            viewer.decode(&first.data, Some(&mut seen)).unwrap();
            let before = tries.load(Ordering::Relaxed);
            if ask {
                sharer.request_keyframe(Codec::H264);
            }
            let bgra = vec![230u8; (w * h * 4) as usize];
            slot.put(CapturedFrame { width: w, height: h, stride, bgra, captured_us: 2 });

            let mut last = first.header;
            let mut key = false;
            while let Ok(f) = rx.recv_timeout(Duration::from_secs(1)) {
                if last.captured_us == 1 {
                    // Skipped, but not for longer than allowed (at 30 fps).
                    let tries = before - tries.load(Ordering::Relaxed);
                    assert!((2..=12).contains(&tries), "{tries} tries");
                }
                viewer.decode(&f.data, Some(&mut seen)).unwrap();
                key |= f.header.keyframe;
                last = f.header;
            }
            assert!(last.captured_us >= 2, "the last picture never went out");
            let off = seen.as_chunks::<4>().0.iter().filter(|px| px[0].abs_diff(230) > 12).count();
            assert!(off < (w * h / 100) as usize, "the viewer has an older picture: {off} pixels are off");
            assert!(key || !ask);
            // Sent, so there are no more tries.
            let after = tries.load(Ordering::Relaxed);
            std::thread::sleep(Duration::from_millis(300));
            assert_eq!(tries.load(Ordering::Relaxed), after);
        }
    }

    #[test]
    fn your_own_preview_leaves_out_what_the_encoder_skipped() {
        let (w, h) = (640u32, 360u32);
        // Noise in one colour (B, G or R), far too much for the bitrate; flat grey without one.
        let mut seed = 1u32;
        let mut frame = |at: u64, colour: Option<usize>| {
            let mut bgra = vec![128u8; (w * h * 4) as usize];
            for px in bgra.as_chunks_mut::<4>().0 {
                if let Some(c) = colour {
                    seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    px[..3].fill(0);
                    px[c] = 128 + (seed >> 25) as u8;
                }
            }
            CapturedFrame { width: w, height: h, stride: w as usize * 4, bgra, captured_us: at }
        };
        // The last viewer leaves before the skipped one goes out. Then with viewers: attached from the
        // start or only at the end; and a camera, which keeps no spare picture.
        for (stream, early, leave, want) in [
            (SCREEN_STREAM, true, true, &[1, 2][..]),
            (SCREEN_STREAM, true, false, &[1, 2]),
            (SCREEN_STREAM, false, false, &[2]),
            (1, false, false, &[]),
        ] {
            let slot = Arc::new(capture::FrameSlot::default());
            let source = Source::Capture { capture: Capture::new(slot.clone(), Box::new(|| {})), gone: "" };
            let (tx, rx) = mpsc::channel();
            let mut config = ShareConfig { fps: 60, ..config() };
            config.limits.max_bitrate = 100_000;
            // One try for each picture.
            let tries = Arc::new(AtomicU32::new(3));
            let sink = Limited { tx, tries: tries.clone(), swings: false };
            let sharer = Sharer::spawn(stream, source, Mirrored::default(), config, sink, |_| {});
            let (ptx, pictures) = mpsc::channel();
            let preview = SharePreview::new(move |p| {
                let _ = ptx.send(p);
                None
            });
            let mut preview = Some(preview);
            if early {
                sharer.set_share_preview(preview.take());
            }
            // A still picture, then a green one before the preview is due again.
            slot.put(frame(1, None));
            assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap().header.captured_us, 1);
            slot.put(frame(2, Some(1)));
            assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap().header.captured_us, 2);
            // Green used up the bitrate, so the red one is skipped, and the screen goes still.
            slot.put(frame(3, Some(2)));
            assert!(rx.recv_timeout(Duration::from_millis(500)).is_err(), "the encoder didn't skip it");
            if !early {
                sharer.set_share_preview(preview.take());
                std::thread::sleep(Duration::from_millis(500));
            }
            let shown: Vec<_> = pictures.try_iter().collect();
            assert_eq!(shown.iter().map(|p| p.captured_us).collect::<Vec<_>>(), want, "stream {stream}, early {early}");
            if let Some(last) = shown.last() {
                let px = &last.rgba[..4];
                assert!(px[1] > 100 && px[0] < 60, "the green one, not the red one: {px:?}");
            }
            // The red one is shown once it's sent, which takes more tries, or once nobody's watching.
            let mut shown = Vec::new();
            if leave {
                sharer.set_watched(false);
                shown.push(pictures.recv_timeout(Duration::from_secs(5)).unwrap());
                tries.store(100_000, Ordering::Relaxed);
            } else {
                tries.store(100_000, Ordering::Relaxed);
                assert_eq!(rx.recv_timeout(Duration::from_secs(10)).unwrap().header.captured_us, 3);
            }
            std::thread::sleep(Duration::from_millis(500));
            shown.extend(pictures.try_iter());
            assert_eq!(shown.iter().map(|p| p.captured_us).collect::<Vec<_>>(), [3], "stream {stream}, early {early}");
            let px = &shown[0].rgba[..4];
            assert!(px[0] > 100 && px[1] < 60, "the red one, not the green one: {px:?}");
            if leave {
                assert!(rx.try_recv().is_err(), "sent with nobody watching");
                sharer.set_watched(true);
                assert!(rx.recv_timeout(Duration::from_secs(5)).unwrap().header.keyframe);
            }
        }
    }

    /// A screen that only changes when told to.
    struct Screen {
        slot: Arc<capture::FrameSlot>,
        sharer: Sharer,
        sent: mpsc::Receiver<EncodedFrame>,
        /// The network keeps up.
        ready: Arc<AtomicBool>,
        events: mpsc::Receiver<SharerEvent>,
        previews: mpsc::Receiver<crate::Picture>,
    }

    impl Screen {
        fn share() -> Self {
            let slot = Arc::new(capture::FrameSlot::default());
            let source = Source::Capture { capture: Capture::new(slot.clone(), Box::new(|| {})), gone: "" };
            let (tx, sent) = mpsc::channel();
            let (say, events) = mpsc::channel();
            let ready = Arc::new(AtomicBool::new(true));
            let sink = Collect { tx, ready: ready.clone() };
            let sharer =
                Sharer::spawn(SCREEN_STREAM, source, Mirrored::default(), config(), sink, move |e| drop(say.send(e)));
            let (ptx, previews) = mpsc::channel();
            sharer.set_share_preview(Some(SharePreview::new(move |p| {
                let _ = ptx.send(p);
                None
            })));
            Self { slot, sharer, sent, ready, events, previews }
        }

        /// The screen turns `grey` all over.
        fn show(&self, w: u32, h: u32, grey: u8) {
            let bgra = vec![grey; (w * h * 4) as usize];
            self.slot.put(CapturedFrame {
                width: w,
                height: h,
                stride: w as usize * 4,
                bgra,
                captured_us: grey.into(),
            });
        }

        /// The next frame sent must be a keyframe of a `grey` screen.
        fn expect_key(&self, grey: u8) {
            let frame = self.sent.recv_timeout(Duration::from_secs(5)).expect("nothing was sent");
            assert!(frame.header.keyframe);
            let mut rgba = Vec::new();
            codec::Decoder::new().unwrap().decode(&frame.data, Some(&mut rgba)).unwrap().expect("a picture");
            assert!(rgba[0].abs_diff(grey) <= 6, "{} instead of {grey}", rgba[0]);
        }

        fn expect_nothing(&self) {
            assert!(self.sent.recv_timeout(Duration::from_millis(400)).is_err(), "sent with nobody watching");
        }

        /// Waits for your own preview to show a `grey` screen.
        fn expect_preview(&self, grey: u8) {
            let deadline = Instant::now() + Duration::from_secs(5);
            while self.previews.recv_timeout(Duration::from_secs(5)).expect("no preview").rgba[0].abs_diff(grey) > 6 {
                assert!(Instant::now() < deadline, "the preview never showed it");
            }
        }
    }

    #[test]
    fn nothing_is_sent_until_someone_watches_and_they_start_with_the_newest_picture() {
        let screen = Screen::share();
        screen.show(640, 360, 40);
        screen.expect_key(40);
        screen.sharer.set_watched(false);
        for grey in [80, 120, 160] {
            screen.show(640, 360, grey);
            screen.expect_preview(grey);
        }
        screen.expect_nothing();
        let stats = screen.sharer.stats();
        assert!(stats.paused);
        assert_eq!((stats.frames, stats.skipped, stats.bitrate), (1, 0, 0));
        // Only the list of viewers says someone came, and nothing on screen moves.
        screen.sharer.set_watched(true);
        screen.expect_key(160);
        assert!(!screen.sharer.stats().paused);
        // Nor did anything move while nobody watched this time.
        screen.sharer.set_watched(false);
        screen.expect_nothing();
        screen.sharer.set_watched(true);
        screen.expect_key(160);
    }

    #[test]
    fn the_numbers_go_to_zero_when_the_screen_goes_still_or_the_network_backs_up() {
        let screen = Screen::share();
        for still in [true, false] {
            screen.ready.store(true, Ordering::Relaxed);
            for i in 0..30 {
                screen.show(640, 360, 40 + i * 4);
                std::thread::sleep(Duration::from_millis(50));
            }
            let stats = screen.sharer.stats();
            assert!(stats.fps > 0.0 && stats.bitrate > 0 && stats.encode_ms > 0.0, "{stats:?}");
            if !still {
                screen.ready.store(false, Ordering::Relaxed);
                screen.show(640, 360, 200);
            }
            // The rest of that second, then a whole one.
            std::thread::sleep(Duration::from_millis(2500));
            let stats = screen.sharer.stats();
            assert_eq!((stats.fps, stats.bitrate, stats.encode_ms), (0.0, 0, 0.0));
            assert_eq!((stats.width, stats.height), (640, 360));
        }
    }

    #[test]
    fn your_own_preview_shows_what_the_network_held_back_when_the_last_viewer_left() {
        let screen = Screen::share();
        screen.show(640, 360, 40);
        screen.expect_key(40);
        screen.expect_preview(40);
        screen.ready.store(false, Ordering::Relaxed);
        screen.show(640, 360, 80);
        screen.expect_nothing();
        screen.sharer.set_watched(false);
        screen.expect_preview(80);
    }

    #[test]
    fn a_keyframe_request_counts_as_a_viewer_for_a_while() {
        let screen = Screen::share();
        screen.show(640, 360, 40);
        screen.expect_key(40);
        screen.sharer.set_watched(false);
        screen.show(640, 360, 80);
        screen.expect_nothing();
        let asked = Instant::now();
        screen.sharer.request_keyframe(Codec::H264);
        screen.expect_key(80);
        // An older list, from before that viewer came, changes nothing.
        screen.sharer.set_watched(false);
        screen.show(640, 360, 120);
        assert!(screen.sent.recv_timeout(Duration::from_secs(1)).is_ok());
        // No list ever named them: they left again.
        std::thread::sleep((REQUEST_COUNTS_FOR + Duration::from_millis(200)).saturating_sub(asked.elapsed()));
        screen.show(640, 360, 160);
        screen.expect_nothing();
    }

    #[test]
    fn with_nobody_watching_from_the_start_one_frame_goes_out_and_new_sizes_are_reported() {
        let screen = Screen::share();
        screen.sharer.set_watched(false);
        for (w, h) in [(640, 360), (320, 480)] {
            screen.show(w, h, 40);
            let event = screen.events.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(event, SharerEvent::Resized { width: w, height: h });
            if h == 360 {
                screen.expect_key(40);
            }
            screen.expect_nothing();
        }
    }

    /// Whether a picture of the test pattern is flipped.
    fn is_flipped(rgba: &[u8], (w, h): (u32, u32)) -> bool {
        let mut upright = TestPattern::new(w, h).render(0);
        convert::bgra_to_rgba(&mut upright);
        let mut flipped = upright.clone();
        convert::mirror(&mut flipped, w, w as usize * 4);
        let off_by = |other: &[u8]| rgba.iter().zip(other).map(|(a, b)| u64::from(a.abs_diff(*b))).sum::<u64>();
        let (upright, flipped) = (off_by(&upright), off_by(&flipped));
        // One of them is nearly it.
        assert!(upright.min(flipped) * 4 < upright.max(flipped), "{upright} and {flipped}");
        flipped < upright
    }

    #[test]
    fn a_camera_looks_the_same_to_you_and_to_viewers_flipped_or_not() {
        for flipped_first in [false, true] {
            let (tx, rx) = mpsc::channel();
            let ready = Arc::new(AtomicBool::new(true));
            let mirrored = Mirrored::new(flipped_first);
            let size = (640, 360);
            let sharer = Sharer::test_camera(1, size, mirrored.clone(), config(), Collect { tx, ready }, |event| {
                assert!(matches!(event, SharerEvent::Resized { .. }), "{event:?}")
            });
            let (ptx, prx) = mpsc::channel();
            sharer.set_preview(Some(Preview::new(move |p| {
                let _ = ptx.send((is_flipped(&p.rgba, (p.width, p.height)), p.captured_us));
                None
            })));
            let mut viewer = codec::Decoder::new().unwrap();
            let mut rgba = Vec::new();
            let mut seen = |captured_after: u64| loop {
                let frame = rx.recv_timeout(Duration::from_secs(10)).unwrap();
                let shown = viewer.decode(&frame.data, Some(&mut rgba)).unwrap();
                if shown == Some(size) && frame.header.captured_us > captured_after {
                    return is_flipped(&rgba, size);
                }
            };
            let you_see = |captured_after: u64| loop {
                let (flipped, captured_us) = prx.recv_timeout(Duration::from_secs(10)).unwrap();
                if captured_us > captured_after {
                    return flipped;
                }
            };
            // As set from the first frame on, then changed twice while it's on.
            assert_eq!((seen(0), you_see(0)), (flipped_first, flipped_first));
            for flipped in [!flipped_first, flipped_first] {
                mirrored.set(flipped);
                // (The frame on its way at that moment may still be the old way round.)
                let changed = capture::now_us() + 100_000;
                assert_eq!((seen(changed), you_see(changed)), (flipped, flipped));
            }
        }
    }

    #[test]
    fn previews_show_captured_frames() {
        let (tx, _rx) = mpsc::channel();
        let ready = Arc::new(AtomicBool::new(true));
        let sharer = Sharer::test_pattern(22, 640, 360, config(), Collect { tx, ready }, |_| {});
        let (ptx, prx) = mpsc::channel();
        sharer.set_preview(Some(Preview::new(move |p| {
            let _ = ptx.send((p.width, p.height));
            None
        })));
        assert_eq!(prx.recv_timeout(Duration::from_secs(5)).unwrap(), (640, 360));
    }
}
