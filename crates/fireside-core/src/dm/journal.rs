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
//! acknowledged, so its server sends it again. A journal with any other line that can't be read is
//! set aside instead of removed.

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

/// What a journal holds, oldest first.
pub(super) struct Journal {
    pub entries: Vec<Entry>,
    /// There are lines in it that can't be read, besides a last one cut short.
    pub damaged: bool,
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
    // Ends any line that a crash cut short, which would take the first of these with it.
    let mut text = String::from("\n");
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

pub(super) fn exists(conversation: &Path) -> bool {
    fs::is_file(&path(conversation))
}

/// Moves a journal that can't be read out of the way. Fine if there is none.
pub(super) fn set_aside(conversation: &Path) -> io::Result<()> {
    crate::notifications::set_aside(&path(conversation))
}

/// The journal, or `None` if there is none.
pub(super) fn read(conversation: &Path) -> io::Result<Option<Journal>> {
    let path = path(conversation);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut journal = Journal { entries: Vec::new(), damaged: false };
    for line in String::from_utf8_lossy(&bytes).split_inclusive('\n') {
        let entry = match serde_json::from_str::<Line>(line) {
            Ok(Line::Message(message)) => message.into_message().map(Entry::Message),
            Ok(Line::Read) => Some(Entry::Read),
            Err(_) => None,
        };
        if entry.is_none() && !line.trim().is_empty() {
            tracing::warn!("skipping an unreadable line in {}", path.display());
            journal.damaged |= line.ends_with('\n');
        }
        journal.entries.extend(entry);
    }
    Ok(Some(journal))
}

/// Removes the journal, once the conversation file holds everything in it that can be read. If
/// that isn't all of it, it's set aside instead.
pub(super) fn remove(conversation: &Path) {
    let removed = match read(conversation) {
        Ok(None) => Ok(()),
        Ok(Some(journal)) if !journal.damaged => fs::remove_file(&path(conversation)),
        _ => set_aside(conversation),
    };
    if let Err(e) = removed {
        tracing::warn!("removing {}: {e}", path(conversation).display());
    }
}
