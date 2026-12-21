//! Images (avatars, server icons and custom emoji) are content-addressed: the protocol only ever
//! carries a SHA-256 hash, and peers fetch bytes they don't have yet. Each image crosses the wire
//! once per client, however many messages mention it.
//!
//! Both sides check an image before keeping it ([`validate`]): how big the file is, and how big
//! its headers say the picture is. A few kilobytes can declare 8192 by 8192 pixels or thousands
//! of frames, and everyone who's shown it would pay for that in memory. Only headers are read
//! ([`inspect`]), so the server never decodes a picture; a file whose headers lie is still held
//! to these limits by the client's decoder.

use sha2::{Digest, Sha256};

/// SHA-256 of the image bytes.
pub type ImageHash = [u8; 32];

/// Largest avatar, icon or emoji either side accepts.
pub const MAX_IMAGE_BYTES: usize = 512 * 1024;

/// Most pixels along either side. The app never draws one of these larger than 80 points, so
/// this is several times what the sharpest screen can show.
pub const MAX_IMAGE_SIDE: u32 = 2048;

/// Most frames in an animation.
pub const MAX_IMAGE_FRAMES: u32 = 300;

/// Most pixels in all of an image's frames together (width × height × frames): a still at
/// [`MAX_IMAGE_SIDE`] has a quarter of this, and a 128 by 128 emoji may use every frame of
/// [`MAX_IMAGE_FRAMES`].
pub const MAX_IMAGE_PIXELS: u64 = 16 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageFormat {
    Png,
    Jpeg,
    Webp,
    Gif,
}

/// What an image's headers declare. See [`inspect`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageInfo {
    pub format: ImageFormat,
    /// The widest and tallest anything in the file claims to be: the picture itself, or a frame
    /// that's larger than it or hangs over its edge.
    pub width: u32,
    pub height: u32,
    /// 1 for a still picture.
    pub frames: u32,
}

const NOT_AN_IMAGE: &str = "image must be PNG, JPEG, WebP or GIF";
const DAMAGED: &str = "image is damaged or incomplete";

pub fn hash(bytes: &[u8]) -> ImageHash {
    Sha256::digest(bytes).into()
}

/// Identifies an image by its magic bytes. Anything else is refused.
pub fn sniff(bytes: &[u8]) -> Option<ImageFormat> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some(ImageFormat::Png)
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some(ImageFormat::Jpeg)
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some(ImageFormat::Webp)
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some(ImageFormat::Gif)
    } else {
        None
    }
}

/// Checks the file's size, its format, and the dimensions and frame count its headers declare.
/// Returns the hash of an acceptable image.
pub fn validate(bytes: &[u8]) -> Result<ImageHash, &'static str> {
    if bytes.len() > MAX_IMAGE_BYTES {
        return Err("image is larger than 512 KB");
    }
    let info = inspect(bytes)?;
    if info.width > MAX_IMAGE_SIDE || info.height > MAX_IMAGE_SIDE {
        return Err("image is larger than 2048 by 2048 pixels");
    }
    if info.frames > MAX_IMAGE_FRAMES {
        return Err("image has more than 300 frames");
    }
    if u64::from(info.width) * u64::from(info.height) * u64::from(info.frames) > MAX_IMAGE_PIXELS {
        return Err("animation has too many frames for its size");
    }
    Ok(hash(bytes))
}

/// Reads an image's headers, without decoding any pixels: its format, the largest dimensions
/// anything in it declares, and how many frames it has. Refuses a file that isn't one of the four
/// formats, or whose headers are cut short or make no sense.
///
/// Where a file says two things (a frame larger than its picture, more frames than it announces),
/// this reports the larger, so a decoder can't be told more than was checked here.
pub fn inspect(bytes: &[u8]) -> Result<ImageInfo, &'static str> {
    let format = sniff(bytes).ok_or(NOT_AN_IMAGE)?;
    let (width, height, frames) = match format {
        ImageFormat::Png => png(bytes),
        ImageFormat::Jpeg => jpeg(bytes),
        ImageFormat::Webp => webp(bytes),
        ImageFormat::Gif => gif(bytes),
    }
    .ok_or(DAMAGED)?;
    if width == 0 || height == 0 || frames == 0 {
        return Err(DAMAGED);
    }
    Ok(ImageInfo { format, width, height, frames })
}

// Headers are untrusted, so every read is bounds-checked and a short file gives `None`.

