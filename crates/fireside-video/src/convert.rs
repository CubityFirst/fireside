//! Pixel work between capture and the encoder: area-averaging downscale and BGRA to I420 (and
//! back, small, for the sharer's own preview).
//!
//! Pictures are converted first, which leaves 1.5 bytes a pixel to shrink instead of 4, by
//! [`shrink`]. `yuvutils-rs` converts and `fast_image_resize` scales what isn't I420. Both are pure
//! Rust, so builds still need nothing beyond a C compiler for OpenH264, and a 1440p frame converts
//! and shrinks in a few milliseconds.

use std::cell::RefCell;

use fast_image_resize::images::{Image, ImageRef};
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use yuvutils_rs::{BufferStoreMut, YuvConversionMode, YuvPlanarImage, YuvPlanarImageMut, YuvRange, YuvStandardMatrix};

use crate::shrink;

thread_local! {
    /// The resizer keeps scratch buffers between calls; the sharer scales on one thread.
    static RESIZER: RefCell<Resizer> = RefCell::new(Resizer::new());
}

/// Scales a tightly packed 4-byte-per-pixel image (any channel order) to `dw` x `dh` by area
/// averaging (a box filter), into `out` (resized to `dw * dh * 4`).
pub fn scale(src: &[u8], sw: u32, sh: u32, dw: u32, dh: u32, out: &mut Vec<u8>) {
    let len = dw as usize * dh as usize * 4;
    if sw == dw && sh == dh {
        out.clear();
        out.extend_from_slice(&src[..len]);
        return;
    }
    out.resize(len, 0);
    let src = ImageRef::new(sw, sh, src, PixelType::U8x4).expect("source buffer matches its size");
    let mut dst = Image::from_slice_u8(dw, dh, out, PixelType::U8x4).expect("output sized above");
    // Alpha is ignored rather than premultiplied: capture alpha is meaningless.
    let options = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::Box)).use_alpha(false);
    RESIZER.with_borrow_mut(|r| r.resize(&src, &mut dst, &options)).expect("same pixel types");
}

/// Converts BGRA (alpha ignored) to I420 (BT.601 limited range, what the OpenH264 decoder
/// expects back): the Y plane, then U, then V, in `out` (resized to `w * h * 3 / 2`). `w` and
/// `h` must be even.
pub fn bgra_to_i420(src: &[u8], w: u32, h: u32, stride: usize, out: &mut Vec<u8>) {
    debug_assert!(w.is_multiple_of(2) && h.is_multiple_of(2), "I420 needs even sizes");
    let (wu, hu) = (w as usize, h as usize);
    out.resize(wu * hu * 3 / 2, 0);
    let (y_plane, uv) = out.split_at_mut(wu * hu);
    let (u_plane, v_plane) = uv.split_at_mut(wu * hu / 4);
    let mut image = YuvPlanarImageMut {
        y_plane: BufferStoreMut::Borrowed(y_plane),
        y_stride: w,
        u_plane: BufferStoreMut::Borrowed(u_plane),
        u_stride: w / 2,
        v_plane: BufferStoreMut::Borrowed(v_plane),
        v_stride: w / 2,
        width: w,
        height: h,
    };
    yuvutils_rs::bgra_to_yuv420(
        &mut image,
        src,
        stride as u32,
        YuvRange::Limited,
        YuvStandardMatrix::Bt601,
        YuvConversionMode::Balanced,
    )
    .expect("planes sized above");
}

/// Converts captured BGRA (alpha ignored) of any size to I420 of `dw` x `dh`, which must be even,
/// in `out`. `scratch` is kept between calls.
pub fn bgra_to_scaled_i420(
    src: &[u8],
    (w, h): (u32, u32),
    stride: usize,
    (dw, dh): (u32, u32),
    scratch: &mut Vec<u8>,
    out: &mut Vec<u8>,
) {
    // I420 has no odd sizes, but windows do: their last row or column is left out.
    let even = (w & !1, h & !1);
    if even == (dw, dh) {
        bgra_to_i420(src, dw, dh, stride, out);
    } else if dw <= even.0 && dh <= even.1 {
        bgra_to_i420(src, even.0, even.1, stride, scratch);
        shrink_i420(scratch, even, (dw, dh), out);
    } else {
        // A thin strip, made larger for the encoder's smallest size.
        debug_assert_eq!(stride, w as usize * 4, "captured rows are packed");
        scale(src, w, h, dw, dh, scratch);
        bgra_to_i420(scratch, dw, dh, dw as usize * 4, out);
    }
}

