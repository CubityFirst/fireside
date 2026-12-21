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

/// Whether `bytes` is an animated GIF, PNG (APNG) or WebP, from its headers alone.
pub fn is_animated(bytes: &[u8]) -> bool {
    use fireside_proto::ImageFormat;
    match fireside_proto::image::sniff(bytes) {
        Some(ImageFormat::Gif) => gif_frames(bytes) > 1,
        // VP8X's flags: bit 1 says there's an animation.
        Some(ImageFormat::Webp) => bytes.len() > 20 && &bytes[12..16] == b"VP8X" && bytes[20] & 0x02 != 0,
        // An APNG has an acTL chunk before its first IDAT.
        Some(ImageFormat::Png) => {
            let mut at = 8;
            while at + 8 <= bytes.len() {
                let len = u32::from_be_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]) as usize;
                match &bytes[at + 4..at + 8] {
                    b"acTL" => return true,
                    b"IDAT" | b"IEND" => return false,
                    _ => at = at.saturating_add(12).saturating_add(len),
                }
            }
            false
        }
        _ => false,
    }
}

/// Counts a GIF's frames (image descriptors) by walking its blocks, stopping at two.
fn gif_frames(bytes: &[u8]) -> usize {
    /// Skips a run of data sub-blocks starting at `at`, returning the offset after them.
    fn skip_sub_blocks(bytes: &[u8], mut at: usize) -> Option<usize> {
        loop {
            let len = *bytes.get(at)? as usize;
            at += 1 + len;
            if len == 0 {
                return Some(at);
            }
        }
    }
    let Some(&flags) = bytes.get(10) else { return 0 };
    let mut at = 13 + if flags & 0x80 != 0 { 3 << ((flags & 7) + 1) } else { 0 };
    let mut frames = 0;
    while frames < 2 {
        match bytes.get(at) {
            Some(0x2C) => {
                let Some(&local) = bytes.get(at + 9) else { break };
                at += 10 + if local & 0x80 != 0 { 3 << ((local & 7) + 1) } else { 0 };
                // LZW minimum code size, then the image data.
                let Some(next) = skip_sub_blocks(bytes, at + 1) else { break };
                at = next;
                frames += 1;
            }
            Some(0x21) => {
                let Some(next) = skip_sub_blocks(bytes, at + 2) else { break };
                at = next;
            }
            _ => break,
        }
    }
    frames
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
    fn spots_animations() {
        // A 1x1 GIF with no colour table: header, screen descriptor, then `frames` images.
        let gif = |frames: usize| {
            let mut b = b"GIF89a\x01\x00\x01\x00\x00\x00\x00".to_vec();
            for _ in 0..frames {
                b.extend_from_slice(b"\x21\xF9\x04\x00\x0A\x00\x00\x00"); // graphic control
                b.extend_from_slice(b"\x2C\x00\x00\x00\x00\x01\x00\x01\x00\x00"); // descriptor
                b.extend_from_slice(b"\x02\x02\x44\x01\x00"); // LZW data
            }
            b.push(0x3B);
            b
        };
        assert!(!is_animated(&gif(1)));
        assert!(is_animated(&gif(3)));
        let png = encode_png_rgba8(2, 2, &[9; 16]).unwrap();
        assert!(!is_animated(&png));
        let mut apng = png[..8].to_vec();
        apng.extend_from_slice(b"\x00\x00\x00\x08acTL\x00\x00\x00\x02\x00\x00\x00\x00\x00\x00\x00\x00");
        apng.extend_from_slice(&png[8..]);
        assert!(is_animated(&apng));
        let webp = encode_webp_lossless(2, 2, &[9; 16]).unwrap();
        assert!(!is_animated(&webp));
    }

    #[test]
    fn garbage_is_refused() {
        assert!(fit(vec![0; 1024 * 1024], 512 * 1024, 512).is_err());
    }
}