fn bytes_at<const N: usize>(bytes: &[u8], at: usize) -> Option<[u8; N]> {
    bytes.get(at..at.checked_add(N)?)?.try_into().ok()
}

fn be16(bytes: &[u8], at: usize) -> Option<u32> {
    bytes_at(bytes, at).map(|b| u32::from(u16::from_be_bytes(b)))
}

fn be32(bytes: &[u8], at: usize) -> Option<u32> {
    bytes_at(bytes, at).map(u32::from_be_bytes)
}

fn le16(bytes: &[u8], at: usize) -> Option<u32> {
    bytes_at(bytes, at).map(|b| u32::from(u16::from_le_bytes(b)))
}

fn le24(bytes: &[u8], at: usize) -> Option<u32> {
    bytes_at(bytes, at).map(|[a, b, c]| u32::from_le_bytes([a, b, c, 0]))
}

fn le32(bytes: &[u8], at: usize) -> Option<u32> {
    bytes_at(bytes, at).map(u32::from_le_bytes)
}

/// `(width, height, frames)` of a PNG: `IHDR`, and for an animated one (APNG) the frame count in
/// `acTL` or the number of `fcTL` frame headers, whichever is more.
fn png(bytes: &[u8]) -> Option<(u32, u32, u32)> {
    // The signature, then IHDR first: 13 bytes that start with the width and height.
    if be32(bytes, 8)? != 13 || bytes_at(bytes, 12)? != *b"IHDR" {
        return None;
    }
    let (mut width, mut height) = (be32(bytes, 16)?, be32(bytes, 20)?);
    let (mut announced, mut frame_headers) = (1u32, 0u32);
    // Each chunk is a length, a type, that many bytes and a checksum.
    let mut at = 33;
    while let Some([l0, l1, l2, l3, kind @ ..]) = bytes_at::<8>(bytes, at) {
        let len = u32::from_be_bytes([l0, l1, l2, l3]);
        let body = at + 8;
        match &kind {
            // A second header would be an error to a decoder; count it in case one obeys it.
            b"IHDR" => {
                width = width.max(be32(bytes, body)?);
                height = height.max(be32(bytes, body + 4)?);
            }
            b"acTL" => announced = announced.max(be32(bytes, body)?),
            b"fcTL" => {
                frame_headers = frame_headers.saturating_add(1);
                // Sequence number, width, height, then where the frame sits in the picture.
                width = width.max(be32(bytes, body + 4)?.saturating_add(be32(bytes, body + 12)?));
                height = height.max(be32(bytes, body + 8)?.saturating_add(be32(bytes, body + 16)?));
            }
            b"IEND" => break,
            _ => {}
        }
        at = body.checked_add(usize::try_from(len).ok()?)?.checked_add(4)?;
    }
    Some((width, height, announced.max(frame_headers)))
}

/// `(width, height, 1)` of a JPEG, from its frame header (SOF). A file with more than one gives
/// the largest.
fn jpeg(bytes: &[u8]) -> Option<(u32, u32, u32)> {
    let mut size: Option<(u32, u32)> = None;
    let mut at = 2;
    // Segments: 0xFF (repeated as padding), a marker, and for most a length and that many bytes.
    while let Some(&lead) = bytes.get(at) {
        if lead != 0xFF {
            return None;
        }
        while bytes.get(at) == Some(&0xFF) {
            at += 1;
        }
        let Some(&marker) = bytes.get(at) else { break };
        at += 1;
        match marker {
            // End of image.
            0xD9 => break,
            // Markers that stand alone: TEM, the restarts and a second start of image.
            0x01 | 0xD0..=0xD8 => continue,
            0x00 => return None,
            _ => {}
        }
        let len = usize::try_from(be16(bytes, at)?).ok()?;
        if len < 2 {
            return None;
        }
        // Start of frame, in any of its codings: C0 to CF, except the three that are tables.
        if matches!(marker, 0xC0..=0xCF) && !matches!(marker, 0xC4 | 0xC8 | 0xCC) {
            // Length, sample precision, then height and width.
            let (h, w) = (be16(bytes, at + 3)?, be16(bytes, at + 5)?);
            let (bw, bh) = size.unwrap_or((0, 0));
            size = Some((bw.max(w), bh.max(h)));
        }
        at += len;
        if marker == 0xDA {
            // Start of scan: compressed data follows, up to the next marker. Inside it 0xFF is
            // always followed by 0x00 or a restart marker.
            while let Some(pair) = bytes_at::<2>(bytes, at) {
                if pair[0] == 0xFF && !matches!(pair[1], 0x00 | 0xD0..=0xD7 | 0xFF) {
                    break;
                }
                at += 1;
            }
            // Ran out without one: the lone last byte isn't a segment.
            if bytes_at::<2>(bytes, at).is_none() {
                break;
            }
        }
    }
    size.map(|(w, h)| (w, h, 1))
}

