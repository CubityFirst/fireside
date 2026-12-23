//! Links to channels in chat. People type `#name`; a message carries the channel as a `#!<id>`
//! [token], so the link follows the channel when it's renamed and never turns into
//! another one. A token can be typed by hand too. It says nothing but the id: whoever reads it is
//! shown the name their channel list has for it, and [`UNKNOWN`] if it has none, whether the channel
//! is hidden from them, was deleted or never existed.
//!
//! Ids aren't given to another channel after one is deleted. Direct messages belong to no server, so
//! there a `#name` or a token is only text.

use std::ops::Range;

use crate::emoji::outside_code;
use crate::mention::strip_prefix_ignore_case;
use crate::{ChannelId, MAX_TEXT_LEN};

/// The protocol version from which messages carry links to channels as [tokens](token). Servers send
/// older clients `#name` instead ([`untag`]); clients don't send tokens to older servers, or read any
/// in their messages.
pub const SINCE: u32 = 50;

/// What a link reads as to someone who can't see its channel, or once it's gone. No `#`, so typing it
/// links nothing.
pub const UNKNOWN: &str = "unknown channel";

/// Longest word looked through for an address before a link (see [`starts`]).
const MAX_WORD: usize = 1024;

/// How a message carries a link to channel `id`.
pub fn token(id: ChannelId) -> String {
    format!("#!{id}")
}

/// Whether a link can start after `before`: not inside a word (`a#b`), another `#` (`##`) or an
/// address (`example.com/#top`). Underscores may be Markdown's.
pub fn starts(before: &str) -> bool {
    let Some(last) = before.chars().next_back() else { return true };
    if last.is_whitespace() {
        return true;
    }
    if matches!(last, '#' | '&' | '\\') || before.trim_end_matches('_').ends_with(char::is_alphanumeric) {
        return false;
    }
    let word =
        before.char_indices().rev().take(MAX_WORD + 1).take_while(|(_, c)| !c.is_whitespace() && *c != '<').last();
    let word = &before[word.map_or(before.len(), |(i, _)| i)..];
    let address = word.len() > MAX_WORD
        || word.contains("://")
        || word.find('.').is_some_and(|dot| word[dot..].contains(['/', '?']));
    !address
}

/// Whether a link can end before `after`: the name or number doesn't run on (`#general-2` isn't
/// `#general`, nor is `#v1.5` `#v1`).
fn ends(after: &str) -> bool {
    let next = after.trim_start_matches(['_', '-', '.']);
    !after.starts_with(['#', '+']) && !next.starts_with(char::is_alphanumeric)
}

/// The [`token`] at the start of `rest`, in text that has `before` in front of it: its length and
/// channel.
pub fn token_at(before: &str, rest: &str) -> Option<(usize, ChannelId)> {
    let digits = rest.strip_prefix("#!")?;
    let len = digits.find(|c: char| !c.is_ascii_digit()).unwrap_or(digits.len());
    // One way to write each id.
    let id = digits[..len].parse().ok().filter(|_| !digits.starts_with('0'))?;
    (ends(&digits[len..]) && starts(before)).then_some((2 + len, id))
}

/// Every [`token`] in `body` outside code, in order.
pub fn tokens(body: &str) -> Vec<(Range<usize>, ChannelId)> {
    let mut found = Vec::new();
    if body.contains("#!") {
        outside_code(body, |before, rest| {
            let (len, id) = token_at(before, rest)?;
            found.push((before.len()..before.len() + len, id));
            Some((len, String::new()))
        });
    }
    found
}

/// Each `#name` of one of `channels` in `body` becomes its [`token`], outside code. Those are the
/// channels the writer can see: a name that's none of theirs stays as typed, like one nobody has.
///
/// The whole name counts, in any case, and the longest one that fits. A name several channels share is
/// the one of them written in just that case, if there's one. A message that would get too long to
/// send stays as typed.
pub fn tag<'a>(body: &str, channels: impl IntoIterator<Item = (&'a str, ChannelId)>) -> String {
    if !body.contains('#') {
        return body.to_owned();
    }
    let channels: Vec<(&str, ChannelId)> = channels.into_iter().filter(|(name, _)| !name.is_empty()).collect();
    let tagged = outside_code(body, |before, rest| {
        if let Some((len, _)) = token_at(before, rest) {
            return Some((len, rest[..len].to_owned()));
        }
        let typed = rest.strip_prefix('#').filter(|_| starts(before))?;
        let (len, id) = named(typed, &channels)?;
        Some((1 + len, token(id)))
    });
    if_it_fits(tagged, body)
}

