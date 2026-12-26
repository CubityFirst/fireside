//! Files attached to messages: sending them along with a message, and fetching them.
//!
//! See [`fireside_proto::attachment`] for what goes over the wire. A file is held in memory while
//! it's sent or fetched, so no build needs a temporary folder and nothing private is left in one.
//!
//! For a direct message each file is encrypted here with a key of its own before any server sees
//! a byte of it, and left with every server you share with the person that takes files. The key,
//! name, type and real size go inside the encrypted message.
//!
//! A picture can come with a preview the app made ([`Preview`]). Those go after all the message's
//! files, so they never take room that a file needs. If one isn't made in time or a server doesn't
//! take it, the message goes out without.
//!
//! What a server sends back is checked: the length has to be what the message said, piece by
//! piece, and a direct message's file has to decrypt.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fireside_identity::file;
use fireside_proto::attachment::{self, CHUNK, MAX_FILE_BYTES, MAX_PER_MESSAGE, WINDOW, padded_size, preview_fits};
use fireside_proto::dm::{DmAttachment, DmPreview};
use fireside_proto::{
    AttachmentId, AttachmentLimits, ChannelId, ClientMsg, MessageId, RoleId, ServerInfo, ServerMsg, UploadTarget, bulk,
};
use futures_util::future::join_all;
use tokio::sync::Semaphore;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::watch;

use crate::rt::{self, Task};
use crate::{Event, ServerId, Shared, dm};

/// How long a server may take over one step before a transfer is given up on.
const STALL: Duration = Duration::from_secs(60);
/// Pieces that take longer than this to be answered are queueing somewhere (see [`Window`]).
const PROMPT: Duration = Duration::from_millis(500);
/// How long a message whose files are there waits for previews that are still being made.
const PREVIEW_WAIT: Duration = Duration::from_secs(5);
/// Files fetched at once. The rest wait their turn.
const FETCHES: usize = 3;
/// What an encrypted file is longer than its padded contents by: a nonce and a tag.
const SEAL_BYTES: u64 = (fireside_identity::dm::NONCE_LEN + fireside_identity::dm::TAG_LEN) as u64;

const LOST: &str = "the connection to the server was lost";
const STALLED: &str = "the server stopped answering";
const AWAY: &str = "you're not connected to that server";
const GONE: &str = "this file isn't on the server any more";

/// Whether an upload failed because its server went quiet or is gone, so the next one would fail too.
fn went_quiet(why: &str) -> bool {
    [STALLED, LOST, AWAY].contains(&why)
}

/// Names one message being sent with files. The UI picks it.
pub type JobId = u64;

/// A file to send.
#[derive(Clone, PartialEq, Eq)]
pub struct OutgoingFile {
    /// Random (see [`new_id`]). Trying again after a failure with the same one doesn't send
    /// again what a server already has. Direct messages use fresh ones of their own.
    pub id: AttachmentId,
    pub name: String,
    pub media_type: String,
    pub bytes: Arc<[u8]>,
    /// For a picture that's worth one.
    pub preview: Option<Preview>,
}

/// A small copy of a picture to send with it, which may still be in the making.
#[derive(Clone)]
pub struct Preview(watch::Receiver<Option<Arc<[u8]>>>);

/// Where a [`Preview`] is put once it's made. Dropped without one, there won't be any.
pub struct PreviewMaker(watch::Sender<Option<Arc<[u8]>>>);

impl Preview {
    pub fn new() -> (PreviewMaker, Self) {
        let (tx, rx) = watch::channel(None);
        (PreviewMaker(tx), Self(rx))
    }

    /// The preview, once it's made. `None` if it won't be, or not by `deadline`.
    async fn ready(&self, deadline: rt::Instant) -> Option<Arc<[u8]>> {
        let mut made = self.0.clone();
        let left = deadline.saturating_duration_since(rt::Instant::now());
        let made = rt::timeout(left, made.wait_for(Option::is_some)).await.ok()?.ok()?;
        made.clone()
    }
}

impl PreviewMaker {
    pub fn made(self, bytes: Arc<[u8]>) {
        self.0.send_replace(Some(bytes));
    }

    /// Whether nobody would send it any more.
    pub fn unwanted(&self) -> bool {
        self.0.is_closed()
    }
}

impl PartialEq for Preview {
    /// Whether it's the same one.
    fn eq(&self, other: &Self) -> bool {
        self.0.same_channel(&other.0)
    }
}

impl Eq for Preview {}

impl std::fmt::Debug for OutgoingFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "OutgoingFile({:?}, {} bytes)", self.id, self.bytes.len())
    }
}

/// A random id for a file about to be sent.
pub fn new_id() -> Result<AttachmentId, String> {
    let mut id = [0u8; 16];
    getrandom::fill(&mut id).map_err(|e| format!("no randomness from the OS: {e}"))?;
    Ok(AttachmentId(id))
}

/// What a channel message with files says besides them. As [`ClientMsg::SendText`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Post {
    pub channel: ChannelId,
    pub body: String,
    pub pings: Vec<String>,
    pub role_pings: Vec<RoleId>,
    pub reply_to: Option<MessageId>,
}

/// A file you can fetch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// On a channel message.
    Channel { server: ServerId, id: AttachmentId, size: u64 },
    /// In your conversation with `peer`.
    Dm { peer: String, file: DmAttachment },
}

impl Source {
    pub fn key(&self) -> FileKey {
        match self {
            Self::Channel { server, id, .. } => FileKey { place: Place::Server(*server), id: *id },
            Self::Dm { peer, file } => FileKey { place: Place::Dm(peer.clone()), id: file.id },
        }
    }

    pub fn size(&self) -> u64 {
        match self {
            Self::Channel { size, .. } => *size,
            Self::Dm { file, .. } => file.size,
        }
    }
}

/// Where a file's id came from. Ids are picked by other people, so one server's (or one
/// person's) can't stand in for another's.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Place {
    Server(ServerId),
    Dm(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct FileKey {
    pub place: Place,
    pub id: AttachmentId,
}

#[derive(Debug, Clone)]
pub enum FileCommand {
    /// Uploads `files`, then posts a channel message with them.
    Post { job: JobId, server: ServerId, post: Post, files: Vec<OutgoingFile> },
    /// Encrypts and uploads `files`, then sends a direct message with them.
    Dm { job: JobId, peer: String, body: String, reply: Option<dm::MessageId>, files: Vec<OutgoingFile> },
    /// Stops a job before its message goes out, and takes back what it uploaded. Answered with
    /// [`FileEvent::Stopped`] if that worked. Otherwise it was too late, or it had failed already:
    /// its [`FileEvent::Sent`] or [`FileEvent::Failed`] is the answer.
    Stop(JobId),
    /// Gives up on a job, and takes back what it uploaded unless its message went out. A channel
    /// message goes out before the server refuses it, so this is for that too. Never answered.
    Cancel(JobId),
    /// The server posted a job's channel message, so its files are the message's now. Never
    /// answered.
    Posted(JobId),
    /// Answered with [`FileEvent::Fetched`].
    Fetch(Source),
    /// Stops a fetch. Never answered.
    CancelFetch(FileKey),
}

#[derive(Debug, Clone)]
pub enum FileEvent {
    /// `sent` of `total` bytes of a job's files are there.
    Sending {
        job: JobId,
        sent: u64,
        total: u64,
    },
    /// Every file is there and the message is on its way. A direct message is in the
    /// conversation now; a channel message is posted once the server broadcasts it.
    Sent(JobId),
    /// Nothing was posted.
    Failed {
        job: JobId,
        why: String,
    },
    /// [`FileCommand::Stop`] came in time: nothing went out, and nothing will.
    Stopped(JobId),
    Fetching {
        key: FileKey,
        received: u64,
        total: u64,
    },
    Fetched {
        key: FileKey,
        result: Result<Arc<[u8]>, String>,
    },
}

/// What a server said about a transfer.
enum Answer {
    Progress(u64),
    Refused(String),
    Chunk { offset: u64, total: u64, data: Vec<u8> },
    Unavailable,
}

/// A connected server that knows about attachments.
struct Link {
    /// Identifies the connection, so a replaced one can't unregister its successor.
    conn: usize,
    tx: UnboundedSender<ClientMsg>,
    /// Where everything about uploads goes, so it stays in order: the bulk stream, or `tx` for a
    /// server without those.
    uploads: UnboundedSender<ClientMsg>,
    /// Most pieces of one file that may be on their way.
    window: usize,
    limits: Option<AttachmentLimits>,
    /// Knows about previews.
    previews: bool,
}

/// Which way a file is going.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Way {
    Up,
    Down,
}

type TransferKey = (ServerId, AttachmentId, Way);

/// A transfer under way, or what's left of one that ended early.
struct Transfer {
    /// So one that's over can't touch the one that took its place. Higher is newer.
    number: u64,
    /// Who hears its answers. Dropping this ends the transfer. `None` once it has ended, while
    /// there are `stale` answers to come.
    answers: Option<UnboundedSender<Answer>>,
    /// Pieces it has asked for that are still to come. A server answers every request for one,
    /// in order.
    waiting: usize,
    /// Answers still to come to earlier transfers of the same file, which nobody wants.
    stale: usize,
}

