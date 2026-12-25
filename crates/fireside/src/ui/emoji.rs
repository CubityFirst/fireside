//! Emoji data for chat: `:shortcode:` lookup and replacement, search for the picker and the
//! composer's autocomplete, and spotting emoji-only ("jumbo") messages.
//!
//! A server's own emoji (see `custom_emoji.rs`) stay `:name:` in messages; the functions here take
//! them as a list, or as an `is_custom` test on lowercase names.
//!
//! The data (names, GitHub shortcodes, CLDR groups) comes from the `emojis` crate. Emoji draw with
//! the bundled Twemoji font (see `main.rs` and `assets/twemoji`), so they look the same on every
//! platform, flags included.

use emojis::{Emoji, Group, UnicodeVersion};
use fireside_proto::emoji::find_ticks;
use fireside_proto::{CustomEmoji, EmojiId};

/// Picker categories in display order: the group, its tab label and the emoji on its tab.
pub const GROUPS: &[(Group, &str, &str)] = &[
    (Group::SmileysAndEmotion, "Smileys & emotion", "😀"),
    (Group::PeopleAndBody, "People & body", "👋"),
    (Group::AnimalsAndNature, "Animals & nature", "🐻"),
    (Group::FoodAndDrink, "Food & drink", "🍔"),
    (Group::TravelAndPlaces, "Travel & places", "✈️"),
    (Group::Activities, "Activities", "⚽"),
    (Group::Objects, "Objects", "💡"),
    (Group::Symbols, "Symbols", "🔣"),
    (Group::Flags, "Flags", "🏁"),
];

/// The newest emoji the bundled Twemoji (17.0) draws. Newer ones would show as an empty box, so the
/// picker and autocomplete leave them out (received ones fall back to the system emoji font).
const NEWEST: UnicodeVersion = UnicodeVersion::new(17, 0);

/// Whether to offer `emoji` in the picker and autocomplete.
pub fn offered(emoji: &Emoji) -> bool {
    emoji.unicode_version() <= NEWEST
}

/// Emoji in `group` the picker offers, in CLDR order.
pub fn in_group(group: Group) -> impl Iterator<Item = &'static Emoji> {
    group.emojis().filter(|e| offered(e))
}

/// Characters allowed in a shortcode (GitHub's are lowercase ASCII, digits, `_`, `+` and `-`).
fn is_shortcode_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '+' | '-')
}

/// An emoji the picker or autocomplete offers.
#[derive(Debug, Clone, PartialEq)]
pub enum Choice {
    Unicode(&'static Emoji),
    /// One of the server's own.
    Custom(CustomEmoji),
}

impl Choice {
    /// What picking it puts in the draft.
    pub fn text(&self) -> String {
        match self {
            Self::Unicode(e) => e.as_str().to_owned(),
            Self::Custom(e) => format!(":{}:", e.name),
        }
    }
}

/// The `:name:` at the start of `s` if `is_custom` knows it: (byte length, lowercase name).
pub fn custom_at(s: &str, is_custom: impl Fn(&str) -> bool) -> Option<(usize, String)> {
    let after = s.strip_prefix(':')?;
    let len = after.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).unwrap_or(after.len());
    let name = after[..len].to_ascii_lowercase();
    (len > 0 && after[len..].starts_with(':') && is_custom(&name)).then_some((len + 2, name))
}

/// The emoji for the `:shortcode:` at the start of `s`, and its length in bytes.
fn shortcode_at(s: &str) -> Option<(usize, &'static Emoji)> {
    let after = s.strip_prefix(':')?;
    let len = after.find(|c: char| !is_shortcode_char(c)).unwrap_or(after.len());
    if !after[len..].starts_with(':') {
        return None;
    }
    emojis::get_by_shortcode(&after[..len].to_ascii_lowercase()).map(|emoji| (len + 2, emoji))
}

fn is_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// Whether the word goes on in `rest`, after a `:name:` that was in the middle of one: `3c:ab:12`,
/// `fe80::ab:1` and `root:x:0:0` aren't emoji. More emoji don't count (`lol:skull::skull:`).
fn word_goes_on(mut rest: &str, is_custom: impl Fn(&str) -> bool) -> bool {
    while let Some(len) =
        shortcode_at(rest).map(|(len, _)| len).or_else(|| custom_at(rest, &is_custom).map(|(len, _)| len))
    {
        rest = &rest[len..];
    }
    rest.starts_with(|c: char| is_word_char(c) || c == ':')
}

