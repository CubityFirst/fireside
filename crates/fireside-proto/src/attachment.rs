//! Files attached to messages, in channels and in direct messages.
//!
//! **Uploading.** The sender picks a random [`AttachmentId`] and says what's coming
//! ([`crate::ClientMsg::StartUpload`]). The server answers every step with
//! [`crate::ServerMsg::UploadProgress`], or gives up with [`crate::ServerMsg::UploadRefused`].
//! The file goes in [`CHUNK`]-sized [`crate::ClientMsg::UploadChunk`]s, at most [`WINDOW`] of
//! them beyond what the server has confirmed, so a big file never holds up chat on the same
//! stream by more than that. With a peer that has [`crate::bulk`] streams they go there, and up
//! to [`crate::bulk::WINDOW`] may be on their way. Once everything is there, a message names the ids
//! ([`crate::ClientMsg::SendText`] or [`crate::ClientMsg::SendDm`]). A finished file no message
//! claims is deleted after a while.
//!
//! **Downloading** is pulled chunk by chunk ([`crate::ClientMsg::FetchAttachment`]), and the
//! server checks each time that you may still see the file.
//!
//! **Direct messages.** The server gets ciphertext and its size, nothing else: the name, type,
//! real size and key travel inside the encrypted message (see [`crate::dm::DmAttachment`]).
//!
//! **Previews.** A photo can be megabytes, and chat shows it small. So whoever sends one makes a
//! small copy of it, which chat loads instead; the file itself is only fetched to open or save it.
//! The sender makes it because the server can't look into a direct message. For a channel it's
//! uploaded after its file, naming that in [`crate::ClientMsg::StartUpload`], and belongs to it from
//! then on: whoever may fetch the file may fetch its preview ([`Attachment::preview`]), and it's
//! deleted with it. For a direct message it's one more encrypted file, which only the message says
//! is a preview ([`crate::dm::DmAttachment::preview`]). It comes from someone else's app like the
//! file does, so check it ([`Preview::acceptable`], [`is_preview`]) and fall back on the file.
//!
//! Names and types come from other people. Run them through [`clean_name`] and
//! [`clean_media_type`] on the way in, whoever sent them.

use serde::{Deserialize, Serialize};

use crate::ChannelId;

/// Protocol version that added attachments. Older servers don't know any of these messages.
pub const SINCE: u32 = 30;
/// Protocol version that added previews of pictures.
pub const PREVIEWS_SINCE: u32 = 59;
/// Largest preview of a picture, in bytes.
pub const MAX_PREVIEW_BYTES: u64 = 1024 * 1024;
/// Most pixels along either side of a preview. Chat shows pictures at most 400 by 300 points, so
/// this is more than enough for sharp screens.
pub const MAX_PREVIEW_SIDE: u32 = 1024;
/// Bytes of a file in one frame. Every chunk but the last is exactly this long.
pub const CHUNK: usize = 64 * 1024;
/// Chunks of a file a client may have on their way at once, up or down, on the control stream.
pub const WINDOW: usize = 4;
/// Most files on one message.
pub const MAX_PER_MESSAGE: usize = 10;
/// Longest file name, in bytes.
pub const MAX_NAME: usize = 128;
/// Longest media type, in bytes.
pub const MAX_MEDIA_TYPE: usize = 64;
/// The largest file any server can be set to take. Clients hold a file in memory while it's
/// sent or fetched, so this also bounds what a server can make them take in.
pub const MAX_FILE_BYTES: u64 = 100 * 1024 * 1024;
/// What an encrypted file can be larger than the file itself by, at most this part of it (a
/// sixteenth) plus [`SEALED_OVERHEAD`]: its length is rounded up to hide the exact size.
const SEALED_SLACK: u64 = 16;
/// The nonce and tag of an encrypted file, and room for rounding up a tiny one.
const SEALED_OVERHEAD: u64 = 1024;
/// What an unknown type is called.
pub const UNKNOWN_TYPE: &str = "application/octet-stream";

/// Names a file on a server: random, chosen by whoever uploads it. An encrypted file for a
/// direct message has the same id on every server it's left with.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[serde(transparent)]
pub struct AttachmentId(#[serde(with = "serde_bytes")] pub [u8; 16]);

impl AttachmentId {
    pub fn to_hex(self) -> String {
        use std::fmt::Write;
        self.0.iter().fold(String::with_capacity(32), |mut out, b| {
            let _ = write!(out, "{b:02x}");
            out
        })
    }
}

impl std::fmt::Debug for AttachmentId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.to_hex())
    }
}

