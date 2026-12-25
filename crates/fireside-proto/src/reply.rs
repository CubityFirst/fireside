//! Replies: a message can answer an earlier one in the same channel.
//!
//! The sender names the original by id ([`crate::ClientMsg::SendText`]'s `reply_to`). The server
//! keeps the reference and, every time it hands the reply out (live or in history), attaches an
//! [`Original`] built from the original as it is *now*, so clients can draw the preview line
//! without looking anything up, even when the original is too old to be loaded. Once the
//! original is deleted the preview is `None` and clients say so.
//!
//! Direct messages carry the same preview inside the encrypted envelope (see
//! [`crate::dm::DmReply`]), since no server can read them.

use serde::{Deserialize, Serialize};

use crate::MessageId;

/// Longest [`Original::snippet`], in characters (a cut one ends in an ellipsis).
pub const SNIPPET_CHARS: usize = 150;

/// What a reply answers.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Reply {
    /// The original message, in the reply's channel.
    pub to: MessageId,
    /// A preview of it, or `None` if it has been deleted.
    pub original: Option<Original>,
}

/// Enough of the message replied to for a one-line preview.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Original {
    pub author_uid: String,
    /// The nickname it was sent under.
    pub author_nickname: String,
    /// Its text on one line, image links left out, at most [`SNIPPET_CHARS`] characters. Empty
    /// if the message was nothing but images.
    pub snippet: String,
    /// How many image links (pictures, GIFs) it has.
    pub images: u8,
}

impl Original {
    pub fn of(author_uid: &str, author_nickname: &str, body: &str) -> Self {
        let (snippet, images) = snippet(body);
        Self { author_uid: author_uid.to_owned(), author_nickname: author_nickname.to_owned(), snippet, images }
    }

    /// The original was only images: previews say "Click to see attachment".
    pub fn attachment_only(&self) -> bool {
        self.snippet.is_empty() && self.images > 0
    }
}

/// A message body as a reply preview: one line, image links taken out (and counted), cut to
/// [`SNIPPET_CHARS`] characters.
pub fn snippet(body: &str) -> (String, u8) {
    let mut images: u8 = 0;
    let mut words: Vec<&str> = Vec::new();
    for word in body.split_whitespace() {
        if is_image_link(word) {
            images = images.saturating_add(1);
        } else {
            words.push(word);
        }
    }
    let line = words.join(" ");
    if line.chars().count() <= SNIPPET_CHARS {
        return (line, images);
    }
    let mut cut = line.char_indices().nth(SNIPPET_CHARS - 1).map_or(line.len(), |(i, _)| i);
    // Not through the middle of one of the server's emoji.
    if let Some((range, ..)) = crate::emoji::tokens(&line).into_iter().find(|(r, ..)| r.start < cut && cut < r.end) {
        cut = range.start;
    }
    // Nor a link to a channel, which would lead to another one.
    if let Some((range, _)) = crate::channel_link::tokens(&line).into_iter().find(|(r, _)| r.start < cut && cut < r.end)
    {
        cut = range.start;
    }
    (format!("{}…", line[..cut].trim_end()), images)
}

/// Whether one whitespace-free word is a link to a picture: an `http(s)` URL whose path ends in
/// `.png`, `.jpg`, `.jpeg`, `.gif` or `.webp`, bare, in `<…>`, or as Markdown `![alt](url)`.
/// The same links the app shows as embeds.
pub fn is_image_link(word: &str) -> bool {
    let lower = word.to_ascii_lowercase();
    // The first one: a link can have another inside it.
    let Some(start) = ["http://", "https://"].into_iter().filter_map(|s| lower.find(s)).min() else { return false };
    // Only wrapping punctuation, or a Markdown image's `![alt](`, may come before the link.
    let before = &lower[..start];
    let wrapped = before.chars().all(|c| matches!(c, '<' | '(' | '"' | '\'' | '*' | '_'));
    if !wrapped && !(before.starts_with("![") && before.ends_with("](")) {
        return false;
    }
    let url = lower[start..].trim_end_matches(|c: char| ".,;:!?'\"*_>)]}".contains(c));
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let Some(after_scheme) = path.split_once("://").map(|(_, rest)| rest) else { return false };
    // A host and then a path: `https://example.gif` is a domain, not a picture.
    let Some((_, path)) = after_scheme.split_once('/') else { return false };
    let ext = path.rsplit_once('.').map(|(_, ext)| ext);
    matches!(ext, Some("png" | "jpg" | "jpeg" | "gif" | "webp"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snippets_are_one_line_and_bounded() {
        assert_eq!(snippet("  hi\n\nthere  "), ("hi there".into(), 0));
        let long = "word ".repeat(100);
        let (cut, _) = snippet(&long);
        assert!(cut.ends_with('…'));
        assert_eq!(cut.chars().count(), SNIPPET_CHARS);
        assert_eq!(snippet(&"é".repeat(SNIPPET_CHARS)).0.chars().count(), SNIPPET_CHARS);
        // A server emoji across the cut goes whole.
        let (cut, _) = snippet(&format!("{} <:parrot:1> end", "x".repeat(SNIPPET_CHARS - 5)));
        assert!(cut.ends_with(&format!("{}…", "x".repeat(SNIPPET_CHARS - 5))), "{cut}");
        // So does a link to a channel: `#!12` is another one than `#!123456`.
        let (cut, _) = snippet(&format!("{} #!123456 end", "x".repeat(SNIPPET_CHARS - 6)));
        assert!(cut.ends_with("x…"), "{cut}");
    }

    #[test]
    fn image_links_are_counted_not_quoted() {
        let gif = "https://static.klipy.com/ii/abc/12/34/Ab9.gif";
        assert_eq!(snippet(gif), (String::new(), 1));
        assert!(Original::of("u", "n", gif).attachment_only());
        assert_eq!(snippet(&format!("look {gif} and ![x](https://a.example/b.PNG?s=1).")), ("look and".into(), 2));
        assert!(!Original::of("u", "n", "https://example.com/page").attachment_only());
    }

    #[test]
    fn only_picture_urls_are_image_links() {
        for yes in [
            "https://a.example/b.png",
            "<http://a.example/x/y.jpeg>",
            "https://a.example/b.webp#frag",
            "https://web.archive.org/web/2020/http://a.example/b.png",
            "https://a.example/b.png?src=http://b.example/c",
        ] {
            assert!(is_image_link(yes), "{yes}");
        }
        for no in ["https://a.example/", "https://photo.gif", "ftp://a.example/b.png", "see:https://a.example/b.png"] {
            assert!(!is_image_link(no), "{no}");
        }
    }
}
