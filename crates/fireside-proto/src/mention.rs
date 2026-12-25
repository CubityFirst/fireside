//! Pinging someone in chat, the way clients agree to read it:
//!
//! - **IRC style:** the message starts with their nickname then `:` or `,` (`nepp: you there?`).
//! - **Discord style:** `@` then their nickname anywhere (`thanks @nepp`).
//!
//! Matching ignores case, and a nickname may contain spaces (`@Ash Ketchum`). After the name
//! there must be a character that can't continue a name (so `@ash` doesn't ping `ashley`), and
//! an `@` straight after a letter or digit is part of a word (`me@example.com` pings nobody).
//!
//! Text only says which *names* are mentioned. Who actually gets pinged travels with the message
//! as identities ([`crate::TextMessage::pings`]): the sender's client picks them (asking when two
//! people share a name) and the server keeps only those whose nickname the text mentions.
//! `@everyone` and `@here` ([`MassMention`]) need the `MENTION_EVERYONE` permission; the server
//! decides, and without it they're plain text.

use std::ops::Range;

use serde::{Deserialize, Serialize};

/// `@everyone` or `@here`: a ping for the whole server.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MassMention {
    /// Everyone, including anyone who reads it later.
    Everyone,
    /// Only whoever is connected when it's sent.
    Here,
}

impl MassMention {
    pub const ALL: [Self; 2] = [Self::Everyone, Self::Here];

    /// What follows the `@`.
    pub fn word(self) -> &'static str {
        match self {
            Self::Everyone => "everyone",
            Self::Here => "here",
        }
    }

    pub fn from_word(word: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.word() == word)
    }
}

/// One mention in a message body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mention {
    /// Bytes of the body that name them, `@` included (the IRC `:` is not).
    pub range: Range<usize>,
    /// Which of the nicknames given to [`find`] it names.
    pub who: usize,
}

/// Every mention of one of `nicknames` in `body`, in order. Where names overlap the longest one
/// wins (`@Ash Ketchum` over `@Ash`); duplicate nicknames report the first.
pub fn find(body: &str, nicknames: &[&str]) -> Vec<Mention> {
    // The longest name at a spot, as (which, its length in `body`). Few messages have a spot that
    // could hold one, so this looks through the names only then, and they needn't be in order:
    // clients ask this for every message they draw.
    let longest_at = |at: usize| {
        let mut longest: Option<(usize, usize, usize)> = None;
        for (i, name) in nicknames.iter().enumerate() {
            let Some(len) = match_name(&body[at..], name).filter(|_| !name.trim().is_empty()) else { continue };
            let chars = name.chars().count();
            if longest.is_none_or(|(.., best)| chars > best) {
                longest = Some((i, len, chars));
            }
        }
        longest.map(|(i, len, _)| (i, len))
    };

    let mut found = Vec::new();
    let mut from = 0;
    // IRC style: the name opens the message and a `:` or `,` follows it.
    let start = body.len() - body.trim_start().len();
    if body[start..].contains([':', ','])
        && let Some((who, len)) = longest_at(start)
        && matches!(body[start + len..].chars().next(), Some(':' | ','))
    {
        found.push(Mention { range: start..start + len, who });
        from = start + len;
    }
    // Discord style: `@name` anywhere it starts a word.
    let mut prev = body[..from].chars().next_back();
    for (i, c) in body[from..].char_indices().map(|(i, c)| (i + from, c)) {
        let at_word_start = !prev.is_some_and(is_name_char);
        prev = Some(c);
        if c != '@' || !at_word_start || found.last().is_some_and(|m: &Mention| i < m.range.end) {
            continue;
        }
        if let Some((who, len)) = longest_at(i + 1) {
            found.push(Mention { range: i..i + 1 + len, who });
        }
    }
    found
}

/// Does `body` mention `nickname`?
pub fn mentions(body: &str, nickname: &str) -> bool {
    !find(body, &[nickname]).is_empty()
}

/// Every `@everyone` and `@here` in `body`, in order, by the same word rules as `@name`.
pub fn find_mass(body: &str) -> Vec<(Range<usize>, MassMention)> {
    let mut found = Vec::new();
    let mut prev = None;
    for (i, c) in body.char_indices() {
        let at_word_start = !prev.is_some_and(is_name_char);
        prev = Some(c);
        if c != '@' || !at_word_start {
            continue;
        }
        if let Some((len, kind)) =
            MassMention::ALL.into_iter().find_map(|m| match_name(&body[i + 1..], m.word()).map(|len| (len, m)))
        {
            found.push((i..i + 1 + len, kind));
        }
    }
    found
}