/// A file on a channel message.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Attachment {
    pub id: AttachmentId,
    pub name: String,
    /// What the sender says it is, e.g. `image/png`. Only a hint: look at the bytes before
    /// treating it as anything.
    pub media_type: String,
    pub size: u64,
    /// A small copy of the picture it is, if its sender made one. Since [`PREVIEWS_SINCE`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<Preview>,
}

/// A small copy of a picture on a channel message. Fetched like a file.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub struct Preview {
    pub id: AttachmentId,
    pub size: u64,
}

impl Preview {
    /// Whether to load it for a file of `size` bytes: it's within the limit, and saves something.
    pub fn acceptable(&self, size: u64) -> bool {
        preview_fits(self.size, size)
    }
}

/// Whether a preview of `preview` bytes is within the limit, and smaller than its file.
pub fn preview_fits(preview: u64, file: u64) -> bool {
    preview > 0 && preview <= MAX_PREVIEW_BYTES && preview < file
}

/// Whether `bytes` say they're a picture a preview may be: still, and within [`MAX_PREVIEW_SIDE`].
/// Only reads its headers, so hold the decoder to the same.
pub fn is_preview(bytes: &[u8]) -> bool {
    bytes.len() as u64 <= MAX_PREVIEW_BYTES
        && crate::image::inspect(bytes).is_ok_and(|i| i.frames == 1 && i.width.max(i.height) <= MAX_PREVIEW_SIDE)
}

/// What a server takes ([`crate::ServerInfo::attachments`]).
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttachmentLimits {
    /// Largest file, in bytes.
    pub max_bytes: u64,
}

/// Who a file is for, which decides who may fetch it.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub enum UploadTarget {
    /// A message in this channel: whoever can see the channel. Needs `SEND_MESSAGES` and
    /// `ATTACH_FILES` there.
    Channel(ChannelId),
    /// A direct message to this UID: them and you. The bytes are encrypted.
    Dm(String),
}

/// How long the encrypted form of a file may be when files may be `max_bytes`.
pub fn max_sealed_bytes(max_bytes: u64) -> u64 {
    max_bytes + max_bytes / SEALED_SLACK + SEALED_OVERHEAD
}

/// The length to pad a file of `size` bytes to before encrypting it, so its exact size doesn't
/// give away which file it is: rounded up to a multiple of a thirty-second of the power of two
/// at or below it, and to 256 bytes at least. Costs a thirty-second or less.
pub fn padded_size(size: u64) -> u64 {
    let step = (1u64 << size.max(1).ilog2() >> 5).max(256);
    size.max(1).div_ceil(step) * step
}

/// `name` as a plain file name that's safe to show and to save on any system: no folders, no
/// characters Windows refuses, no reserved device names, nothing invisible or that reorders text
/// (`gpj.exe` posing as `exe.jpg`), and at most [`MAX_NAME`] bytes, keeping the extension. Never
/// empty. Cleaning a clean name changes nothing.
pub fn clean_name(name: &str) -> String {
    // Only the last part of a path, whichever system it's from.
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let mut out: String = base
        .chars()
        .filter(|c| !is_invisible(*c))
        .map(|c| if c.is_control() || r#"<>:"|?*"#.contains(c) { '_' } else { c })
        .collect();
    trim_name(&mut out);
    shorten(&mut out);
    if out.is_empty() {
        return "file".to_owned();
    }
    let stem = out.split('.').next().unwrap_or(&out).trim_end().to_ascii_uppercase();
    let numbered = |prefix| stem.strip_prefix(prefix).is_some_and(|n: &str| n.len() == 1 && n != "0" && is_digit(n));
    if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL") || numbered("COM") || numbered("LPT") {
        out.insert(0, '_');
        shorten(&mut out);
    }
    out
}

/// Cuts a trimmed `name` to [`MAX_NAME`] bytes, keeping its extension.
fn shorten(name: &mut String) {
    if name.len() <= MAX_NAME {
        return;
    }
    // One longer than 16 bytes is part of the name.
    let ext = name.rfind('.').map(|i| name[i..].to_owned()).filter(|e| e.len() <= 16).unwrap_or_default();
    name.truncate(name.floor_char_boundary(MAX_NAME - ext.len()));
    trim_name(name);
    name.push_str(&ext);
}

