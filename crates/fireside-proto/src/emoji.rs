//! A server's own emoji. People type them as `:name:`; the server stores and sends each one in
//! a message as a `<:name:id>` [token](token), so a message keeps its emoji when the emoji is
//! renamed (clients draw it by id, with its current name) and doesn't pick up a different one
//! that later takes the name. The list rides on [`ServerInfo`](crate::ServerInfo), and the images
//! are fetched by hash like avatars.

use std::ops::Range;

use serde::{Deserialize, Serialize};

use crate::ImageHash;

/// Stays with an emoji through renames and new images, and isn't given to another one after it's
/// deleted.
pub type EmojiId = u32;

/// The protocol version from which messages carry the server's emoji as [tokens](token).
/// Servers send older clients `:name:` instead ([`untag`]); clients give an older server's emoji
/// ids of their own and tag its messages as they draw them.
pub const TOKENS_SINCE: u32 = 23;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct CustomEmoji {
    /// 0 from servers before [`TOKENS_SINCE`].
    #[serde(default)]
    pub id: EmojiId,
    /// Lowercase letters, digits and `_`, without the colons. See [`clean_name`].
    pub name: String,
    /// Fetch the bytes with [`ClientMsg::FetchImage`](crate::ClientMsg::FetchImage).
    pub image: ImageHash,
}

/// Most emoji a server keeps.
pub const MAX_EMOJI: usize = 100;
/// Largest emoji image a server accepts. Everyone downloads every emoji, so this is smaller
/// than an avatar.
pub const MAX_EMOJI_BYTES: usize = 256 * 1024;
pub const MIN_NAME_CHARS: usize = 2;
pub const MAX_NAME_CHARS: usize = 32;

/// Trims, drops surrounding colons and lowercases. `None` unless what's left is
/// [`MIN_NAME_CHARS`]..=[`MAX_NAME_CHARS`] ASCII letters, digits or `_`.
pub fn clean_name(raw: &str) -> Option<String> {
    let name = raw.trim();
    let name = name.strip_prefix(':').unwrap_or(name);
    let name = name.strip_suffix(':').unwrap_or(name);
    let ok = (MIN_NAME_CHARS..=MAX_NAME_CHARS).contains(&name.len())
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    ok.then(|| name.to_ascii_lowercase())
}

/// How a message carries `e`: `<:name:id>`. The name is what it was called when sent, for when
/// it has since been deleted.
pub fn token(e: &CustomEmoji) -> String {
    format!("<:{}:{}>", e.name, e.id)
}

/// The [`token`] at the start of `s`: (byte length, name, id).
pub fn token_at(s: &str) -> Option<(usize, &str, EmojiId)> {
    let after = s.strip_prefix("<:")?;
    let name_len = after.find(|c: char| !is_name_char(c)).unwrap_or(after.len());
    let digits = after.get(name_len..)?.strip_prefix(':')?;
    let id_len = digits.find(|c: char| !c.is_ascii_digit()).unwrap_or(digits.len());
    if name_len == 0 || id_len == 0 || !digits[id_len..].starts_with('>') {
        return None;
    }
    let id = digits[..id_len].parse().ok()?;
    Some((2 + name_len + 1 + id_len + 1, &after[..name_len], id))
}

/// Every [`token`] in `text` (code included: give this the text of a run that isn't code).
pub fn tokens(text: &str) -> Vec<(Range<usize>, &str, EmojiId)> {
    let mut found = Vec::new();
    let mut at = 0;
    while let Some(i) = text[at..].find("<:") {
        let start = at + i;
        match token_at(&text[start..]) {
            Some((len, name, id)) => {
                found.push((start..start + len, name, id));
                at = start + len;
            }
            None => at = start + 2,
        }
    }
    found
}

/// The server's side of sending: each `:name:` of one of `list` (any case) becomes its
/// [`token`], outside code spans and blocks. Tokens already there stay as they are.
pub fn tag(body: &str, list: &[CustomEmoji]) -> String {
    if list.is_empty() {
        return body.to_owned();
    }
    outside_code(body, |_, rest| {
        if let Some((len, ..)) = token_at(rest) {
            return Some((len, rest[..len].to_owned()));
        }
        let after = rest.strip_prefix(':')?;
        let len = after.find(|c: char| !is_name_char(c)).unwrap_or(after.len());
        if len == 0 || !after[len..].starts_with(':') {
            return None;
        }
        let e = list.iter().find(|e| e.name.eq_ignore_ascii_case(&after[..len]))?;
        Some((len + 2, token(e)))
    })
}

/// Back to what people type: each [`token`] outside code becomes `:name:`, with the emoji's
/// current name, or the one it was sent with if it's gone. For IRC, and copying a message.
pub fn untag(body: &str, list: &[CustomEmoji]) -> String {
    outside_code(body, |_, rest| {
        let (len, name, id) = token_at(rest)?;
        let name = list.iter().find(|e| e.id == id).map_or(name, |e| e.name.as_str());
        Some((len, format!(":{name}:")))
    })
}

