//! What each identity has read (see [`fireside_proto::reads`]): counting what's unread, moving
//! read positions, telling an identity's other devices, and listing its mentions.
//!
//! A read position is the id of a message in the channel. IRC clients set and get the same one as
//! a send time ([`crate::irc::Target`]): those are unique and increasing within a channel, so each
//! stands for exactly one message. Both are kept, and move together.
//!
//! Everything is about the asker's own identity, and only channels it can see. Access is checked
//! again after reading the database, so nothing about a channel slips out as it's hidden, and
//! positions are written under the locks that changes to access take.
//!
//! A message in a quiet channel has everyone looking at it mark it read at about the same moment.
//! One write each would hold up whatever is said next, so what's marked while a write is under way
//! waits, and goes into the next one together (see [`Marks`]). Those writes don't wait for the disk
//! (see [`Flush`]).

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use anyhow::Context;
use fireside_proto::reads::{MAX_COUNT, MENTIONS_PAGE};
use fireside_proto::{ChannelId, ChannelRead, MAX_CHANNELS, MassMention, MessageId, RoleId, ServerMsg};
use fireside_proto::{SessionId, TextMessage, UserInfo};
use tokio::sync::oneshot;

use crate::Ctx;
use crate::db::Db;
use crate::irc::{Note, Target};

/// How many messages that mention somebody are looked through for the ones that mention you: in
/// each channel to count them, and for each page of [`Db::mentions`], which past that answers with
/// what it has and where to carry on from.
const SCAN: i64 = 10_000;

/// Positions written at once, unless one device alone marks more: a big server's worth takes
/// several writes, with room for messages between them.
const BATCH: usize = 500;

/// Held while an identity's read state is read and queued for its devices, so what each of them
/// hears last is the newest. Several identities may share one, and then can't be written together:
/// there are enough that few do.
pub struct Locks(Box<[tokio::sync::Mutex<()>]>);

impl Default for Locks {
    fn default() -> Self {
        Self((0..256).map(|_| Default::default()).collect())
    }
}

impl Locks {
    async fn of(&self, uid: &str) -> tokio::sync::MutexGuard<'_, ()> {
        let mut hasher = DefaultHasher::new();
        uid.hash(&mut hasher);
        self.0[hasher.finish() as usize % self.0.len()].lock().await
    }
}

/// What's been marked read and waits to be written. A connection waits for its own before it asks
/// for anything else, so there's never more than one for each, and what it asks next counts it.
#[derive(Default)]
pub struct Marks {
    waiting: Mutex<Vec<Mark>>,
    /// Held while some of them are written.
    writing: tokio::sync::Mutex<()>,
}

/// What `session` has marked read.
struct Mark {
    session: SessionId,
    channels: Vec<(ChannelId, MessageId)>,
    done: oneshot::Sender<anyhow::Result<Marked>>,
}

/// What became of a [`Mark`].
#[derive(Default)]
struct Marked {
    /// The channels in it that they can see.
    seen: Vec<ChannelId>,
    /// Those whose IRC read marker it moved.
    moved: Vec<ChannelId>,
}

impl Marks {
    fn waiting(&self) -> MutexGuard<'_, Vec<Mark>> {
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// True if none was waiting, and so nothing is about to write them.
    fn add(&self, mark: Mark) -> bool {
        let mut waiting = self.waiting();
        waiting.push(mark);
        waiting.len() == 1
    }

    /// The oldest, up to [`BATCH`] positions of them, and whether that leaves any.
    fn next(&self) -> (Vec<Mark>, bool) {
        let mut waiting = self.waiting();
        let mut positions = 0;
        let fit = waiting.iter().take_while(|m| {
            positions += m.channels.len();
            positions <= BATCH
        });
        let count = fit.count().max(1).min(waiting.len());
        let next = waiting.drain(..count).collect();
        (next, !waiting.is_empty())
    }
}

/// Puts what [`Db::reads`] writes on the disk soon after, by flushing SQLite's write-ahead log. That
/// takes no lock in the database, so nothing waits for it. (SQLite keeps its own locks on other
/// files, which opening and closing this one leaves alone.)
pub struct Flush {
    log: PathBuf,
    /// One is on its way, and will do for whatever is written before it starts.
    due: AtomicBool,
}

impl Flush {
    pub fn new(db: &Path) -> Self {
        let mut log = db.as_os_str().to_owned();
        log.push("-wal");
        Self { log: log.into(), due: AtomicBool::new(false) }
    }

    /// Flushes within about a second.
    pub(crate) fn soon(self: &Arc<Self>) {
        if self.due.swap(true, Ordering::AcqRel) {
            return;
        }
        let this = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(1)).await;
            this.due.store(false, Ordering::Release);
            if let Err(e) = this.now().await {
                tracing::warn!("couldn't flush what was read to the disk: {e}");
            }
        });
    }

    async fn now(&self) -> std::io::Result<()> {
        let log = self.log.clone();
        // Windows only flushes files that are open for writing.
        let flush = move || std::fs::File::options().write(true).open(log)?.sync_data();
        tokio::task::spawn_blocking(flush).await?
    }
}

/// SQL: does this message mention anybody? As the partial index of migration 0024 says it.
macro_rules! pinging {
    () => {
        "(pings <> '' OR role_pings <> '' OR mass_mention IS NOT NULL)"
    };
}