/// Replaces every known `:shortcode:` in `text` with its emoji, leaving unknown ones, the server's
/// own (`is_custom`, which wins over a shortcode of the same name), ones inside a word or a link,
/// escaped ones (`\:fire:`) and anything inside `inline code` or ``` code blocks ``` as typed.
pub fn replace_shortcodes(text: &str, is_custom: impl Fn(&str) -> bool) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(first) = rest.chars().next() {
        if first == '\\' && rest[1..].starts_with(|c: char| c.is_ascii_punctuation()) {
            out.push_str(&rest[..2]);
            rest = &rest[2..];
            continue;
        }
        // Copy code spans and blocks through untouched: a run of backticks to the next run of
        // exactly as many, as the renderer pairs them.
        if rest.starts_with('`') {
            let ticks = rest.len() - rest.trim_start_matches('`').len();
            let fence = &rest[..ticks];
            if let Some(close) = find_ticks(rest, ticks, ticks) {
                let end = close + ticks;
                out.push_str(&rest[..end]);
                rest = &rest[end..];
            } else {
                out.push_str(fence);
                rest = &rest[ticks..];
            }
            continue;
        }
        if let Some((len, _)) = custom_at(rest, &is_custom) {
            out.push_str(&rest[..len]);
            rest = &rest[len..];
            continue;
        }
        if let Some(after) = rest.strip_prefix(':') {
            if after.starts_with("//")
                && let Some(scheme) = ["https", "http", "fireside"].into_iter().find(|s| out.ends_with(*s))
            {
                // Up to the `>` if it's a `<https://…>`, or the end of the spoiler or bold it's in.
                let link = &text[text.len() - rest.len() - scheme.len()..];
                let link =
                    &link[..[">", "||", "**"].iter().filter_map(|end| link.find(end)).min().unwrap_or(link.len())];
                let len = super::markdown::url_len(link) - scheme.len();
                out.push_str(&rest[..len]);
                rest = &rest[len..];
                continue;
            }
            let in_word = out.ends_with(|c: char| is_word_char(c) || c == ':');
            if let Some((len, emoji)) = shortcode_at(rest)
                && !(in_word && word_goes_on(&rest[len..], &is_custom))
            {
                out.push_str(emoji.as_str());
                rest = &rest[len..];
                continue;
            }
            out.push(':');
            rest = after;
            continue;
        }
        let start = first.len_utf8();
        let next = rest[start..].find(['\\', ':', '`']).map_or(rest.len(), |i| start + i);
        out.push_str(&rest[..next]);
        rest = &rest[next..];
    }
    out
}

/// The shortcode being typed just before `caret`: `(byte offset of its ':', query after it)`.
///
/// The colon must start the text or follow whitespace or an opening bracket (so `12:30` and
/// `http://` don't count), and at least two characters must follow it, as Discord asks.
pub fn shortcode_query(text: &str, caret: usize) -> Option<(usize, &str)> {
    let before = text.get(..caret)?;
    let start = before.rfind(|c: char| !is_shortcode_char(c)).map_or(0, |i| i + 1);
    let colon = start.checked_sub(1)?;
    if before.as_bytes()[colon] != b':' {
        return None;
    }
    let open = before[..colon].chars().next_back().is_none_or(|c| c.is_whitespace() || "([{".contains(c));
    let query = &before[start..];
    (open && query.chars().count() >= 2).then_some((colon, query))
}

/// The `:shortcode` that a `:` typed at `caret` would close: `(byte offset of its ':', name)`.
///
/// Unlike [`shortcode_query`] it may follow another emoji (`:fire::fire:`), but not a letter,
/// digit or `_` (`12:30:`) or a backslash, and not inside `code`, including code whose closing
/// backticks aren't typed yet.
pub fn closing_shortcode(text: &str, caret: usize) -> Option<(usize, &str)> {
    let before = text.get(..caret)?;
    let start = before.rfind(|c: char| !is_shortcode_char(c)).map_or(0, |i| i + 1);
    let colon = start.checked_sub(1)?;
    // Not a `:` (so maybe inside a wider character): nothing to slice at `start`.
    if before.as_bytes()[colon] != b':' {
        return None;
    }
    let name = &before[start..];
    // After a second `:` that doesn't close another emoji: `fe80::ab:12`.
    let in_address = before[..colon].strip_suffix(':').is_some_and(|word| {
        let at = word.rfind(|c: char| !is_shortcode_char(c)).map_or(0, |i| i + 1);
        let closes = word[..at].strip_suffix(':').is_some_and(|b| !b.ends_with(is_word_char));
        word.ends_with(is_word_char) && !closes
    });
    let ok = !name.is_empty() && !in_address && !before[..colon].ends_with(is_word_char) && !is_literal(text, colon);
    ok.then_some((colon, name))
}

