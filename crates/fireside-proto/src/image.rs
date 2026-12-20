//! Images (avatars and server icons) are content-addressed: the protocol only ever carries a
//! SHA-256 hash, and peers fetch bytes they don't have yet. Each image crosses the wire once
//! per client, however many messages mention it.

use sha2::{Digest, Sha256};

/// SHA-256 of the image bytes.
pub type ImageHash = [u8; 32];

/// Largest avatar or icon either side accepts.
pub const MAX_IMAGE_BYTES: usize = 512 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageFormat {
    Png,
    Jpeg,
    Webp,
    Gif,
}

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

/// Checks size and format. Returns the hash of an acceptable image.
pub fn validate(bytes: &[u8]) -> Result<ImageHash, &'static str> {
    if bytes.len() > MAX_IMAGE_BYTES {
        return Err("image is larger than 512 KB");
    }
    sniff(bytes).ok_or("image must be PNG, JPEG, WebP or GIF")?;
    Ok(hash(bytes))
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

    #[test]
    fn sniffs_and_validates() {
        assert_eq!(sniff(b"\x89PNG\r\n\x1a\nrest"), Some(ImageFormat::Png));
        assert_eq!(sniff(b"RIFF\0\0\0\0WEBPVP8 "), Some(ImageFormat::Webp));
        assert_eq!(sniff(b"<svg"), None);
        assert!(validate(&vec![0xFF; MAX_IMAGE_BYTES + 1]).is_err());
        let h = validate(b"GIF89a....").unwrap();
        assert_eq!(from_hex(&to_hex(&h)), Some(h));
    }
}