/// SQL: does message `$m` mention the identity `$uid`, whose roles are the JSON list `$roles`? The
/// same as the app decides for a message that has just arrived.
macro_rules! mentions_me {
    ($m:literal, $uid:literal, $roles:literal) => {
        concat!(
            "(",
            $m,
            ".mass_mention = 'everyone'
              OR instr(' ' || ",
            $m,
            ".pings || ' ', ' ' || ",
            $uid,
            " || ' ') > 0
              OR EXISTS (SELECT 1 FROM json_each(",
            $roles,
            ") r WHERE instr(' ' || ",
            $m,
            ".role_pings || ' ', ' ' || r.value || ' ') > 0)
              OR (",
            $m,
            ".mass_mention = 'here'
                  AND EXISTS (SELECT 1 FROM here_pings h WHERE h.message_id = ",
            $m,
            ".id AND h.uid = ",
            $uid,
            ")))"
        )
    };
}

/// SQL: `looked`, the messages [`Db::mentions`] looks through: the newest `?4` that mention anybody,
/// below `?2` and in one of the `[channel, after]`s of the JSON list `?1` with a higher id than its
/// `after`. No others are touched.
macro_rules! looked {
    () => {
        concat!(
            "WITH looked AS MATERIALIZED (
                 SELECT m.id AS id FROM json_each(?1) c CROSS JOIN messages m INDEXED BY messages_pinging
                 ON m.channel_id = json_extract(c.value, '$[0]') AND m.id > json_extract(c.value, '$[1]')
                 AND m.id < ?2 WHERE ",
            pinging!(),
            " ORDER BY m.id DESC LIMIT ?4
             ) "
        )
    };
}

/// A list of ids as JSON, for `json_each`.
pub(crate) fn json(ids: &[i64]) -> String {
    format!("[{}]", ids.iter().map(i64::to_string).collect::<Vec<_>>().join(","))
}

pub(crate) fn json_pairs(pairs: &[(i64, i64)]) -> String {
    format!("[{}]", pairs.iter().map(|(a, b)| format!("[{a},{b}]")).collect::<Vec<_>>().join(","))
}

/// SQL: move read positions forward to the `(uid, channel, message)`s that `$select` gives, never back.
macro_rules! forward {
    ($select:literal) => {
        concat!(
            "INSERT INTO read_positions (uid, channel_id, message_id) ",
            $select,
            " ON CONFLICT(uid, channel_id) DO UPDATE SET message_id = excluded.message_id
              WHERE excluded.message_id > message_id"
        )
    };
}

/// A newcomer starts out having read what's there, in the app and on IRC, so they aren't told the
/// whole history is unread.
pub(crate) async fn start(db: &mut sqlx::SqliteConnection, uid: &str) -> anyhow::Result<()> {
    let sql = forward!(
        "SELECT ?, c.id, (SELECT MAX(id) FROM messages WHERE channel_id = c.id) FROM channels c
         WHERE EXISTS (SELECT 1 FROM messages WHERE channel_id = c.id)"
    );
    sqlx::query(sql).bind(uid).execute(&mut *db).await?;
    sqlx::query(
        "INSERT INTO read_markers (uid, target, read_ms)
         SELECT p.uid, 'c:' || p.channel_id, m.sent_ms
         FROM read_positions p JOIN messages m ON m.id = p.message_id WHERE p.uid = ?",
    )
    .bind(uid)
    .execute(db)
    .await?;
    Ok(())
}

/// `uid` has read `channel` up to the last message sent by `ms`.
pub(crate) async fn read_until(
    db: &mut sqlx::SqliteConnection,
    uid: &str,
    channel: ChannelId,
    ms: i64,
) -> anyhow::Result<()> {
    let sql = forward!(
        "SELECT * FROM (SELECT ?, channel_id, id FROM messages WHERE channel_id = ? AND sent_ms <= ?
                        ORDER BY sent_ms DESC LIMIT 1) WHERE true"
    );
    sqlx::query(sql).bind(uid).bind(channel).bind(ms).execute(db).await?;
    Ok(())
}

impl Db {
    /// What `uid`, who has `roles`, has and hasn't read of each of `channels`.
    pub(crate) async fn read_state(
        &self,
        uid: &str,
        roles: &[RoleId],
        channels: &[ChannelId],
    ) -> anyhow::Result<Vec<ChannelRead>> {
        // One statement, so every number is from the same moment.
        let sql = concat!(
            "WITH at AS MATERIALIZED (
                 SELECT c.value AS channel,
                        COALESCE((SELECT MAX(id) FROM messages WHERE channel_id = c.value), 0) AS latest,
                        COALESCE((SELECT message_id FROM read_positions
                                  WHERE uid = ?1 AND channel_id = c.value), 0) AS read
                 FROM users u, json_each(?3) c WHERE u.uid = ?1
             )
             SELECT channel, latest, read,
                    (SELECT m.id FROM messages m WHERE m.channel_id = at.channel AND m.id > at.read
                     AND m.author_uid <> ?1 ORDER BY m.id LIMIT 1),
                    (SELECT COUNT(*) FROM (
                        SELECT 1 FROM messages m WHERE m.channel_id = at.channel AND m.id > at.read
                        AND m.author_uid <> ?1 LIMIT ?4)),
                    (SELECT COUNT(*) FROM (
                        SELECT 1 FROM (
                            SELECT id, author_uid, pings, role_pings, mass_mention
                            FROM messages INDEXED BY messages_pinging
                            WHERE channel_id = at.channel AND id > at.read AND ",
            pinging!(),
            " ORDER BY id DESC LIMIT ?5
                        ) m WHERE m.author_uid <> ?1 AND ",
            mentions_me!("m", "?1", "?2"),
            " LIMIT ?4))
             FROM at"
        );
        type Row = (ChannelId, MessageId, MessageId, Option<MessageId>, u32, u32);
        let rows: Vec<Row> = sqlx::query_as(sql)
            .bind(uid)
            .bind(json(roles))
            .bind(json(channels))
            .bind(MAX_COUNT)
            .bind(SCAN)
            .fetch_all(&self.pool)
            .await?;
        let read = |(channel, latest, read, first_unread, unread, mentions)| ChannelRead {
            channel,
            latest,
            read,
            first_unread,
            unread,
            mentions,
        };
        Ok(rows.into_iter().map(read).collect())
    }

    /// Moves how far each `(uid, channel, message)` has read forward to that message, or to the last
    /// one before it that's in the channel. Returns those whose IRC read marker it moved, with the
    /// marker. Whoever isn't a member (any more) is passed over.
    async fn mark_read(&self, marks: &[(&str, ChannelId, MessageId)]) -> anyhow::Result<Vec<(String, ChannelId, i64)>> {
        if marks.is_empty() {
            return Ok(Vec::new());
        }
        let marks = serde_json::to_string(marks)?;
        let mut tx = self.reads.begin_with("BEGIN IMMEDIATE").await?;
        let sql = forward!(
            "SELECT * FROM (
                 SELECT u.uid, json_extract(value, '$[1]') AS channel,
                        MAX((SELECT m.id FROM messages m WHERE m.channel_id = json_extract(value, '$[1]')
                             AND m.id <= json_extract(value, '$[2]') ORDER BY m.id DESC LIMIT 1)) AS id
                 FROM json_each(?1) CROSS JOIN users u ON u.uid = json_extract(value, '$[0]') GROUP BY 1, 2
             ) WHERE id IS NOT NULL"
        );
        sqlx::query(sql).bind(&marks).execute(&mut *tx).await?;
        let moved: Vec<(String, String, i64)> = sqlx::query_as(
            "INSERT INTO read_markers (uid, target, read_ms)
             SELECT uid, 'c:' || channel, ms FROM (
                 SELECT uid, channel, (SELECT sent_ms FROM messages m WHERE m.channel_id = channel AND m.id <= upto
                                       ORDER BY m.id DESC LIMIT 1) AS ms
                 FROM (SELECT u.uid AS uid, json_extract(value, '$[1]') AS channel,
                              MAX(json_extract(value, '$[2]')) AS upto
                       FROM json_each(?1) CROSS JOIN users u ON u.uid = json_extract(value, '$[0]') GROUP BY 1, 2)
             ) WHERE ms IS NOT NULL
             ON CONFLICT(uid, target) DO UPDATE SET read_ms = excluded.read_ms WHERE excluded.read_ms > read_ms
             RETURNING uid, target, read_ms",
        )
        .bind(&marks)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        self.reads_flush.soon();
        let channel = |target: &str| target.strip_prefix("c:").and_then(|id| id.parse().ok());
        Ok(moved.into_iter().filter_map(|(uid, target, ms)| Some((uid, channel(&target)?, ms))).collect())
    }

    /// The newest [`MENTIONS_PAGE`] messages below `before` that mention `uid`, who has `roles`,
    /// sent since they joined to one of the `(channel, after)`s with a higher id than `after`.
    /// With where to carry on from, if there may be more: a message in one of those channels too,
    /// so it says nothing of any other.
    async fn mentions(
        &self,
        uid: &str,
        roles: &[RoleId],
        channels: &[(ChannelId, MessageId)],
        before: Option<MessageId>,
        scan: i64,
    ) -> anyhow::Result<(Vec<(MessageId, ChannelId)>, Option<MessageId>)> {
        if channels.is_empty() {
            return Ok(Default::default());
        }
        let before = before.unwrap_or(MessageId::MAX);
        let channels = json_pairs(channels);
        // One statement, so the page and where it leads are from the same moment: a message deleted
        // in between would otherwise move `next` past one that wasn't looked at.
        let sql = concat!(
            looked!(),
            "SELECT * FROM (
                 SELECT m.id, m.channel_id FROM looked CROSS JOIN messages m ON m.id = looked.id
                 WHERE m.author_uid <> ?3 AND ",
            mentions_me!("m", "?3", "?5"),
            " AND m.sent_at >= (SELECT first_seen FROM users WHERE uid = ?3)
                 ORDER BY m.id DESC LIMIT ?6
             ) UNION ALL SELECT * FROM (
                 -- Where the look stopped, if it did before running out.
                 SELECT id, NULL FROM looked ORDER BY id DESC LIMIT 1 OFFSET ?4 - 1
             )"
        );
        let rows: Vec<(MessageId, Option<ChannelId>)> = sqlx::query_as(sql)
            .bind(&channels)
            .bind(before)
            .bind(uid)
            .bind(scan)
            .bind(json(roles))
            .bind(MENTIONS_PAGE as i64 + 1)
            .fetch_all(&self.pool)
            .await?;
        let mut next = rows.iter().find(|(_, channel)| channel.is_none()).map(|(id, _)| *id);
        let mut found: Vec<_> = rows.into_iter().filter_map(|(id, channel)| Some((id, channel?))).collect();
        if found.len() > MENTIONS_PAGE {
            found.truncate(MENTIONS_PAGE);
            next = found.last().map(|(id, _)| *id);
        }
        Ok((found, next))
    }
}

/// The channels `user` can see.
fn visible(ctx: &Ctx, user: &UserInfo) -> Vec<ChannelId> {
    ctx.visible_channels(user).iter().map(|c| c.id).collect()
}

/// The read state of whichever of `channels` (or all of them) `user` can see, before and after
/// reading it.
async fn state(ctx: &Ctx, user: &UserInfo, channels: Option<&[ChannelId]>) -> anyhow::Result<Vec<ChannelRead>> {
    let mut seen = visible(ctx, user);
    seen.retain(|c| channels.is_none_or(|only| only.contains(c)));
    let mut reads = ctx.db.read_state(&user.uid, &user.roles, &seen).await?;
    let now = ctx.hub.user(user.session);
    reads.retain(|r| now.as_ref().is_some_and(|me| ctx.can_view(me, r.channel)));
    Ok(reads)
}

/// Answers `session`'s [`ClientMsg::FetchReadState`](fireside_proto::ClientMsg::FetchReadState).
pub async fn answer(ctx: &Ctx, session: SessionId) -> anyhow::Result<()> {
    let Some(me) = ctx.hub.user(session) else { return Ok(()) };
    let _guard = ctx.reads.of(&me.uid).await;
    let reads = state(ctx, &me, None).await?;
    if let Some((tx, ..)) = ctx.hub.handle(session) {
        let _ = tx.send(ServerMsg::ReadState(reads));
    }
    Ok(())
}

/// Answers `session`'s [`ClientMsg::MarkRead`](fireside_proto::ClientMsg::MarkRead), and tells the
/// identity's other devices and IRC connections what moved.
pub async fn mark(ctx: &Arc<Ctx>, session: SessionId, mut channels: Vec<(ChannelId, MessageId)>) -> anyhow::Result<()> {
    let Some(me) = ctx.hub.user(session) else { return Ok(()) };
    channels.truncate(MAX_CHANNELS);
    let _guard = ctx.reads.of(&me.uid).await;
    let (done, marked) = oneshot::channel();
    if ctx.marks.add(Mark { session, channels, done }) {
        start_writing(ctx);
    }
    let Marked { seen, moved } = marked.await.context("what was read wasn't stored")??;
    let Some(me) = ctx.hub.user(session) else { return Ok(()) };
    let mut reads = state(ctx, &me, Some(&seen)).await?;
    if let Some((tx, ..)) = ctx.hub.handle(session) {
        let _ = tx.send(ServerMsg::ReadState(reads.clone()));
    }
    reads.retain(|r| moved.contains(&r.channel));
    tell(ctx, &me.uid, session, reads);
    Ok(())
}

/// Has [`write_marks`] run, apart from the connection that asked: others' marks may be written with
/// its own, and it may close meanwhile.
fn start_writing(ctx: &Arc<Ctx>) {
    let ctx = ctx.clone();
    tokio::spawn(async move { write_marks(&ctx).await });
}

/// Writes what's waiting in [`Marks`], or the oldest of it, all in one go.
async fn write_marks(ctx: &Arc<Ctx>) {
    let _writing = ctx.marks.writing.lock().await;
    let access = settled(ctx).await;
    // Taken only now, with whatever came while this waited.
    let (next, more) = ctx.marks.next();
    if more {
        start_writing(ctx);
    }
    let mut marks = Vec::new();
    for mut mark in next {
        let Some(me) = ctx.hub.user(mark.session) else {
            let _ = mark.done.send(Ok(Marked::default()));
            continue;
        };
        let seen = visible(ctx, &me);
        // A channel they can't see is passed over like one that doesn't exist.
        mark.channels.retain(|(channel, _)| seen.contains(channel));
        marks.push((me.uid, mark));
    }
    let all: Vec<_> =
        marks.iter().flat_map(|(uid, m)| m.channels.iter().map(|(c, upto)| (uid.as_str(), *c, *upto))).collect();
    let moved = match ctx.db.mark_read(&all).await {
        Ok(moved) => moved,
        Err(e) => {
            let why = format!("{e:#}");
            for (_, mark) in marks {
                let _ = mark.done.send(Err(anyhow::anyhow!("couldn't store what was read: {why}")));
            }
            return;
        }
    };
    let mut markers: HashMap<String, Vec<(ChannelId, i64)>> = HashMap::new();
    for (uid, channel, ms) in moved {
        markers.entry(uid).or_default().push((channel, ms));
    }
    let mut written = Vec::with_capacity(marks.len());
    for (uid, mark) in marks {
        let seen: Vec<ChannelId> = mark.channels.iter().map(|(channel, _)| *channel).collect();
        let mut moved = Vec::new();
        for (channel, ms) in markers.get(&uid).into_iter().flatten().filter(|(channel, _)| seen.contains(channel)) {
            ctx.irc.notify(&uid, mark.session, &Note::ReadMarker { target: Target::Channel(*channel), ms: *ms });
            moved.push(*channel);
        }
        written.push((mark.done, Marked { seen, moved }));
    }
    drop(access);
    for (done, marked) in written {
        let _ = done.send(Ok(marked));
    }
}

/// `session`, an IRC connection, has read `channel` up to `ms`. Tells the identity's devices and
/// other IRC connections if that moved its marker, and returns the marker, or `None` (and does
/// nothing) if it can't see the channel.
pub async fn mark_over_irc(ctx: &Ctx, session: SessionId, channel: ChannelId, ms: i64) -> anyhow::Result<Option<i64>> {
    let Some(me) = ctx.hub.user(session) else { return Ok(None) };
    let _guard = ctx.reads.of(&me.uid).await;
    let access = settled(ctx).await;
    let Some(me) = ctx.hub.user(session).filter(|me| ctx.can_view(me, channel)) else { return Ok(None) };
    let target = Target::Channel(channel);
    let (stored, moved) = ctx.db.set_read_marker(&me.uid, &target.key(), ms).await?;
    if !moved {
        return Ok(Some(stored));
    }
    ctx.irc.notify(&me.uid, session, &Note::ReadMarker { target, ms: stored });
    drop(access);
    match state(ctx, &me, Some(&[channel])).await {
        Ok(reads) => tell(ctx, &me.uid, session, reads),
        // The marker did move.
        Err(e) => tracing::warn!(uid = %me.uid, "couldn't tell the app what was read: {e:#}"),
    }
    Ok(Some(stored))
}

/// While this is held nobody's roles and no channel's permissions change, so what a session can see
/// stays that way. Take it after [`Locks`], and briefly: joining waits for it too.
async fn settled(ctx: &Ctx) -> (tokio::sync::MutexGuard<'_, ()>, tokio::sync::MutexGuard<'_, ()>) {
    (ctx.role_lock.lock().await, ctx.channel_lock.lock().await)
}

fn tell(ctx: &Ctx, uid: &str, except: SessionId, reads: Vec<ChannelRead>) {
    if reads.is_empty() {
        return;
    }
    for other in ctx.hub.sessions_of(uid).into_iter().filter(|s| s.session != except) {
        let _ = other.tx.send(ServerMsg::ReadState(reads.clone()));
    }
}

/// Answers `session`'s [`ClientMsg::FetchMentions`](fireside_proto::ClientMsg::FetchMentions).
pub async fn mentions(
    ctx: &Ctx,
    session: SessionId,
    id: u32,
    before: Option<MessageId>,
    unread_only: bool,
) -> anyhow::Result<()> {
    let Some(me) = ctx.hub.user(session) else { return Ok(()) };
    // Those they could see all along. Each time round there are fewer, so access that keeps
    // changing can't keep this going.
    let mut allowed = visible(ctx, &me);
    loop {
        let Some(me) = ctx.hub.user(session) else { return Ok(()) };
        let channels: Vec<(ChannelId, MessageId)> = if unread_only {
            // Not only those with mentions counted, which stops looking after so many messages.
            let reads = state(ctx, &me, Some(&allowed)).await?;
            reads.iter().filter(|r| r.unread > 0).map(|r| (r.channel, r.read)).collect()
        } else {
            allowed.iter().map(|c| (*c, 0)).collect()
        };
        let (found, next) = ctx.db.mentions(&me.uid, &me.roles, &channels, before, SCAN).await?;
        let mut messages: Vec<TextMessage> = Vec::with_capacity(found.len());
        for (id, channel) in found {
            // `None` if it was deleted just now.
            messages.extend(ctx.db.message(channel, id).await?);
        }
        // Checked again: access may have gone while reading, and `next` may come from any of them.
        let Some((tx, _, me)) = ctx.hub.handle(session) else { return Ok(()) };
        // Looked up once: a channel that fails here has to be gone from `allowed` too.
        let visible = visible(ctx, &me);
        if channels.iter().all(|(channel, _)| visible.contains(channel)) {
            let _ = tx.send(ServerMsg::Mentions { id, messages, next });
            return Ok(());
        }
        allowed.retain(|channel| visible.contains(channel));
    }
}

/// Who a message by `author` with this `mass` mention reaches as an `@here`: everyone else connected
/// who can see `channel`, or nobody if it isn't one.
pub fn here(ctx: &Ctx, channel: ChannelId, author: &str, mass: Option<MassMention>) -> Vec<String> {
    if mass != Some(MassMention::Here) {
        return Vec::new();
    }
    let mut here = ctx.hub.users();
    here.retain(|u| u.uid != author && ctx.can_view(u, channel));
    let mut uids: Vec<String> = here.into_iter().map(|u| u.uid).collect();
    uids.sort();
    uids.dedup();
    uids
}

#[cfg(test)]
pub(crate) mod tests {
    use fireside_proto::{AdminAction, ChannelKind, ClientMsg, EVERYONE_ROLE, Permissions};

    use super::*;
    use crate::conn::tests::{Device, Server, server};
    use crate::db::Pings;

    async fn channel(server: &Server, name: &str) -> ChannelId {
        let id = server.ctx.db.create_channel(name, ChannelKind::Text, None).await.unwrap();
        server.ctx.channels_changed(None).await.unwrap();
        id
    }

    fn general(ctx: &Ctx) -> ChannelId {
        ctx.channels().iter().find(|c| c.name == "general").unwrap().id
    }

    /// Stores a message straight away, without anyone hearing of it.
    async fn post(ctx: &Ctx, channel: ChannelId, uid: &str, pings: Pings) -> MessageId {
        ctx.db.insert_message(channel, uid, uid, "hi", pings, None).await.unwrap().id
    }

    fn to(uid: &str) -> Pings {
        Pings { people: vec![uid.into()], ..Default::default() }
    }

    fn mass(mass: MassMention) -> Pings {
        Pings { mass: Some(mass), ..Default::default() }
    }

    /// The last read state a device was sent, if any.
    fn heard(device: &mut Device) -> Option<Vec<ChannelRead>> {
        device.received().into_iter().rev().find_map(|m| match m {
            ServerMsg::ReadState(reads) => Some(reads),
            _ => None,
        })
    }

    async fn all(device: &mut Device) -> Vec<ChannelRead> {
        device.received();
        device.send(ClientMsg::FetchReadState).await;
        heard(device).expect("an answer")
    }

    /// `(read, first unread, unread, mentions)` of one channel.
    async fn of(device: &mut Device, channel: ChannelId) -> (MessageId, Option<MessageId>, u32, u32) {
        let reads = all(device).await;
        let r = reads.iter().find(|r| r.channel == channel).expect("listed");
        (r.read, r.first_unread, r.unread, r.mentions)
    }

    async fn mark(device: &mut Device, channel: ChannelId, message: MessageId) -> Vec<ChannelRead> {
        device.received();
        device.send(ClientMsg::MarkRead { channels: vec![(channel, message)] }).await;
        heard(device).expect("an answer")
    }

    async fn inbox(device: &mut Device, unread_only: bool) -> Vec<MessageId> {
        page(device, None, unread_only).await.0
    }

    async fn page(
        device: &mut Device,
        before: Option<MessageId>,
        unread_only: bool,
    ) -> (Vec<MessageId>, Option<MessageId>) {
        device.received();
        device.send(ClientMsg::FetchMentions { id: 7, before, unread_only }).await;
        match device.received().pop() {
            Some(ServerMsg::Mentions { id: 7, messages, next }) => (messages.iter().map(|m| m.id).collect(), next),
            other => panic!("not a list of mentions: {other:?}"),
        }
    }

    async fn deny_view(ctx: &Arc<Ctx>, channel: ChannelId) {
        let mut admin = Device::connect(ctx, "admin", true).await;
        admin
            .send(ClientMsg::Admin(AdminAction::SetChannelOverwrite {
                channel,
                role: EVERYONE_ROLE,
                change: Permissions::VIEW_CHANNELS,
                allow: Permissions::NONE,
                deny: Permissions::VIEW_CHANNELS,
            }))
            .await;
        admin.disconnect();
    }

    /// Stores `count` messages by misty that mention brock, all at once.
    async fn post_many(ctx: &Ctx, channel: ChannelId, count: i64) {
        sqlx::query(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?1)
             INSERT INTO messages (channel_id, author_uid, author_nickname, body, sent_at, sent_ms, pings)
             SELECT ?2, 'misty', 'misty', 'hi', ?3 / 1000, i + last, 'brock' FROM n, (
                 SELECT MAX(?3, COALESCE(MAX(sent_ms), 0)) AS last FROM messages WHERE channel_id = ?2)",
        )
        .bind(count)
        .bind(channel)
        .bind(crate::db::now_ms())
        .execute(&ctx.db.pool)
        .await
        .unwrap();
    }

    /// A channel only those with the role returned can see.
    pub(crate) async fn role_channel(ctx: &Arc<Ctx>, name: &str) -> (ChannelId, RoleId) {
        let id = ctx.db.create_channel(name, ChannelKind::Text, None).await.unwrap();
        let role = ctx.db.create_role(name, None, Permissions::NONE, false, true).await.unwrap();
        ctx.reload_roles().await.unwrap();
        ctx.channels_changed(None).await.unwrap();
        deny_view(ctx, id).await;
        let mut admin = Device::connect(ctx, "admin", true).await;
        admin
            .send(ClientMsg::Admin(AdminAction::SetChannelOverwrite {
                channel: id,
                role,
                change: Permissions::VIEW_CHANNELS,
                allow: Permissions::VIEW_CHANNELS,
                deny: Permissions::NONE,
            }))
            .await;
        admin.disconnect();
        (id, role)
    }

    /// Runs `work`, which has to wait for `held`, and takes ash's roles away while it does.
    async fn losing_access<T>(ctx: &Ctx, held: T, work: impl Future<Output = anyhow::Result<()>>) {
        let mut work = std::pin::pin!(work);
        assert!(tokio::time::timeout(Duration::from_millis(100), &mut work).await.is_err(), "it didn't wait");
        ctx.hub.update_identity("ash", |u| u.roles.clear());
        drop(held);
        work.await.unwrap();
    }

    #[tokio::test]
    async fn an_empty_channel_says_nothing_of_others() {
        let s = server().await;
        let (here, staff) = (general(&s.ctx), channel(&s, "staff").await);
        deny_view(&s.ctx, staff).await;
        post(&s.ctx, staff, "misty", Pings::default()).await;
        // Neither a newcomer nor someone who was away.
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        assert_eq!(of(&mut ash, here).await, (0, None, 0, 0));
        ash.disconnect();
        let first = post(&s.ctx, here, "misty", Pings::default()).await;
        post(&s.ctx, staff, "misty", Pings::default()).await;
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        assert_eq!(of(&mut ash, here).await, (0, Some(first), 1, 0));
    }

    /// A message deleted as a page is put together doesn't hide a mention from every page.
    #[tokio::test]
    async fn deleting_during_a_look_skips_nothing() {
        let s = server().await;
        let here = general(&s.ctx);
        s.ctx.db.upsert_user("ash", &[0; 32], "ash", 8).await.unwrap();
        let mention = post(&s.ctx, here, "misty", to("ash")).await;
        let mut others = Vec::new();
        for _ in 0..3 {
            others.push(post(&s.ctx, here, "misty", to("brock")).await);
        }
        let channels = [(here, 0)];
        let look = |before| s.ctx.db.mentions("ash", &[], &channels, before, 3);

        // One connection to the database is free, and whoever asks first gets it first: the look,
        // then the deletion, then whatever else the look has to read.
        let mut busy: Vec<sqlx::pool::PoolConnection<sqlx::Sqlite>> = Vec::new();
        for _ in 0..s.ctx.db.pool.options().get_max_connections() {
            busy.push(s.ctx.db.pool.acquire().await.unwrap());
        }
        let mut looking = std::pin::pin!(look(None));
        assert!(futures_util::poll!(&mut looking).is_pending());
        let mut deleting = std::pin::pin!(s.ctx.db.delete_message(here, others[1]));
        assert!(futures_util::poll!(&mut deleting).is_pending());
        busy.pop();
        let (looked, deleted) = tokio::join!(looking, deleting);
        deleted.unwrap();
        drop(busy);

        let (mut found, mut next) = looked.unwrap();
        while next.is_some() {
            let (more, after) = look(next).await.unwrap();
            found.extend(more);
            next = after;
        }
        assert_eq!(found, [(mention, here)]);
    }

    #[tokio::test]
    async fn access_that_keeps_changing_doesnt_hold_up_mentions() {
        let s = server().await;
        let here = general(&s.ctx);
        let mut roles = Vec::new();
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        for i in 0..60 {
            let (staff, role) = role_channel(&s.ctx, &format!("staff-{i}")).await;
            post(&s.ctx, staff, "brock", to("ash")).await;
            roles.push(role);
        }
        let open = post(&s.ctx, here, "brock", to("ash")).await;
        for unread_only in [false, true] {
            ash.received();
            let mut asking = std::pin::pin!(mentions(&s.ctx, ash.session(), 1, None, unread_only));
            // Whenever it waits for anything, ash loses one channel and gets another, never one from
            // before.
            let mut next = roles.iter();
            std::future::poll_fn(|cx| {
                let role = *next.next().expect("it goes on and on");
                s.ctx.hub.update_identity("ash", |u| u.roles = vec![role]);
                asking.as_mut().poll(cx)
            })
            .await
            .unwrap();
            match ash.received().pop() {
                Some(ServerMsg::Mentions { messages, next: None, .. }) => {
                    assert_eq!(messages.iter().map(|m| m.id).collect::<Vec<_>>(), [open]);
                }
                other => panic!("{other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn deleting_messages_moves_nothing_back() {
        let s = server().await;
        let here = general(&s.ctx);
        let old = post(&s.ctx, here, "misty", Pings::default()).await;
        let newest = post(&s.ctx, here, "misty", Pings::default()).await;
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        let mut misty = Device::connect(&s.ctx, "misty", false).await;
        assert_eq!(of(&mut ash, here).await.0, newest);
        s.ctx.db.delete_message(here, newest).await.unwrap();
        assert_eq!(of(&mut ash, here).await, (newest, None, 0, 0));

        // The same for one that was marked, in the app or over IRC.
        let marked = post(&s.ctx, here, "misty", Pings::default()).await;
        let ms = s.ctx.db.message_ms(here, marked).await.unwrap().unwrap();
        mark(&mut ash, here, marked).await;
        s.ctx.db.set_read_marker("misty", &Target::Channel(here).key(), ms).await.unwrap();
        s.ctx.db.delete_message(here, marked).await.unwrap();
        for device in [&mut ash, &mut misty] {
            assert_eq!(of(device, here).await, (marked, None, 0, 0));
            assert_eq!(mark(device, here, old).await[0].read, marked);
        }
        let next = post(&s.ctx, here, "brock", Pings::default()).await;
        assert_eq!(of(&mut ash, here).await, (marked, Some(next), 1, 0));
    }

    #[tokio::test]
    async fn pages_of_mentions_lead_only_to_what_you_can_see() {
        let s = server().await;
        let (here, staff) = (general(&s.ctx), channel(&s, "staff").await);
        deny_view(&s.ctx, staff).await;
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        let open = post(&s.ctx, here, "brock", to("ash")).await;
        post_many(&s.ctx, staff, SCAN + 1).await;
        // Neither stopped by the ones they can't see, nor told of them.
        for unread_only in [true, false] {
            assert_eq!(page(&mut ash, None, unread_only).await, (vec![open], None));
        }
        assert_eq!(page(&mut ash, Some(open), false).await, (Vec::new(), None));
    }

    #[tokio::test]
    async fn a_mention_behind_many_others_is_still_found() {
        let s = server().await;
        let here = general(&s.ctx);
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        let mention = post(&s.ctx, here, "brock", to("ash")).await;
        post_many(&s.ctx, here, SCAN).await;
        // The count gives up before it, but asking for more gets there.
        assert_eq!(of(&mut ash, here).await.3, 0);
        let (none, next) = page(&mut ash, None, true).await;
        assert!(none.is_empty());
        assert_eq!(page(&mut ash, Some(next.expect("more to look through")), true).await.0, [mention]);
    }

    #[tokio::test]
    async fn access_lost_while_waiting_is_lost() {
        let s = server().await;
        let (staff, role) = role_channel(&s.ctx, "staff").await;
        let mut ash = Device::with_roles(&s.ctx, "ash", &[role]).await;
        let mut phone = Device::with_roles(&s.ctx, "ash", &[role]).await;
        let mut secret = 0;
        for _ in 0..MENTIONS_PAGE + 5 {
            secret = post(&s.ctx, staff, "brock", to("ash")).await;
        }
        let (all, next) = page(&mut ash, None, false).await;
        assert_eq!((all.len(), next.is_some()), (MENTIONS_PAGE, true));
        let give_back = || s.ctx.hub.update_identity("ash", |u| u.roles = vec![role]);

        // Behind another device's marking, and behind a change to roles or channels.
        let marking = || super::mark(&s.ctx, ash.session(), vec![(staff, secret)]);
        phone.received();
        losing_access(&s.ctx, s.ctx.reads.of("ash").await, marking()).await;
        give_back();
        losing_access(&s.ctx, s.ctx.role_lock.lock().await, marking()).await;
        give_back();
        losing_access(&s.ctx, s.ctx.channel_lock.lock().await, marking()).await;
        assert_eq!(heard(&mut phone), None);
        assert_eq!(s.ctx.db.read_marker("ash", &Target::Channel(staff).key()).await.unwrap(), None);
        assert_eq!(s.ctx.db.read_state("ash", &[], &[staff]).await.unwrap()[0].read, 0);

        // The database is busy as the mentions are read.
        give_back();
        let mut busy: Vec<sqlx::pool::PoolConnection<sqlx::Sqlite>> = Vec::new();
        for _ in 0..s.ctx.db.pool.options().get_max_connections() {
            busy.push(s.ctx.db.pool.acquire().await.unwrap());
        }
        ash.received();
        losing_access(&s.ctx, busy, mentions(&s.ctx, ash.session(), 3, None, false)).await;
        match ash.received().pop() {
            Some(ServerMsg::Mentions { id: 3, messages, next: None }) if messages.is_empty() => {}
            other => panic!("{other:?}"),
        }
    }

    /// Starts `marking`, which has to wait for something the test holds.
    async fn started<T>(marking: &mut (impl Future<Output = T> + Unpin)) {
        assert!(tokio::time::timeout(Duration::from_millis(20), marking).await.is_err(), "it didn't wait");
    }

    /// How many transactions were stored since the write-ahead log was last emptied: each one's last
    /// frame says how big the database is after it.
    fn commits(server: &Server) -> usize {
        const PAGE: usize = 4096;
        let wal = std::fs::read(format!("{}-wal", server.path.display())).unwrap();
        wal.get(32..)
            .unwrap_or_default()
            .as_chunks::<{ 24 + PAGE }>()
            .0
            .iter()
            .filter(|frame| frame[4..8] != [0; 4])
            .count()
    }

    #[tokio::test]
    async fn what_many_read_at_once_is_written_together() {
        let s = server().await;
        let here = general(&s.ctx);
        let mut devices = Vec::new();
        for i in 0..20 {
            devices.push(Device::connect(&s.ctx, &format!("viewer-{i}"), false).await);
        }
        let id = post(&s.ctx, here, "misty", Pings::default()).await;
        sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)").execute(&s.ctx.db.pool).await.unwrap();
        assert_eq!(commits(&s), 0);

        let changing = s.ctx.role_lock.lock().await;
        let marking = devices.iter().map(|d| super::mark(&s.ctx, d.session(), vec![(here, id)]));
        let mut marking = Box::pin(futures_util::future::join_all(marking));
        started(&mut marking).await;
        drop(changing);
        assert!(marking.await.into_iter().all(|marked| marked.is_ok()));
        // One, and one more for each time some of them share a lock.
        let commits = commits(&s);
        assert!((1..=4).contains(&commits), "{commits} writes");
        for (i, device) in devices.iter_mut().enumerate() {
            assert_eq!(heard(device).unwrap()[0].read, id);
            assert_eq!(agreed(&s.ctx.db, &format!("viewer-{i}"), here).await, id);
        }
    }

    #[tokio::test]
    async fn those_written_together_dont_affect_each_other() {
        let s = server().await;
        let (staff, role) = role_channel(&s.ctx, "staff").await;
        let mut ash = Device::with_roles(&s.ctx, "ash", &[role]).await;
        let mut misty = Device::with_roles(&s.ctx, "misty", &[role]).await;
        let mut gone = Device::with_roles(&s.ctx, "gone", &[role]).await;
        let left = Device::with_roles(&s.ctx, "left", &[role]).await;
        let closed = Device::with_roles(&s.ctx, "closed", &[role]).await;
        let id = post(&s.ctx, staff, "brock", Pings::default()).await;
        for device in [&mut ash, &mut misty, &mut gone] {
            device.received();
        }

        let changing = s.ctx.role_lock.lock().await;
        let mark = |device: &Device| Box::pin(super::mark(&s.ctx, device.session(), vec![(staff, id)]));
        let (mut a, mut b, mut c) = (mark(&ash), mark(&misty), mark(&gone));
        let (mut d, mut e) = (mark(&left), mark(&closed));
        for marking in [&mut a, &mut b, &mut c, &mut d, &mut e] {
            started(marking).await;
        }
        // One can't see the channel any more, one is removed from the server, one disconnects, and
        // one's connection is dropped as it waits.
        s.ctx.hub.update_identity("ash", |u| u.roles.clear());
        sqlx::query("DELETE FROM users WHERE uid = 'gone'").execute(&s.ctx.db.pool).await.unwrap();
        s.ctx.hub.remove(left.session());
        drop(e);
        drop(changing);
        for marked in [a.await, b.await, c.await, d.await] {
            marked.unwrap();
        }
        assert_eq!(heard(&mut ash), Some(Vec::new()));
        assert_eq!(heard(&mut misty).unwrap()[0].read, id);
        assert_eq!(heard(&mut gone), Some(Vec::new()));
        for (uid, read) in [("ash", 0), ("misty", id), ("left", 0)] {
            assert_eq!(agreed(&s.ctx.db, uid, staff).await, read, "{uid}");
        }
        assert!(s.ctx.marks.waiting().is_empty());
    }

    /// Only that one is set off, and that the log can be opened for it: not that it reached the disk.
    #[tokio::test]
    async fn marking_sets_off_a_flush() {
        let s = server().await;
        let here = general(&s.ctx);
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        let id = post(&s.ctx, here, "misty", Pings::default()).await;
        let due = || s.ctx.db.reads_flush.due.load(Ordering::Acquire);
        assert!(!due());
        mark(&mut ash, here, id).await;
        assert!(due());
        s.ctx.db.reads_flush.now().await.unwrap();
    }

    #[tokio::test]
    async fn a_big_servers_marks_take_several_writes() {
        let marks = Marks::default();
        let add = |session, positions| {
            marks.add(Mark { session, channels: vec![(1, 1); positions], done: oneshot::channel().0 })
        };
        let next = || {
            let (next, more) = marks.next();
            (next.iter().map(|m| m.session).collect::<Vec<_>>(), more)
        };
        // Only the first has the writing started.
        assert!(add(1, BATCH - 1));
        // Even if it's too much, or nothing at all.
        assert!(![add(2, 1), add(3, 1), add(4, BATCH + 1), add(5, 0)].contains(&true));
        assert_eq!(
            [next(), next(), next(), next()],
            [(vec![1, 2], true), (vec![3], true), (vec![4], true), (vec![5], false)]
        );
        assert!(add(6, 1));

        // Nobody is left waiting.
        let s = server().await;
        let here = general(&s.ctx);
        let mut devices = Vec::new();
        for i in 0..2 * BATCH / MAX_CHANNELS + 1 {
            devices.push(Device::connect(&s.ctx, &format!("viewer-{i}"), false).await);
        }
        let id = post(&s.ctx, here, "misty", Pings::default()).await;
        let changing = s.ctx.role_lock.lock().await;
        let marking = devices.iter().map(|d| super::mark(&s.ctx, d.session(), vec![(here, id); MAX_CHANNELS]));
        let mut marking = Box::pin(futures_util::future::join_all(marking));
        started(&mut marking).await;
        drop(changing);
        let marked = tokio::time::timeout(Duration::from_secs(10), marking).await.expect("all answered");
        assert!(marked.into_iter().all(|marked| marked.is_ok()));
        for i in 0..devices.len() {
            assert_eq!(agreed(&s.ctx.db, &format!("viewer-{i}"), here).await, id);
        }
    }

    #[tokio::test]
    async fn catching_up_after_being_away() {
        let mut s = server().await;
        let here = general(&s.ctx);
        let before = post(&s.ctx, here, "misty", to("ash")).await;
        // A newcomer starts from now: the history isn't theirs to catch up on.
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        assert_eq!(of(&mut ash, here).await, (before, None, 0, 0));
        ash.disconnect();

        let first = post(&s.ctx, here, "misty", Pings::default()).await;
        // Your own messages, say from your phone, aren't news to you.
        post(&s.ctx, here, "ash", Pings::default()).await;
        let last = post(&s.ctx, here, "misty", to("ash")).await;
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        assert_eq!(of(&mut ash, here).await, (before, Some(first), 2, 1));

        // Read up to the first; that outlasts a restart, on any device.
        let reads = mark(&mut ash, here, first).await;
        assert_eq!((reads[0].read, reads[0].first_unread, reads[0].unread), (first, Some(last), 1));
        s.restart().await;
        let mut phone = Device::connect(&s.ctx, "ash", false).await;
        assert_eq!(of(&mut phone, here).await, (first, Some(last), 1, 1));
        assert_eq!(all(&mut phone).await[0].latest, last);

        // Someone who has no row (there's none to be connected without) has read nothing.
        assert!(s.ctx.db.read_state("nobody", &[], &[here]).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn positions_only_move_forward_and_reach_your_other_devices() {
        let s = server().await;
        let here = general(&s.ctx);
        let (mut pc, mut phone) =
            (Device::connect(&s.ctx, "ash", false).await, Device::connect(&s.ctx, "ash", false).await);
        let mut misty = Device::connect(&s.ctx, "misty", false).await;
        let ids = [
            post(&s.ctx, here, "misty", Pings::default()).await,
            post(&s.ctx, here, "misty", to("ash")).await,
            post(&s.ctx, here, "misty", Pings::default()).await,
        ];
        misty.received();

        assert_eq!(mark(&mut pc, here, ids[1]).await[0].unread, 1);
        let told = heard(&mut phone).expect("told");
        assert_eq!((told[0].read, told[0].unread, told[0].mentions), (ids[1], 1, 0));
        // It's nobody else's business.
        assert_eq!(heard(&mut misty), None);

        // A device that's behind hears where things are, and nothing moves for the others.
        assert_eq!(mark(&mut phone, here, ids[0]).await[0].read, ids[1]);
        assert_eq!(heard(&mut pc), None);
        assert_eq!(mark(&mut phone, here, ids[1]).await[0].read, ids[1]);
        assert_eq!(heard(&mut pc), None);

        // Past the end is the end: what's sent next is still unread.
        assert_eq!(mark(&mut phone, here, MessageId::MAX).await[0].read, ids[2]);
        assert_eq!(heard(&mut pc).unwrap()[0].read, ids[2]);
        assert_eq!(mark(&mut phone, here, -4).await[0].read, ids[2]);
        let next = post(&s.ctx, here, "misty", Pings::default()).await;
        assert_eq!(of(&mut pc, here).await, (ids[2], Some(next), 1, 0));
    }

    #[tokio::test]
    async fn marking_everything_read_takes_only_what_was_there() {
        let s = server().await;
        let (here, there) = (general(&s.ctx), channel(&s, "raids").await);
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        let a = post(&s.ctx, here, "misty", Pings::default()).await;
        let b = post(&s.ctx, there, "misty", to("ash")).await;
        // Sent as the button was pressed: not among what the client knew about.
        let late = post(&s.ctx, there, "misty", Pings::default()).await;
        ash.received();
        let channels = vec![(here, a), (there, b), (there, a), (999, b)];
        ash.send(ClientMsg::MarkRead { channels }).await;
        let mut reads = heard(&mut ash).unwrap();
        reads.sort_by_key(|r| r.channel);
        let got: Vec<_> = reads.iter().map(|r| (r.channel, r.read, r.unread, r.mentions)).collect();
        assert_eq!(got, [(here, a, 0, 0), (there, b, 1, 0)]);
        assert_eq!(reads[1].first_unread, Some(late));
        ash.send(ClientMsg::MarkRead { channels: Vec::new() }).await;
        assert_eq!(heard(&mut ash), Some(Vec::new()));
    }

    #[tokio::test]
    async fn what_counts_as_a_mention() {
        let s = server().await;
        let here = general(&s.ctx);
        let role = s.ctx.db.create_role("Raiders", None, Permissions::NONE, false, true).await.unwrap();
        let mut ash = Device::with_roles(&s.ctx, "ash", &[role]).await;
        let mut misty = Device::connect(&s.ctx, "misty", false).await;
        s.ctx.db.upsert_user("ashley", &[0; 32], "ashley", 8).await.unwrap();

        let named = post(&s.ctx, here, "brock", to("ash")).await;
        let raiders = post(&s.ctx, here, "brock", Pings { roles: vec![role], ..Default::default() }).await;
        let everyone = post(&s.ctx, here, "brock", mass(MassMention::Everyone)).await;
        let reached = Pings { here: vec!["ash".into()], ..mass(MassMention::Here) };
        let reached = post(&s.ctx, here, "brock", reached).await;
        // Not these: someone whose id only starts the same, a role with more digits, `@here`
        // while away, their own.
        post(&s.ctx, here, "brock", to("ashley")).await;
        post(&s.ctx, here, "brock", Pings { roles: vec![role * 10], ..Default::default() }).await;
        post(&s.ctx, here, "brock", mass(MassMention::Here)).await;
        post(&s.ctx, here, "ash", mass(MassMention::Everyone)).await;

        assert_eq!(of(&mut ash, here).await.3, 4);
        assert_eq!(inbox(&mut ash, false).await, [reached, everyone, raiders, named]);
        // `ash`'s `@everyone` and brock's.
        assert_eq!(of(&mut misty, here).await.3, 2);

        // Without the role, its pings aren't theirs any more.
        s.ctx.db.set_member_role("ash", role, false).await.unwrap();
        s.ctx.hub.update_identity("ash", |u| u.roles.clear());
        assert_eq!(inbox(&mut ash, false).await, [reached, everyone, named]);

        // Reading takes them off the unread list, not off the whole one.
        mark(&mut ash, here, raiders).await;
        assert_eq!(inbox(&mut ash, true).await, [reached, everyone]);
        assert_eq!(inbox(&mut ash, false).await.len(), 3);
        // Deleting takes them off both.
        s.ctx.db.delete_message(here, reached).await.unwrap();
        assert_eq!(inbox(&mut ash, true).await, [everyone]);
        assert_eq!(of(&mut ash, here).await.3, 1);
    }

    #[tokio::test]
    async fn here_reaches_whoever_is_connected_and_can_see_it() {
        let s = server().await;
        let (here, staff) = (general(&s.ctx), channel(&s, "staff").await);
        deny_view(&s.ctx, staff).await;
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        // Away when it's sent.
        Device::connect(&s.ctx, "misty", false).await.disconnect();
        let say = |channel| ClientMsg::SendText {
            channel,
            body: "@here now".into(),
            pings: Vec::new(),
            role_pings: Vec::new(),
            reply_to: None,
            attachments: Vec::new(),
        };
        admin.send(say(staff)).await;
        admin.send(say(here)).await;
        assert_eq!(of(&mut ash, here).await.3, 1);
        assert_eq!(inbox(&mut ash, false).await.len(), 1);
        // Nobody's looked up for a message that isn't one.
        assert_eq!(super::here(&s.ctx, here, "admin", Some(MassMention::Here)), ["ash"]);
        for mass in [None, Some(MassMention::Everyone)] {
            assert!(super::here(&s.ctx, here, "admin", mass).is_empty());
        }
        assert_eq!(of(&mut admin, here).await.3, 0);
        let mut misty = Device::connect(&s.ctx, "misty", false).await;
        let (_, first, unread, mentions) = of(&mut misty, here).await;
        assert!(first.is_some());
        assert_eq!((unread, mentions), (1, 0));
        // Seeing the channel later doesn't make it have reached them.
        let kept: Vec<(String,)> =
            sqlx::query_as("SELECT uid FROM here_pings").fetch_all(&s.ctx.db.pool).await.unwrap();
        assert_eq!(kept, [("ash".to_owned(),)]);
        // Gone with the message.
        for message in s.ctx.db.history(here).await.unwrap() {
            s.ctx.db.delete_message(here, message.id).await.unwrap();
        }
        let (left,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM here_pings").fetch_one(&s.ctx.db.pool).await.unwrap();
        assert_eq!(left, 0);
    }

    #[tokio::test]
    async fn hidden_channels_give_nothing_away() {
        let s = server().await;
        let (here, staff) = (general(&s.ctx), channel(&s, "staff").await);
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        let mut phone = Device::connect(&s.ctx, "ash", false).await;
        let secret = post(&s.ctx, staff, "brock", to("ash")).await;
        let open = post(&s.ctx, here, "brock", to("ash")).await;
        assert_eq!(inbox(&mut ash, true).await, [open, secret]);

        deny_view(&s.ctx, staff).await;
        assert!(all(&mut ash).await.iter().all(|r| r.channel != staff));
        for unread_only in [true, false] {
            assert_eq!(inbox(&mut ash, unread_only).await, [open]);
        }
        // Marking it says no more than marking one that doesn't exist, and does as little.
        phone.received();
        assert_eq!(mark(&mut ash, staff, secret).await, []);
        assert_eq!(mark(&mut ash, 999, secret).await, []);
        assert_eq!(heard(&mut phone), None);
        assert_eq!(s.ctx.db.read_marker("ash", &Target::Channel(staff).key()).await.unwrap(), None);
    }

    #[tokio::test]
    async fn counts_stop_and_mentions_come_in_pages() {
        let s = server().await;
        let here = general(&s.ctx);
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        let mut ids = Vec::new();
        for _ in 0..MAX_COUNT + 5 {
            ids.push(post(&s.ctx, here, "misty", to("ash")).await);
        }
        assert_eq!(of(&mut ash, here).await.1, Some(ids[0]));
        let (_, _, unread, mentions) = of(&mut ash, here).await;
        assert_eq!((unread, mentions), (MAX_COUNT, MAX_COUNT));

        ids.reverse();
        let (mut got, mut before) = (Vec::new(), None);
        loop {
            let (page, next) = page(&mut ash, before, true).await;
            assert!(page.len() <= MENTIONS_PAGE);
            got.extend(page);
            before = next;
            if next.is_none() {
                break;
            }
        }
        assert_eq!(got, ids);

        // A look that stops early says where to go on, even with nothing to show for it.
        let channels = [(here, 0)];
        let look = |before, scan| s.ctx.db.mentions("misty", &[], &channels, before, scan);
        assert_eq!(look(None, 10).await.unwrap(), (Vec::new(), Some(ids[9])));
        assert_eq!(look(Some(ids[100]), 10).await.unwrap(), (Vec::new(), None));
    }

    #[tokio::test]
    async fn a_new_message_is_never_read_already() {
        let s = server().await;
        let here = general(&s.ctx);
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        // An IRC client marked it read up to now, and since then the clock was set back.
        let ahead = crate::db::now_ms() + 60_000;
        s.ctx.db.set_read_marker("ash", &Target::Channel(here).key(), ahead).await.unwrap();
        let id = post(&s.ctx, here, "misty", Pings::default()).await;
        let (_, first, unread, _) = of(&mut ash, here).await;
        assert_eq!((first, unread), (Some(id), 1));
        // Only in that channel.
        let there = channel(&s, "raids").await;
        let other = post(&s.ctx, there, "misty", Pings::default()).await;
        let (ms,): (i64,) = sqlx::query_as("SELECT sent_ms FROM messages WHERE id = ?")
            .bind(other)
            .fetch_one(&s.ctx.db.pool)
            .await
            .unwrap();
        assert!(ms < ahead);
    }

    /// Where `uid` is in `channel`, by message, having checked that its IRC marker says the same.
    async fn agreed(db: &Db, uid: &str, channel: ChannelId) -> MessageId {
        let read = db.read_state(uid, &[], &[channel]).await.unwrap()[0].read;
        let marker = db.read_marker(uid, &Target::Channel(channel).key()).await.unwrap();
        let (by_time,): (Option<MessageId>,) =
            sqlx::query_as("SELECT MAX(id) FROM messages WHERE channel_id = ? AND sent_ms <= ?")
                .bind(channel)
                .bind(marker)
                .fetch_one(&db.pool)
                .await
                .unwrap();
        assert_eq!(by_time.unwrap_or(0), read, "{uid} is at {marker:?} on IRC");
        read
    }

    #[tokio::test]
    async fn newcomers_start_at_the_same_place_on_irc() {
        let s = server().await;
        let (here, empty) = (general(&s.ctx), channel(&s, "empty").await);
        let last = post(&s.ctx, here, "misty", Pings::default()).await;
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        assert_eq!(agreed(&s.ctx.db, "ash", here).await, last);
        let marker = s.ctx.db.read_marker("ash", &Target::Channel(here).key()).await.unwrap();
        assert_eq!(marker, s.ctx.db.message_ms(here, last).await.unwrap());
        assert_eq!(s.ctx.db.read_marker("ash", &Target::Channel(empty).key()).await.unwrap(), None);
        assert_eq!(agreed(&s.ctx.db, "ash", empty).await, 0);
        let next = post(&s.ctx, here, "misty", Pings::default()).await;
        assert_eq!(agreed(&s.ctx.db, "ash", here).await, last);
        mark(&mut ash, here, next).await;
        assert_eq!(agreed(&s.ctx.db, "ash", here).await, next);
    }

    /// Updating a server keeps what people said they had read over IRC, and doesn't tell the others
    /// that its whole history is unread.
    #[tokio::test]
    async fn an_updated_server_goes_on_from_where_everyone_was() {
        let mut raw = [0u8; 8];
        getrandom::fill(&mut raw).unwrap();
        let path = std::env::temp_dir().join(format!("fireside-reads-{}.db", u64::from_le_bytes(raw)));
        let mut before = crate::migrations::all();
        before.migrations = before.migrations.iter().filter(|m| m.version < 24).cloned().collect::<Vec<_>>().into();
        let options = sqlx::sqlite::SqliteConnectOptions::new().filename(&path).create_if_missing(true);
        let pool = sqlx::SqlitePool::connect_with(options).await.unwrap();
        before.run(&pool).await.unwrap();
        // Who, their marker in each channel, and the message that is: 3 and 6 were deleted.
        let people: [(&str, Option<i64>, MessageId); 7] = [
            ("middle", Some(2_000), 2),
            ("between", Some(2_100), 2),
            ("end", Some(5_000), 5),
            ("early", Some(500), 0),
            ("none", None, 5),
            ("deleted", Some(3_000), 2),
            ("last-deleted", Some(6_000), 5),
        ];
        // The other channel has nothing in it.
        for sql in [
            "INSERT INTO channels (id, name, kind, position) VALUES (7, 'old', 'text', 9), (8, 'empty', 'text', 10)",
            "INSERT INTO messages (id, channel_id, author_uid, author_nickname, body, sent_at, sent_ms, pings)
             SELECT value, 7, 'misty', 'misty', 'hi', value, value * 1000, 'none' FROM json_each('[1,2,3,4,5,6]')",
            "DELETE FROM messages WHERE id IN (3, 6)",
        ] {
            sqlx::query(sql).execute(&pool).await.unwrap();
        }
        for (uid, marker, _) in people {
            sqlx::query(
                "INSERT INTO users (uid, public_key, nickname, first_seen, last_seen, security_level, joined_via)
                 VALUES (?1, x'00', ?1, 1, 1, 8, 'invite')",
            )
            .bind(uid)
            .execute(&pool)
            .await
            .unwrap();
            for target in marker.iter().flat_map(|_| ["c:7", "c:8"]) {
                sqlx::query("INSERT INTO read_markers (uid, target, read_ms) VALUES (?, ?, ?)")
                    .bind(uid)
                    .bind(target)
                    .bind(marker)
                    .execute(&pool)
                    .await
                    .unwrap();
            }
        }
        pool.close().await;

        let db = Db::open(&path).await.unwrap();
        for (uid, marker, read) in people {
            assert_eq!(agreed(&db, uid, 7).await, read, "{uid}");
            assert_eq!(agreed(&db, uid, 8).await, 0, "{uid}");
            assert_eq!(db.read_marker(uid, "c:7").await.unwrap(), marker.or(Some(5_000)), "{uid}");
            assert_eq!(db.read_marker(uid, "c:8").await.unwrap(), marker, "{uid}");
        }
        let read = db.read_state("middle", &[], &[7]).await.unwrap().remove(0);
        assert_eq!((read.unread, read.first_unread), (2, Some(4)));
        let read = db.read_state("none", &[], &[7]).await.unwrap().remove(0);
        assert_eq!((read.unread, read.mentions, read.first_unread), (0, 0, None));
        // The old mentions are still there to look up.
        let old = db.mentions("none", &[], &[(7, 0)], None, SCAN).await.unwrap().0;
        assert_eq!(old, [(5, 7), (4, 7), (2, 7), (1, 7)]);

        // They still agree after each of them has moved, or tried to move back.
        let new = db.insert_message(7, "misty", "misty", "c", to("none"), None).await.unwrap().id;
        let ms = db.message_ms(7, new).await.unwrap().unwrap();
        for (uid, _, read) in people {
            assert_eq!(agreed(&db, uid, 7).await, read, "{uid}");
            db.mark_read(&[(uid, 7, 4)]).await.unwrap();
            assert_eq!(agreed(&db, uid, 7).await, read.max(4), "{uid}");
            db.set_read_marker(uid, "c:7", 4_500).await.unwrap();
            assert_eq!(agreed(&db, uid, 7).await, read.max(4), "{uid}");
        }
        for (uid, ..) in &people[..3] {
            db.set_read_marker(uid, "c:7", ms).await.unwrap();
        }
        for (uid, ..) in &people[3..] {
            db.mark_read(&[(uid, 7, new)]).await.unwrap();
        }
        for (uid, ..) in people {
            assert_eq!(agreed(&db, uid, 7).await, new, "{uid}");
        }
        db.close().await;
        for ext in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{ext}", path.display()));
        }
    }
}
