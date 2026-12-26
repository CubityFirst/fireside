//! Direct messages: end-to-end encrypted, stored and forwarded by the servers both people use,
//! and kept on this machine.
//!
//! - **Keys.** A peer's key comes from the server (in `UserInfo` or alongside a delivered DM)
//!   and is used only if it hashes to their UID, so a server can't substitute its own.
//! - **Sending.** A message goes to every connected server where the peer is online or has been
//!   seen before, as the same sealed blob. Until at least one server confirms it's stored, it
//!   stays queued here and goes out when a shared server connects. A confirmation is only that
//!   server's word (it could drop the message), so it settles nothing for the peer's other
//!   servers: each is still offered the message until it has stored it too.
//! - **Receiving.** Each delivered DM is decrypted, written to disk, and only then acknowledged,
//!   so the server can delete it. The same message can arrive through several servers; the
//!   random envelope id keeps just one copy.
//! - **On disk** (`<data dir>/dms/<uid hex>.toml`): plaintext. Encrypting it with a key derived
//!   from the identity wouldn't protect anything, because the identity file sits in the same
//!   directory; keeping it safe at rest is the job of the OS account and disk encryption. A file
//!   that can't be read is never written over or deleted: it's tried again, and set aside once
//!   something has to be written in its place.
//! - **What a sender can make this machine do.** An arriving message, and your reading it, is
//!   appended to a journal next to the conversation file (`<uid hex>.journal`) rather than
//!   rewriting the file, so it costs its own size and no more. What you send goes in a file like
//!   it (`<uid hex>.sent`) once the conversation is long. One person can add messages only
//!   so fast (a burst of `INTAKE_BURST`, then `INTAKE_PER_SEC`), and what they've sent since
//!   your last message to them is kept only up to `UNANSWERED_BUDGET`, oldest dropped first.

mod journal;

use std::collections::hash_map::Entry;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::io;
#[cfg(not(web))]
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context;
use fireside_identity::dm::{Sealed, verify_key};
use fireside_identity::{Identity, Uid};
use fireside_proto::attachment::{strip_stand_in, with_stand_in};
use fireside_proto::dm::{DmAttachment, DmEnvelope, DmPreview, DmReply, MAX_DM_ACKS};
use fireside_proto::{
    AttachmentId, ClientMsg, Dm, DmRejectReason, ImageHash, MAX_TEXT_LEN, SealedDm, ServerInfo, ServerMsg, SessionId,
    UserInfo, image,
};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc::UnboundedSender;

use crate::images::Images;
use crate::rt::Instant;
use crate::{Event, ServerId, Shared, Sink};

/// How often queued messages are offered again to servers that refused them for a while (rate
/// limit, full inbox).
const RETRY_EVERY: Duration = Duration::from_secs(60);
/// The most that what one person has sent since your last message to them may take up here, by
/// [`cost`]. Past it, the oldest of those messages are dropped: a flood pushes out only itself,
/// never anything from before you last wrote. Browsers get a few megabytes for everything.
const UNANSWERED_BUDGET: usize = if cfg!(web) { 64 * 1024 } else { 1024 * 1024 };
/// What a message is counted as taking up besides its text, so empty ones aren't free.
const MESSAGE_OVERHEAD: usize = 128;
/// Messages one person can add in a burst: more than the servers they share with you would
/// hand over at once after a long absence.
const INTAKE_BURST: f64 = 400.0;
/// Messages per second one person can add after that. A server passes on one a second.
const INTAKE_PER_SEC: f64 = 2.0;
/// The journal is folded into the conversation file once it's this long (see [`fold_at`]).
const JOURNAL_FOLD_AT: usize = 64 * 1024;
/// What you send is written beside the conversation file from this [`cost`] of the conversation on.
/// A shorter one is written whole each time: that's quick, and older versions of the app don't
/// know the other file (see [`journal`]). So does a browser with any, as it would have to write all
/// of the other file again too.
const SENT_FROM: usize = 64 * 1024;
/// What you sent is folded into the conversation file once you've sent nothing for this long...
#[cfg(not(web))]
const FOLD_AFTER: Duration = Duration::from_secs(30);
/// ...or once it has waited this long.
#[cfg(not(web))]
const FOLD_WITHIN: Duration = Duration::from_secs(5 * 60);

pub type MessageId = [u8; 16];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DmMessage {
    pub id: MessageId,
    pub outgoing: bool,
    /// The sender's clock, Unix seconds.
    pub sent_at: i64,
    pub body: String,
    /// Outgoing only: servers (bookmark ids) that say they've stored it for the peer. That's their
    /// word, not proof the peer has it. Empty means it's still queued on this machine.
    pub stored_on: Vec<ServerId>,
    /// The message this one answers, with the preview its sender saw.
    pub reply: Option<DmReply>,
    /// Files on it, with the keys to open them.
    pub attachments: Vec<DmAttachment>,
    /// Outgoing only: the servers its files were left with. The message goes only to those.
    pub files_on: Vec<ServerId>,
}

impl DmMessage {
    pub fn queued(&self) -> bool {
        self.outgoing && self.stored_on.is_empty()
    }

    /// Its files are gone from every server before any took the message, so it can't be
    /// delivered: they have to be sent again.
    pub fn files_lost(&self) -> bool {
        self.queued() && !self.attachments.is_empty() && self.files_on.is_empty()
    }
}

/// Someone you have a conversation with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Contact {
    pub uid: String,
    /// Their identity key, checked against `uid`.
    pub public_key: [u8; 32],
    /// As last seen on any server.
    pub nickname: String,
    pub avatar: Option<ImageHash>,
    /// Servers (bookmark ids) where they've been seen, so we know where to send.
    pub seen_on: BTreeSet<ServerId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conversation {
    pub contact: Contact,
    /// In the order they arrived here.
    pub messages: Vec<DmMessage>,
    pub unread: u32,
}

impl Conversation {
    /// For sorting the conversation list: newest activity first.
    pub fn last_sent_at(&self) -> i64 {
        self.messages.last().map_or(0, |m| m.sent_at)
    }

    pub fn has_queued(&self) -> bool {
        self.messages.iter().any(DmMessage::queued)
    }

    /// Brings a copy of the conversation up to date.
    pub fn apply(&mut self, change: Change) {
        match change {
            Change::Added { messages, unread } => {
                self.messages.extend(messages);
                self.unread = unread;
            }
            Change::Stored { id, server } => {
                // Most likely one of the last.
                if let Some(m) = self.messages.iter_mut().rfind(|m| m.id == id) {
                    m.stored_on.push(server);
                }
            }
            Change::Read => self.unread = 0,
        }
    }
}

/// The small things that happen to a conversation all the time, so that telling the UI doesn't take
/// a copy of all its messages.
#[derive(Debug, Clone)]
pub enum Change {
    /// These came after the rest. `unread` is how many there are now.
    Added { messages: Vec<DmMessage>, unread: u32 },
    /// A server says it has stored this one.
    Stored { id: MessageId, server: ServerId },
    /// You've read it.
    Read,
}

#[derive(Debug, Clone)]
pub enum DmCommand {
    /// Starts (or shows) a conversation with someone currently on `server`. Answered with
    /// [`DmEvent::Opened`].
    Open { server: ServerId, uid: String },
    /// Sends a message, or queues it if no shared server is connected. `reply` answers an
    /// earlier message in the conversation.
    Send { peer: String, body: String, reply: Option<MessageId> },
    /// You've read the conversation.
    MarkRead { peer: String },
}

#[derive(Debug, Clone)]
pub enum DmEvent {
    /// A conversation changed (at startup: exists). Replaces any copy the UI has.
    Conversation(Box<Conversation>),
    /// Only this happened to a conversation the UI has, and it's saved. Changes come in order.
    Changed { peer: String, change: Change },
    /// Peers reachable right now through at least one connected server.
    Reachable(BTreeSet<String>),
    /// [`DmCommand::Open`] worked; show this conversation.
    Opened(String),
    /// A server refused a message that's still queued, or something else went wrong.
    Problem { peer: String, server: Option<ServerId>, message: String },
    /// The conversation couldn't be written to disk. The next [`DmEvent::Conversation`] without
    /// this after it means it was.
    NotSaved { peer: String, reason: String },
    /// Something to tell the person whatever they have open.
    Notice(String),
}

// ---------------------------------------------------------------------------------------------
// Files

#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
struct ConversationFile {
    uid: String,
    public_key: String,
    nickname: String,
    avatar: Option<String>,
    seen_on: Vec<ServerId>,
    unread: u32,
    #[serde(rename = "message")]
    messages: Vec<MessageFile>,
}

#[derive(Serialize, Deserialize)]
struct MessageFile {
    id: String,
    outgoing: bool,
    sent_at: i64,
    body: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    stored_on: Vec<ServerId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    files_on: Vec<ServerId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reply: Option<ReplyFile>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    attachments: Vec<AttachmentFile>,
}

/// A file on a message. Its key is kept like the text it came with (see the module docs).
#[derive(Serialize, Deserialize)]
struct AttachmentFile {
    id: String,
    key: String,
    name: String,
    media_type: String,
    size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    preview: Option<PreviewFile>,
}

/// The preview of a file on a message, kept as the file is.
#[derive(Serialize, Deserialize)]
struct PreviewFile {
    id: String,
    key: String,
    size: u64,
}

impl PreviewFile {
    fn of(p: &DmPreview) -> Self {
        Self { id: p.id.to_hex(), key: hex::encode(p.key), size: p.size }
    }

    fn into_preview(self) -> Option<DmPreview> {
        Some(DmPreview {
            id: AttachmentId(hex::decode(&self.id).ok()?.try_into().ok()?),
            key: hex::decode(&self.key).ok()?.try_into().ok()?,
            size: self.size,
        })
    }
}

impl AttachmentFile {
    fn of(a: &DmAttachment) -> Self {
        Self {
            id: a.id.to_hex(),
            key: hex::encode(a.key),
            name: a.name.clone(),
            media_type: a.media_type.clone(),
            size: a.size,
            preview: a.preview.as_ref().map(PreviewFile::of),
        }
    }

    fn into_attachment(self) -> Option<DmAttachment> {
        Some(DmAttachment {
            id: AttachmentId(hex::decode(&self.id).ok()?.try_into().ok()?),
            key: hex::decode(&self.key).ok()?.try_into().ok()?,
            name: self.name,
            media_type: self.media_type,
            size: self.size,
            preview: self.preview.and_then(PreviewFile::into_preview),
        })
    }
}

#[derive(Serialize, Deserialize)]
struct ReplyFile {
    id: String,
    author_uid: String,
    snippet: String,
    #[serde(default)]
    images: u8,
}

impl ReplyFile {
    fn of(r: &DmReply) -> Self {
        Self { id: hex::encode(r.id), author_uid: r.author_uid.clone(), snippet: r.snippet.clone(), images: r.images }
    }

    fn into_reply(self) -> Option<DmReply> {
        Some(DmReply {
            id: hex::decode(&self.id).ok()?.try_into().ok()?,
            author_uid: self.author_uid,
            snippet: self.snippet,
            images: self.images,
        })
    }
}

impl MessageFile {
    fn of(m: &DmMessage) -> Self {
        Self {
            id: hex::encode(m.id),
            outgoing: m.outgoing,
            sent_at: m.sent_at,
            body: m.body.clone(),
            stored_on: m.stored_on.clone(),
            files_on: m.files_on.clone(),
            reply: m.reply.as_ref().map(ReplyFile::of),
            attachments: m.attachments.iter().map(AttachmentFile::of).collect(),
        }
    }

    fn into_message(self) -> Option<DmMessage> {
        Some(DmMessage {
            id: hex::decode(&self.id).ok()?.try_into().ok()?,
            outgoing: self.outgoing,
            sent_at: self.sent_at,
            body: self.body,
            stored_on: self.stored_on,
            files_on: self.files_on,
            reply: self.reply.and_then(ReplyFile::into_reply),
            attachments: self.attachments.into_iter().filter_map(AttachmentFile::into_attachment).collect(),
        })
    }
}

impl ConversationFile {
    fn of(c: &Conversation) -> Self {
        Self {
            uid: c.contact.uid.clone(),
            public_key: hex::encode(c.contact.public_key),
            nickname: c.contact.nickname.clone(),
            avatar: c.contact.avatar.as_ref().map(image::to_hex),
            seen_on: c.contact.seen_on.iter().copied().collect(),
            unread: c.unread,
            messages: c.messages.iter().map(MessageFile::of).collect(),
        }
    }

    fn into_conversation(self) -> anyhow::Result<Conversation> {
        let uid = Uid::parse(&self.uid).ok_or_else(|| anyhow::anyhow!("bad uid"))?;
        let public_key: [u8; 32] =
            hex::decode(&self.public_key)?.try_into().map_err(|_| anyhow::anyhow!("public key isn't 32 bytes"))?;
        verify_key(&uid, &public_key)?;
        let messages = self.messages.into_iter().filter_map(MessageFile::into_message).collect();
        Ok(Conversation {
            contact: Contact {
                uid: self.uid,
                public_key,
                nickname: self.nickname,
                avatar: self.avatar.as_deref().and_then(image::from_hex),
                seen_on: self.seen_on.into_iter().collect(),
            },
            messages,
            unread: self.unread,
        })
    }
}

/// One conversation file per peer, named by the UID's bytes in hex (UIDs are case-sensitive
/// base64, which a case-insensitive file system could mix up).
fn file_name(uid: &str) -> Option<String> {
    Uid::parse(uid).map(|u| format!("{}.toml", hex::encode(u.as_bytes())))
}

/// What this app knows of a conversation's files: when the main one was written and how long it was,
/// and how much of the two beside it it has read or written. If they turn out different, another
/// Fireside is running on the same folder.
#[cfg(not(web))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct OnDisk {
    file: Option<(u64, crate::rt::SystemTime)>,
    journal: u64,
    sent: u64,
}

#[cfg(not(web))]
impl OnDisk {
    /// How the files are now.
    fn now(path: &Path) -> Self {
        Self {
            file: crate::fs::size_and_age(path).ok(),
            journal: crate::fs::len(&journal::path(path)),
            sent: crate::fs::len(&journal::sent_path(path)),
        }
    }
}

/// A conversation's file about to be replaced: the new one is on the disk, under another name.
#[cfg(not(web))]
struct Rewrite {
    path: PathBuf,
    tmp: PathBuf,
    /// The files as they were just before.
    found: OnDisk,
    /// What the new one holds.
    holds: OnDisk,
}

#[cfg(not(web))]
impl Rewrite {
    /// Writes what's in `c`, and whatever is on disk that this app didn't know of. Fails with an
    /// [`Unreadable`] if there may be something like that and it can't be read.
    fn prepare(path: &Path, tmp: &str, c: &Conversation, known: OnDisk) -> anyhow::Result<Result<Self, Unreadable>> {
        let found = OnDisk::now(path);
        let mut holds = known;
        let mut others = None;
        if found != known {
            let mut conv = Conv::new(c.clone());
            if found.file != known.file && found.file.is_some() {
                match read_conversation(path) {
                    Ok(theirs) => conv.merge(theirs.messages),
                    Err(why) => return Ok(Err(Unreadable { why: Some(why), journal_only: false })),
                }
            }
            match journal::read(path).and_then(|journal| Ok((journal, journal::read_sent(path)?))) {
                Ok((journal, sent)) => (holds.journal, holds.sent) = conv.catch_up(journal, sent),
                Err(e) => return Ok(Err(Unreadable { why: Some(e.into()), journal_only: true })),
            }
            conv.trim();
            conv.data.unread = c.unread;
            others = Some(conv.data).filter(|merged| merged.messages != c.messages);
        }
        let text = toml::to_string_pretty(&ConversationFile::of(others.as_ref().unwrap_or(c)))?;
        let tmp = path.with_extension(tmp);
        crate::fs::create_dir_all(path.parent().unwrap_or(path))?;
        if let Err(e) = crate::fs::write_synced(&tmp, text.as_bytes()) {
            // The disk may be full, and half a file is no use.
            let _ = crate::fs::remove_file(&tmp);
            return Err(e).with_context(|| format!("writing {}", tmp.display()));
        }
        // What this app still doesn't know of is looked for again the next time.
        holds.file = if others.is_none() { OnDisk::now(&tmp).file } else { None };
        Ok(Ok(Self { path: path.to_owned(), tmp, found, holds }))
    }

    /// Puts the new file in place, and removes the two beside it that it makes unnecessary. Returns
    /// what's known of them afterwards.
    fn finish(self) -> anyhow::Result<OnDisk> {
        crate::fs::rename(&self.tmp, &self.path).with_context(|| format!("writing {}", self.path.display()))?;
        journal::remove(&self.path, self.holds.journal, self.holds.sent);
        Ok(OnDisk { file: self.holds.file, ..Default::default() })
    }
}

fn read_conversation(path: &Path) -> anyhow::Result<Conversation> {
    toml::from_str::<ConversationFile>(&crate::fs::read_to_string(path)?)?.into_conversation()
}

/// A conversation on disk that hasn't been read, so nothing may be written in its place yet.
#[derive(Default)]
struct Unreadable {
    /// `None` before the first try.
    why: Option<anyhow::Error>,
    /// Its file was read, and only what's in the files beside it is missing.
    journal_only: bool,
}