impl Transfer {
    fn end(&mut self) {
        self.answers = None;
        self.stale += std::mem::take(&mut self.waiting);
    }
}

/// One try at a job. A job that's stopped can be tried again while its last try is still busy
/// encrypting, and hasn't noticed.
#[derive(Debug, Clone, Copy)]
struct Try {
    job: JobId,
    number: u64,
}

/// A job that's running or not settled yet, and what it has uploaded or is uploading.
struct Job {
    /// The number of its latest [`Try`].
    number: u64,
    /// Its channel message has gone out, so it can't be stopped any more, only refused.
    sent: bool,
    task: Option<Task>,
    uploads: Vec<(ServerId, AttachmentId)>,
}

#[derive(Default)]
struct Inner {
    links: HashMap<ServerId, Link>,
    transfers: HashMap<TransferKey, Transfer>,
    jobs: HashMap<JobId, Job>,
    /// Each with its number, which its transfers have too.
    fetches: HashMap<FileKey, (u64, Task)>,
    /// The last number given to a transfer or a fetch.
    last: u64,
}

impl Inner {
    fn number(&mut self) -> u64 {
        self.last += 1;
        self.last
    }

    /// The job of a try that hasn't been stopped or replaced.
    fn current(&mut self, this: Try) -> Option<&mut Job> {
        self.jobs.get_mut(&this.job).filter(|job| job.number == this.number)
    }
}

/// Every transfer, and the connections they go over.
#[derive(Clone)]
pub(crate) struct Files {
    inner: Arc<Mutex<Inner>>,
    turns: Arc<Semaphore>,
}

impl Default for Files {
    fn default() -> Self {
        Self { inner: Default::default(), turns: Arc::new(Semaphore::new(FETCHES)) }
    }
}

/// How many pieces of a file may be on their way. It starts at [`WINDOW`] and grows towards
/// `most` while they're answered promptly. When they aren't, more would only wait longer: in
/// front of other files, and for nothing if this one is cancelled.
struct Window {
    now: usize,
    most: usize,
    /// Where each piece on its way ends, and when it was sent or asked for.
    pieces: VecDeque<(u64, rt::Instant)>,
}

impl Window {
    fn new(most: usize) -> Self {
        Self { now: WINDOW, most, pieces: VecDeque::new() }
    }

    fn has_room(&self) -> bool {
        self.pieces.len() < self.now
    }

    fn sent(&mut self, end: u64) {
        self.pieces.push_back((end, rt::Instant::now()));
    }

    /// Everything before `there` has been answered.
    fn answered(&mut self, there: u64) {
        while let Some((_, at)) = self.pieces.pop_front_if(|(end, _)| *end <= there) {
            let prompt = at.elapsed() < PROMPT;
            self.now = if prompt { (self.now + 1).min(self.most) } else { (self.now - 1).max(WINDOW) };
        }
    }
}

/// One transfer's end of the line. Dropping it stops listening.
struct Line {
    files: Files,
    key: TransferKey,
    number: u64,
    tx: UnboundedSender<ClientMsg>,
    window: Window,
    answers: UnboundedReceiver<Answer>,
}

impl Line {
    fn send(&self, msg: ClientMsg) -> Result<(), String> {
        self.tx.send(msg).map_err(|_| LOST.to_owned())
    }

    /// Asks for the piece from `offset`, and notes that its answer is to come.
    fn ask(&self, offset: u64) -> Result<(), String> {
        let mut inner = self.files.inner.lock().unwrap();
        let ours = inner.transfers.get_mut(&self.key).filter(|t| t.number == self.number && t.answers.is_some());
        let transfer = ours.ok_or(LOST)?;
        self.send(ClientMsg::FetchAttachment { id: self.key.1, offset })?;
        transfer.waiting += 1;
        Ok(())
    }

    async fn answer(&mut self) -> Result<Answer, String> {
        match rt::timeout(STALL, self.answers.recv()).await {
            Ok(Some(answer)) => Ok(answer),
            Ok(None) => Err(LOST.into()),
            Err(_) => Err(STALLED.into()),
        }
    }
}

impl Drop for Line {
    fn drop(&mut self) {
        let mut inner = self.files.inner.lock().unwrap();
        if let Some(transfer) = inner.transfers.get_mut(&self.key).filter(|t| t.number == self.number) {
            transfer.end();
            if transfer.stale == 0 {
                inner.transfers.remove(&self.key);
            }
        }
    }
}

/// Why a fetch from one server came to nothing.
#[derive(Debug, PartialEq, Eq)]
enum FetchError {
    /// It doesn't have the file, or won't say so.
    Unavailable,
    Failed(String),
}

impl From<String> for FetchError {
    fn from(why: String) -> Self {
        Self::Failed(why)
    }
}

impl Files {
    pub fn connected(
        &self,
        server: ServerId,
        conn: usize,
        version: u32,
        info: &ServerInfo,
        tx: UnboundedSender<ClientMsg>,
        bulk: Option<UnboundedSender<ClientMsg>>,
    ) {
        let mut inner = self.inner.lock().unwrap();
        // Whatever was going over an older connection to it.
        inner.transfers.retain(|(s, ..), _| *s != server);
        if version >= attachment::SINCE {
            let window = if bulk.is_some() { bulk::WINDOW } else { WINDOW };
            let uploads = bulk.unwrap_or_else(|| tx.clone());
            let previews = version >= attachment::PREVIEWS_SINCE;
            inner.links.insert(server, Link { conn, tx, uploads, window, limits: info.attachments, previews });
        } else {
            inner.links.remove(&server);
        }
    }

    pub fn disconnected(&self, server: ServerId, conn: usize) {
        let mut inner = self.inner.lock().unwrap();
        if inner.links.get(&server).is_some_and(|l| l.conn == conn) {
            inner.links.remove(&server);
            inner.transfers.retain(|(s, ..), _| *s != server);
        }
    }

    /// Takes the answers to transfers out of what `server` sends.
    pub fn observe(&self, server: ServerId, msg: ServerMsg) -> Option<ServerMsg> {
        let (id, way, answer) = match msg {
            ServerMsg::UploadProgress { id, received } => (id, Way::Up, Answer::Progress(received)),
            ServerMsg::UploadRefused { id, reason } => (id, Way::Up, Answer::Refused(reason)),
            ServerMsg::AttachmentChunk { id, offset, total, data } => {
                (id, Way::Down, Answer::Chunk { offset, total, data })
            }
            ServerMsg::AttachmentUnavailable { id } => (id, Way::Down, Answer::Unavailable),
            ServerMsg::ServerUpdated(ref info) => {
                if let Some(link) = self.inner.lock().unwrap().links.get_mut(&server) {
                    link.limits = info.attachments;
                }
                return Some(msg);
            }
            other => return Some(other),
        };
        let (mut inner, key) = (self.inner.lock().unwrap(), (server, id, way));
        if let Some(transfer) = inner.transfers.get_mut(&key) {
            if transfer.stale > 0 {
                transfer.stale -= 1;
                if transfer.stale == 0 && transfer.answers.is_none() {
                    inner.transfers.remove(&key);
                }
            } else {
                transfer.waiting = transfer.waiting.saturating_sub(1);
                if let Some(answers) = &transfer.answers {
                    let _ = answers.send(answer);
                }
            }
        }
        None
    }

    /// Starts transfer `number` of a file. A newer download takes the place of an older one, which
    /// was cancelled and hasn't noticed yet.
    fn line(&self, server: ServerId, id: AttachmentId, way: Way, number: u64) -> Result<Line, String> {
        let mut inner = self.inner.lock().unwrap();
        let link = inner.links.get(&server).ok_or(AWAY)?;
        let tx = if way == Way::Up { link.uploads.clone() } else { link.tx.clone() };
        let window = Window::new(link.window);
        let key = (server, id, way);
        let mut stale = 0;
        if let Some(before) = inner.transfers.get_mut(&key) {
            if before.answers.is_some() && (way == Way::Up || before.number > number) {
                return Err("that file is already on its way".into());
            }
            before.end();
            stale = before.stale;
        }
        let (answer, answers) = unbounded_channel();
        inner.transfers.insert(key, Transfer { number, answers: Some(answer), waiting: 0, stale });
        Ok(Line { files: self.clone(), key, number, tx, window, answers })
    }

    /// The largest file each of `servers` takes, leaving out those that take none.
    fn takers(&self, servers: &[ServerId]) -> Vec<(ServerId, u64)> {
        let inner = self.inner.lock().unwrap();
        let max = |s: &ServerId| Some((*s, inner.links.get(s)?.limits?.max_bytes));
        servers.iter().filter_map(max).collect()
    }

    /// Those of `servers` that know about files, whether or not they take new ones.
    pub fn holders(&self, servers: &[ServerId]) -> Vec<ServerId> {
        let inner = self.inner.lock().unwrap();
        servers.iter().copied().filter(|s| inner.links.contains_key(s)).collect()
    }

    /// Whether every one of `servers` is known to know about previews: one that's reconnecting may not.
    fn previews(&self, servers: &[ServerId]) -> bool {
        let inner = self.inner.lock().unwrap();
        servers.iter().all(|s| inner.links.get(s).is_some_and(|l| l.previews))
    }

