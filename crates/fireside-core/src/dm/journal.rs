//! The journal beside each conversation file: what happened to the conversation since the file
//! was last written, one JSON value per line.
//!
//! Rewriting a conversation for every message that arrives costs as much as the conversation is
//! long, each time, and someone else decides how often. So an arriving message is appended here
//! instead, which costs only its own size, and so is your reading it (the app marks an open
//! conversation read as each message comes in). The journal is folded into the conversation file
//! the next time that is written (see `Dms::write`), and whenever the conversations are
//! loaded.
//!
//! A line cut short by a crash is skipped when reading: the message on it was never
//! acknowledged, so its server sends it again. A journal with any other line that can't be read is
//! set aside instead of removed.
//!
//! What you send, and which servers have stored it, goes in a second file (`<uid hex>.sent`).
//! Versions from before it existed skip lines of the journal they don't know, fold the rest and
//! delete it, so there those would be lost. The second file they leave alone: what's in it is
//! missing from the conversation while such a version runs, and back in its place afterwards.

use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use super::{DmMessage, MessageFile, MessageId};
use crate::{ServerId, fs};

/// Something that happened to a conversation.
pub(super) enum Entry {
    /// A message arrived.
    Message(DmMessage),
    /// You read everything there was.
    Read,
}

/// What one of the two files holds, oldest first.
pub(super) struct Journal<T> {
    pub entries: Vec<T>,
    /// There are lines in it that can't be read, besides a last one cut short.
    pub damaged: bool,
    /// How long it is, in bytes.
    pub len: u64,
}

/// One line of the file.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Line {
    Message(Box<MessageFile>),
    Read,
}

/// One line of the second file: something you did.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Sent {
    /// You sent this, right after the message with the id `after`, or as the first one.
    Message { after: Option<String>, message: Box<MessageFile> },
    /// A server stored it.
    Stored { id: String, server: ServerId },
}

impl Sent {
    pub fn message(after: Option<MessageId>, message: &DmMessage) -> Self {
        Self::Message { after: after.map(hex::encode), message: Box::new(MessageFile::of(message)) }
    }

    pub fn stored(id: MessageId, server: ServerId) -> Self {
        Self::Stored { id: hex::encode(id), server }
    }
}

/// The journal of the conversation stored at `conversation`.
pub(super) fn path(conversation: &Path) -> PathBuf {
    conversation.with_extension("journal")
}

/// The file with what you did in it.
pub(super) fn sent_path(conversation: &Path) -> PathBuf {
    conversation.with_extension("sent")
}

/// Adds lines to one of the files. Returns where in it they are.
fn append(path: &Path, lines: impl Iterator<Item = impl Serialize>) -> io::Result<Range<u64>> {
    // Ends any line that a crash cut short, which would take the first of these with it.
    let mut text = String::from("\n");
    for line in lines {
        text.push_str(&serde_json::to_string(&line).map_err(io::Error::other)?);
        text.push('\n');
    }
    let len = fs::append(path, text.as_bytes())?;
    Ok(len.saturating_sub(text.len() as u64)..len)
}

/// Adds something you did. Returns where in the file it is.
pub(super) fn append_sent(conversation: &Path, sent: &Sent) -> io::Result<Range<u64>> {
    append(&sent_path(conversation), std::iter::once(sent))
}

/// Adds messages that arrived. Returns where in the journal they are.
pub(super) fn append_messages(conversation: &Path, messages: &[DmMessage]) -> io::Result<Range<u64>> {
    append(&path(conversation), messages.iter().map(|m| Line::Message(Box::new(MessageFile::of(m)))))
}

/// Adds that everything so far has been read.
pub(super) fn append_read(conversation: &Path) -> io::Result<Range<u64>> {
    append(&path(conversation), std::iter::once(Line::Read))
}

pub(super) fn exists(conversation: &Path) -> bool {
    fs::is_file(&path(conversation)) || fs::is_file(&sent_path(conversation))
}

/// Moves both files out of the way, as one of them can't be read. Fine if there is none.
pub(super) fn set_aside(conversation: &Path) -> io::Result<()> {
    crate::notifications::set_aside(&path(conversation))?;
    crate::notifications::set_aside(&sent_path(conversation))
}

/// The journal, or `None` if there is none.
pub(super) fn read(conversation: &Path) -> io::Result<Option<Journal<Entry>>> {
    read_lines(&path(conversation), |line| match line {
        Line::Message(message) => message.into_message().map(Entry::Message),
        Line::Read => Some(Entry::Read),
    })
}

/// What you did since the conversation was last written, or `None` if there's no such file.
pub(super) fn read_sent(conversation: &Path) -> io::Result<Option<Journal<Sent>>> {
    read_lines(&sent_path(conversation), Some)
}

fn read_lines<L: DeserializeOwned, T>(path: &Path, entry: impl Fn(L) -> Option<T>) -> io::Result<Option<Journal<T>>> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut journal = Journal { entries: Vec::new(), damaged: false, len: bytes.len() as u64 };
    for line in String::from_utf8_lossy(&bytes).split_inclusive('\n') {
        // A power cut can leave zeros where the end of the file should be.
        let text = line.trim_end().trim_matches('\0');
        let entry = serde_json::from_str(text).ok().and_then(&entry);
        if entry.is_none() && !text.is_empty() {
            tracing::warn!("skipping an unreadable line in {}", path.display());
            journal.damaged |= line.ends_with('\n');
        }
        journal.entries.extend(entry);
    }
    Ok(Some(journal))
}

/// Removes the two files, once the conversation file holds everything in them that can be read.
/// One where that isn't all of it is set aside instead.
#[cfg(web)]
pub(super) fn remove(conversation: &Path) {
    remove_one(&path(conversation), read(conversation).map(|j| j.map(|j| j.damaged)));
}

/// Removes the two files, once the conversation file holds everything in them that can be read:
/// that is, if they're still as long as when they were read or added to. One where that isn't all
/// of it is set aside instead.
#[cfg(not(web))]
pub(super) fn remove(conversation: &Path, journal: u64, sent: u64) {
    let (path, sent_path) = (path(conversation), sent_path(conversation));
    if journal > 0 && fs::len(&path) == journal {
        remove_one(&path, read(conversation).map(|j| j.map(|j| j.damaged)));
    }
    if sent > 0 && fs::len(&sent_path) == sent {
        remove_one(&sent_path, read_sent(conversation).map(|j| j.map(|j| j.damaged)));
    }
}

fn remove_one(path: &Path, damaged: io::Result<Option<bool>>) {
    let removed = match damaged {
        Ok(None) => Ok(()),
        Ok(Some(false)) => fs::remove_file(path),
        _ => crate::notifications::set_aside(path),
    };
    if let Err(e) = removed {
        tracing::warn!("removing {}: {e}", path.display());
    }
}
