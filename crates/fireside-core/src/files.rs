//! Files attached to messages: sending them along with a message, and fetching them.
//!
//! See [`fireside_proto::attachment`] for what goes over the wire. A file is held in memory while
//! it's sent or fetched, so no build needs a temporary folder and nothing private is left in one.
//!
//! For a direct message each file is encrypted here with a key of its own before any server sees
//! a byte of it, and left with every server you share with the person that takes files. The key,
//! name, type and real size go inside the encrypted message.
//!
//! What a server sends back is checked: the length has to be what the message said, piece by
//! piece, and a direct message's file has to decrypt.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fireside_identity::file;
use fireside_proto::attachment::{self, CHUNK, MAX_FILE_BYTES, WINDOW, padded_size};
use fireside_proto::dm::DmAttachment;
use fireside_proto::{
    AttachmentId, AttachmentLimits, ChannelId, ClientMsg, MessageId, RoleId, ServerInfo, ServerMsg, UploadTarget,
};
use futures_util::future::join_all;
use tokio::sync::Semaphore;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::rt::{self, Task};
use crate::{Event, ServerId, Shared, dm};

/// How long a server may take over one step before a transfer is given up on.
const STALL: Duration = Duration::from_secs(60);
/// Files fetched at once. The rest wait their turn.
const FETCHES: usize = 3;
/// What an encrypted file is longer than its padded contents by: a nonce and a tag.
const SEAL_BYTES: u64 = (fireside_identity::dm::NONCE_LEN + fireside_identity::dm::TAG_LEN) as u64;

const LOST: &str = "the connection to the server was lost";
const STALLED: &str = "the server stopped answering";
const GONE: &str = "this file isn't on the server any more";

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
}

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
    /// Stops a job and takes back what it uploaded. Never answered.
    Cancel(JobId),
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
    limits: Option<AttachmentLimits>,
}

/// Which way a file is going.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Way {
    Up,
    Down,
}

type TransferKey = (ServerId, AttachmentId, Way);

/// A running job, and what it has uploaded or is uploading.
struct Job {
    task: Option<Task>,
    uploads: Vec<(ServerId, AttachmentId)>,
}