fn is_digit(s: &str) -> bool {
    s.bytes().all(|b| b.is_ascii_digit())
}

/// Windows drops trailing dots and spaces, and neither end's are ever meant.
fn trim_name(name: &mut String) {
    name.truncate(name.trim_end_matches(|c: char| c == '.' || c.is_whitespace()).len());
    let start = name.len() - name.trim_start().len();
    name.drain(..start);
}

/// Characters that show nothing or change the direction of the text around them.
fn is_invisible(c: char) -> bool {
    matches!(c, '\u{ad}' | '\u{61c}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}')
}

/// `media_type` as `type/subtype` in lower case, without parameters, or [`UNKNOWN_TYPE`] if it
/// isn't one.
pub fn clean_media_type(media_type: &str) -> String {
    let essence = media_type.split(';').next().unwrap_or_default().trim().to_ascii_lowercase();
    let token = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"!#$&-^_.+".contains(&b));
    match essence.split_once('/') {
        Some((kind, sub)) if essence.len() <= MAX_MEDIA_TYPE && token(kind) && token(sub) => essence,
        _ => UNKNOWN_TYPE.to_owned(),
    }
}

/// Whether the app can show a file of this type in the chat.
pub fn is_picture(media_type: &str) -> bool {
    matches!(media_type, "image/png" | "image/jpeg" | "image/webp" | "image/gif")
}

/// `bytes` for people: `820 B`, `1.4 MB`.
pub fn size_label(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut size = bytes as f64 / 1024.0;
    let mut unit = 0;
    // 1023.95 would read as 1024.0.
    while size >= 1023.95 && unit + 1 < UNITS.len() {
        size /= 1024.0;
        unit += 1;
    }
    if size >= 100.0 { format!("{size:.0} {}", UNITS[unit]) } else { format!("{size:.1} {}", UNITS[unit]) }
}

/// A message for a reader that can't show files: `body`, then the names of what's attached.
/// Takes them off again with [`strip_stand_in`].
pub fn with_stand_in<'a>(body: &str, names: impl IntoIterator<Item = &'a str>) -> String {
    let line = stand_in(names);
    if body.is_empty() || line.is_empty() { format!("{body}{line}") } else { format!("{body}\n{line}") }
}

/// `body` without the line [`with_stand_in`] added for `names`, if it ends in it.
pub fn strip_stand_in<'a, 'b>(body: &'b str, names: impl IntoIterator<Item = &'a str>) -> &'b str {
    let line = stand_in(names);
    if line.is_empty() {
        return body;
    }
    match body.strip_suffix(line.as_str()) {
        Some("") => "",
        Some(rest) => rest.strip_suffix('\n').unwrap_or(body),
        None => body,
    }
}