impl Unreadable {
    /// Whether another try may work. What's damaged stays damaged.
    fn may_pass(&self) -> bool {
        self.why
            .as_ref()
            .is_none_or(|why| why.downcast_ref::<io::Error>().is_some_and(|e| e.kind() != io::ErrorKind::InvalidData))
    }
}

// ---------------------------------------------------------------------------------------------
// State

/// How long a journal may get before it's folded into its conversation, which is `size` long.
/// Natively that's a fair part of the conversation, so the rewrites stay a small part of what's
/// written. A browser rewrites the whole journal to add a line, so there it stays short.
fn fold_at(size: usize) -> usize {
    if cfg!(web) { JOURNAL_FOLD_AT } else { JOURNAL_FOLD_AT.max(size / 2) }
}

/// What a message counts as taking up, on disk and in memory.
fn cost(m: &DmMessage) -> usize {
    let reply = m.reply.as_ref().map_or(0, |r| r.author_uid.len() + r.snippet.len());
    let each = |a: &DmAttachment| {
        MESSAGE_OVERHEAD * (1 + usize::from(a.preview.is_some())) + a.name.len() + a.media_type.len()
    };
    let files: usize = m.attachments.iter().map(each).sum();
    MESSAGE_OVERHEAD + m.body.len() + reply + files
}

/// How fast one person may add messages to this machine: a token bucket.
struct Intake {
    tokens: f64,
    last: Instant,
}

