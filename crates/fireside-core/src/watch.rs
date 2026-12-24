//! What watching a video stream takes on every platform: putting its frames in order, asking for
//! keyframes, and its numbers. `crate::video` receives and decodes them, natively or in a browser.

#[cfg(any(web, test))]
use std::cell::Cell;
use std::sync::Arc;
use std::time::Duration;

use fireside_audio::stream_sound::SoundStats;
use fireside_proto::SessionId;
use fireside_proto::video::{Codec, Frame, StreamId};
#[cfg(not(web))]
pub use fireside_video::Picture;

use crate::rt::Instant;

/// A gap in a stream's frames that hasn't filled after this is a loss: wait for a keyframe.
pub(crate) const GAP_TIMEOUT: Duration = Duration::from_millis(250);
/// Frames held back waiting for a gap to fill before giving up on it.
pub(crate) const MAX_PENDING: usize = 90;
/// A viewer asks for a keyframe at most this often.
pub(crate) const KEYFRAME_RETRY: Duration = Duration::from_millis(500);
/// Longest a relayed frame stream may take to arrive.
pub(crate) const FRAME_TIMEOUT: Duration = Duration::from_secs(3);
/// How often stats events go out.
pub(crate) const STATS_EVERY: Duration = Duration::from_secs(1);

/// A stream, as `(sender, stream id)`.
pub(crate) type Key = (SessionId, StreamId);

/// A decoded picture ready to show.
#[cfg(web)]
#[derive(Debug)]
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    /// From the frame header: the sharer's clock at capture.
    pub captured_us: u64,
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
    /// It comes in AV1, not H.264.
    pub av1: bool,
    /// The graphics card decodes it. Browsers don't tell.
    pub hardware: bool,
    /// Its sound, `None` for streams that never have any (cameras).
    pub sound: Option<SoundStats>,
}

/// Puts one stream's frames back in sequence and decides when a keyframe is needed.
///
/// A stream may go on in another codec, from a keyframe. Its frames are counted anew there, so what's
/// late then goes by when it was captured.
#[derive(Debug)]
pub(crate) struct Reorder {
    /// What it comes in now, and when the last keyframe of that was captured.
    codec: Codec,
    since_us: u64,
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

/// Frames on their way to a browser's decoder, and when each is due. Holds only so many.
#[cfg(any(web, test))]
pub(crate) struct Queue {
    frames: tokio::sync::mpsc::Sender<(Frame, Instant)>,
    /// One was dropped, so nothing can be decoded until a keyframe.
    broken: Cell<bool>,
}

#[cfg(any(web, test))]
impl Queue {
    pub fn new(room: usize) -> (Self, tokio::sync::mpsc::Receiver<(Frame, Instant)>) {
        let (frames, rx) = tokio::sync::mpsc::channel(room);
        (Self { frames, broken: Cell::new(false) }, rx)
    }

    /// Adds the next frame. False if there was no room: it's dropped, with everything up to the
    /// next keyframe, which has to be asked for.
    pub fn push(&self, frame: Frame, due: Instant) -> bool {
        if self.broken.get() && !frame.header.keyframe {
            return true;
        }
        let full = matches!(self.frames.try_send((frame, due)), Err(tokio::sync::mpsc::error::TrySendError::Full(_)));
        self.broken.set(full);
        !full
    }
}

/// How far `seq` is past `next`, allowing for wrapping. Negative means older.
fn ahead(seq: u32, next: u32) -> i32 {
    seq.wrapping_sub(next) as i32
}

impl Reorder {
    pub fn new() -> Self {
        Self {
            codec: Codec::H264,
            since_us: 0,
            next: None,
            pending: Vec::new(),
            gap_since: None,
            waiting_key: true,
            last_request: None,
        }
    }

    pub fn push(&mut self, frame: Frame, now: Instant) -> Ready {
        let mut ready = Ready::default();
        let seq = frame.header.seq;
        let other = frame.header.codec != self.codec;
        // One in the other codec is either late, or from after a keyframe that isn't here yet.
        let offset = match self.next {
            Some(_) if other => Some(if frame.header.captured_us < self.since_us { -1 } else { 1 }),
            next => next.map(|next| ahead(seq, next)),
        };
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
            if !self.pending.iter().any(|f| (f.header.seq, f.header.codec) == (seq, frame.header.codec)) {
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
        self.codec = key.header.codec;
        self.since_us = key.header.captured_us;
        self.pending.retain(|f| f.header.codec == key.header.codec && ahead(f.header.seq, seq) > 0);
        ready.frames.push(key);
        self.next = Some(seq.wrapping_add(1));
        self.waiting_key = false;
        self.gap_since = None;
        self.drain(ready, Instant::now());
    }

    /// Moves frames that are now in sequence from `pending` to `ready`.
    fn drain(&mut self, ready: &mut Ready, now: Instant) {
        let Some(mut next) = self.next else { return };
        while let Some(i) = self.pending.iter().position(|f| f.header.seq == next && f.header.codec == self.codec) {
            ready.frames.push(self.pending.swap_remove(i));
            next = next.wrapping_add(1);
        }
        self.next = Some(next);
        self.pending.retain(|f| f.header.codec != self.codec || ahead(f.header.seq, next) > 0);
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