/// Shrinks I420 (as [`bgra_to_i420`] makes it) to `dw` x `dh` by area averaging, into `out`. All
/// sizes must be even.
fn shrink_i420(src: &[u8], (w, h): (u32, u32), (dw, dh): (u32, u32), out: &mut Vec<u8>) {
    debug_assert!([w, h, dw, dh].iter().all(|v| v.is_multiple_of(2)), "I420 needs even sizes");
    let [w, h, dw, dh] = [w, h, dw, dh].map(|v| v as usize);
    out.resize(dw * dh * 3 / 2, 0);
    let (y, uv) = src.split_at(w * h);
    let (dy, duv) = out.split_at_mut(dw * dh);
    shrink::plane(y, (w, h), dy, (dw, dh));
    for (from, to) in uv.chunks_exact(w * h / 4).zip(duv.chunks_exact_mut(dw * dh / 4)) {
        shrink::plane(from, (w / 2, h / 2), to, (dw / 2, dh / 2));
    }
}

/// Converts NV12 (the Y plane, then U and V interleaved, BT.601 limited range, no gaps between
/// rows) to opaque RGBA in `out` (resized to `w * h * 4`).
#[cfg(windows)]
pub fn nv12_to_rgba(src: &[u8], w: u32, h: u32, out: &mut Vec<u8>) {
    out.resize(w as usize * h as usize * 4, 0);
    let (y_plane, uv_plane) = src.split_at(w as usize * h as usize);
    let image = yuvutils_rs::YuvBiPlanarImage { y_plane, y_stride: w, uv_plane, uv_stride: w, width: w, height: h };
    let (range, matrix) = (YuvRange::Limited, YuvStandardMatrix::Bt601);
    yuvutils_rs::yuv_nv12_to_rgba(&image, out, w * 4, range, matrix, YuvConversionMode::Balanced)
        .expect("planes sized above");
}

/// Scales I420 (as [`bgra_to_i420`] makes it) down to `dw` x `dh` and converts it to opaque RGBA
/// in `out`, using `planes` as scratch space. All sizes must be even. Scaling before converting
/// touches 1.5 bytes a pixel instead of 4.
pub fn i420_to_small_rgba(
    src: &[u8],
    (w, h): (u32, u32),
    (dw, dh): (u32, u32),
    planes: &mut Vec<u8>,
    out: &mut Vec<u8>,
) {
    debug_assert!([w, h, dw, dh].iter().all(|v| v.is_multiple_of(2)), "I420 needs even sizes");
    let dy = dw as usize * dh as usize;
    let duv = dy / 4;
    let small = if (w, h) == (dw, dh) {
        src
    } else {
        shrink_i420(src, (w, h), (dw, dh), planes);
        planes
    };
    out.resize(dy * 4, 0);
    let image = YuvPlanarImage {
        y_plane: &small[..dy],
        y_stride: dw,
        u_plane: &small[dy..dy + duv],
        u_stride: dw / 2,
        v_plane: &small[dy + duv..dy + 2 * duv],
        v_stride: dw / 2,
        width: dw,
        height: dh,
    };
    yuvutils_rs::yuv420_to_rgba(&image, out, dw * 4, YuvRange::Limited, YuvStandardMatrix::Bt601)
        .expect("planes sized above");
}

/// Converts captured BGRA of any size to an opaque RGBA picture of `dw` x `dh`, which must be even.
/// By way of I420 if that makes it smaller, which has 1.5 bytes a pixel to scale instead of 4.
/// `whole` and `planes` are kept between calls.
pub fn bgra_to_small_rgba(
    src: &[u8],
    (w, h): (u32, u32),
    (dw, dh): (u32, u32),
    [whole, planes]: [&mut Vec<u8>; 2],
    out: &mut Vec<u8>,
) {
    // I420 has no odd sizes, but windows do: their last row or column is left out.
    let even = (w & !1, h & !1);
    if (w, h) != (dw, dh) && dw <= even.0 && dh <= even.1 {
        bgra_to_i420(src, even.0, even.1, w as usize * 4, whole);
        i420_to_small_rgba(whole, even, (dw, dh), planes, out);
    } else {
        // As it is, or a thin strip that's made larger.
        scale(src, w, h, dw, dh, out);
        bgra_to_rgba(out);
    }
}

/// Flips a 4-byte-per-pixel image left to right, in place. Rows are `stride` bytes apart.
pub fn mirror(pixels: &mut [u8], w: u32, stride: usize) {
    let row_len = w as usize * 4;
    for row in pixels.chunks_mut(stride) {
        // (A captured image's last row can come without its padding.)
        if let Some(row) = row.get_mut(..row_len) {
            row.as_chunks_mut::<4>().0.reverse();
        }
    }
}

