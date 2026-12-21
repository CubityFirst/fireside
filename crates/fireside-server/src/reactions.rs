//! Reactions on the server (see [`fireside_proto::reaction`]): which emoji may be used, how they're
//! stored, and how often one session may change them.
//!
//! A reaction is stored under a key: a standard emoji as its fully qualified self, one of the
//! server's own as its id in decimal (no standard emoji is only digits). Clients are sent the
//! standard ones as they are and the server's own as a [token](fireside_proto::emoji::token) with
//! its current name, or the name it had when it was used if it has since been deleted.

use std::time::Instant;

use fireside_proto::reaction::{self, Key};
use fireside_proto::{CustomEmoji, EmojiId};

/// Changes a session may make in a burst before it's slowed to [`REFILL_PER_SEC`].
const BURST: f64 = 10.0;
const REFILL_PER_SEC: f64 = 3.0;

/// The storage key of a reaction's emoji, and for one of the server's own its name now. `None`
/// unless it's a standard emoji or, when `adding`, one of `list`. A deleted one of the server's own
/// may still be taken back.
pub fn key(emoji: &str, list: &[CustomEmoji], adding: bool) -> Option<(String, Option<String>)> {
    match reaction::key(emoji) {
        Key::Server(id) => match list.iter().find(|e| e.id == id) {
            Some(e) => Some((id.to_string(), Some(e.name.clone()))),
            None => (!adding).then(|| (id.to_string(), None)),
        },
        Key::Standard(text) => {
            let e = emojis::get(text)?;
            // Never the same as a server emoji's key.
            let text = e.as_str();
            (!text.bytes().all(|b| b.is_ascii_digit())).then(|| (text.to_owned(), None))
        }
    }
}

/// How a stored reaction is sent to clients: a standard emoji as itself, one of the server's own
/// as its token, named as it's called now if it still exists, else `name` (what it was called).
pub fn emoji(key: &str, name: Option<&str>, list: &[CustomEmoji]) -> String {
    let Some(id) = server_id(key) else { return key.to_owned() };
    let name = list.iter().find(|e| e.id == id).map(|e| e.name.as_str()).or(name).unwrap_or("emoji");
    format!("<:{name}:{id}>")
}

fn server_id(key: &str) -> Option<EmojiId> {
    if key.bytes().all(|b| b.is_ascii_digit()) { key.parse().ok() } else { None }
}

/// Per-session token bucket for reacting. Separate from the flood limit on messages, so clicking
/// through reactions doesn't hold up what you're writing.
pub struct Limiter {
    tokens: f64,
    last: Instant,
}

impl Default for Limiter {
    fn default() -> Self {
        Self { tokens: BURST, last: Instant::now() }
    }
}

impl Limiter {
    /// Takes a token if there is one.
    pub fn take(&mut self, now: Instant) -> bool {
        let elapsed = now.saturating_duration_since(self.last).as_secs_f64();
        self.last = now;
        self.tokens = (self.tokens + elapsed * REFILL_PER_SEC).min(BURST);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parrot() -> CustomEmoji {
        CustomEmoji { id: 7, name: "parrot".into(), image: [0; 32] }
    }

    #[test]
    fn only_emoji_are_reactions() {
        let list = [parrot()];
        assert_eq!(key("👍", &list, true), Some(("👍".into(), None)));
        assert_eq!(key("👍🏽", &list, true), Some(("👍🏽".into(), None)), "skin tones are their own");
        // Spelled without the variation selector, it's the same reaction as with it.
        assert_eq!(key("\u{2764}", &list, true), key("\u{2764}\u{fe0f}", &list, true));
        assert_eq!(key("\u{2764}", &list, true).unwrap().0, "\u{2764}\u{fe0f}");
        for no in ["", "lol", "1", "👍👍", "👍 ", "<:parrot:8>"] {
            assert_eq!(key(no, &list, true), None, "{no:?}");
        }
        assert_eq!(key("<:anything:7>", &list, true), Some(("7".into(), Some("parrot".into()))));
        assert_eq!(key("<:gone:8>", &list, false), Some(("8".into(), None)), "a deleted one can be taken back");
    }

    #[test]
    fn server_emoji_go_out_with_their_name_now() {
        let list = [parrot()];
        assert_eq!(emoji("👍", None, &list), "👍");
        assert_eq!(emoji("7", Some("old_name"), &list), "<:parrot:7>");
        assert_eq!(emoji("8", Some("gone"), &list), "<:gone:8>");
    }

    #[test]
    fn reacting_is_rate_limited() {
        let mut limiter = Limiter::default();
        let now = Instant::now();
        assert!((0..BURST as usize).all(|_| limiter.take(now)));
        assert!(!limiter.take(now));
        assert!(limiter.take(now + std::time::Duration::from_millis(400)));
    }
}
