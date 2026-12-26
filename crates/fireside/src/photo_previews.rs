//! Making the previews that go out with pictures (see [`fireside_proto::attachment`]): a copy no
//! larger than chat draws it, for others to load instead of the whole file.
//!
//! It's made of the decoded pixels alone, already the right way up, so nothing else in the file goes
//! along: not where a photo was taken, nor with what. Work starts when a picture is attached, off the
//! UI thread, so it's usually done by the time the message is sent. In a browser scaling is off the
//! page's thread, and only encoding the small copy is on it.

#[cfg(target_arch = "wasm32")]
use std::cell::{Cell, RefCell};
#[cfg(target_arch = "wasm32")]
use std::collections::VecDeque;
use std::sync::Arc;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::Mutex;

use fireside_core::files::{Preview, PreviewMaker};
use fireside_proto::attachment::{MAX_PREVIEW_BYTES, is_preview};
use fireside_proto::image::inspect;
use rune::image::{encode_jpeg_rgb8, encode_png_rgba8};

use crate::ui::embeds::{DECODE_LIMITS, DECODE_SCALE, MAX_H, MAX_W};

/// Smaller files load quickly as they are.
const WORTH_IT_FROM: usize = 128 * 1024;
/// A preview has to be at most this part of its file, or it saves too little.
const AT_MOST: usize = 2;
/// The most pixels of one: what chat decodes the file itself to.
const BOX: [u32; 2] = [(MAX_W * DECODE_SCALE) as u32, (MAX_H * DECODE_SCALE) as u32];
const JPEG_QUALITY: u8 = 82;

/// Width, height, and straight-alpha RGBA.
type Pixels = (u32, u32, Vec<u8>);

/// The preview that `file` should have, and what makes it, for [`make`]. `None` for what isn't a
/// picture, is small already, or moves.
pub fn wanted(file: &Arc<[u8]>) -> Option<(Job, Preview)> {
    let still = || inspect(file).is_ok_and(|i| i.frames == 1);
    (file.len() >= WORTH_IT_FROM && still()).then(|| {
        let (maker, preview) = Preview::new();
        (Job { file: file.clone(), maker }, preview)
    })
}

pub struct Job {
    file: Arc<[u8]>,
    maker: PreviewMaker,
}

/// Makes previews one after another, whoever asked, so many large pictures at once don't take all the
/// memory.
#[cfg(not(target_arch = "wasm32"))]
pub fn make(jobs: Vec<Job>) {
    if jobs.is_empty() {
        return;
    }
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
    std::thread::spawn(move || {
        for Job { file, maker } in jobs {
            let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(|broken| broken.into_inner());
            // Taken off the message again.
            if maker.unwanted() {
                continue;
            }
            if let Some(preview) = preview(&file) {
                maker.made(preview.into());
            }
        }
    });
}

#[cfg(not(target_arch = "wasm32"))]
fn preview(file: &[u8]) -> Option<Vec<u8>> {
    let pixels = rune::image::raster_rgba_contain(file, BOX[0], BOX[1], DECODE_LIMITS).ok()?;
    finish(file, pixels)
}

#[cfg(target_arch = "wasm32")]
pub fn make(jobs: Vec<Job>) {
    if jobs.is_empty() {
        return;
    }
    thread_local! {
        static QUEUE: RefCell<VecDeque<Job>> = const { RefCell::new(VecDeque::new()) };
        static WORKING: Cell<bool> = const { Cell::new(false) };
    }
    QUEUE.with_borrow_mut(|queue| queue.extend(jobs));
    if WORKING.replace(true) {
        return;
    }
    wasm_bindgen_futures::spawn_local(async {
        let honest = web::canvas_is_honest().await;
        while let Some(Job { file, maker }) = QUEUE.with_borrow_mut(VecDeque::pop_front) {
            if !honest || maker.unwanted() {
                continue;
            }
            if let Some(preview) = web::shrink(&file).await.and_then(|pixels| finish(&file, pixels)) {
                maker.made(preview.into());
            }
        }
        WORKING.set(false);
    });
}

/// The preview of `file`, from its pixels scaled down to [`BOX`]. `None` if it would save too little.
fn finish(file: &[u8], (w, h, rgba): Pixels) -> Option<Vec<u8>> {
    let most = (file.len() / AT_MOST).min(MAX_PREVIEW_BYTES as usize);
    encode(w, h, &rgba).filter(|preview| preview.len() <= most && is_preview(preview))
}

