//! Watching a share: decode frames on a thread and show only the newest.
//!
//! Frames arrive in order (the caller sorts them out, see `fireside-core`). Every frame has to be
//! decoded, since later ones refer to it, but only the newest picture in each batch is converted
//! to RGBA and shown. A viewer whose CPU can't keep up falls back to the next keyframe instead of
//! drifting further behind.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use fireside_proto::video::Codec;

use crate::codec::{self, Av1Decoder, Decoder};

/// Frames waiting to decode before the player gives up on them and waits for a keyframe.
const MAX_BACKLOG: usize = 30;

/// A picture ready to show.
#[derive(Debug)]
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    /// From the frame header: the sharer's clock at capture.
    pub captured_us: u64,
}

/// Where pictures go, and who to ask for a keyframe.
pub trait PictureSink: Send + 'static {
    /// Shows a picture. Return a spent buffer to have it reused for the next one.
    fn show(&mut self, picture: Picture) -> Option<Vec<u8>>;
    /// The decoder lost track (corrupt data or too far behind) and needs a keyframe.
    fn need_keyframe(&mut self);
}

struct Input {
    data: Vec<u8>,
    codec: Codec,
    keyframe: bool,
    captured_us: u64,
    /// Not to be decoded before.
    due: Instant,
}

/// Decodes one share. Dropping it stops the thread, without waiting for frames that are held back.
pub struct Player {
    tx: Option<mpsc::Sender<Input>>,
    thread: Option<JoinHandle<()>>,
    status: Arc<Status>,
}

/// What the player's thread is told, and tells.
#[derive(Default)]
struct Status {
    on_hardware: AtomicBool,
    /// The stream can come in AV1.
    av1_offered: AtomicBool,
    /// The decoder for that is ready.
    plays_av1: AtomicBool,
}

impl Player {
    pub fn new(sink: impl PictureSink) -> Self {
        let (tx, rx) = mpsc::channel();
        let status = Arc::<Status>::default();
        let shared = status.clone();
        let thread = std::thread::Builder::new()
            .name("fireside-player".into())
            .spawn(move || run(rx, sink, &shared))
            .expect("spawn player thread");
        Self { tx: Some(tx), thread: Some(thread), status }
    }

    /// Whether the graphics card decoded the last frame.
    pub fn on_hardware(&self) -> bool {
        self.status.on_hardware.load(Ordering::Relaxed)
    }

    /// Whether the stream can come in AV1. The player then gets a decoder ready for that, as frames
    /// go on coming, if this computer has one.
    pub fn offer_av1(&self, offered: bool) {
        self.status.av1_offered.store(offered, Ordering::Relaxed);
    }

    /// Whether it can be given AV1. That may end at any time.
    pub fn plays_av1(&self) -> bool {
        self.status.plays_av1.load(Ordering::Relaxed)
    }

    /// Queues the next H.264 frame, in order.
    pub fn push(&self, data: Vec<u8>, keyframe: bool, captured_us: u64) {
        self.push_later(data, Codec::H264, keyframe, captured_us, Duration::ZERO);
    }

