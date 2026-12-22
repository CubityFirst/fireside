//! The journal beside each conversation file: what happened to the conversation since the file
//! was last written, one JSON value per line.
//!
//! Rewriting a conversation for every message that arrives costs as much as the conversation is
//! long, each time, and someone else decides how often. So an arriving message is appended here
//! instead, which costs only its own size, and so is your reading it (the app marks an open
//! conversation read as each message comes in). The journal is folded into the conversation file
//! the next time that is written (see `write_conversation`), and whenever the conversations are
//! loaded.
//!
//! A line cut short by a crash is skipped when reading: the message on it was never
//! acknowledged, so its server sends it again.

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::{DmMessage, MessageFile};
use crate::fs;

/// Something that happened to a conversation.
pub(super) enum Entry {
    /// A message arrived.
    Message(DmMessage),
    /// You read everything there was.
    Read,
}

/// One line of the file.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Line {
    Message(Box<MessageFile>),
    Read,
}

/// The journal of the conversation stored at `conversation`.
fn path(conversation: &Path) -> PathBuf {
    conversation.with_extension("journal")
}

fn append(conversation: &Path, lines: impl Iterator<Item = Line>) -> io::Result<u64> {
    let mut text = String::new();
    for line in lines {
        text.push_str(&serde_json::to_string(&line).map_err(io::Error::other)?);
        text.push('\n');
    }
    fs::append(&path(conversation), text.as_bytes())
}

/// Adds messages that arrived. Returns the journal's length afterwards, in bytes.
pub(super) fn append_messages(conversation: &Path, messages: &[DmMessage]) -> io::Result<u64> {
    append(conversation, messages.iter().map(|m| Line::Message(Box::new(MessageFile::of(m)))))
}

/// Adds that everything so far has been read.
pub(super) fn append_read(conversation: &Path) -> io::Result<u64> {
    append(conversation, std::iter::once(Line::Read))
}

/// What the journal holds, oldest first, or `None` if there is no journal.
pub(super) fn read(conversation: &Path) -> Option<Vec<Entry>> {
    let path = path(conversation);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) => {
            if e.kind() != io::ErrorKind::NotFound {
                tracing::warn!("reading {}: {e}", path.display());
            }
            return None;
        }
    };
    let text = String::from_utf8_lossy(&bytes);
    let entries = text.lines().filter_map(|line| {
        let entry = match serde_json::from_str::<Line>(line) {
            Ok(Line::Message(message)) => message.into_message().map(Entry::Message),
            Ok(Line::Read) => Some(Entry::Read),
            Err(_) => None,
        };
        if entry.is_none() && !line.is_empty() {
            tracing::warn!("skipping an unreadable line in {}", path.display());
        }
        entry
    });
    Some(entries.collect())
}

/// Removes the journal, once the conversation file holds everything in it.
pub(super) fn remove(conversation: &Path) {
    let path = path(conversation);
    match fs::remove_file(&path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => tracing::warn!("removing {}: {e}", path.display()),
        _ => {}
    }
}