/// The channel `text` starts with the name of, and how much of `text` that is.
fn named(text: &str, channels: &[(&str, ChannelId)]) -> Option<(usize, ChannelId)> {
    let (mut longest, mut found) = (0, Vec::new());
    for (name, id) in channels {
        let Some(len) = strip_prefix_ignore_case(text, name).filter(|len| *len >= longest && ends(&text[*len..]))
        else {
            continue;
        };
        if len > longest {
            (longest, found) = (len, Vec::new());
        }
        found.push((*name, *id));
    }
    if found.len() > 1 {
        found.retain(|(name, _)| *name == &text[..longest]);
    }
    match found[..] {
        [(_, id)] => Some((longest, id)),
        _ => None,
    }
}

/// Back to names: each [`token`] outside code becomes what `shown` says for its channel. In all, no
/// longer than `max` bytes (or `body` already was): links with no room for their name stay tokens.
pub fn untag(body: &str, shown: impl Fn(ChannelId) -> String, max: usize) -> String {
    let (mut out, mut from, mut len) = (String::with_capacity(body.len()), 0, body.len());
    for (range, id) in tokens(body) {
        let name = shown(id);
        let longer = len - range.len() + name.len();
        if longer > max && name.len() > range.len() {
            continue;
        }
        len = longer;
        out.push_str(&body[from..range.start]);
        out.push_str(&name);
        from = range.end;
    }
    out.push_str(&body[from..]);
    out
}

/// `edited` is what became of `was` in an editor that showed its links as `shown` says (see
/// [`untag`]). Those still there become [`token`]s of the same channels again, also where the name
/// alone doesn't say which that is: of a channel that's hidden, gone, or shares its name.
pub fn retag(edited: &str, was: &str, shown: impl Fn(ChannelId) -> String) -> String {
    let mut names: Vec<(String, Vec<ChannelId>)> = Vec::new();
    for (_, id) in tokens(was) {
        let name = shown(id);
        match names.iter_mut().find(|(n, _)| *n == name) {
            Some((_, ids)) => ids.push(id),
            None => names.push((name, vec![id])),
        }
    }
    if names.is_empty() {
        return edited.to_owned();
    }
    names.sort_by_key(|(name, _)| std::cmp::Reverse(name.len()));
    let at = |before: &str, rest: &str| {
        let here = |name: &str| rest.starts_with(name) && ends(&rest[name.len()..]) && starts(before);
        names.iter().position(|(name, _)| here(name))
    };
    let mut count = vec![0; names.len()];
    outside_code(edited, |before, rest| {
        let i = at(before, rest)?;
        count[i] += 1;
        Some((names[i].0.len(), String::new()))
    });
    let mut next = vec![0; names.len()];
    let tagged = outside_code(edited, |before, rest| {
        let i = at(before, rest)?;
        let (name, ids) = &names[i];
        let nth = next[i];
        next[i] += 1;
        // Several channels under one name are told apart by their order, while none was added or
        // taken out. So are a link that shows without a `#` and the same words typed.
        let one = name.starts_with('#') && ids.iter().all(|id| *id == ids[0]);
        let sure = one || count[i] == ids.len();
        let link = sure.then(|| token(*ids.get(nth).unwrap_or(&ids[0])));
        Some((name.len(), link.unwrap_or_else(|| name.clone())))
    });
    if_it_fits(tagged, edited)
}