    /// Queues the next frame, in order, to be decoded once `hold` has passed (the stream's sound
    /// takes that much longer).
    pub fn push_later(&self, data: Vec<u8>, codec: Codec, keyframe: bool, captured_us: u64, hold: Duration) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(Input { data, codec, keyframe, captured_us, due: Instant::now() + hold });
        }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        drop(self.tx.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn run(rx: mpsc::Receiver<Input>, mut sink: impl PictureSink, status: &Status) {
    let mut decoders = Decoders { codec: Codec::H264, h264: None, av1: None, av1_failed: false };
    // Nothing decodes until a keyframe arrives.
    let mut broken = true;
    let mut rgba = Vec::new();
    let mut batch = Vec::new();
    let mut waiting = VecDeque::new();
    while let Some(first) = waiting.pop_front().or_else(|| rx.recv().ok()) {
        loop {
            let wait = first.due.saturating_duration_since(Instant::now());
            // Even a wait of nothing gives up this thread's turn, and frames pile up on a busy system.
            if wait.is_zero() {
                break;
            }
            match rx.recv_timeout(wait) {
                Ok(next) => waiting.push_back(next),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            }
        }
        batch.push(first);
        waiting.extend(rx.try_iter());
        let now = Instant::now();
        while let Some(next) = waiting.pop_front_if(|f| f.due <= now) {
            batch.push(next);
        }
        if batch.len() > MAX_BACKLOG {
            // Too far behind to catch up: keep only from the newest keyframe on.
            match batch.iter().rposition(|f| f.keyframe) {
                // Still too much from that keyframe on: decoding it all would only add delay.
                Some(key) if batch.len() - key <= MAX_BACKLOG => {
                    batch.drain(..key);
                }
                _ => {
                    batch.clear();
                    broken = true;
                    sink.need_keyframe();
                }
            }
        }
        let last = batch.len().saturating_sub(1);
        for (i, frame) in batch.drain(..).enumerate() {
            if (broken || frame.codec != decoders.codec) && !frame.keyframe {
                continue;
            }
            broken = false;
            let show = i == last;
            match decoders.decode(frame.codec, &frame.data, show.then_some(&mut rgba)) {
                Ok(Some((width, height))) if show => {
                    let picture =
                        Picture { width, height, rgba: std::mem::take(&mut rgba), captured_us: frame.captured_us };
                    rgba = sink.show(picture).unwrap_or_default();
                }
                Ok(_) => {}
                Err(e) => {
                    tracing::debug!("{e}");
                    broken = true;
                    sink.need_keyframe();
                }
            }
        }
        let plays_av1 = decoders.get_av1_ready(status.av1_offered.load(Ordering::Relaxed));
        status.plays_av1.store(plays_av1, Ordering::Relaxed);
        status.on_hardware.store(decoders.on_hardware(), Ordering::Relaxed);
    }
}

/// A decoder for each codec the stream may come in.
struct Decoders {
    /// Of the last frame.
    codec: Codec,
    h264: Option<Decoder>,
    av1: Option<Av1Decoder>,
    /// This stream's AV1 didn't work out.
    av1_failed: bool,
}

impl Decoders {
    fn decode(&mut self, codec: Codec, data: &[u8], rgba: Option<&mut Vec<u8>>) -> Result<Option<(u32, u32)>, String> {
        if self.codec != codec {
            tracing::debug!("the stream goes on in {codec:?}");
            self.codec = codec;
        }
        match codec {
            Codec::H264 => match &mut self.h264 {
                Some(decoder) => decoder,
                none => none.insert(Decoder::new()?),
            }
            .decode(data, rgba),
            Codec::Av1 => {
                // Starts again from a keyframe if it's needed again.
                self.h264 = None;
                let decoder = self.av1.as_mut().ok_or("there's no AV1 decoder")?;
                match decoder.decode(data, rgba) {
                    Ok(Some(size)) => Ok(Some(size)),
                    Ok(None) => Err("a frame gave no picture".into()),
                    Err(e) => {
                        self.av1_gave_up(&e);
                        Err(e)
                    }
                }
            }
        }
    }

    /// Sees to it that there's an AV1 decoder if one is wanted. Returns whether it's ready.
    fn get_av1_ready(&mut self, offered: bool) -> bool {
        if !offered || !codec::hardware_decoding() {
            (self.av1, self.av1_failed) = (None, false);
            return false;
        }
        if self.av1_failed {
            return false;
        }
        match self.av1.get_or_insert_with(Av1Decoder::start).is_ready() {
            Ok(ready) => ready,
            Err(e) => {
                self.av1_gave_up(&e);
                false
            }
        }
    }

    fn av1_gave_up(&mut self, why: &str) {
        tracing::info!("staying with H.264: {why}");
        (self.av1, self.av1_failed) = (None, true);
    }

    fn on_hardware(&self) -> bool {
        self.codec == Codec::Av1 || self.h264.as_ref().is_some_and(Decoder::on_hardware)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc as std_mpsc;
    use std::time::Duration;

    use super::*;
    use crate::codec::Encoder;
    use crate::convert;
    use crate::synthetic::TestPattern;

    enum Seen {
        Picture(u64),
        NeedKey,
    }

    struct Tap(std_mpsc::Sender<Seen>);

    impl PictureSink for Tap {
        fn show(&mut self, picture: Picture) -> Option<Vec<u8>> {
            assert_eq!(picture.rgba.len(), (picture.width * picture.height * 4) as usize);
            let _ = self.0.send(Seen::Picture(picture.captured_us));
            Some(picture.rgba)
        }
        fn need_keyframe(&mut self) {
            let _ = self.0.send(Seen::NeedKey);
        }
    }

    #[test]
    fn held_frames_keep_their_order_and_pace() {
        let (w, h) = (160u32, 96u32);
        let mut pattern = TestPattern::new(w, h);
        let mut enc = Encoder::new(w, h, 30, 500_000).unwrap();
        let mut i420 = Vec::new();
        let (tx, rx) = std_mpsc::channel();
        let player = Player::new(Tap(tx));
        let start = Instant::now();
        let hold = Duration::from_millis(150);
        for i in 0..8u64 {
            convert::bgra_to_i420(&pattern.render(i * 40), w, h, w as usize * 4, &mut i420);
            let frame = enc.encode(&i420, i == 0, i * 40).unwrap().unwrap();
            player.push_later(frame.data, Codec::H264, frame.keyframe, i + 1, hold);
            std::thread::sleep(Duration::from_millis(30));
        }
        // Each comes that much later, and none is skipped for the ones already waiting behind it.
        for i in 0..8u64 {
            let Seen::Picture(n) = rx.recv_timeout(Duration::from_secs(5)).unwrap() else { panic!("lost track") };
            assert_eq!(n, i + 1);
        }
        assert!(start.elapsed() >= hold + Duration::from_millis(7 * 30));
    }

    #[test]
    fn dropping_it_doesnt_wait_for_held_frames() {
        let mut enc = Encoder::new(64, 64, 30, 500_000).unwrap();
        let mut i420 = Vec::new();
        convert::bgra_to_i420(&TestPattern::new(64, 64).render(0), 64, 64, 64 * 4, &mut i420);
        let (tx, rx) = std_mpsc::channel();
        let player = Player::new(Tap(tx));
        for i in 0..8 {
            let frame = enc.encode(&i420, true, i * 40).unwrap().unwrap();
            player.push_later(frame.data, Codec::H264, true, i, Duration::from_secs(3));
        }
        // Let it start waiting for the first.
        std::thread::sleep(Duration::from_millis(100));
        let dropping = Instant::now();
        drop(player);
        assert!(dropping.elapsed() < Duration::from_secs(1), "{:?}", dropping.elapsed());
        assert_eq!(rx.iter().count(), 0, "showed what wasn't due");
    }

    #[test]
    fn plays_from_the_first_keyframe_and_asks_after_corruption() {
        let (w, h) = (160u32, 96u32);
        let mut pattern = TestPattern::new(w, h);
        let mut enc = Encoder::new(w, h, 30, 500_000).unwrap();
        let mut i420 = Vec::new();
        let mut frames = Vec::new();
        for i in 0..8u64 {
            convert::bgra_to_i420(&pattern.render(i * 40), w, h, w as usize * 4, &mut i420);
            if let Some(out) = enc.encode(&i420, i == 5, i * 40).unwrap() {
                frames.push((out, i));
            }
        }
        let (tx, rx) = std_mpsc::channel();
        let player = Player::new(Tap(tx));
        // A P-frame first is ignored; the keyframe and what follows play.
        let p = frames.iter().find(|(f, _)| !f.keyframe).unwrap();
        player.push(p.0.data.clone(), false, 999);
        for (f, i) in &frames {
            player.push(f.data.clone(), f.keyframe, *i);
            std::thread::sleep(Duration::from_millis(5));
        }
        let mut seen = Vec::new();
        while !matches!(seen.last(), Some(Seen::Picture(7))) {
            seen.push(rx.recv_timeout(Duration::from_secs(10)).expect("never showed the last frame"));
        }
        // Garbage makes it ask for a keyframe.
        player.push(vec![0, 0, 0, 1, 0x41, 0xff, 0x00, 0x13, 0x37], false, 1000);
        drop(player);
        seen.extend(rx.try_iter());
        let shown: Vec<u64> =
            seen.iter().filter_map(|s| if let Seen::Picture(t) = s { Some(*t) } else { None }).collect();
        assert!(!shown.contains(&999), "showed a frame from before the first keyframe");
        assert!(seen.iter().any(|s| matches!(s, Seen::NeedKey)), "didn't ask for a keyframe after corrupt data");
    }
}