#[derive(Default)]
struct Inner {
    links: HashMap<ServerId, Link>,
    /// Who hears each transfer's answers. Dropping one ends its transfer.
    transfers: HashMap<TransferKey, UnboundedSender<Answer>>,
    jobs: HashMap<JobId, Job>,
    fetches: HashMap<FileKey, Task>,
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

/// One transfer's end of the line. Dropping it stops listening.
struct Line {
    files: Files,
    key: TransferKey,
    tx: UnboundedSender<ClientMsg>,
    answers: UnboundedReceiver<Answer>,
}

impl Line {
    fn send(&self, msg: ClientMsg) -> Result<(), String> {
        self.tx.send(msg).map_err(|_| LOST.to_owned())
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
        self.files.inner.lock().unwrap().transfers.remove(&self.key);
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
    ) {
        let mut inner = self.inner.lock().unwrap();
        // Whatever was going over an older connection to it.
        inner.transfers.retain(|(s, ..), _| *s != server);
        if version >= attachment::SINCE {
            inner.links.insert(server, Link { conn, tx, limits: info.attachments });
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
        if let Some(transfer) = self.inner.lock().unwrap().transfers.get(&(server, id, way)) {
            let _ = transfer.send(answer);
        }
        None
    }

    fn line(&self, server: ServerId, id: AttachmentId, way: Way) -> Result<Line, String> {
        let mut inner = self.inner.lock().unwrap();
        let tx = inner.links.get(&server).ok_or("you're not connected to that server")?.tx.clone();
        let key = (server, id, way);
        if inner.transfers.contains_key(&key) {
            return Err("that file is already on its way".into());
        }
        let (answer, answers) = unbounded_channel();
        inner.transfers.insert(key, answer);
        Ok(Line { files: self.clone(), key, tx, answers })
    }

    /// The largest file each of `servers` takes, leaving out those that take none.
    fn takers(&self, servers: &[ServerId]) -> Vec<(ServerId, u64)> {
        let inner = self.inner.lock().unwrap();
        let max = |s: &ServerId| Some((*s, inner.links.get(s)?.limits?.max_bytes));
        servers.iter().filter_map(max).collect()
    }

    /// Those of `servers` that know about files, whether or not they take new ones.
    fn holders(&self, servers: &[ServerId]) -> Vec<ServerId> {
        let inner = self.inner.lock().unwrap();
        servers.iter().copied().filter(|s| inner.links.contains_key(s)).collect()
    }

    /// Uploads one file, calling `progress` with how much of it is there.
    async fn upload(&self, server: ServerId, offer: Offer<'_>, progress: impl Fn(u64)) -> Result<(), String> {
        let Offer { id, target, name, media_type, bytes } = offer;
        let mut line = self.line(server, id, Way::Up)?;
        let size = bytes.len() as u64;
        let (name, media_type) = (name.to_owned(), media_type.to_owned());
        line.send(ClientMsg::StartUpload { id, target, name, media_type, size })?;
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
                }
                Answer::Refused(why) => return Err(why),
                _ => return Err("the server lost track of the upload".into()),
            }
            while sent < there.unwrap_or(0) + (WINDOW * CHUNK) as u64
                && let Some(chunk) = chunks.next()
            {
                sent += chunk.len() as u64;
                line.send(ClientMsg::UploadChunk { id, data: chunk.to_vec() })?;
            }
        }
    }

    /// Fetches a file that should be `size` bytes long, calling `progress` as it comes in.
    async fn download(
        &self,
        server: ServerId,
        id: AttachmentId,
        size: u64,
        progress: impl Fn(u64),
    ) -> Result<Vec<u8>, FetchError> {
        let mut line = self.line(server, id, Way::Down)?;
        let mut out: Vec<u8> = Vec::new();
        let mut asked = 0u64;
        loop {
            let got = out.len() as u64;
            while asked == 0 || (asked < size && asked < got + (WINDOW * CHUNK) as u64) {
                line.send(ClientMsg::FetchAttachment { id, offset: asked })?;
                asked += CHUNK as u64;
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

    /// Notes that `job` is about to upload `id` to `server`, for taking it back.
    fn note(&self, job: JobId, server: ServerId, id: AttachmentId) {
        if let Some(job) = self.inner.lock().unwrap().jobs.get_mut(&job) {
            job.uploads.push((server, id));
        }
    }

    /// Tells servers to forget uploads no message will name.
    fn take_back(&self, uploads: &[(ServerId, AttachmentId)]) {
        let inner = self.inner.lock().unwrap();
        for (server, id) in uploads {
            if let Some(link) = inner.links.get(server) {
                let _ = link.tx.send(ClientMsg::CancelUpload { id: *id });
            }
        }
    }

    /// Runs `work` as `job`, which says whether it worked. One that didn't stays on record until
    /// it's tried again or cancelled, along with what it uploaded.
    fn start(&self, job: JobId, work: impl Future<Output = bool> + rt::MaybeSend + 'static) {
        let old = self.inner.lock().unwrap().jobs.insert(job, Job { task: None, uploads: Vec::new() });
        if let Some(task) = old.and_then(|j| j.task) {
            task.abort();
        }
        let files = self.clone();
        let task = rt::spawn(async move {
            if work.await {
                files.inner.lock().unwrap().jobs.remove(&job);
            }
        });
        // Unless it finished already.
        if let Some(job) = self.inner.lock().unwrap().jobs.get_mut(&job) {
            job.task = Some(task);
        }
    }

    /// Takes back what a job that failed for good uploaded. (A channel message tried again uses
    /// it.)
    fn forget_uploads(&self, job: JobId) {
        let uploads = self.inner.lock().unwrap().jobs.get_mut(&job).map(|j| std::mem::take(&mut j.uploads));
        self.take_back(&uploads.unwrap_or_default());
    }

    fn cancel(&self, job: JobId) {
        let Some(job) = self.inner.lock().unwrap().jobs.remove(&job) else { return };
        if let Some(task) = job.task {
            task.abort();
        }
        self.take_back(&job.uploads);
    }

    /// Fetches `key` with `work` unless that's already happening.
    fn fetch(&self, key: FileKey, work: impl Future<Output = ()> + rt::MaybeSend + 'static) {
        if self.inner.lock().unwrap().fetches.contains_key(&key) {
            return;
        }
        let (files, done) = (self.clone(), key.clone());
        // Holds the task back until it's on record, so it can't finish first.
        let (go, started) = tokio::sync::oneshot::channel::<()>();
        let task = rt::spawn(async move {
            let _ = started.await;
            let _turn = files.turns.acquire().await;
            work.await;
            files.inner.lock().unwrap().fetches.remove(&done);
        });
        self.inner.lock().unwrap().fetches.insert(key, task);
        let _ = go.send(());
    }

    fn cancel_fetch(&self, key: &FileKey) {
        if let Some(task) = self.inner.lock().unwrap().fetches.remove(key) {
            task.abort();
        }
    }

    /// Stops everything, when switching identities: it was the old one's.
    pub fn stop_all(&self) {
        let jobs: Vec<JobId> = self.inner.lock().unwrap().jobs.keys().copied().collect();
        jobs.into_iter().for_each(|job| self.cancel(job));
        let fetches = std::mem::take(&mut self.inner.lock().unwrap().fetches);
        fetches.into_values().for_each(|task| task.abort());
    }
}

/// A file as a server is told of it.
struct Offer<'a> {
    id: AttachmentId,
    target: UploadTarget,
    name: &'a str,
    media_type: &'a str,
    bytes: &'a [u8],
}

fn emit(shared: &Shared, event: FileEvent) {
    (shared.sink)(Event::File(event));
}

/// Reports how a job went. True if it worked.
fn finished(shared: &Shared, job: JobId, result: Result<(), String>) -> bool {
    let worked = result.is_ok();
    emit(shared, result.map_or_else(|why| FileEvent::Failed { job, why }, |()| FileEvent::Sent(job)));
    worked
}

pub(crate) fn command(shared: &Arc<Shared>, command: FileCommand) {
    let files = &shared.files;
    match command {
        FileCommand::Post { job, server, post, files: list } => {
            let shared = shared.clone();
            files.start(job, async move {
                let result = send_post(&shared, job, server, post, &list).await;
                finished(&shared, job, result)
            });
        }
        FileCommand::Dm { job, peer, body, reply, files: list } => {
            let shared = shared.clone();
            files.start(job, async move {
                let result = send_dm(&shared, job, &peer, body, reply, list).await;
                if result.is_err() {
                    shared.files.forget_uploads(job);
                }
                finished(&shared, job, result)
            });
        }
        FileCommand::Cancel(job) => files.cancel(job),
        FileCommand::Fetch(source) => {
            let shared = shared.clone();
            files.fetch(source.key(), async move {
                let key = source.key();
                let result = fetch(&shared, source).await.map(Arc::from);
                emit(&shared, FileEvent::Fetched { key, result });
            });
        }
        FileCommand::CancelFetch(key) => files.cancel_fetch(&key),
    }
}

async fn send_post(
    shared: &Arc<Shared>,
    job: JobId,
    server: ServerId,
    post: Post,
    list: &[OutgoingFile],
) -> Result<(), String> {
    let files = &shared.files;
    let total: u64 = list.iter().map(|f| f.bytes.len() as u64).sum();
    let mut before = 0;
    for file in list {
        files.note(job, server, file.id);
        let offer = Offer {
            id: file.id,
            target: UploadTarget::Channel(post.channel),
            name: &file.name,
            media_type: &file.media_type,
            bytes: &file.bytes,
        };
        files
            .upload(server, offer, |n| emit(shared, FileEvent::Sending { job, sent: before + n, total }))
            .await
            .map_err(|why| format!("{}: {why}", file.name))?;
        before += file.bytes.len() as u64;
    }
    let Post { channel, body, pings, role_pings, reply_to } = post;
    let attachments = list.iter().map(|f| f.id).collect();
    let msg = ClientMsg::SendText { channel, body, pings, role_pings, reply_to, attachments };
    let tx = files.inner.lock().unwrap().links.get(&server).map(|l| l.tx.clone());
    tx.and_then(|tx| tx.send(msg).ok()).ok_or_else(|| LOST.to_owned())
}

async fn send_dm(
    shared: &Arc<Shared>,
    job: JobId,
    peer: &str,
    body: String,
    reply: Option<dm::MessageId>,
    list: Vec<OutgoingFile>,
) -> Result<(), String> {
    let files = &shared.files;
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
    for file in list {
        // One at a time, so only one encrypted copy is in memory.
        let id = new_id()?;
        let (key, blob) = file::seal(&id.0, &file.bytes, padded_size(file.bytes.len() as u64) as usize)
            .map_err(|e| format!("{}: {e}", file.name))?;
        let uploads = servers.iter().map(|&server| {
            files.note(job, server, id);
            let target = UploadTarget::Dm(peer.to_owned());
            let offer = Offer { id, target, name: "", media_type: "", bytes: &blob };
            async move { (server, files.upload(server, offer, |n| report(server, before + n)).await) }
        });
        let mut problem = None;
        for (server, result) in join_all(uploads).await {
            if let Err(why) = result {
                tracing::info!(server, "couldn't leave a file for a direct message: {why}");
                servers.retain(|s| *s != server);
                sent.lock().unwrap().remove(&server);
                problem = Some(why);
            }
        }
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
        });
    }
    let identity = shared.identity.read().unwrap();
    if identity.uid() != uid {
        return Err("you switched identities".into());
    }
    shared.dms.send_with_files(peer, body, reply, described, servers, &identity)
}

