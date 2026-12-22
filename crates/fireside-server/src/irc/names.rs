//! Turning Fireside names into IRC ones.
//!
//! Fireside nicknames may contain spaces and any printable character, and two people may share
//! one. IRC nicknames must be unique and can't. Every IRC connection works out the same nicknames
//! from the same list of people, so they all agree without the hub keeping a registry.
//!
//! A nickname belongs to a person (an identity), not a connection: someone on their phone, their
//! PC and an IRC client at once is one nickname.

use std::collections::{HashMap, HashSet};

use fireside_proto::{Channel, ChannelId, ChannelKind, SessionId};

/// Characters IRC allows in a nickname besides letters and digits.
const NICK_SPECIALS: &str = "-_[]{}\\|^`";

/// Case-folds a nickname or channel name for comparison.
pub fn fold(name: &str) -> String {
    name.to_lowercase()
}

/// The IRC form of a Fireside nickname: spaces become `_`, characters IRC can't carry are
/// dropped, and it never starts with a digit or `-`. Never empty.
pub fn sanitize_nick(raw: &str) -> String {
    let mut nick: String = raw
        .trim()
        .chars()
        .filter_map(|c| {
            if c.is_whitespace() {
                Some('_')
            } else if c.is_alphanumeric() || NICK_SPECIALS.contains(c) {
                Some(c)
            } else {
                None
            }
        })
        .collect();
    if nick.starts_with(|c: char| c.is_ascii_digit() || c == '-') {
        nick.insert(0, '_');
    }
    if nick.is_empty() { "user".to_owned() } else { nick }
}

/// True if `nick` is something an IRC client may ask for: already in sanitized form.
pub fn valid_nick(nick: &str) -> bool {
    !nick.is_empty() && sanitize_nick(nick) == nick
}

/// A unique IRC nickname for every identity, by UID, from its sessions as
/// `(session, uid, nickname)`. Several sessions of one identity share one nickname.
///
/// Whoever connected first (the lowest session) keeps the plain nickname; anyone after them
/// whose nickname looks the same gets `|` and the start of their UID, which stays put across
/// reconnects.
pub fn assign_nicks<'a>(users: impl IntoIterator<Item = (SessionId, &'a str, &'a str)>) -> HashMap<String, String> {
    let mut users: Vec<_> = users.into_iter().collect();
    users.sort_by_key(|(session, _, _)| *session);
    let mut taken = HashSet::new();
    let mut out: HashMap<String, String> = HashMap::new();
    for (session, uid, nickname) in users {
        if out.contains_key(uid) {
            continue; // Another device of someone already named.
        }
        let base = sanitize_nick(nickname);
        let short: String = uid.chars().take(4).collect();
        let candidates =
            [base.clone(), format!("{base}|{short}"), format!("{base}|{uid}"), format!("{base}|{session}")];
        let nick = candidates
            .into_iter()
            .find(|c| !taken.contains(&fold(c)))
            .unwrap_or_else(|| format!("{base}|{uid}|{session}"));
        taken.insert(fold(&nick));
        out.insert(uid.to_owned(), nick);
    }
    out
}

/// `#name` for every text channel. A voice channel has none, so its chat is left out of everything
/// IRC sees. Lowercase, spaces become `-`, and a name that clashes with an
/// earlier channel's gets `-<id>`. Channels are taken in id order so a new or renamed channel
/// never renames an older one.
pub fn channel_names(channels: &[Channel]) -> HashMap<ChannelId, String> {
    let mut text: Vec<&Channel> = channels.iter().filter(|c| c.kind == ChannelKind::Text).collect();
    text.sort_by_key(|c| c.id);
    let mut taken = HashSet::new();
    let mut out = HashMap::new();
    for channel in text {
        let base: String = channel
            .name
            .trim()
            .chars()
            .filter_map(|c| {
                if c.is_whitespace() {
                    Some('-')
                } else if c.is_control() || matches!(c, ',' | ':' | '#' | '\u{7}') {
                    None
                } else {
                    Some(c)
                }
            })
            .collect::<String>()
            .to_lowercase();
        let mut name = if base.is_empty() { format!("#channel-{}", channel.id) } else { format!("#{base}") };
        let plain = name.clone();
        let mut n = 0;
        while taken.contains(&fold(&name)) {
            // `-<id>` almost always does it; it can only clash with a channel literally named that.
            name = if n == 0 { format!("{plain}-{}", channel.id) } else { format!("{plain}-{}-{n}", channel.id) };
            n += 1;
        }
        taken.insert(fold(&name));
        out.insert(channel.id, name);
    }
    out
}

