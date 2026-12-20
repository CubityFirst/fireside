//! Emoji data for chat: `:shortcode:` lookup and replacement, search for the picker and the
//! composer's autocomplete, and spotting emoji-only ("jumbo") messages.
//!
//! The data (names, GitHub shortcodes, CLDR groups) comes from the `emojis` crate. Emoji draw with
//! the bundled Twemoji font (see `main.rs` and `assets/twemoji`), so they look the same on every
//! platform, flags included.

use emojis::{Emoji, Group, UnicodeVersion};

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

/// Replaces every known `:shortcode:` in `text` with its emoji, leaving unknown ones and anything
/// inside `inline code` or ``` code blocks ``` as typed.
pub fn replace_shortcodes(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while !rest.is_empty() {
        // Copy code spans and blocks through untouched: a run of backticks to the next run of
        // exactly as many, as the renderer pairs them.
        if rest.starts_with('`') {
            let ticks = rest.len() - rest.trim_start_matches('`').len();
            let fence = &rest[..ticks];
            if let Some(close) = super::markdown::find_ticks(rest, ticks, ticks) {
                let end = close + ticks;
                out.push_str(&rest[..end]);
                rest = &rest[end..];
            } else {
                out.push_str(fence);
                rest = &rest[ticks..];
            }
            continue;
        }
        if let Some(after) = rest.strip_prefix(':') {
            let name_len = after.find(|c: char| !is_shortcode_char(c)).unwrap_or(after.len());
            if name_len > 0
                && after[name_len..].starts_with(':')
                && let Some(emoji) = emojis::get_by_shortcode(&after[..name_len].to_ascii_lowercase())
            {
                out.push_str(emoji.as_str());
                rest = &after[name_len + 1..];
                continue;
            }
            out.push(':');
            rest = after;
            continue;
        }
        let next = rest.find([':', '`']).filter(|&i| i > 0).unwrap_or(rest.len());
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

/// Up to `limit` emoji whose shortcode matches `query`: shortcodes starting with it first (shorter
/// ones before longer), then ones containing it. Each comes with the shortcode that matched.
pub fn suggest(query: &str, limit: usize) -> Vec<(&'static Emoji, &'static str)> {
    let query = query.to_ascii_lowercase();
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
    prefix.into_iter().chain(inner).take(limit).collect()
}

/// Emoji for the picker's search box: name or shortcode contains every word of `query`.
pub fn search(query: &str, limit: usize) -> Vec<&'static Emoji> {
    let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    if words.is_empty() {
        return Vec::new();
    }
    emojis::iter()
        .filter(|e| offered(e))
        .filter(|e| {
            let name = e.name().to_lowercase();
            words.iter().all(|w| name.contains(w.as_str()) || e.shortcodes().any(|c| c.contains(w.as_str())))
        })
        .take(limit)
        .collect()
}

/// How many emoji `text` is made of, ignoring whitespace between them, or `None` if it holds
/// anything else (or nothing). Messages of 1–3 emoji draw large, like Discord's jumbo emoji.
pub fn emoji_only_count(text: &str) -> Option<usize> {
    let mut count = 0;
    let mut rest = text.trim_start();
    while !rest.is_empty() {
        let len = longest_emoji_prefix(rest)?;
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

    #[test]
    fn replaces_known_shortcodes() {
        assert_eq!(replace_shortcodes("this is :fire: :FIRE:"), "this is 🔥 🔥");
        assert_eq!(replace_shortcodes(":+1::tada:"), "👍🎉");
        assert_eq!(replace_shortcodes("at 12:30:45 :not_an_emoji_xyz: ::"), "at 12:30:45 :not_an_emoji_xyz: ::");
        assert_eq!(replace_shortcodes("a:fire:b"), "a🔥b");
    }

    #[test]
    fn leaves_code_alone() {
        assert_eq!(replace_shortcodes("`:fire:` :fire:"), "`:fire:` 🔥");
        assert_eq!(replace_shortcodes("```\n:fire:\n``` :fire:"), "```\n:fire:\n``` 🔥");
        assert_eq!(replace_shortcodes("`unclosed :fire:"), "`unclosed 🔥");
        // Longer backtick runs inside a code span: still left alone, as the renderer reads it.
        for code in ["`a``:fire:`", "``a```:fire:``", "`a``b :fire:` x`", "`a```:fire:`"] {
            assert_eq!(replace_shortcodes(code), code);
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
    fn suggests_prefix_matches_first() {
        let found = suggest("fir", 8);
        assert!(!found.is_empty());
        assert_eq!(found[0].1, "fire");
        assert_eq!(found[0].0.as_str(), "🔥");
        assert!(found.iter().all(|(_, c)| c.contains("fir")));
        assert!(suggest("zzzzqq", 8).is_empty());
    }

    #[test]
    fn searches_names_and_shortcodes() {
        assert!(search("fire", 50).iter().any(|e| e.as_str() == "🔥"));
        assert!(search("red heart", 50).iter().any(|e| e.as_str() == "❤️"));
        assert!(search("  ", 50).is_empty());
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
        assert_eq!(emoji_only_count("🔥"), Some(1));
        assert_eq!(emoji_only_count(" 🔥 🎉👍🏽 "), Some(3));
        assert_eq!(emoji_only_count("👩‍💻"), Some(1), "a ZWJ sequence is one emoji");
        assert_eq!(emoji_only_count("🇬🇧🇫🇷"), Some(2), "flags pair up");
        assert_eq!(emoji_only_count("❤️"), Some(1));
        assert_eq!(emoji_only_count("1️⃣"), Some(1));
        assert_eq!(emoji_only_count("hi 🔥"), None);
        assert_eq!(emoji_only_count("1"), None);
        assert_eq!(emoji_only_count("#"), None);
        assert_eq!(emoji_only_count(""), None);
        assert_eq!(emoji_only_count("   "), None);
    }
}
