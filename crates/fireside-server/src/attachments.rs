//! Files attached to messages: taking uploads, keeping them on disk, handing them out and
//! cleaning up. See [`fireside_proto::attachment`] for how clients use this.
//!
//! - **On disk** each file has a random name of the server's own, never one a client chose. The
//!   database holds the rest. Until it's all there its name starts with [`UNFINISHED`]. Nothing
//!   else in the folder is touched, in case it's shared with something else.
//! - **Who may fetch one** is decided on every chunk: for a channel's file whoever can see the
//!   channel at that moment, for a direct message's its two people, and before a message has
//!   claimed it only the uploader, along with the moderators while the message is held for them
//!   (see [`crate::automod`]). Anyone else hears what they'd hear about a file that doesn't
//!   exist.
//! - **Previews** of channel pictures are in a table of their own, and belong to a file: who may
//!   fetch one, and how long it's kept, is whatever goes for its file at that moment.
//! - **Space** is bounded per file, per member and in total ([`Config`]), counting uploads still
//!   on their way at their full size, so many at once can't slip past together. A full server
//!   refuses new files rather than delete old ones.
//! - **Cleaning up.** Deleting a message or channel deletes its files' rows with it, and a
//!   database trigger notes the file names, so whichever way a row goes its file follows, even
//!   if the server stops in between. Files no message claimed within [`UNCLAIMED_SECS`], and a
//!   direct message's after `dm_retention_days`, go the same way.

use std::collections::HashMap;
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fireside_identity::Uid;
use fireside_proto::attachment::{self, CHUNK, MAX_FILE_BYTES, MAX_PER_MESSAGE, MAX_PREVIEW_BYTES, Preview};
use fireside_proto::{
    Attachment, AttachmentId, AttachmentLimits, ChannelId, MessageId, Permissions, ServerMsg, TextMessage,
    UploadTarget, UserInfo,
};
use serde::{Deserialize, Serialize};
use tokio::fs;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::sync::Notify;

use crate::Ctx;
use crate::db::{Db, now};
use crate::dm::member_since;

/// What the names of files still being uploaded start with.
const UNFINISHED: &str = "fireside-upload-";
/// How long an uploaded file waits for a message to claim it.
const UNCLAIMED_SECS: i64 = 60 * 60;
/// How often expired and unclaimed files are looked for.
const SWEEP_EVERY: Duration = Duration::from_secs(10 * 60);
/// The least a file counts for against the limits: about what it takes on disk however small.
const MIN_COST: u64 = 4096;
/// Uploads one connection may have under way.
const MAX_OPEN: usize = MAX_PER_MESSAGE;

/// `[attachments]` in config.toml.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(default)]
pub struct Config {
    /// Let people attach files to messages.
    pub enabled: bool,
    /// Largest file, in megabytes (at most 100).
    pub max_file_mb: u32,
    /// Most all files together may take up, in megabytes. New ones are refused past it.
    pub max_total_mb: u32,
    /// Most one member's files may take up, in megabytes.
    pub max_member_mb: u32,
    /// Folder the files are kept in; a relative one is inside the data directory.
    pub dir: PathBuf,
}

impl Default for Config {
    fn default() -> Self {
        Self { enabled: true, max_file_mb: 25, max_total_mb: 5 * 1024, max_member_mb: 1024, dir: "attachments".into() }
    }
}

impl Config {
    fn max_bytes(&self) -> u64 {
        (u64::from(self.max_file_mb) << 20).min(MAX_FILE_BYTES)
    }

    pub fn limits(&self) -> Option<AttachmentLimits> {
        self.enabled.then(|| AttachmentLimits { max_bytes: self.max_bytes() })
    }
}

/// The server's file store: where it is, and the space promised to uploads on their way.
pub struct Store {
    dir: PathBuf,
    reserved: Arc<Mutex<HashMap<String, u64>>>,
    /// Held from counting what's stored to reserving room for more, and while an upload goes from
    /// reserved to stored, so it's always counted as one or the other.
    gate: tokio::sync::Mutex<()>,
    /// Wakes [`run`] when something with files may have been deleted.
    swept: Notify,
}

/// Room kept for an upload until it's stored or dropped.
struct Reservation {
    reserved: Arc<Mutex<HashMap<String, u64>>>,
    uid: String,
    bytes: u64,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let mut reserved = self.reserved.lock().unwrap();
        if let Some(held) = reserved.get_mut(&self.uid) {
            *held = held.saturating_sub(self.bytes);
            if *held == 0 {
                reserved.remove(&self.uid);
            }
        }
    }
}

fn cost(size: u64) -> u64 {
    size.max(MIN_COST)
}

impl Store {
    /// `data` is the data directory, where `config.toml` is.
    pub fn new(config: &Config, data: &Path) -> Self {
        Self {
            dir: data.join(&config.dir),
            reserved: Default::default(),
            gate: Default::default(),
            swept: Notify::new(),
        }
    }

    /// Keeps other accounts on the machine out of the folder, which servers used to leave open to
    /// them. One that isn't inside `data` may be shared on purpose.
    #[cfg(unix)]
    fn tighten(&self, data: &Path) {
        let inside = |dir: PathBuf| data.canonicalize().is_ok_and(|data| dir != data && dir.starts_with(data));
        if self.dir.canonicalize().is_ok_and(inside) {
            crate::private::tighten(&self.dir);
        }
    }

    /// Something that may have had files was deleted: clear them up soon.
    pub fn sweep_soon(&self) {
        self.swept.notify_one();
    }

    /// Keeps room for `size` more bytes from `uid`, or says why there isn't any.
    async fn reserve(
        &self,
        db: &Db,
        limits: &Config,
        uid: &str,
        size: u64,
    ) -> anyhow::Result<Result<Reservation, String>> {
        let _gate = self.gate.lock().await;
        let (total, theirs) = db.attachment_bytes(uid).await?;
        let bytes = cost(size);
        let mut reserved = self.reserved.lock().unwrap();
        let on_the_way: u64 = reserved.values().sum();
        let own = reserved.get(uid).copied().unwrap_or(0);
        if theirs + own + bytes > u64::from(limits.max_member_mb) << 20 {
            return Ok(Err(format!(
                "your files here would take up more than the {} each member gets",
                attachment::size_label(u64::from(limits.max_member_mb) << 20)
            )));
        }
        if total + on_the_way + bytes > u64::from(limits.max_total_mb) << 20 {
            return Ok(Err("this server has no room left for files".into()));
        }
        *reserved.entry(uid.to_owned()).or_default() += bytes;
        Ok(Ok(Reservation { reserved: self.reserved.clone(), uid: uid.to_owned(), bytes }))
    }

    /// Clears up uploads cut off when the server stopped. Run before anyone can connect. Touches
    /// only files with the names those have.
    async fn drop_strays(&self, db: &Db) -> anyhow::Result<()> {
        let mut entries = match fs::read_dir(&self.dir).await {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        let mut dropped = 0;
        while let Some(entry) = entries.next_entry().await? {
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else { continue };
            let random = |file: &&str| file.len() == 32 && file.bytes().all(|b| b.is_ascii_hexdigit());
            let Some(file) = name.strip_prefix(UNFINISHED).filter(random) else { continue };
            if db.attachment_file_known(file).await? {
                // On record, but the server stopped before it got its name.
                fs::rename(entry.path(), self.dir.join(file)).await?;
            } else {
                fs::remove_file(entry.path()).await?;
                dropped += 1;
            }
        }
        if dropped > 0 {
            tracing::info!("deleted {dropped} unfinished uploads");
        }
        Ok(())
    }

    /// Deletes the files whose rows are gone. One that can't be deleted now is tried again next
    /// time.
    async fn empty_trash(&self, db: &Db) -> anyhow::Result<()> {
        for file in db.attachment_trash().await? {
            match fs::remove_file(self.dir.join(&file)).await {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    tracing::warn!("couldn't delete attachment {file}: {e}");
                    continue;
                }
            }
            db.attachment_trashed(&file).await?;
        }
        Ok(())
    }
}

/// Deletes what has expired, and the files of everything deleted since last time.
pub async fn sweep(ctx: &Ctx) -> anyhow::Result<()> {
    let dm_days = i64::from(ctx.config().dm_retention_days);
    let expired = ctx.db.expire_attachments(now() - UNCLAIMED_SECS, now() - dm_days * 86_400).await?;
    if expired > 0 {
        tracing::info!("{expired} attachments expired");
    }
    ctx.attachments.empty_trash(&ctx.db).await
}

/// Clears away what a previous run left half done. Before anyone connects.
pub async fn start(ctx: &Ctx) {
    #[cfg(unix)]
    ctx.attachments.tighten(ctx.config_path.parent().unwrap_or(Path::new("")));
    if let Err(e) = ctx.attachments.drop_strays(&ctx.db).await {
        tracing::warn!("looking for unfinished uploads in {}: {e:#}", ctx.attachments.dir.display());
    }
}

/// Sweeps every so often, and whenever something with files was deleted.
pub async fn run(ctx: Arc<Ctx>) {
    loop {
        if let Err(e) = sweep(&ctx).await {
            tracing::warn!("cleaning up attachments: {e:#}");
        }
        let _ = tokio::time::timeout(SWEEP_EVERY, ctx.attachments.swept.notified()).await;
    }
}

// ---------------------------------------------------------------------------------------------
// Uploads