/// Whether byte `at` of `text` is escaped with a backslash, inside a code span or block (backticks
/// paired as [`replace_shortcodes`] pairs them), or after an opening run that isn't closed.
fn is_literal(text: &str, at: usize) -> bool {
    let mut i = 0;
    while let Some(tick) = text[i..at].find(['\\', '`']).map(|t| i + t) {
        if text[tick..].starts_with('\\') {
            i = tick + 1 + usize::from(text[tick + 1..].starts_with(|c: char| c.is_ascii_punctuation()));
            if i > at {
                return true;
            }
            continue;
        }
        let ticks = text[tick..].len() - text[tick..].trim_start_matches('`').len();
        match find_ticks(&text[tick..], ticks, ticks) {
            Some(close) if tick + close < at => i = tick + close + ticks,
            _ => return true,
        }
    }
    false
}

/// Up to `limit` emoji whose shortcode matches `query`: shortcodes starting with it first (shorter
/// ones before longer), then ones containing it, the server's own (`custom`) ahead of the rest.
/// Each comes with the shortcode that matched.
pub fn suggest(query: &str, custom: &[CustomEmoji], limit: usize) -> Vec<(Choice, String)> {
    let query = query.to_ascii_lowercase();
    let (mut own, mut own_inner): (Vec<_>, Vec<_>) = custom
        .iter()
        .filter(|e| e.name.contains(query.as_str()))
        .map(|e| (Choice::Custom(e.clone()), e.name.clone()))
        .partition(|(_, name)| name.starts_with(query.as_str()));
    own.sort_by_key(|(_, name)| name.len());
    own.append(&mut own_inner);
    let mut prefix = Vec::new();
    let mut inner = Vec::new();
    for emoji in emojis::iter().filter(|e| offered(e)) {
        // One entry per emoji: its best-matching shortcode.
        let mut best: Option<(bool, &'static str)> = None;
        for code in emoji.shortcodes() {
            let starts = code.starts_with(query.as_str());
            if !starts && !code.contains(query.as_str()) {
                continue;
            }
            if best.is_none_or(|(s, b)| (starts && !s) || (starts == s && code.len() < b.len())) {
                best = Some((starts, code));
            }
        }
        match best {
            Some((true, code)) => prefix.push((emoji, code)),
            Some((false, code)) => inner.push((emoji, code)),
            None => {}
        }
    }
    prefix.sort_by_key(|(_, code)| code.len());
    let unicode = prefix.into_iter().chain(inner).map(|(e, code)| (Choice::Unicode(e), code.to_owned()));
    own.into_iter().chain(unicode).take(limit).collect()
}

/// Emoji for the picker's search box: name or shortcode contains every word of `query`. The
/// server's own (`custom`) come first.
pub fn search(query: &str, custom: &[CustomEmoji], limit: usize) -> Vec<Choice> {
    let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    if words.is_empty() {
        return Vec::new();
    }
    let own = custom.iter().filter(|e| words.iter().all(|w| e.name.contains(w.as_str()))).cloned().map(Choice::Custom);
    let unicode = emojis::iter().filter(|e| offered(e)).filter(|e| {
        let name = e.name().to_lowercase();
        words.iter().all(|w| name.contains(w.as_str()) || e.shortcodes().any(|c| c.contains(w.as_str())))
    });
    own.chain(unicode.map(Choice::Unicode)).take(limit).collect()
}

/// How many emoji `text` is made of, ignoring whitespace between them, or `None` if it holds
/// anything else (or nothing). Tokens of the server's own emoji (`is_custom` says which ids it
/// still has) count too. Messages of 1–3 emoji draw large, like Discord's jumbo emoji.
pub fn emoji_only_count(text: &str, is_custom: impl Fn(EmojiId) -> bool) -> Option<usize> {
    let mut count = 0;
    let mut rest = text.trim_start();
    while !rest.is_empty() {
        let custom = fireside_proto::emoji::token_at(rest).filter(|(_, _, id)| is_custom(*id)).map(|(len, ..)| len);
        let len = custom.or_else(|| longest_emoji_prefix(rest))?;
        count += 1;
        rest = rest[len..].trim_start();
    }
    (count > 0).then_some(count)
}

/// Byte length of the longest emoji (a single code point or a whole ZWJ / skin tone / flag /
/// keycap sequence) at the start of `s`.
fn longest_emoji_prefix(s: &str) -> Option<usize> {
    // The longest sequences (families with skin tones) are 10 code points.
    let ends: Vec<usize> = s.char_indices().skip(1).map(|(i, _)| i).chain([s.len()]).take(12).collect();
    ends.into_iter().rev().find(|&end| {
        let candidate = &s[..end];
        // Plain ASCII (`#`, digits) and text-style symbols like © only count with emoji styling.
        let plain = candidate.chars().all(|c| c.is_ascii() || matches!(c, '©' | '®' | '™'));
        !plain && emojis::get(candidate).is_some()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn none(_: &str) -> bool {
        false
    }

    fn party(name: &str) -> bool {
        name == "party_parrot" || name == "fire"
    }

    #[test]
    fn custom_emoji_stay_as_names() {
        assert_eq!(custom_at(":Party_Parrot: x", party), Some((14, "party_parrot".into())));
        assert_eq!(custom_at(":nope:", party), None);
        // A server's own emoji wins over the shortcode of the same name.
        assert_eq!(replace_shortcodes(":party_parrot: :fire: :tada:", party), ":party_parrot: :fire: 🎉");
        let have = |id| id == 1 || id == 2;
        assert_eq!(emoji_only_count("<:party_parrot:1> 🔥 <:fire:2>", have), Some(3));
        assert_eq!(emoji_only_count("<:party_parrot:1>x", have), None);
        assert_eq!(emoji_only_count("<:gone:3>", have), None);
        assert_eq!(emoji_only_count(":party_parrot:", have), None, "the server sends its emoji as tokens");
        assert_eq!(emoji_only_count(":tada:", have), None, "shortcodes are replaced before sending");

        let custom = vec![
            CustomEmoji { id: 1, name: "fireside".into(), image: [1; 32] },
            CustomEmoji { id: 2, name: "campfire".into(), image: [2; 32] },
        ];
        let found = suggest("fir", &custom, 8);
        assert_eq!(found[0].1, "fireside", "the server's own come first");
        assert_eq!(found[1].1, "campfire");
        assert_eq!(found[2].0.text(), "🔥");
        assert_eq!(found[0].0.text(), ":fireside:");
        assert_eq!(search("camp", &custom, 5)[0], Choice::Custom(custom[1].clone()));
    }

    #[test]
    fn replaces_known_shortcodes() {
        assert_eq!(replace_shortcodes("this is :fire: :FIRE:", none), "this is 🔥 🔥");
        assert_eq!(replace_shortcodes(":+1::tada:", none), "👍🎉");
        assert_eq!(replace_shortcodes("at 12:30:45 :not_an_emoji_xyz: ::", none), "at 12:30:45 :not_an_emoji_xyz: ::");
        assert_eq!(replace_shortcodes("lol:fire: nice:fire::tada:", none), "lol🔥 nice🔥🎉");
        assert_eq!(replace_shortcodes("a:tada::party_parrot:", party), "a🎉:party_parrot:");
    }

    #[test]
    fn leaves_addresses_and_links_alone() {
        for text in [
            "2001:db8:100::1",
            "2001:100::ab:5",
            "[fe80::ab:12]",
            "3c:ab:12:44:55:66",
            "3C:AB:12:44:55:66",
            "root:x:0:0:root",
            "a:fire:b",
            "https://example.com/a:100:b",
            "https://example.com/:fire:/ <http://example.com/:fire:>",
        ] {
            assert_eq!(replace_shortcodes(text, none), text);
        }
        assert_eq!(replace_shortcodes("https://a.example :fire:", none), "https://a.example 🔥");
        assert_eq!(replace_shortcodes("<https://a.example>:fire:", none), "<https://a.example>🔥");
        assert_eq!(replace_shortcodes("||https://a.example/x||:fire:", none), "||https://a.example/x||🔥");
        assert_eq!(replace_shortcodes("https://", none), "https://");
        // Typed one character at a time.
        assert_eq!(closing_shortcode("fe80::ab", 8), None);
        assert_eq!(closing_shortcode("::fire", 6), Some((1, "fire")));
    }

    #[test]
    fn a_backslash_keeps_a_shortcode() {
        assert_eq!(replace_shortcodes(r"\:fire: :fire:", none), r"\:fire: 🔥");
        assert_eq!(replace_shortcodes(r"\\:fire: \ é\ :fire:", none), r"\\🔥 \ é\ 🔥", "an escaped backslash");
        assert_eq!(replace_shortcodes(r"\`:fire:`", none), r"\`🔥`", "no code starts there");
        assert_eq!(closing_shortcode(r"\:fire", 6), None);
        assert_eq!(closing_shortcode(r"\\:fire", 7), Some((2, "fire")));
        assert_eq!(closing_shortcode(r"\` :fire", 8), Some((3, "fire")));
    }

    #[test]
    fn leaves_code_alone() {
        assert_eq!(replace_shortcodes("`:fire:` :fire:", none), "`:fire:` 🔥");
        assert_eq!(replace_shortcodes("```\n:fire:\n``` :fire:", none), "```\n:fire:\n``` 🔥");
        assert_eq!(replace_shortcodes("`unclosed :fire:", none), "`unclosed 🔥");
        // Longer backtick runs inside a code span: still left alone, as the renderer reads it.
        for code in ["`a``:fire:`", "``a```:fire:``", "`a``b :fire:` x`", "`a```:fire:`"] {
            assert_eq!(replace_shortcodes(code, none), code);
        }
    }

    #[test]
    fn finds_the_query_at_the_caret() {
        assert_eq!(shortcode_query(":fi", 3), Some((0, "fi")));
        assert_eq!(shortcode_query("hot :fir", 8), Some((4, "fir")));
        assert_eq!(shortcode_query("hot :f", 6), None, "needs two characters");
        assert_eq!(shortcode_query("at 12:30", 8), None);
        assert_eq!(shortcode_query("http://x", 8), None);
        assert_eq!(shortcode_query("(:th", 4), Some((1, "th")));
        assert_eq!(shortcode_query(":fire: and", 10), None);
        assert_eq!(shortcode_query(":fire", 2), None, "caret inside the colon run");
    }

    #[test]
    fn finds_the_shortcode_a_colon_closes() {
        assert_eq!(closing_shortcode("hot :fire", 9), Some((4, "fire")));
        assert_eq!(closing_shortcode(":fire::fire", 11), Some((6, "fire")), "right after another");
        assert_eq!(closing_shortcode("🔥:x", 6), Some((4, "x")));
        assert_eq!(closing_shortcode("at 12:30", 8), None);
        assert_eq!(closing_shortcode(":_wave_:fire", 12), None, "a name's closing colon isn't an opening one");
        assert_eq!(closing_shortcode("see `a :fire", 12), None, "code being typed");
        assert_eq!(closing_shortcode("```\n:fire", 9), None);
        assert_eq!(closing_shortcode("`a` :fire", 9), Some((4, "fire")), "after code that's closed");
        assert_eq!(closing_shortcode("hot :", 5), None);
        assert_eq!(closing_shortcode("🔥", 4), None, "right after a glyph");
    }

    #[test]
    fn suggests_prefix_matches_first() {
        let found = suggest("fir", &[], 8);
        assert!(!found.is_empty());
        assert_eq!(found[0].1, "fire");
        assert_eq!(found[0].0.text(), "🔥");
        assert!(found.iter().all(|(_, c)| c.contains("fir")));
        assert!(suggest("zzzzqq", &[], 8).is_empty());
    }

    #[test]
    fn searches_names_and_shortcodes() {
        assert!(search("fire", &[], 50).iter().any(|e| e.text() == "🔥"));
        assert!(search("red heart", &[], 50).iter().any(|e| e.text() == "❤️"));
        assert!(search("  ", &[], 50).is_empty());
    }

    #[test]
    fn leaves_out_emoji_newer_than_the_fonts() {
        let cracking = emojis::get("\u{1FAEB}").expect("Unicode 18 cracking face");
        assert!(!offered(cracking));
        assert!(in_group(Group::SmileysAndEmotion).all(|e| e.as_str() != cracking.as_str()));
        assert!(in_group(Group::SmileysAndEmotion).any(|e| e.as_str() == "🫠"), "Unicode 14 stays");
    }

    #[test]
    fn counts_emoji_only_messages() {
        assert_eq!(emoji_only_count("🔥", |_| false), Some(1));
        assert_eq!(emoji_only_count(" 🔥 🎉👍🏽 ", |_| false), Some(3));
        assert_eq!(emoji_only_count("👩‍💻", |_| false), Some(1), "a ZWJ sequence is one emoji");
        assert_eq!(emoji_only_count("🇬🇧🇫🇷", |_| false), Some(2), "flags pair up");
        assert_eq!(emoji_only_count("❤️", |_| false), Some(1));
        assert_eq!(emoji_only_count("1️⃣", |_| false), Some(1));
        assert_eq!(emoji_only_count("hi 🔥", |_| false), None);
        assert_eq!(emoji_only_count("1", |_| false), None);
        assert_eq!(emoji_only_count("#", |_| false), None);
        assert_eq!(emoji_only_count("", |_| false), None);
        assert_eq!(emoji_only_count("   ", |_| false), None);
    }
}