    /// Uploads one file, calling `progress` with how much of it is there.
    async fn upload(
        &self,
        this: Try,
        server: ServerId,
        offer: Offer<'_>,
        progress: impl Fn(u64),
    ) -> Result<(), String> {
        let Offer { id, target, name, media_type, bytes, preview_of } = offer;
        let number = self.inner.lock().unwrap().number();
        let mut line = self.line(server, id, Way::Up, number)?;
        let size = bytes.len() as u64;
        let (name, media_type) = (name.to_owned(), media_type.to_owned());
        if !self.begin(this, &line, ClientMsg::StartUpload { id, target, name, media_type, size, preview_of })? {
            // Stopped, so the task is ending here.
            return std::future::pending().await;
        }
        let mut chunks = bytes.chunks(CHUNK);
        let mut sent = 0u64;
        let mut there = None;
        loop {
            match line.answer().await? {
                // Never backwards, or past what's been sent (unless it's all there from before).
                Answer::Progress(n) if n == size || (n <= sent && there.is_none_or(|t| n > t)) => {
                    progress(n);
                    if n == size {
                        return Ok(());
                    }
                    there = Some(n);
                    line.window.answered(n);
                }
                Answer::Refused(why) => return Err(why),
                _ => return Err("the server lost track of the upload".into()),
            }
            while line.window.has_room()
                && let Some(chunk) = chunks.next()
            {
                sent += chunk.len() as u64;
                line.window.sent(sent);
                line.send(ClientMsg::UploadChunk { id, data: chunk.to_vec() })?;
            }
        }
    }

    /// Uploads an encrypted file for `peer` to every one of `servers`. Returns those that didn't take
    /// it, and why.
    async fn upload_to(
        &self,
        this: Try,
        servers: &[ServerId],
        peer: &str,
        id: AttachmentId,
        blob: &[u8],
        progress: impl Fn(ServerId, u64),
    ) -> Vec<(ServerId, String)> {
        let progress = &progress;
        let uploads = servers.iter().map(|&server| {
            let target = UploadTarget::Dm(peer.to_owned());
            let offer = Offer { id, target, name: "", media_type: "", bytes: blob, preview_of: None };
            async move { (server, self.upload(this, server, offer, |n| progress(server, n)).await) }
        });
        join_all(uploads).await.into_iter().filter_map(|(server, result)| Some((server, result.err()?))).collect()
    }

    /// Leaves an encrypted file for `peer` with every one of `servers`. One that doesn't take it is
    /// left out of the message, so it's dropped from the list and forgets the job's earlier files.
    /// Returns why the last of those didn't.
    async fn leave(
        &self,
        this: Try,
        servers: &mut Vec<ServerId>,
        peer: &str,
        id: AttachmentId,
        blob: &[u8],
        progress: impl Fn(ServerId, u64),
    ) -> Option<String> {
        let mut problem = None;
        for (server, why) in self.upload_to(this, servers, peer, id, blob, progress).await {
            tracing::info!(server, "couldn't leave a file for a direct message: {why}");
            servers.retain(|s| *s != server);
            self.forget_uploads(this, |s, _| s == server);
            problem = Some(why);
        }
        problem
    }

    /// Leaves the encrypted preview of a file for `peer` with every one of `servers`, and says how to
    /// open it. If one doesn't take it there's none: they all get the same message, and one that's
    /// told about a file it doesn't have refuses it.
    async fn leave_preview(
        &self,
        this: Try,
        servers: &[ServerId],
        peer: &str,
        preview: &[u8],
    ) -> Result<DmPreview, String> {
        let id = new_id()?;
        let size = preview.len() as u64;
        let (key, blob) = file::seal(&id.0, preview, padded_size(size) as usize).map_err(|e| e.to_string())?;
        let mut problems = self.upload_to(this, servers, peer, id, &blob, |_, _| {}).await;
        // One that went quiet matters more than one that said no.
        problems.sort_by_key(|(_, why)| went_quiet(why));
        match problems.pop() {
            None => Ok(DmPreview { id, key, size }),
            Some((_, why)) => {
                self.forget_uploads(this, |_, upload| upload == id);
                Err(why)
            }
        }
    }

    /// Leaves the previews of `list`, whose files every one of `servers` has, and adds them to what the
    /// message says about each.
    async fn leave_previews(
        &self,
        this: Try,
        servers: &[ServerId],
        peer: &str,
        list: &[OutgoingFile],
        described: &mut [DmAttachment],
    ) {
        let deadline = rt::Instant::now() + PREVIEW_WAIT;
        // Servers from before previews count them as files.
        let mut room =
            if self.previews(servers) { MAX_PER_MESSAGE } else { MAX_PER_MESSAGE.saturating_sub(list.len()) };
        for (file, described) in list.iter().zip(described) {
            if room == 0 {
                break;
            }
            let Some(preview) = preview_of(file, deadline).await else { continue };
            match self.leave_preview(this, servers, peer, &preview).await {
                Ok(left) => {
                    described.preview = Some(left);
                    room -= 1;
                }
                Err(why) => {
                    tracing::info!("couldn't leave a picture's preview for a direct message: {why}");
                    if went_quiet(&why) {
                        break;
                    }
                }
            }
        }
    }

    /// Fetches a file that should be `size` bytes long as part of fetch `number`, calling
    /// `progress` as it comes in.
    async fn download(
        &self,
        number: u64,
        server: ServerId,
        id: AttachmentId,
        size: u64,
        progress: impl Fn(u64),
    ) -> Result<Vec<u8>, FetchError> {
        let mut line = self.line(server, id, Way::Down, number)?;
        let mut out: Vec<u8> = Vec::new();
        let mut asked = 0u64;
        loop {
            let got = out.len() as u64;
            line.window.answered(got);
            while asked == 0 || (asked < size && line.window.has_room()) {
                line.ask(asked)?;
                asked += CHUNK as u64;
                line.window.sent(asked.min(size));
            }
            match line.answer().await? {
                Answer::Chunk { offset, total, data }
                    if total == size && offset == got && data.len() as u64 == (size - got).min(CHUNK as u64) =>
                {
                    // Grown as it arrives, so a size in a message costs nothing by itself.
                    out.extend_from_slice(&data);
                    progress(out.len() as u64);
                    if out.len() as u64 == size {
                        return Ok(out);
                    }
                }
                Answer::Unavailable => return Err(FetchError::Unavailable),
                _ => return Err(FetchError::Failed("the server sent something else".into())),
            }
        }
    }

    /// Sends `start`, the first message of the upload on `line`, and puts the upload on record for
    /// taking it back. Both happen at once, so stopping the job either comes first and nothing is
    /// sent, or takes the upload back after its start. False if it came first.
    fn begin(&self, this: Try, line: &Line, start: ClientMsg) -> Result<bool, String> {
        let (server, id, _) = line.key;
        let mut inner = self.inner.lock().unwrap();
        let Some(job) = inner.current(this) else { return Ok(false) };
        line.send(start)?;
        if !job.uploads.contains(&(server, id)) {
            job.uploads.push((server, id));
        }
        Ok(true)
    }

    /// Sends the channel message that names a job's uploads. False if it was stopped first: then
    /// nothing is sent. As [`Self::begin`], one or the other comes first.
    fn post(&self, this: Try, server: ServerId, msg: ClientMsg) -> Result<bool, String> {
        let mut inner = self.inner.lock().unwrap();
        let tx = inner.links.get(&server).map(|l| l.tx.clone());
        let Some(job) = inner.current(this) else { return Ok(false) };
        tx.and_then(|tx| tx.send(msg).ok()).ok_or(LOST)?;
        job.sent = true;
        Ok(true)
    }

    /// Sends the direct message that names a job's uploads with `send`. `None` if it was stopped
    /// first: then `send` isn't called. The job goes off the record before, with nothing locked
    /// meanwhile, so from there on nothing can stop it or take back its files.
    fn hand_over(&self, this: Try, send: impl FnOnce() -> Result<(), String>) -> Option<Result<(), String>> {
        let job = {
            let mut inner = self.inner.lock().unwrap();
            inner.current(this)?;
            inner.jobs.remove(&this.job)?
        };
        let sent = send();
        if sent.is_err() {
            self.take_back(&job.uploads);
        }
        Some(sent)
    }

    /// Tells servers to forget uploads no message will name.
    fn take_back(&self, uploads: &[(ServerId, AttachmentId)]) {
        let inner = self.inner.lock().unwrap();
        for (server, id) in uploads {
            if let Some(link) = inner.links.get(server) {
                let _ = link.uploads.send(ClientMsg::CancelUpload { id: *id });
            }
        }
    }

    /// Runs `work` as `job`. It stays on record with its uploads until it's stopped, cancelled,
    /// posted or handed over, through any more tries.
    fn start<W>(&self, job: JobId, work: impl FnOnce(Try) -> W)
    where
        W: Future<Output = ()> + rt::MaybeSend + 'static,
    {
        let (this, old) = {
            let mut inner = self.inner.lock().unwrap();
            let number = inner.number();
            let on_record =
                inner.jobs.entry(job).or_insert_with(|| Job { number, sent: false, task: None, uploads: Vec::new() });
            (on_record.number, on_record.sent) = (number, false);
            (Try { job, number }, on_record.task.take())
        };
        if let Some(task) = old {
            task.abort();
        }
        let task = rt::spawn(work(this));
        // Unless it's settled already.
        if let Some(job) = self.inner.lock().unwrap().jobs.get_mut(&job) {
            job.task = Some(task);
        }
    }

