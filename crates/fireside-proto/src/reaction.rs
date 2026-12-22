//! Reactions: marking a message with an emoji, as on Discord. Each emoji shows once under the
//! message with how many people chose it, and anyone who can see it may add theirs to it or take it
//! back. Putting an emoji on a message that doesn't have it, even one it had until its last person
//! took theirs back, needs [`ADD_REACTIONS`](crate::Permissions::ADD_REACTIONS).
//!
//! A reaction's emoji is a string: a standard emoji as itself (fully qualified, as the server
//! spells it back), or one of the server's own as its [token](crate::emoji::token). Tell two apart
//! with [`same`], which goes by id for the server's own: the name in a token is only what the emoji
//! was called at the time.
//!
//! A message's reactions come with it in history ([`TextMessage::reactions`]), and each change
//! after that as a [`ServerMsg::Reacted`], which [`apply`] folds in.
//!
//! [`TextMessage::reactions`]: crate::TextMessage::reactions
//! [`ServerMsg::Reacted`]: crate::ServerMsg::Reacted

use serde::{Deserialize, Serialize};

use crate::EmojiId;

/// The protocol version that added reactions. Older servers don't store them; older clients
/// aren't sent [`ServerMsg::Reacted`](crate::ServerMsg::Reacted).
pub const SINCE: u32 = 28;
/// The protocol version from which joining a reaction a message already has needs no permission.
/// Older servers want `ADD_REACTIONS` for that too, so clients don't offer it there without.
pub const JOIN_SINCE: u32 = 35;
/// Most different emoji one message can have. Adding to one already there always works.
pub const MAX_KINDS: usize = 20;
/// Most people [`Reaction::uids`] names. Past that only the count grows, which keeps a page of
/// history well inside a frame however many people react.
pub const MAX_LISTED: usize = 10;

/// Everyone who reacted to a message with one emoji.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Reaction {
    /// A standard emoji, or a [token](crate::emoji::token) for one of the server's own.
    pub emoji: String,
    /// How many people reacted with it. Never 0.
    pub count: u32,
    /// Who, earliest first: at most [`MAX_LISTED`], plus you if you're one of them, which
    /// history always says (it's sent to you alone). Live changes keep you listed too (see
    /// [`apply`]).
    pub uids: Vec<String>,
}

impl Reaction {
    /// Whether `uid` (you, say) is one of the people who reacted with it.
    pub fn by(&self, uid: &str) -> bool {
        self.uids.iter().any(|u| u == uid)
    }
}

/// What tells reactions apart: a standard emoji's text, or a server emoji's id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Key<'a> {
    Standard(&'a str),
    Server(EmojiId),
}

/// The [`Key`] of a reaction's emoji. A whole [token](crate::emoji::token) is one of the server's
/// own; anything else is taken as a standard emoji.
pub fn key(emoji: &str) -> Key<'_> {
    match crate::emoji::token_at(emoji) {
        Some((len, _, id)) if len == emoji.len() => Key::Server(id),
        _ => Key::Standard(emoji),
    }
}

/// Whether two reaction emoji are the same one.
pub fn same(a: &str, b: &str) -> bool {
    key(a) == key(b)
}

/// Folds one [`ServerMsg::Reacted`](crate::ServerMsg::Reacted) into a message's reactions. `me`
/// is your UID: you stay listed however many reacted before you, so your own reactions always
/// show as yours. A change that doesn't fit what's here (adding someone already listed, taking
/// back a reaction that isn't) is left out, since history fetched meanwhile already has it.
pub fn apply(list: &mut Vec<Reaction>, emoji: &str, uid: &str, added: bool, me: Option<&str>) {
    let at = list.iter().position(|r| same(&r.emoji, emoji));
    match (at, added) {
        (None, true) => list.push(Reaction { emoji: emoji.to_owned(), count: 1, uids: vec![uid.to_owned()] }),
        (None, false) => {}
        (Some(i), true) => {
            let r = &mut list[i];
            if r.by(uid) {
                return;
            }
            r.count += 1;
            if r.uids.len() < MAX_LISTED || me == Some(uid) {
                r.uids.push(uid.to_owned());
            }
            // The server spells a renamed emoji of its own with the new name.
            emoji.clone_into(&mut r.emoji);
        }
        (Some(i), false) => {
            let r = &mut list[i];
            if let Some(j) = r.uids.iter().position(|u| u == uid) {
                r.uids.remove(j);
            } else if r.count as usize <= r.uids.len() || me == Some(uid) {
                // Everyone is listed (as you always are), and they aren't.
                return;
            }
            r.count -= 1;
            if r.count == 0 {
                list.remove(i);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_emoji_are_the_same_by_id() {
        assert!(same("<:parrot:1>", "<:bird:1>"));
        assert!(!same("<:parrot:1>", "<:parrot:2>"));
        assert!(same("👍", "👍"));
        assert!(!same("👍", "👎"));
        assert_eq!(key("<:parrot:1> "), Key::Standard("<:parrot:1> "), "only a whole token is one");
    }

    #[test]
    fn changes_fold_in() {
        let mut list = Vec::new();
        apply(&mut list, "👍", "a", true, Some("me"));
        apply(&mut list, "<:parrot:1>", "b", true, Some("me"));
        apply(&mut list, "👍", "b", true, Some("me"));
        apply(&mut list, "👍", "b", true, Some("me"));
        assert_eq!(list[0], Reaction { emoji: "👍".into(), count: 2, uids: vec!["a".into(), "b".into()] });
        apply(&mut list, "<:bird:1>", "a", true, Some("me"));
        assert_eq!(list[1].emoji, "<:bird:1>", "renamed since");
        assert_eq!(list[1].count, 2);

        apply(&mut list, "👍", "a", false, Some("me"));
        apply(&mut list, "👍", "a", false, Some("me"));
        assert_eq!(list[0].count, 1);
        apply(&mut list, "👍", "b", false, Some("me"));
        assert_eq!(list.len(), 1, "the last one out takes the emoji away");
        apply(&mut list, "👎", "b", false, Some("me"));
        assert_eq!(list.len(), 1);
    }

    #[test]
    fn past_the_listed_only_the_count_grows_but_you_are_always_named() {
        let mut list = Vec::new();
        for i in 0..MAX_LISTED + 3 {
            apply(&mut list, "🔥", &format!("u{i}"), true, Some("me"));
        }
        assert_eq!((list[0].count as usize, list[0].uids.len()), (MAX_LISTED + 3, MAX_LISTED));
        apply(&mut list, "🔥", "me", true, Some("me"));
        assert!(list[0].by("me"));
        // Someone unlisted leaves: the count drops, the names stay.
        apply(&mut list, "🔥", "u12", false, Some("me"));
        assert_eq!((list[0].count as usize, list[0].uids.len()), (MAX_LISTED + 3, MAX_LISTED + 1));
        // Taking back yours when you aren't listed is stale, so it's left out.
        let mut other = vec![Reaction { emoji: "🔥".into(), count: 3, uids: vec!["a".into()] }];
        apply(&mut other, "🔥", "me", false, Some("me"));
        assert_eq!(other[0].count, 3);
    }
}