fn stand_in<'a>(names: impl IntoIterator<Item = &'a str>) -> String {
    let names: Vec<&str> = names.into_iter().collect();
    if names.is_empty() { String::new() } else { format!("[attached: {}]", names.join(", ")) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_lose_what_isnt_safe() {
        for (raw, clean) in [
            ("screenshot.png", "screenshot.png"),
            ("café menu.pdf", "café menu.pdf"),
            ("../../etc/passwd", "passwd"),
            (r"C:\Users\me\notes.txt", "notes.txt"),
            ("a<b>:c?.txt", "a_b__c_.txt"),
            ("line\nbreak.txt", "line_break.txt"),
            // Shows as "photoexe.jpg" with the override in place.
            ("photo\u{202e}gpj.exe", "photogpj.exe"),
            ("zero\u{200b}width.txt", "zerowidth.txt"),
            ("trailing. . ", "trailing"),
            ("  spaced.txt ", "spaced.txt"),
            ("con.txt", "_con.txt"),
            ("LPT1", "_LPT1"),
            ("COM0", "COM0"),
            ("console.log", "console.log"),
            ("..", "file"),
            ("", "file"),
            ("folder/", "file"),
            (".gitignore", ".gitignore"),
        ] {
            assert_eq!(clean_name(raw), clean, "{raw:?}");
            assert_eq!(clean_name(clean), clean, "cleaning {clean:?} again");
        }
    }

    #[test]
    fn long_names_keep_their_extension() {
        let b = "b".repeat(300);
        for raw in [
            "é".repeat(300) + ".jpeg",
            "x".repeat(300),
            format!("a.{b}"),
            " .".repeat(200),
            format!("con.{b}"),
            format!("con.{b}.txt"),
        ] {
            let clean = clean_name(&raw);
            assert!(!clean.is_empty() && clean.len() <= MAX_NAME, "{clean}");
            assert_eq!(clean_name(&clean), clean);
        }
        assert!(clean_name(&("é".repeat(300) + ".jpeg")).ends_with("é.jpeg"));
        // Only a reserved name once it's cut.
        assert_eq!(clean_name(&format!("con{}x.txt", " ".repeat(300))), "_con.txt");
    }

    #[test]
    fn media_types_are_tidied_or_unknown() {
        assert_eq!(clean_media_type("Image/PNG"), "image/png");
        assert_eq!(clean_media_type("text/plain; charset=utf-8"), "text/plain");
        for bad in ["", "png", "/", "image/", "a b/c", "image/png/x", "text/<script>", &"a/b".repeat(40)] {
            assert_eq!(clean_media_type(bad), UNKNOWN_TYPE, "{bad:?}");
        }
    }

    #[test]
    fn padding_hides_the_size_cheaply() {
        for size in [0, 1, 255, 256, 257, 5_000, 65_536, 1_000_003, MAX_FILE_BYTES] {
            let padded = padded_size(size);
            assert!(padded >= size && padded > 0);
            assert!(padded <= size + size / 16 + 256, "{size} became {padded}");
            assert_eq!(padded_size(padded), padded, "already a round size");
            assert!(padded + 40 <= max_sealed_bytes(size), "{size}");
        }
        assert_eq!(padded_size(1_000_003), padded_size(1_000_900));
    }

    #[test]
    fn previews_are_small_still_pictures() {
        // A GIF's header, and `frames` one-pixel frames.
        let gif = |w: u16, h: u16, frames: usize| {
            let mut gif = b"GIF89a".to_vec();
            gif.extend([w.to_le_bytes(), h.to_le_bytes()].concat());
            gif.extend(b"\x80\x00\x00\x00\x00\x00\xff\xff\xff");
            for _ in 0..frames {
                gif.extend(b"\x2c\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x02\x44\x01\x00");
            }
            gif.push(0x3b);
            gif
        };
        assert!(is_preview(&gif(800, 600, 1)) && is_preview(&gif(1024, 1024, 1)));
        assert!(!is_preview(&gif(1025, 1, 1)) && !is_preview(&gif(1, 60_000, 1)), "too many pixels");
        assert!(!is_preview(&gif(8, 8, 2)), "it moves");
        assert!(!is_preview(b"<svg onload=...>") && !is_preview(b""));
        let mut long = gif(8, 8, 1);
        long.resize(MAX_PREVIEW_BYTES as usize + 1, 0);
        assert!(!is_preview(&long));

        for (preview, file, fits) in [
            (1, 2, true),
            (MAX_PREVIEW_BYTES, u64::MAX, true),
            (MAX_PREVIEW_BYTES + 1, u64::MAX, false),
            (u64::MAX, u64::MAX, false),
            (5, 5, false),
            (0, 5, false),
        ] {
            assert_eq!(preview_fits(preview, file), fits, "{preview} of {file}");
        }
    }

    #[test]
    fn sizes_read_well() {
        for (bytes, label) in [
            (0, "0 B"),
            (1023, "1023 B"),
            (1024, "1.0 KB"),
            (1_468_006, "1.4 MB"),
            (25 << 20, "25.0 MB"),
            ((1 << 20) - 1, "1.0 MB"),
            (300 << 20, "300 MB"),
        ] {
            assert_eq!(size_label(bytes), label);
        }
    }

    #[test]
    fn stand_ins_go_on_and_come_off() {
        let names = ["a.png", "b.pdf"];
        assert_eq!(with_stand_in("", names), "[attached: a.png, b.pdf]");
        assert_eq!(with_stand_in("look", names), "look\n[attached: a.png, b.pdf]");
        assert_eq!(with_stand_in("look", []), "look");
        for body in ["", "look", "two\nlines"] {
            assert_eq!(strip_stand_in(&with_stand_in(body, names), names), body);
        }
        // Something you wrote yourself isn't taken off.
        assert_eq!(strip_stand_in("see [attached: a.png, b.pdf]", names), "see [attached: a.png, b.pdf]");
        assert_eq!(strip_stand_in("look", []), "look");
    }
}