/// JPEG for photos. PNG for anything see-through, which JPEG can't do, and for artwork and text, which
/// it smudges, unless that's much larger.
fn encode(w: u32, h: u32, rgba: &[u8]) -> Option<Vec<u8>> {
    let png = || encode_png_rgba8(w, h, rgba).ok();
    let pixels = rgba.as_chunks::<4>().0;
    if pixels.iter().any(|px| px[3] != 255) {
        return png();
    }
    let rgb: Vec<u8> = pixels.iter().flat_map(|px| [px[0], px[1], px[2]]).collect();
    let jpeg = encode_jpeg_rgb8(w, h, &rgb, JPEG_QUALITY).ok()?;
    // A photo's neighbouring pixels are hardly ever the same, and it takes a while to find out the slow
    // way that it's large as PNG.
    let same = pixels.windows(2).filter(|px| px[0] == px[1]).count();
    let flat = same * 2 > pixels.len();
    Some(flat.then(png).flatten().filter(|png| png.len() <= jpeg.len() * 2).unwrap_or(jpeg))
}

#[cfg(target_arch = "wasm32")]
mod web {
    use std::cell::Cell;
    use std::sync::Arc;

    use rune::image::{decode_rgba_scaled, probe_raster};

    use super::{BOX, DECODE_LIMITS, Pixels, encode_png_rgba8};

    pub async fn shrink(file: &Arc<[u8]>) -> Option<Pixels> {
        let info = probe_raster(file, DECODE_LIMITS).ok()?;
        let [w, h] = info.upright_size.unwrap_or(info.encoded_size).map(f64::from);
        let scale = (f64::from(BOX[0]) / w).min(f64::from(BOX[1]) / h).min(1.0);
        let side = (w.max(h) * scale).round().max(1.0) as u32;
        decode_rgba_scaled(file.clone(), side, DECODE_LIMITS).await.ok()
    }

    /// Scaling goes through a canvas. Browsers that guard against being recognised by theirs give
    /// noise back instead of what was drawn, and a preview of noise is worse than none. So this puts a
    /// known picture through first, once.
    pub async fn canvas_is_honest() -> bool {
        thread_local!(static HONEST: Cell<Option<bool>> = const { Cell::new(None) });
        if let Some(known) = HONEST.get() {
            return known;
        }
        let drawn: Vec<u8> = (0..64u8).flat_map(|n| [n * 4, 255 - n * 4, n * 3, 255]).collect();
        let back = match encode_png_rgba8(8, 8, &drawn) {
            Ok(png) => decode_rgba_scaled(png, 8, DECODE_LIMITS).await.ok(),
            Err(_) => None,
        };
        // Some browsers only change the odd pixel by a shade, which nobody will see.
        let close =
            |back: &[u8]| back.len() == drawn.len() && back.iter().zip(&drawn).all(|(a, b)| a.abs_diff(*b) <= 8);
        let honest = back.is_some_and(|(_, _, back)| close(&back));
        HONEST.set(Some(honest));
        honest
    }
}

#[cfg(test)]
pub mod tests {
    use fireside_proto::image::{ImageFormat, sniff};
    use rune::image::raster_rgba_contain;

    use super::*;

