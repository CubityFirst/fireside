//! Showing your own screen share: a small copy of the pictures being sent. It's made from what
//! the encoder was just given, so there's no second capture, no decoding and no server involved,
//! and it works with nobody watching: nothing is encoded then, so it's made from what was captured.
//!
//! The share comes first. A picture is made only after its frame has been sent, at most every
//! [`EVERY`], and hardly at all while encoding takes the whole frame interval. Nothing queues:
//! skipped pictures are gone, except the newest, which is shown once the screen goes still.

use std::time::{Duration, Instant};

use crate::capture::CapturedFrame;
use crate::convert;
use crate::player::Picture;
use crate::preview::{Large, picture_box};

/// Shortest time between pictures: about 15 a second. A little under the interval, so jitter doesn't
/// skip frames of a 15 fps share.
const EVERY: Duration = Duration::from_millis(60);
/// How often a picture is made even when the encoder has no time to spare.
const WHEN_BUSY: Duration = Duration::from_secs(1);

/// Where pictures of your own share go.
pub struct SharePreview {
    sink: Box<dyn FnMut(Picture) -> Option<Vec<u8>> + Send>,
    /// Buffers kept between pictures: the scaled I420 planes, and a spent RGBA one.
    planes: Vec<u8>,
    rgba: Vec<u8>,
    /// The whole captured frame as I420, while nobody is watching.
    whole: Vec<u8>,
    shown: Option<Instant>,
    /// The newest frame sent isn't the one shown.
    behind: bool,
    large: Large,
    /// Whether the last picture was made to be shown large.
    was_large: bool,
    /// How long the last picture took to make.
    cost: Duration,
}

impl SharePreview {
    /// `sink` gets each picture and may hand back a spent buffer for reuse.
    pub fn new(sink: impl FnMut(Picture) -> Option<Vec<u8>> + Send + 'static) -> Self {
        // Behind from the start: the first frame may have been sent before this was attached.
        Self {
            sink: Box::new(sink),
            planes: Vec::new(),
            rgba: Vec::new(),
            whole: Vec::new(),
            shown: None,
            behind: true,
            large: Large::default(),
            was_large: false,
            cost: Duration::ZERO,
        }
    }

    /// Makes its pictures sharper while `large` says so.
    pub fn sized_by(self, large: Large) -> Self {
        Self { large, ..self }
    }

    /// A frame (`w` x `h`, as given to the encoder) was sent, which took `busy` of the
    /// `interval` between frames.
    pub(crate) fn sent(&mut self, i420: &[u8], (w, h): (u32, u32), at: u64, busy: Duration, interval: Duration) {
        self.behind = true;
        let spare = busy + self.cost < interval;
        if self.due(if spare { EVERY } else { WHEN_BUSY }) {
            self.show(i420, w, h, at);
        }
    }

    /// There's nothing to send right now: shows the last frame sent, if it was skipped.
    pub(crate) fn idle(&mut self, i420: &[u8], (w, h): (u32, u32), at: u64) {
        if self.out_of_date() && self.due(EVERY) {
            self.show(i420, w, h, at);
        }
    }

    /// Nobody is watching, so `frame` isn't sent. Shows it as it would look at the `size` it would
    /// be sent at. `new` unless it's the one from last time.
    pub(crate) fn unsent(&mut self, frame: &CapturedFrame, size: (u32, u32), new: bool) {
        self.behind |= new;
        if self.out_of_date() && self.due(EVERY) {
            let (width, height) = self.size_for(size);
            let mut whole = std::mem::take(&mut self.whole);
            self.make(width, height, frame.captured_us, |planes, rgba| {
                let from = (frame.width, frame.height);
                convert::bgra_to_small_rgba(&frame.bgra, from, (width, height), [&mut whole, planes], rgba);
            });
            self.whole = whole;
        }
    }

    /// Whether the last picture is of an older frame, or was made for another size on screen.
    fn out_of_date(&self) -> bool {
        self.behind || self.was_large != self.large.get()
    }

    /// How big to make the next picture, of a frame this size.
    fn size_for(&mut self, frame: (u32, u32)) -> (u32, u32) {
        self.was_large = self.large.get();
        picture_size(frame, picture_box(self.was_large))
    }

    fn due(&self, every: Duration) -> bool {
        self.shown.is_none_or(|t| t.elapsed() >= every)
    }

    fn show(&mut self, i420: &[u8], w: u32, h: u32, captured_us: u64) {
        let (width, height) = self.size_for((w, h));
        self.make(width, height, captured_us, |planes, rgba| {
            convert::i420_to_small_rgba(i420, (w, h), (width, height), planes, rgba);
        });
    }

    /// Shows the picture `draw` makes, given the scratch planes and the buffer to fill.
    fn make(&mut self, width: u32, height: u32, captured_us: u64, draw: impl FnOnce(&mut Vec<u8>, &mut Vec<u8>)) {
        let started = Instant::now();
        let mut rgba = std::mem::take(&mut self.rgba);
        draw(&mut self.planes, &mut rgba);
        self.rgba = (self.sink)(Picture { width, height, rgba, captured_us }).unwrap_or_default();
        self.behind = false;
        self.shown = Some(started);
        self.cost = started.elapsed();
    }
}