    /// Takes back what a job uploaded to the servers `gone` picks, unless this try at it is over.
    fn forget_uploads(&self, this: Try, gone: impl Fn(ServerId, AttachmentId) -> bool) {
        let uploads: Vec<_> = match self.inner.lock().unwrap().current(this) {
            Some(job) => job.uploads.extract_if(.., |(server, id)| gone(*server, *id)).collect(),
            None => return,
        };
        self.take_back(&uploads);
    }

    /// Stops a job whose message hasn't gone out. False if it has, or there's no such job.
    fn stop(&self, job: JobId) -> bool {
        let stopped = {
            let mut inner = self.inner.lock().unwrap();
            if inner.jobs.get(&job).is_some_and(|job| job.sent) {
                return false;
            }
            inner.jobs.remove(&job)
        };
        stopped.map(|job| self.end(job)).is_some()
    }

    fn cancel(&self, job: JobId) {
        let job = self.inner.lock().unwrap().jobs.remove(&job);
        if let Some(job) = job {
            self.end(job);
        }
    }

    /// Ends a job that was just taken off the record.
    fn end(&self, job: Job) {
        if let Some(task) = job.task {
            task.abort();
        }
        self.take_back(&job.uploads);
    }

    /// Fetches `key` with `work`, which gets the fetch's number, unless that's already happening.
    /// `done` hears how it went, unless it was cancelled: then there may be a newer fetch of the
    /// same file, whose answer this isn't.
    fn fetch<W>(
        &self,
        key: FileKey,
        work: impl FnOnce(u64) -> W,
        done: impl FnOnce(W::Output) + rt::MaybeSend + 'static,
    ) where
        W: Future<Output: rt::MaybeSend> + rt::MaybeSend + 'static,
    {
        // Held until the task is on record, so it can't finish first.
        let mut inner = self.inner.lock().unwrap();
        if inner.fetches.contains_key(&key) {
            return;
        }
        let number = inner.number();
        let (work, files, over) = (work(number), self.clone(), key.clone());
        let task = rt::spawn(async move {
            let _turn = files.turns.acquire().await;
            let result = work.await;
            let ended = files.end_fetch(&over, number);
            if ended {
                done(result);
            }
        });
        inner.fetches.insert(key, (number, task));
    }

    /// Takes fetch `number` of `key` off the record. False if it isn't on it any more.
    fn end_fetch(&self, key: &FileKey, number: u64) -> bool {
        let mut inner = self.inner.lock().unwrap();
        let current = inner.fetches.get(key).is_some_and(|(n, _)| *n == number);
        if current {
            inner.fetches.remove(key);
        }
        current
    }

    fn cancel_fetch(&self, key: &FileKey) {
        if let Some((_, task)) = self.inner.lock().unwrap().fetches.remove(key) {
            task.abort();
        }
    }

    /// Stops everything, when switching identities: it was the old one's.
    pub fn stop_all(&self) {
        let jobs: Vec<JobId> = self.inner.lock().unwrap().jobs.keys().copied().collect();
        jobs.into_iter().for_each(|job| self.cancel(job));
        let fetches = std::mem::take(&mut self.inner.lock().unwrap().fetches);
        fetches.into_values().for_each(|(_, task)| task.abort());
    }
}

/// A file as a server is told of it.
struct Offer<'a> {
    id: AttachmentId,
    target: UploadTarget,
    name: &'a str,
    media_type: &'a str,
    bytes: &'a [u8],
    preview_of: Option<AttachmentId>,
}

fn emit(shared: &Shared, event: FileEvent) {
    (shared.sink)(Event::File(event));
}

/// Reports how a job went.
fn finished(shared: &Shared, job: JobId, result: Result<(), String>) {
    emit(shared, result.map_or_else(|why| FileEvent::Failed { job, why }, |()| FileEvent::Sent(job)));
}

pub(crate) fn command(shared: &Arc<Shared>, command: FileCommand) {
    let files = &shared.files;
    match command {
        FileCommand::Post { job, server, post, files: list } => {
            let shared = shared.clone();
            files.start(job, move |this| async move {
                let result = send_post(&shared, this, server, post, &list).await;
                finished(&shared, job, result);
            });
        }
        FileCommand::Dm { job, peer, body, reply, files: list } => {
            let shared = shared.clone();
            files.start(job, move |this| async move {
                let result = send_dm(&shared, this, &peer, body, reply, list).await;
                if result.is_err() {
                    // Another try encrypts them again.
                    shared.files.forget_uploads(this, |_, _| true);
                }
                finished(&shared, job, result);
            });
        }
        FileCommand::Stop(job) => {
            if files.stop(job) {
                emit(shared, FileEvent::Stopped(job));
            }
        }
        FileCommand::Cancel(job) => files.cancel(job),
        FileCommand::Posted(job) => {
            files.inner.lock().unwrap().jobs.remove(&job);
        }
        FileCommand::Fetch(source) => {
            let key = source.key();
            let (fetching, telling, about) = (shared.clone(), shared.clone(), key.clone());
            files.fetch(
                key,
                |number| async move { fetch(&fetching, number, source).await },
                move |result| emit(&telling, FileEvent::Fetched { key: about, result: result.map(Arc::from) }),
            );
        }
        FileCommand::CancelFetch(key) => files.cancel_fetch(&key),
    }
}

/// The preview to send with `file`, if it's made by `deadline`.
async fn preview_of(file: &OutgoingFile, deadline: rt::Instant) -> Option<Arc<[u8]>> {
    let preview = file.preview.as_ref()?.ready(deadline).await?;
    preview_fits(preview.len() as u64, file.bytes.len() as u64).then_some(preview)
}

/// What the preview of a file is called on a channel's server. Always the same, so trying again after
/// a failure doesn't send again what the server already has.
fn preview_id(file: AttachmentId) -> AttachmentId {
    use sha2::{Digest, Sha256};
    let hash = Sha256::new().chain_update(b"fireside preview").chain_update(file.0).finalize();
    let mut id = [0; 16];
    id.copy_from_slice(&hash[..16]);
    AttachmentId(id)
}

async fn send_post(
    shared: &Arc<Shared>,
    this: Try,
    server: ServerId,
    post: Post,
    list: &[OutgoingFile],
) -> Result<(), String> {
    let (files, job) = (&shared.files, this.job);
    let total: u64 = list.iter().map(|f| f.bytes.len() as u64).sum();
    let mut before = 0;
    for file in list {
        let offer = Offer {
            id: file.id,
            target: UploadTarget::Channel(post.channel),
            name: &file.name,
            media_type: &file.media_type,
            bytes: &file.bytes,
            preview_of: None,
        };
        files
            .upload(this, server, offer, |n| emit(shared, FileEvent::Sending { job, sent: before + n, total }))
            .await
            .map_err(|why| format!("{}: {why}", file.name))?;
        before += file.bytes.len() as u64;
    }
    let deadline = rt::Instant::now() + PREVIEW_WAIT;
    for file in list.iter().filter(|_| files.previews(&[server])) {
        let Some(preview) = preview_of(file, deadline).await else { continue };
        let offer = Offer {
            id: preview_id(file.id),
            target: UploadTarget::Channel(post.channel),
            name: "",
            media_type: "",
            bytes: &preview,
            preview_of: Some(file.id),
        };
        if let Err(why) = files.upload(this, server, offer, |_| {}).await {
            tracing::info!(server, "couldn't send a picture's preview: {why}");
            files.forget_uploads(this, |_, upload| upload == preview_id(file.id));
            if went_quiet(&why) {
                break;
            }
        }
    }
    let Post { channel, body, pings, role_pings, reply_to } = post;
    let attachments = list.iter().map(|f| f.id).collect();
    let msg = ClientMsg::SendText { channel, body, pings, role_pings, reply_to, attachments };
    if !files.post(this, server, msg)? {
        // Stopped, so the task is ending here.
        return std::future::pending().await;
    }
    Ok(())
}