/// Swaps BGRA to RGBA in place and makes it opaque.
pub fn bgra_to_rgba(pixels: &mut [u8]) {
    for px in pixels.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
        px[3] = 255;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mirroring_turns_each_row_around_and_leaves_padding_alone() {
        // 3 pixels a row and one of padding, which the last row doesn't have.
        let px = |n: u8| [n, n + 1, n + 2, n + 3];
        let rows = |order: [u8; 7]| order.map(px).concat();
        let mut pixels = rows([0, 10, 20, 99, 30, 40, 50]);
        mirror(&mut pixels, 3, 16);
        assert_eq!(pixels, rows([20, 10, 0, 99, 50, 40, 30]));
        mirror(&mut pixels, 3, 16);
        assert_eq!(pixels, rows([0, 10, 20, 99, 30, 40, 50]));
    }

    #[test]
    fn flat_colour_stays_flat_when_scaled() {
        let (sw, sh) = (333u32, 201u32);
        let src: Vec<u8> = [10u8, 200, 77, 255].repeat((sw * sh) as usize);
        let mut out = Vec::new();
        scale(&src, sw, sh, 160, 96, &mut out);
        assert_eq!(out.len(), 160 * 96 * 4);
        assert!(out.as_chunks::<4>().0.iter().all(|p| *p == [10, 200, 77, 255]));
    }

    #[test]
    fn halving_averages_pixel_pairs() {
        // Columns alternate black and white: halving gives mid grey.
        let src: Vec<u8> = (0..8 * 2).flat_map(|i| if i % 2 == 0 { [0u8; 4] } else { [255u8; 4] }).collect();
        let mut out = Vec::new();
        scale(&src, 8, 2, 4, 1, &mut out);
        assert!(out.iter().all(|&v| v.abs_diff(128) <= 1), "{out:?}");
    }

    #[test]
    fn small_pictures_by_way_of_i420_look_the_same() {
        // Waves in each colour, so anything moved, tinted or read from the wrong place shows. As steep
        // in every small picture: I420 has half the detail in colour, which blurs steeper ones.
        let wave = |at: u32| (at % 256).min(255 - at % 256) as u8;
        for (w, h) in [
            (1280, 720),
            (1920, 1080),
            (2560, 1440),
            (1440, 2560),
            (1281, 721),
            (641, 361),
            (640, 360),
            (1001, 9),
            (3, 2),
        ] {
            let to = fireside_proto::video::fit_within(w, h, 640, 360);
            let px = |x, y| {
                let (x, y) = (2 * x * to.0 / w, 2 * y * to.1 / h);
                [wave(x), wave(y + 40), wave(x + y + 90), 0]
            };
            let src: Vec<u8> = (0..w * h).flat_map(|i| px(i % w, i / w)).collect();
            let (mut want, mut whole, mut planes, mut out) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
            scale(&src, w, h, to.0, to.1, &mut want);
            bgra_to_rgba(&mut want);
            bgra_to_small_rgba(&src, (w, h), to, [&mut whole, &mut planes], &mut out);
            assert_eq!(out.len(), want.len());
            let off = out.iter().zip(&want).map(|(a, b)| a.abs_diff(*b)).max().unwrap();
            // Mostly the row and column left out of odd sizes, and rounding.
            assert!(off <= 10, "{w}x{h}: {off} off");
        }
    }

    #[test]
    fn i420_matches_the_reference_formula() {
        // White, black, and saturated primaries, BT.601 limited range.
        let px = |b: u8, g: u8, r: u8| [b, g, r, 255];
        let mut src = Vec::new();
        for p in [px(255, 255, 255), px(0, 0, 0), px(0, 0, 255), px(0, 255, 0)] {
            // A 2x2 block of each colour, laid out 8x2.
            src.extend_from_slice(&p);
            src.extend_from_slice(&p);
        }
        let row = src.clone();
        src.extend_from_slice(&row);
        let mut out = Vec::new();
        bgra_to_i420(&src, 8, 2, 32, &mut out);
        let (y, uv) = out.split_at(16);
        // Within one step of the textbook values (the SIMD code rounds slightly differently).
        let close = |got: &[u8], want: &[u8]| got.iter().zip(want).all(|(a, b)| a.abs_diff(*b) <= 1);
        assert!(close(&y[..8], &[235, 235, 16, 16, 82, 82, 144, 144]), "Y {:?}", &y[..8]);
        assert!(close(&uv[..4], &[128, 128, 90, 54]), "U {:?}", &uv[..4]);
        assert!(close(&uv[4..], &[128, 128, 240, 34]), "V {:?}", &uv[4..]);
    }

    /// What it replaced: shrinking the four channels, then converting.
    fn scaled_first(src: &[u8], (w, h): (u32, u32), (dw, dh): (u32, u32)) -> Vec<u8> {
        let (mut scaled, mut out) = (Vec::new(), Vec::new());
        scale(src, w, h, dw, dh, &mut scaled);
        bgra_to_i420(&scaled, dw, dh, dw as usize * 4, &mut out);
        out
    }

    /// `w` x `h` with rows `stride` apart and white between them, `px` giving each pixel.
    fn picture((w, h): (u32, u32), stride: usize, mut px: impl FnMut(u32, u32) -> [u8; 3]) -> Vec<u8> {
        let mut out = vec![255; stride * h as usize];
        for (y, row) in out.chunks_exact_mut(stride).enumerate() {
            for x in 0..w as usize {
                row[x * 4..x * 4 + 3].copy_from_slice(&px(x as u32, y as u32));
            }
        }
        out
    }

    fn furthest(a: &[u8], b: &[u8]) -> u8 {
        assert_eq!(a.len(), b.len());
        a.iter().zip(b).map(|(a, b)| a.abs_diff(*b)).max().unwrap()
    }

    #[test]
    fn converting_first_gives_the_same_picture_in_every_shape() {
        // Slow waves in each colour, so anything moved, tinted or read from the wrong place shows.
        let wave = |at: u32| (at % 256).min(255 - at % 256) as u8;
        for size in [
            (2560, 1440),
            (1440, 2560),
            (3440, 1440),
            (3840, 2160),
            (1920, 1080),
            (1366, 768),
            (1281, 721),
            (801, 601),
            (333, 1001),
            (34, 18),
            (17, 17),
            (16, 1001),
            (1001, 9),
            (3, 2),
        ] {
            for gap in [0, 52] {
                let stride = size.0 as usize * 4;
                let px = |x, y| [wave(x), wave(y + 40), wave(x + y + 90)];
                let packed = picture(size, stride, px);
                for (max_w, max_h) in [(1920, 1080), (1280, 720), (640, 360)] {
                    let to = fireside_proto::video::fit_within(size.0, size.1, max_w, max_h);
                    if gap > 0 && (to.0 > size.0 & !1 || to.1 > size.1 & !1) {
                        continue; // Made larger, which takes packed rows.
                    }
                    let src = if gap == 0 { packed.clone() } else { picture(size, stride + gap, px) };
                    let (mut scratch, mut out) = (Vec::new(), Vec::new());
                    bgra_to_scaled_i420(&src, size, stride + gap, to, &mut scratch, &mut out);
                    let off = furthest(&out, &scaled_first(&packed, size, to));
                    assert!(off <= 4, "{size:?} to {to:?}, {gap} between rows: {off} off");
                }
            }
        }
    }

    #[test]
    fn converting_first_gives_the_same_noise_at_half_and_a_third() {
        // Where each pixel covers whole ones, the way it was done before was right too.
        let mut seed = 1u32;
        let src = picture((768, 432), 768 * 4, |_, _| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            [(seed >> 24) as u8, (seed >> 16) as u8, (seed >> 8) as u8]
        });
        for to in [(384, 216), (256, 144)] {
            let (mut scratch, mut out) = (Vec::new(), Vec::new());
            bgra_to_scaled_i420(&src, (768, 432), 768 * 4, to, &mut scratch, &mut out);
            let off = furthest(&out, &scaled_first(&src, (768, 432), to));
            assert!(off <= 3, "to {to:?}: {off} off");
        }
    }

    #[test]
    #[ignore = "a measurement, not a check: run it optimised, with --nocapture"]
    fn how_long_shrinking_takes() {
        let quickest = |f: &mut dyn FnMut()| {
            let once = |_| {
                let started = std::time::Instant::now();
                f();
                started.elapsed().as_secs_f64() * 1000.0
            };
            (0..30).map(once).fold(f64::MAX, f64::min)
        };
        for (size, to) in [
            ((2560, 1440), (1920, 1080)),
            ((3840, 2160), (1920, 1080)),
            ((3840, 2160), (2560, 1440)),
            ((1920, 1080), (1280, 720)),
            ((1366, 768), (1280, 718)),
        ] {
            let src = crate::synthetic::TestPattern::new(size.0, size.1).render(0);
            let before = quickest(&mut || drop(scaled_first(&src, size, to)));
            let (mut scratch, mut out) = (Vec::new(), Vec::new());
            let stride = size.0 as usize * 4;
            let now = quickest(&mut || bgra_to_scaled_i420(&src, size, stride, to, &mut scratch, &mut out));
            println!("{size:?} to {to:?}: {now:.1} ms, {before:.1} ms if scaled first");
        }
    }
}