async fn fetch(shared: &Arc<Shared>, source: Source) -> Result<Vec<u8>, String> {
    let (files, key, total) = (&shared.files, source.key(), source.size());
    if total > MAX_FILE_BYTES {
        return Err("it's too big".into());
    }
    match source {
        Source::Channel { server, id, size } => {
            let progress = |received| emit(shared, FileEvent::Fetching { key: key.clone(), received, total });
            files.download(server, id, size, progress).await.map_err(|e| match e {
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
                match files.download(*server, file.id, sealed, progress).await {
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
        files.connected(1, 1, attachment::SINCE, &info(MAX_FILE_BYTES), tx);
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
        Offer { id: ID, target: UploadTarget::Channel(1), name: "a.png", media_type: "image/png", bytes }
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
            files.upload(1, offer(&file), |n| *last.lock().unwrap() = n).await.unwrap();
            assert_eq!(*got.lock().unwrap(), file);
            assert_eq!(*last.lock().unwrap(), len as u64);
        }
    }

    #[tokio::test]
    async fn no_more_than_the_window_is_ever_on_its_way() {
        let (tx, mut rx) = unbounded_channel();
        let files = Files::default();
        files.connected(1, 1, attachment::SINCE, &info(MAX_FILE_BYTES), tx);
        let file = bytes(CHUNK * (WINDOW + 3));
        let going = tokio::spawn({
            let files = files.clone();
            async move { files.upload(1, offer(&file), |_| {}).await }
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
        files.upload(1, offer(&bytes(CHUNK * 2)), |_| {}).await.unwrap();
        assert_eq!(sent.load(Ordering::Relaxed), 0, "nothing sent twice");

        let files = server(|_| vec![ServerMsg::UploadRefused { id: ID, reason: "no room".into() }]);
        assert_eq!(files.upload(1, offer(b"x"), |_| {}).await, Err("no room".into()));
        // A server that makes no sense doesn't keep it going round.
        let files = server(|_| vec![ServerMsg::UploadProgress { id: ID, received: 0 }]);
        assert!(files.upload(1, offer(&bytes(CHUNK * 9)), |_| {}).await.is_err());
        assert!(files.upload(7, offer(b"x"), |_| {}).await.is_err(), "not connected there");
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
            assert_eq!(files.download(1, ID, len as u64, |_| {}).await, Ok(file));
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
            let got = files.download(1, ID, size, |_| {}).await;
            assert!(matches!(got, Err(FetchError::Failed(_))), "case {n}");
        }
        let files = server(|_| vec![ServerMsg::AttachmentUnavailable { id: ID }]);
        assert_eq!(files.download(1, ID, size, |_| {}).await, Err(FetchError::Unavailable));
    }

    #[tokio::test]
    async fn older_servers_and_those_that_take_nothing_are_left_out() {
        let files = Files::default();
        let (tx, mut rx) = unbounded_channel();
        files.connected(1, 1, attachment::SINCE - 1, &info(9), tx.clone());
        files.connected(2, 1, attachment::SINCE, &info(9), tx.clone());
        files.connected(3, 1, attachment::SINCE, &ServerInfo { attachments: None, ..info(9) }, tx);
        assert_eq!(files.takers(&[1, 2, 3, 4]), [(2, 9)]);
        assert_eq!(files.holders(&[1, 2, 3, 4]), [2, 3], "one that stopped taking files may still have some");
        assert!(files.upload(1, offer(b"x"), |_| {}).await.is_err());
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
        files.connected(1, 1, attachment::SINCE, &info(9), tx);
        for worked in [None, Some(false)] {
            let uploading = files.clone();
            files.start(1, async move {
                uploading.note(1, 1, ID);
                match worked {
                    Some(worked) => worked,
                    None => std::future::pending().await,
                }
            });
            tokio::task::yield_now().await;
            files.cancel(1);
            assert_eq!(rx.recv().await, Some(ClientMsg::CancelUpload { id: ID }), "{worked:?}");
        }
        // One that worked has nothing to take back: its message has the files.
        let uploading = files.clone();
        files.start(1, async move {
            uploading.note(1, 1, ID);
            true
        });
        tokio::task::yield_now().await;
        files.cancel(1);
        assert!(rx.try_recv().is_err());
    }
}
