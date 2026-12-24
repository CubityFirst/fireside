//! Pixel work between capture and the encoder: area-averaging downscale and BGRA to I420 (and
//! back, small, for the sharer's own preview).
//!
//! Both use SIMD code from pure-Rust crates (`fast_image_resize`, `yuvutils-rs`), so builds
//! still need nothing beyond a C compiler for OpenH264, and a 1440p frame scales and converts in
//! a few milliseconds.

use std::cell::RefCell;

use fast_image_resize::images::{Image, ImageRef};
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use yuvutils_rs::{BufferStoreMut, YuvConversionMode, YuvPlanarImage, YuvPlanarImageMut, YuvRange, YuvStandardMatrix};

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
    let luma = |w: u32, h: u32| w as usize * h as usize;
    let (y, uv) = (luma(w, h), luma(w, h) / 4);
    let (dy, duv) = (luma(dw, dh), luma(dw, dh) / 4);
    let small = if (w, h) == (dw, dh) {
        src
    } else {
        planes.resize(dy + 2 * duv, 0);
        let options = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::Box));
        let mut plane = |from: std::ops::Range<usize>, to: std::ops::Range<usize>, shrink: u32| {
            let src = ImageRef::new(w / shrink, h / shrink, &src[from], PixelType::U8).expect("a whole plane");
            let mut dst = Image::from_slice_u8(dw / shrink, dh / shrink, &mut planes[to], PixelType::U8)
                .expect("planes sized above");
            RESIZER.with_borrow_mut(|r| r.resize(&src, &mut dst, &options)).expect("same pixel types");
        };
        plane(0..y, 0..dy, 1);
        plane(y..y + uv, dy..dy + duv, 2);
        plane(y + uv..y + 2 * uv, dy + duv..dy + 2 * duv, 2);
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
}