async fn send_dm(
    shared: &Arc<Shared>,
    this: Try,
    peer: &str,
    body: String,
    reply: Option<dm::MessageId>,
    list: Vec<OutgoingFile>,
) -> Result<(), String> {
    let (files, job) = (&shared.files, this.job);
    let uid = shared.identity.read().unwrap().uid();
    let largest = list.iter().map(|f| f.bytes.len() as u64).max().unwrap_or(0);
    let takers = files.takers(&shared.dms.targets(peer));
    let most = takers.iter().map(|(_, max)| *max).max();
    let mut servers: Vec<ServerId> = takers.iter().filter(|(_, max)| largest <= *max).map(|(s, _)| *s).collect();
    if servers.is_empty() {
        return Err(match most {
            Some(max) => format!("files for them can be at most {}", attachment::size_label(max)),
            None => "you're not connected to a server you share with them that takes files".into(),
        });
    }
    // Every server gets every file.
    let sealed_size = |f: &OutgoingFile| padded_size(f.bytes.len() as u64) + SEAL_BYTES;
    let each: u64 = list.iter().map(sealed_size).sum();
    let sent: Mutex<HashMap<ServerId, u64>> = Mutex::new(servers.iter().map(|s| (*s, 0)).collect());
    let report = |server, n| {
        let mut sent = sent.lock().unwrap();
        sent.insert(server, n);
        let (sent, total) = (sent.values().sum(), each * sent.len() as u64);
        emit(shared, FileEvent::Sending { job, sent, total });
    };
    let mut described = Vec::new();
    let mut before = 0;
    for file in &list {
        // One at a time, so only one encrypted copy is in memory.
        let id = new_id()?;
        let (key, blob) = file::seal(&id.0, &file.bytes, padded_size(file.bytes.len() as u64) as usize)
            .map_err(|e| format!("{}: {e}", file.name))?;
        let problem = files.leave(this, &mut servers, peer, id, &blob, |server, n| report(server, before + n)).await;
        sent.lock().unwrap().retain(|server, _| servers.contains(server));
        if let (true, Some(why)) = (servers.is_empty(), problem) {
            return Err(format!("{}: {why}", file.name));
        }
        before += blob.len() as u64;
        described.push(DmAttachment {
            id,
            key,
            name: attachment::clean_name(&file.name),
            media_type: attachment::clean_media_type(&file.media_type),
            size: file.bytes.len() as u64,
            preview: None,
        });
    }
    files.leave_previews(this, &servers, peer, &list, &mut described).await;
    let sent = files.hand_over(this, || {
        let identity = shared.identity.read().unwrap();
        if identity.uid() != uid {
            return Err("you switched identities".into());
        }
        shared.dms.send_with_files(peer, body, reply, described, servers, &identity)
    });
    match sent {
        Some(sent) => sent,
        // Stopped, so the task is ending here.
        None => std::future::pending().await,
    }
}

