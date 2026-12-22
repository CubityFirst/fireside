//! Searching a server's messages, and opening one wherever it is in a channel's history.
//!
//! [`ClientMsg::SearchMessages`](crate::ClientMsg::SearchMessages) searches the text channels the
//! asker can see (never direct messages, which servers can't read) and is answered with a page of
//! [`ServerMsg::SearchResults`](crate::ServerMsg::SearchResults), newest first, or
//! [`ServerMsg::SearchFailed`](crate::ServerMsg::SearchFailed). A channel the asker can't see is as
//! good as one that doesn't exist: nothing says there was something to find in it.
//!
//! What's typed is plain text, not a query language: every word has to be in the message, in any
//! order, each matching the start of a word there (`raid` finds "raids"). Words in double quotes
//! are a phrase, matched whole. See [`terms`].
//!
//! [`ClientMsg::FetchHistoryAround`](crate::ClientMsg::FetchHistoryAround) fetches the messages on
//! either side of one, so a result (or a link to a message) opens without paging through
//! everything since.

use serde::{Deserialize, Serialize};

use crate::ChannelId;

/// First version with [`ClientMsg::SearchMessages`](crate::ClientMsg::SearchMessages) and
/// [`ClientMsg::FetchHistoryAround`](crate::ClientMsg::FetchHistoryAround).
pub const SEARCH_SINCE: u32 = 29;
/// Longest [`SearchQuery::text`], in bytes.
pub const MAX_SEARCH_LEN: usize = 256;
/// Most words and phrases one search can have.
pub const MAX_SEARCH_TERMS: usize = 16;
/// Most messages in one page of results.
pub const SEARCH_PAGE: usize = 25;

/// What to look for. Everything given has to match.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
pub struct SearchQuery {
    /// Words the message has (see [`terms`]). May be empty if `author` is given.
    #[serde(default)]
    pub text: String,
    /// Only this channel.
    #[serde(default)]
    pub channel: Option<ChannelId>,
    /// Only messages from this identity (a UID).
    #[serde(default)]
    pub author: Option<String>,
    /// Only messages sent at or after this (Unix seconds).
    #[serde(default)]
    pub since: Option<i64>,
    /// Only messages sent before this (Unix seconds).
    #[serde(default)]
    pub until: Option<i64>,
}

impl SearchQuery {
    /// The query's words and phrases, or why it can't be searched for. Clients check before
    /// asking; the server checks again.
    pub fn check(&self) -> Result<Vec<Term>, &'static str> {
        if self.text.len() > MAX_SEARCH_LEN {
            return Err("That's too much to search for. Try fewer words.");
        }
        let terms = terms(&self.text);
        if terms.len() > MAX_SEARCH_TERMS {
            return Err("That's too much to search for. Try fewer words.");
        }
        if terms.is_empty() && !self.text.trim().is_empty() {
            return Err("Search for a word with letters or numbers in it.");
        }
        if terms.is_empty() && self.author.is_none() {
            return Err("Type something to search for, or choose who it's from.");
        }
        if let (Some(since), Some(until)) = (self.since, self.until)
            && since >= until
        {
            return Err("The first date has to be before the last one.");
        }
        Ok(terms)
    }
}

/// One thing a message has to contain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Term {
    pub text: String,
    /// It was in double quotes: matched as whole words in that order, rather than as the start of
    /// a word.
    pub phrase: bool,
}

/// Splits what was typed into words and `"quoted phrases"` (an unclosed quote runs to the end).
/// Anything without a letter or number in it is dropped: there's nothing in it to look up.
pub fn terms(text: &str) -> Vec<Term> {
    let mut out = Vec::new();
    // Odd pieces are inside quotes.
    for (i, piece) in text.split('"').enumerate() {
        let mut push = |words: String, phrase| {
            if words.chars().any(char::is_alphanumeric) {
                out.push(Term { text: words, phrase });
            }
        };
        let words = piece.split(|c: char| c.is_whitespace() || c.is_control()).filter(|w| !w.is_empty());
        if i % 2 == 1 {
            push(words.collect::<Vec<_>>().join(" "), true);
        } else {
            words.for_each(|w| push(w.to_owned(), false));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str) -> Vec<(String, bool)> {
        terms(text).into_iter().map(|t| (t.text, t.phrase)).collect()
    }

    fn word(text: &str) -> (String, bool) {
        (text.into(), false)
    }

    fn phrase(text: &str) -> (String, bool) {
        (text.into(), true)
    }

    #[test]
    fn words_and_phrases() {
        assert_eq!(read("  raid\ttonight "), [word("raid"), word("tonight")]);
        assert_eq!(read(r#"bring "level  24" snacks"#), [word("bring"), phrase("level 24"), word("snacks")]);
        assert_eq!(read(r#"say "to the end"#), [word("say"), phrase("to the end")]);
        assert_eq!(read(r#""" "!!" -- 🔥 *"#), []);
        assert_eq!(read("nul\0byte"), [word("nul"), word("byte")]);
        // Query syntax is just text.
        assert_eq!(read("a OR b*"), [word("a"), word("OR"), word("b*")]);
    }

    #[test]
    fn queries_are_checked() {
        let text = |text: &str| SearchQuery { text: text.into(), ..Default::default() };
        assert_eq!(text("raid").check().unwrap().len(), 1);
        assert!(text("").check().is_err());
        assert!(text("!!!").check().is_err());
        assert!(text(&"x".repeat(MAX_SEARCH_LEN + 1)).check().is_err());
        assert!(text(&"x ".repeat(MAX_SEARCH_TERMS + 1)).check().is_err());
        // Someone's messages, whatever they say.
        let author = SearchQuery { author: Some("uid".into()), ..Default::default() };
        assert_eq!(author.check(), Ok(vec![]));
        assert!(SearchQuery { text: "!!!".into(), ..author.clone() }.check().is_err());
        assert!(SearchQuery { since: Some(5), until: Some(5), ..author.clone() }.check().is_err());
        assert!(SearchQuery { since: Some(5), until: Some(6), ..author }.check().is_ok());
    }
}