/// `w` x `h` scaled down to fit in a box, keeping its shape: even, but without the smallest
/// size `fireside_proto::video::fit_within` keeps to for encoders, which would fatten a thin strip.
fn picture_size((w, h): (u32, u32), (box_w, box_h): (u32, u32)) -> (u32, u32) {
    let (w, h) = (u64::from(w.max(1)), u64::from(h.max(1)));
    let (box_w, box_h) = (u64::from(box_w), u64::from(box_h));
    let (w, h) = if w <= box_w && h <= box_h {
        (w, h)
    } else if w * box_h >= h * box_w {
        (box_w, h * box_w / w)
    } else {
        (w * box_h / h, box_h)
    };
    let even = |side: u64| (side as u32 & !1).max(2);
    (even(w), even(h))
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;

    const FRAME: Duration = Duration::from_millis(33);
    const QUICK: Duration = Duration::from_millis(5);

    fn preview() -> (SharePreview, mpsc::Receiver<Picture>) {
        let (tx, rx) = mpsc::channel();
        let preview = SharePreview::new(move |p| {
            let _ = tx.send(p);
            None
        });
        (preview, rx)
    }

    /// `w` x `h`, the left half blue and the right half red.
    fn halves(w: u32, h: u32) -> Vec<u8> {
        let bgra: Vec<u8> =
            (0..w * h).flat_map(|i| if i % w < w / 2 { [255u8, 0, 0, 0] } else { [0, 0, 255, 0] }).collect();
        let mut i420 = Vec::new();
        convert::bgra_to_i420(&bgra, w, h, w as usize * 4, &mut i420);
        i420
    }

    #[test]
    fn pictures_are_small_opaque_unmirrored_and_keep_their_shape() {
        for (size, want) in [
            ((1920, 1080), (640, 360)),
            ((2560, 720), (640, 180)),
            ((608, 1080), (202, 360)),
            // Thin strips stay thin.
            ((1920, 24), (640, 8)),
            ((1920, 4), (640, 2)),
            ((64, 2160), (10, 360)),
            // Smaller than the box: as it is.
            ((320, 200), (320, 200)),
        ] {
            let (mut preview, rx) = preview();
            preview.sent(&halves(size.0, size.1), size, 7, QUICK, FRAME);
            let p = rx.try_recv().unwrap();
            assert_eq!((p.width, p.height, p.captured_us), (want.0, want.1, 7), "{size:?}");
            assert_eq!(p.rgba.len(), (want.0 * want.1 * 4) as usize);
            // Blue stays on the left, red on the right (through limited-range YUV, so roughly).
            let near = |px: &[u8], want: [u8; 4]| px.iter().zip(want).all(|(a, b)| a.abs_diff(b) <= 4);
            assert!(near(&p.rgba[..4], [0, 0, 255, 255]), "{:?}", &p.rgba[..4]);
            let last = &p.rgba[p.rgba.len() - 4..];
            assert!(near(last, [255, 0, 0, 255]), "{last:?}");
        }
    }

    #[test]
    fn skipped_pictures_are_dropped_but_the_last_one_shows_when_the_screen_goes_still() {
        let (mut preview, rx) = preview();
        let frame = halves(320, 180);
        for at in 1..=5 {
            preview.sent(&frame, (320, 180), at, QUICK, FRAME);
        }
        assert_eq!(rx.try_iter().map(|p| p.captured_us).collect::<Vec<_>>(), [1], "one per interval");
        std::thread::sleep(EVERY);
        preview.idle(&frame, (320, 180), 5);
        // Shown now, so there's nothing left to catch up on.
        std::thread::sleep(EVERY);
        preview.idle(&frame, (320, 180), 5);
        assert_eq!(rx.try_iter().map(|p| p.captured_us).collect::<Vec<_>>(), [5]);
    }

    #[test]
    fn shown_large_a_still_screen_turns_sharp_at_once_and_small_again_after() {
        let (preview, rx) = preview();
        let large = Large::default();
        let mut preview = preview.sized_by(large.clone());
        let frame = halves(2560, 1440);
        let mut still = |on: bool| {
            large.set(on);
            std::thread::sleep(EVERY);
            preview.idle(&frame, (2560, 1440), 5);
            rx.try_iter().map(|p| (p.width, p.height)).collect::<Vec<_>>()
        };
        assert_eq!(still(false), [(640, 360)]);
        assert_eq!(still(true), [(1920, 1080)]);
        assert_eq!(still(true), [], "it hasn't changed");
        assert_eq!(still(false), [(640, 360)]);
    }

    #[test]
    fn an_encoder_with_no_time_to_spare_is_left_alone() {
        let (mut preview, rx) = preview();
        let frame = halves(320, 180);
        preview.sent(&frame, (320, 180), 1, FRAME, FRAME);
        std::thread::sleep(EVERY);
        preview.sent(&frame, (320, 180), 2, FRAME, FRAME);
        assert_eq!(rx.try_iter().count(), 1);
        preview.sent(&frame, (320, 180), 3, QUICK, FRAME);
        assert_eq!(rx.try_iter().map(|p| p.captured_us).collect::<Vec<_>>(), [3]);
    }

    #[test]
    fn attached_after_the_first_frame_it_still_shows_a_still_screen() {
        let (mut preview, rx) = preview();
        preview.idle(&halves(320, 180), (320, 180), 9);
        assert_eq!(rx.try_recv().unwrap().captured_us, 9);
    }
}