/// The widest ping in `body`: `@everyone` over `@here`.
pub fn mass(body: &str) -> Option<MassMention> {
    let found = find_mass(body);
    let has = |m| found.iter().any(|(_, k)| *k == m);
    [MassMention::Everyone, MassMention::Here].into_iter().find(|m| has(*m))
}

/// The same nickname, ignoring case.
pub fn same_name(a: &str, b: &str) -> bool {
    strip_prefix_ignore_case(a, b) == Some(a.len())
}

/// Letters, digits and `_`: what can run on from a name and make it a different word.
fn is_name_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// If `hay` starts with `name` (ignoring case) and the name ends there, its length in `hay`.
fn match_name(hay: &str, name: &str) -> Option<usize> {
    let len = strip_prefix_ignore_case(hay, name)?;
    let ends = match (name.chars().next_back(), hay[len..].chars().next()) {
        (_, None) => true,
        (Some(last), Some(next)) => !(is_name_char(last) && is_name_char(next)),
        (None, Some(_)) => false,
    };
    ends.then_some(len)
}

/// If `hay` starts with `prefix` ignoring case, how many bytes of `hay` that took.
pub fn strip_prefix_ignore_case(hay: &str, prefix: &str) -> Option<usize> {
    let mut chars = hay.char_indices();
    for p in prefix.chars() {
        let (_, h) = chars.next()?;
        // Plain letters don't need Unicode's tables, which cost far more.
        let same = if h.is_ascii() && p.is_ascii() {
            h.eq_ignore_ascii_case(&p)
        } else {
            h == p || h.to_lowercase().eq(p.to_lowercase())
        };
        if !same {
            return None;
        }
    }
    Some(chars.next().map_or(hay.len(), |(i, _)| i))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spans<'a>(body: &'a str, names: &[&str]) -> Vec<&'a str> {
        find(body, names).into_iter().map(|m| &body[m.range]).collect()
    }

    #[test]
    fn irc_style_needs_the_name_first_and_a_colon_or_comma() {
        assert!(mentions("nepp: you there?", "nepp"));
        assert!(mentions("  Nepp, look", "nepp"));
        assert!(mentions("nepp:", "nepp"));
        assert!(!mentions("nepp you there?", "nepp"));
        assert!(!mentions("hey nepp: hi", "nepp"));
        assert!(!mentions("neppy: hi", "nepp"));
        assert_eq!(spans("nepp: hi", &["nepp"]), ["nepp"]);
    }

    #[test]
    fn at_mentions_work_anywhere_on_a_word_boundary() {
        assert!(mentions("thanks @nepp", "nepp"));
        assert!(mentions("@NEPP!", "nepp"));
        assert!(mentions("(@nepp)", "nepp"));
        assert!(mentions("@nepp's turn", "nepp"));
        assert!(!mentions("@neppy", "nepp"));
        assert!(!mentions("mail nepp@example.com", "nepp"));
        assert!(!mentions("me@nepp", "nepp"));
        assert!(!mentions("nepp", "nepp"));
    }

    #[test]
    fn names_with_spaces_and_the_longest_match() {
        let names = ["Ash", "Ash Ketchum"];
        let found = find("hi @Ash Ketchum and @ash", &names);
        assert_eq!(found.iter().map(|m| m.who).collect::<Vec<_>>(), [1, 0]);
        assert_eq!(spans("hi @ash ketchum, @Ash", &names), ["@ash ketchum", "@Ash"]);
        assert_eq!(spans("Ash Ketchum: hello @Ash", &names), ["Ash Ketchum", "@Ash"]);
    }

    #[test]
    fn non_ascii_and_odd_names() {
        assert!(mentions("@Zoë hi", "zoë"));
        assert!(mentions("@ÉMILE", "émile"));
        // A name ending in punctuation may run straight into text.
        assert!(mentions("@x!y", "x!"));
        assert!(!mentions("@", "nepp"));
        assert!(find("@ hi", &["", "  "]).is_empty());
    }

    #[test]
    fn several_mentions_in_order() {
        assert_eq!(spans("nepp: ask @ember and @Nepp", &["ember", "nepp"]), ["nepp", "@ember", "@Nepp"]);
    }

    /// [`find`] finds what it did when it sorted the names first and tried them in turn.
    #[test]
    fn finds_what_sorting_the_names_did() {
        fn sorted(body: &str, nicknames: &[&str]) -> Vec<Mention> {
            fn starts(hay: &str, name: &str) -> Option<usize> {
                let mut chars = hay.char_indices();
                for p in name.chars() {
                    let (_, h) = chars.next()?;
                    if h != p && !h.to_lowercase().eq(p.to_lowercase()) {
                        return None;
                    }
                }
                let len = chars.next().map_or(hay.len(), |(i, _)| i);
                let ends = match (name.chars().next_back(), hay[len..].chars().next()) {
                    (_, None) => true,
                    (Some(last), Some(next)) => !(is_name_char(last) && is_name_char(next)),
                    (None, Some(_)) => false,
                };
                ends.then_some(len)
            }
            let mut order: Vec<usize> = (0..nicknames.len()).filter(|i| !nicknames[*i].trim().is_empty()).collect();
            order.sort_by_key(|i| std::cmp::Reverse(nicknames[*i].chars().count()));
            let longest_at =
                |at: usize| order.iter().find_map(|&i| starts(&body[at..], nicknames[i]).map(|len| (i, len)));
            let mut found = Vec::new();
            let mut from = 0;
            let start = body.len() - body.trim_start().len();
            if let Some((who, len)) = longest_at(start)
                && matches!(body[start + len..].chars().next(), Some(':' | ','))
            {
                found.push(Mention { range: start..start + len, who });
                from = start + len;
            }
            let mut prev = body[..from].chars().next_back();
            for (i, c) in body[from..].char_indices().map(|(i, c)| (i + from, c)) {
                let at_word_start = !prev.is_some_and(is_name_char);
                prev = Some(c);
                if c != '@' || !at_word_start || found.last().is_some_and(|m: &Mention| i < m.range.end) {
                    continue;
                }
                if let Some((who, len)) = longest_at(i + 1) {
                    found.push(Mention { range: i..i + 1 + len, who });
                }
            }
            found
        }
        let mut seed = 11u64;
        let mut next = |below: usize| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) as usize % below
        };
        // Few letters, so names often start alike, repeat and turn up in the text. The Kelvin sign
        // is a `k` in lower case, and `İ` grows there.
        let letters = ['a', 'B', 'b', 'é', 'É', '\u{212a}', 'k', 'İ', 'i', ' ', ':', ',', '@', '!', '_'];
        let (mut hits, mut irc) = (0, 0);
        for _ in 0..20_000 {
            let mut word = |most: usize| (0..next(most)).map(|_| letters[next(letters.len())]).collect::<String>();
            let names: Vec<String> = (0..8).map(|_| word(4)).collect();
            let body = word(14);
            let names: Vec<&str> = names.iter().map(String::as_str).collect();
            let found = find(&body, &names);
            hits += found.len();
            irc += found.iter().filter(|m| !body[m.range.start..].starts_with('@')).count();
            assert_eq!(found, sorted(&body, &names), "{body:?} {names:?}");
        }
        assert!(hits > 1000 && irc > 100, "{hits} {irc}");
    }

    #[test]
    fn everyone_and_here() {
        assert_eq!(mass("heads up @everyone"), Some(MassMention::Everyone));
        assert_eq!(mass("@here who's on?"), Some(MassMention::Here));
        assert_eq!(mass("@here and @Everyone"), Some(MassMention::Everyone));
        assert_eq!(mass("@everyoneelse"), None);
        assert_eq!(mass("me@here.com"), None);
        assert_eq!(mass("everyone: hi"), None);
        let body = "@here @everyone!";
        let spans: Vec<&str> = find_mass(body).into_iter().map(|(r, _)| &body[r]).collect();
        assert_eq!(spans, ["@here", "@everyone"]);
        assert_eq!(MassMention::from_word("here"), Some(MassMention::Here));
    }

    #[test]
    fn same_name_ignores_case_only() {
        assert!(same_name("Nepp", "nEPP"));
        assert!(!same_name("nepp", "neppy"));
        assert!(!same_name("neppy", "nepp"));
    }

    #[test]
    fn prefixes_ignore_case_and_report_bytes() {
        assert_eq!(strip_prefix_ignore_case("ÉMILE rest", "émile"), Some("ÉMILE".len()));
        assert_eq!(strip_prefix_ignore_case("em", "emile"), None);
        assert_eq!(strip_prefix_ignore_case("anything", ""), Some(0));
    }
}