/// One file on its way in. Dropping it deletes what has arrived.
struct Upload {
    target: UploadTarget,
    name: String,
    media_type: String,
    size: u64,
    preview_of: Option<AttachmentId>,
    received: u64,
    out: fs::File,
    partial: Partial,
    _room: Reservation,
}

/// A file on disk that isn't in the database yet, deleted when dropped unless kept.
struct Partial {
    path: PathBuf,
    /// Its name once it's in the database.
    file: String,
    keep: bool,
}

impl Drop for Partial {
    fn drop(&mut self) {
        // An unlink is quick, and there's no waiting in a drop. One that fails (Windows, with
        // the file still open) is found by `drop_strays`.
        if !self.keep
            && let Err(e) = std::fs::remove_file(&self.path)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::debug!("couldn't delete unfinished upload {}: {e}", self.path.display());
        }
    }
}

/// What a client says about a file it's about to send.
pub struct Offer {
    pub id: AttachmentId,
    pub target: UploadTarget,
    pub name: String,
    pub media_type: String,
    pub size: u64,
    pub preview_of: Option<AttachmentId>,
}

/// One connection's uploads. Unfinished ones go with it.
#[derive(Default)]
pub struct Uploads {
    open: HashMap<AttachmentId, Upload>,
}

impl Uploads {
    /// Handles [`fireside_proto::ClientMsg::StartUpload`] from `me`.
    pub async fn start(&mut self, ctx: &Ctx, me: &UserInfo, offer: Offer) -> anyhow::Result<ServerMsg> {
        let id = offer.id;
        self.open.remove(&id);
        Ok(match self.begin(ctx, me, offer).await? {
            Ok(received) => ServerMsg::UploadProgress { id, received },
            Err(reason) => ServerMsg::UploadRefused { id, reason },
        })
    }

    /// How much of the file is here already: none, or all of it.
    async fn begin(&mut self, ctx: &Ctx, me: &UserInfo, offer: Offer) -> anyhow::Result<Result<u64, String>> {
        let Offer { id, target, name, media_type, size, preview_of } = offer;
        let config = ctx.config().attachments.clone();
        if !config.enabled {
            return Ok(Err("this server doesn't take files".into()));
        }
        if let Err(why) = may_upload(ctx, me, &target).await? {
            return Ok(Err(why));
        }
        let (most, name, media_type) = match &target {
            UploadTarget::Channel(_) => {
                (config.max_bytes(), attachment::clean_name(&name), attachment::clean_media_type(&media_type))
            }
            // Encrypted: whatever a client says about it isn't the server's to know.
            UploadTarget::Dm(_) => (attachment::max_sealed_bytes(config.max_bytes()), String::new(), String::new()),
        };
        if size > most {
            return Ok(Err(format!("files here can be at most {}", attachment::size_label(config.max_bytes()))));
        }
        if let Some(of) = preview_of {
            if size == 0 || size > MAX_PREVIEW_BYTES {
                let most = attachment::size_label(MAX_PREVIEW_BYTES);
                return Ok(Err(format!("a picture's preview can be at most {most}")));
            }
            let of = ctx.db.attachment(of).await?;
            let theirs = of.is_some_and(|f| !f.claimed && f.uploader == me.uid && f.target == target);
            if !theirs || matches!(target, UploadTarget::Dm(_)) {
                return Ok(Err(NO_FILE.into()));
            }
        }
        // Sent before, on a connection that broke before its message went out.
        let stored = match ctx.db.attachment(id).await? {
            Some(file) => Some((file, None)),
            None => ctx.db.preview(id).await?.map(|(preview, of)| (preview, Some(of))),
        };
        if let Some((stored, of)) = stored {
            let same = stored.uploader == me.uid && stored.target == target && stored.size == size && !stored.claimed;
            let same = same && of == preview_of;
            return Ok(if same { Ok(size) } else { Err("that file has already been sent".into()) });
        }
        if self.open.len() >= MAX_OPEN {
            return Ok(Err("too many files at once; wait for one to finish".into()));
        }
        let room = match ctx.attachments.reserve(&ctx.db, &config, &me.uid, size).await? {
            Ok(room) => room,
            Err(why) => return Ok(Err(why)),
        };
        let mut random = [0u8; 16];
        getrandom::fill(&mut random)?;
        let file = hex::encode(random);
        let path = ctx.attachments.dir.join(format!("{UNFINISHED}{file}"));
        let created = async {
            crate::private::create_dir_all(&ctx.attachments.dir)?;
            fs::File::options().write(true).create_new(true).open(&path).await
        };
        let out = match created.await {
            Ok(out) => out,
            Err(e) => {
                tracing::error!("couldn't create {}: {e}", path.display());
                return Ok(Err("the server couldn't save the file".into()));
            }
        };
        let partial = Partial { path, file, keep: false };
        let upload = Upload { target, name, media_type, size, preview_of, received: 0, out, partial, _room: room };
        self.open.insert(id, upload);
        if size == 0 { self.finish(ctx, me, id).await } else { Ok(Ok(0)) }
    }

    /// Handles [`fireside_proto::ClientMsg::UploadChunk`]. `None` for an upload that isn't under
    /// way: chunks already on their way when it was refused or cancelled.
    pub async fn chunk(
        &mut self,
        ctx: &Ctx,
        me: &UserInfo,
        id: AttachmentId,
        data: &[u8],
    ) -> anyhow::Result<Option<ServerMsg>> {
        let Some(upload) = self.open.get_mut(&id) else { return Ok(None) };
        let left = upload.size - upload.received;
        let refuse = |reason: &str| Ok(Some(ServerMsg::UploadRefused { id, reason: reason.into() }));
        // Timed out since it started. Files in direct messages go on.
        if let (UploadTarget::Channel(_), Some(why)) = (&upload.target, ctx.timeouts.refusal(&me.uid)) {
            self.open.remove(&id);
            return refuse(&why);
        }
        // Every chunk is whole but the last, so a file takes no more frames than it has to.
        if data.len() as u64 != left.min(CHUNK as u64) {
            self.open.remove(&id);
            return refuse("the file didn't arrive in one piece");
        }
        if let Err(e) = upload.out.write_all(data).await {
            tracing::error!("writing {}: {e}", upload.partial.path.display());
            self.open.remove(&id);
            return refuse("the server couldn't save the file");
        }
        upload.received += data.len() as u64;
        let received = upload.received;
        if received < upload.size {
            return Ok(Some(ServerMsg::UploadProgress { id, received }));
        }
        Ok(Some(match self.finish(ctx, me, id).await? {
            Ok(received) => ServerMsg::UploadProgress { id, received },
            Err(reason) => ServerMsg::UploadRefused { id, reason },
        }))
    }

    /// Everything has arrived: puts the file on record.
    async fn finish(&mut self, ctx: &Ctx, me: &UserInfo, id: AttachmentId) -> anyhow::Result<Result<u64, String>> {
        let Some(mut upload) = self.open.remove(&id) else { return Ok(Err("no such upload".into())) };
        // What they may do can have changed since it started.
        if let Err(why) = may_upload(ctx, me, &upload.target).await? {
            return Ok(Err(why));
        }
        let saved = async {
            upload.out.flush().await?;
            upload.out.sync_all().await
        };
        if let Err(e) = saved.await {
            tracing::error!("writing {}: {e}", upload.partial.path.display());
            return Ok(Err("the server couldn't save the file".into()));
        }
        drop(upload.out);
        let stored = Stored {
            file: upload.partial.file.clone(),
            uploader: me.uid.clone(),
            target: upload.target.clone(),
            size: upload.size,
            claimed: false,
            held: false,
        };
        let _gate = ctx.attachments.gate.lock().await;
        // `false`: another connection got there first with the same id, or a preview's file went or was
        // sent meanwhile.
        let added = match upload.preview_of {
            None => ctx.db.add_attachment(id, &stored, &upload.name, &upload.media_type).await?,
            Some(of) => ctx.db.add_preview(id, of, &stored).await?,
        };
        if !added {
            let why = if upload.preview_of.is_some() { NO_FILE } else { "that file has already been sent" };
            return Ok(Err(why.into()));
        }
        // Straight away, so nothing can come between: if the server stops here, `drop_strays`
        // does it.
        if let Err(e) = std::fs::rename(&upload.partial.path, ctx.attachments.dir.join(&stored.file)) {
            tracing::error!("naming {}: {e}", upload.partial.path.display());
            ctx.db.drop_unclaimed(id, &me.uid).await?;
            return Ok(Err("the server couldn't save the file".into()));
        }
        upload.partial.keep = true;
        // Gives its room back, now that it's counted as stored.
        drop(upload._room);
        Ok(Ok(stored.size))
    }

    /// Handles [`fireside_proto::ClientMsg::CancelUpload`].
    pub async fn cancel(&mut self, ctx: &Ctx, uid: &str, id: AttachmentId) -> anyhow::Result<()> {
        if self.open.remove(&id).is_none() && ctx.db.drop_unclaimed(id, uid).await? {
            ctx.attachments.sweep_soon();
        }
        Ok(())
    }
}