/// Bytes in a GIF colour table, from the flags that announce it.
fn gif_colors(flags: u8) -> usize {
    if flags & 0x80 != 0 { 3 << ((flags & 0x07) + 1) } else { 0 }
}

/// Where a run of GIF data sub-blocks (a length byte and that many bytes, ending with a zero
/// length) stops. Past the end of the file if it's cut short.
fn gif_skip_blocks(bytes: &[u8], mut at: usize) -> usize {
    while let Some(&len) = bytes.get(at) {
        at += 1 + usize::from(len);
        if len == 0 {
            break;
        }
    }
    at
}

/// `(width, height, frames)` of a GIF: the logical screen, grown to hold any frame that reaches
/// outside it, and one frame per image block.
fn gif(bytes: &[u8]) -> Option<(u32, u32, u32)> {
    let (mut width, mut height) = (le16(bytes, 6)?, le16(bytes, 8)?);
    let mut frames = 0u32;
    // Signature, screen size, flags, background and aspect, then maybe a colour table.
    let mut at = 13 + gif_colors(*bytes.get(10)?);
    loop {
        match bytes.get(at) {
            // An image: its position and size, flags, maybe a colour table, then its data.
            Some(0x2C) => {
                let (x, y) = (le16(bytes, at + 1)?, le16(bytes, at + 3)?);
                let (w, h) = (le16(bytes, at + 5)?, le16(bytes, at + 7)?);
                let flags = *bytes.get(at + 9)?;
                if w == 0 || h == 0 {
                    return None;
                }
                width = width.max(x + w);
                height = height.max(y + h);
                frames = frames.saturating_add(1);
                // One byte of code size comes before the data.
                at = gif_skip_blocks(bytes, at + 10 + gif_colors(flags) + 1);
            }
            // An extension: a label, then data.
            Some(0x21) => at = gif_skip_blocks(bytes, at + 2),
            // Padding some encoders leave between blocks.
            Some(0x00) => at += 1,
            // The trailer, the end of the file, or nothing a decoder would read on from.
            _ => break,
        }
    }
    Some((width, height, frames))
}

/// One RIFF chunk at `at`: its type, its bytes (as many as the file has) and where the next
/// one starts.
fn riff_chunk(bytes: &[u8], at: usize) -> Option<([u8; 4], &[u8], usize)> {
    let kind = bytes_at::<4>(bytes, at)?;
    let len = usize::try_from(le32(bytes, at + 4)?).ok()?;
    let start = at + 8;
    let end = start.saturating_add(len).min(bytes.len());
    // Chunks are padded to an even length.
    let next = start.saturating_add(len).saturating_add(len & 1).min(bytes.len());
    Some((kind, &bytes[start..end], next))
}

/// `(width, height)` in the header of a WebP bitstream, lossy (`VP8 `) or lossless (`VP8L`).
fn webp_bitstream(kind: &[u8; 4], body: &[u8]) -> Option<(u32, u32)> {
    if kind == b"VP8L" {
        // A signature byte, then 14 bits each of width and height, less one.
        if *body.first()? != 0x2F {
            return None;
        }
        let bits = le32(body, 1)?;
        Some(((bits & 0x3FFF) + 1, ((bits >> 14) & 0x3FFF) + 1))
    } else {
        // A key frame: three bytes of frame tag, a start code, then 14 bits each (the top two
        // are a scaling hint).
        if body.first()? & 1 != 0 || bytes_at(body, 3)? != [0x9D, 0x01, 0x2A] {
            return None;
        }
        Some((le16(body, 6)? & 0x3FFF, le16(body, 8)? & 0x3FFF))
    }
}

