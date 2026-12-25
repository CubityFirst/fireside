//! AutoMod: a server's list of words and phrases that hold a message back until a moderator has
//! looked at it.
//!
//! - **What's checked** is the text of messages in channels, sent now or scheduled, from people
//!   without `DELETE_MESSAGES`. An edit can't put a listed word into a message. Webhooks and apps
//!   aren't checked, and direct messages can't be: they're encrypted.
//! - **A held message** has its id and time from when it was sent, but isn't in the channel: no
//!   history, search or count has it. Its author and the moderators hear of it with
//!   [`crate::ServerMsg::MessageHeld`]. Moderators are the people with `DELETE_MESSAGES`, in the
//!   channels they can see.
//! - **Approved** ([`crate::ClientMsg::ReviewHeld`]), it's sent to everyone as a
//!   [`crate::ServerMsg::Text`] with that id and time, so it belongs among older messages: put it
//!   in its place by id. Declined, it's deleted.
//! - **The list** is for people with `EDIT_SERVER`, who change it with
//!   [`crate::AdminAction::ChangeAutomodWords`]. A word matches whole words in any case. A `*` at
//!   its start or end lets it match part of one: `bad*` also holds "badly".

use serde::{Deserialize, Serialize};

use crate::{ChannelId, MessageId, TextMessage};

/// The first protocol version with AutoMod.
pub const SINCE: u32 = 58;
/// Most words and phrases on a server's list.
pub const MAX_WORDS: usize = 500;
/// Longest word or phrase, in characters.
pub const MAX_WORD_CHARS: usize = 60;
/// Most messages one person can have waiting. More are refused.
pub const MAX_HELD_EACH: usize = 10;
/// Most messages waiting on a server. More are refused. Few enough for a list of them all to fit in a
/// [`crate::MAX_FRAME`].
pub const MAX_HELD: usize = 100;

/// A message waiting for a moderator.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct HeldMessage {
    /// As it will be sent if it's approved.
    pub message: TextMessage,
    /// The words on the list it has. Only moderators are told; its author gets none.
    #[serde(default)]
    pub words: Vec<String>,
}

/// What became of a held message.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeldOutcome {
    /// It's in the channel now. The message itself follows.
    Approved,
    Declined,
    /// Its author took it back, or was banned.
    Removed,
    /// Something a newer server knows.
    #[serde(other)]
    Unknown,
}

/// A held message that isn't waiting any more.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct HeldReview {
    pub channel: ChannelId,
    pub message: MessageId,
    pub author_uid: String,
    pub outcome: HeldOutcome,
}

/// `text` as it's compared: small letters, each run of spaces as one, and without characters that
/// don't show.
pub fn fold(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars().filter(|c| !invisible(*c)) {
        if !c.is_whitespace() {
            out.extend(c.to_lowercase());
        } else if !out.ends_with(' ') {
            out.push(' ');
        }
    }
    out
}

fn invisible(c: char) -> bool {
    matches!(c,
        '\u{ad}' | '\u{34f}' | '\u{61c}' | '\u{180b}'..='\u{180e}' | '\u{200b}'..='\u{200f}'
        | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{fe00}'..='\u{fe0f}' | '\u{feff}')
}

/// A word or phrase as it goes on the list, or why it can't.
pub fn clean_word(word: &str) -> Result<String, &'static str> {
    let word = fold(word).trim().to_owned();
    let inner = word.strip_prefix('*').unwrap_or(&word);
    let inner = inner.strip_suffix('*').unwrap_or(inner);
    if inner.trim().is_empty() {
        return Err("type a word or phrase");
    }
    if inner != inner.trim() {
        return Err("put the * right next to the word");
    }
    if inner.contains('*') {
        return Err("a * can only be at the start or end");
    }
    if word.chars().any(char::is_control) {
        return Err("that has a character that can't be typed");
    }
    if word.chars().count() > MAX_WORD_CHARS {
        return Err("that's too long");
    }
    Ok(word)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_are_tidied() {
        assert_eq!(clean_word("  Two \n Words "), Ok("two words".to_owned()));
        assert_eq!(clean_word("sp\u{200b}am"), Ok("spam".to_owned()));
        for kept in ["bad*", "*bad", "*bad*", "$$$", "ÄRGER"] {
            assert_eq!(clean_word(kept), Ok(kept.to_lowercase()));
        }
    }

    #[test]
    fn what_cant_be_on_the_list_is_refused() {
        for refused in ["", "  ", "*", "**", "***", "* *", "b*d", "bad *", "bad**", "a\u{7}b"] {
            assert!(clean_word(refused).is_err(), "{refused:?}");
        }
        assert!(clean_word(&"x".repeat(MAX_WORD_CHARS)).is_ok());
        assert!(clean_word(&"x".repeat(MAX_WORD_CHARS + 1)).is_err());
    }

    #[test]
    fn an_outcome_from_a_newer_server_can_be_read() {
        let mut bytes = Vec::new();
        ciborium::into_writer("Escalated", &mut bytes).unwrap();
        assert_eq!(ciborium::from_reader::<HeldOutcome, _>(&bytes[..]).unwrap(), HeldOutcome::Unknown);
    }
}