async fn fetch(shared: &Arc<Shared>, number: u64, source: Source) -> Result<Vec<u8>, String> {
    let (files, key, total) = (&shared.files, source.key(), source.size());
    if total > MAX_FILE_BYTES {
        return Err("it's too big".into());
    }
    match source {
        Source::Channel { server, id, size } => {
            let progress = |received| emit(shared, FileEvent::Fetching { key: key.clone(), received, total });
            files.download(number, server, id, size, progress).await.map_err(|e| match e {
                FetchError::Unavailable => GONE.to_owned(),
                FetchError::Failed(why) => why,
            })
        }
        Source::Dm { peer, file } => {
            let sealed = padded_size(file.size) + SEAL_BYTES;
            let servers = files.holders(&shared.dms.targets(&peer));
            let mut problem = None;
            // Whichever of the servers you share has it.
            for server in &servers {
                let progress =
                    |n: u64| emit(shared, FileEvent::Fetching { key: key.clone(), received: n.min(total), total });
                match files.download(number, *server, file.id, sealed, progress).await {
                    Ok(blob) => match file::open(&file.key, &file.id.0, file.size, blob) {
                        Ok(bytes) => return Ok(bytes),
                        Err(e) => {
                            tracing::warn!(server, "a direct message's file didn't open: {e}");
                            problem = Some("it was damaged or changed on the way".to_owned());
                        }
                    },
                    Err(FetchError::Unavailable) => {}
                    Err(FetchError::Failed(why)) => problem = Some(why),
                }
            }
            Err(problem.unwrap_or_else(|| {
                if servers.is_empty() {
                    "you're not connected to a server you share with them".into()
                } else {
                    GONE.into()
                }
            }))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    const ID: AttachmentId = AttachmentId([5; 16]);

    fn info(max_bytes: u64) -> ServerInfo {
        ServerInfo {
            name: "test".into(),
            motd: String::new(),
            min_security_level: 0,
            icon: None,
            emoji: Vec::new(),
            direct_messages: true,
            sounds: Vec::new(),
            attachments: Some(AttachmentLimits { max_bytes }),
        }
    }

    fn bytes(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i * 7 + i / 251) as u8).collect()
    }

    /// Connects server 1 and answers each thing it's sent with what `reply` makes of it.
    fn server(mut reply: impl FnMut(ClientMsg) -> Vec<ServerMsg> + Send + 'static) -> Files {
        let files = Files::default();
        let (tx, mut rx) = unbounded_channel();
        files.connected(1, 1, attachment::SINCE, &info(MAX_FILE_BYTES), tx, None);
        let answers = files.clone();
        tokio::spawn(async move {
            while let Some(msg) = rx.recv().await {
                for answer in reply(msg) {
                    assert_eq!(answers.observe(1, answer), None, "transfers don't reach the UI");
                }
            }
        });
        files
    }

    fn offer(bytes: &[u8]) -> Offer<'_> {
        Offer {
            id: ID,
            target: UploadTarget::Channel(1),
            name: "a.png",
            media_type: "image/png",
            bytes,
            preview_of: None,
        }
    }

    /// Puts a job on record that never gets anywhere by itself.
    fn job(files: &Files, job: JobId) -> Try {
        let mut this = None;
        files.start(job, |t| {
            this = Some(t);
            std::future::pending()
        });
        this.unwrap()
    }

    /// Starts uploading a file and leaves it at that.
    fn begin(files: &Files, this: Try, id: AttachmentId) {
        let line = files.line(1, id, Way::Up, this.number).unwrap();
        assert_eq!(files.begin(this, &line, start_of(id)), Ok(true));
    }

    fn start_of(id: AttachmentId) -> ClientMsg {
        let (name, media_type) = ("a.png".into(), "image/png".into());
        ClientMsg::StartUpload { id, target: UploadTarget::Channel(1), name, media_type, size: 1, preview_of: None }
    }

    fn chunk(file: &[u8], offset: u64) -> ServerMsg {
        let at = offset as usize;
        let data = file[at..file.len().min(at + CHUNK)].to_vec();
        ServerMsg::AttachmentChunk { id: ID, offset, total: file.len() as u64, data }
    }

    #[tokio::test]
    async fn uploads_wait_for_the_server_to_keep_up() {
        for len in [0, 1, CHUNK, CHUNK * 10 + 3] {
            let file = bytes(len);
            let got: Arc<Mutex<Vec<u8>>> = Arc::default();
            let there = got.clone();
            let files = server(move |msg| match msg {
                ClientMsg::StartUpload { size, .. } => {
                    assert_eq!(size, len as u64);
                    vec![ServerMsg::UploadProgress { id: ID, received: 0 }]
                }
                ClientMsg::UploadChunk { data, .. } => {
                    let mut there = there.lock().unwrap();
                    there.extend(data);
                    vec![ServerMsg::UploadProgress { id: ID, received: there.len() as u64 }]
                }
                other => panic!("{other:?}"),
            });
            let last = Mutex::new(0);
            files.upload(job(&files, 1), 1, offer(&file), |n| *last.lock().unwrap() = n).await.unwrap();
            assert_eq!(*got.lock().unwrap(), file);
            assert_eq!(*last.lock().unwrap(), len as u64);
        }
    }

    #[tokio::test]
    async fn no_more_than_the_window_is_ever_on_its_way() {
        let (tx, mut rx) = unbounded_channel();
        let files = Files::default();
        files.connected(1, 1, attachment::SINCE, &info(MAX_FILE_BYTES), tx, None);
        let file = bytes(CHUNK * (WINDOW + 3));
        let going = tokio::spawn({
            let files = files.clone();
            async move { files.upload(job(&files, 1), 1, offer(&file), |_| {}).await }
        });
        assert!(matches!(rx.recv().await, Some(ClientMsg::StartUpload { .. })));
        files.observe(1, ServerMsg::UploadProgress { id: ID, received: 0 });
        for _ in 0..WINDOW {
            assert!(matches!(rx.recv().await, Some(ClientMsg::UploadChunk { .. })));
        }
        tokio::task::yield_now().await;
        assert!(rx.try_recv().is_err(), "waits for the server");
        files.observe(1, ServerMsg::UploadProgress { id: ID, received: CHUNK as u64 });
        assert!(matches!(rx.recv().await, Some(ClientMsg::UploadChunk { .. })));
        assert!(rx.try_recv().is_err());
        // The connection goes: the upload ends rather than wait forever.
        files.disconnected(1, 1);
        assert_eq!(going.await.unwrap(), Err(LOST.into()));
        assert!(files.inner.lock().unwrap().transfers.is_empty());
    }

    #[test]
    fn the_window_grows_only_while_answers_are_prompt() {
        let mut window = Window::new(bulk::WINDOW);
        let mut end = 0;
        let mut round = |window: &mut Window, ago: Duration| {
            while window.has_room() {
                end += 1;
                window.pieces.push_back((end, rt::Instant::now().checked_sub(ago).unwrap()));
            }
            window.answered(end);
            window.now
        };
        assert_eq!(round(&mut window, Duration::ZERO), 2 * WINDOW);
        for _ in 0..5 {
            round(&mut window, Duration::ZERO);
        }
        assert_eq!(window.now, bulk::WINDOW);
        // Queueing somewhere: back to where it began, and no further.
        assert_eq!(round(&mut window, PROMPT * 2), WINDOW);
        assert_eq!(round(&mut window, PROMPT * 2), WINDOW);
        // On the control stream it never grows.
        let mut window = Window::new(WINDOW);
        assert_eq!(round(&mut window, Duration::ZERO), WINDOW);
    }

    #[tokio::test]
    async fn uploads_end_when_refused_or_already_there() {
        let sent = Arc::new(AtomicUsize::new(0));
        let count = sent.clone();
        let files = server(move |msg| match msg {
            ClientMsg::StartUpload { size, .. } => vec![ServerMsg::UploadProgress { id: ID, received: size }],
            _ => {
                count.fetch_add(1, Ordering::Relaxed);
                vec![]
            }
        });
        files.upload(job(&files, 1), 1, offer(&bytes(CHUNK * 2)), |_| {}).await.unwrap();
        assert_eq!(sent.load(Ordering::Relaxed), 0, "nothing sent twice");

        let files = server(|_| vec![ServerMsg::UploadRefused { id: ID, reason: "no room".into() }]);
        assert_eq!(files.upload(job(&files, 1), 1, offer(b"x"), |_| {}).await, Err("no room".into()));
        // A server that makes no sense doesn't keep it going round.
        let files = server(|_| vec![ServerMsg::UploadProgress { id: ID, received: 0 }]);
        assert!(files.upload(job(&files, 1), 1, offer(&bytes(CHUNK * 9)), |_| {}).await.is_err());
        assert!(files.upload(job(&files, 1), 7, offer(b"x"), |_| {}).await.is_err(), "not connected there");
    }

    #[tokio::test]
    async fn downloads_come_whole_or_not_at_all() {
        for len in [0, 1, CHUNK, CHUNK * 9 + 1] {
            let file = bytes(len);
            let on_server = file.clone();
            let files = server(move |msg| match msg {
                ClientMsg::FetchAttachment { offset, .. } => {
                    assert!(offset == 0 || offset < len as u64, "asks for nothing past the end");
                    vec![chunk(&on_server, offset)]
                }
                other => panic!("{other:?}"),
            });
            assert_eq!(files.download(1, 1, ID, len as u64, |_| {}).await, Ok(file));
        }
    }

    #[tokio::test]
    async fn downloads_dont_trust_the_server() {
        let file = bytes(CHUNK * 3);
        let size = file.len() as u64;
        let wrong: [fn(&[u8], u64) -> ServerMsg; 4] = [
            // Longer than the message said, so memory would fill without end.
            |f, offset| match chunk(f, offset) {
                ServerMsg::AttachmentChunk { id, offset, data, .. } => {
                    ServerMsg::AttachmentChunk { id, offset, data, total: u64::MAX }
                }
                other => other,
            },
            // Out of order.
            |f, offset| chunk(f, (offset + CHUNK as u64) % f.len() as u64),
            // A short piece, and one far too long.
            |f, offset| ServerMsg::AttachmentChunk { id: ID, offset, total: f.len() as u64, data: vec![0; 5] },
            |f, offset| ServerMsg::AttachmentChunk { id: ID, offset, total: f.len() as u64, data: vec![0; CHUNK * 2] },
        ];
        for (n, wrong) in wrong.into_iter().enumerate() {
            let file = file.clone();
            let files = server(move |msg| match msg {
                ClientMsg::FetchAttachment { offset, .. } => vec![wrong(&file, offset)],
                _ => vec![],
            });
            let got = files.download(1, 1, ID, size, |_| {}).await;
            assert!(matches!(got, Err(FetchError::Failed(_))), "case {n}");
        }
        let files = server(|_| vec![ServerMsg::AttachmentUnavailable { id: ID }]);
        assert_eq!(files.download(1, 1, ID, size, |_| {}).await, Err(FetchError::Unavailable));
    }

    #[tokio::test]
    async fn older_servers_and_those_that_take_nothing_are_left_out() {
        let files = Files::default();
        let (tx, mut rx) = unbounded_channel();
        files.connected(1, 1, attachment::SINCE - 1, &info(9), tx.clone(), None);
        files.connected(2, 1, attachment::SINCE, &info(9), tx.clone(), None);
        files.connected(3, 1, attachment::SINCE, &ServerInfo { attachments: None, ..info(9) }, tx, None);
        assert_eq!(files.takers(&[1, 2, 3, 4]), [(2, 9)]);
        assert_eq!(files.holders(&[1, 2, 3, 4]), [2, 3], "one that stopped taking files may still have some");
        assert!(files.upload(job(&files, 1), 1, offer(b"x"), |_| {}).await.is_err());
        assert!(rx.try_recv().is_err(), "an older server hears nothing it wouldn't understand");
        // The limit follows the server's settings.
        assert!(files.observe(3, ServerMsg::ServerUpdated(info(20))).is_some(), "the UI wants this too");
        assert_eq!(files.takers(&[3]), [(3, 20)]);
        // A replaced connection's end doesn't take the new one with it.
        files.disconnected(3, 99);
        assert_eq!(files.takers(&[3]).len(), 1);
    }

    #[tokio::test]
    async fn cancelling_takes_uploads_back() {
        let files = Files::default();
        let (tx, mut rx) = unbounded_channel();
        files.connected(1, 1, attachment::SINCE, &info(9), tx, None);
        for over in [false, true] {
            let uploading = files.clone();
            files.start(1, move |this| async move {
                begin(&uploading, this, ID);
                if !over {
                    std::future::pending().await
                }
            });
            tokio::task::yield_now().await;
            files.cancel(1);
            let sent = [rx.try_recv(), rx.try_recv()];
            assert_eq!(sent, [Ok(start_of(ID)), Ok(ClientMsg::CancelUpload { id: ID })], "over: {over}");
        }
        // One that's settled has nothing to take back: its message has the files.
        let uploading = files.clone();
        files.start(1, move |this| async move {
            begin(&uploading, this, ID);
            assert_eq!(uploading.hand_over(this, || Ok(())), Some(Ok(())));
        });
        tokio::task::yield_now().await;
        files.cancel(1);
        assert_eq!(rx.try_recv(), Ok(start_of(ID)));
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn nothing_starts_once_its_stopped() {
        for (direct, again) in [(false, false), (false, true), (true, false), (true, true)] {
            let (files, mut rx) = slow_server();
            let uploading = files.clone();
            files.start(1, move |this| async move {
                let (_, blob) = file::seal(&ID.0, b"private", 256).unwrap();
                // Stopped meanwhile, and maybe tried again, with no `await` for this try to end at.
                uploading.cancel(1);
                if again {
                    let next = job(&uploading, 1);
                    begin(&uploading, next, AttachmentId([6; 16]));
                }
                if direct {
                    uploading.leave(this, &mut vec![1], "bo", ID, &blob, |_, _| {}).await;
                } else {
                    let _ = uploading.upload(this, 1, offer(&blob), |_| {}).await;
                }
                unreachable!("it goes no further");
            });
            settle().await;
            let case = format!("direct {direct}, again {again}");
            assert_eq!(rx.try_recv().ok(), again.then(|| start_of(AttachmentId([6; 16]))), "{case}");
            assert!(rx.try_recv().is_err(), "{case}");
            let inner = files.inner.lock().unwrap();
            assert_eq!(inner.jobs.len(), again as usize, "the next try stays on record: {case}");
            assert!(!inner.transfers.contains_key(&(1, ID, Way::Up)), "{case}");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stopping_an_upload_as_it_starts_takes_it_back() {
        let (files, mut rx) = slow_server();
        const TRIES: u64 = 3000;
        for n in 0..TRIES {
            let (uploading, ready) = (files.clone(), Arc::new(std::sync::Barrier::new(2)));
            let there = ready.clone();
            files.start(n, move |this| async move {
                let offer = Offer { id: AttachmentId(u128::from(n).to_le_bytes()), ..offer(b"x") };
                there.wait();
                let _ = uploading.upload(this, 1, offer, |_| {}).await;
            });
            ready.wait();
            // Now or a little later, to land on either side of the start.
            (0..n % 64 * 8).for_each(|_| std::hint::spin_loop());
            files.cancel(n);
        }
        // Every try is over once it has let go of its transfer.
        while !files.inner.lock().unwrap().transfers.is_empty() || Arc::strong_count(&files.inner) > 1 {
            rt::sleep(Duration::from_millis(1)).await;
        }
        let mut open = std::collections::HashSet::new();
        while let Ok(msg) = rx.try_recv() {
            match msg {
                ClientMsg::StartUpload { id, .. } => assert!(open.insert(id)),
                ClientMsg::CancelUpload { id } => assert!(open.remove(&id), "taken back before it started"),
                other => panic!("{other:?}"),
            }
        }
        assert!(open.is_empty(), "{} left with the server", open.len());
    }

    fn text_of(id: AttachmentId) -> ClientMsg {
        let (body, attachments) = ("look".into(), vec![id]);
        ClientMsg::SendText { channel: 1, body, pings: vec![], role_pings: vec![], reply_to: None, attachments }
    }

    fn drain(rx: &mut UnboundedReceiver<ClientMsg>) -> Vec<ClientMsg> {
        std::iter::from_fn(|| rx.try_recv().ok()).collect()
    }

    #[tokio::test]
    async fn a_channel_message_is_stopped_or_sent_and_never_both() {
        let (files, mut rx) = slow_server();
        // Its files are all there when it's stopped, and it hasn't noticed.
        let this = job(&files, 1);
        begin(&files, this, ID);
        assert!(files.stop(1));
        assert_eq!(files.post(this, 1, text_of(ID)), Ok(false));
        assert_eq!(drain(&mut rx), [start_of(ID), ClientMsg::CancelUpload { id: ID }]);
        assert!(!files.stop(1), "only once");

        // Tried again under the same number, the first try still can't post.
        let again = job(&files, 1);
        begin(&files, again, ID);
        assert_eq!(files.post(this, 1, text_of(ID)), Ok(false));
        assert_eq!(files.post(again, 1, text_of(ID)), Ok(true));
        assert!(!files.stop(1), "too late");
        assert_eq!(drain(&mut rx), [start_of(ID), text_of(ID)], "and its files stay");

        // The server refuses it. The next try can be stopped again, or it's given up on.
        for stop in [true, false] {
            let next = job(&files, 1);
            begin(&files, next, ID);
            assert_eq!(files.post(next, 1, text_of(ID)), Ok(true));
            if stop {
                job(&files, 1);
                assert!(files.stop(1));
            } else {
                files.cancel(1);
            }
            let sent = [start_of(ID), text_of(ID), ClientMsg::CancelUpload { id: ID }];
            assert_eq!(drain(&mut rx), sent, "stop: {stop}");
        }
        // With the connection gone it's neither: it failed, and can be stopped.
        let this = job(&files, 1);
        files.disconnected(1, 1);
        assert_eq!(files.post(this, 1, text_of(ID)), Err(LOST.into()));
        assert!(files.stop(1));
    }

    #[tokio::test]
    async fn a_direct_message_is_stopped_or_sent_and_never_both() {
        let (files, mut rx) = slow_server();
        let this = job(&files, 1);
        begin(&files, this, ID);
        assert!(files.stop(1));
        assert_eq!(files.hand_over(this, || unreachable!("it was stopped")), None);
        assert_eq!(drain(&mut rx), [start_of(ID), ClientMsg::CancelUpload { id: ID }]);

        // Tried again under the same number, the first try still can't send.
        let again = job(&files, 1);
        begin(&files, again, ID);
        assert_eq!(files.hand_over(this, || unreachable!("it was stopped")), None);
        // Too late once it's being sent, whatever tries: the message has its files.
        let sent = files.hand_over(again, || {
            assert!(!files.stop(1));
            files.cancel(1);
            files.stop_all();
            Ok(())
        });
        assert_eq!(sent, Some(Ok(())));
        assert!(!files.stop(1));
        assert_eq!(drain(&mut rx), [start_of(ID)]);

        // It couldn't be sent after all, so nothing has them.
        let this = job(&files, 1);
        begin(&files, this, ID);
        assert_eq!(files.hand_over(this, || Err("gone".into())), Some(Err("gone".into())));
        assert_eq!(drain(&mut rx), [start_of(ID), ClientMsg::CancelUpload { id: ID }]);
        assert!(files.inner.lock().unwrap().jobs.is_empty());
    }

    #[tokio::test]
    async fn stopping_and_sending_at_once_settles_on_one() {
        let (files, mut rx) = slow_server();
        for n in 0..2000 {
            let this = job(&files, n);
            begin(&files, this, ID);
            let ready = std::sync::Barrier::new(2);
            let direct = n % 2 == 0;
            let (stopped, sent) = std::thread::scope(|s| {
                let stopping = s.spawn(|| {
                    ready.wait();
                    files.stop(n)
                });
                ready.wait();
                let sent = if direct {
                    files.hand_over(this, || Ok(())).is_some()
                } else {
                    files.post(this, 1, text_of(ID)).unwrap()
                };
                (stopping.join().unwrap(), sent)
            });
            assert_ne!(stopped, sent, "try {n}");
            let mut want = vec![start_of(ID)];
            want.extend((sent && !direct).then(|| text_of(ID)));
            want.extend(stopped.then_some(ClientMsg::CancelUpload { id: ID }));
            assert_eq!(drain(&mut rx), want, "try {n}");
        }
    }

    #[tokio::test]
    async fn a_refused_post_can_still_be_taken_back() {
        let files = Files::default();
        let (tx, mut rx) = unbounded_channel();
        files.connected(1, 1, attachment::SINCE, &info(9), tx, None);
        let other = AttachmentId([6; 16]);
        // Posting ends with the message on its way, not with it posted.
        let post = |ids: &'static [AttachmentId]| {
            let uploading = files.clone();
            files.start(1, move |this| async move {
                ids.iter().for_each(|id| begin(&uploading, this, *id));
            });
        };
        post(&[ID, AttachmentId([6; 16])]);
        tokio::task::yield_now().await;
        // Another try that gets less far still knows what the first one left there.
        post(&[ID]);
        tokio::task::yield_now().await;
        files.cancel(1);
        assert_eq!([(); 3].map(|()| rx.try_recv()), [ID, other, ID].map(|id| Ok(start_of(id))));
        let cancelled = [rx.try_recv(), rx.try_recv()];
        assert_eq!(cancelled, [ID, other].map(|id| Ok(ClientMsg::CancelUpload { id })));
        assert!(rx.try_recv().is_err(), "each once");
        assert!(files.inner.lock().unwrap().jobs.is_empty());
    }

    #[tokio::test]
    async fn a_server_that_takes_only_some_files_forgets_them() {
        let files = Files::default();
        let (second, count) = (AttachmentId([6; 16]), Arc::new(Mutex::new(Vec::new())));
        for server in [1, 2] {
            let (tx, mut rx) = unbounded_channel();
            files.connected(server, 1, attachment::SINCE, &info(MAX_FILE_BYTES), tx, None);
            let (answers, cancelled) = (files.clone(), count.clone());
            tokio::spawn(async move {
                while let Some(msg) = rx.recv().await {
                    let answer = match msg {
                        ClientMsg::StartUpload { id, .. } if server == 1 && id == second => {
                            ServerMsg::UploadRefused { id, reason: "no room".into() }
                        }
                        ClientMsg::StartUpload { id, size, .. } => ServerMsg::UploadProgress { id, received: size },
                        ClientMsg::CancelUpload { id } => {
                            cancelled.lock().unwrap().push((server, id));
                            continue;
                        }
                        other => panic!("{other:?}"),
                    };
                    answers.observe(server, answer);
                }
            });
        }
        let this = job(&files, 1);
        let mut servers = vec![1, 2];
        assert_eq!(files.leave(this, &mut servers, "bo", ID, b"sealed", |_, _| {}).await, None);
        assert_eq!(servers, [1, 2]);
        assert_eq!(files.leave(this, &mut servers, "bo", second, b"sealed", |_, _| {}).await, Some("no room".into()));
        assert_eq!(servers, [2], "the message still goes through the other");
        tokio::task::yield_now().await;
        assert_eq!(*count.lock().unwrap(), [(1, ID), (1, second)], "and nothing is taken from there");
        assert_eq!(files.inner.lock().unwrap().jobs[&1].uploads, [(2, ID), (2, second)]);
    }

    #[tokio::test]
    async fn a_direct_message_has_a_preview_on_every_server_or_none() {
        for refuses in [None, Some(1), Some(2)] {
            let files = Files::default();
            let taken = Arc::new(Mutex::new(Vec::new()));
            for server in [1, 2] {
                let (tx, mut rx) = unbounded_channel();
                files.connected(server, 1, attachment::PREVIEWS_SINCE, &info(MAX_FILE_BYTES), tx, None);
                let (answers, taken) = (files.clone(), taken.clone());
                tokio::spawn(async move {
                    while let Some(msg) = rx.recv().await {
                        let answer = match msg {
                            ClientMsg::StartUpload { id, .. } if refuses == Some(server) && id != ID => {
                                ServerMsg::UploadRefused { id, reason: "no room".into() }
                            }
                            ClientMsg::StartUpload { id, size, name, media_type, preview_of, .. } => {
                                assert_eq!((&*name, &*media_type, preview_of), ("", "", None), "a file like any other");
                                taken.lock().unwrap().push((server, id));
                                ServerMsg::UploadProgress { id, received: size }
                            }
                            ClientMsg::CancelUpload { id } => {
                                taken.lock().unwrap().retain(|t| *t != (server, id));
                                continue;
                            }
                            other => panic!("{other:?}"),
                        };
                        answers.observe(server, answer);
                    }
                });
            }
            let this = job(&files, 1);
            let mut servers = vec![1, 2];
            assert_eq!(files.leave(this, &mut servers, "bo", ID, b"sealed", |_, _| {}).await, None);
            let left = files.leave_preview(this, &servers, "bo", b"small").await;
            settle().await;
            let mut want = vec![(1, ID), (2, ID)];
            match left {
                Ok(p) => {
                    assert_eq!((refuses, p.size), (None, 5));
                    want.extend([(1, p.id), (2, p.id)]);
                }
                Err(why) => assert!(refuses.is_some() && why == "no room"),
            }
            assert_eq!(*taken.lock().unwrap(), want, "refused by {refuses:?}");
            assert_eq!(files.inner.lock().unwrap().jobs[&1].uploads, want, "and all of it can be taken back");
        }
    }

    #[tokio::test]
    async fn previews_are_for_servers_that_know_them() {
        let files = Files::default();
        let (tx, _rx) = unbounded_channel();
        files.connected(1, 1, attachment::PREVIEWS_SINCE, &info(9), tx.clone(), None);
        files.connected(2, 1, attachment::PREVIEWS_SINCE - 1, &info(9), tx, None);
        // 3 is reconnecting.
        assert_eq!([&[1][..], &[2], &[1, 2], &[1, 3]].map(|s| files.previews(s)), [true, false, false, false]);
    }

    /// One server hangs once it has the message's files, the other says no or yes to every preview.
    #[tokio::test(start_paused = true)]
    async fn a_server_that_goes_quiet_holds_a_message_up_only_once() {
        for refuses in [false, true] {
            let files = Files::default();
            let asked = Arc::new(Mutex::new(Vec::new()));
            for server in [1, 2] {
                let (tx, mut rx) = unbounded_channel();
                files.connected(server, 1, attachment::PREVIEWS_SINCE, &info(MAX_FILE_BYTES), tx, None);
                let (answers, asked) = (files.clone(), asked.clone());
                tokio::spawn(async move {
                    while let Some(msg) = rx.recv().await {
                        let ClientMsg::StartUpload { id, size, .. } = msg else { continue };
                        asked.lock().unwrap().push(server);
                        match server {
                            1 => {}
                            _ if refuses => {
                                answers.observe(server, ServerMsg::UploadRefused { id, reason: "no room".into() });
                            }
                            _ => {
                                answers.observe(server, ServerMsg::UploadProgress { id, received: size });
                            }
                        }
                    }
                });
            }
            let this = job(&files, 1);
            let (mut list, mut described) = (Vec::new(), Vec::new());
            for n in 0..10 {
                let (maker, preview) = Preview::new();
                maker.made(bytes(10).into());
                let (id, name, media_type) = (AttachmentId([n; 16]), String::new(), String::new());
                list.push(OutgoingFile { id, name, media_type, bytes: bytes(100).into(), preview: Some(preview) });
                let (name, media_type) = Default::default();
                described.push(DmAttachment { id, key: [0; 32], name, media_type, size: 100, preview: None });
            }
            let start = tokio::time::Instant::now();
            files.leave_previews(this, &[1, 2], "bo", &list, &mut described).await;
            settle().await;
            assert!(start.elapsed() < STALL * 2, "{:?}", start.elapsed());
            asked.lock().unwrap().sort_unstable();
            assert_eq!(*asked.lock().unwrap(), [1, 2], "the other nine aren't tried");
            assert!(described.iter().all(|d| d.preview.is_none()), "both get the same message");
            assert!(files.inner.lock().unwrap().jobs[&1].uploads.is_empty(), "and what's there is taken back");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_message_waits_for_its_preview_but_not_forever() {
        let file = |len: usize| {
            let (maker, preview) = Preview::new();
            let (name, media_type) = Default::default();
            (maker, OutgoingFile { id: ID, name, media_type, bytes: bytes(len).into(), preview: Some(preview) })
        };
        let (maker, photo) = file(100);
        let soon = || rt::Instant::now() + PREVIEW_WAIT;
        let (made, ()) = tokio::join!(preview_of(&photo, soon()), async {
            tokio::time::sleep(PREVIEW_WAIT / 2).await;
            maker.made(bytes(10).into());
        });
        assert_eq!(made.as_deref(), Some(&bytes(10)[..]));
        let now = rt::Instant::now();
        assert_eq!(preview_of(&photo, now).await.as_deref(), Some(&bytes(10)[..]), "there for the next try too");
        let (_maker, photo) = file(100);
        assert_eq!(preview_of(&photo, soon()).await, None, "never made");
        let (maker, photo) = file(100);
        drop(maker);
        let start = tokio::time::Instant::now();
        assert_eq!(preview_of(&photo, soon()).await, None);
        assert_eq!(start.elapsed(), Duration::ZERO, "nothing to wait for");
        // No use if it's no smaller.
        let (maker, photo) = file(10);
        maker.made(bytes(10).into());
        assert_eq!(preview_of(&photo, soon()).await, None);
        let (maker, photo) = file(10);
        assert!(!maker.unwanted());
        drop(photo);
        assert!(maker.unwanted());
    }

    /// Server 1 with a queue of what it's asked, answered by hand.
    fn slow_server() -> (Files, UnboundedReceiver<ClientMsg>) {
        let files = Files::default();
        let (tx, rx) = unbounded_channel();
        files.connected(1, 1, attachment::SINCE, &info(MAX_FILE_BYTES), tx, None);
        (files, rx)
    }

    fn channel_file() -> FileKey {
        FileKey { place: Place::Server(1), id: ID }
    }

    type Results = Arc<Mutex<Vec<Result<Vec<u8>, FetchError>>>>;

    /// Starts fetching a file of `size` bytes.
    fn fetch_file(files: &Files, size: u64, results: &Results) {
        let (downloading, results) = (files.clone(), results.clone());
        let work = move |number| async move { downloading.download(number, 1, ID, size, |_| {}).await };
        files.fetch(channel_file(), work, move |result| results.lock().unwrap().push(result));
    }

    async fn settle() {
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn a_download_started_again_ignores_answers_to_the_first() {
        // However far the first one got, and however soon the next one follows.
        for (answered, notices) in [(0, true), (0, false), (2, true), (2, false)] {
            let (files, mut rx) = slow_server();
            let file = bytes(CHUNK * 9 + 5);
            let results = Results::default();
            fetch_file(&files, file.len() as u64, &results);
            settle().await;
            let mut asked = std::collections::VecDeque::new();
            let hear = |rx: &mut UnboundedReceiver<ClientMsg>, asked: &mut std::collections::VecDeque<u64>| {
                while let Ok(ClientMsg::FetchAttachment { offset, .. }) = rx.try_recv() {
                    asked.push_back(offset);
                }
            };
            hear(&mut rx, &mut asked);
            for _ in 0..answered {
                files.observe(1, chunk(&file, asked.pop_front().unwrap()));
            }
            settle().await;
            // Scrolled away and back, twice.
            for _ in 0..2 {
                files.cancel_fetch(&channel_file());
                if notices {
                    settle().await;
                }
                fetch_file(&files, file.len() as u64, &results);
            }
            settle().await;
            // The server answers everything it was asked, in order.
            loop {
                hear(&mut rx, &mut asked);
                let Some(offset) = asked.pop_front() else { break };
                files.observe(1, chunk(&file, offset));
                settle().await;
            }
            let case = format!("answered {answered}, notices {notices}");
            assert_eq!(*results.lock().unwrap(), [Ok(file)], "{case}");
            let inner = files.inner.lock().unwrap();
            assert!(inner.transfers.is_empty() && inner.fetches.is_empty(), "{case}");
        }
    }

    #[tokio::test]
    async fn a_transfer_that_ends_late_leaves_its_successor_alone() {
        let (files, _rx) = slow_server();
        let old = files.line(1, ID, Way::Down, 1).unwrap();
        old.ask(0).unwrap();
        let mut new = files.line(1, ID, Way::Down, 2).unwrap();
        assert!(old.ask(1).is_err(), "it's over");
        assert!(files.line(1, ID, Way::Down, 1).is_err(), "and can't take it back");
        drop(old);
        new.ask(0).unwrap();
        // The first answer was for the old one.
        files.observe(1, ServerMsg::AttachmentUnavailable { id: ID });
        assert!(new.answers.try_recv().is_err());
        files.observe(1, chunk(b"new", 0));
        assert!(matches!(new.answers.try_recv(), Ok(Answer::Chunk { total: 3, .. })));

        // Over a new connection nothing old is still to come.
        new.ask(3).unwrap();
        let (tx, _rx) = unbounded_channel();
        files.connected(1, 2, attachment::SINCE, &info(9), tx, None);
        let mut newest = files.line(1, ID, Way::Down, 3).unwrap();
        drop(new);
        newest.ask(0).unwrap();
        files.observe(1, chunk(b"newest", 0));
        assert!(newest.answers.try_recv().is_ok());
        drop(newest);
        assert!(files.inner.lock().unwrap().transfers.is_empty());

        // Uploads too.
        let old = files.line(1, ID, Way::Up, 4).unwrap();
        let (tx, _rx) = unbounded_channel();
        files.connected(1, 3, attachment::SINCE, &info(9), tx, None);
        let mut new = files.line(1, ID, Way::Up, 5).unwrap();
        drop(old);
        files.observe(1, ServerMsg::UploadProgress { id: ID, received: 0 });
        assert!(new.answers.try_recv().is_ok());
    }

    #[tokio::test]
    async fn a_fetch_that_ends_late_leaves_its_successor_alone() {
        let (files, _rx) = slow_server();
        let results = Results::default();
        fetch_file(&files, 5, &results);
        let first = files.inner.lock().unwrap().fetches[&channel_file()].0;
        files.cancel_fetch(&channel_file());
        fetch_file(&files, 5, &results);
        // The first one was just finishing when it was cancelled.
        assert!(!files.end_fetch(&channel_file(), first));
        assert!(files.inner.lock().unwrap().fetches.contains_key(&channel_file()), "it can still be cancelled");
    }
}