/// IRC glob matching (`*` and `?`), ignoring case.
pub fn mask_matches(mask: &str, target: &str) -> bool {
    let mask: Vec<char> = fold(mask).chars().collect();
    let target: Vec<char> = fold(target).chars().collect();
    let (mut m, mut t) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while t < target.len() {
        if m < mask.len() && (mask[m] == '?' || mask[m] == target[t]) {
            m += 1;
            t += 1;
        } else if m < mask.len() && mask[m] == '*' {
            star = Some((m, t));
            m += 1;
        } else if let Some((sm, st)) = star {
            m = sm + 1;
            t = st + 1;
            star = Some((sm, st + 1));
        } else {
            return false;
        }
    }
    mask[m..].iter().all(|&c| c == '*')
}

#[cfg(test)]
mod tests {
    use super::*;
    use fireside_proto::VoiceSettings;

    #[test]
    fn nicknames_become_irc_safe() {
        assert_eq!(sanitize_nick("Ash Ketchum"), "Ash_Ketchum");
        assert_eq!(sanitize_nick("  zoë!@#  "), "zoë");
        assert_eq!(sanitize_nick("42cats"), "_42cats");
        assert_eq!(sanitize_nick("-dash"), "_-dash");
        assert_eq!(sanitize_nick("🔥"), "user");
        assert!(valid_nick("ash[away]"));
        assert!(!valid_nick("ash away"));
        assert!(!valid_nick("#ash"));
    }

    #[test]
    fn clashing_nicknames_get_a_uid_suffix() {
        let nicks = assign_nicks([(7, "QWERTYzzz", "ash"), (3, "ABCDxyz", "Ash"), (9, "LMNOP", "misty")]);
        assert_eq!(nicks["ABCDxyz"], "Ash");
        assert_eq!(nicks["QWERTYzzz"], "ash|QWER");
        assert_eq!(nicks["LMNOP"], "misty");
        // Someone literally called "ash|QWER" can't steal it either.
        let nicks = assign_nicks([(1, "AAAA1", "ash"), (2, "QWER2", "ash"), (3, "ZZZZ3", "ash|QWER")]);
        assert_eq!(nicks["QWER2"], "ash|QWER");
        assert_eq!(nicks["ZZZZ3"], "ash|QWER|ZZZZ");
    }

    #[test]
    fn several_devices_share_one_nickname() {
        let nicks =
            assign_nicks([(1, "AAAA1", "ash"), (2, "BBBB2", "misty"), (3, "AAAA1", "ash"), (4, "CCCC3", "ash")]);
        assert_eq!(nicks.len(), 3);
        assert_eq!(nicks["AAAA1"], "ash");
        assert_eq!(nicks["CCCC3"], "ash|CCCC");
        // A second device doesn't take the name from someone who connected before it.
        let nicks = assign_nicks([(1, "BBBB2", "ash"), (5, "AAAA1", "ash"), (9, "AAAA1", "ash")]);
        assert_eq!(nicks["BBBB2"], "ash");
        assert_eq!(nicks["AAAA1"], "ash|AAAA");
    }

    fn channel(id: ChannelId, name: &str, kind: ChannelKind) -> Channel {
        Channel {
            id,
            name: name.into(),
            kind,
            position: 0,
            voice: VoiceSettings::default(),
            topic: String::new(),
            category: None,
            slow_mode_secs: 0,
            overwrites: Vec::new(),
        }
    }

    #[test]
    fn text_channels_get_unique_hash_names() {
        let names = channel_names(&[
            channel(5, "General Chat", ChannelKind::Text),
            channel(2, "general-chat", ChannelKind::Text),
            channel(3, "Lounge", ChannelKind::Voice),
            channel(4, "#, :", ChannelKind::Text),
        ]);
        assert_eq!(names[&2], "#general-chat");
        assert_eq!(names[&5], "#general-chat-5");
        assert_eq!(names[&4], "#-");
        assert!(!names.contains_key(&3));
        // "foo#" loses its "#", clashes with "foo", and its "-3" suffix clashes with "foo-3".
        let names = channel_names(&[
            channel(1, "foo", ChannelKind::Text),
            channel(2, "foo-3", ChannelKind::Text),
            channel(3, "foo#", ChannelKind::Text),
        ]);
        assert_eq!(names[&3], "#foo-3-1");
    }

    #[test]
    fn masks_match_like_irc() {
        assert!(mask_matches("*!*@ABC", "nick!fs@abc"));
        assert!(mask_matches("n?ck!*", "Nick!fs@x"));
        assert!(mask_matches("*", "anything"));
        assert!(!mask_matches("*!*@abc", "nick!fs@abcd"));
        assert!(mask_matches("a*b*c", "aXXbYYc"));
    }
}