/// `(width, height, frames)` of a WebP: the canvas in `VP8X` if there is one, every bitstream,
/// and one frame per `ANMF` in an animation.
fn webp(bytes: &[u8]) -> Option<(u32, u32, u32)> {
    let (mut width, mut height) = (0u32, 0u32);
    let (mut stills, mut frames) = (0u32, 0u32);
    let mut at = 12;
    while let Some((kind, body, next)) = riff_chunk(bytes, at) {
        match &kind {
            b"VP8X" => {
                // Flags and three reserved bytes, then 24 bits each of width and height, less one.
                width = width.max(le24(body, 4)? + 1);
                height = height.max(le24(body, 7)? + 1);
            }
            b"VP8 " | b"VP8L" => {
                let (w, h) = webp_bitstream(&kind, body)?;
                (width, height) = (width.max(w), height.max(h));
                stills = stills.saturating_add(1);
            }
            b"ANMF" => {
                // Position (in units of two pixels), then size less one, 24 bits each; then
                // duration and flags, and the frame's own chunks.
                let (x, y) = (le24(body, 0)? * 2, le24(body, 3)? * 2);
                width = width.max(x + le24(body, 6)? + 1);
                height = height.max(y + le24(body, 9)? + 1);
                frames = frames.saturating_add(1);
                let mut inner = 16;
                while let Some((kind, body, next)) = riff_chunk(body, inner) {
                    if matches!(&kind, b"VP8 " | b"VP8L") {
                        let (w, h) = webp_bitstream(&kind, body)?;
                        (width, height) = (width.max(x + w), height.max(y + h));
                    }
                    inner = next;
                }
            }
            _ => {}
        }
        at = next;
    }
    Some((width, height, stills.saturating_add(frames)))
}