/// `tagged`, unless that made a message too long that wasn't before.
fn if_it_fits(tagged: String, typed: &str) -> String {
    if tagged.len() > MAX_TEXT_LEN && typed.len() <= MAX_TEXT_LEN { typed.to_owned() } else { tagged }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHANNELS: [(&str, ChannelId); 6] =
        [("general", 1), ("Raid Night", 2), ("raid", 3), ("general-chat", 12), ("Lounge", 5), ("café", 6)];

    fn tagged(body: &str) -> String {
        tag(body, CHANNELS)
    }

    fn name(id: ChannelId) -> String {
        CHANNELS.iter().find(|(_, i)| *i == id).map_or(UNKNOWN.into(), |(n, _)| format!("#{n}"))
    }

    #[test]
    fn names_become_ids_and_back() {
        let sent = tagged("see #general, #Raid night and (#LOUNGE)! #café's menu");
        assert_eq!(sent, "see #!1, #!2 and (#!5)! #!6's menu");
        assert_eq!(tagged(&sent), sent, "tokens aren't tagged twice");
        assert_eq!(untag(&sent, name, 1000), "see #general, #Raid Night and (#Lounge)! #café's menu");
        let found: Vec<_> = tokens(&sent).into_iter().map(|(r, id)| (&sent[r], id)).collect();
        assert_eq!(found, [("#!1", 1), ("#!2", 2), ("#!5", 5), ("#!6", 6)]);
        // Renamed, it's the same channel; gone or hidden, it has no name.
        assert_eq!(untag("#!1", |_| "#town-square".into(), 1000), "#town-square");
        assert_eq!(untag("in #!99.", name, 1000), "in unknown channel.");
        assert_eq!(tagged(UNKNOWN), UNKNOWN);
    }

    #[test]
    fn only_whole_names_count_and_the_longest_wins() {
        assert_eq!(tagged("#general-chat #raid #raid nights"), "#!12 #!3 #!3 nights");
        assert_eq!(
            tagged("**#general** _#general_ __#raid__ ||#raid|| ~~#raid~~"),
            "**#!1** _#!1_ __#!3__ ||#!3|| ~~#!3~~"
        );
        assert_eq!(tagged("#general/#raid #general - hi #general..."), "#!1/#!3 #!1 - hi #!1...");
        for plain in [
            "#1",
            "#hashtag",
            "# general",
            "## general",
            "##general",
            "#ff8800",
            "#generals",
            "#general-2",
            "#general_two",
            "#general.txt",
            "#general+",
            "#general#",
            "a#general",
            "a_#general",
            "&#general",
            r"\#general",
            "https://example.com/#general",
            "https://example.com/a?b=#general",
            "<https://example.com/#general>",
            "example.com/#general",
            "`#general`",
            "```\n#general\n```",
            "``a`#general``",
            "#",
            "#!",
        ] {
            assert_eq!(tagged(plain), plain);
        }
    }

    #[test]
    fn a_shared_name_needs_its_exact_case() {
        let shared = [("general", 1), ("General", 2), ("lobby", 3), ("lobby", 4)];
        assert_eq!(tag("#general #General #GENERAL #lobby", shared), "#!1 #!2 #GENERAL #lobby");
        // The longer name is what was typed, even though it can't be told which.
        assert_eq!(tag("#lobby two", [("lobby", 3), ("Lobby two", 4), ("Lobby two", 5)]), "#lobby two");
    }

    #[test]
    fn near_misses_arent_tokens() {
        for plain in [
            "#!",
            "#!x",
            "#!0",
            "#!01",
            "#!-1",
            "#!1a",
            "#!1-2",
            "#!1.5",
            "a#!1",
            "#!1#!2",
            "##!1",
            "`#!1`",
            r"\#!1",
            "#! 1",
            "https://example.com/#!1",
            "example.com/#!1",
            "#!99999999999999999999",
        ] {
            assert!(tokens(plain).is_empty(), "{plain}: {:?}", tokens(plain));
            assert_eq!(untag(plain, name, 1000), plain);
        }
        assert_eq!(tokens("`a` #!1 `#!2` #!3").into_iter().map(|t| t.1).collect::<Vec<_>>(), [1, 3]);
    }

    #[test]
    fn a_link_never_makes_a_message_too_long() {
        let body = format!("{}#a", "#a ".repeat((MAX_TEXT_LEN - 2) / 3));
        assert!(body.len() <= MAX_TEXT_LEN);
        assert_eq!(tag(&body, [("a", 123_456)]), body);
        let short = tag("#a", [("a", 123_456)]);
        assert_eq!(short, "#!123456");
        // Names fill the room there is, and the rest stay links that still say which channel.
        let long = |_| format!("#{}", "n".repeat(32));
        let sent = "#!7 ".repeat(1000);
        let read = untag(&sent, long, MAX_TEXT_LEN + 100);
        assert!(read.len() <= MAX_TEXT_LEN + 100 && read.starts_with(&long(7)) && read.ends_with("#!7 "));
        assert_eq!(retag(&read, &sent, long), sent);
    }

    #[test]
    fn edited_names_keep_their_channels() {
        // Two hidden ones, and one whose name another channel has now.
        let was = "#!8 or #!9, not #!1 `#!8`";
        let shown = |id| if id == 1 { "#general".to_owned() } else { UNKNOWN.to_owned() };
        let read = untag(was, shown, 1000);
        assert_eq!(read, "unknown channel or unknown channel, not #general `#!8`");
        assert_eq!(retag(&read, was, shown), was);
        assert_eq!(retag(&format!("{read}!!"), was, shown), format!("{was}!!"));
        // One of the two went: nothing says which.
        assert_eq!(retag("unknown channel, #general", was, shown), "unknown channel, #!1");
        assert_eq!(retag("the unknown channels", "#!8", shown), "the unknown channels");
        assert_eq!(retag("no links", "none", shown), "no links");
        // Without a `#`, words that were typed don't become links.
        let plain = |_| "Lounge".to_owned();
        assert_eq!(retag("Lounge", "#!5", plain), "#!5");
        assert_eq!(retag("Lounge in the Lounge", "#!5", plain), "Lounge in the Lounge");
    }

    #[test]
    fn hostile_text_is_quick_and_never_panics() {
        for piece in ["#", "a/#", "a/#!1", "#général", "`#!", "é#!1", "_#", "\\#", "#!1 "] {
            let body = piece.repeat(MAX_TEXT_LEN / piece.len());
            let sent = tagged(&body);
            let _ = (untag(&sent, name, MAX_TEXT_LEN), retag(&sent, &body, name));
        }
    }
}
