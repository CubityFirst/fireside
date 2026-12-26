//! Showing your own camera: a small RGBA copy of captured frames, before encoding, so the
//! self-view has no network delay and costs no decoding.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use fireside_proto::video::fit_within;

use crate::camera::{self, CameraId};
use crate::capture::{CapturedFrame, FrameSlot, Next};
use crate::convert;
use crate::player::Picture;

/// Whether your own camera or share is shown large, which takes a sharper picture than a call tile
/// does. Whoever shows it keeps a copy, and can change it at any time.
#[derive(Debug, Clone, Default)]
pub struct Large(Arc<AtomicBool>);

impl Large {
    pub fn set(&self, large: bool) {
        self.0.store(large, Ordering::Relaxed);
    }

    pub fn get(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

/// Whether a camera's picture is flipped left to right, like a mirror: for everyone watching and
/// for you alike, so what you see is what's sent. Whoever turned the camera on keeps a copy, and can
/// change it at any time.
#[derive(Debug, Clone, Default)]
pub struct Mirrored(Arc<AtomicBool>);

impl Mirrored {
    pub fn new(mirrored: bool) -> Self {
        Self(Arc::new(AtomicBool::new(mirrored)))
    }

    pub fn set(&self, mirrored: bool) {
        self.0.store(mirrored, Ordering::Relaxed);
    }

    pub fn get(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }

    /// Flips a captured frame if it's on. Before anything else is made from the frame.
    pub(crate) fn apply(&self, frame: &mut CapturedFrame) {
        if self.get() && frame.stride > 0 {
            convert::mirror(&mut frame.bgra, frame.width, frame.stride);
        }
    }
}

/// The box pictures of yourself fit in: plenty for a tile and cheap to make 30 times a second, or
/// for showing it `large`.
pub(crate) fn picture_box(large: bool) -> (u32, u32) {
    if large { (1920, 1080) } else { (640, 360) }
}

/// Where self-view pictures go, at a size that fits in a call tile, or sharper while it's [`Large`].
pub struct Preview {
    sink: Box<dyn FnMut(Picture) -> Option<Vec<u8>> + Send>,
    large: Large,
    /// Buffers kept between pictures: scratch space, and a spent picture.
    scratch: [Vec<u8>; 2],
    scaled: Vec<u8>,
}

impl Preview {
    /// `sink` gets each picture and may hand back a spent buffer for reuse.
    pub fn new(sink: impl FnMut(Picture) -> Option<Vec<u8>> + Send + 'static) -> Self {
        Self { sink: Box::new(sink), large: Large::default(), scratch: Default::default(), scaled: Vec::new() }
    }

    /// Makes its pictures sharper while `large` says so.
    pub fn sized_by(self, large: Large) -> Self {
        Self { large, ..self }
    }

    /// Makes a picture from a captured BGRA frame (rows tightly packed).
    pub(crate) fn show(&mut self, frame: &CapturedFrame) {
        if frame.stride != frame.width as usize * 4 || frame.width < 2 || frame.height < 2 {
            return;
        }
        let (w, h) = {
            let (box_w, box_h) = picture_box(self.large.get());
            fit_within(frame.width, frame.height, box_w, box_h)
        };
        let mut rgba = std::mem::take(&mut self.scaled);
        let size = (frame.width, frame.height);
        convert::bgra_to_small_rgba(&frame.bgra, size, (w, h), self.scratch.each_mut(), &mut rgba);
        let picture = Picture { width: w, height: h, rgba, captured_us: frame.captured_us };
        self.scaled = (self.sink)(picture).unwrap_or_default();
    }
}

/// A camera turned on only to show it to yourself (in the camera picker). Dropping it turns the
/// camera off.
pub struct CameraPreview {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl CameraPreview {
    /// `on_closed` runs if the camera stops by itself (taken by another app, unplugged).
    pub fn start(
        camera: &CameraId,
        width: u32,
        height: u32,
        fps: u32,
        mirrored: Mirrored,
        mut preview: Preview,
        on_closed: impl FnOnce() + Send + 'static,
    ) -> Result<Self, String> {
        let capture = camera::start(camera, width, height, fps)?;
        let stop = Arc::new(AtomicBool::new(false));
        let thread = std::thread::Builder::new()
            .name("fireside-camera-preview".into())
            .spawn({
                let stop = stop.clone();
                move || {
                    if show_all(capture.slot(), &mirrored, &mut preview, &stop) {
                        on_closed();
                    }
                }
            })
            .map_err(|e| format!("couldn't start the preview thread: {e}"))?;
        Ok(Self { stop, thread: Some(thread) })
    }
}

/// Shows a camera's frames until `stop`. `true` if the camera stopped by itself instead.
fn show_all(slot: &FrameSlot, mirrored: &Mirrored, preview: &mut Preview, stop: &AtomicBool) -> bool {
    while !stop.load(Ordering::Relaxed) {
        match slot.wait(Duration::from_millis(100)) {
            Next::Frame(mut frame) => {
                mirrored.apply(&mut frame);
                preview.show(&frame);
                slot.recycle(frame.bgra);
            }
            Next::Idle => {}
            Next::Closed => return !stop.load(Ordering::Relaxed),
        }
    }
    false
}

impl Drop for CameraPreview {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;

    #[test]
    fn previews_are_small_opaque_and_the_right_way_round() {
        let (tx, rx) = mpsc::channel();
        let mut preview = Preview::new(move |p: Picture| {
            let _ = tx.send(p);
            None
        });
        // 1280x720: the left half blue, the right half red (BGRA), alpha zero as cameras send it.
        let (w, h) = (1280u32, 720u32);
        let bgra: Vec<u8> =
            (0..w * h).flat_map(|i| if i % w < w / 2 { [255u8, 0, 0, 0] } else { [0, 0, 255, 0] }).collect();
        preview.show(&CapturedFrame { width: w, height: h, stride: w as usize * 4, bgra, captured_us: 7 });
        let p = rx.recv().unwrap();
        assert_eq!((p.width, p.height), (640, 360));
        // As captured: blue is still on the left, as RGBA, and opaque.
        let near = |px: &[u8], want: [u8; 4]| px.iter().zip(want).all(|(a, b)| a.abs_diff(b) <= 4);
        assert!(near(&p.rgba[..4], [0, 0, 255, 255]), "{:?}", &p.rgba[..4]);
        let last = p.rgba.len() - 4;
        assert!(near(&p.rgba[last..], [255, 0, 0, 255]), "{:?}", &p.rgba[last..]);
        assert!(p.rgba.as_chunks::<4>().0.iter().all(|px| px[3] == 255));
    }

    #[test]
    fn a_camera_thats_off_is_shown_as_it_would_be_sent() {
        let (tx, rx) = mpsc::channel();
        // Whether its white half, captured on the left, is shown there.
        let mut preview = Preview::new(move |p: Picture| {
            let _ = tx.send(p.rgba[0] > p.rgba[(p.width as usize - 1) * 4]);
            None
        });
        let (slot, mirrored, stop) = (FrameSlot::default(), Mirrored::default(), AtomicBool::new(false));
        // Judged once the thread is done: a scope waits for it, even when a check in there fails.
        let (shown, by_itself) = std::thread::scope(|scope| {
            let showing = scope.spawn(|| show_all(&slot, &mirrored, &mut preview, &stop));
            let shown = [false, true, false].map(|flipped| {
                mirrored.set(flipped);
                let (width, height) = (64u32, 36u32);
                let bgra = (0..width * height).flat_map(|i| [if i % width < width / 2 { 255u8 } else { 0 }; 4]);
                slot.put(CapturedFrame { width, height, stride: 64 * 4, bgra: bgra.collect(), captured_us: 7 });
                rx.recv_timeout(Duration::from_secs(10))
            });
            slot.close();
            (shown, showing.join().unwrap())
        });
        assert_eq!(shown, [Ok(true), Ok(false), Ok(true)]);
        assert!(by_itself);
    }

    #[test]
    fn shown_large_its_as_sharp_as_the_camera() {
        let (tx, rx) = mpsc::channel();
        let large = Large::default();
        let mut preview = Preview::new(move |p: Picture| {
            let _ = tx.send((p.width, p.height, p.rgba.len()));
            None
        })
        .sized_by(large.clone());
        let mut size = |(width, height): (u32, u32), on: bool| {
            large.set(on);
            let stride = width as usize * 4;
            preview.show(&CapturedFrame {
                width,
                height,
                stride,
                bgra: vec![9; stride * height as usize],
                captured_us: 7,
            });
            let (w, h, len) = rx.recv().unwrap();
            assert_eq!(len, (w * h * 4) as usize);
            (w, h)
        };
        assert_eq!(size((1280, 720), true), (1280, 720));
        assert_eq!(size((2560, 1440), true), (1920, 1080));
        assert_eq!(size((1280, 720), false), (640, 360), "small again in a tile");
    }
}