fn is_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// `text` with `replace` given a chance at each spot outside code (a run of backticks to the next
/// run of exactly as many, as clients render them), told what's before it and what starts there:
/// `Some((bytes taken, replacement))` or `None` to keep the character. A backslash before
/// punctuation escapes it there too (`` \` `` opens no code, and `\:name:` stays text).
pub(crate) fn outside_code(text: &str, mut replace: impl FnMut(&str, &str) -> Option<(usize, String)>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        if c == '\\' && rest[1..].starts_with(|c: char| c.is_ascii_punctuation()) {
            out.push_str(&rest[..2]);
            rest = &rest[2..];
        } else if c == '`' {
            let ticks = rest.len() - rest.trim_start_matches('`').len();
            let end = find_ticks(rest, ticks, ticks).map_or(ticks, |close| close + ticks);
            out.push_str(&rest[..end]);
            rest = &rest[end..];
        } else if let Some((len, with)) = replace(&text[..text.len() - rest.len()], rest) {
            out.push_str(&with);
            rest = &rest[len..];
        } else {
            out.push(c);
            rest = &rest[c.len_utf8()..];
        }
    }
    out
}

/// Where a run of exactly `n` backticks starts after `from` (content between them can't be
/// empty).
pub fn find_ticks(s: &str, from: usize, n: usize) -> Option<usize> {
    let b = s.as_bytes();
    let mut j = from;
    while j < b.len() {
        if b[j] == b'`' {
            let run = b[j..].iter().take_while(|&&c| c == b'`').count();
            if run == n && j > from {
                return Some(j);
            }
            j += run;
        } else {
            j += 1;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_cleaned() {
        assert_eq!(clean_name(" :Party_Parrot: "), Some("party_parrot".into()));
        assert_eq!(clean_name("ok2"), Some("ok2".into()));
        assert_eq!(clean_name("x"), None);
        assert_eq!(clean_name("has space"), None);
        assert_eq!(clean_name("dash-ed"), None);
        assert_eq!(clean_name("café"), None);
        assert_eq!(clean_name(&"a".repeat(MAX_NAME_CHARS + 1)), None);
    }

    fn emoji(id: EmojiId, name: &str) -> CustomEmoji {
        CustomEmoji { id, name: name.into(), image: [0; 32] }
    }

    #[test]
    fn names_become_tokens_and_back() {
        let list = [emoji(1, "parrot"), emoji(7, "fire_log")];
        let sent = tag("a :parrot::Fire_Log: :nope: :parrot é:parrot:é", &list);
        assert_eq!(sent, "a <:parrot:1><:fire_log:7> :nope: :parrot é<:parrot:1>é");
        assert_eq!(tag(&sent, &list), sent, "tokens aren't tagged twice");
        assert_eq!(untag(&sent, &list), "a :parrot::fire_log: :nope: :parrot é:parrot:é");

        let found: Vec<_> = tokens(&sent).into_iter().map(|(r, name, id)| (&sent[r], name, id)).collect();
        assert_eq!(
            found,
            [("<:parrot:1>", "parrot", 1), ("<:fire_log:7>", "fire_log", 7), ("<:parrot:1>", "parrot", 1)]
        );

        // Renamed: the token still finds it, and reads with its new name.
        let renamed = [emoji(1, "bird"), emoji(7, "fire_log")];
        assert_eq!(untag("<:parrot:1>", &renamed), ":bird:");
        // Deleted, and another took the name: it keeps the old name and isn't the new one.
        let replaced = [emoji(9, "parrot")];
        assert_eq!(untag("<:parrot:1>", &replaced), ":parrot:");
        assert_eq!(tokens("<:parrot:1>")[0].2, 1);
    }

    #[test]
    fn code_and_near_misses_stay_as_typed() {
        let list = [emoji(1, "parrot")];
        for body in ["`:parrot:`", "```\n:parrot:\n```", "``a`:parrot:``", "<::1>", ":parrot", "::"] {
            assert_eq!(tag(body, &list), body);
        }
        assert_eq!(tag("`unclosed :parrot:", &list), "`unclosed <:parrot:1>");
        // Escaped, a backtick opens no code (as clients render it), and a colon no emoji.
        assert_eq!(tag(r"\` :parrot: `:parrot:` \:parrot:", &list), r"\` <:parrot:1> `:parrot:` \:parrot:");
        assert_eq!(untag("`<:parrot:1>` <:parrot:1>", &list), "`<:parrot:1>` :parrot:");
        assert!(tokens("<:parrot:99999999999>").is_empty(), "ids past u32 aren't tokens");
    }
}
