//! Fits a picked picture (avatar, server icon, emoji) under the size the server accepts.
//!
//! A file that is already small enough and in a format the protocol carries goes through
//! untouched, so animated GIFs and carefully made icons keep every byte. Anything else is decoded,
//! scaled down to fit a square of `max_side` pixels and re-encoded: lossless WebP or PNG,
//! whichever is smaller, or JPEG when the picture has no transparency and JPEG is smaller still.
//! If that's still too big, JPEG quality drops a few steps, then the picture shrinks further.

use rune::image::{ImageLimits, encode_jpeg_rgb8, encode_png_rgba8, encode_webp_lossless, raster_rgba_contain};

/// JPEG qualities to try, best first, before scaling down further.
const JPEG_QUALITIES: [u8; 4] = [90, 80, 70, 60];
/// Never shrink below this many pixels a side; past it the picture is too small to be worth it.
const MIN_SIDE: u32 = 48;

/// Returns `bytes` itself when it's already acceptable, otherwise a re-encoded copy at most
/// `max_bytes` long.
pub fn fit(bytes: Vec<u8>, max_bytes: usize, max_side: u32) -> Result<Vec<u8>, String> {
    // Also within the pixel and frame limits: a small file can still be too big a picture.
    if bytes.len() <= max_bytes && fireside_proto::image::validate(&bytes).is_ok() {
        return Ok(bytes);
    }
    let mut side = max_side;
    loop {
        let (w, h, rgba) = raster_rgba_contain(&bytes, side, side, ImageLimits::default())
            .map_err(|e| format!("couldn't read the image ({e})"))?;
        if let Some(out) = encode_within(w, h, &rgba, max_bytes) {
            return Ok(out);
        }
        // The decoder never upscales, so a small source comes back smaller than `side`.
        side = side.min(w.max(h)) * 3 / 4;
        if side < MIN_SIDE {
            return Err(format!("couldn't shrink it under {} KB", max_bytes / 1024));
        }
    }
}

/// Encodes straight-alpha RGBA pixels (a crop) to at most `max_bytes`, shrinking them if even
/// the lowest JPEG quality is too big.
pub fn encode(w: u32, h: u32, rgba: &[u8], max_bytes: usize) -> Result<Vec<u8>, String> {
    if let Some(out) = encode_within(w, h, rgba, max_bytes) {
        return Ok(out);
    }
    let png = encode_png_rgba8(w, h, rgba).map_err(|e| format!("couldn't encode the picture ({e})"))?;
    fit(png, max_bytes, w.max(h) * 3 / 4)
}

/// The smallest encoding of these pixels that fits, preferring lossless when it's competitive.
fn encode_within(w: u32, h: u32, rgba: &[u8], max_bytes: usize) -> Option<Vec<u8>> {
    let lossless = [encode_webp_lossless(w, h, rgba), encode_png_rgba8(w, h, rgba)]
        .into_iter()
        .filter_map(Result::ok)
        .min_by_key(Vec::len);
    let opaque = rgba.as_chunks::<4>().0.iter().all(|px| px[3] == 255);
    if !opaque {
        return lossless.filter(|b| b.len() <= max_bytes);
    }
    let rgb: Vec<u8> = rgba.as_chunks::<4>().0.iter().flat_map(|px| [px[0], px[1], px[2]]).collect();
    let mut jpegs = JPEG_QUALITIES.iter().filter_map(|&q| encode_jpeg_rgb8(w, h, &rgb, q).ok());
    let best_jpeg = jpegs.next();
    // Lossless wins when it fits and isn't much bigger than a high-quality JPEG (flat artwork).
    let best = match (lossless, best_jpeg) {
        (Some(l), Some(j)) if l.len() <= max_bytes && l.len() <= j.len() * 3 / 2 => Some(l),
        (_, Some(j)) => Some(j),
        (l, None) => l,
    };
    if let Some(b) = best.filter(|b| b.len() <= max_bytes) {
        return Some(b);
    }
    jpegs.find(|j| j.len() <= max_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Noise doesn't compress, so a big noisy PNG is a worst case.
    fn noisy_png(side: u32, alpha: bool) -> Vec<u8> {
        let mut seed = 0x2545_f491_u32;
        let rgba: Vec<u8> = (0..side * side)
            .flat_map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                let [r, g, b, a] = seed.to_le_bytes();
                [r, g, b, if alpha { a } else { 255 }]
            })
            .collect();
        encode_png_rgba8(side, side, &rgba).unwrap()
    }

    #[test]
    fn small_pictures_pass_through() {
        let png = encode_png_rgba8(4, 4, &[200; 64]).unwrap();
        assert_eq!(fit(png.clone(), 512 * 1024, 512).unwrap(), png);
    }

    #[test]
    fn pictures_with_too_many_pixels_are_shrunk_too() {
        // A small file, but wider than the server accepts.
        let wide = encode_png_rgba8(3000, 8, &[200; 3000 * 8 * 4]).unwrap();
        assert!(wide.len() <= 512 * 1024 && fireside_proto::image::validate(&wide).is_err());
        let out = fit(wide, 512 * 1024, 512).unwrap();
        let info = fireside_proto::image::inspect(&out).unwrap();
        assert!(fireside_proto::image::validate(&out).is_ok());
        assert_eq!(info.width, 512);
    }

    #[test]
    fn big_opaque_pictures_become_small_jpegs() {
        let png = noisy_png(1024, false);
        assert!(png.len() > 512 * 1024);
        let out = fit(png, 512 * 1024, 512).unwrap();
        assert!(out.len() <= 512 * 1024);
        assert_eq!(fireside_proto::image::sniff(&out), Some(fireside_proto::ImageFormat::Jpeg));
    }

    #[test]
    fn transparent_pictures_stay_lossless() {
        let png = noisy_png(1024, true);
        let out = fit(png, 256 * 1024, 128).unwrap();
        assert!(out.len() <= 256 * 1024);
        assert_ne!(fireside_proto::image::sniff(&out), Some(fireside_proto::ImageFormat::Jpeg));
    }

    #[test]
    fn garbage_is_refused() {
        assert!(fit(vec![0; 1024 * 1024], 512 * 1024, 512).is_err());
    }
}