/// Lowercase hex, for file names and logs.
pub fn to_hex(hash: &ImageHash) -> String {
    hash.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn from_hex(s: &str) -> Option<ImageHash> {
    let s = s.trim();
    if s.len() != 64 || !s.is_ascii() {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Hand-built files: real headers, and no more pixel data than a header check needs.

    fn chunk(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        // A checksum nobody here reads.
        [&(body.len() as u32).to_be_bytes()[..], kind, body, &[0; 4]].concat()
    }

    fn ihdr(w: u32, h: u32) -> Vec<u8> {
        chunk(b"IHDR", &[&w.to_be_bytes()[..], &h.to_be_bytes(), &[8, 6, 0, 0, 0]].concat())
    }

    fn png(w: u32, h: u32) -> Vec<u8> {
        [&b"\x89PNG\r\n\x1a\n"[..], &ihdr(w, h), &chunk(b"IDAT", &[0; 8]), &chunk(b"IEND", &[])].concat()
    }

    /// An APNG that announces `announced` frames and has a frame header for each of `frames`
    /// (`[width, height, x, y]`).
    fn apng(w: u32, h: u32, announced: u32, frames: &[[u32; 4]]) -> Vec<u8> {
        let mut out = [&b"\x89PNG\r\n\x1a\n"[..], &ihdr(w, h)].concat();
        out.extend(chunk(b"acTL", &[announced.to_be_bytes(), [0; 4]].concat()));
        for (i, [fw, fh, x, y]) in frames.iter().enumerate() {
            let fields = [i as u32, *fw, *fh, *x, *y].map(u32::to_be_bytes).concat();
            out.extend(chunk(b"fcTL", &[&fields[..], &[0; 6]].concat()));
            out.extend(chunk(if i == 0 { b"IDAT" } else { b"fdAT" }, &[0; 8]));
        }
        out.extend(chunk(b"IEND", &[]));
        out
    }

    fn segment(marker: u8, body: &[u8]) -> Vec<u8> {
        [&[0xFF, marker][..], &(body.len() as u16 + 2).to_be_bytes(), body].concat()
    }

    /// A start-of-frame segment for a three-component picture.
    fn sof(marker: u8, w: u16, h: u16) -> Vec<u8> {
        let body = [&[8][..], &h.to_be_bytes(), &w.to_be_bytes(), &[3, 1, 0x22, 0, 2, 0x11, 1, 3, 0x11, 1]].concat();
        segment(marker, &body)
    }

    /// A JPEG: `before` its frame header go any extra segments, `after` its scan any more.
    fn jpeg_with(before: &[u8], frame: &[u8], after: &[u8]) -> Vec<u8> {
        let app0 = segment(0xE0, b"JFIF\0\x01\x01\0\0\x01\0\x01\0\0");
        let scan = segment(0xDA, &[3, 1, 0, 2, 0x11, 3, 0x11, 0, 63, 0]);
        // Scan data with a stuffed 0xFF and a restart marker in it, as real files have.
        let data = [0x12, 0xFF, 0x00, 0x34, 0xFF, 0xD0, 0x56];
        [&[0xFF, 0xD8][..], &app0, before, frame, &scan, &data, after, &[0xFF, 0xD9]].concat()
    }

    fn jpeg(w: u16, h: u16) -> Vec<u8> {
        jpeg_with(&[], &sof(0xC0, w, h), &[])
    }

    /// One GIF image block of `w` by `h` at `x`, `y`, with a single pixel of data.
    fn gif_frame(x: u16, y: u16, w: u16, h: u16) -> Vec<u8> {
        let place = [x, y, w, h].map(u16::to_le_bytes).concat();
        [&[0x21, 0xF9, 4, 0, 10, 0, 0, 0, 0x2C][..], &place, &[0, 2, 2, 0x44, 1, 0]].concat()
    }

    fn gif_with(w: u16, h: u16, frames: &[Vec<u8>]) -> Vec<u8> {
        let mut out =
            [&b"GIF89a"[..], &w.to_le_bytes(), &h.to_le_bytes(), &[0x80, 0, 0, 0, 0, 0, 255, 255, 255]].concat();
        out.extend(b"\x21\xff\x0bNETSCAPE2.0\x03\x01\x00\x00\x00");
        out.extend(frames.concat());
        out.push(0x3B);
        out
    }

    /// A GIF of `frames` whole-picture frames.
    fn gif(w: u16, h: u16, frames: usize) -> Vec<u8> {
        gif_with(w, h, &vec![gif_frame(0, 0, w, h); frames])
    }

    fn riff(chunks: &[Vec<u8>]) -> Vec<u8> {
        let body = chunks.concat();
        [&b"RIFF"[..], &(body.len() as u32 + 4).to_le_bytes(), b"WEBP", &body].concat()
    }

    fn riff_chunk(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let pad = [0u8; 1];
        [&kind[..], &(body.len() as u32).to_le_bytes(), body, &pad[..body.len() % 2]].concat()
    }

    fn u24(n: u32) -> [u8; 3] {
        let [a, b, c, _] = n.to_le_bytes();
        [a, b, c]
    }

    fn vp8(w: u16, h: u16) -> Vec<u8> {
        riff_chunk(
            b"VP8 ",
            &[&[0x10, 0, 0, 0x9D, 0x01, 0x2A][..], &w.to_le_bytes(), &h.to_le_bytes(), &[0; 4]].concat(),
        )
    }

    fn vp8l(w: u32, h: u32) -> Vec<u8> {
        riff_chunk(b"VP8L", &[&[0x2F][..], &((w - 1) | ((h - 1) << 14)).to_le_bytes(), &[0; 3]].concat())
    }

    fn vp8x(w: u32, h: u32) -> Vec<u8> {
        riff_chunk(b"VP8X", &[&[0x02, 0, 0, 0][..], &u24(w - 1), &u24(h - 1)].concat())
    }

    /// An animation frame of `w` by `h` at `x`, `y`, holding `picture`.
    fn anmf(x: u32, y: u32, w: u32, h: u32, picture: &[u8]) -> Vec<u8> {
        let head = [u24(x / 2), u24(y / 2), u24(w - 1), u24(h - 1), [40, 0, 0]].concat();
        riff_chunk(b"ANMF", &[&head[..], &[0], picture].concat())
    }

    fn info(bytes: &[u8]) -> (ImageFormat, u32, u32, u32) {
        let i = inspect(bytes).unwrap();
        (i.format, i.width, i.height, i.frames)
    }

    #[test]
    fn sniffs_and_validates() {
        assert_eq!(sniff(b"\x89PNG\r\n\x1a\nrest"), Some(ImageFormat::Png));
        assert_eq!(sniff(b"RIFF\0\0\0\0WEBPVP8 "), Some(ImageFormat::Webp));
        assert_eq!(sniff(b"<svg"), None);
        assert_eq!(validate(b"<svg"), Err(NOT_AN_IMAGE));
        assert!(validate(&vec![0xFF; MAX_IMAGE_BYTES + 1]).is_err());
        let h = validate(&gif(1, 1, 1)).unwrap();
        assert_eq!(from_hex(&to_hex(&h)), Some(h));
    }

    #[test]
    fn reads_each_formats_header() {
        assert_eq!(info(&png(640, 360)), (ImageFormat::Png, 640, 360, 1));
        assert_eq!(info(&apng(64, 48, 3, &[[64, 48, 0, 0]; 3])), (ImageFormat::Png, 64, 48, 3));
        assert_eq!(info(&jpeg(1600, 900)), (ImageFormat::Jpeg, 1600, 900, 1));
        // Progressive, with a table before the frame header.
        let table = segment(0xC4, &[0; 20]);
        assert_eq!(info(&jpeg_with(&table, &sof(0xC2, 300, 200), &[])), (ImageFormat::Jpeg, 300, 200, 1));
        assert_eq!(info(&gif(120, 80, 1)), (ImageFormat::Gif, 120, 80, 1));
        assert_eq!(info(&gif(32, 32, 12)), (ImageFormat::Gif, 32, 32, 12));
        assert_eq!(info(&riff(&[vp8(400, 300)])), (ImageFormat::Webp, 400, 300, 1));
        assert_eq!(info(&riff(&[vp8l(128, 96)])), (ImageFormat::Webp, 128, 96, 1));
        assert_eq!(info(&riff(&[vp8x(512, 256), vp8l(512, 256)])), (ImageFormat::Webp, 512, 256, 1));
        let frames = [anmf(0, 0, 90, 60, &vp8(90, 60)), anmf(0, 0, 90, 60, &vp8l(90, 60))];
        assert_eq!(info(&riff(&[vec![vp8x(90, 60)], frames.to_vec()].concat())), (ImageFormat::Webp, 90, 60, 2));
    }

    #[test]
    fn refuses_what_is_too_big_to_show() {
        let side = MAX_IMAGE_SIDE as u16;
        // Right at the limit is fine, in every format.
        assert!(validate(&png(MAX_IMAGE_SIDE, MAX_IMAGE_SIDE)).is_ok());
        assert!(validate(&jpeg(side, side)).is_ok());
        assert!(validate(&gif(side, side, 1)).is_ok());
        assert!(validate(&riff(&[vp8l(MAX_IMAGE_SIDE, MAX_IMAGE_SIDE)])).is_ok());
        // One pixel over isn't, along either side.
        let too_big = Err("image is larger than 2048 by 2048 pixels");
        assert_eq!(validate(&png(MAX_IMAGE_SIDE + 1, 1)), too_big);
        assert_eq!(validate(&png(1, MAX_IMAGE_SIDE + 1)), too_big);
        assert_eq!(validate(&jpeg(side + 1, 8)), too_big);
        assert_eq!(validate(&jpeg(8, side + 1)), too_big);
        assert_eq!(validate(&gif(side + 1, 1, 1)), too_big);
        assert_eq!(validate(&riff(&[vp8(side + 1, 4)])), too_big);
        assert_eq!(validate(&riff(&[vp8l(4, MAX_IMAGE_SIDE + 1)])), too_big);
        assert_eq!(validate(&riff(&[vp8x(MAX_IMAGE_SIDE + 1, 4), vp8l(4, 4)])), too_big);
        // The files the limits are for: a few kilobytes that decode to hundreds of megabytes.
        assert_eq!(validate(&png(8192, 8192)), too_big);
        assert_eq!(validate(&png(u32::MAX, u32::MAX)), too_big);
        assert_eq!(validate(&jpeg(u16::MAX, u16::MAX)), too_big);
        assert_eq!(validate(&gif(u16::MAX, u16::MAX, 1)), too_big);
        assert_eq!(validate(&riff(&[vp8x(1 << 24, 1 << 24), vp8l(1, 1)])), too_big);
    }

    #[test]
    fn refuses_too_many_frames() {
        let frames = MAX_IMAGE_FRAMES as usize;
        assert!(validate(&gif(32, 32, frames)).is_ok());
        assert_eq!(validate(&gif(32, 32, frames + 1)), Err("image has more than 300 frames"));
        assert_eq!(validate(&gif(32, 32, 16_000)), Err("image has more than 300 frames"));
        let many = vec![anmf(0, 0, 16, 16, &vp8l(16, 16)); frames + 1];
        assert_eq!(validate(&riff(&[vec![vp8x(16, 16)], many].concat())), Err("image has more than 300 frames"));
        assert_eq!(validate(&apng(16, 16, 301, &[[16, 16, 0, 0]])), Err("image has more than 300 frames"));
        // Fewer frames, but big ones: what counts is how many pixels they hold together.
        let too_long = Err("animation has too many frames for its size");
        assert!(validate(&gif(1024, 1024, 16)).is_ok());
        assert_eq!(validate(&gif(1024, 1024, 17)), too_long);
        assert_eq!(validate(&gif(2048, 2048, 5)), too_long);
        assert_eq!(validate(&apng(512, 512, 65, &[[512, 512, 0, 0]])), too_long);
        // The messages name the limits, so they can't drift from them.
        assert_eq!(MAX_IMAGE_SIDE, 2048);
        assert_eq!(MAX_IMAGE_FRAMES, 300);
        assert_eq!(MAX_IMAGE_BYTES, 512 * 1024);
    }

    #[test]
    fn lying_headers_are_held_to_the_larger_claim() {
        // PNG: a frame larger than the picture, one hanging over its edge, more frame headers
        // than announced, more announced than there are, and a second header.
        assert_eq!(info(&apng(16, 16, 1, &[[4096, 16, 0, 0]])), (ImageFormat::Png, 4096, 16, 1));
        assert_eq!(info(&apng(16, 16, 1, &[[16, 16, 0, 5000]])), (ImageFormat::Png, 16, 5016, 1));
        assert_eq!(info(&apng(16, 16, 1, &[[16, 16, 0, 0]; 400])).3, 400);
        assert_eq!(info(&apng(16, 16, 9000, &[[16, 16, 0, 0]])).3, 9000);
        assert_eq!(info(&apng(16, 16, u32::MAX, &[[u32::MAX, u32::MAX, u32::MAX, u32::MAX]])).1, u32::MAX);
        let mut twice = png(16, 16);
        twice.splice(33..33, ihdr(8192, 8192));
        assert_eq!(info(&twice), (ImageFormat::Png, 8192, 8192, 1));

        // JPEG: a second frame header, before or after the scan data.
        let big = sof(0xC0, 9000, 7000);
        assert_eq!(info(&jpeg_with(&big, &sof(0xC0, 16, 16), &[])), (ImageFormat::Jpeg, 9000, 7000, 1));
        assert_eq!(info(&jpeg_with(&[], &sof(0xC0, 16, 16), &big)), (ImageFormat::Jpeg, 9000, 7000, 1));
        assert_eq!(
            info(&jpeg_with(&[], &sof(0xC2, 16, 9000), &sof(0xC1, 7000, 16))),
            (ImageFormat::Jpeg, 7000, 9000, 1)
        );

        // GIF: a small screen with a frame larger than it, or placed outside it; and a first
        // frame that hides a thousand more.
        assert_eq!(info(&gif_with(8, 8, &[gif_frame(0, 0, 5000, 4000)])), (ImageFormat::Gif, 5000, 4000, 1));
        assert_eq!(info(&gif_with(8, 8, &[gif_frame(3000, 100, 8, 8)])), (ImageFormat::Gif, 3008, 108, 1));
        assert_eq!(info(&gif_with(8, 8, &vec![gif_frame(0, 0, 1, 1); 1001])).3, 1001);
        // Stray zero bytes between blocks don't hide what follows them.
        let padded = [gif_frame(0, 0, 8, 8), vec![0, 0, 0], gif_frame(0, 0, 4000, 8)];
        assert_eq!(info(&gif_with(8, 8, &padded)), (ImageFormat::Gif, 4000, 8, 2));

        // WebP: a small canvas over a large bitstream, a frame larger than the canvas or placed
        // outside it, a bitstream larger than its frame, and a RIFF length that stops short.
        assert_eq!(info(&riff(&[vp8x(8, 8), vp8l(6000, 5000)])), (ImageFormat::Webp, 6000, 5000, 1));
        assert_eq!(info(&riff(&[vp8x(8, 8), anmf(0, 0, 3000, 8, &vp8(8, 8))])), (ImageFormat::Webp, 3000, 8, 1));
        assert_eq!(info(&riff(&[vp8x(8, 8), anmf(4000, 0, 8, 8, &vp8(8, 8))])), (ImageFormat::Webp, 4008, 8, 1));
        assert_eq!(info(&riff(&[vp8x(8, 8), anmf(0, 0, 8, 8, &vp8l(16000, 8))])), (ImageFormat::Webp, 16000, 8, 1));
        let mut short = riff(&[vp8x(8, 8), vp8l(8, 8), anmf(0, 0, 9000, 8, &vp8l(8, 8))]);
        short[4..8].copy_from_slice(&30u32.to_le_bytes());
        assert_eq!(info(&short), (ImageFormat::Webp, 9000, 8, 2));

        // Every one of them is refused.
        for bytes in [apng(16, 16, 1, &[[4096, 16, 0, 0]]), twice, gif_with(8, 8, &padded), short] {
            assert!(validate(&bytes).is_err());
        }
    }

    #[test]
    fn truncated_headers_are_refused() {
        // Cut anywhere before the size is known, a file is damaged, never a panic.
        let whole = [
            (png(64, 64), 24),
            (jpeg(64, 64), 29),
            (gif(64, 64, 1), 32 + 19),
            (riff(&[vp8(64, 64)]), 30),
            (riff(&[vp8l(64, 64)]), 25),
            (riff(&[vp8x(64, 64), vp8l(64, 64)]), 30),
        ];
        for (bytes, needed) in whole {
            assert!(inspect(&bytes).is_ok());
            for len in 0..needed {
                let cut = &bytes[..len];
                let expected = if sniff(cut).is_some() { DAMAGED } else { NOT_AN_IMAGE };
                assert_eq!(inspect(cut), Err(expected), "{len} of {} bytes", bytes.len());
                assert_eq!(validate(cut), Err(expected));
            }
            // Cut later, it's still read without trouble, whatever it turns out to be.
            for len in needed..bytes.len() {
                let _ = inspect(&bytes[..len]);
            }
        }
        // Just the magic bytes of each.
        for magic in [&b"\x89PNG\r\n\x1a\n"[..], &[0xFF, 0xD8, 0xFF], b"RIFF\0\0\0\0WEBP", b"GIF89a"] {
            assert_eq!(inspect(magic), Err(DAMAGED));
        }
        // A frame header cut short, in an animation whose first frames were fine.
        let mut cut = apng(16, 16, 2, &[[16, 16, 0, 0]; 2]);
        let second = cut.windows(4).rposition(|w| w == b"fcTL").unwrap();
        cut.truncate(second + 10);
        assert_eq!(inspect(&cut), Err(DAMAGED));
        let mut cut = gif(16, 16, 2);
        cut.truncate(cut.len() - 12);
        assert_eq!(inspect(&cut), Err(DAMAGED));
        // Pixel data cut short is the decoder's to deal with: the header was whole.
        let mut cut = gif(16, 16, 2);
        cut.truncate(cut.len() - 3);
        assert_eq!(info(&cut), (ImageFormat::Gif, 16, 16, 2));
    }

    #[test]
    fn headers_that_make_no_sense_are_refused() {
        // No size, no picture, or the wrong thing where the header should be.
        assert_eq!(inspect(&png(0, 16)), Err(DAMAGED));
        assert_eq!(inspect(&jpeg(16, 0)), Err(DAMAGED));
        assert_eq!(inspect(&gif(0, 0, 0)), Err(DAMAGED));
        assert_eq!(inspect(&gif(16, 16, 0)), Err(DAMAGED));
        assert_eq!(inspect(&gif_with(16, 16, &[gif_frame(0, 0, 0, 4)])), Err(DAMAGED));
        assert_eq!(inspect(&riff(&[vp8x(16, 16)])), Err(DAMAGED));
        assert_eq!(inspect(&riff(&[riff_chunk(b"EXIF", &[0; 8])])), Err(DAMAGED));
        let mut not_ihdr = png(16, 16);
        not_ihdr[12..16].copy_from_slice(b"IDAT");
        assert_eq!(inspect(&not_ihdr), Err(DAMAGED));
        let mut not_key_frame = riff(&[vp8(16, 16)]);
        not_key_frame[20] |= 1;
        assert_eq!(inspect(&not_key_frame), Err(DAMAGED));
        let mut no_signature = riff(&[vp8l(16, 16)]);
        no_signature[20] = 0;
        assert_eq!(inspect(&no_signature), Err(DAMAGED));
        // A JPEG with no frame header, and one whose segments don't line up.
        let no_frame = jpeg_with(&[], &[], &[]);
        assert_eq!(inspect(&no_frame), Err(DAMAGED));
        let mut garbage = jpeg(16, 16);
        // Where the frame header's marker should start, after the 18 bytes of APP0.
        assert_eq!(garbage[20..22], [0xFF, 0xC0]);
        garbage[20] = 0x00;
        assert_eq!(inspect(&garbage), Err(DAMAGED));
        // Random bytes after real magic never panic.
        for seed in 0..2000u32 {
            let mut state = seed.wrapping_mul(2_654_435_761).wrapping_add(1);
            let mut noise = || {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state as u8
            };
            let tail: Vec<u8> = (0..96).map(|_| noise()).collect();
            for magic in [&b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR"[..], &[0xFF, 0xD8, 0xFF], b"RIFF\0\0\0\0WEBP", b"GIF89a"] {
                let _ = validate(&[magic, &tail].concat());
            }
        }
    }
}
