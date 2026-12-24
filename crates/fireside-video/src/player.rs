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

use crate::codec::Decoder;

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
    keyframe: bool,
    captured_us: u64,
    /// Not to be decoded before.
    due: Instant,
}

/// Decodes one share. Dropping it stops the thread, without waiting for frames that are held back.
pub struct Player {
    tx: Option<mpsc::Sender<Input>>,
    thread: Option<JoinHandle<()>>,
    on_hardware: Arc<AtomicBool>,
}

impl Player {
    pub fn new(sink: impl PictureSink) -> Self {
        let (tx, rx) = mpsc::channel();
        let on_hardware = Arc::new(AtomicBool::new(false));
        let report = on_hardware.clone();
        let thread = std::thread::Builder::new()
            .name("fireside-player".into())
            .spawn(move || run(rx, sink, &report))
            .expect("spawn player thread");
        Self { tx: Some(tx), thread: Some(thread), on_hardware }
    }

    /// Whether the graphics card decoded the last frame.
    pub fn on_hardware(&self) -> bool {
        self.on_hardware.load(Ordering::Relaxed)
    }

    /// Queues the next frame, in order.
    pub fn push(&self, data: Vec<u8>, keyframe: bool, captured_us: u64) {
        self.push_later(data, keyframe, captured_us, Duration::ZERO);
    }

    /// Queues the next frame, in order, to be decoded once `hold` has passed (the stream's sound
    /// takes that much longer).
    pub fn push_later(&self, data: Vec<u8>, keyframe: bool, captured_us: u64, hold: Duration) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(Input { data, keyframe, captured_us, due: Instant::now() + hold });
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

fn run(rx: mpsc::Receiver<Input>, mut sink: impl PictureSink, on_hardware: &AtomicBool) {
    let mut decoder = match Decoder::new() {
        Ok(decoder) => decoder,
        Err(e) => {
            tracing::error!("{e}");
            return;
        }
    };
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
            if broken && !frame.keyframe {
                continue;
            }
            broken = false;
            let show = i == last;
            match decoder.decode(&frame.data, show.then_some(&mut rgba)) {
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
        on_hardware.store(decoder.on_hardware(), Ordering::Relaxed);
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
            player.push_later(frame.data, frame.keyframe, i + 1, hold);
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
            player.push_later(frame.data, true, i, Duration::from_secs(3));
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
        // Garbage makes it ask for a keyframe.
        player.push(vec![0, 0, 0, 1, 0x41, 0xff, 0x00, 0x13, 0x37], false, 1000);
        drop(player);
        let seen: Vec<Seen> = rx.try_iter().collect();
        let shown: Vec<u64> =
            seen.iter().filter_map(|s| if let Seen::Picture(t) = s { Some(*t) } else { None }).collect();
        assert!(!shown.contains(&999), "showed a frame from before the first keyframe");
        assert!(shown.contains(&7), "never showed the last frame: {shown:?}");
        assert!(seen.iter().any(|s| matches!(s, Seen::NeedKey)), "didn't ask for a keyframe after corrupt data");
    }
}