    /// Something like a photo: colours that change slowly, and a lot of fine grain.
    fn grainy(w: u32, h: u32, color: impl Fn(u32, u32) -> [u8; 4]) -> Vec<u8> {
        let mut state = 0x9e37_79b9u32;
        let mut out = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                let grain = (state >> 24) as u8 / 8;
                let [r, g, b, a] = color(x, y);
                out.extend([r, g, b].map(|c| c.saturating_add(grain)));
                out.push(a);
            }
        }
        out
    }

    fn jpeg(w: u32, h: u32, rgba: &[u8]) -> Vec<u8> {
        let rgb: Vec<u8> = rgba.as_chunks::<4>().0.iter().flat_map(|px| [px[0], px[1], px[2]]).collect();
        encode_jpeg_rgb8(w, h, &rgb, 92).unwrap()
    }

    /// A photo of 1600 by 1200, red on the left and blue on the right, that says it was taken with the
    /// camera on its side, and where.
    pub fn photo() -> Vec<u8> {
        let rgba = grainy(1600, 1200, |x, _| if x < 800 { [200, 20, 20, 255] } else { [20, 20, 200, 255] });
        let mut exif = b"Exif\0\0II*\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0\0\0\0\0".to_vec();
        exif.extend(PLACE);
        let plain = jpeg(1600, 1200, &rgba);
        let len = (exif.len() as u16 + 2).to_be_bytes();
        [&plain[..2], &[0xff, 0xe1], &len, &exif, &plain[2..]].concat()
    }

    const PLACE: &[u8] = b"GPS 52.3702N 4.8952E, serial 0451";

    fn pixels(preview: &[u8]) -> Pixels {
        raster_rgba_contain(preview, 4000, 4000, DECODE_LIMITS).unwrap()
    }

    #[test]
    fn a_photos_is_small_upright_and_says_nothing_else() {
        let photo = photo();
        assert!(photo.windows(PLACE.len()).any(|w| w == PLACE));
        let small = preview(&photo).unwrap();
        assert_eq!(sniff(&small), Some(ImageFormat::Jpeg));
        assert!(small.len() * 5 < photo.len(), "{} of {}", small.len(), photo.len());
        for left in [PLACE, b"Exif", b"GPS"] {
            assert!(!small.windows(left.len()).any(|w| w == left));
        }
        let (w, h, rgba) = pixels(&small);
        assert_eq!((w, h), (450, 600), "on its side");
        let at = |x: u32, y: u32| rgba[((y * w + x) * 4) as usize..][..3].to_vec();
        let (top, bottom) = (at(225, 50), at(225, 550));
        assert!(top[0] > 150 && top[2] < 90 && bottom[2] > 150 && bottom[0] < 90, "{top:?} {bottom:?}");
    }

    #[test]
    fn shape_and_transparency_stay() {
        // See-through on the left.
        let rgba = grainy(1600, 1200, |x, y| [(x / 8) as u8, (y / 6) as u8, 90, if x < 800 { 0 } else { 255 }]);
        let png = encode_png_rgba8(1600, 1200, &rgba).unwrap();
        let small = finish(&png, raster_rgba_contain(&png, 400, 300, DECODE_LIMITS).unwrap()).unwrap();
        let (w, h, back) = pixels(&small);
        assert_eq!((w, h), (400, 300));
        let alpha = |x: usize| back[(150 * 400 + x) * 4 + 3];
        assert_eq!((alpha(20), alpha(380)), (0, 255));

        let wide = jpeg(4000, 400, &grainy(4000, 400, |x, _| [(x / 20) as u8, 60, 60, 255]));
        let (w, h, _) = pixels(&preview(&wide).unwrap());
        assert_eq!((w, h), (800, 80));
        // Never larger than it was.
        let narrow = jpeg(300, 6000, &grainy(300, 6000, |_, y| [(y / 30) as u8, 60, 60, 255]));
        let (w, h, _) = pixels(&preview(&narrow).unwrap());
        assert_eq!((w, h), (30, 600));
    }

    #[test]
    fn artwork_and_text_arent_smudged() {
        // Two colours with hard edges.
        let rgba: Vec<u8> =
            (0..800 * 600u32).flat_map(|i| if i / 10 % 2 == 0 { [0, 0, 0, 255] } else { [255; 4] }).collect();
        let small = finish(&vec![0; 1 << 20], (800, 600, rgba.clone())).unwrap();
        assert_eq!(sniff(&small), Some(ImageFormat::Png));
        assert!(pixels(&small).2 == rgba, "every pixel as it was");
    }

    #[test]
    fn what_wouldnt_gain_from_one_has_none() {
        let wants = |file: Vec<u8>| wanted(&file.into()).is_some();
        assert!(wants(photo()));
        // Small, not a picture, and one that moves.
        assert!(!wants(jpeg(200, 100, &grainy(200, 100, |_, _| [90, 90, 90, 255]))));
        assert!(!wants(vec![b'x'; WORTH_IT_FROM]));
        let frame = [&b"\x2c\0\0\0\0\x01\0\x01\0\0\x02\x02\x44\x01\0"[..]].concat();
        let gif = |frames: usize| {
            let mut gif = b"GIF89a\x01\0\x01\0\x80\0\0\0\0\0\xff\xff\xff".to_vec();
            (0..frames).for_each(|_| gif.extend(&frame));
            gif.push(b';');
            gif.resize(WORTH_IT_FROM, 0);
            gif
        };
        assert!(wants(gif(1)) && !wants(gif(2)));

        // One that's hardly larger than its preview would be, one that's cut short, and one that's
        // larger than any picture is decoded at.
        let modest = jpeg(800, 600, &grainy(800, 600, |x, _| [(x / 4) as u8, 90, 90, 255]));
        assert!(modest.len() > WORTH_IT_FROM, "{}", modest.len());
        assert_eq!(preview(&modest), None);
        let mut lies = photo();
        let at = lies.windows(4).position(|w| w == [0x04, 0xb0, 0x06, 0x40]).expect("its height and width");
        lies[at..at + 4].fill(0xff);
        assert_eq!(preview(&lies), None);
        assert_eq!(preview(&encode_png_rgba8(10, 10, &[9; 400]).unwrap()[..60]), None);
    }
}