/// Whether `me` may send a file there now, or why not.
async fn may_upload(ctx: &Ctx, me: &UserInfo, target: &UploadTarget) -> anyhow::Result<Result<(), String>> {
    match target {
        UploadTarget::Channel(channel) => {
            let perms = ctx.channel_permissions(me, *channel).filter(|p| p.has(Permissions::VIEW_CHANNELS));
            Ok(match perms {
                None => Err("no such channel".into()),
                Some(p) if p.has(Permissions::SEND_MESSAGES | Permissions::ATTACH_FILES) => {
                    ctx.timeouts.refusal(&me.uid).map_or(Ok(()), Err)
                }
                Some(_) => Err("you don't have permission to attach files in this channel".into()),
            })
        }
        UploadTarget::Dm(to) => {
            if !ctx.config().direct_messages {
                return Ok(Err("direct messages are turned off on this server".into()));
            }
            let someone = *to != me.uid && Uid::parse(to).is_some() && member_since(&ctx.db.pool, to).await?.is_some();
            Ok(if someone { Ok(()) } else { Err("they've never been on this server".into()) })
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Downloads

/// The answer to [`fireside_proto::ClientMsg::FetchAttachment`]: the chunk from `offset`, if
/// `viewer` may have it.
pub async fn fetch(ctx: &Ctx, viewer: Option<&UserInfo>, id: AttachmentId, offset: u64) -> anyhow::Result<ServerMsg> {
    let missing = ServerMsg::AttachmentUnavailable { id };
    let Some(viewer) = viewer else { return Ok(missing) };
    let stored = match ctx.db.attachment(id).await? {
        Some(file) => file,
        // A preview says what its file does about who may have it.
        None => match ctx.db.preview(id).await? {
            Some((preview, _)) => preview,
            None => return Ok(missing),
        },
    };
    let theirs = stored.uploader == viewer.uid;
    let allowed = match &stored.target {
        _ if !stored.claimed => theirs,
        UploadTarget::Channel(channel) if stored.held => theirs || ctx.moderates(viewer, *channel),
        UploadTarget::Channel(channel) => ctx.can_view(viewer, *channel),
        UploadTarget::Dm(to) => theirs || *to == viewer.uid,
    };
    if !allowed || offset > stored.size || (offset == stored.size && offset > 0) {
        return Ok(missing);
    }
    let path = ctx.attachments.dir.join(&stored.file);
    let read = async {
        let mut file = fs::File::open(&path).await?;
        file.seek(SeekFrom::Start(offset)).await?;
        let mut data = vec![0; (stored.size - offset).min(CHUNK as u64) as usize];
        file.read_exact(&mut data).await?;
        std::io::Result::Ok(data)
    };
    Ok(match read.await {
        Ok(data) => ServerMsg::AttachmentChunk { id, offset, total: stored.size, data },
        Err(e) => {
            tracing::error!("reading attachment {}: {e}", path.display());
            missing
        }
    })
}

// ---------------------------------------------------------------------------------------------
// Database

/// What the database knows about a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stored {
    /// Its name in the attachments folder.
    file: String,
    uploader: String,
    target: UploadTarget,
    size: u64,
    /// A message has it.
    claimed: bool,
    /// That message is waiting for a moderator (see [`crate::automod`]).
    held: bool,
}

/// Why a preview isn't taken.
const NO_FILE: &str = "there's no file of yours waiting for that preview";

/// Why a message's files can't go with it.
pub const FILES_MISSING: &str = "a file you attached isn't on the server any more; attach it again";

/// The message that gets a file.
pub(crate) enum Holder {
    Message(MessageId),
    /// One that's waiting for a moderator.
    Held(MessageId),
}

/// Claims `ids`, in that order, for a message in `channel`. False if any isn't an
/// unclaimed file of `uid`'s for that channel; then nothing in the transaction should be kept.
pub(crate) async fn claim(
    tx: &mut sqlx::SqliteConnection,
    ids: &[AttachmentId],
    uid: &str,
    channel: ChannelId,
    holder: Holder,
) -> anyhow::Result<bool> {
    let (message, held) = match holder {
        Holder::Message(id) => (Some(id), None),
        Holder::Held(id) => (None, Some(id)),
    };
    for (position, id) in ids.iter().enumerate() {
        let done = sqlx::query(
            "UPDATE attachments SET claimed = 1, message_id = ?, held_id = ?, position = ?, created_at = ?
             WHERE id = ? AND uploader = ? AND channel_id = ? AND claimed = 0",
        )
        .bind(message)
        .bind(held)
        .bind(position as i64)
        .bind(now())
        .bind(&id.0[..])
        .bind(uid)
        .bind(channel)
        .execute(&mut *tx)
        .await?;
        if done.rows_affected() != 1 {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Claims `ids` for a direct message from `uid` to `to`. Ones already claimed for it are fine:
/// the confirmation of an earlier try may have been lost. False if any isn't there.
pub(crate) async fn claim_for_dm(
    tx: &mut sqlx::SqliteConnection,
    ids: &[AttachmentId],
    uid: &str,
    to: &str,
) -> anyhow::Result<bool> {
    for id in ids {
        let done = sqlx::query(
            "UPDATE attachments SET claimed = 1, created_at = ? WHERE id = ? AND uploader = ? AND dm_to = ?",
        )
        .bind(now())
        .bind(&id.0[..])
        .bind(uid)
        .bind(to)
        .execute(&mut *tx)
        .await?;
        if done.rows_affected() != 1 {
            return Ok(false);
        }
    }
    Ok(true)
}

impl Db {
    async fn attachment(&self, id: AttachmentId) -> anyhow::Result<Option<Stored>> {
        type Row = (String, String, Option<i64>, Option<String>, i64, bool, bool);
        let row: Option<Row> = sqlx::query_as(
            "SELECT file, uploader, channel_id, dm_to, size, claimed, held_id IS NOT NULL FROM attachments
             WHERE id = ?",
        )
        .bind(&id.0[..])
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.and_then(|(file, uploader, channel, dm_to, size, claimed, held)| {
            let target = channel.map(UploadTarget::Channel).or(dm_to.map(UploadTarget::Dm))?;
            Some(Stored { file, uploader, target, size: size as u64, claimed, held })
        }))
    }

    /// A preview, as its file but for where it is and how large, and that file's id.
    async fn preview(&self, id: AttachmentId) -> anyhow::Result<Option<(Stored, AttachmentId)>> {
        let row: Option<(Vec<u8>, String, i64)> =
            sqlx::query_as("SELECT attachment_id, file, size FROM attachment_previews WHERE id = ?")
                .bind(&id.0[..])
                .fetch_optional(&self.pool)
                .await?;
        let Some((of, file, size)) = row else { return Ok(None) };
        let of = AttachmentId(of.try_into().map_err(|_| anyhow::anyhow!("a preview's file has a broken id"))?);
        let stored = self.attachment(of).await?;
        Ok(stored.map(|stored| (Stored { file, size: size as u64, ..stored }, of)))
    }

    /// Records the preview of a file that's waiting for its message. False if there's no such file,
    /// it has a preview, or something else has its id.
    async fn add_preview(&self, id: AttachmentId, of: AttachmentId, preview: &Stored) -> anyhow::Result<bool> {
        let done = sqlx::query(
            "INSERT INTO attachment_previews (id, attachment_id, file, size)
             SELECT ?1, id, ?3, ?4 FROM attachments
             WHERE id = ?2 AND uploader = ?5 AND claimed = 0 AND NOT EXISTS (SELECT 1 FROM attachments WHERE id = ?1)
             ON CONFLICT DO NOTHING",
        )
        .bind(&id.0[..])
        .bind(&of.0[..])
        .bind(&preview.file)
        .bind(preview.size as i64)
        .bind(&preview.uploader)
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() > 0)
    }

    /// Records an uploaded file. False if there's one with its id.
    async fn add_attachment(
        &self,
        id: AttachmentId,
        stored: &Stored,
        name: &str,
        media_type: &str,
    ) -> anyhow::Result<bool> {
        let (channel, dm_to) = match &stored.target {
            UploadTarget::Channel(channel) => (Some(*channel), None),
            UploadTarget::Dm(to) => (None, Some(to.as_str())),
        };
        let done = sqlx::query(
            "INSERT INTO attachments (id, file, uploader, channel_id, dm_to, name, media_type, size, created_at)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9
             WHERE NOT EXISTS (SELECT 1 FROM attachment_previews WHERE id = ?1) ON CONFLICT (id) DO NOTHING",
        )
        .bind(&id.0[..])
        .bind(&stored.file)
        .bind(&stored.uploader)
        .bind(channel)
        .bind(dm_to)
        .bind(name)
        .bind(media_type)
        .bind(stored.size as i64)
        .bind(now())
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() > 0)
    }

    /// What everyone's files take up, and `uid`'s.
    async fn attachment_bytes(&self, uid: &str) -> anyhow::Result<(u64, u64)> {
        let (total, theirs): (i64, i64) = sqlx::query_as(
            "SELECT COALESCE(SUM(MAX(size, ?1)), 0),
                    COALESCE(SUM(CASE WHEN uploader = ?2 THEN MAX(size, ?1) ELSE 0 END), 0)
             FROM (SELECT uploader, size FROM attachments UNION ALL
                   SELECT a.uploader, p.size FROM attachment_previews p JOIN attachments a ON a.id = p.attachment_id)",
        )
        .bind(MIN_COST as i64)
        .bind(uid)
        .fetch_one(&self.pool)
        .await?;
        Ok((total as u64, theirs as u64))
    }

    /// Deletes a file of `uid`'s that no message has claimed, or the preview of one.
    async fn drop_unclaimed(&self, id: AttachmentId, uid: &str) -> anyhow::Result<bool> {
        for sql in [
            "DELETE FROM attachments WHERE id = ? AND uploader = ? AND claimed = 0",
            "DELETE FROM attachment_previews WHERE id = ?
             AND attachment_id IN (SELECT id FROM attachments WHERE uploader = ? AND claimed = 0)",
        ] {
            if sqlx::query(sql).bind(&id.0[..]).bind(uid).execute(&self.pool).await?.rows_affected() > 0 {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether every one of `ids` is an unclaimed file of `uid`'s for `channel`.
    pub async fn attachments_ready(&self, ids: &[AttachmentId], uid: &str, channel: ChannelId) -> anyhow::Result<bool> {
        for (i, id) in ids.iter().enumerate() {
            let ready = self
                .attachment(*id)
                .await?
                .is_some_and(|s| !s.claimed && s.uploader == uid && s.target == UploadTarget::Channel(channel));
            if !ready || ids[..i].contains(id) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Deletes files unclaimed since `unclaimed`, direct messages' sent before `dms`, and what
    /// banned people uploaded for direct messages or never sent.
    async fn expire_attachments(&self, unclaimed: i64, dms: i64) -> anyhow::Result<u64> {
        let done = sqlx::query(
            "DELETE FROM attachments
             WHERE (claimed = 0 AND created_at < ?)
                OR (dm_to IS NOT NULL AND created_at < ?)
                OR (message_id IS NULL AND uploader IN (SELECT uid FROM users WHERE ban_reason IS NOT NULL))",
        )
        .bind(unclaimed)
        .bind(dms)
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected())
    }

    async fn attachment_file_known(&self, file: &str) -> anyhow::Result<bool> {
        let known = "SELECT EXISTS (SELECT 1 FROM attachments WHERE file = ?1)
                         OR EXISTS (SELECT 1 FROM attachment_previews WHERE file = ?1)";
        Ok(sqlx::query_scalar(known).bind(file).fetch_one(&self.pool).await?)
    }

    async fn attachment_trash(&self) -> anyhow::Result<Vec<String>> {
        let rows: Vec<(String,)> = sqlx::query_as("SELECT file FROM attachment_trash").fetch_all(&self.pool).await?;
        Ok(rows.into_iter().map(|(file,)| file).collect())
    }

    async fn attachment_trashed(&self, file: &str) -> anyhow::Result<()> {
        sqlx::query("DELETE FROM attachment_trash WHERE file = ?").bind(file).execute(&self.pool).await?;
        Ok(())
    }

    /// Fills in the files of `messages`, and counts those of the messages they reply to among
    /// the preview's images.
    pub async fn add_attachments<'a>(
        &self,
        messages: impl IntoIterator<Item = &'a mut TextMessage>,
    ) -> anyhow::Result<()> {
        let mut messages: Vec<&mut TextMessage> = messages.into_iter().collect();
        if messages.is_empty() {
            return Ok(());
        }
        let mut query = sqlx::QueryBuilder::new(
            "SELECT message_id, a.id, name, media_type, a.size, p.id, p.size
             FROM attachments a LEFT JOIN attachment_previews p ON p.attachment_id = a.id WHERE message_id IN (",
        );
        let mut list = query.separated(", ");
        for m in &messages {
            list.push_bind(m.id);
            if let Some(reply) = &m.reply {
                list.push_bind(reply.to);
            }
        }
        list.push_unseparated(") ORDER BY message_id, position");
        let rows: Vec<FileRow> = query.build_query_as().fetch_all(&self.pool).await?;
        let mut files: HashMap<MessageId, Vec<Attachment>> = HashMap::new();
        for (message, file) in rows.into_iter().filter_map(file_from_row) {
            files.entry(message).or_default().push(file);
        }
        for m in &mut messages {
            m.attachments = files.get(&m.id).cloned().unwrap_or_default();
            if let Some(reply) = &mut m.reply
                && let Some(original) = &mut reply.original
            {
                let count = files.get(&reply.to).map_or(0, Vec::len);
                original.images = original.images.saturating_add(count as u8);
            }
        }
        Ok(())
    }
}

/// The message it's on, then id, name, type and size of a file, then id and size of its preview.
pub(crate) type FileRow = (MessageId, Vec<u8>, String, String, i64, Option<Vec<u8>>, Option<i64>);

pub(crate) fn file_from_row(row: FileRow) -> Option<(MessageId, Attachment)> {
    let (message, id, name, media_type, size, preview, preview_size) = row;
    let parse = |id: Vec<u8>| id.try_into().ok().map(AttachmentId);
    let preview = preview.and_then(parse).zip(preview_size).map(|(id, size)| Preview { id, size: size as u64 });
    Some((message, Attachment { id: parse(id)?, name, media_type, size: size as u64, preview }))
}

/// For a client from before [`attachment::SINCE`], which would show nothing: the names of a
/// message's files at the end of its text.
pub fn name_attachments(msg: &mut ServerMsg) {
    for m in crate::conn::messages_mut(msg) {
        m.body = attachment::with_stand_in(&m.body, names(&m.attachments));
    }
}

/// Files' names, for [`attachment::with_stand_in`].
pub fn names(files: &[Attachment]) -> impl Iterator<Item = &str> {
    files.iter().map(|a| a.name.as_str())
}

#[cfg(test)]
mod tests {
    use fireside_identity::Identity;
    use fireside_proto::{AdminAction, ChannelKind, ClientMsg, DmRejectReason, SealedDm};

    use super::*;
    use crate::conn::tests::{Device, Server, bytes, errors, general, server};

    fn id(n: u8) -> AttachmentId {
        AttachmentId([n; 16])
    }

    fn start(id: AttachmentId, target: UploadTarget, name: &str, size: u64) -> ClientMsg {
        ClientMsg::StartUpload { id, target, name: name.into(), media_type: "image/png".into(), size, preview_of: None }
    }

    /// Uploads a whole file, and returns the last thing the server said about it.
    async fn upload(d: &mut Device, id: AttachmentId, target: UploadTarget, name: &str, data: &[u8]) -> ServerMsg {
        d.received();
        d.send(start(id, target, name, data.len() as u64)).await;
        for chunk in data.chunks(CHUNK) {
            d.send(ClientMsg::UploadChunk { id, data: chunk.to_vec() }).await;
        }
        d.received().pop().expect("an answer")
    }

    /// Uploads a whole preview of `of`, and returns the last thing the server said about it.
    async fn upload_preview(
        d: &mut Device,
        id: AttachmentId,
        of: AttachmentId,
        target: UploadTarget,
        data: &[u8],
    ) -> ServerMsg {
        d.received();
        let (name, media_type, size) = (String::new(), String::new(), data.len() as u64);
        d.send(ClientMsg::StartUpload { id, target, name, media_type, size, preview_of: Some(of) }).await;
        for chunk in data.chunks(CHUNK) {
            d.send(ClientMsg::UploadChunk { id, data: chunk.to_vec() }).await;
        }
        d.received().into_iter().rfind(|m| !matches!(m, ServerMsg::Text(_))).expect("an answer")
    }

    fn text(channel: ChannelId, body: &str, attachments: &[AttachmentId]) -> ClientMsg {
        ClientMsg::SendText {
            channel,
            body: body.into(),
            pings: vec![],
            role_pings: vec![],
            reply_to: None,
            attachments: attachments.to_vec(),
        }
    }

    /// Takes just these permissions from `@everyone` in `channel`.
    fn deny_everyone(channel: ChannelId, deny: Permissions) -> ClientMsg {
        ClientMsg::Admin(AdminAction::SetChannelOverwrite {
            channel,
            role: fireside_proto::EVERYONE_ROLE,
            change: Permissions::VIEW_CHANNELS | Permissions::ATTACH_FILES,
            allow: Permissions::NONE,
            deny,
        })
    }

    fn posted(d: &mut Device) -> Option<TextMessage> {
        d.received().into_iter().find_map(|m| match m {
            ServerMsg::Text(m) => Some(m),
            _ => None,
        })
    }

    /// Fetches a whole file, or `None` if the server won't give it.
    async fn download(d: &mut Device, id: AttachmentId) -> Option<Vec<u8>> {
        d.received();
        let mut out = Vec::new();
        loop {
            d.send(ClientMsg::FetchAttachment { id, offset: out.len() as u64 }).await;
            match d.received().pop()? {
                ServerMsg::AttachmentChunk { id: got, offset, total, data } => {
                    assert_eq!((got, offset), (id, out.len() as u64));
                    out.extend(data);
                    if out.len() as u64 == total {
                        return Some(out);
                    }
                }
                ServerMsg::AttachmentUnavailable { id: got } => {
                    assert_eq!(got, id);
                    return None;
                }
                other => panic!("{other:?}"),
            }
        }
    }

    /// Names of the files on disk.
    fn on_disk(s: &Server) -> Vec<String> {
        let Ok(dir) = std::fs::read_dir(&s.ctx.attachments.dir) else { return Vec::new() };
        dir.map(|e| e.unwrap().file_name().into_string().unwrap()).collect()
    }

    fn done(id: AttachmentId, len: usize) -> ServerMsg {
        ServerMsg::UploadProgress { id, received: len as u64 }
    }

    fn refusal(answer: ServerMsg) -> String {
        match answer {
            ServerMsg::UploadRefused { reason, .. } => reason,
            other => panic!("not refused: {other:?}"),
        }
    }

    #[tokio::test]
    async fn files_go_up_with_a_message_and_come_back_down() {
        let s = server().await;
        let channel = general(&s.ctx);
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        let mut bo = Device::connect(&s.ctx, "bo", false).await;
        let (big, empty) = (bytes(CHUNK * 2 + 10), Vec::new());
        assert_eq!(
            upload(&mut ash, id(1), UploadTarget::Channel(channel), r"C:\shots\..\one.png", &big).await,
            done(id(1), big.len())
        );
        assert_eq!(upload(&mut ash, id(2), UploadTarget::Channel(channel), "two", &empty).await, done(id(2), 0));
        // Nobody else gets a file that hasn't been sent.
        assert_eq!(download(&mut bo, id(1)).await, None);
        assert_eq!(download(&mut ash, id(1)).await.as_ref(), Some(&big));

        ash.send(text(channel, "", &[id(2), id(1)])).await;
        let m = posted(&mut bo).expect("posted with no text");
        let files: Vec<_> = m.attachments.iter().map(|a| (a.id, a.name.as_str(), a.size)).collect();
        assert_eq!(files, [(id(2), "two", 0), (id(1), "one.png", big.len() as u64)], "in the order sent");
        assert_eq!(download(&mut bo, id(1)).await, Some(big));
        assert_eq!(download(&mut bo, id(2)).await, Some(empty));
        assert!(!on_disk(&s).iter().any(|f| f.contains("one")), "stored under a name of the server's own");

        // The same files are in history, on its pins and on the message when it changes.
        assert_eq!(s.ctx.db.history(channel).await.unwrap().pop().unwrap().attachments, m.attachments);
        assert_eq!(s.ctx.db.message(channel, m.id).await.unwrap().unwrap().attachments, m.attachments);
        s.ctx.db.set_pinned(channel, m.id, Some(("ash", "ash"))).await.unwrap().unwrap();
        assert_eq!(s.ctx.db.pins(channel).await.unwrap()[0].attachments, m.attachments);
        // A reply says there's something to click.
        let reply = ClientMsg::SendText {
            channel,
            body: "nice".into(),
            pings: vec![],
            role_pings: vec![],
            reply_to: Some(m.id),
            attachments: vec![],
        };
        bo.send(reply).await;
        let live = posted(&mut bo).unwrap();
        let original = live.reply.as_ref().unwrap().original.as_ref().unwrap();
        assert_eq!((original.snippet.as_str(), original.images), ("", 2));
        assert_eq!(s.ctx.db.history(channel).await.unwrap().pop().unwrap().reply, live.reply);
    }

    #[tokio::test]
    async fn only_who_can_see_the_channel_gets_its_files() {
        let s = server().await;
        let channel = general(&s.ctx);
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let mut bo = Device::connect(&s.ctx, "bo", false).await;
        upload(&mut admin, id(1), UploadTarget::Channel(channel), "a.png", b"secret").await;
        admin.send(text(channel, "", &[id(1)])).await;
        assert_eq!(download(&mut bo, id(1)).await, Some(b"secret".to_vec()));

        // Hidden from everyone but administrators, from the next chunk on.
        let hide = |deny| deny_everyone(channel, deny);
        admin.send(hide(Permissions::VIEW_CHANNELS)).await;
        assert_eq!(download(&mut bo, id(1)).await, None);
        assert_eq!(download(&mut bo, id(9)).await, None, "the same answer as for one that doesn't exist");
        assert_eq!(download(&mut admin, id(1)).await, Some(b"secret".to_vec()));
        assert_eq!(
            refusal(upload(&mut bo, id(2), UploadTarget::Channel(channel), "b.png", b"x").await),
            "no such channel"
        );

        // May look and write, but not attach.
        admin.send(hide(Permissions::ATTACH_FILES)).await;
        assert_eq!(download(&mut bo, id(1)).await, Some(b"secret".to_vec()));
        assert!(
            refusal(upload(&mut bo, id(2), UploadTarget::Channel(channel), "b.png", b"x").await).contains("permission")
        );
        bo.send(text(channel, "words are fine", &[])).await;
        assert!(posted(&mut bo).is_some());
    }

    #[tokio::test]
    async fn a_preview_is_for_whoever_may_have_its_file() {
        let s = server().await;
        let channel = general(&s.ctx);
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let mut bo = Device::connect(&s.ctx, "bo", false).await;
        let here = || UploadTarget::Channel(channel);
        let small = bytes(CHUNK + 7);
        upload(&mut admin, id(1), here(), "a.png", &bytes(CHUNK * 3)).await;
        assert_eq!(upload_preview(&mut admin, id(11), id(1), here(), &small).await, done(id(11), small.len()));
        assert_eq!(download(&mut bo, id(11)).await, None, "not sent yet");
        assert_eq!(download(&mut admin, id(11)).await.as_ref(), Some(&small));

        upload(&mut admin, id(2), here(), "b.png", b"none of this one").await;
        admin.send(text(channel, "look", &[id(1), id(2)])).await;
        let m = posted(&mut bo).unwrap();
        let previews: Vec<_> = m.attachments.iter().map(|a| a.preview).collect();
        assert_eq!(previews, [Some(Preview { id: id(11), size: small.len() as u64 }), None]);
        assert_eq!(download(&mut bo, id(11)).await.as_ref(), Some(&small));
        assert_eq!(s.ctx.db.history(channel).await.unwrap().pop().unwrap().attachments, m.attachments);

        admin.send(deny_everyone(channel, Permissions::VIEW_CHANNELS)).await;
        for file in [id(1), id(11)] {
            assert_eq!(download(&mut bo, file).await, None);
        }
        assert_eq!(download(&mut admin, id(11)).await, Some(small));

        // It goes with the message, and there's nothing of it left on disk.
        admin.send(ClientMsg::DeleteMessage { channel, message: m.id }).await;
        assert_eq!(download(&mut admin, id(11)).await, None, "gone at once");
        sweep(&s.ctx).await.unwrap();
        assert!(on_disk(&s).is_empty());
        assert!(s.ctx.db.attachment_trash().await.unwrap().is_empty());
        assert_eq!(s.ctx.db.attachment_bytes("admin").await.unwrap(), (0, 0));
    }

    #[tokio::test]
    async fn previews_are_only_for_files_that_wait_for_their_message() {
        let s = server().await;
        let channel = general(&s.ctx);
        let bo_uid = person();
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        let mut bo = Device::connect(&s.ctx, &bo_uid, false).await;
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let here = || UploadTarget::Channel(channel);
        let spare = AdminAction::CreateChannel { name: "spare".into(), kind: ChannelKind::Text, category: None };
        admin.send(ClientMsg::Admin(spare)).await;
        let elsewhere = s.ctx.channels().iter().map(|c| c.id).max().unwrap();
        assert_ne!(elsewhere, channel);
        for n in [1, 2] {
            upload(&mut ash, id(n), here(), "a.png", &bytes(900)).await;
        }
        upload(&mut ash, id(3), UploadTarget::Dm(bo_uid.clone()), "", &bytes(900)).await;

        // Nothing there, somebody else's, for another channel, and of a file only the message may tell of.
        assert_eq!(refusal(upload_preview(&mut ash, id(11), id(9), here(), b"x").await), NO_FILE);
        assert_eq!(refusal(upload_preview(&mut bo, id(11), id(1), here(), b"x").await), NO_FILE);
        let other = UploadTarget::Channel(elsewhere);
        assert_eq!(refusal(upload_preview(&mut ash, id(11), id(1), other, b"x").await), NO_FILE);
        let private = UploadTarget::Dm(bo_uid.clone());
        assert_eq!(refusal(upload_preview(&mut ash, id(11), id(3), private, b"x").await), NO_FILE);
        // Too big, or nothing at all.
        let most = vec![1; MAX_PREVIEW_BYTES as usize + 1];
        for size in [0, most.len()] {
            assert!(refusal(upload_preview(&mut ash, id(11), id(1), here(), &most[..size]).await).contains("at most"));
        }
        // The id of a file, or of another preview.
        assert!(refusal(upload_preview(&mut ash, id(2), id(1), here(), b"x").await).contains("already"));
        assert_eq!(upload_preview(&mut ash, id(11), id(1), here(), b"small").await, done(id(11), 5));
        assert!(refusal(upload_preview(&mut ash, id(11), id(2), here(), b"small").await).contains("already"));
        assert!(refusal(upload(&mut ash, id(11), here(), "a.png", b"small").await).contains("already"));
        assert!(refusal(upload(&mut bo, id(11), here(), "a.png", b"small").await).contains("already"));
        // Asked again after reconnecting, it's there.
        assert_eq!(upload_preview(&mut ash, id(11), id(1), here(), b"small").await, done(id(11), 5));
        // One each.
        assert_eq!(refusal(upload_preview(&mut ash, id(12), id(1), here(), b"other").await), NO_FILE);
        // It isn't a file a message can have, and nobody else can take it back.
        ash.send(text(channel, "", &[id(11)])).await;
        assert_eq!(errors(&ash.received()), [FILES_MISSING]);
        bo.send(ClientMsg::CancelUpload { id: id(11) }).await;
        assert_eq!(download(&mut ash, id(11)).await, Some(b"small".to_vec()));

        ash.send(text(channel, "", &[id(1), id(2)])).await;
        assert_eq!(posted(&mut bo).unwrap().attachments[0].preview, Some(Preview { id: id(11), size: 5 }));
        // What's been sent stays as it was: no taking back, changing or adding.
        ash.send(ClientMsg::CancelUpload { id: id(11) }).await;
        assert_eq!(download(&mut bo, id(11)).await, Some(b"small".to_vec()));
        for (preview, of) in [(11, 1), (12, 1), (12, 2)] {
            assert_eq!(refusal(upload_preview(&mut ash, id(preview), id(of), here(), b"later").await), NO_FILE);
        }
        assert_eq!(on_disk(&s).len(), 4, "nothing of what was refused");
    }

    #[tokio::test]
    async fn a_preview_that_comes_too_late_leaves_nothing() {
        let s = server().await;
        let channel = general(&s.ctx);
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        let half = |id, of| ClientMsg::StartUpload {
            id,
            target: UploadTarget::Channel(channel),
            name: String::new(),
            media_type: String::new(),
            size: 3,
            preview_of: Some(of),
        };
        // The file is sent, or taken back, while its preview is on its way.
        for (n, sent) in [(1, true), (2, false)] {
            upload(&mut ash, id(n), UploadTarget::Channel(channel), "a.png", b"file").await;
            ash.send(half(id(n + 10), id(n))).await;
            ash.send(if sent { text(channel, "", &[id(n)]) } else { ClientMsg::CancelUpload { id: id(n) } }).await;
            ash.received();
            ash.send(ClientMsg::UploadChunk { id: id(n + 10), data: vec![1; 3] }).await;
            assert_eq!(refusal(ash.received().pop().unwrap()), NO_FILE);
        }
        sweep(&s.ctx).await.unwrap();
        assert_eq!(on_disk(&s).len(), 1);
        assert_eq!(s.ctx.db.history(channel).await.unwrap()[0].attachments[0].preview, None);
    }

    #[tokio::test]
    async fn previews_are_kept_as_long_as_their_files_and_count_as_space() {
        let mut s = server().await;
        let channel = general(&s.ctx);
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        let here = || UploadTarget::Channel(channel);
        for n in 1..=3 {
            upload(&mut ash, id(n), here(), "a.png", &bytes(20_000)).await;
            assert_eq!(upload_preview(&mut ash, id(n + 10), id(n), here(), &bytes(6000)).await, done(id(n + 10), 6000));
        }
        assert_eq!(s.ctx.db.attachment_bytes("ash").await.unwrap(), (78_000, 78_000));
        assert_eq!(s.ctx.db.attachment_bytes("bo").await.unwrap(), (78_000, 0));
        // One's sent, one's taken back by itself, and one is taken back with its file.
        ash.send(text(channel, "", &[id(1)])).await;
        ash.send(ClientMsg::CancelUpload { id: id(12) }).await;
        assert!(download(&mut ash, id(2)).await.is_some());
        ash.send(ClientMsg::CancelUpload { id: id(3) }).await;
        for gone in [12, 3, 13] {
            assert_eq!(download(&mut ash, id(gone)).await, None, "{gone}");
        }
        sweep(&s.ctx).await.unwrap();
        assert_eq!(on_disk(&s).len(), 3);
        // The room is given back, and a restart keeps what's wanted.
        assert_eq!(upload_preview(&mut ash, id(12), id(2), here(), b"again").await, done(id(12), 5));
        s.restart().await;
        super::start(&s.ctx).await;
        sweep(&s.ctx).await.unwrap();
        assert_eq!(on_disk(&s).len(), 4);
        // Never sent, both expire. Sent, both stay.
        age(&s, UNCLAIMED_SECS + 60).await;
        sweep(&s.ctx).await.unwrap();
        assert_eq!(on_disk(&s).len(), 2);
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        assert!(download(&mut ash, id(1)).await.is_some() && download(&mut ash, id(11)).await.is_some());

        // No room for the preview: the file still goes.
        s.ctx.update_config(|c| c.attachments.max_member_mb = 1).unwrap();
        upload(&mut ash, id(4), here(), "a.png", &bytes((1 << 20) - 30_000)).await;
        assert!(refusal(upload_preview(&mut ash, id(14), id(4), here(), &bytes(6000)).await).contains("each member"));
        ash.send(text(channel, "", &[id(4)])).await;
        assert_eq!(posted(&mut ash).unwrap().attachments[0].preview, None);
    }

    #[tokio::test]
    async fn losing_permission_midway_stops_the_upload_and_the_message() {
        let s = server().await;
        let channel = general(&s.ctx);
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let mut bo = Device::connect(&s.ctx, "bo", false).await;
        assert_eq!(upload(&mut bo, id(1), UploadTarget::Channel(channel), "a", b"done").await, done(id(1), 4));
        bo.send(start(id(2), UploadTarget::Channel(channel), "b", 4)).await;
        admin.send(deny_everyone(channel, Permissions::ATTACH_FILES)).await;
        bo.received();
        bo.send(ClientMsg::UploadChunk { id: id(2), data: b"late".to_vec() }).await;
        assert!(refusal(bo.received().pop().unwrap()).contains("permission"));
        bo.send(text(channel, "with a file", &[id(1)])).await;
        assert_eq!(errors(&bo.received()).len(), 1);
        assert!(s.ctx.db.history(channel).await.unwrap().is_empty());
        assert_eq!(on_disk(&s).len(), 1, "only the finished one is left, for the sweep");
    }

    #[tokio::test]
    async fn a_message_cant_take_files_that_arent_its_own() {
        let s = server().await;
        let channel = general(&s.ctx);
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        let mut bo = Device::connect(&s.ctx, "bo", false).await;
        upload(&mut ash, id(1), UploadTarget::Channel(channel), "a.png", b"mine").await;
        for ids in [&[id(1)][..], &[id(9)]] {
            bo.send(text(channel, "look", ids)).await;
            assert_eq!(errors(&bo.received()), [FILES_MISSING]);
        }
        ash.received();
        // Twice in one message, or one of them missing: nothing is posted, and nothing is lost.
        for ids in [&[id(1), id(1)][..], &[id(1), id(9)]] {
            ash.send(text(channel, "look", ids)).await;
            assert_eq!(errors(&ash.received()), [FILES_MISSING]);
        }
        let many: Vec<_> = (0..=MAX_PER_MESSAGE as u8).map(id).collect();
        ash.send(text(channel, "look", &many)).await;
        assert_eq!(errors(&ash.received()).len(), 1);
        assert!(s.ctx.db.history(channel).await.unwrap().is_empty());

        ash.send(text(channel, "look", &[id(1)])).await;
        assert_eq!(posted(&mut ash).unwrap().attachments.len(), 1);
        // Once sent it can't go on another message, or be uploaded or cancelled again.
        ash.send(text(channel, "again", &[id(1)])).await;
        assert_eq!(errors(&ash.received()), [FILES_MISSING]);
        assert!(
            refusal(upload(&mut ash, id(1), UploadTarget::Channel(channel), "a.png", b"mine").await)
                .contains("already")
        );
        ash.send(ClientMsg::CancelUpload { id: id(1) }).await;
        assert_eq!(download(&mut bo, id(1)).await, Some(b"mine".to_vec()));
        // Somebody else's id gets nowhere either.
        assert!(
            refusal(upload(&mut bo, id(1), UploadTarget::Channel(channel), "b.png", b"fake").await).contains("already")
        );
    }

    #[tokio::test]
    async fn malformed_uploads_are_dropped() {
        let s = server().await;
        let channel = general(&s.ctx);
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        let size = (CHUNK + 5) as u64;
        // Too short, too long, and more than was announced.
        for (first, second) in [(CHUNK - 1, None), (CHUNK + 1, None), (0, None), (CHUNK, Some(6)), (CHUNK, Some(4))] {
            ash.send(start(id(1), UploadTarget::Channel(channel), "a", size)).await;
            for len in [Some(first), second].into_iter().flatten() {
                ash.send(ClientMsg::UploadChunk { id: id(1), data: vec![1; len] }).await;
            }
            assert!(refusal(ash.received().pop().unwrap()).contains("one piece"), "{first} {second:?}");
        }
        // Chunks still on their way after that, or for nothing at all, are ignored.
        ash.send(ClientMsg::UploadChunk { id: id(1), data: vec![1; 5] }).await;
        ash.send(ClientMsg::CancelUpload { id: id(7) }).await;
        assert!(ash.received().is_empty());
        assert!(on_disk(&s).is_empty());
        // Reading past the end.
        upload(&mut ash, id(2), UploadTarget::Channel(channel), "a", b"four").await;
        for offset in [4, 5, u64::MAX] {
            ash.received();
            ash.send(ClientMsg::FetchAttachment { id: id(2), offset }).await;
            assert_eq!(ash.received(), [ServerMsg::AttachmentUnavailable { id: id(2) }], "{offset}");
        }
        // No such channel.
        refusal(upload(&mut ash, id(3), UploadTarget::Channel(9999), "a", b"x").await);
    }

    #[tokio::test]
    async fn space_is_limited_per_file_member_and_server() {
        let s = server().await;
        let channel = general(&s.ctx);
        let set = |file, member, total| {
            s.ctx
                .update_config(|c| {
                    c.attachments.max_file_mb = file;
                    c.attachments.max_member_mb = member;
                    c.attachments.max_total_mb = total;
                })
                .unwrap()
        };
        let mb = 1u64 << 20;
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        let mut bo = Device::connect(&s.ctx, "bo", false).await;
        let begin = |n: u8, size| start(id(n), UploadTarget::Channel(channel), "a", size);
        set(1, 2, 3);
        ash.send(begin(1, mb + 1)).await;
        assert_eq!(refusal(ash.received().pop().unwrap()), "files here can be at most 1.0 MB");
        // What's promised to uploads on their way counts before a byte of them is here.
        ash.send(begin(1, mb)).await;
        ash.send(begin(2, mb)).await;
        assert_eq!(ash.received(), [done(id(1), 0), done(id(2), 0)]);
        ash.send(begin(3, 1)).await;
        assert!(refusal(ash.received().pop().unwrap()).contains("each member"));
        bo.send(begin(4, mb)).await;
        bo.send(begin(5, 1)).await;
        assert!(refusal(bo.received().pop().unwrap()).contains("no room left"));
        // Cancelling, or leaving, gives the room back.
        ash.send(ClientMsg::CancelUpload { id: id(1) }).await;
        ash.send(begin(3, mb)).await;
        assert_eq!(ash.received(), [done(id(3), 0)]);
        ash.disconnect();
        assert_eq!(on_disk(&s).len(), 1, "only bo's is left");
        bo.received();
        bo.send(begin(5, mb)).await;
        assert_eq!(bo.received(), [done(id(5), 0)]);

        // Tiny files aren't free, so they can't be used to fill the disk either.
        assert_eq!(cost(0), MIN_COST);
        // However it's set, never more than clients will hold in memory.
        set(5000, 5000, 5000);
        assert_eq!(s.ctx.config().server_info().attachments.unwrap().max_bytes, MAX_FILE_BYTES);
        // Turned off, nothing is taken.
        s.ctx.update_config(|c| c.attachments.enabled = false).unwrap();
        assert_eq!(s.ctx.config().server_info().attachments, None);
        bo.send(begin(6, 1)).await;
        assert!(refusal(bo.received().pop().unwrap()).contains("doesn't take files"));
    }

    #[tokio::test]
    async fn one_connection_cant_open_uploads_without_end() {
        let s = server().await;
        let channel = general(&s.ctx);
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        for n in 0..MAX_OPEN as u8 {
            ash.send(start(id(n), UploadTarget::Channel(channel), "a", 9)).await;
        }
        assert_eq!(ash.received().len(), MAX_OPEN);
        ash.send(start(id(99), UploadTarget::Channel(channel), "a", 9)).await;
        assert!(refusal(ash.received().pop().unwrap()).contains("too many"));
        assert_eq!(on_disk(&s).len(), MAX_OPEN);
    }

    #[tokio::test]
    async fn a_file_goes_with_its_message_or_channel() {
        let s = server().await;
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let channel = general(&s.ctx);
        for n in 1..=3 {
            upload(&mut admin, id(n), UploadTarget::Channel(channel), "a", b"file").await;
        }
        admin.send(text(channel, "one", &[id(1)])).await;
        let one = posted(&mut admin).unwrap().id;
        admin.send(text(channel, "two", &[id(2)])).await;
        sweep(&s.ctx).await.unwrap();
        assert_eq!(on_disk(&s).len(), 3, "nothing deleted that's still wanted");

        admin.send(ClientMsg::DeleteMessage { channel, message: one }).await;
        assert_eq!(download(&mut admin, id(1)).await, None, "gone at once");
        sweep(&s.ctx).await.unwrap();
        assert_eq!(on_disk(&s).len(), 2);
        // The channel takes the rest, sent or not. (A server keeps its last text channel.)
        let spare = AdminAction::CreateChannel { name: "spare".into(), kind: ChannelKind::Text, category: None };
        admin.send(ClientMsg::Admin(spare)).await;
        admin.send(ClientMsg::Admin(AdminAction::DeleteChannel { channel })).await;
        sweep(&s.ctx).await.unwrap();
        assert!(on_disk(&s).is_empty());
        assert!(s.ctx.db.attachment_trash().await.unwrap().is_empty());
        assert_eq!(s.ctx.db.attachment_bytes("admin").await.unwrap(), (0, 0));
    }

    /// Makes every file look `secs` older.
    async fn age(s: &Server, secs: i64) {
        sqlx::query("UPDATE attachments SET created_at = created_at - ?")
            .bind(secs)
            .execute(&s.ctx.db.pool)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn files_nobody_sent_expire_and_a_restart_clears_half_of_one() {
        let mut s = server().await;
        let channel = general(&s.ctx);
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        for n in 1..=2 {
            upload(&mut ash, id(n), UploadTarget::Channel(channel), "a", b"file").await;
        }
        ash.send(text(channel, "", &[id(1)])).await;
        age(&s, UNCLAIMED_SECS + 60).await;
        sweep(&s.ctx).await.unwrap();
        assert_eq!(on_disk(&s).len(), 1);
        assert_eq!(download(&mut ash, id(1)).await, Some(b"file".to_vec()), "a sent one stays however old");

        // The server stops with an upload under way: what's on disk of it isn't on record.
        let dir = s.ctx.attachments.dir.clone();
        let kept = on_disk(&s).pop().unwrap();
        std::fs::write(dir.join(format!("{UNFINISHED}{}", "ab".repeat(16))), b"half").unwrap();
        // Or it was on record, and hadn't got its name yet.
        std::fs::rename(dir.join(&kept), dir.join(format!("{UNFINISHED}{kept}"))).unwrap();
        // The folder is shared with something else, whose files can look a lot like ours.
        let others = ["notes.txt".into(), "cd".repeat(16), format!("{UNFINISHED}notes"), "fireside-upload-".into()];
        others.iter().for_each(|name| std::fs::write(dir.join(name), b"the admin's own").unwrap());
        s.restart().await;
        super::start(&s.ctx).await;
        sweep(&s.ctx).await.unwrap();
        let mut left = on_disk(&s);
        left.sort();
        let mut expected = Vec::from(others);
        expected.push(kept);
        expected.sort();
        assert_eq!(left, expected);
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        assert_eq!(download(&mut ash, id(1)).await, Some(b"file".to_vec()));
    }

    #[cfg(unix)]
    #[test]
    fn only_a_folder_inside_the_data_directory_is_tightened() {
        use crate::private::tests::{mode, set_mode};
        let temp = crate::web::install::TempDir::new();
        let data = temp.0.join("data");
        for (dir, becomes) in [("attachments", 0o700), ("../shared", 0o755), (".", 0o755)] {
            let path = data.join(dir);
            std::fs::create_dir_all(&data).unwrap();
            std::fs::create_dir_all(&path).unwrap();
            set_mode(&path, 0o755);
            Store::new(&Config { dir: dir.into(), ..Default::default() }, &data).tighten(&data);
            assert_eq!(mode(&path), becomes, "{dir}");
        }
    }

    #[tokio::test]
    async fn an_upload_that_finishes_while_room_is_counted_is_counted() {
        let s = server().await;
        let channel = general(&s.ctx);
        let store = &s.ctx.attachments;
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        let data = bytes(10_000);
        ash.send(start(id(1), UploadTarget::Channel(channel), "a", 10_000)).await;
        let reserved = || store.reserved.lock().unwrap().values().sum::<u64>();
        // As `reserve` counts, with the upload finishing in the middle.
        let gate = store.gate.lock().await;
        let (stored, _) = s.ctx.db.attachment_bytes("ash").await.unwrap();
        let mut last = std::pin::pin!(ash.send(ClientMsg::UploadChunk { id: id(1), data }));
        let early = tokio::time::timeout(Duration::from_millis(300), &mut last).await.is_ok();
        assert_eq!(stored + reserved(), 10_000, "finished meanwhile: {early}");
        drop(gate);
        if !early {
            last.await;
        }
        assert_eq!((s.ctx.db.attachment_bytes("ash").await.unwrap().1, reserved()), (10_000, 0), "counted once");
    }

    #[tokio::test]
    async fn an_interrupted_send_picks_up_where_it_left_off() {
        let s = server().await;
        let channel = general(&s.ctx);
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        upload(&mut ash, id(1), UploadTarget::Channel(channel), "a", b"file").await;
        ash.disconnect();
        // Asked again after reconnecting, it's all there: nothing to send twice.
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        ash.send(start(id(1), UploadTarget::Channel(channel), "a", 4)).await;
        assert_eq!(ash.received(), [done(id(1), 4)]);
        // Cancelled, it's gone.
        ash.send(ClientMsg::CancelUpload { id: id(1) }).await;
        assert_eq!(download(&mut ash, id(1)).await, None);
    }

    fn person() -> String {
        Identity::generate("someone").unwrap().uid().to_string()
    }

    fn dm(to: &str, nonce: u8, attachments: &[AttachmentId]) -> ClientMsg {
        let sealed = SealedDm { format: 1, nonce: [nonce; 24], ciphertext: vec![nonce; 64] };
        ClientMsg::SendDm { to: to.into(), sealed, attachments: attachments.to_vec() }
    }

    fn rejected(d: &mut Device) -> Option<DmRejectReason> {
        d.received().into_iter().find_map(|m| match m {
            ServerMsg::DmRejected { reason, .. } => Some(reason),
            _ => None,
        })
    }

    #[tokio::test]
    async fn direct_message_files_are_for_two_people() {
        let s = server().await;
        let (ash_uid, bo_uid) = (person(), person());
        let mut ash = Device::connect(&s.ctx, &ash_uid, false).await;
        let mut bo = Device::connect(&s.ctx, &bo_uid, false).await;
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let to_bo = || UploadTarget::Dm(bo_uid.clone());
        assert_eq!(upload(&mut ash, id(1), to_bo(), "tax return.pdf", b"ciphertext").await, done(id(1), 10));
        // A name or type sent by mistake isn't kept.
        let kept: (String, String) =
            sqlx::query_as("SELECT name, media_type FROM attachments").fetch_one(&s.ctx.db.pool).await.unwrap();
        assert_eq!(kept, (String::new(), String::new()));
        assert_eq!(download(&mut bo, id(1)).await, None, "not sent yet");

        ash.send(dm(&bo_uid, 1, &[id(1)])).await;
        assert_eq!(rejected(&mut ash), None);
        assert_eq!(download(&mut bo, id(1)).await, Some(b"ciphertext".to_vec()));
        assert_eq!(download(&mut ash, id(1)).await, Some(b"ciphertext".to_vec()));
        assert_eq!(download(&mut admin, id(1)).await, None, "not even an administrator");
        // Sent again because the confirmation got lost: fine.
        ash.send(dm(&bo_uid, 2, &[id(1)])).await;
        assert_eq!(rejected(&mut ash), None);

        // Collecting the message leaves the file, so it can be opened later.
        let ids = s.ctx.db.pending_dms(&bo_uid).await.unwrap().iter().map(|d| d.id).collect();
        bo.send(ClientMsg::AckDms { ids }).await;
        sweep(&s.ctx).await.unwrap();
        assert!(download(&mut bo, id(1)).await.is_some());
        // Until it expires with the retention.
        age(&s, 31 * 86_400).await;
        sweep(&s.ctx).await.unwrap();
        assert_eq!(download(&mut bo, id(1)).await, None);
        assert!(on_disk(&s).is_empty());
    }

    #[tokio::test]
    async fn direct_messages_without_their_files_are_refused() {
        let s = server().await;
        let (ash_uid, bo_uid, cy_uid) = (person(), person(), person());
        let mut ash = Device::connect(&s.ctx, &ash_uid, false).await;
        let mut bo = Device::connect(&s.ctx, &bo_uid, false).await;
        let _cy = Device::connect(&s.ctx, &cy_uid, false).await;
        let channel = general(&s.ctx);
        upload(&mut ash, id(1), UploadTarget::Dm(cy_uid.clone()), "", b"for cy").await;
        upload(&mut ash, id(2), UploadTarget::Channel(channel), "a", b"for everyone").await;
        for n in [1, 2, 3] {
            ash.send(dm(&bo_uid, n, &[id(n)])).await;
            assert_eq!(rejected(&mut ash), Some(DmRejectReason::FilesMissing));
        }
        assert!(s.ctx.db.pending_dms(&bo_uid).await.unwrap().is_empty(), "nothing half sent");
        ash.send(dm(&bo_uid, 4, &[id(1); 2 * MAX_PER_MESSAGE + 1])).await;
        assert_eq!(rejected(&mut ash), Some(DmRejectReason::Invalid));
        // As many files as there can be, each with a preview.
        let all: Vec<_> = (100..100 + 2 * MAX_PER_MESSAGE as u8).map(id).collect();
        for file in &all {
            upload(&mut ash, *file, UploadTarget::Dm(bo_uid.clone()), "", b"x").await;
        }
        ash.send(dm(&bo_uid, 5, &all)).await;
        assert_eq!(rejected(&mut ash), None);
        let waiting = s.ctx.db.pending_dms(&bo_uid).await.unwrap().iter().map(|d| d.id).collect();
        bo.send(ClientMsg::AckDms { ids: waiting }).await;
        assert!(download(&mut bo, all[19]).await.is_some());
        // An encrypted file can't be posted in a channel.
        ash.send(text(channel, "", &[id(1)])).await;
        assert_eq!(errors(&ash.received()), [FILES_MISSING]);

        // Nowhere to go: yourself, a stranger, or with direct messages off.
        for to in [ash_uid.clone(), person(), "nonsense".into()] {
            refusal(upload(&mut ash, id(5), UploadTarget::Dm(to), "", b"x").await);
        }
        s.ctx.update_config(|c| c.direct_messages = false).unwrap();
        refusal(upload(&mut ash, id(5), UploadTarget::Dm(bo_uid), "", b"x").await);
    }

    #[tokio::test]
    async fn a_ban_takes_private_files_and_leaves_posted_ones() {
        let s = server().await;
        let (ash_uid, bo_uid) = (person(), person());
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let mut ash = Device::connect(&s.ctx, &ash_uid, false).await;
        let mut bo = Device::connect(&s.ctx, &bo_uid, false).await;
        let channel = general(&s.ctx);
        upload(&mut ash, id(1), UploadTarget::Channel(channel), "a", b"posted").await;
        ash.send(text(channel, "", &[id(1)])).await;
        upload(&mut ash, id(2), UploadTarget::Dm(bo_uid.clone()), "", b"private").await;
        ash.send(dm(&bo_uid, 1, &[id(2)])).await;
        admin.send(ClientMsg::Admin(AdminAction::Ban { session: ash.session(), reason: String::new() })).await;
        sweep(&s.ctx).await.unwrap();
        assert_eq!(download(&mut bo, id(1)).await, Some(b"posted".to_vec()));
        assert_eq!(download(&mut bo, id(2)).await, None);
        assert_eq!(on_disk(&s).len(), 1);
    }

    #[tokio::test]
    async fn searching_and_jumping_bring_files_only_to_those_who_can_see_them() {
        let s = server().await;
        let channel = general(&s.ctx);
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let mut bo = Device::connect(&s.ctx, "bo", false).await;
        for n in 1..=3 {
            upload(&mut admin, id(n), UploadTarget::Channel(channel), &format!("map-{n}.png"), b"map").await;
            admin.send(text(channel, &format!("raid {n}"), &[id(n)])).await;
        }
        let middle = s.ctx.db.history(channel).await.unwrap()[1].id;
        let around = ClientMsg::FetchHistoryAround { channel, message: middle };
        let search = ClientMsg::SearchMessages {
            id: 1,
            query: fireside_proto::SearchQuery { text: "raid".into(), ..Default::default() },
            before: None,
        };
        let messages = |msg: &ServerMsg| match msg {
            ServerMsg::HistoryAround { messages, .. } | ServerMsg::SearchResults { messages, .. } => messages.clone(),
            other => panic!("{other:?}"),
        };
        // Before the message, the message itself and after it; a search is newest first.
        for (ask, order) in [(&around, [1, 2, 3]), (&search, [3, 2, 1])] {
            bo.received();
            bo.send(ask.clone()).await;
            let mut answer = bo.received().pop().unwrap();
            let files: Vec<_> = messages(&answer).into_iter().flat_map(|m| m.attachments).map(|a| a.id).collect();
            assert_eq!(files, order.map(id));
            // From before files, but not from before search.
            const { assert!(fireside_proto::SEARCH_SINCE < attachment::SINCE) };
            name_attachments(&mut answer);
            let bodies: Vec<_> = messages(&answer).into_iter().map(|m| m.body).collect();
            assert_eq!(bodies, order.map(|n| format!("raid {n}\n[attached: map-{n}.png]")));
        }
        assert!(download(&mut bo, id(1)).await.is_some());

        admin.send(deny_everyone(channel, Permissions::VIEW_CHANNELS)).await;
        for ask in [around, search] {
            bo.received();
            bo.send(ask).await;
            assert!(messages(&bo.received().pop().unwrap()).is_empty());
        }
        assert_eq!(download(&mut bo, id(1)).await, None, "knowing its id from earlier doesn't help");
    }

    #[tokio::test]
    async fn older_clients_see_and_edit_the_text() {
        let s = server().await;
        let channel = general(&s.ctx);
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        upload(&mut ash, id(1), UploadTarget::Channel(channel), "cat.png", b"meow").await;
        ash.send(text(channel, "look", &[id(1)])).await;
        let m = posted(&mut ash).unwrap();
        let shown = |msg: ServerMsg| {
            let mut msg = msg;
            name_attachments(&mut msg);
            match msg {
                ServerMsg::Text(m) => m.body,
                ServerMsg::History { messages, .. } => messages[0].body.clone(),
                other => panic!("{other:?}"),
            }
        };
        let old = shown(ServerMsg::Text(m.clone()));
        assert_eq!(old, "look\n[attached: cat.png]");
        assert_eq!(shown(ServerMsg::History { channel, messages: vec![m.clone()] }), old);

        // What an old client was shown doesn't become part of the message when it edits it.
        let edit =
            |body: String| ClientMsg::EditMessage { channel, message: m.id, body, pings: vec![], role_pings: vec![] };
        ash.send(edit(old.replace("look", "aww"))).await;
        let stored = s.ctx.db.message(channel, m.id).await.unwrap().unwrap();
        assert_eq!((stored.body.as_str(), stored.attachments.len()), ("aww", 1));
        // With a file on it, a message may lose its text. Without one it may not.
        ash.send(edit(String::new())).await;
        assert_eq!(s.ctx.db.message(channel, m.id).await.unwrap().unwrap().body, "");
        ash.send(text(channel, "words", &[])).await;
        let plain = posted(&mut ash).unwrap().id;
        let empty =
            ClientMsg::EditMessage { channel, message: plain, body: " ".into(), pings: vec![], role_pings: vec![] };
        ash.send(empty).await;
        assert_eq!(errors(&ash.received()).len(), 1);
    }
}