impl Intake {
    fn take(&mut self, now: Instant) -> bool {
        let elapsed = now.saturating_duration_since(self.last).as_secs_f64();
        self.last = now;
        self.tokens = (self.tokens + elapsed * INTAKE_PER_SEC).min(INTAKE_BURST);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

struct Conv {
    data: Conversation,
    /// Every message id in `data.messages`, for dropping duplicates.
    ids: HashSet<MessageId>,
    /// The [`cost`] of all its messages.
    size: usize,
    /// The [`cost`] of the messages after your last one: what they've sent that you haven't
    /// answered. Kept within [`UNANSWERED_BUDGET`] by [`Conv::trim`].
    unanswered: usize,
    intake: Intake,
    /// Messages were dropped since the file was last written, which what's beside it doesn't say.
    trimmed: bool,
    /// When something was first and last added to the file with what you sent, if it hasn't been
    /// folded in since.
    #[cfg_attr(web, allow(dead_code))]
    waiting: Option<(Instant, Instant)>,
}

/// The [`cost`] of the messages after your last one.
fn unanswered(messages: &[DmMessage]) -> usize {
    messages.iter().rev().take_while(|m| !m.outgoing).map(cost).sum()
}

impl Conv {
    fn new(data: Conversation) -> Self {
        let ids = data.messages.iter().map(|m| m.id).collect();
        let size = data.messages.iter().map(cost).sum();
        let unanswered = unanswered(&data.messages);
        let intake = Intake { tokens: INTAKE_BURST, last: Instant::now() };
        Self { data, ids, size, unanswered, intake, trimmed: false, waiting: None }
    }

    /// Adds a message unless one with its id is already here. Returns whether it was new.
    fn insert(&mut self, message: DmMessage) -> bool {
        if !self.ids.insert(message.id) {
            return false;
        }
        let cost = cost(&message);
        self.size += cost;
        self.unanswered = if message.outgoing { 0 } else { self.unanswered + cost };
        self.data.messages.push(message);
        true
    }

    /// Adds a message from them, unread, unless it's already here.
    fn receive(&mut self, message: DmMessage) -> bool {
        let new = !message.outgoing && self.insert(message);
        if new {
            self.data.unread += 1;
        }
        new
    }

    /// Adds what a journal holds.
    fn replay(&mut self, entries: Vec<journal::Entry>) {
        for entry in entries {
            match entry {
                journal::Entry::Message(message) => drop(self.receive(message)),
                journal::Entry::Read => self.data.unread = 0,
            }
        }
    }

    /// Adds what the two files beside the conversation's hold. Returns how long they are.
    fn catch_up(
        &mut self,
        journal: Option<journal::Journal<journal::Entry>>,
        sent: Option<journal::Journal<journal::Sent>>,
    ) -> (u64, u64) {
        let lens = (journal.as_ref().map_or(0, |j| j.len), sent.as_ref().map_or(0, |j| j.len));
        self.replay(journal.map(|j| j.entries).unwrap_or_default());
        for line in sent.map(|j| j.entries).unwrap_or_default() {
            match line {
                journal::Sent::Message { after, message } => {
                    let after = after.map(|id| message_id(&id).unwrap_or_default());
                    if let Some(message) = message.into_message() {
                        self.put(after, message);
                    }
                }
                journal::Sent::Stored { id, server } => {
                    let messages = &mut self.data.messages;
                    if let Some(m) = message_id(&id).and_then(|id| messages.iter_mut().rfind(|m| m.id == id))
                        && !m.stored_on.contains(&server)
                    {
                        m.stored_on.push(server);
                    }
                }
            }
        }
        self.unanswered = unanswered(&self.data.messages);
        lens
    }

    /// Adds what another copy of the conversation has and this one doesn't.
    #[cfg(not(web))]
    fn merge(&mut self, messages: Vec<DmMessage>) {
        let mut after = None;
        for message in messages {
            let id = message.id;
            self.put(after, message);
            after = Some(id);
        }
    }

    /// Puts a message right after the one with the id `after`, or first without one, unless it's
    /// already here.
    fn put(&mut self, after: Option<MessageId>, message: DmMessage) {
        if !self.ids.insert(message.id) {
            return;
        }
        let messages = &mut self.data.messages;
        let at = after.map_or(0, |id| {
            // If that one is gone, where the time says.
            let found = messages.iter().rposition(|m| m.id == id);
            found.or_else(|| messages.iter().rposition(|m| m.sent_at <= message.sent_at)).map_or(0, |i| i + 1)
        });
        self.size += cost(&message);
        messages.insert(at, message);
    }

    /// The messages from them that have been read: all but the newest ones.
    fn read(&self) -> impl Iterator<Item = MessageId> {
        let theirs = self.data.messages.iter().rev().filter(|m| !m.outgoing);
        theirs.skip(self.data.unread as usize).map(|m| m.id)
    }

    /// This conversation, just read from disk, with what has happened here in the meantime: new
    /// messages go after the rest, and one that both have is as it is here. `from_file` says that
    /// `since` began as the conversation's file, not as a new conversation.
    fn followed_by(self, since: Conv, from_file: bool) -> Conv {
        let read: HashSet<MessageId> = self.read().chain(since.read()).collect();
        let (before, mut contact) = (self.data.contact, since.data.contact);
        if !from_file {
            contact.seen_on.extend(before.seen_on);
            // They weren't online, so there was nothing better to call them.
            if contact.nickname == short(&contact.uid) {
                (contact.nickname, contact.avatar) = (before.nickname, before.avatar);
            }
        }
        let mut messages = self.data.messages;
        let places: HashMap<MessageId, usize> = messages.iter().enumerate().map(|(i, m)| (m.id, i)).collect();
        for message in since.data.messages {
            match places.get(&message.id) {
                Some(place) => messages[*place] = message,
                None => messages.push(message),
            }
        }
        let unread = messages.iter().filter(|m| !m.outgoing && !read.contains(&m.id)).count() as u32;
        Conv { intake: since.intake, ..Conv::new(Conversation { contact, messages, unread }) }
    }

    /// Drops the oldest of what they've sent since your last message until the rest fits
    /// [`UNANSWERED_BUDGET`]. Returns whether anything went.
    fn trim(&mut self) -> bool {
        let messages = &mut self.data.messages;
        let start = messages.iter().rposition(|m| m.outgoing).map_or(0, |i| i + 1);
        let run = messages.len() - start;
        let mut dropped = 0;
        while self.unanswered > UNANSWERED_BUDGET && dropped < run {
            let message = &messages[start + dropped];
            self.unanswered -= cost(message);
            self.size -= cost(message);
            self.ids.remove(&message.id);
            dropped += 1;
        }
        messages.drain(start..start + dropped);
        // The unread messages are the newest ones, so only those among the dropped stop counting.
        let unread = (self.data.unread as usize).min(run);
        self.data.unread -= unread.saturating_sub(run - dropped) as u32;
        self.trimmed |= dropped > 0;
        dropped > 0
    }
}

/// What one `DirectMessages` frame brought from one person.
#[derive(Default)]
struct Arrival {
    /// The server's ids for what can be acknowledged once it's on disk.
    acks: Vec<i64>,
    /// How many messages were new. They're the last ones in the conversation.
    new: usize,
    /// More than messages changed (it's a new conversation, or they're on a new server), so
    /// the whole file is written.
    rewrite: bool,
    /// How many were left with the server because they came too fast.
    held: usize,
}

/// Someone online on a connected server, with a key that checked out.
#[derive(Clone)]
struct Peer {
    uid: String,
    public_key: [u8; 32],
    nickname: String,
    avatar: Option<ImageHash>,
}

/// A connected server.
struct Link {
    /// Identifies the connection, so a replaced one can't unregister its successor.
    conn: usize,
    tx: UnboundedSender<ClientMsg>,
    enabled: bool,
    online: HashMap<SessionId, Peer>,
}

impl Link {
    fn has_online(&self, uid: &str) -> bool {
        self.online.values().any(|p| p.uid == uid)
    }

    /// Whether a message to `contact` should go to this server, `id`, right now.
    fn reaches(&self, id: ServerId, contact: &Contact) -> bool {
        self.enabled && (contact.seen_on.contains(&id) || self.has_online(&contact.uid))
    }
}

/// Whose place in [`Inner::reachable`] may have changed since it was last worked out. Whatever
/// changes `links`, who's online on one, `conversations` or a contact's `seen_on` says so here.
#[derive(Default)]
enum Unsure {
    #[default]
    Nobody,
    These(Vec<String>),
    /// A server came, went, or started or stopped taking direct messages.
    Everybody,
}

impl Unsure {
    fn add(&mut self, uid: &str) {
        match self {
            Self::Nobody => *self = Self::These(vec![uid.to_owned()]),
            Self::These(uids) => uids.push(uid.to_owned()),
            Self::Everybody => {}
        }
    }
}

#[derive(Default)]
struct Inner {
    conversations: HashMap<String, Conv>,
    links: HashMap<ServerId, Link>,
    /// Sent and not answered yet: `(server, nonce)` → `(peer, message id)`.
    inflight: HashMap<(ServerId, [u8; 24]), (String, MessageId)>,
    /// Messages some server has stored, each with the peer's servers at that moment that haven't
    /// stored it yet. Those servers are still offered the message until they store it too, so
    /// one that confirms a message and drops it can't keep it from another that would have
    /// delivered it. Servers the peer turns up on later aren't added: they get new messages, not
    /// old ones. Kept in memory only, so after a restart a message some server has stored isn't
    /// offered to the rest.
    owed: HashMap<MessageId, BTreeSet<ServerId>>,
    /// Contacts a message could go to right now. Working it out looks at everyone on every server,
    /// so [`Inner::update_reachable`] only does so for whoever is `unsure`.
    reachable: BTreeSet<String>,
    unsure: Unsure,
    /// People who sent something only a newer version can read, which you've been told once.
    ahead: HashSet<String>,
    /// What to say about loading the conversations, once the UI has them.
    loaded: Out,
}

pub(crate) struct Dms {
    /// The active identity's conversations. Another identity's replace them on a switch.
    dir: Mutex<PathBuf>,
    inner: Mutex<Inner>,
    /// Peers whose last write failed, so their files are behind what's in memory. The next write
    /// is the whole conversation, never a line in the journal.
    unsaved: Mutex<HashSet<String>>,
    /// Conversation files that are there and haven't been read, or the folder itself if it couldn't
    /// be listed. See [`Dms::read_again`] and [`Dms::make_way`].
    unreadable: Mutex<HashMap<PathBuf, Unreadable>>,
    /// What's known of each conversation's files, by peer.
    #[cfg(not(web))]
    disk: Mutex<HashMap<String, OnDisk>>,
    /// There's something to fold in later (see [`spawn_folding`]).
    #[cfg(not(web))]
    sent: tokio::sync::Notify,
    /// Held while folding, so an identity switch doesn't come in between.
    #[cfg(not(web))]
    folding: Mutex<()>,
    /// Held while telling the UI (see [`Dms::emit`]).
    telling: Mutex<()>,
    sink: Sink,
}

/// The files of a message being sent, and the servers that have them.
#[derive(Default)]
struct Files {
    attachments: Vec<DmAttachment>,
    on: Vec<ServerId>,
}

/// Events collected under the lock and sent after it's released.
type Out = Vec<DmEvent>;

fn now() -> i64 {
    crate::rt::SystemTime::now().duration_since(crate::rt::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// Says that what couldn't be read of the conversation stored at `path` was kept.
fn set_aside_notice(contact: &Contact, path: &Path) -> DmEvent {
    DmEvent::Notice(format!(
        "Some of your earlier messages with {} couldn't be read, so they were set aside in {}.",
        contact.nickname,
        path.parent().unwrap_or(path).display()
    ))
}

fn message_id(hex: &str) -> Option<MessageId> {
    hex::decode(hex).ok()?.try_into().ok()
}

fn short(uid: &str) -> String {
    uid.chars().take(8).collect()
}

impl Inner {
    /// Servers a message to `contact` should go to right now.
    fn targets(&self, contact: &Contact) -> Vec<ServerId> {
        let mut out: Vec<ServerId> =
            self.links.iter().filter(|(id, link)| link.reaches(**id, contact)).map(|(id, _)| *id).collect();
        out.sort_unstable();
        out
    }

    fn is_reachable(&self, contact: &Contact) -> bool {
        self.links.iter().any(|(id, link)| link.reaches(*id, contact))
    }

    /// Brings `reachable` up to date, and tells the UI if it changed.
    fn update_reachable(&mut self, out: &mut Out) {
        let changed = match std::mem::take(&mut self.unsure) {
            Unsure::Nobody => false,
            Unsure::These(uids) => uids.into_iter().fold(false, |changed, uid| {
                let conv = self.conversations.get(&uid);
                let reachable = conv.is_some_and(|c| self.is_reachable(&c.data.contact));
                changed | if reachable { self.reachable.insert(uid) } else { self.reachable.remove(&uid) }
            }),
            Unsure::Everybody => {
                let contacts = self.conversations.values().map(|c| &c.data.contact);
                let reachable = contacts.filter(|c| self.is_reachable(c)).map(|c| c.uid.clone()).collect();
                std::mem::replace(&mut self.reachable, reachable) != self.reachable
            }
        };
        if changed {
            out.push(DmEvent::Reachable(self.reachable.clone()));
        }
    }

    /// `session` on `server` is `peer` from now on, or nobody.
    fn set_online(&mut self, server: ServerId, session: SessionId, peer: Option<Peer>) {
        let Some(link) = self.links.get_mut(&server) else { return };
        if let Some(peer) = &peer {
            self.unsure.add(&peer.uid);
        }
        let before = match peer {
            Some(peer) => link.online.insert(session, peer),
            None => link.online.remove(&session),
        };
        if let Some(before) = before {
            self.unsure.add(&before.uid);
        }
    }

    /// Whether `server` takes direct messages from now on. Returns whether it only now does.
    fn set_enabled(&mut self, server: ServerId, enabled: bool) -> bool {
        let Some(link) = self.links.get_mut(&server) else { return false };
        if link.enabled == enabled {
            return false;
        }
        link.enabled = enabled;
        self.unsure = Unsure::Everybody;
        enabled
    }

    /// Connected servers where `uid` is online right now.
    fn online_on(&self, uid: &str) -> BTreeSet<ServerId> {
        self.links.iter().filter(|(_, l)| l.has_online(uid)).map(|(id, _)| *id).collect()
    }

    /// Someone online right now, on any server.
    fn online_peer(&self, uid: &str) -> Option<&Peer> {
        self.links.values().flat_map(|l| l.online.values()).find(|p| p.uid == uid)
    }

    /// What to call someone.
    fn name(&self, uid: &str) -> String {
        let contact = self.conversations.get(uid).map(|c| &c.data.contact.nickname);
        contact.or_else(|| self.online_peer(uid).map(|p| &p.nickname)).cloned().unwrap_or_else(|| short(uid))
    }

    /// Whether `m` should be offered to `server`: it hasn't stored it, and either no server has,
    /// or it was one of the peer's servers when the first one did.
    /// A message with files only goes where its files are.
    fn owes(&self, m: &DmMessage, server: ServerId) -> bool {
        m.outgoing
            && (m.attachments.is_empty() || m.files_on.contains(&server))
            && !m.stored_on.contains(&server)
            && (m.stored_on.is_empty() || self.owed.get(&m.id).is_some_and(|servers| servers.contains(&server)))
    }

    /// `server` confirmed storing the message sent to it with `nonce`. Returns the conversation
    /// and the message if that's news, for saving.
    fn stored(&mut self, server: ServerId, nonce: [u8; 24]) -> Option<(&mut Conv, MessageId)> {
        let (peer, id) = self.inflight.remove(&(server, nonce))?;
        let online = self.online_on(&peer);
        let conv = self.conversations.get_mut(&peer)?;
        // Most likely one of the last.
        let m = conv.data.messages.iter_mut().rfind(|m| m.id == id)?;
        if m.stored_on.contains(&server) {
            return None;
        }
        if m.stored_on.is_empty() {
            // The first server to take it. Its word isn't proof, so the peer's other servers
            // stay owed the message.
            let mut servers = conv.data.contact.seen_on.clone();
            servers.extend(online);
            if !m.attachments.is_empty() {
                servers.retain(|s| m.files_on.contains(s));
            }
            self.owed.insert(id, servers);
        }
        m.stored_on.push(server);
        // Nothing more is owed to a server that has it, or for a message they all have.
        if let Some(servers) = self.owed.get_mut(&id) {
            servers.remove(&server);
            if servers.is_empty() {
                self.owed.remove(&id);
            }
        }
        Some((conv, id))
    }

    /// Offers `peer`'s messages to the servers that should have them and don't (all of them, or
    /// just `only`), skipping any already waiting on an answer from that server.
    fn flush(&mut self, peer: &str, identity: &Identity, only: Option<ServerId>) {
        let Some(conv) = self.conversations.get(peer) else { return };
        let targets: Vec<ServerId> =
            self.targets(&conv.data.contact).into_iter().filter(|s| only.is_none_or(|o| o == *s)).collect();
        if targets.is_empty() {
            return;
        }
        let waiting: HashSet<(ServerId, MessageId)> =
            self.inflight.iter().filter(|(_, (p, _))| p == peer).map(|((s, _), (_, id))| (*s, *id)).collect();
        // Each message that has somewhere to go, with where.
        let offers: Vec<(&DmMessage, Vec<ServerId>)> = conv
            .data
            .messages
            .iter()
            .filter_map(|m| {
                let servers: Vec<ServerId> =
                    targets.iter().copied().filter(|s| self.owes(m, *s) && !waiting.contains(&(*s, m.id))).collect();
                (!servers.is_empty()).then_some((m, servers))
            })
            .collect();
        if offers.is_empty() {
            return;
        }
        let contact = &conv.data.contact;
        let key = match Uid::parse(&contact.uid)
            .ok_or(fireside_identity::dm::DmError::KeyMismatch)
            .and_then(|uid| identity.dm_key(&uid, &contact.public_key))
        {
            Ok(key) => key,
            Err(e) => {
                tracing::warn!(peer, "can't encrypt to this contact: {e}");
                return;
            }
        };
        let mut sends = Vec::new();
        for (m, servers) in offers {
            // A client that can't show files at least says what they're called.
            let named = with_stand_in(&m.body, m.attachments.iter().map(|a| a.name.as_str()));
            let body = if named.len() <= MAX_TEXT_LEN { named } else { m.body.clone() };
            let mut envelope = DmEnvelope { id: m.id, sent_at: m.sent_at, body, extensions: Vec::new() };
            envelope.set_attachments(&m.attachments);
            if let Some(reply) = &m.reply {
                envelope.set_reply(reply);
            }
            let sealed = match key.seal(&envelope.to_padded_bytes()) {
                Ok(s) => SealedDm { format: s.format, nonce: s.nonce, ciphertext: s.ciphertext },
                Err(e) => {
                    tracing::error!("encrypting a DM: {e}");
                    return;
                }
            };
            // The previews last: a server that's told about too many files refuses them all.
            let previews = m.attachments.iter().filter_map(|a| Some(a.preview.as_ref()?.id));
            let files: Vec<AttachmentId> = m.attachments.iter().map(|a| a.id).chain(previews).collect();
            sends.push((m.id, servers, sealed, files));
        }
        for (id, servers, sealed, files) in sends {
            for server in servers {
                let Some(link) = self.links.get(&server) else { continue };
                let msg = ClientMsg::SendDm { to: peer.to_owned(), sealed: sealed.clone(), attachments: files.clone() };
                if link.tx.send(msg).is_ok() {
                    self.inflight.insert((server, sealed.nonce), (peer.to_owned(), id));
                }
            }
        }
    }

    fn flush_all(&mut self, identity: &Identity, only: Option<ServerId>) {
        let peers: Vec<String> = self
            .conversations
            .values()
            .filter(|c| c.data.messages.iter().any(|m| m.queued() || self.owed.contains_key(&m.id)))
            .map(|c| c.data.contact.uid.clone())
            .collect();
        for peer in peers {
            self.flush(&peer, identity, only);
        }
    }
}

impl Dms {
    pub fn load(dir: PathBuf, sink: Sink) -> Self {
        let dms = Self {
            dir: Mutex::default(),
            inner: Mutex::default(),
            unsaved: Mutex::default(),
            unreadable: Mutex::default(),
            #[cfg(not(web))]
            disk: Mutex::default(),
            #[cfg(not(web))]
            sent: Default::default(),
            #[cfg(not(web))]
            folding: Mutex::default(),
            telling: Mutex::default(),
            sink,
        };
        dms.switch(dir);
        dms
    }

    /// Swaps in another identity's conversations, after switching identities. Server links go
    /// too, since every connection is being replaced. Call [`Dms::startup`] to show them.
    pub fn switch(&self, dir: PathBuf) {
        #[cfg(not(web))]
        let _folding = self.folding.lock().unwrap();
        #[cfg(not(web))]
        self.fold_waiting(Duration::ZERO);
        let mut inner = self.inner.lock().unwrap();
        *inner = Inner::default();
        #[cfg(not(web))]
        self.disk.lock().unwrap().clear();
        self.unsaved.lock().unwrap().clear();
        *self.unreadable.lock().unwrap() = HashMap::from([(dir.clone(), Unreadable::default())]);
        *self.dir.lock().unwrap() = dir;
        let mut out = Vec::new();
        self.read_again(&mut inner, &mut out);
        // Not connected to a server yet, so nobody can be reached.
        inner.unsure = Unsure::Nobody;
        out.retain(|event| !matches!(event, DmEvent::Conversation(_)));
        inner.loaded = out;
    }

    /// Reads what hasn't been read yet, or couldn't be: another program may only have been holding
    /// it. This comes before anything that may write a conversation.
    fn read_again(&self, inner: &mut Inner, out: &mut Out) {
        let mut again = std::mem::take(&mut *self.unreadable.lock().unwrap());
        if again.is_empty() {
            return;
        }
        let dir = self.dir.lock().unwrap().clone();
        let mut failed = Vec::new();
        if let Some(before) = again.remove(&dir) {
            match crate::fs::read_dir(&dir) {
                Ok(paths) => {
                    for path in paths.into_iter().filter(|p| p.extension().is_some_and(|e| e == "toml")) {
                        again.entry(path).or_default();
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => failed.push((dir, before, Unreadable { why: Some(e.into()), journal_only: false })),
            }
        }
        for (path, before) in again {
            if !before.may_pass() {
                self.unreadable.lock().unwrap().insert(path, before);
            } else if let Err(now) = self.take_in(inner, &path, before.journal_only, out) {
                failed.push((path, before, now));
            }
        }
        for (path, before, now) in failed {
            if let (None, Some(why)) = (before.why, &now.why) {
                tracing::warn!("can't read the direct messages in {}: {why:#}", path.display());
            }
            self.unreadable.lock().unwrap().insert(path, now);
        }
    }

    /// Reads a conversation's file and the two beside it, and adds what has happened here since. If
    /// only one of those two can't be read, that's what this fails with, and the rest is there.
    fn take_in(&self, inner: &mut Inner, path: &Path, journal_only: bool, out: &mut Out) -> Result<(), Unreadable> {
        #[cfg(not(web))]
        let file = OnDisk::now(path).file;
        let (mut unreadable, mut damaged) = (None, false);
        let journal = journal::read(path).unwrap_or_else(|e| {
            unreadable = Some(e);
            None
        });
        let sent = journal::read_sent(path).unwrap_or_else(|e| {
            unreadable = Some(e);
            None
        });
        if let Some(e) = unreadable.take_if(|_| journal_only) {
            return Err(Unreadable { why: Some(e.into()), journal_only });
        }
        let conv = read_conversation(path).map_err(|why| Unreadable { why: Some(why), journal_only })?;
        let uid = conv.contact.uid.clone();
        if self.path_for(&uid).as_deref() != Some(path) {
            // A copy someone made. Saving it would write over the real one.
            tracing::warn!("leaving out {}, which is under another name than it should be", path.display());
            return Ok(());
        }
        let mut conv = Conv::new(conv);
        let since = inner.conversations.remove(&uid);
        let changed = since.is_some();
        let behind = changed || journal.is_some() || sent.is_some();
        damaged |= journal.as_ref().is_some_and(|j| j.damaged) || sent.as_ref().is_some_and(|j| j.damaged);
        #[cfg_attr(web, allow(unused_variables))]
        let (journal, sent) = conv.catch_up(journal, sent);
        #[cfg(not(web))]
        self.disk.lock().unwrap().insert(uid.clone(), OnDisk { file, journal, sent });
        if let Some(since) = since {
            conv = conv.followed_by(since, journal_only);
        }
        if behind {
            conv.trim();
        }
        let read = if let Some(e) = unreadable {
            // Not saved yet, as that would take the place of what's in the journal.
            self.unsaved.lock().unwrap().insert(uid.clone());
            out.push(DmEvent::Conversation(Box::new(conv.data.clone())));
            if changed {
                out.push(DmEvent::NotSaved { peer: uid.clone(), reason: e.to_string() });
            }
            Err(Unreadable { why: Some(e.into()), journal_only: true })
        } else {
            // Written whole now, so the files beside it start each run empty and whole. If that fails the
            // journal is still there for next time, but it may end in a line cut short, which
            // anything added after it would be lost with.
            if !behind {
                out.push(DmEvent::Conversation(Box::new(conv.data.clone())));
            } else if self.commit(&conv.data, out) {
                conv.trimmed = false;
                if damaged {
                    out.push(set_aside_notice(&conv.data.contact, path));
                }
            }
            Ok(())
        };
        inner.unsure.add(&uid);
        inner.conversations.insert(uid, conv);
        read
    }

    /// Before a new conversation with `uid` is started: if there's one on disk after all, takes
    /// that, or notes that it can't be read.
    fn look_on_disk(&self, inner: &mut Inner, uid: &str, out: &mut Out) {
        let Some(path) = self.path_for(uid) else { return };
        if !inner.conversations.contains_key(uid) && (crate::fs::is_file(&path) || journal::exists(&path)) {
            self.unreadable.lock().unwrap().entry(path).or_default();
            self.read_again(inner, out);
        }
    }

    /// Before a conversation is written: moves any file of it that couldn't be read out of the
    /// way, and says so. If this fails the file is still there, and mustn't be written over.
    fn make_way(&self, c: &Conversation, out: &mut Out) -> anyhow::Result<()> {
        let uid = &c.contact.uid;
        let Some(path) = self.path_for(uid) else { return Ok(()) };
        let mut unreadable = self.unreadable.lock().unwrap();
        let Some(Unreadable { journal_only, .. }) = unreadable.get(&path) else { return Ok(()) };
        // Until it's written whole, some of it may only be in memory.
        self.unsaved.lock().unwrap().insert(uid.clone());
        let file = if *journal_only { Ok(()) } else { crate::notifications::set_aside(&path) };
        file.and_then(|()| journal::set_aside(&path)).context("setting the unreadable older messages aside")?;
        out.push(set_aside_notice(&c.contact, &path));
        // What's left is what was read.
        #[cfg(not(web))]
        if let Some(known) = self.disk.lock().unwrap().get_mut(uid) {
            *known = OnDisk { file: known.file.filter(|_| *journal_only), ..Default::default() };
        }
        unreadable.remove(&path);
        Ok(())
    }

    fn path_for(&self, uid: &str) -> Option<PathBuf> {
        Some(self.dir.lock().unwrap().join(file_name(uid)?))
    }

    /// Tells the UI. Whoever does holds `telling` from before `inner` is released, so that the UI
    /// hears of things in the order they happened: its copy would stay wrong otherwise.
    fn emit(&self, out: Out) {
        for event in out {
            (self.sink)(Event::Dm(event));
        }
    }

    /// Writes one conversation to disk.
    fn save(&self, c: &Conversation) -> anyhow::Result<()> {
        let saved = self.write(c);
        let mut unsaved = self.unsaved.lock().unwrap();
        if saved.is_ok() {
            unsaved.remove(&c.contact.uid);
        } else {
            unsaved.insert(c.contact.uid.clone());
        }
        saved
    }

    /// Writes one conversation's file, which then holds everything in the files beside it too.
    #[cfg(web)]
    fn write(&self, c: &Conversation) -> anyhow::Result<()> {
        let path = self.path_for(&c.contact.uid).context("bad uid")?;
        let text = toml::to_string_pretty(&ConversationFile::of(c))?;
        crate::fs::write_durable(&path, text.as_bytes()).with_context(|| format!("writing {}", path.display()))?;
        journal::remove(&path);
        Ok(())
    }

    /// Writes one conversation's file, which then holds everything in the files beside it too.
    #[cfg(not(web))]
    fn write(&self, c: &Conversation) -> anyhow::Result<()> {
        let uid = &c.contact.uid;
        let known = self.prepare(uid, "tmp", c, self.known(uid))?.finish()?;
        self.disk.lock().unwrap().insert(uid.clone(), known);
        Ok(())
    }

    #[cfg(not(web))]
    fn known(&self, uid: &str) -> OnDisk {
        self.disk.lock().unwrap().get(uid).copied().unwrap_or_default()
    }

    /// [`Rewrite::prepare`]. If another app left something there that can't be read, that's tried
    /// again, and set aside if need be, before the next write.
    #[cfg(not(web))]
    fn prepare(&self, uid: &str, tmp: &str, c: &Conversation, known: OnDisk) -> anyhow::Result<Rewrite> {
        let path = self.path_for(uid).context("bad uid")?;
        Rewrite::prepare(&path, tmp, c, known)?.map_err(|now| {
            let Unreadable { why, journal_only } = now;
            self.unsaved.lock().unwrap().insert(uid.to_owned());
            self.unreadable.lock().unwrap().insert(path, Unreadable { why: None, journal_only });
            why.unwrap_or_else(|| anyhow::anyhow!("something there can't be read"))
        })
    }

    /// Notes that something was added at `at` in one of the files beside a conversation's, unless
    /// there's something before it that this app doesn't know of.
    #[cfg(not(web))]
    fn added(&self, uid: &str, which: fn(&mut OnDisk) -> &mut u64, at: &Range<u64>) {
        if let Some(len) = self.disk.lock().unwrap().get_mut(uid).map(which)
            && *len == at.start
        {
            *len = at.end;
        }
    }

    /// Where `uid`'s conversation file is, if what happens next can go in its journal: the file
    /// is there, and holds everything the journal doesn't.
    fn journal_for(&self, uid: &str) -> Option<PathBuf> {
        let path = self.path_for(uid)?;
        (!self.unsaved.lock().unwrap().contains(uid) && crate::fs::is_file(&path)).then_some(path)
    }

    /// Puts what a frame brought from one person on disk: the new messages appended to the
    /// conversation's journal, or the whole file when more than messages changed.
    fn store(&self, conv: &mut Conv, arrival: &Arrival) -> anyhow::Result<()> {
        let uid = &conv.data.contact.uid;
        let Some(path) = self.journal_for(uid).filter(|_| !arrival.rewrite) else {
            conv.trim();
            return self.save(&conv.data);
        };
        if arrival.new == 0 {
            return Ok(());
        }
        let new = &conv.data.messages[conv.data.messages.len() - arrival.new..];
        let journal = match journal::append_messages(&path, new) {
            Ok(at) => {
                #[cfg(not(web))]
                self.added(uid, |disk| &mut disk.journal, &at);
                at.end as usize
            }
            Err(e) => {
                // They're in memory and not on disk, so a line added later mustn't pass for all
                // there is to save.
                self.unsaved.lock().unwrap().insert(uid.clone());
                return Err(e.into());
            }
        };
        // After the append, so loading (which reads the journal, then trims) ends up the same.
        conv.trim();
        if journal >= fold_at(conv.size)
            && let Err(e) = self.write(&conv.data)
        {
            // The messages are safe in the journal; it's only longer than it should be.
            tracing::warn!("folding the journal for {}: {e:#}", conv.data.contact.uid);
        }
        Ok(())
    }

    /// Records that a conversation has been read. The app does this for an open conversation as
    /// each message arrives, so it's a line in the journal too.
    fn mark_read(&self, conv: &mut Conv, out: &mut Out) {
        conv.data.unread = 0;
        let uid = &conv.data.contact.uid;
        match self.journal_for(uid).map(|path| journal::append_read(&path)) {
            #[cfg_attr(web, allow(unused_variables))]
            Some(Ok(at)) => {
                #[cfg(not(web))]
                self.added(uid, |disk| &mut disk.journal, &at);
                out.push(DmEvent::Changed { peer: uid.clone(), change: Change::Read });
            }
            _ => _ = self.keep(&conv.data, Some(Change::Read), out),
        }
    }

    /// Records something you did, `change`, and queues a UI update: a line beside the
    /// conversation's file if it's long, or else the whole file.
    fn note(&self, conv: &mut Conv, line: &journal::Sent, change: Change, out: &mut Out) {
        let uid = &conv.data.contact.uid;
        let beside = cfg!(not(web)) && conv.size >= SENT_FROM && !conv.trimmed;
        if let Some(path) = self.journal_for(uid).filter(|_| beside) {
            match journal::append_sent(&path, line) {
                Ok(at) => {
                    #[cfg(not(web))]
                    {
                        self.added(uid, |disk| &mut disk.sent, &at);
                        let now = Instant::now();
                        conv.waiting = Some((conv.waiting.map_or(now, |(since, _)| since), now));
                        self.sent.notify_one();
                    }
                    if at.end as usize >= fold_at(conv.size)
                        && let Err(e) = self.write(&conv.data)
                    {
                        tracing::warn!("folding in what you sent to {uid}: {e:#}");
                    }
                    out.push(DmEvent::Changed { peer: uid.clone(), change });
                    return;
                }
                Err(e) => tracing::warn!("adding to {}: {e}", journal::sent_path(&path).display()),
            }
        }
        if self.keep(&conv.data, Some(change), out) {
            conv.trimmed = false;
        }
    }

    /// Folds what you sent into its conversation's file, where nothing was sent for `quiet` or some
    /// of it has waited for [`FOLD_WITHIN`]. Returns whether there's more, for later.
    #[cfg(not(web))]
    pub fn fold(&self, quiet: Duration) -> bool {
        let _folding = self.folding.lock().unwrap();
        self.fold_waiting(quiet);
        self.inner.lock().unwrap().conversations.values().any(|c| c.waiting.is_some())
    }

    #[cfg(not(web))]
    fn fold_waiting(&self, quiet: Duration) {
        let due =
            |c: &Conv| c.waiting.is_some_and(|(since, last)| last.elapsed() >= quiet || since.elapsed() >= FOLD_WITHIN);
        let peers: Vec<String> = {
            let inner = self.inner.lock().unwrap();
            inner.conversations.values().filter(|c| due(c)).map(|c| c.data.contact.uid.clone()).collect()
        };
        for uid in peers {
            if let Err(e) = self.fold_one(&uid) {
                tracing::warn!("folding in what you sent to {uid}: {e:#}");
            }
        }
    }

    /// Writes a conversation's whole file, without holding anything else up while it does.
    #[cfg(not(web))]
    fn fold_one(&self, uid: &str) -> anyhow::Result<()> {
        let path = self.path_for(uid).context("bad uid")?;
        let (c, known) = {
            let mut inner = self.inner.lock().unwrap();
            let Some(conv) = inner.conversations.get_mut(uid) else { return Ok(()) };
            // It has been written since, or will be whole, once what's there can be read or is set
            // aside: that's up to what happens next in it.
            if crate::fs::len(&journal::sent_path(&path)) == 0 || self.unreadable.lock().unwrap().contains_key(&path) {
                conv.waiting = None;
                return Ok(());
            }
            // If this comes to nothing, it isn't tried again at once.
            conv.waiting = Some((Instant::now(), Instant::now()));
            if self.unsaved.lock().unwrap().contains(uid) {
                // There's more that isn't on disk at all, and the UI says so.
                let mut out = Vec::new();
                if self.commit(&conv.data, &mut out) {
                    (conv.waiting, conv.trimmed) = (None, false);
                }
                let _turn = self.telling.lock().unwrap();
                drop(inner);
                self.emit(out);
                return Ok(());
            }
            (conv.data.clone(), self.known(uid))
        };
        // Not the name that's used by whoever writes it in the meantime.
        let rewrite = self.prepare(uid, "fold", &c, known)?;
        drop(c);
        let mut inner = self.inner.lock().unwrap();
        let Some(conv) = inner.conversations.get_mut(uid) else { return Ok(()) };
        // Everything that happens to a conversation shows in its files, or it's unsaved.
        let same = OnDisk::now(&path) == rewrite.found && !self.unsaved.lock().unwrap().contains(uid);
        if !same {
            return Ok(crate::fs::remove_file(&rewrite.tmp)?);
        }
        let known = rewrite.finish()?;
        self.disk.lock().unwrap().insert(uid.to_owned(), known);
        (conv.waiting, conv.trimmed) = (None, false);
        Ok(())
    }

    /// Saves and queues a UI update. Returns false (and logs) if the write failed.
    fn commit(&self, c: &Conversation, out: &mut Out) -> bool {
        self.keep(c, None, out)
    }

    /// [`Dms::commit`], where `change` is all that happened. The UI gets the whole conversation
    /// all the same if it wasn't saved, or wasn't before, as that's what puts its warning right.
    fn keep(&self, c: &Conversation, change: Option<Change>, out: &mut Out) -> bool {
        let behind = self.unsaved.lock().unwrap().contains(&c.contact.uid);
        let saved = self.make_way(c, out).and_then(|()| self.save(c));
        out.push(match change {
            Some(change) if saved.is_ok() && !behind => DmEvent::Changed { peer: c.contact.uid.clone(), change },
            _ => DmEvent::Conversation(Box::new(c.clone())),
        });
        if let Err(e) = &saved {
            tracing::error!("saving conversation with {}: {e:#}", c.contact.uid);
            out.push(DmEvent::NotSaved { peer: c.contact.uid.clone(), reason: format!("{e:#}") });
        }
        saved.is_ok()
    }

    /// Tells the UI about every saved conversation, and the image cache about their avatars.
    pub fn startup(&self, images: &Images) {
        let mut out = Vec::new();
        let _turn = {
            let mut inner = self.inner.lock().unwrap();
            for c in inner.conversations.values() {
                if let Some(hash) = c.data.contact.avatar {
                    images.announce_local(hash);
                }
                out.push(DmEvent::Conversation(Box::new(c.data.clone())));
            }
            out.append(&mut inner.loaded);
            if !self.unreadable.lock().unwrap().is_empty() {
                out.push(DmEvent::Notice(format!(
                    "Some of your saved direct messages couldn't be read. Nothing was deleted: they're still in {}.",
                    self.dir.lock().unwrap().display()
                )));
            }
            self.telling.lock().unwrap()
        };
        out.push(DmEvent::Reachable(BTreeSet::new()));
        self.emit(out);
    }

    /// A server welcomed us: remember who's there and send what's waiting for them.
    pub fn connected(
        &self,
        server: ServerId,
        conn: usize,
        info: &ServerInfo,
        users: &[UserInfo],
        tx: UnboundedSender<ClientMsg>,
        identity: &Identity,
    ) {
        let mut out = Vec::new();
        let _turn = {
            let mut inner = self.inner.lock().unwrap();
            self.read_again(&mut inner, &mut out);
            inner.inflight.retain(|(s, _), _| *s != server);
            inner.links.insert(server, Link { conn, tx, enabled: info.direct_messages, online: HashMap::new() });
            inner.unsure = Unsure::Everybody;
            for user in users {
                self.saw(&mut inner, server, user, &mut out);
            }
            inner.flush_all(identity, Some(server));
            inner.update_reachable(&mut out);
            self.telling.lock().unwrap()
        };
        self.emit(out);
    }

    pub fn disconnected(&self, server: ServerId, conn: usize) {
        let mut out = Vec::new();
        let _turn = {
            let mut inner = self.inner.lock().unwrap();
            if inner.links.get(&server).is_none_or(|l| l.conn != conn) {
                return;
            }
            inner.links.remove(&server);
            inner.unsure = Unsure::Everybody;
            // Unanswered sends stay queued and go out again later.
            inner.inflight.retain(|(s, _), _| *s != server);
            inner.update_reachable(&mut out);
            self.telling.lock().unwrap()
        };
        self.emit(out);
    }

    /// Records someone seen on `server`, if their key checks out, and refreshes a contact's
    /// nickname, avatar and servers.
    fn saw(&self, inner: &mut Inner, server: ServerId, user: &UserInfo, out: &mut Out) {
        if !inner.links.contains_key(&server) {
            return;
        }
        let valid = Uid::parse(&user.uid).is_some_and(|uid| verify_key(&uid, &user.public_key).is_ok());
        if !valid {
            tracing::warn!(server, uid = %user.uid, "server sent a key that doesn't match the UID; ignoring it");
            inner.set_online(server, user.session, None);
            return;
        }
        let peer = Peer {
            uid: user.uid.clone(),
            public_key: user.public_key,
            nickname: user.nickname.clone(),
            avatar: user.avatar,
        };
        inner.set_online(server, user.session, Some(peer));
        let Some(conv) = inner.conversations.get_mut(&user.uid) else { return };
        let contact = &mut conv.data.contact;
        let changed =
            contact.seen_on.insert(server) | (contact.nickname != user.nickname) | (contact.avatar != user.avatar);
        if changed {
            contact.nickname = user.nickname.clone();
            contact.avatar = user.avatar;
            self.commit(&conv.data, out);
        }
    }

    /// Looks at a message from `server` before the UI does. DM traffic is handled here and not
    /// passed on; presence changes are noted and passed on.
    pub fn observe(&self, server: ServerId, msg: ServerMsg, identity: &Identity) -> Option<ServerMsg> {
        let mut out = Vec::new();
        let (pass, _turn) = {
            let mut inner = self.inner.lock().unwrap();
            self.read_again(&mut inner, &mut out);
            let pass = match msg {
                ServerMsg::UserJoined(ref user) | ServerMsg::UserUpdated(ref user) => {
                    let here = |inner: &Inner| {
                        let (conv, link) = (inner.conversations.get(&user.uid), inner.links.get(&server));
                        conv.zip(link).is_some_and(|(c, link)| link.reaches(server, &c.data.contact))
                    };
                    let before = here(&inner);
                    self.saw(&mut inner, server, user, &mut out);
                    // Only when they've just become reachable here, so mute toggles and the like
                    // don't resend anything.
                    if here(&inner) && !before {
                        inner.flush(&user.uid, identity, Some(server));
                    }
                    Some(msg)
                }
                ServerMsg::UserLeft { session } => {
                    inner.set_online(server, session, None);
                    Some(msg)
                }
                ServerMsg::ServerUpdated(ref info) => {
                    if inner.set_enabled(server, info.direct_messages) {
                        inner.flush_all(identity, Some(server));
                    }
                    Some(msg)
                }
                ServerMsg::DirectMessages(dms) => {
                    self.received(&mut inner, server, dms, identity, &mut out);
                    None
                }
                ServerMsg::DmStored { to, nonce } => {
                    if let Some((conv, id)) = inner.stored(server, nonce) {
                        let line = journal::Sent::stored(id, server);
                        self.note(conv, &line, Change::Stored { id, server }, &mut out);
                    } else {
                        tracing::debug!(server, %to, "stored confirmation for an unknown send");
                    }
                    None
                }
                ServerMsg::DmRejected { to, nonce, reason } => {
                    self.rejected(&mut inner, server, &to, nonce, reason, &mut out);
                    None
                }
                other => Some(other),
            };
            inner.update_reachable(&mut out);
            (pass, self.telling.lock().unwrap())
        };
        self.emit(out);
        pass
    }

    fn rejected(
        &self,
        inner: &mut Inner,
        server: ServerId,
        to: &str,
        nonce: [u8; 24],
        reason: DmRejectReason,
        out: &mut Out,
    ) {
        let Some((peer, id)) = inner.inflight.remove(&(server, nonce)) else { return };
        match reason {
            DmRejectReason::Disabled => {
                inner.set_enabled(server, false);
            }
            DmRejectReason::UnknownRecipient => {
                let online = inner.links.get(&server).is_some_and(|l| l.has_online(&peer));
                if let Some(conv) = inner.conversations.get_mut(&peer)
                    && !online
                    && conv.data.contact.seen_on.remove(&server)
                {
                    inner.unsure.add(&peer);
                    self.commit(&conv.data, out);
                }
            }
            // It won't turn up there again, so stop offering the message to this server.
            DmRejectReason::FilesMissing => {
                if let Some(conv) = inner.conversations.get_mut(&peer)
                    && let Some(m) = conv.data.messages.iter_mut().find(|m| m.id == id)
                {
                    m.files_on.retain(|s| *s != server);
                    self.commit(&conv.data, out);
                }
            }
            DmRejectReason::InboxFull
            | DmRejectReason::TooManyFromYou
            | DmRejectReason::RateLimited
            | DmRejectReason::Invalid => {}
        }
        let still_queued = inner
            .conversations
            .get(&peer)
            .and_then(|c| c.data.messages.iter().find(|m| m.id == id))
            .is_some_and(DmMessage::queued);
        if still_queued {
            tracing::info!(server, %to, "DM refused: {reason}");
            out.push(DmEvent::Problem { peer, server: Some(server), message: reason.to_string() });
        }
    }

    /// Decrypts, stores and then acknowledges delivered DMs.
    fn received(&self, inner: &mut Inner, server: ServerId, dms: Vec<Dm>, identity: &Identity, out: &mut Out) {
        let me = identity.uid();
        let now = Instant::now();
        // Server ids to acknowledge. A peer's are only added once what they sent is on disk.
        let mut acks: Vec<i64> = Vec::new();
        let mut arrivals: HashMap<String, Arrival> = HashMap::new();
        for dm in dms {
            let Some(from) = Uid::parse(&dm.from_uid).filter(|u| *u != me) else {
                acks.push(dm.id);
                continue;
            };
            let opened = identity.dm_key(&from, &dm.from_public_key).and_then(|key| {
                let sealed =
                    Sealed { format: dm.sealed.format, nonce: dm.sealed.nonce, ciphertext: dm.sealed.ciphertext };
                key.open(&sealed, false)
            });
            let envelope = match opened {
                Ok(plain) => DmEnvelope::from_bytes(&plain),
                // Not acknowledged, so the server keeps it for the version that can read it, and
                // sends it again on every connect until then.
                Err(fireside_identity::dm::DmError::UnknownFormat(format)) => {
                    tracing::warn!(server, from = %dm.from_uid, "left a DM with the server: it has format {format}");
                    if inner.ahead.insert(dm.from_uid.clone()) {
                        out.push(DmEvent::Notice(format!(
                            "{} sent you a message this version can't read. Update Fireside to get it.",
                            inner.name(&dm.from_uid)
                        )));
                    }
                    continue;
                }
                Err(e) => {
                    tracing::warn!(server, from = %dm.from_uid, "dropping a DM: {e}");
                    None
                }
            };
            let message = envelope.map(|envelope| {
                let attachments = envelope.attachments();
                let body = strip_stand_in(&envelope.body, attachments.iter().map(|a| a.name.as_str())).to_owned();
                DmMessage {
                    id: envelope.id,
                    outgoing: false,
                    sent_at: envelope.sent_at,
                    reply: envelope.reply(),
                    body,
                    stored_on: Vec::new(),
                    attachments,
                    files_on: Vec::new(),
                }
            });
            // Unreadable now means unreadable forever, and one too big to keep always will be:
            // don't let either come back.
            let Some(message) = message.filter(|m| cost(m) <= UNANSWERED_BUDGET) else {
                acks.push(dm.id);
                continue;
            };
            let peer = dm.from_uid.clone();
            self.look_on_disk(inner, &peer, out);
            let live = inner.online_peer(&peer).cloned();
            let online = inner.online_on(&peer);
            let arrival = arrivals.entry(peer.clone()).or_default();
            let conv = match inner.conversations.entry(peer.clone()) {
                Entry::Occupied(conv) => conv.into_mut(),
                Entry::Vacant(slot) => {
                    arrival.rewrite = true;
                    slot.insert(Conv::new(Conversation {
                        contact: Contact {
                            uid: peer.clone(),
                            public_key: dm.from_public_key,
                            nickname: live.as_ref().map_or_else(|| short(&peer), |p| p.nickname.clone()),
                            avatar: live.as_ref().and_then(|p| p.avatar),
                            seen_on: online,
                        },
                        messages: Vec::new(),
                        unread: 0,
                    }))
                }
            };
            arrival.rewrite |= conv.data.contact.seen_on.insert(server);
            if conv.ids.contains(&message.id) {
                // The copy that came through another server.
                arrival.acks.push(dm.id);
            } else if conv.intake.take(now) {
                conv.receive(message);
                arrival.new += 1;
                arrival.acks.push(dm.id);
            } else {
                // Faster than one person may fill this machine. Not acknowledged, so the server
                // keeps it (against the sender's share of the inbox) and sends it again on the
                // next connect.
                arrival.held += 1;
            }
        }
        for (peer, arrival) in arrivals {
            let Some(conv) = inner.conversations.get_mut(&peer) else { continue };
            if arrival.rewrite {
                inner.unsure.add(&peer);
            }
            if arrival.held > 0 {
                tracing::warn!(server, from = %peer, "left {} DMs with the server: they came too fast", arrival.held);
            }
            // Sent again even with nothing new in it, as that's what takes the warning away.
            let behind = self.unsaved.lock().unwrap().contains(&peer);
            let len = conv.data.messages.len();
            let stored = self.make_way(&conv.data, out).and_then(|()| self.store(conv, &arrival));
            // The whole conversation if more than messages at its end changed, or it wasn't saved.
            if arrival.rewrite || behind || stored.is_err() || conv.data.messages.len() != len {
                out.push(DmEvent::Conversation(Box::new(conv.data.clone())));
            } else if arrival.new > 0 {
                let messages = conv.data.messages[len - arrival.new..].to_vec();
                let change = Change::Added { messages, unread: conv.data.unread };
                out.push(DmEvent::Changed { peer: peer.clone(), change });
            }
            match stored {
                Ok(()) => acks.extend(arrival.acks),
                Err(e) => {
                    tracing::error!("saving conversation with {peer}: {e:#}");
                    out.push(DmEvent::NotSaved { peer, reason: format!("{e:#}") });
                }
            }
        }
        if let Some(link) = inner.links.get(&server) {
            for ids in acks.chunks(MAX_DM_ACKS) {
                let _ = link.tx.send(ClientMsg::AckDms { ids: ids.to_vec() });
            }
        }
    }

    pub fn command(&self, command: DmCommand, identity: &Identity) {
        let mut out = Vec::new();
        let _turn = {
            let mut inner = self.inner.lock().unwrap();
            self.read_again(&mut inner, &mut out);
            match command {
                DmCommand::Open { server, uid } => self.open(&mut inner, server, uid, identity, &mut out),
                DmCommand::Send { body, .. } if body.trim().is_empty() => {}
                DmCommand::Send { peer, body, reply } => {
                    if let Err(message) =
                        self.send(&mut inner, &peer, body, reply, Files::default(), identity, &mut out)
                    {
                        out.push(DmEvent::Problem { peer, server: None, message });
                    }
                }
                DmCommand::MarkRead { peer } => {
                    if let Some(conv) = inner.conversations.get_mut(&peer)
                        && conv.data.unread > 0
                    {
                        self.mark_read(conv, &mut out);
                    }
                }
            }
            inner.update_reachable(&mut out);
            self.telling.lock().unwrap()
        };
        self.emit(out);
    }

    fn open(&self, inner: &mut Inner, server: ServerId, uid: String, identity: &Identity, out: &mut Out) {
        if Uid::parse(&uid) == Some(identity.uid()) {
            return;
        }
        self.look_on_disk(inner, &uid, out);
        if inner.conversations.contains_key(&uid) {
            out.push(DmEvent::Opened(uid));
            return;
        }
        let Some(peer) = inner.links.get(&server).and_then(|l| l.online.values().find(|p| p.uid == uid)).cloned()
        else {
            out.push(DmEvent::Problem {
                peer: uid,
                server: Some(server),
                message: "they're not on that server any more, or its key for them didn't check out".into(),
            });
            return;
        };
        let conv = Conv::new(Conversation {
            contact: Contact {
                uid: uid.clone(),
                public_key: peer.public_key,
                nickname: peer.nickname,
                avatar: peer.avatar,
                seen_on: inner.online_on(&uid),
            },
            messages: Vec::new(),
            unread: 0,
        });
        self.commit(&conv.data, out);
        inner.conversations.insert(uid.clone(), conv);
        inner.unsure.add(&uid);
        out.push(DmEvent::Opened(uid));
    }

    /// The connected servers a message to `peer` would go to now. Empty for someone you have no
    /// conversation with.
    pub fn targets(&self, peer: &str) -> Vec<ServerId> {
        let inner = self.inner.lock().unwrap();
        inner.conversations.get(peer).map(|c| inner.targets(&c.data.contact)).unwrap_or_default()
    }

    /// Sends a message whose files are already on `servers`.
    pub fn send_with_files(
        &self,
        peer: &str,
        body: String,
        reply: Option<MessageId>,
        files: Vec<DmAttachment>,
        servers: Vec<ServerId>,
        identity: &Identity,
    ) -> Result<(), String> {
        let mut out = Vec::new();
        let files = Files { attachments: files, on: servers };
        let (sent, _turn) = {
            let mut inner = self.inner.lock().unwrap();
            self.read_again(&mut inner, &mut out);
            let sent = self.send(&mut inner, peer, body, reply, files, identity, &mut out);
            inner.update_reachable(&mut out);
            (sent, self.telling.lock().unwrap())
        };
        self.emit(out);
        sent
    }

    #[allow(clippy::too_many_arguments)]
    fn send(
        &self,
        inner: &mut Inner,
        peer: &str,
        body: String,
        reply: Option<MessageId>,
        files: Files,
        identity: &Identity,
        out: &mut Out,
    ) -> Result<(), String> {
        let body = body.trim().to_owned();
        if body.len() > MAX_TEXT_LEN {
            return Err(format!("messages are at most {MAX_TEXT_LEN} bytes"));
        }
        let mut id = [0u8; 16];
        getrandom::fill(&mut id).map_err(|e| format!("no randomness from the OS: {e}"))?;
        let conv = inner.conversations.get_mut(peer).ok_or("that conversation is gone")?;
        // The preview travels with the reply, so the peer sees it even without the original.
        let reply = reply.and_then(|to| conv.data.messages.iter().find(|m| m.id == to)).map(|original| {
            let (snippet, images) = fireside_proto::reply::snippet(&original.body);
            let images = images.saturating_add(original.attachments.len() as u8);
            let author_uid = if original.outgoing { identity.uid().to_string() } else { peer.to_owned() };
            DmReply { id: original.id, author_uid, snippet, images }
        });
        let after = conv.data.messages.last().map(|m| m.id);
        let message = DmMessage {
            id,
            outgoing: true,
            sent_at: now(),
            body,
            stored_on: Vec::new(),
            reply,
            attachments: files.attachments,
            files_on: files.on,
        };
        conv.insert(message.clone());
        let line = journal::Sent::message(after, &message);
        self.note(conv, &line, Change::Added { messages: vec![message], unread: conv.data.unread }, out);
        inner.flush(peer, identity, None);
        Ok(())
    }

    /// Offers every queued message again to the servers that should get it, and tries again to
    /// read what couldn't be.
    pub fn retry(&self, identity: &Identity) {
        let mut out = Vec::new();
        let _turn = {
            let mut inner = self.inner.lock().unwrap();
            self.read_again(&mut inner, &mut out);
            inner.flush_all(identity, None);
            inner.update_reachable(&mut out);
            self.telling.lock().unwrap()
        };
        self.emit(out);
    }
}

/// Retries queued messages every so often, for servers that refused them for a while.
pub(crate) fn spawn_retry(shared: Arc<Shared>) {
    crate::rt::spawn(async move {
        let mut tick = crate::rt::Interval::new(RETRY_EVERY);
        tick.tick().await;
        loop {
            tick.tick().await;
            shared.dms.retry(&shared.identity.read().unwrap());
        }
    });
}

/// Folds what you send into its conversation's file later, away from everything else. Does nothing
/// while you send nothing.
#[cfg(not(web))]
pub(crate) fn spawn_folding(shared: Arc<Shared>) {
    crate::rt::spawn(async move {
        loop {
            shared.dms.sent.notified().await;
            loop {
                crate::rt::sleep(FOLD_AFTER / 2).await;
                let shared = shared.clone();
                if !tokio::task::spawn_blocking(move || shared.dms.fold(FOLD_AFTER)).await.unwrap_or(false) {
                    break;
                }
            }
        }
    });
}

/// Registers a connection for DMs and files, and unregisters it when dropped (however the connection
/// task ends).
pub(crate) struct LinkGuard {
    pub shared: Arc<Shared>,
    pub server: ServerId,
    pub conn: usize,
}

impl Drop for LinkGuard {
    fn drop(&mut self) {
        self.shared.dms.disconnected(self.server, self.conn);
        self.shared.files.disconnected(self.server, self.conn);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    mod sent;

    fn temp_dir() -> PathBuf {
        let mut tag = [0u8; 8];
        getrandom::fill(&mut tag).unwrap();
        std::env::temp_dir().join(format!("fireside-dms-test-{}", hex::encode(tag)))
    }

    struct Side {
        identity: Identity,
        dms: Dms,
        events: Arc<Mutex<Vec<DmEvent>>>,
        dir: PathBuf,
    }

    impl Drop for Side {
        fn drop(&mut self) {
            let _ = crate::fs::remove_dir_all(&self.dir);
        }
    }

    fn side(name: &str) -> Side {
        let events: Arc<Mutex<Vec<DmEvent>>> = Arc::default();
        let sink_events = events.clone();
        let sink: Sink = Arc::new(move |e| {
            if let Event::Dm(e) = e {
                sink_events.lock().unwrap().push(e);
            }
        });
        let dir = temp_dir();
        Side { identity: Identity::generate(name).unwrap(), dms: Dms::load(dir.clone(), sink), events, dir }
    }

    fn info(identity: &Identity, session: SessionId) -> UserInfo {
        UserInfo {
            session,
            uid: identity.uid().to_string(),
            nickname: identity.nickname.clone(),
            avatar: None,
            roles: vec![],
            first_seen: 0,
            voice_channel: None,
            voice: Default::default(),
            security_level: identity.security_level(),
            profile: Default::default(),
            public_key: identity.public_key(),
            presence: Default::default(),
            idle: false,
            entry_sound: None,
        }
    }

    fn server_info() -> ServerInfo {
        ServerInfo {
            name: "test".into(),
            motd: String::new(),
            min_security_level: 0,
            icon: None,
            emoji: Vec::new(),
            direct_messages: true,
            sounds: Vec::new(),
            attachments: Some(fireside_proto::AttachmentLimits { max_bytes: 1 << 20 }),
        }
    }

    fn conversation(side: &Side, peer: &Identity) -> Conversation {
        side.dms.inner.lock().unwrap().conversations[&peer.uid().to_string()].data.clone()
    }

    /// Pretends a server stored and delivered everything `from` sent.
    fn deliver(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<ClientMsg>,
        from: &Identity,
        first_id: i64,
    ) -> (Vec<Dm>, Vec<[u8; 24]>) {
        let mut dms = Vec::new();
        let mut nonces = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            if let ClientMsg::SendDm { sealed, .. } = msg {
                nonces.push(sealed.nonce);
                dms.push(Dm {
                    id: first_id + dms.len() as i64,
                    from_uid: from.uid().to_string(),
                    from_public_key: from.public_key(),
                    sealed,
                    stored_at: 0,
                });
            }
        }
        (dms, nonces)
    }

    #[test]
    fn sends_receives_dedupes_and_persists() {
        let alice = side("alice");
        let bob = side("bob");
        let (a_tx, mut a_rx) = tokio::sync::mpsc::unbounded_channel();
        let (b_tx, mut b_rx) = tokio::sync::mpsc::unbounded_channel();
        let users = [info(&alice.identity, 1), info(&bob.identity, 2)];
        alice.dms.connected(1, 1, &server_info(), &users, a_tx, &alice.identity);
        bob.dms.connected(1, 1, &server_info(), &users, b_tx, &bob.identity);

        let bob_uid = bob.identity.uid().to_string();
        alice.dms.command(DmCommand::Open { server: 1, uid: bob_uid.clone() }, &alice.identity);
        alice
            .dms
            .command(DmCommand::Send { peer: bob_uid.clone(), body: "hi bob".into(), reply: None }, &alice.identity);
        let (dms, nonces) = deliver(&mut a_rx, &alice.identity, 10);
        assert_eq!(dms.len(), 1);
        assert!(conversation(&alice, &bob.identity).messages[0].queued());

        // The server confirms it stored the message.
        alice.dms.observe(1, ServerMsg::DmStored { to: bob_uid.clone(), nonce: nonces[0] }, &alice.identity);
        assert_eq!(conversation(&alice, &bob.identity).messages[0].stored_on, vec![1]);

        // Bob gets it twice (through two servers): one copy, both acknowledged.
        bob.dms.observe(1, ServerMsg::DirectMessages(dms.clone()), &bob.identity);
        let mut again = dms[0].clone();
        again.id = 77;
        bob.dms.observe(1, ServerMsg::DirectMessages(vec![again]), &bob.identity);
        let c = conversation(&bob, &alice.identity);
        assert_eq!(c.messages.len(), 1);
        assert_eq!(c.messages[0].body, "hi bob");
        assert!(!c.messages[0].outgoing);
        assert_eq!(c.unread, 1);
        assert_eq!(c.contact.nickname, "alice");
        let acks: Vec<i64> = std::iter::from_fn(|| b_rx.try_recv().ok())
            .flat_map(|m| match m {
                ClientMsg::AckDms { ids } => ids,
                _ => vec![],
            })
            .collect();
        assert_eq!(acks, vec![10, 77]);

        // A reloaded store has the same conversation.
        let reloaded = Dms::load(bob.dir.clone(), Arc::new(|_| {}));
        let back = reloaded.inner.lock().unwrap().conversations[&alice.identity.uid().to_string()].data.clone();
        assert_eq!(back, c);
    }

    #[test]
    fn replies_carry_their_preview_and_persist() {
        let alice = side("alice");
        let bob = side("bob");
        let (a_tx, mut a_rx) = tokio::sync::mpsc::unbounded_channel();
        let (b_tx, _b_rx) = tokio::sync::mpsc::unbounded_channel();
        let users = [info(&alice.identity, 1), info(&bob.identity, 2)];
        alice.dms.connected(1, 1, &server_info(), &users, a_tx, &alice.identity);
        bob.dms.connected(1, 1, &server_info(), &users, b_tx, &bob.identity);
        let bob_uid = bob.identity.uid().to_string();
        alice.dms.command(DmCommand::Open { server: 1, uid: bob_uid.clone() }, &alice.identity);
        let send = |body: &str, reply| DmCommand::Send { peer: bob_uid.clone(), body: body.into(), reply };
        alice.dms.command(send("pizza\ntonight?", None), &alice.identity);
        let first = conversation(&alice, &bob.identity).messages[0].id;
        alice.dms.command(send("or tacos", Some(first)), &alice.identity);
        // Unknown originals send as a plain message.
        alice.dms.command(send("hm", Some([7; 16])), &alice.identity);

        let (dms, _) = deliver(&mut a_rx, &alice.identity, 1);
        bob.dms.observe(1, ServerMsg::DirectMessages(dms), &bob.identity);
        let got = conversation(&bob, &alice.identity);
        let reply = got.messages[1].reply.clone().unwrap();
        assert_eq!(reply.id, first);
        assert_eq!(reply.author_uid, alice.identity.uid().to_string());
        assert_eq!(reply.snippet, "pizza tonight?");
        assert_eq!(got.messages[2].reply, None);

        let reloaded = Dms::load(bob.dir.clone(), Arc::new(|_| {}));
        let back = reloaded.inner.lock().unwrap().conversations[&alice.identity.uid().to_string()].data.clone();
        assert_eq!(back, got);
    }

    fn file(n: u8) -> DmAttachment {
        DmAttachment {
            id: AttachmentId([n; 16]),
            key: [n; 32],
            name: format!("private-{n}.png"),
            media_type: "image/png".into(),
            size: 99,
            preview: None,
        }
    }

    /// [`Inner::update_reachable`] as it was: every contact against everyone on every server.
    fn all_reachable(inner: &Inner) -> BTreeSet<String> {
        let reached = |c: &Contact| {
            inner.links.iter().any(|(id, link)| {
                link.enabled && (link.online.values().any(|p| p.uid == c.uid) || c.seen_on.contains(id))
            })
        };
        inner.conversations.values().map(|c| &c.data.contact).filter(|c| reached(c)).map(|c| c.uid.clone()).collect()
    }

    /// Everything that can change who's reachable, in any order: after each step, what the UI was
    /// told is what looking at everything again gives.
    #[test]
    fn whos_reachable_is_never_out_of_date() {
        let everyone: Vec<Identity> = (0..6).map(|n| Identity::generate(format!("user {n}")).unwrap()).collect();
        let me = Identity::generate("me").unwrap();
        let mut changes = 0;
        for seed in 1..=60u64 {
            let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15);
            let mut pick = |n: usize| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state >> 32) as usize % n
            };
            let mine = side("me");
            let other_dir = temp_dir();
            let mut dirs = [mine.dir.clone(), other_dir.clone()];
            let mut told = BTreeSet::new();
            let mut sent = HashMap::new();
            let mut next_id = 0;
            for step in 0..150 {
                let server = pick(3) as ServerId + 1;
                let session = pick(4) as SessionId + 1;
                let who = &everyone[pick(everyone.len())];
                let peer = who.uid().to_string();
                let dm_info = ServerInfo { direct_messages: pick(4) > 0, ..server_info() };
                // Sometimes under a key that isn't theirs, which counts as nobody.
                let mut user = info(who, session);
                user.nickname = format!("called {}", pick(3));
                if pick(8) == 0 {
                    user.public_key = [1; 32];
                }
                let observe = |msg| mine.dms.observe(server, msg, &me);
                match pick(14) {
                    // Also in place of a connection that's still there.
                    0 | 1 => {
                        let users: Vec<UserInfo> =
                            (0..pick(4)).map(|n| info(&everyone[pick(everyone.len())], n as SessionId + 1)).collect();
                        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
                        mine.dms.connected(server, pick(2), &dm_info, &users, tx, &me);
                        sent.insert(server, rx);
                    }
                    // Or one that was replaced already, which changes nothing.
                    2 => mine.dms.disconnected(server, pick(2)),
                    3 => drop(observe(ServerMsg::UserJoined(user))),
                    4 => drop(observe(ServerMsg::UserUpdated(user))),
                    5 => drop(observe(ServerMsg::UserLeft { session })),
                    6 => drop(observe(ServerMsg::ServerUpdated(dm_info))),
                    7 => {
                        next_id += 1;
                        let dm = dm_from(who, &me, next_id, "hello");
                        observe(ServerMsg::DirectMessages(vec![dm]));
                    }
                    8 => mine.dms.command(DmCommand::Open { server, uid: peer }, &me),
                    9 | 10 => mine.dms.command(DmCommand::Send { peer, body: "hi".into(), reply: None }, &me),
                    11 => mine.dms.command(DmCommand::MarkRead { peer }, &me),
                    12 => {
                        let asked = sent.get_mut(&server).and_then(|rx| {
                            std::iter::from_fn(|| rx.try_recv().ok()).find_map(|m| match m {
                                ClientMsg::SendDm { to, sealed, .. } => Some((to, sealed.nonce)),
                                _ => None,
                            })
                        });
                        let Some((to, nonce)) = asked else { continue };
                        observe(match pick(4) {
                            0 => ServerMsg::DmStored { to, nonce },
                            1 => ServerMsg::DmRejected { to, nonce, reason: DmRejectReason::Disabled },
                            _ => ServerMsg::DmRejected { to, nonce, reason: DmRejectReason::UnknownRecipient },
                        });
                    }
                    // Another identity and its conversations, now and then.
                    _ if pick(4) == 0 => {
                        dirs.reverse();
                        mine.dms.switch(dirs[0].clone());
                        mine.dms.emit(vec![DmEvent::Reachable(BTreeSet::new())]);
                    }
                    _ => {}
                }
                let inner = mine.dms.inner.lock().unwrap();
                let mut news = 0;
                for event in mine.events.lock().unwrap().drain(..) {
                    if let DmEvent::Reachable(now) = event {
                        news += usize::from(now != told);
                        told = now;
                    }
                }
                assert!(news <= 1);
                changes += news;
                assert_eq!(told, all_reachable(&inner), "seed {seed}, step {step}");
                assert_eq!(told, inner.reachable);
                assert!(matches!(inner.unsure, Unsure::Nobody));
            }
            let _ = std::fs::remove_dir_all(&other_dir);
        }
        assert!(changes > 500, "only {changes} changes, which tests little");
    }

    /// A conversation that couldn't be read at first, and is once a server is connected.
    #[test]
    fn someone_whose_conversation_is_read_later_can_be_reached() {
        let (alice, bob, _rx) = two_servers();
        let peer = bob.identity.uid().to_string();
        let path = alice.dms.path_for(&peer).unwrap();
        {
            let mut inner = alice.dms.inner.lock().unwrap();
            inner.conversations.remove(&peer).unwrap();
            assert!(inner.reachable.remove(&peer));
            alice.dms.unreadable.lock().unwrap().insert(path, Unreadable::default());
        }
        alice.events.lock().unwrap().clear();
        alice.dms.observe(1, ServerMsg::Typing { channel: 1, session: 1 }, &alice.identity);
        let inner = alice.dms.inner.lock().unwrap();
        assert!(inner.conversations.contains_key(&peer));
        assert_eq!(inner.reachable, all_reachable(&inner));
        let told = |e: &DmEvent| matches!(e, DmEvent::Reachable(now) if now.contains(&peer));
        assert!(alice.events.lock().unwrap().iter().any(told));
    }

    /// What a message that has nothing to do with direct messages costs, such as someone typing.
    #[test]
    #[ignore = "a timing"]
    fn time_any_other_message() {
        let me = Identity::generate("me").unwrap();
        let person = |n: usize| {
            use sha2::{Digest, Sha256};
            let public_key: [u8; 32] = Sha256::digest(n.to_le_bytes()).into();
            let uid = Uid::from_public_key(&public_key).to_string();
            UserInfo { session: n as SessionId, uid, public_key, ..info(&me, 0) }
        };
        for (contacts, servers, online) in [(5, 1, 20), (20, 3, 50), (100, 5, 500), (500, 20, 500)] {
            let mine = side("me");
            for n in 0..contacts {
                let UserInfo { uid, public_key, nickname, .. } = person(n);
                let seen_on = [(n % servers) as ServerId].into();
                let contact = Contact { uid: uid.clone(), public_key, nickname, avatar: None, seen_on };
                let conv = Conv::new(Conversation { contact, messages: Vec::new(), unread: 0 });
                mine.dms.inner.lock().unwrap().conversations.insert(uid, conv);
            }
            let mut open = Vec::new();
            let start = Instant::now();
            for server in 0..servers {
                // One contact, and strangers.
                let users: Vec<UserInfo> =
                    (0..online).map(|n| person(if n == 0 { server } else { 1000 * (server + 1) + n })).collect();
                let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
                open.push(rx);
                mine.dms.connected(server as ServerId, 1, &server_info(), &users, tx, &me);
            }
            println!(
                "{contacts} contacts, {servers} servers of {online}: connecting to them all {:?}",
                start.elapsed()
            );
            let typing = ServerMsg::Typing { channel: 1, session: 1 };
            for (what, msg) in [("someone typing", typing), ("a contact muting", ServerMsg::UserUpdated(person(0)))] {
                let mut took: Vec<Duration> = (0..200)
                    .map(|_| {
                        let msg = msg.clone();
                        let start = Instant::now();
                        std::hint::black_box(mine.dms.observe(0, msg, &me));
                        start.elapsed()
                    })
                    .collect();
                took.sort_unstable();
                println!("  {what}: median {:?}, worst {:?}", took[100], took[199]);
            }
        }
    }

    /// Alice and Bob in a conversation on servers 1 and 2, and what Alice sends to each.
    fn two_servers() -> (Side, Side, [tokio::sync::mpsc::UnboundedReceiver<ClientMsg>; 2]) {
        let (alice, bob) = (side("alice"), side("bob"));
        let users = [info(&alice.identity, 1), info(&bob.identity, 2)];
        let rx = [1, 2].map(|server| {
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            alice.dms.connected(server, 1, &server_info(), &users, tx, &alice.identity);
            let (tx, _) = tokio::sync::mpsc::unbounded_channel();
            bob.dms.connected(server, 1, &server_info(), &users, tx, &bob.identity);
            rx
        });
        alice.dms.command(DmCommand::Open { server: 1, uid: bob.identity.uid().to_string() }, &alice.identity);
        (alice, bob, rx)
    }

    #[test]
    fn files_travel_sealed_and_persist() {
        let (alice, bob, [mut rx, mut other]) = two_servers();
        let bob_uid = bob.identity.uid().to_string();
        assert_eq!(alice.dms.targets(&bob_uid), [1, 2]);
        assert!(alice.dms.targets("nobody").is_empty());
        let preview = DmPreview { id: AttachmentId([3; 16]), key: [3; 32], size: 9 };
        let files = vec![DmAttachment { preview: Some(preview), ..file(1) }, file(2)];
        alice.dms.send_with_files(&bob_uid, " ".into(), None, files.clone(), vec![1], &alice.identity).unwrap();
        let sent = rx.try_recv().unwrap();
        let ClientMsg::SendDm { sealed, attachments, .. } = &sent else { panic!("{sent:?}") };
        assert_eq!(*attachments, [file(1).id, file(2).id, AttachmentId([3; 16])], "previews last");
        // Neither the names nor the keys are anywhere the server can see.
        let seen = format!("{sent:?}");
        assert!(!seen.contains("private") && !seen.contains("image/png"));
        for secret in [&b"private-1.png"[..], &[1; 32], &[3; 32]] {
            assert!(!sealed.ciphertext.windows(secret.len()).any(|w| w == secret));
        }
        assert!(other.try_recv().is_err(), "not to a server that doesn't have the files");

        let dm = Dm {
            id: 1,
            from_uid: alice.identity.uid().to_string(),
            from_public_key: alice.identity.public_key(),
            sealed: sealed.clone(),
            stored_at: 0,
        };
        bob.dms.observe(1, ServerMsg::DirectMessages(vec![dm]), &bob.identity);
        let got = conversation(&bob, &alice.identity);
        assert_eq!(got.messages[0].attachments, files);
        assert_eq!(got.messages[0].body, "", "the names in place of text are only for older clients");

        // Both sides still have them after a restart: from the journal, and from the file.
        for (side, peer) in [(&bob, &alice.identity), (&alice, &bob.identity)] {
            let reloaded = Dms::load(side.dir.clone(), Arc::new(|_| {}));
            let back = reloaded.inner.lock().unwrap().conversations[&peer.uid().to_string()].data.clone();
            assert_eq!(back, conversation(side, peer));
            assert_eq!(back.messages[0].attachments, files);
        }
        // A reply to it says there was a file.
        let first = got.messages[0].id;
        alice.dms.command(DmCommand::Send { peer: bob_uid, body: "see?".into(), reply: Some(first) }, &alice.identity);
        assert_eq!(conversation(&alice, &bob.identity).messages[1].reply.as_ref().unwrap().images, 2);
    }

    #[test]
    fn older_clients_read_the_names_of_files() {
        let (alice, bob, [mut rx, _]) = two_servers();
        let bob_uid = bob.identity.uid().to_string();
        let long = "x".repeat(MAX_TEXT_LEN);
        for body in ["look", "", &long] {
            alice.dms.send_with_files(&bob_uid, body.into(), None, vec![file(1)], vec![1], &alice.identity).unwrap();
        }
        let key = bob.identity.dm_key(&alice.identity.uid(), &alice.identity.public_key()).unwrap();
        let bodies: Vec<String> = deliver(&mut rx, &alice.identity, 1)
            .0
            .into_iter()
            .map(|dm| {
                let SealedDm { format, nonce, ciphertext } = dm.sealed;
                let plain = key.open(&Sealed { format, nonce, ciphertext }, false).unwrap();
                DmEnvelope::from_bytes(&plain).expect("still a message they can read").body
            })
            .collect();
        assert_eq!(bodies, ["look\n[attached: private-1.png]", "[attached: private-1.png]", &long]);
    }

    #[test]
    fn a_message_whose_files_are_gone_stops_trying() {
        let (alice, bob, [mut rx, mut other]) = two_servers();
        let bob_uid = bob.identity.uid().to_string();
        alice.dms.send_with_files(&bob_uid, "look".into(), None, vec![file(1)], vec![1, 2], &alice.identity).unwrap();
        let reject = |server, nonce| {
            let reason = DmRejectReason::FilesMissing;
            alice.dms.observe(server, ServerMsg::DmRejected { to: bob_uid.clone(), nonce, reason }, &alice.identity);
        };
        reject(1, deliver(&mut rx, &alice.identity, 1).1[0]);
        let m = &conversation(&alice, &bob.identity).messages[0];
        assert!(m.queued() && !m.files_lost(), "the other server may still take it");
        reject(2, deliver(&mut other, &alice.identity, 1).1[0]);
        assert!(conversation(&alice, &bob.identity).messages[0].files_lost());
        alice.dms.retry(&alice.identity);
        assert!(rx.try_recv().is_err() && other.try_recv().is_err());
    }

    #[test]
    fn files_count_towards_what_a_stranger_can_store_here() {
        let plain = DmMessage {
            id: [0; 16],
            outgoing: false,
            sent_at: 0,
            body: String::new(),
            stored_on: vec![],
            reply: None,
            attachments: vec![],
            files_on: vec![],
        };
        let with = DmMessage { attachments: vec![file(1); 10], ..plain.clone() };
        assert!(cost(&with) > cost(&plain) + 10 * MESSAGE_OVERHEAD);
    }

    #[test]
    fn queues_offline_and_flushes_when_a_shared_server_connects() {
        let alice = side("alice");
        let bob = side("bob");
        let (a_tx, mut a_rx) = tokio::sync::mpsc::unbounded_channel();
        let users = [info(&alice.identity, 1), info(&bob.identity, 2)];
        alice.dms.connected(1, 1, &server_info(), &users, a_tx, &alice.identity);
        let bob_uid = bob.identity.uid().to_string();
        alice.dms.command(DmCommand::Open { server: 1, uid: bob_uid.clone() }, &alice.identity);
        alice.dms.disconnected(1, 1);
        assert!(!alice.dms.inner.lock().unwrap().reachable.contains(&bob_uid));

        alice
            .dms
            .command(DmCommand::Send { peer: bob_uid.clone(), body: "later".into(), reply: None }, &alice.identity);
        while let Ok(msg) = a_rx.try_recv() {
            assert!(!matches!(msg, ClientMsg::SendDm { .. }), "nothing goes out while offline");
        }
        assert!(conversation(&alice, &bob.identity).messages[0].queued());

        // Server 1 comes back without Bob online: he's been seen there, so it goes there.
        let (a_tx, mut a_rx) = tokio::sync::mpsc::unbounded_channel();
        alice.dms.connected(1, 2, &server_info(), &[info(&alice.identity, 5)], a_tx, &alice.identity);
        assert!(alice.dms.inner.lock().unwrap().reachable.contains(&bob_uid));
        let (dms, _) = deliver(&mut a_rx, &alice.identity, 1);
        assert_eq!(dms.len(), 1);
        bob.dms.observe(1, ServerMsg::DirectMessages(dms), &bob.identity);
        assert_eq!(conversation(&bob, &alice.identity).messages[0].body, "later");
    }

    #[test]
    fn remembers_every_shared_server() {
        let alice = side("alice");
        let bob = side("bob");
        let users = [info(&alice.identity, 1), info(&bob.identity, 2)];
        let (tx1, _rx1) = tokio::sync::mpsc::unbounded_channel();
        let (tx2, _rx2) = tokio::sync::mpsc::unbounded_channel();
        alice.dms.connected(1, 1, &server_info(), &users, tx1, &alice.identity);
        alice.dms.connected(2, 2, &server_info(), &users, tx2, &alice.identity);
        let bob_uid = bob.identity.uid().to_string();
        // Opened from server 1, but Bob is on both, so both are offline routes to him.
        alice.dms.command(DmCommand::Open { server: 1, uid: bob_uid.clone() }, &alice.identity);
        assert_eq!(conversation(&alice, &bob.identity).contact.seen_on, BTreeSet::from([1, 2]));
    }

    /// A server only has to list someone to be sent their messages, and its "stored" proves
    /// nothing. Whatever it says, the servers the two really share still get the message.
    #[test]
    fn a_server_that_confirms_and_discards_cannot_swallow_a_message() {
        let alice = side("alice");
        let bob = side("bob");
        let bob_uid = bob.identity.uid().to_string();
        let users = [info(&alice.identity, 1), info(&bob.identity, 2)];
        let send = |body: &str| DmCommand::Send { peer: bob_uid.clone(), body: body.into(), reply: None };

        // Server 1 is honest and both are on it. The conversation starts there, then it drops.
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        alice.dms.connected(1, 1, &server_info(), &users, tx, &alice.identity);
        alice.dms.command(DmCommand::Open { server: 1, uid: bob_uid.clone() }, &alice.identity);
        alice.dms.disconnected(1, 1);

        // Server 2 is hostile. Bob has never been there; it lists him anyway, with his real key
        // (which is public), and that alone makes it a route.
        let (tx, mut hostile_rx) = tokio::sync::mpsc::unbounded_channel();
        alice.dms.connected(2, 1, &server_info(), &users, tx, &alice.identity);
        assert!(conversation(&alice, &bob.identity).contact.seen_on.contains(&2));

        // Alice writes while only the hostile server is connected. It confirms, and discards.
        alice.dms.command(send("meet at eight"), &alice.identity);
        let (discarded, nonces) = deliver(&mut hostile_rx, &alice.identity, 1);
        assert_eq!(discarded.len(), 1);
        alice.dms.observe(2, ServerMsg::DmStored { to: bob_uid.clone(), nonce: nonces[0] }, &alice.identity);
        assert_eq!(conversation(&alice, &bob.identity).messages[0].stored_on, vec![2]);

        // The honest server comes back, without Bob online. It's offered the message too.
        let (tx, mut honest_rx) = tokio::sync::mpsc::unbounded_channel();
        alice.dms.connected(1, 2, &server_info(), &[info(&alice.identity, 5)], tx, &alice.identity);
        let (dms, nonces) = deliver(&mut honest_rx, &alice.identity, 1);
        assert_eq!(dms.len(), 1, "the honest server gets the message whatever the other one said");
        bob.dms.observe(1, ServerMsg::DirectMessages(dms), &bob.identity);
        assert_eq!(conversation(&bob, &alice.identity).messages[0].body, "meet at eight");

        // Once it's stored there as well, nothing is left to offer anyone.
        alice.dms.observe(1, ServerMsg::DmStored { to: bob_uid.clone(), nonce: nonces[0] }, &alice.identity);
        assert_eq!(conversation(&alice, &bob.identity).messages[0].stored_on, vec![2, 1]);
        assert!(alice.dms.inner.lock().unwrap().owed.is_empty());
        alice.dms.retry(&alice.identity);
        assert!(deliver(&mut honest_rx, &alice.identity, 1).0.is_empty());
        assert!(deliver(&mut hostile_rx, &alice.identity, 1).0.is_empty());
    }

    /// Refusing for now and dropping the connection are the ordinary ways a server misses a
    /// message. Another server's confirmation mustn't end the retries it would otherwise get.
    #[test]
    fn a_server_that_refused_or_never_answered_is_offered_the_message_again() {
        let alice = side("alice");
        let bob = side("bob");
        let bob_uid = bob.identity.uid().to_string();
        let users = [info(&alice.identity, 1), info(&bob.identity, 2)];
        let (tx1, mut rx1) = tokio::sync::mpsc::unbounded_channel();
        let (tx2, mut rx2) = tokio::sync::mpsc::unbounded_channel();
        alice.dms.connected(1, 1, &server_info(), &users, tx1, &alice.identity);
        alice.dms.connected(2, 1, &server_info(), &users, tx2, &alice.identity);
        alice.dms.command(DmCommand::Open { server: 1, uid: bob_uid.clone() }, &alice.identity);
        alice
            .dms
            .command(DmCommand::Send { peer: bob_uid.clone(), body: "hello".into(), reply: None }, &alice.identity);
        let stored = |nonce| ServerMsg::DmStored { to: bob_uid.clone(), nonce };
        let asked = |rx: &mut tokio::sync::mpsc::UnboundedReceiver<ClientMsg>| deliver(rx, &alice.identity, 1).1;

        // Both are sent it. Server 2 confirms; server 1 is busy and refuses.
        let (first, second) = (asked(&mut rx1), asked(&mut rx2));
        assert_eq!((first.len(), second.len()), (1, 1));
        alice.dms.observe(2, stored(second[0]), &alice.identity);
        let refusal =
            ServerMsg::DmRejected { to: bob_uid.clone(), nonce: first[0], reason: DmRejectReason::RateLimited };
        alice.dms.observe(1, refusal, &alice.identity);

        // The next retry offers it to server 1 again, and only to server 1.
        alice.dms.retry(&alice.identity);
        assert_eq!(asked(&mut rx1).len(), 1);
        assert!(asked(&mut rx2).is_empty());
        // While that's unanswered it isn't sent a second time.
        alice.dms.retry(&alice.identity);
        assert!(asked(&mut rx1).is_empty());

        // The connection drops before server 1 answers. When it's back, it's offered once more.
        alice.dms.disconnected(1, 1);
        let (tx1, mut rx1) = tokio::sync::mpsc::unbounded_channel();
        alice.dms.connected(1, 2, &server_info(), &users, tx1, &alice.identity);
        let again = asked(&mut rx1);
        assert_eq!(again.len(), 1);
        alice.dms.observe(1, stored(again[0]), &alice.identity);
        assert_eq!(conversation(&alice, &bob.identity).messages[0].stored_on, vec![2, 1]);
        alice.dms.retry(&alice.identity);
        assert!(asked(&mut rx1).is_empty());
        assert!(asked(&mut rx2).is_empty());
    }

    /// A server that starts listing someone gets what's written from then on. Handing it earlier
    /// messages too would tell any server how much you've been writing to whoever it lists.
    #[test]
    fn a_server_the_peer_turns_up_on_later_is_not_offered_older_messages() {
        let alice = side("alice");
        let bob = side("bob");
        let bob_uid = bob.identity.uid().to_string();
        let users = [info(&alice.identity, 1), info(&bob.identity, 2)];
        let send = |body: &str| DmCommand::Send { peer: bob_uid.clone(), body: body.into(), reply: None };
        let (tx1, mut rx1) = tokio::sync::mpsc::unbounded_channel();
        alice.dms.connected(1, 1, &server_info(), &users, tx1, &alice.identity);
        alice.dms.command(DmCommand::Open { server: 1, uid: bob_uid.clone() }, &alice.identity);
        alice.dms.command(send("first"), &alice.identity);
        let (_, nonces) = deliver(&mut rx1, &alice.identity, 1);
        alice.dms.observe(1, ServerMsg::DmStored { to: bob_uid.clone(), nonce: nonces[0] }, &alice.identity);

        // Server 2 connects and lists Bob, which makes it a route.
        let (tx2, mut rx2) = tokio::sync::mpsc::unbounded_channel();
        alice.dms.connected(2, 1, &server_info(), &users, tx2, &alice.identity);
        assert!(conversation(&alice, &bob.identity).contact.seen_on.contains(&2));
        alice.dms.retry(&alice.identity);
        assert!(deliver(&mut rx2, &alice.identity, 1).0.is_empty(), "the message from before isn't offered");

        // What's written now goes to both.
        alice.dms.command(send("second"), &alice.identity);
        assert_eq!(deliver(&mut rx1, &alice.identity, 1).0.len(), 1);
        assert_eq!(deliver(&mut rx2, &alice.identity, 1).0.len(), 1);
    }

    #[test]
    fn a_substituted_key_from_the_server_is_ignored() {
        let alice = side("alice");
        let bob = Identity::generate("bob").unwrap();
        let mallory = Identity::generate("mallory").unwrap();
        let (a_tx, _a_rx) = tokio::sync::mpsc::unbounded_channel();
        // The server claims Bob's UID with Mallory's key.
        let mut fake = info(&bob, 2);
        fake.public_key = mallory.public_key();
        alice.dms.connected(1, 1, &server_info(), &[fake], a_tx, &alice.identity);
        alice.dms.command(DmCommand::Open { server: 1, uid: bob.uid().to_string() }, &alice.identity);
        assert!(alice.dms.inner.lock().unwrap().conversations.is_empty());
        assert!(matches!(alice.events.lock().unwrap().last(), Some(DmEvent::Problem { .. })));

        // A delivered DM whose sender key doesn't hash to the sender UID is dropped (and acked).
        let forged = Dm {
            id: 1,
            from_uid: bob.uid().to_string(),
            from_public_key: mallory.public_key(),
            sealed: SealedDm { format: 1, nonce: [0; 24], ciphertext: vec![0; 40] },
            stored_at: 0,
        };
        alice.dms.observe(1, ServerMsg::DirectMessages(vec![forged]), &alice.identity);
        assert!(alice.dms.inner.lock().unwrap().conversations.is_empty());
    }

    #[test]
    fn a_replaced_connection_does_not_unregister_its_successor() {
        let alice = side("alice");
        let (tx1, _rx1) = tokio::sync::mpsc::unbounded_channel();
        let (tx2, _rx2) = tokio::sync::mpsc::unbounded_channel();
        alice.dms.connected(1, 1, &server_info(), &[], tx1, &alice.identity);
        alice.dms.connected(1, 2, &server_info(), &[], tx2, &alice.identity);
        alice.dms.disconnected(1, 1);
        assert!(alice.dms.inner.lock().unwrap().links.contains_key(&1));
        alice.dms.disconnected(1, 2);
        assert!(alice.dms.inner.lock().unwrap().links.is_empty());
    }

    /// A DM from `from` to `to` as a server would deliver it, without `from` keeping anything.
    fn dm_from(from: &Identity, to: &Identity, n: u32, body: &str) -> Dm {
        let mut id = [0u8; 16];
        id[..4].copy_from_slice(&n.to_be_bytes());
        let envelope = DmEnvelope { id, sent_at: i64::from(n), body: body.into(), extensions: Vec::new() };
        let sealed = from.dm_key(&to.uid(), &to.public_key()).unwrap().seal(&envelope.to_padded_bytes()).unwrap();
        Dm {
            id: i64::from(n),
            from_uid: from.uid().to_string(),
            from_public_key: from.public_key(),
            sealed: SealedDm { format: sealed.format, nonce: sealed.nonce, ciphertext: sealed.ciphertext },
            stored_at: 0,
        }
    }

    /// Bob, connected to server 1, and what his client sends it.
    fn bob_online() -> (Side, tokio::sync::mpsc::UnboundedReceiver<ClientMsg>) {
        let bob = side("bob");
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        bob.dms.connected(1, 1, &server_info(), &[info(&bob.identity, 2)], tx, &bob.identity);
        (bob, rx)
    }

    /// Each acknowledgement sent so far, as its list of ids.
    fn acks(rx: &mut tokio::sync::mpsc::UnboundedReceiver<ClientMsg>) -> Vec<Vec<i64>> {
        std::iter::from_fn(|| rx.try_recv().ok())
            .filter_map(|m| match m {
                ClientMsg::AckDms { ids } => Some(ids),
                _ => None,
            })
            .collect()
    }

    fn files(side: &Side, peer: &Identity) -> (PathBuf, PathBuf) {
        let file = side.dir.join(file_name(&peer.uid().to_string()).unwrap());
        (file.clone(), file.with_extension("journal"))
    }

    fn reloaded(side: &Side, peer: &Identity) -> Conversation {
        let dms = Dms::load(side.dir.clone(), Arc::new(|_| {}));
        dms.inner.lock().unwrap().conversations[&peer.uid().to_string()].data.clone()
    }

    #[test]
    fn arriving_messages_are_appended_not_rewritten() {
        let alice = Identity::generate("alice").unwrap();
        let (bob, mut rx) = bob_online();
        let (file, journal) = files(&bob, &alice);

        // The first message makes the conversation, which is written whole.
        bob.dms.observe(1, ServerMsg::DirectMessages(vec![dm_from(&alice, &bob.identity, 0, "hi")]), &bob.identity);
        let written = std::fs::read(&file).unwrap();
        assert!(!journal.exists());

        // The rest cost only their own size: the file is left alone, and the journal grows by a
        // line each.
        let mut sizes = Vec::new();
        for n in 1..=50 {
            let dm = dm_from(&alice, &bob.identity, n, &format!("message {n}"));
            bob.dms.observe(1, ServerMsg::DirectMessages(vec![dm]), &bob.identity);
            sizes.push(std::fs::metadata(&journal).unwrap().len());
        }
        assert_eq!(std::fs::read(&file).unwrap(), written);
        assert_eq!(std::fs::read_to_string(&journal).unwrap().lines().filter(|l| !l.is_empty()).count(), 50);
        let steps: Vec<u64> = sizes.windows(2).map(|w| w[1] - w[0]).collect();
        assert!(steps.iter().all(|step| *step < 200), "each append is one short line: {steps:?}");
        // Each is acknowledged once it's there.
        assert_eq!(acks(&mut rx).concat(), (0..=50).collect::<Vec<i64>>());

        // Loading reads both, and folds the journal into the file.
        let c = conversation(&bob, &alice);
        assert_eq!((c.messages.len(), c.unread), (51, 51));
        assert_eq!(reloaded(&bob, &alice), c);
        assert!(!journal.exists());
        assert_eq!(reloaded(&bob, &alice), c);

        // Reading is a line in the journal too (the app marks an open conversation read as each
        // message comes in), and it's remembered.
        let alice_uid = alice.uid().to_string();
        let arrive = |n: u32| {
            let dm = dm_from(&alice, &bob.identity, n, "more");
            bob.dms.observe(1, ServerMsg::DirectMessages(vec![dm]), &bob.identity);
        };
        arrive(51);
        let written = std::fs::read(&file).unwrap();
        bob.dms.command(DmCommand::MarkRead { peer: alice_uid.clone() }, &bob.identity);
        assert_eq!(std::fs::read(&file).unwrap(), written);
        assert_eq!(std::fs::read_to_string(&journal).unwrap().lines().filter(|l| !l.is_empty()).count(), 2);
        assert_eq!(conversation(&bob, &alice).unread, 0);
        arrive(52);
        let c = reloaded(&bob, &alice);
        assert_eq!((c.messages.len(), c.unread), (53, 1));

        // Writing the conversation for another reason (here: answering) takes the journal with it.
        arrive(53);
        assert!(journal.exists());
        bob.dms.command(DmCommand::Send { peer: alice_uid, body: "hello".into(), reply: None }, &bob.identity);
        assert!(!journal.exists());
        let c = reloaded(&bob, &alice);
        assert_eq!((c.messages.len(), c.unread), (55, 2));
        assert_eq!(c, conversation(&bob, &alice));
    }

    #[test]
    fn a_message_that_could_not_be_saved_is_not_acknowledged() {
        let alice = Identity::generate("alice").unwrap();
        let (bob, mut rx) = bob_online();
        let (_, journal) = files(&bob, &alice);
        let arrive = |n: u32| {
            let dm = dm_from(&alice, &bob.identity, n, &format!("message {n}"));
            bob.dms.observe(1, ServerMsg::DirectMessages(vec![dm]), &bob.identity);
        };
        arrive(0);
        assert_eq!(acks(&mut rx), vec![vec![0]]);

        // The journal can't be written (here: something else is in its place).
        std::fs::create_dir(&journal).unwrap();
        arrive(1);
        assert!(acks(&mut rx).is_empty(), "it isn't on disk, so the server must keep it");
        // Last, so that the copy of the conversation doesn't take the warning away again.
        let events = std::mem::take(&mut *bob.events.lock().unwrap());
        assert!(matches!(events[events.len() - 2..], [DmEvent::Conversation(_), DmEvent::NotSaved { .. }]));
        assert_eq!(conversation(&bob, &alice).messages.len(), 2);
        assert_eq!(reloaded(&bob, &alice).messages.len(), 1);

        // Writing works again. The next message takes the missed one to disk with it, and when
        // the server sends that one again it's acknowledged.
        std::fs::remove_dir(&journal).unwrap();
        arrive(2);
        assert_eq!(acks(&mut rx), vec![vec![2]]);
        assert_eq!(reloaded(&bob, &alice), conversation(&bob, &alice));
        arrive(1);
        assert_eq!(acks(&mut rx), vec![vec![1]]);
        let bodies: Vec<String> = reloaded(&bob, &alice).messages.into_iter().map(|m| m.body).collect();
        assert_eq!(bodies, ["message 0", "message 1", "message 2"]);
    }

    #[test]
    fn a_journal_cut_short_loses_only_its_last_line() {
        let alice = Identity::generate("alice").unwrap();
        let (bob, _rx) = bob_online();
        let (_, journal) = files(&bob, &alice);
        for n in 0..3 {
            let dm = dm_from(&alice, &bob.identity, n, &format!("message {n}"));
            bob.dms.observe(1, ServerMsg::DirectMessages(vec![dm]), &bob.identity);
        }
        // A crash halfway through writing the third message's line, in the middle of a character.
        let whole = std::fs::read(&journal).unwrap();
        let mut cut = whole[..whole.len() - 12].to_vec();
        cut.extend_from_slice(&[0xE2, 0x82]);
        std::fs::write(&journal, cut).unwrap();

        let c = reloaded(&bob, &alice);
        let bodies: Vec<&str> = c.messages.iter().map(|m| m.body.as_str()).collect();
        assert_eq!(bodies, ["message 0", "message 1"]);
        assert_eq!(c.unread, 2);
    }

    #[test]
    fn a_journal_that_could_not_be_folded_in_is_not_added_to() {
        let alice = Identity::generate("alice").unwrap();
        let (bob, _rx) = bob_online();
        let (file, journal) = files(&bob, &alice);
        for n in 0..3 {
            let dm = dm_from(&alice, &bob.identity, n, &format!("message {n}"));
            bob.dms.observe(1, ServerMsg::DirectMessages(vec![dm]), &bob.identity);
        }
        // A crash halfway through the last line, then a start where the file can't be written
        // (here: something else is where its temporary copy goes).
        let whole = std::fs::read(&journal).unwrap();
        std::fs::write(&journal, &whole[..whole.len() - 12]).unwrap();
        let tmp = file.with_extension("tmp");
        std::fs::create_dir(&tmp).unwrap();
        let restarted = Dms::load(bob.dir.clone(), Arc::new(|_| {}));
        std::fs::remove_dir(&tmp).unwrap();
        assert!(journal.exists(), "the journal couldn't be folded in");

        // The next message isn't written after the cut line, where it would be lost with it.
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        restarted.connected(1, 1, &server_info(), &[info(&bob.identity, 2)], tx, &bob.identity);
        let dm = dm_from(&alice, &bob.identity, 3, "message 3");
        restarted.observe(1, ServerMsg::DirectMessages(vec![dm]), &bob.identity);
        assert_eq!(acks(&mut rx), vec![vec![3]]);
        let bodies: Vec<String> = reloaded(&bob, &alice).messages.into_iter().map(|m| m.body).collect();
        assert_eq!(bodies, ["message 0", "message 1", "message 3"]);
    }

    /// What `side` has after a restart, not connected yet. Its events go where they did before.
    fn restarted(side: &Side) -> Dms {
        side.events.lock().unwrap().clear();
        Dms::load(side.dir.clone(), side.dms.sink.clone())
    }

    fn connect(dms: &Dms, me: &Identity) -> tokio::sync::mpsc::UnboundedReceiver<ClientMsg> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        dms.connected(1, 1, &server_info(), &[info(me, 2)], tx, me);
        rx
    }

    /// What the person was told since the last time this was asked.
    fn notices(side: &Side) -> Vec<String> {
        let events = std::mem::take(&mut *side.events.lock().unwrap());
        events
            .into_iter()
            .filter_map(|e| match e {
                DmEvent::Notice(text) => Some(text),
                _ => None,
            })
            .collect()
    }

    fn bodies(c: Conversation) -> Vec<String> {
        c.messages.into_iter().map(|m| m.body).collect()
    }

    /// Bob, whose conversation with Alice has message 0 in its file and message 1 in the journal.
    fn bob_with_history(alice: &Identity) -> Side {
        let (bob, _rx) = bob_online();
        for n in 0..2 {
            let dm = dm_from(alice, &bob.identity, n, &format!("message {n}"));
            bob.dms.observe(1, ServerMsg::DirectMessages(vec![dm]), &bob.identity);
        }
        bob
    }

    /// Something in a file's place that can be moved but not read, holding the file itself.
    fn block(file: &Path) {
        let away = file.with_extension("away");
        std::fs::rename(file, &away).unwrap();
        std::fs::create_dir(file).unwrap();
        std::fs::rename(&away, file.join("held")).unwrap();
    }

    fn unblock(file: &Path) {
        let away = file.with_extension("away");
        std::fs::rename(file.join("held"), &away).unwrap();
        std::fs::remove_dir(file).unwrap();
        std::fs::rename(&away, file).unwrap();
    }

    #[test]
    fn a_damaged_conversation_is_set_aside_not_replaced() {
        let alice = Identity::generate("alice").unwrap();
        let bob = bob_with_history(&alice);
        let (file, journal) = files(&bob, &alice);
        let journaled = std::fs::read(&journal).unwrap();
        let damaged = std::fs::read(&file).unwrap()[..40].to_vec();
        std::fs::write(&file, &damaged).unwrap();

        let dms = restarted(&bob);
        dms.startup(&Images::new(crate::store::ImageStore::new(bob.dir.join("images")), Arc::new(|_| {})));
        assert_eq!(notices(&bob).len(), 1);
        let mut rx = connect(&dms, &bob.identity);
        assert_eq!(std::fs::read(&file).unwrap(), damaged, "left alone until something has to be written");

        let dm = dm_from(&alice, &bob.identity, 2, "message 2");
        dms.observe(1, ServerMsg::DirectMessages(vec![dm]), &bob.identity);
        assert_eq!(acks(&mut rx), vec![vec![2]]);
        assert_eq!(std::fs::read(file.with_extension("damaged-1")).unwrap(), damaged);
        assert_eq!(std::fs::read(file.with_extension("damaged-2")).unwrap(), journaled);
        assert_eq!(notices(&bob).len(), 1);
        assert_eq!(bodies(reloaded(&bob, &alice)), ["message 2"]);
    }

    #[test]
    fn a_conversation_that_could_not_be_read_for_a_moment_comes_back() {
        let alice = Identity::generate("alice").unwrap();
        let bob = bob_with_history(&alice);
        let (file, _) = files(&bob, &alice);
        block(&file);
        let dms = restarted(&bob);
        assert!(dms.inner.lock().unwrap().conversations.is_empty());
        unblock(&file);

        let _rx = connect(&dms, &bob.identity);
        let dm = dm_from(&alice, &bob.identity, 2, "message 2");
        dms.observe(1, ServerMsg::DirectMessages(vec![dm]), &bob.identity);
        assert_eq!(bodies(reloaded(&bob, &alice)), ["message 0", "message 1", "message 2"]);
        assert!(notices(&bob).is_empty());
    }

    /// Held by a program that doesn't share it, a file can't be moved either.
    #[cfg(windows)]
    #[test]
    fn a_conversation_another_program_holds_is_not_written_over() {
        use std::os::windows::fs::OpenOptionsExt;
        let alice = Identity::generate("alice").unwrap();
        let bob = bob_with_history(&alice);
        let (file, _) = files(&bob, &alice);
        let held = std::fs::OpenOptions::new().read(true).share_mode(0).open(&file).unwrap();
        let dms = restarted(&bob);
        let mut rx = connect(&dms, &bob.identity);
        let arrive = |n: u32| {
            let dm = dm_from(&alice, &bob.identity, n, &format!("message {n}"));
            dms.observe(1, ServerMsg::DirectMessages(vec![dm]), &bob.identity);
        };
        arrive(2);
        assert!(acks(&mut rx).is_empty(), "it isn't on disk, so the server must keep it");

        drop(held);
        arrive(3);
        assert_eq!(acks(&mut rx), vec![vec![3]]);
        assert_eq!(bodies(reloaded(&bob, &alice)), ["message 0", "message 1", "message 2", "message 3"]);
    }

    /// Left when the journal couldn't be removed after a crash.
    #[test]
    fn a_line_cut_short_doesnt_take_the_next_message_with_it() {
        let alice = Identity::generate("alice").unwrap();
        let bob = bob_with_history(&alice);
        let (_, journal) = files(&bob, &alice);
        let dms = restarted(&bob);
        std::fs::write(&journal, "{\"message\":{\"id").unwrap();
        let mut rx = connect(&dms, &bob.identity);
        let dm = dm_from(&alice, &bob.identity, 2, "message 2");
        dms.observe(1, ServerMsg::DirectMessages(vec![dm]), &bob.identity);
        assert_eq!(acks(&mut rx), vec![vec![2]]);
        assert_eq!(bodies(reloaded(&bob, &alice)), ["message 0", "message 1", "message 2"]);
    }

    #[test]
    fn a_journal_that_could_not_be_read_is_not_deleted() {
        let alice = Identity::generate("alice").unwrap();
        let alice_uid = alice.uid().to_string();
        let send = || DmCommand::Send { peer: alice_uid.clone(), body: "hello".into(), reply: None };

        // For good: it's set aside before the conversation is written.
        let bob = bob_with_history(&alice);
        let (file, journal) = files(&bob, &alice);
        let journaled = std::fs::read(&journal).unwrap();
        block(&journal);
        let dms = restarted(&bob);
        dms.command(send(), &bob.identity);
        assert_eq!(std::fs::read(file.with_extension("damaged-1").join("held")).unwrap(), journaled);
        assert_eq!(notices(&bob).len(), 1);
        assert_eq!(bodies(reloaded(&bob, &alice)), ["message 0", "hello"]);

        // For a moment: what's in it is read before the conversation is written.
        let bob = bob_with_history(&alice);
        let (_, journal) = files(&bob, &alice);
        block(&journal);
        let dms = restarted(&bob);
        unblock(&journal);
        dms.command(send(), &bob.identity);
        assert!(notices(&bob).is_empty());
        assert_eq!(bodies(reloaded(&bob, &alice)), ["message 0", "message 1", "hello"]);
    }

    #[test]
    fn a_conversation_comes_back_before_its_journal() {
        let alice = Identity::generate("alice").unwrap();
        let bob = bob_with_history(&alice);
        let (file, journal) = files(&bob, &alice);
        block(&file);
        block(&journal);
        let dms = restarted(&bob);
        let here = || bodies(dms.inner.lock().unwrap().conversations[&alice.uid().to_string()].data.clone());

        unblock(&file);
        dms.retry(&bob.identity);
        assert_eq!(here(), ["message 0"]);
        assert!(journal.join("held").exists(), "left alone");

        // The rest is read, and can't be written yet (here: something else is where the temporary
        // copy goes). The warning comes last, or the conversation would take it away.
        unblock(&journal);
        let tmp = file.with_extension("tmp");
        std::fs::create_dir(&tmp).unwrap();
        bob.events.lock().unwrap().clear();
        dms.retry(&bob.identity);
        assert_eq!(here(), ["message 0", "message 1"]);
        assert!(matches!(bob.events.lock().unwrap()[..], [DmEvent::Conversation(_), DmEvent::NotSaved { .. }]));
        std::fs::remove_dir(&tmp).unwrap();
        assert_eq!(bodies(reloaded(&bob, &alice)), ["message 0", "message 1"]);
    }

    #[test]
    fn conversations_that_could_not_be_listed_are_tried_again() {
        let alice = Identity::generate("alice").unwrap();
        let bob = bob_with_history(&alice);
        // Something else is in the folder's place.
        let away = bob.dir.with_extension("away");
        std::fs::rename(&bob.dir, &away).unwrap();
        std::fs::write(&bob.dir, "").unwrap();
        let dms = restarted(&bob);
        assert!(dms.inner.lock().unwrap().conversations.is_empty());
        std::fs::remove_file(&bob.dir).unwrap();
        std::fs::rename(&away, &bob.dir).unwrap();

        dms.retry(&bob.identity);
        let c = dms.inner.lock().unwrap().conversations[&alice.uid().to_string()].data.clone();
        assert_eq!(bodies(c), ["message 0", "message 1"]);
    }

    #[test]
    fn what_happened_since_wins_over_what_is_read_later() {
        let alice = Identity::generate("alice").unwrap();
        let message = |n: u8, outgoing: bool| DmMessage {
            id: [n; 16],
            outgoing,
            sent_at: n.into(),
            body: format!("message {n}"),
            stored_on: Vec::new(),
            reply: None,
            attachments: Vec::new(),
            files_on: Vec::new(),
        };
        let conv = |messages: Vec<DmMessage>, unread: u32| {
            let contact = Contact {
                uid: alice.uid().to_string(),
                public_key: alice.public_key(),
                nickname: "alice".into(),
                avatar: None,
                seen_on: BTreeSet::new(),
            };
            Conv::new(Conversation { contact, messages, unread })
        };
        // Since the file was read without its journal, which has message 3: a server stored
        // message 2, message 1 was read and message 4 came.
        let disk = conv(vec![message(1, false), message(2, true), message(3, false)], 2);
        let stored = DmMessage { stored_on: vec![1], ..message(2, true) };
        let since = conv(vec![message(1, false), stored.clone(), message(4, false)], 1);
        let now = disk.followed_by(since, true).data;
        assert_eq!(now.messages, [message(1, false), stored, message(3, false), message(4, false)]);
        assert_eq!(now.unread, 2);
    }

    #[test]
    fn a_journal_with_a_damaged_line_is_kept() {
        let alice = Identity::generate("alice").unwrap();
        let bob = bob_with_history(&alice);
        let (file, journal) = files(&bob, &alice);
        let mut damaged = b"{\"message\":{\"id\":\n".to_vec();
        damaged.extend(std::fs::read(&journal).unwrap());
        std::fs::write(&journal, &damaged).unwrap();

        let dms = restarted(&bob);
        dms.startup(&Images::new(crate::store::ImageStore::new(bob.dir.join("images")), Arc::new(|_| {})));
        assert_eq!(notices(&bob).len(), 1);
        assert!(!journal.exists());
        assert_eq!(std::fs::read(file.with_extension("damaged-1")).unwrap(), damaged);
        assert_eq!(bodies(reloaded(&bob, &alice)), ["message 0", "message 1"]);
    }

    #[test]
    fn saving_again_takes_the_warning_away() {
        let alice = Identity::generate("alice").unwrap();
        let bob = bob_with_history(&alice);
        let (file, journal) = files(&bob, &alice);
        let arrive = || {
            let dm = dm_from(&alice, &bob.identity, 2, "message 2");
            bob.dms.observe(1, ServerMsg::DirectMessages(vec![dm]), &bob.identity);
            std::mem::take(&mut *bob.events.lock().unwrap())
        };
        std::fs::remove_file(&journal).unwrap();
        std::fs::create_dir(&journal).unwrap();
        assert!(matches!(arrive().last(), Some(DmEvent::NotSaved { .. })));
        // The server sends it again. It's here already, and now it's saved too.
        std::fs::remove_dir(&journal).unwrap();
        assert!(matches!(arrive()[..], [DmEvent::Conversation(_)]));
        assert!(std::fs::read_to_string(&file).unwrap().contains("message 2"));
    }

    #[test]
    fn a_message_in_a_newer_format_stays_with_the_server() {
        let alice = Identity::generate("alice").unwrap();
        let (bob, mut rx) = bob_online();
        let newer = |n: u32| {
            let mut dm = dm_from(&alice, &bob.identity, n, "from the future");
            dm.sealed.format += 1;
            dm
        };
        let frame = vec![newer(1), dm_from(&alice, &bob.identity, 2, "hi"), newer(3)];
        bob.dms.observe(1, ServerMsg::DirectMessages(frame.clone()), &bob.identity);
        assert_eq!(acks(&mut rx), vec![vec![2]]);
        assert_eq!(notices(&bob).len(), 1);
        // It's all sent again on the next connect, and you've been told.
        bob.dms.observe(1, ServerMsg::DirectMessages(frame), &bob.identity);
        assert!(notices(&bob).is_empty());
    }

    #[test]
    fn a_long_journal_is_folded_into_the_file() {
        let alice = Identity::generate("alice").unwrap();
        let (bob, _rx) = bob_online();
        let (file, journal) = files(&bob, &alice);
        let body = "x".repeat(1000);
        let send = |n: u32| {
            let dm = dm_from(&alice, &bob.identity, n, &body);
            bob.dms.observe(1, ServerMsg::DirectMessages(vec![dm]), &bob.identity);
        };
        send(0);
        let first = std::fs::metadata(&file).unwrap().len();
        // The journal is kept until it's a fair part of the conversation, then folded in.
        let mut journaled = 0;
        while std::fs::metadata(&file).unwrap().len() == first {
            journaled += 1;
            send(journaled);
            assert!(journaled < 1000, "the journal is never folded in");
        }
        assert!(!journal.exists());
        // Each line is the body and under 200 bytes more.
        let journaled = journaled as usize;
        assert!(journaled * 1200 >= JOURNAL_FOLD_AT, "folded after only {journaled} messages");
        assert!(journaled * 1000 < 2 * JOURNAL_FOLD_AT, "folded only after {journaled} messages");
        assert_eq!(conversation(&bob, &alice).messages.len(), journaled + 1);
        assert_eq!(reloaded(&bob, &alice), conversation(&bob, &alice));
    }

    #[test]
    fn a_flood_pushes_out_only_itself() {
        let (bob, mut rx) = bob_online();
        let carol = side("carol");
        let (c_tx, mut c_rx) = tokio::sync::mpsc::unbounded_channel();
        let users = [info(&bob.identity, 2), info(&carol.identity, 3)];
        carol.dms.connected(1, 1, &server_info(), &users, c_tx, &carol.identity);
        let carol_uid = carol.identity.uid().to_string();
        let bob_uid = bob.identity.uid().to_string();

        // A real exchange: Carol writes, Bob reads it and answers.
        carol.dms.command(DmCommand::Open { server: 1, uid: bob_uid.clone() }, &carol.identity);
        carol.dms.command(DmCommand::Send { peer: bob_uid, body: "dinner?".into(), reply: None }, &carol.identity);
        let (dms, _) = deliver(&mut c_rx, &carol.identity, 1);
        bob.dms.observe(1, ServerMsg::DirectMessages(dms), &bob.identity);
        bob.dms.command(DmCommand::MarkRead { peer: carol_uid.clone() }, &bob.identity);
        bob.dms.command(DmCommand::Send { peer: carol_uid.clone(), body: "yes".into(), reply: None }, &bob.identity);

        // Then far more than the budget, in the largest messages there are (but not so many at
        // once that the rate limit holds any back).
        let body = "x".repeat(MAX_TEXT_LEN);
        let each = MESSAGE_OVERHEAD + MAX_TEXT_LEN;
        let fits = UNANSWERED_BUDGET / each;
        let sent = fits as u32 + 100;
        assert!(f64::from(sent) < INTAKE_BURST - 1.0);
        let flood: Vec<Dm> = (100..100 + sent).map(|n| dm_from(&carol.identity, &bob.identity, n, &body)).collect();
        for frame in flood.chunks(64) {
            bob.dms.observe(1, ServerMsg::DirectMessages(frame.to_vec()), &bob.identity);
        }
        // Everything is acknowledged, so none of it stays in Bob's inbox on the server.
        assert_eq!(acks(&mut rx).concat().len(), 1 + sent as usize);

        // What was there before Bob's answer is untouched; of the flood, the newest that fit.
        let c = conversation(&bob, &carol.identity);
        assert_eq!(c.messages.len(), 2 + fits);
        assert_eq!((c.messages[0].body.as_str(), c.messages[1].body.as_str()), ("dinner?", "yes"));
        assert_eq!(c.messages[2].sent_at, i64::from(100 + sent) - fits as i64);
        assert_eq!(c.messages.last().unwrap().sent_at, i64::from(100 + sent) - 1);
        assert_eq!(c.unread as usize, fits);
        // On disk it stays within a small multiple of the budget, however much was sent.
        let (file, journal) = files(&bob, &carol.identity);
        let on_disk = std::fs::metadata(&file).unwrap().len() + std::fs::metadata(&journal).map_or(0, |m| m.len());
        assert!(on_disk < 3 * UNANSWERED_BUDGET as u64, "{on_disk} bytes on disk");
        assert_eq!(reloaded(&bob, &carol.identity), c);

        // Bob answering makes room again: the next ones don't push the flood's last out.
        bob.dms.command(DmCommand::Send { peer: carol_uid, body: "stop".into(), reply: None }, &bob.identity);
        let after = dm_from(&carol.identity, &bob.identity, 5000, "sorry");
        bob.dms.observe(1, ServerMsg::DirectMessages(vec![after]), &bob.identity);
        assert_eq!(conversation(&bob, &carol.identity).messages.len(), 2 + fits + 2);
    }

    #[test]
    fn one_sender_can_only_add_messages_so_fast() {
        let alice = Identity::generate("alice").unwrap();
        let carol = Identity::generate("carol").unwrap();
        let (bob, mut rx) = bob_online();
        let burst = INTAKE_BURST as u32;
        let frame: Vec<Dm> = (0..burst + 50).map(|n| dm_from(&alice, &bob.identity, n, "spam")).collect();
        bob.dms.observe(1, ServerMsg::DirectMessages(frame.clone()), &bob.identity);

        // The burst is kept and acknowledged, in lists a server accepts whole. The rest stays
        // with the server.
        assert_eq!(conversation(&bob, &alice).messages.len(), burst as usize);
        let sent = acks(&mut rx);
        assert!(sent.len() > 1 && sent.iter().all(|ids| ids.len() <= MAX_DM_ACKS));
        assert_eq!(sent.concat(), (0..i64::from(burst)).collect::<Vec<_>>());
        // Someone else isn't slowed by it.
        bob.dms.observe(1, ServerMsg::DirectMessages(vec![dm_from(&carol, &bob.identity, 0, "hi")]), &bob.identity);
        assert_eq!(acks(&mut rx), vec![vec![0]]);

        // On the next connect the server sends it all again. Later, there's room for some more;
        // what's already here is acknowledged without being kept twice.
        let alice_uid = alice.uid().to_string();
        bob.dms.inner.lock().unwrap().conversations.get_mut(&alice_uid).unwrap().intake =
            Intake { tokens: 20.0, last: Instant::now() };
        bob.dms.observe(1, ServerMsg::DirectMessages(frame), &bob.identity);
        assert_eq!(conversation(&bob, &alice).messages.len(), burst as usize + 20);
        assert_eq!(acks(&mut rx).concat(), (0..i64::from(burst) + 20).collect::<Vec<_>>());
        assert_eq!(reloaded(&bob, &alice), conversation(&bob, &alice));
    }
}
