//! SQLite storage. One file per server, so self-hosters have no database to run.

use std::collections::HashMap;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use fireside_proto::reaction;
use fireside_proto::{
    AttachmentId, Category, CategoryId, Channel, ChannelId, ChannelKind, CustomEmoji, EVERYONE_ROLE, Hierarchy,
    ImageHash, JOIN_KEY_PREFIX, JoinMethod, KnownUser, MAX_PINS, MassMention, Member, MessageId, Original, Overwrite,
    Permissions, Pin, Presence, Reaction, Reply, Role, RoleColor, RoleIcon, RoleId, SoundId, TextMessage, UserProfile,
    VoiceCodec, VoiceSettings,
};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions, SqliteSynchronous};

/// How many recent messages `FetchHistory` returns.
pub const HISTORY_LIMIT: i64 = 50;
/// How many messages `FetchHistoryAround` returns on each side of the one asked for.
pub const AROUND: i64 = 25;

/// How [`Db::add_reaction`] went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reacting {
    Added,
    /// They had already reacted with that emoji.
    Already,
    /// The message doesn't have that emoji, and they may only join ones it has.
    NotThere,
    /// The message has [`reaction::MAX_KINDS`] other emoji.
    Full,
    NoMessage,
}
/// The group that privilege keys created on first run grant. Redeeming it gives the
/// highest-ranked role with `ADMINISTRATOR`.
pub const ADMIN_GROUP: &str = fireside_proto::ADMIN_GROUP;

type ChannelRow = (i64, String, String, i64, String, i64, String, Option<i64>, i64);
/// Select it with [`ROLES_QUERY`].
type RoleRow = (i64, String, Option<i64>, i64, i64, i64, i64, Option<i64>, Option<Vec<u8>>, Option<i64>);
/// id, author uid, author nickname, body, sent at, pings (space-separated UIDs), mass mention,
/// role pings (space-separated ids), edited at, [`PinColumns`], then [`ReplyColumns`]. Select it
/// with `message_columns!`.
type MessageRow = (
    i64,
    String,
    String,
    String,
    i64,
    String,
    Option<String>,
    String,
    Option<i64>,
    Option<i64>,
    Option<String>,
    Option<String>,
    Option<i64>,
    Option<String>,
    Option<String>,
    Option<String>,
);
/// What a message replies to: its id, then the original's author uid, nickname and body if it
/// still exists (from `LEFT JOIN messages o`, see `message_columns!`).
pub(crate) type ReplyColumns = (Option<i64>, Option<String>, Option<String>, Option<String>);
/// When a message was pinned, and the UID and nickname of who pinned it; all `None` if it isn't.
type PinColumns = (Option<i64>, Option<String>, Option<String>);

/// The columns of a [`MessageRow`], to follow `SELECT` and precede `FROM reply_join!()`.
macro_rules! message_columns {
    () => {
        "m.id, m.author_uid, m.author_nickname, m.body, m.sent_at, m.pings, m.mass_mention, m.role_pings, \
         m.edited_at, m.pinned_at, m.pinned_by_uid, m.pinned_by_nickname, m.reply_to, o.author_uid, \
         o.author_nickname, o.body"
    };
}

/// Joins each message `m` to the one it replies to, `o`, while that one exists in its channel.
macro_rules! reply_join {
    () => {
        "messages m LEFT JOIN messages o ON o.id = m.reply_to AND o.channel_id = m.channel_id"
    };
}
pub(crate) use reply_join;

/// The [`Reply`] for a message's [`ReplyColumns`].
pub(crate) fn reply_from((to, uid, nickname, body): ReplyColumns) -> Option<Reply> {
    let original = match (uid, nickname, body) {
        (Some(uid), Some(nickname), Some(body)) => Some(Original::of(&uid, &nickname, &body)),
        _ => None,
    };
    to.map(|to| Reply { to, original })
}

/// The [`Pin`] for a message's [`PinColumns`].
fn pin_from((at, by_uid, by_nickname): PinColumns) -> Option<Pin> {
    Some(Pin { at: at?, by_uid: by_uid?, by_nickname: by_nickname.unwrap_or_default() })
}

fn message_from_row(channel: ChannelId, row: MessageRow) -> TextMessage {
    let (
        id,
        author_uid,
        author_nickname,
        body,
        sent_at,
        pings,
        mass,
        role_pings,
        edited_at,
        pinned_at,
        pinned_by,
        pinned_by_nickname,
        to,
        o_uid,
        o_nick,
        o_body,
    ) = row;
    TextMessage {
        id,
        channel,
        author_uid,
        author_nickname,
        body,
        sent_at,
        pings: pings.split_whitespace().map(str::to_owned).collect(),
        mass: mass.as_deref().and_then(MassMention::from_word),
        role_pings: role_pings.split_whitespace().filter_map(|id| id.parse().ok()).collect(),
        reply: reply_from((to, o_uid, o_nick, o_body)),
        edited_at,
        pinned: pin_from((pinned_at, pinned_by, pinned_by_nickname)),
        reactions: Vec::new(),
        attachments: Vec::new(),
    }
}
/// uid, nickname, avatar, first_seen, last_seen, banned, security_level, joined_via, join_key,
/// join_group. Select it with [`MEMBER_COLUMNS`].
type MemberRow = (String, String, Option<Vec<u8>>, i64, i64, bool, i64, Option<String>, Option<String>, Option<String>);

/// The columns of a [`MemberRow`], to follow `SELECT`.
macro_rules! member_columns {
    () => {
        "uid, nickname, avatar, first_seen, last_seen, ban_reason IS NOT NULL, security_level, joined_via, \
         join_key, join_group"
    };
}

fn member_from_row(row: MemberRow, roles: Vec<RoleId>) -> Member {
    let (uid, nickname, avatar, first_seen, last_seen, banned, security_level, joined_via, join_key, join_group) = row;
    let avatar = avatar.and_then(|a| ImageHash::try_from(a.as_slice()).ok());
    let joined_via = match joined_via.as_deref() {
        Some("invite") => JoinMethod::Invite,
        Some("key") => {
            JoinMethod::PrivilegeKey { key: join_key.unwrap_or_default(), group: join_group.unwrap_or_default() }
        }
        _ => JoinMethod::Unknown,
    };
    let security_level = security_level.clamp(0, u8::MAX as i64) as u8;
    Member { uid, nickname, avatar, roles, first_seen, last_seen, banned, security_level, joined_via }
}

/// What [`Db::upsert_user`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Connected {
    /// The ban reason, if the identity is banned.
    pub ban: Option<String>,
    /// Their first ever connection (now, for a newcomer; never changed afterwards).
    pub first_seen: i64,
    /// True if this is their first connection, i.e. the row was just created.
    pub is_new: bool,
}

/// Every role, lowest position first.
const ROLES_QUERY: &str = "SELECT id, name, color, permissions, position, hoist, mentionable, icon_emoji, icon_image,
            color_end
     FROM roles ORDER BY position, id";

fn role_from_row(row: RoleRow) -> Role {
    let (id, name, color, permissions, position, hoist, mentionable, emoji, image, color_end) = row;
    let image = image.and_then(|hash| ImageHash::try_from(hash.as_slice()).ok());
    Role {
        id,
        name,
        color: color.map(|c| (c as u64 & 0xFF_FF_FF) as RoleColor),
        permissions: Permissions(permissions as u64),
        position: position as i32,
        hoist: hoist != 0,
        mentionable: mentionable != 0,
        icon: emoji.and_then(|id| id.try_into().ok()).map(RoleIcon::Emoji).or(image.map(RoleIcon::Image)),
        color_end: color_end.map(|c| c as RoleColor),
    }
}

/// A change for [`Db::admin_count`] to imagine already made. The default is no change.
#[derive(Debug, Clone, Copy, Default)]
pub struct Without<'a> {
    /// This role loses `ADMINISTRATOR` (or is deleted).
    pub role: Option<RoleId>,
    /// This (uid, role) grant is taken away.
    pub grant: Option<(&'a str, RoleId)>,
    /// This identity is banned.
    pub member: Option<&'a str>,
}

/// What redeeming a privilege key did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Redeemed {
    /// The group the key was minted for.
    pub group: String,
    /// The role it resolved to, if any. An unknown group grants nothing.
    pub role: Option<Role>,
}

/// The role a privilege key group stands for: [`ADMIN_GROUP`] is the highest-ranked role with
/// `ADMINISTRATOR`; otherwise a role with that name (case-insensitive, highest-ranked wins).
/// `roles` must be sorted by position.
fn resolve_group<'a>(roles: &'a [Role], group: &str) -> Option<&'a Role> {
    let group = group.trim();
    group.eq_ignore_ascii_case(ADMIN_GROUP).then(|| admin_key_role(roles, None)).flatten().or_else(|| {
        roles.iter().rev().filter(|r| !r.is_everyone()).find(|r| r.name.to_lowercase() == group.to_lowercase())
    })
}

/// The role with `ADMINISTRATOR` an [`ADMIN_GROUP`] key grants, if `without` weren't one. `roles`
/// must be sorted by position.
pub fn admin_key_role(roles: &[Role], without: Option<RoleId>) -> Option<&Role> {
    let admin = |r: &&Role| r.permissions.contains(Permissions::ADMINISTRATOR);
    roles.iter().rev().filter(|r| !r.is_everyone() && Some(r.id) != without).find(admin)
}

fn kind_from_sql(kind: &str) -> ChannelKind {
    if kind == "voice" { ChannelKind::Voice } else { ChannelKind::Text }
}

fn kind_to_sql(kind: ChannelKind) -> &'static str {
    match kind {
        ChannelKind::Text => "text",
        ChannelKind::Voice => "voice",
    }
}

fn codec_to_sql(codec: VoiceCodec) -> &'static str {
    match codec {
        VoiceCodec::OpusVoice => "opus_voice",
        VoiceCodec::OpusMusic => "opus_music",
    }
}

fn channel_from_row((id, name, kind, position, codec, bitrate, topic, category, slow_mode): ChannelRow) -> Channel {
    let kind = kind_from_sql(&kind);
    Channel {
        id,
        name,
        kind,
        position: position as i32,
        voice: VoiceSettings {
            codec: if codec == "opus_music" { VoiceCodec::OpusMusic } else { VoiceCodec::OpusVoice },
            bitrate: bitrate.clamp(0, u32::MAX as i64) as u32,
        }
        .clamped(),
        topic,
        category,
        slow_mode_secs: fireside_proto::slow_mode::clamp(slow_mode.clamp(0, u32::MAX as i64) as u32),
        overwrites: Vec::new(),
    }
}

/// Who a message pings, already checked against the sender's permissions.
#[derive(Debug, Default)]
pub struct Pings {
    /// Identities named in the message.
    pub people: Vec<String>,
    pub mass: Option<MassMention>,
    pub roles: Vec<RoleId>,
    /// Who an `@here` reaches (see [`crate::reads::here`]). Kept for a new message; an edit
    /// doesn't reach anyone again.
    pub here: Vec<String>,
}

#[derive(Clone)]
pub struct Db {
    /// A transaction that reads before it writes has to start with `BEGIN IMMEDIATE`. SQLite only
    /// waits for another write to finish at the start of one: after a read, it fails at once.
    pub(crate) pool: SqlitePool,
    /// For searches, which can run long (see [`crate::search`]).
    pub(crate) search: SqlitePool,
    /// For writing what people have read, and nothing else. It doesn't wait for the disk, so a
    /// power cut (not a restart or a crash of the server) can lose the last second or so of it (see
    /// [`crate::reads::Flush`]). What `pool` writes is always on the disk, with everything written
    /// before it.
    pub(crate) reads: SqlitePool,
    pub(crate) reads_flush: std::sync::Arc<crate::reads::Flush>,
}

pub fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// Unix time in milliseconds.
pub fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// Did the database cause `e`?
pub fn failed(e: &anyhow::Error) -> bool {
    e.chain().any(|cause| cause.is::<sqlx::Error>())
}

impl Db {
    pub async fn open(path: &Path) -> anyhow::Result<Self> {
        Self::open_with(path, true).await
    }

    /// The same, but never waiting for the disk. Tests write a lot and don't lose power.
    #[cfg(test)]
    pub(crate) async fn open_unflushed(path: &Path) -> anyhow::Result<Self> {
        Self::open_with(path, false).await
    }

    /// Closes every connection.
    #[cfg(test)]
    pub(crate) async fn close(self) {
        // The one that can write goes last, as the last to close empties the write-ahead log.
        for pool in [self.search, self.reads, self.pool] {
            pool.close().await;
        }
    }

    async fn open_with(path: &Path, flushed: bool) -> anyhow::Result<Self> {
        // SQLite would make one everyone can read. The -wal and -shm files get this one's mode.
        if !path.exists()
            && let Err(e) = crate::private::create(path)
            && e.kind() != std::io::ErrorKind::AlreadyExists
        {
            return Err(e).with_context(|| format!("creating {}", path.display()));
        }
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(if flushed { SqliteSynchronous::Full } else { SqliteSynchronous::Off })
            .foreign_keys(true);
        let pool = SqlitePoolOptions::new().max_connections(4).connect_with(options.clone()).await?;
        crate::migrations::all().run(&pool).await?;
        let options = options.synchronous(SqliteSynchronous::Normal);
        let options = if flushed { options } else { options.synchronous(SqliteSynchronous::Off) };
        let reads = SqlitePoolOptions::new().max_connections(1).connect_lazy_with(options);
        let reads_flush = std::sync::Arc::new(crate::reads::Flush::new(path));
        let db = Self { pool, search: crate::search::pool(path), reads, reads_flush };
        db.seed_channels().await?;
        Ok(db)
    }

    async fn seed_channels(&self) -> anyhow::Result<()> {
        let (count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM channels").fetch_one(&self.pool).await?;
        if count > 0 {
            return Ok(());
        }
        let text = self.create_category("Text channels").await?;
        let voice = self.create_category("Voice channels").await?;
        let defaults = [
            ("general", ChannelKind::Text),
            ("Lounge", ChannelKind::Voice),
            ("Gaming", ChannelKind::Voice),
            ("AFK", ChannelKind::Voice),
        ];
        for (name, kind) in defaults {
            let category = if kind == ChannelKind::Text { text } else { voice };
            self.create_channel(name, kind, Some(category)).await?;
        }
        Ok(())
    }

    pub async fn channels(&self) -> anyhow::Result<Vec<Channel>> {
        // One read, so the overrides match the channels.
        let mut tx = self.pool.begin().await?;
        let rows: Vec<ChannelRow> = sqlx::query_as(
            "SELECT id, name, kind, position, codec, bitrate, topic, category_id, slow_mode_secs FROM channels
                 ORDER BY category_id, position, id",
        )
        .fetch_all(&mut *tx)
        .await?;
        let overwrites: Vec<(i64, i64, i64, i64)> = sqlx::query_as(
            "SELECT channel_id, role_id, allow, deny FROM channel_overwrites ORDER BY channel_id, role_id",
        )
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        let mut channels: Vec<Channel> = rows.into_iter().map(channel_from_row).collect();
        for (channel, role, allow, deny) in overwrites {
            if let Some(c) = channels.iter_mut().find(|c| c.id == channel) {
                let o = Overwrite { role, allow: Permissions(allow as u64), deny: Permissions(deny as u64) };
                c.overwrites.push(o);
            }
        }
        Ok(channels)
    }

    pub async fn channel(&self, id: ChannelId) -> anyhow::Result<Option<Channel>> {
        let row: Option<ChannelRow> = sqlx::query_as(
            "SELECT id, name, kind, position, codec, bitrate, topic, category_id, slow_mode_secs FROM channels WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        let Some(mut channel) = row.map(channel_from_row) else { return Ok(None) };
        let overwrites: Vec<(i64, i64, i64)> =
            sqlx::query_as("SELECT role_id, allow, deny FROM channel_overwrites WHERE channel_id = ? ORDER BY role_id")
                .bind(id)
                .fetch_all(&self.pool)
                .await?;
        channel.overwrites = overwrites
            .into_iter()
            .map(|(role, allow, deny)| Overwrite {
                role,
                allow: Permissions(allow as u64),
                deny: Permissions(deny as u64),
            })
            .collect();
        Ok(Some(channel))
    }

    /// Sets `o.role`'s override in `channel`, or removes it when it overrides nothing. Only
    /// overridable bits are stored. False if the channel or role doesn't exist.
    pub async fn set_overwrite(&self, channel: ChannelId, o: Overwrite) -> anyhow::Result<bool> {
        let o = o.clean();
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let found: Option<(i64,)> =
            sqlx::query_as("SELECT 1 FROM channels WHERE id = ? AND EXISTS (SELECT 1 FROM roles WHERE id = ?)")
                .bind(channel)
                .bind(o.role)
                .fetch_optional(&mut *tx)
                .await?;
        if found.is_none() {
            return Ok(false);
        }
        if o.is_empty() {
            sqlx::query("DELETE FROM channel_overwrites WHERE channel_id = ? AND role_id = ?")
                .bind(channel)
                .bind(o.role)
                .execute(&mut *tx)
                .await?;
        } else {
            sqlx::query(
                "INSERT INTO channel_overwrites (channel_id, role_id, allow, deny) VALUES (?, ?, ?, ?)
                 ON CONFLICT (channel_id, role_id) DO UPDATE SET allow = excluded.allow, deny = excluded.deny",
            )
            .bind(channel)
            .bind(o.role)
            .bind(o.allow.0 as i64)
            .bind(o.deny.0 as i64)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(true)
    }

    pub async fn channel_kind(&self, id: ChannelId) -> anyhow::Result<Option<ChannelKind>> {
        Ok(self.channel(id).await?.map(|c| c.kind))
    }

    /// Adds a channel at the end of `category`. The caller checks the category exists.
    pub async fn create_channel(
        &self,
        name: &str,
        kind: ChannelKind,
        category: Option<CategoryId>,
    ) -> anyhow::Result<ChannelId> {
        let id = sqlx::query(
            "INSERT INTO channels (name, kind, category_id, position)
             VALUES (?, ?, ?, (SELECT COALESCE(MAX(position), -1) + 1 FROM channels WHERE category_id IS ?))",
        )
        .bind(name)
        .bind(kind_to_sql(kind))
        .bind(category)
        .bind(category)
        .execute(&self.pool)
        .await?
        .last_insert_rowid();
        Ok(id)
    }

    pub async fn update_channel(
        &self,
        id: ChannelId,
        name: &str,
        voice: VoiceSettings,
        topic: &str,
        slow_mode_secs: u32,
    ) -> anyhow::Result<bool> {
        let voice = voice.clamped();
        let done = sqlx::query(
            "UPDATE channels SET name = ?, codec = ?, bitrate = ?, topic = ?, slow_mode_secs = ? WHERE id = ?",
        )
        .bind(name)
        .bind(codec_to_sql(voice.codec))
        .bind(voice.bitrate as i64)
        .bind(topic)
        .bind(fireside_proto::slow_mode::clamp(slow_mode_secs) as i64)
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() > 0)
    }

    /// When `uid` last posted or ran a command in `channel` (Unix seconds), if ever.
    pub async fn last_message_at(&self, channel: ChannelId, uid: &str) -> anyhow::Result<Option<i64>> {
        let (at,): (Option<i64>,) = sqlx::query_as(
            "SELECT MAX(at) FROM (
                 SELECT * FROM (SELECT sent_at AS at FROM messages WHERE channel_id = ?1 AND author_uid = ?2
                                ORDER BY id DESC LIMIT 1)
                 UNION ALL SELECT at FROM last_commands WHERE channel_id = ?1 AND uid = ?2
             )",
        )
        .bind(channel)
        .bind(uid)
        .fetch_one(&self.pool)
        .await?;
        Ok(at)
    }

    /// Moves a channel to `index` among the channels of `category` (clamped to the end), and
    /// renumbers the positions there. The caller checks the category exists.
    pub async fn move_channel(
        &self,
        id: ChannelId,
        category: Option<CategoryId>,
        index: usize,
    ) -> anyhow::Result<bool> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let exists: Option<(i64,)> =
            sqlx::query_as("SELECT id FROM channels WHERE id = ?").bind(id).fetch_optional(&mut *tx).await?;
        if exists.is_none() {
            return Ok(false);
        }
        let mut order: Vec<i64> = sqlx::query_as::<_, (i64,)>(
            "SELECT id FROM channels WHERE category_id IS ? AND id != ? ORDER BY position, id",
        )
        .bind(category)
        .bind(id)
        .fetch_all(&mut *tx)
        .await?
        .into_iter()
        .map(|(id,)| id)
        .collect();
        order.insert(index.min(order.len()), id);
        sqlx::query("UPDATE channels SET category_id = ? WHERE id = ?")
            .bind(category)
            .bind(id)
            .execute(&mut *tx)
            .await?;
        for (position, channel) in order.iter().enumerate() {
            sqlx::query("UPDATE channels SET position = ? WHERE id = ?")
                .bind(position as i64)
                .bind(channel)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(true)
    }

    pub async fn categories(&self) -> anyhow::Result<Vec<Category>> {
        let rows: Vec<(i64, String, i64)> =
            sqlx::query_as("SELECT id, name, position FROM categories ORDER BY position, id")
                .fetch_all(&self.pool)
                .await?;
        Ok(rows.into_iter().map(|(id, name, position)| Category { id, name, position: position as i32 }).collect())
    }

    pub async fn category_exists(&self, id: CategoryId) -> anyhow::Result<bool> {
        let row: Option<(i64,)> =
            sqlx::query_as("SELECT id FROM categories WHERE id = ?").bind(id).fetch_optional(&self.pool).await?;
        Ok(row.is_some())
    }

    /// Adds a category after the last one.
    pub async fn create_category(&self, name: &str) -> anyhow::Result<CategoryId> {
        let id = sqlx::query(
            "INSERT INTO categories (name, position) VALUES (?, (SELECT COALESCE(MAX(position), -1) + 1 FROM categories))",
        )
        .bind(name)
        .execute(&self.pool)
        .await?
        .last_insert_rowid();
        Ok(id)
    }

    pub async fn rename_category(&self, id: CategoryId, name: &str) -> anyhow::Result<bool> {
        let done =
            sqlx::query("UPDATE categories SET name = ? WHERE id = ?").bind(name).bind(id).execute(&self.pool).await?;
        Ok(done.rows_affected() > 0)
    }

    /// Deletes a category. Its channels move to the end of the uncategorized ones, in order.
    pub async fn delete_category(&self, id: CategoryId) -> anyhow::Result<bool> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let (top,): (i64,) =
            sqlx::query_as("SELECT COALESCE(MAX(position), -1) + 1 FROM channels WHERE category_id IS NULL")
                .fetch_one(&mut *tx)
                .await?;
        sqlx::query("UPDATE channels SET category_id = NULL, position = position + ? WHERE category_id = ?")
            .bind(top)
            .bind(id)
            .execute(&mut *tx)
            .await?;
        let done = sqlx::query("DELETE FROM categories WHERE id = ?").bind(id).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(done.rows_affected() > 0)
    }

    /// Moves a category to `index` among the categories (clamped to the end).
    pub async fn move_category(&self, id: CategoryId, index: usize) -> anyhow::Result<bool> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let mut order: Vec<i64> = sqlx::query_as::<_, (i64,)>("SELECT id FROM categories ORDER BY position, id")
            .fetch_all(&mut *tx)
            .await?
            .into_iter()
            .map(|(id,)| id)
            .collect();
        let Some(from) = order.iter().position(|c| *c == id) else { return Ok(false) };
        order.remove(from);
        order.insert(index.min(order.len()), id);
        for (position, category) in order.iter().enumerate() {
            sqlx::query("UPDATE categories SET position = ? WHERE id = ?")
                .bind(position as i64)
                .bind(category)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(true)
    }

    pub async fn delete_channel(&self, id: ChannelId) -> anyhow::Result<bool> {
        let done = sqlx::query("DELETE FROM channels WHERE id = ?").bind(id).execute(&self.pool).await?;
        Ok(done.rows_affected() > 0)
    }

    pub async fn has_image(&self, hash: &ImageHash) -> anyhow::Result<bool> {
        let row: Option<(i64,)> =
            sqlx::query_as("SELECT 1 FROM images WHERE hash = ?").bind(&hash[..]).fetch_optional(&self.pool).await?;
        Ok(row.is_some())
    }

    pub async fn image(&self, hash: &ImageHash) -> anyhow::Result<Option<Vec<u8>>> {
        let row: Option<(Vec<u8>,)> = sqlx::query_as("SELECT bytes FROM images WHERE hash = ?")
            .bind(&hash[..])
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(|(b,)| b))
    }

    /// Stores image bytes under their hash. The caller validates them first.
    pub async fn put_image(&self, hash: &ImageHash, bytes: &[u8]) -> anyhow::Result<()> {
        sqlx::query("INSERT OR IGNORE INTO images (hash, bytes, created_at) VALUES (?, ?, ?)")
            .bind(&hash[..])
            .bind(bytes)
            .bind(now())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn set_avatar(&self, uid: &str, nickname: &str, avatar: Option<&ImageHash>) -> anyhow::Result<()> {
        sqlx::query("UPDATE users SET nickname = ?, avatar = ? WHERE uid = ?")
            .bind(nickname)
            .bind(avatar.map(|h| h.to_vec()))
            .bind(uid)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Replaces the bio, banner and links stored for `uid`. The caller cleans them first.
    pub async fn set_profile(&self, uid: &str, profile: &UserProfile) -> anyhow::Result<()> {
        let banner = profile.banner.map(|[r, g, b]| i64::from(u32::from_be_bytes([0, r, g, b])));
        let mut tx = self.pool.begin().await?;
        sqlx::query("UPDATE users SET bio = ?, banner = ? WHERE uid = ?")
            .bind(&profile.bio)
            .bind(banner)
            .bind(uid)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM user_links WHERE uid = ?").bind(uid).execute(&mut *tx).await?;
        for (position, link) in profile.links.iter().enumerate() {
            sqlx::query("INSERT INTO user_links (uid, position, label, url) VALUES (?, ?, ?, ?)")
                .bind(uid)
                .bind(position as i64)
                .bind(&link.label)
                .bind(&link.url)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// The status `uid` last picked. `Online` for someone the server doesn't know, or a value it
    /// doesn't recognise.
    pub async fn presence(&self, uid: &str) -> anyhow::Result<Presence> {
        let row: Option<(String,)> =
            sqlx::query_as("SELECT presence FROM users WHERE uid = ?").bind(uid).fetch_optional(&self.pool).await?;
        Ok(row.and_then(|(key,)| Presence::from_key(&key)).unwrap_or_default())
    }

    pub async fn set_presence(&self, uid: &str, presence: Presence) -> anyhow::Result<()> {
        sqlx::query("UPDATE users SET presence = ? WHERE uid = ?")
            .bind(presence.key())
            .bind(uid)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Stores `uid`'s server mute and deafen, so they outlast its connections and a restart.
    /// Nothing is kept for someone with neither.
    pub async fn set_server_voice(&self, uid: &str, mute: bool, deaf: bool) -> anyhow::Result<()> {
        let query = if mute || deaf {
            sqlx::query(
                "INSERT INTO server_mutes (uid, muted, deafened) VALUES (?1, ?2, ?3)
                 ON CONFLICT (uid) DO UPDATE SET muted = ?2, deafened = ?3",
            )
            .bind(uid)
            .bind(mute)
            .bind(deaf)
        } else {
            sqlx::query("DELETE FROM server_mutes WHERE uid = ?").bind(uid)
        };
        query.execute(&self.pool).await?;
        Ok(())
    }

    /// Everyone server muted or deafened, as `(uid, mute, deaf)`.
    pub async fn server_voices(&self) -> anyhow::Result<Vec<(String, bool, bool)>> {
        Ok(sqlx::query_as("SELECT uid, muted, deafened FROM server_mutes ORDER BY uid").fetch_all(&self.pool).await?)
    }

    /// The soundboard sound `uid` plays on joining voice, if they picked one.
    pub async fn entry_sound(&self, uid: &str) -> anyhow::Result<Option<SoundId>> {
        let row: Option<(Option<i64>,)> =
            sqlx::query_as("SELECT entry_sound FROM users WHERE uid = ?").bind(uid).fetch_optional(&self.pool).await?;
        Ok(row.and_then(|(id,)| id).and_then(|id| SoundId::try_from(id).ok()))
    }

    pub async fn set_entry_sound(&self, uid: &str, sound: Option<SoundId>) -> anyhow::Result<()> {
        sqlx::query("UPDATE users SET entry_sound = ? WHERE uid = ?")
            .bind(sound.map(i64::from))
            .bind(uid)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Remembers the security level an identity connected with, for [`Self::known_user`].
    pub async fn set_security_level(&self, uid: &str, level: u8) -> anyhow::Result<()> {
        sqlx::query("UPDATE users SET security_level = ? WHERE uid = ?")
            .bind(i64::from(level))
            .bind(uid)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// What this server remembers about `uid`: last nickname, picture, groups, security level and
    /// profile details. `None` if it has never connected. Ban reasons stay private.
    pub async fn known_user(&self, uid: &str) -> anyhow::Result<Option<KnownUser>> {
        type Row = (String, Option<Vec<u8>>, i64, String, Option<i64>, i64);
        let row: Option<Row> =
            sqlx::query_as("SELECT nickname, avatar, last_seen, bio, banner, security_level FROM users WHERE uid = ?")
                .bind(uid)
                .fetch_optional(&self.pool)
                .await?;
        let Some((nickname, avatar, last_seen, bio, banner, security_level)) = row else { return Ok(None) };
        let links: Vec<(String, String)> =
            sqlx::query_as("SELECT label, url FROM user_links WHERE uid = ? ORDER BY position")
                .bind(uid)
                .fetch_all(&self.pool)
                .await?;
        let banner = banner.map(|v| {
            let [_, r, g, b] = (v.clamp(0, 0xFF_FFFF) as u32).to_be_bytes();
            [r, g, b]
        });
        let links = links.into_iter().map(|(label, url)| fireside_proto::ProfileLink { label, url }).collect();
        Ok(Some(KnownUser {
            uid: uid.to_owned(),
            nickname,
            avatar: avatar.and_then(|a| ImageHash::try_from(a.as_slice()).ok()),
            roles: self.member_roles(uid).await?,
            security_level: security_level.clamp(0, 255) as u8,
            profile: UserProfile { bio, banner, links },
            last_seen,
        }))
    }

    /// Why the identity is banned (empty if nobody said), or `None` if it isn't.
    pub async fn ban_reason(&self, uid: &str) -> anyhow::Result<Option<String>> {
        let row: Option<(Option<String>,)> =
            sqlx::query_as("SELECT ban_reason FROM users WHERE uid = ?").bind(uid).fetch_optional(&self.pool).await?;
        Ok(row.and_then(|(ban,)| ban))
    }

    /// Records a connection: nickname, last seen and security level. A newcomer's row starts
    /// out as joined by invite; see [`Self::record_join_key`]. Someone banned stays as they were,
    /// so knocking with another nickname doesn't rename them in the ban list.
    pub async fn upsert_user(
        &self,
        uid: &str,
        public_key: &[u8],
        nickname: &str,
        security_level: u8,
    ) -> anyhow::Result<Connected> {
        let t = now();
        let mut tx = self.pool.begin().await?;
        let inserted = sqlx::query(
            "INSERT OR IGNORE INTO users
                 (uid, public_key, nickname, first_seen, last_seen, security_level, joined_via)
             VALUES (?, ?, ?, ?, ?, ?, 'invite')",
        )
        .bind(uid)
        .bind(public_key)
        .bind(nickname)
        .bind(t)
        .bind(t)
        .bind(security_level as i64)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if inserted == 0 {
            sqlx::query(
                "UPDATE users SET nickname = ?, last_seen = ?, security_level = ? WHERE uid = ? AND ban_reason IS NULL",
            )
            .bind(nickname)
            .bind(t)
            .bind(security_level as i64)
            .bind(uid)
            .execute(&mut *tx)
            .await?;
        } else {
            crate::reads::start(&mut tx, uid).await?;
        }
        let (ban, first_seen): (Option<String>, i64) =
            sqlx::query_as("SELECT ban_reason, first_seen FROM users WHERE uid = ?")
                .bind(uid)
                .fetch_one(&mut *tx)
                .await?;
        tx.commit().await?;
        Ok(Connected { ban, first_seen, is_new: inserted > 0 })
    }

    /// Records that `uid` first joined with privilege key `token` for `group`. Call only on
    /// their first connection ([`Connected::is_new`]); only the key's first
    /// [`JOIN_KEY_PREFIX`] characters are kept.
    pub async fn record_join_key(&self, uid: &str, token: &str, group: &str) -> anyhow::Result<()> {
        let key: String = token.trim().chars().take(JOIN_KEY_PREFIX).collect();
        sqlx::query("UPDATE users SET joined_via = 'key', join_key = ?, join_group = ? WHERE uid = ?")
            .bind(key)
            .bind(group)
            .bind(uid)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Who a prune of members unseen since `cutoff` (Unix seconds) would remove, for someone
    /// ranked `me`: unbanned, not in `exclude` (the pruner and whoever is online), ranked
    /// strictly below `me`, holding no roles unless `include_roles`, and never holding a role
    /// with `ADMINISTRATOR`, so a prune can't leave the server without an administrator.
    pub async fn prune_candidates(
        &self,
        cutoff: i64,
        include_roles: bool,
        me: &Hierarchy,
        roles: &[Role],
        exclude: &[String],
    ) -> anyhow::Result<Vec<String>> {
        let rows: Vec<(String,)> =
            sqlx::query_as("SELECT uid FROM users WHERE ban_reason IS NULL AND last_seen < ? ORDER BY uid")
                .bind(cutoff)
                .fetch_all(&self.pool)
                .await?;
        let mut out = Vec::new();
        for (uid,) in rows {
            if exclude.contains(&uid) {
                continue;
            }
            let held = self.member_roles(&uid).await?;
            let admin = roles.iter().any(|r| {
                !r.is_everyone() && held.contains(&r.id) && r.permissions.contains(Permissions::ADMINISTRATOR)
            });
            if (held.is_empty() || include_roles) && !admin && me.outranks_member(&Hierarchy::of(roles, &held)) {
                out.push(uid);
            }
        }
        Ok(out)
    }

    /// Deletes these members (their roles go with them; their messages stay), in one
    /// transaction. Skips anyone banned or seen since `cutoff`, so someone who connected after
    /// [`Self::prune_candidates`] stays. Keys they redeemed keep their `used_at` but lose
    /// `used_by`, which references the deleted row. Returns who was removed.
    pub async fn prune_members(&self, uids: &[String], cutoff: i64) -> anyhow::Result<Vec<String>> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        // Direct messages go with whoever sent them. Without this index, which only ever exists in
        // here, each member removed takes a look through all that are waiting.
        sqlx::query("CREATE INDEX pruned_senders ON direct_messages(sender_uid)").execute(&mut *tx).await?;
        let mut removed = Vec::new();
        for uid in uids {
            let gone: Option<(String,)> =
                sqlx::query_as("SELECT uid FROM users WHERE uid = ? AND ban_reason IS NULL AND last_seen < ?")
                    .bind(uid)
                    .bind(cutoff)
                    .fetch_optional(&mut *tx)
                    .await?;
            if gone.is_none() {
                continue;
            }
            sqlx::query("UPDATE privilege_keys SET used_by = NULL WHERE used_by = ?")
                .bind(uid)
                .execute(&mut *tx)
                .await?;
            sqlx::query("DELETE FROM users WHERE uid = ?").bind(uid).execute(&mut *tx).await?;
            removed.push(uid.clone());
        }
        sqlx::query("DROP INDEX pruned_senders").execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(removed)
    }

    /// Every role, `@everyone` included, lowest position first (so `@everyone` is first).
    pub async fn roles(&self) -> anyhow::Result<Vec<Role>> {
        let rows: Vec<RoleRow> = sqlx::query_as(ROLES_QUERY).fetch_all(&self.pool).await?;
        Ok(rows.into_iter().map(role_from_row).collect())
    }

    /// Adds a role at position 1, just above `@everyone`, shifting the others up.
    pub async fn create_role(
        &self,
        name: &str,
        color: Option<RoleColor>,
        permissions: Permissions,
        hoist: bool,
        mentionable: bool,
    ) -> anyhow::Result<RoleId> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("UPDATE roles SET position = position + 1 WHERE id != ?")
            .bind(EVERYONE_ROLE)
            .execute(&mut *tx)
            .await?;
        let id = sqlx::query(
            "INSERT INTO roles (name, color, permissions, position, hoist, mentionable) VALUES (?, ?, ?, 1, ?, ?)",
        )
        .bind(name)
        .bind(color.map(i64::from))
        .bind(permissions.0 as i64)
        .bind(hoist)
        .bind(mentionable)
        .execute(&mut *tx)
        .await?
        .last_insert_rowid();
        tx.commit().await?;
        Ok(id)
    }

    /// Makes the role with `role`'s id into it, all but its position.
    pub async fn update_role(&self, role: &Role) -> anyhow::Result<bool> {
        let (emoji, image) = match &role.icon {
            Some(RoleIcon::Emoji(id)) => (Some(i64::from(*id)), None),
            Some(RoleIcon::Image(hash)) => (None, Some(&hash[..])),
            None => (None, None),
        };
        let done = sqlx::query(
            "UPDATE roles SET name = ?, color = ?, permissions = ?, hoist = ?, mentionable = ?,
                              icon_emoji = ?, icon_image = ?, color_end = ?
             WHERE id = ?",
        )
        .bind(&role.name)
        .bind(role.color.map(i64::from))
        .bind(role.permissions.0 as i64)
        .bind(role.hoist)
        .bind(role.mentionable)
        .bind(emoji)
        .bind(image)
        .bind(role.color_end.map(i64::from))
        .bind(role.id)
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() > 0)
    }

    /// Deletes a role (never `@everyone`), takes it from everyone who had it, and closes the gap
    /// in positions.
    pub async fn delete_role(&self, id: RoleId) -> anyhow::Result<bool> {
        if id == EVERYONE_ROLE {
            return Ok(false);
        }
        let mut tx = self.pool.begin().await?;
        let done = sqlx::query("DELETE FROM roles WHERE id = ?").bind(id).execute(&mut *tx).await?;
        let order = Self::role_order(&mut tx).await?;
        Self::renumber_roles(&mut tx, &order).await?;
        tx.commit().await?;
        Ok(done.rows_affected() > 0)
    }

    /// Gives a role (never `@everyone`) `position`, clamped to 1..=n, and renumbers the others
    /// so positions stay 1..=n, unique and in their old order.
    pub async fn move_role(&self, id: RoleId, position: i32) -> anyhow::Result<bool> {
        if id == EVERYONE_ROLE {
            return Ok(false);
        }
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let mut order = Self::role_order(&mut tx).await?;
        let Some(from) = order.iter().position(|r| *r == id) else { return Ok(false) };
        order.remove(from);
        let at = (position.max(1) as usize - 1).min(order.len());
        order.insert(at, id);
        Self::renumber_roles(&mut tx, &order).await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Role ids other than `@everyone`, lowest first.
    async fn role_order(tx: &mut sqlx::SqliteConnection) -> anyhow::Result<Vec<RoleId>> {
        let rows: Vec<(i64,)> = sqlx::query_as("SELECT id FROM roles WHERE id != ? ORDER BY position, id")
            .bind(EVERYONE_ROLE)
            .fetch_all(&mut *tx)
            .await?;
        Ok(rows.into_iter().map(|(id,)| id).collect())
    }

    /// Sets positions 1..=n in `order`.
    async fn renumber_roles(tx: &mut sqlx::SqliteConnection, order: &[RoleId]) -> anyhow::Result<()> {
        for (i, role) in order.iter().enumerate() {
            sqlx::query("UPDATE roles SET position = ? WHERE id = ?")
                .bind(i as i64 + 1)
                .bind(role)
                .execute(&mut *tx)
                .await?;
        }
        Ok(())
    }

    /// Someone who has connected before, banned or not.
    pub async fn member(&self, uid: &str) -> anyhow::Result<Option<Member>> {
        let row: Option<MemberRow> = sqlx::query_as(concat!("SELECT ", member_columns!(), " FROM users WHERE uid = ?"))
            .bind(uid)
            .fetch_optional(&self.pool)
            .await?;
        let Some(row) = row else { return Ok(None) };
        let roles = self.member_roles(uid).await?;
        Ok(Some(member_from_row(row, roles)))
    }

    /// Up to `limit` unbanned members, most recently seen first.
    pub async fn members(&self, limit: usize) -> anyhow::Result<Vec<Member>> {
        let rows: Vec<MemberRow> = sqlx::query_as(concat!(
            "SELECT ",
            member_columns!(),
            " FROM users WHERE ban_reason IS NULL ORDER BY last_seen DESC, uid LIMIT ?"
        ))
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await?;
        let grants: Vec<(String, i64)> = sqlx::query_as(
            "SELECT m.uid, m.role_id FROM member_roles m JOIN users u ON u.uid = m.uid
             WHERE u.ban_reason IS NULL ORDER BY m.role_id",
        )
        .fetch_all(&self.pool)
        .await?;
        let mut roles: std::collections::HashMap<String, Vec<RoleId>> = std::collections::HashMap::new();
        for (uid, role) in grants {
            roles.entry(uid).or_default().push(role);
        }
        Ok(rows
            .into_iter()
            .map(|row| {
                let held = roles.remove(&row.0).unwrap_or_default();
                member_from_row(row, held)
            })
            .collect())
    }

    /// Marks `uid` as seen now, e.g. as they disconnect.
    pub async fn touch_user(&self, uid: &str) -> anyhow::Result<()> {
        sqlx::query("UPDATE users SET last_seen = ? WHERE uid = ?").bind(now()).bind(uid).execute(&self.pool).await?;
        Ok(())
    }

    /// The roles `uid` holds, not counting `@everyone`.
    pub async fn member_roles(&self, uid: &str) -> anyhow::Result<Vec<RoleId>> {
        let rows: Vec<(i64,)> = sqlx::query_as("SELECT role_id FROM member_roles WHERE uid = ? ORDER BY role_id")
            .bind(uid)
            .fetch_all(&self.pool)
            .await?;
        Ok(rows.into_iter().map(|(id,)| id).collect())
    }

    /// Gives or takes a role. Returns false if nothing changed (or the role is `@everyone`).
    pub async fn set_member_role(&self, uid: &str, role: RoleId, granted: bool) -> anyhow::Result<bool> {
        if role == EVERYONE_ROLE {
            return Ok(false);
        }
        let query = if granted {
            "INSERT OR IGNORE INTO member_roles (uid, role_id) VALUES (?, ?)"
        } else {
            "DELETE FROM member_roles WHERE uid = ? AND role_id = ?"
        };
        let mut tx = self.pool.begin().await?;
        let done = sqlx::query(query).bind(uid).bind(role).execute(&mut *tx).await?;
        crate::sign_in::store::forget_role(&mut tx, uid, role).await?;
        tx.commit().await?;
        Ok(done.rows_affected() > 0)
    }

    /// How many unbanned identities would hold `ADMINISTRATOR` after the change in `without`.
    /// With `@everyone` an administrator role, that's every unbanned identity.
    pub async fn admin_count(&self, without: Without<'_>) -> anyhow::Result<i64> {
        let admin = Permissions::ADMINISTRATOR.0 as i64;
        if without.role != Some(EVERYONE_ROLE) {
            let (everyone,): (i64,) = sqlx::query_as("SELECT permissions FROM roles WHERE id = ?")
                .bind(EVERYONE_ROLE)
                .fetch_one(&self.pool)
                .await?;
            if everyone & admin != 0 {
                let (n,): (i64,) =
                    sqlx::query_as("SELECT COUNT(*) FROM users WHERE ban_reason IS NULL AND uid IS NOT ?")
                        .bind(without.member)
                        .fetch_one(&self.pool)
                        .await?;
                return Ok(n);
            }
        }
        let (n,): (i64,) = sqlx::query_as(
            "SELECT COUNT(DISTINCT m.uid) FROM member_roles m
             JOIN roles r ON r.id = m.role_id
             JOIN users u ON u.uid = m.uid
             WHERE (r.permissions & ?) != 0 AND u.ban_reason IS NULL
               AND r.id IS NOT ? AND NOT (m.uid IS ? AND m.role_id IS ?) AND m.uid IS NOT ?",
        )
        .bind(admin)
        .bind(without.role)
        .bind(without.grant.map(|(uid, _)| uid))
        .bind(without.grant.map(|(_, role)| role))
        .bind(without.member)
        .fetch_one(&self.pool)
        .await?;
        Ok(n)
    }

    /// Of the unbanned identities holding `ADMINISTRATOR` (everyone, if `@everyone` does) other
    /// than `except`, the one whose security level at its latest connection is lowest: its
    /// nickname and that level. `None` if there's nobody else.
    pub async fn lowest_admin_level(&self, except: &str) -> anyhow::Result<Option<(String, u8)>> {
        let admin = Permissions::ADMINISTRATOR.0 as i64;
        let row: Option<(String, i64)> = sqlx::query_as(
            "SELECT u.nickname, u.security_level FROM users u
             WHERE u.ban_reason IS NULL AND u.uid != ?
               AND (((SELECT permissions FROM roles WHERE id = ?) & ?) != 0
                    OR EXISTS (SELECT 1 FROM member_roles m JOIN roles r ON r.id = m.role_id
                               WHERE m.uid = u.uid AND (r.permissions & ?) != 0))
             ORDER BY u.security_level, u.uid LIMIT 1",
        )
        .bind(except)
        .bind(EVERYONE_ROLE)
        .bind(admin)
        .bind(admin)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|(nickname, level)| (nickname, level.clamp(0, u8::MAX as i64) as u8)))
    }

    /// Redeems a one-time privilege key for `uid`, giving them the role its group stands for
    /// (see [`resolve_group`]). `None` if the key doesn't exist or was already used. A key whose
    /// group matches no role is still used up.
    pub async fn redeem_privilege_key(&self, token: &str, uid: &str) -> anyhow::Result<Option<Redeemed>> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let row: Option<(String,)> =
            sqlx::query_as("SELECT grp FROM privilege_keys WHERE token = ? AND used_at IS NULL")
                .bind(token.trim())
                .fetch_optional(&mut *tx)
                .await?;
        let Some((group,)) = row else { return Ok(None) };
        sqlx::query("UPDATE privilege_keys SET used_by = ?, used_at = ? WHERE token = ?")
            .bind(uid)
            .bind(now())
            .bind(token.trim())
            .execute(&mut *tx)
            .await?;
        let rows: Vec<RoleRow> = sqlx::query_as(ROLES_QUERY).fetch_all(&mut *tx).await?;
        let roles: Vec<Role> = rows.into_iter().map(role_from_row).collect();
        let role = resolve_group(&roles, &group).cloned();
        if let Some(role) = &role {
            sqlx::query("INSERT OR IGNORE INTO member_roles (uid, role_id) VALUES (?, ?)")
                .bind(uid)
                .bind(role.id)
                .execute(&mut *tx)
                .await?;
            crate::sign_in::store::forget_role(&mut tx, uid, role.id).await?;
        }
        tx.commit().await?;
        Ok(Some(Redeemed { group, role }))
    }

    /// The role a privilege key for `group` would grant right now.
    pub async fn role_for_group(&self, group: &str) -> anyhow::Result<Option<Role>> {
        Ok(resolve_group(&self.roles().await?, group).cloned())
    }

    pub async fn create_privilege_key(&self, grp: &str) -> anyhow::Result<String> {
        let mut raw = [0u8; 18];
        getrandom::fill(&mut raw).map_err(|e| anyhow::anyhow!("random: {e}"))?;
        let token = URL_SAFE_NO_PAD.encode(raw);
        sqlx::query("INSERT INTO privilege_keys (token, grp, created_at) VALUES (?, ?, ?)")
            .bind(&token)
            .bind(grp)
            .bind(now())
            .execute(&self.pool)
            .await?;
        Ok(token)
    }

    /// True when nobody (unbanned) holds a role with `ADMINISTRATOR` and no unused admin key
    /// exists, i.e. the server has never been claimed or its administrators are gone.
    pub async fn needs_admin_key(&self) -> anyhow::Result<bool> {
        let admins = self.admin_count(Without::default()).await?;
        let (keys,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM privilege_keys WHERE lower(trim(grp)) = ? AND used_at IS NULL")
                .bind(ADMIN_GROUP)
                .fetch_one(&self.pool)
                .await?;
        Ok(admins == 0 && keys == 0)
    }

    /// Stores a message. `reply` is what it answers, as [`Db::original`] found it.
    pub async fn insert_message(
        &self,
        channel: ChannelId,
        uid: &str,
        nickname: &str,
        body: &str,
        pings: Pings,
        reply: Option<Reply>,
    ) -> anyhow::Result<TextMessage> {
        let message = self.insert_message_with(channel, (uid, nickname), body, pings, reply, &[]).await?;
        message.context("a message without files was refused for its files")
    }

    /// As [`Db::insert_message`], with the files `uid` uploaded for it. `None`, and nothing
    /// stored, if any of them isn't there to use.
    pub async fn insert_message_with(
        &self,
        channel: ChannelId,
        author: (&str, &str),
        body: &str,
        pings: Pings,
        reply: Option<Reply>,
        files: &[AttachmentId],
    ) -> anyhow::Result<Option<TextMessage>> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let mut message = Self::store_message(&mut tx, channel, author, body, pings, reply).await?;
        if !crate::attachments::claim_for_message(&mut tx, files, author.0, channel, message.id).await? {
            return Ok(None);
        }
        tx.commit().await?;
        if !files.is_empty() {
            // Not `message.reply`: its preview counted the original's files already.
            let reply = message.reply.take();
            self.add_attachments([&mut message]).await?;
            message.reply = reply;
        }
        Ok(Some(message))
    }

    /// Stores a message without files, as part of `tx`.
    pub(crate) async fn store_message(
        tx: &mut sqlx::SqliteConnection,
        channel: ChannelId,
        (uid, nickname): (&str, &str),
        body: &str,
        pings: Pings,
        reply: Option<Reply>,
    ) -> anyhow::Result<TextMessage> {
        let Pings { people: pings, mass, roles: role_pings, here } = pings;
        // `sent_ms` is unique and increasing per channel (see migration 0008); `sent_at` is its
        // second. It's also after everyone's read markers for the channel: an IRC client may mark
        // it read up to this very millisecond, or the clock may have been set back since, and
        // nobody has read what hasn't been sent.
        let (id, sent_at): (i64, i64) = sqlx::query_as(
            "INSERT INTO messages
                 (channel_id, author_uid, author_nickname, body, sent_at, sent_ms, pings, mass_mention, role_pings,
                  reply_to)
             SELECT ?1, ?2, ?3, ?4, t / 1000, t, ?6, ?7, ?8, ?9 FROM (
                 SELECT MAX(?5, COALESCE((SELECT MAX(sent_ms) FROM messages WHERE channel_id = ?1), 0) + 1,
                     COALESCE((SELECT MAX(read_ms) FROM read_markers WHERE target = 'c:' || ?1), 0) + 1) AS t
             )
             RETURNING id, sent_at",
        )
        .bind(channel)
        .bind(uid)
        .bind(nickname)
        .bind(body)
        .bind(now_ms())
        .bind(pings.join(" "))
        .bind(mass.map(MassMention::word))
        .bind(role_pings.iter().map(i64::to_string).collect::<Vec<_>>().join(" "))
        .bind(reply.as_ref().map(|r| r.to))
        .fetch_one(&mut *tx)
        .await?;
        if mass == Some(MassMention::Here) && !here.is_empty() {
            sqlx::query(
                "INSERT INTO here_pings (message_id, uid)
                 SELECT ?, uid FROM users WHERE uid IN (SELECT value FROM json_each(?))",
            )
            .bind(id)
            .bind(serde_json::to_string(&here)?)
            .execute(&mut *tx)
            .await?;
        }
        Ok(TextMessage {
            id,
            channel,
            author_uid: uid.to_owned(),
            author_nickname: nickname.to_owned(),
            body: body.to_owned(),
            sent_at,
            pings,
            mass,
            role_pings,
            reply,
            edited_at: None,
            pinned: None,
            reactions: Vec::new(),
            attachments: Vec::new(),
        })
    }

    /// A preview of message `id` for a reply to it, if it exists and is in `channel`.
    pub async fn original(&self, channel: ChannelId, id: MessageId) -> anyhow::Result<Option<Original>> {
        let row: Option<(String, String, String)> =
            sqlx::query_as("SELECT author_uid, author_nickname, body FROM messages WHERE id = ? AND channel_id = ?")
                .bind(id)
                .bind(channel)
                .fetch_optional(&self.pool)
                .await?;
        let Some((uid, nickname, body)) = row else { return Ok(None) };
        let mut original = Original::of(&uid, &nickname, &body);
        let (files,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM attachments WHERE message_id = ?")
            .bind(id)
            .fetch_one(&self.pool)
            .await?;
        original.images = original.images.saturating_add(files as u8);
        Ok(Some(original))
    }

    /// Replaces the body (and pings) of message `id` if it's in `channel` and `uid` wrote it, and
    /// marks it edited now. The message as it is afterwards, or `None` if there's no such message
    /// of theirs.
    pub async fn edit_message(
        &self,
        channel: ChannelId,
        id: MessageId,
        uid: &str,
        body: &str,
        pings: Pings,
    ) -> anyhow::Result<Option<TextMessage>> {
        let Pings { people, mass, roles, here: _ } = pings;
        let edited = sqlx::query(
            "UPDATE messages SET body = ?, pings = ?, mass_mention = ?, role_pings = ?, edited_at = ?
             WHERE id = ? AND channel_id = ? AND author_uid = ?",
        )
        .bind(body)
        .bind(people.join(" "))
        .bind(mass.map(MassMention::word))
        .bind(roles.iter().map(i64::to_string).collect::<Vec<_>>().join(" "))
        .bind(now())
        .bind(id)
        .bind(channel)
        .bind(uid)
        .execute(&self.pool)
        .await?;
        if edited.rows_affected() == 0 {
            return Ok(None);
        }
        self.message(channel, id).await
    }

    /// Message `id`, if it's in `channel`.
    pub async fn message(&self, channel: ChannelId, id: MessageId) -> anyhow::Result<Option<TextMessage>> {
        let sql =
            concat!("SELECT ", message_columns!(), " FROM ", reply_join!(), " WHERE m.id = ? AND m.channel_id = ?");
        let row: Option<MessageRow> = sqlx::query_as(sql).bind(id).bind(channel).fetch_optional(&self.pool).await?;
        let mut message = row.map(|row| message_from_row(channel, row));
        self.add_attachments(&mut message).await?;
        Ok(message)
    }

    /// Those of `ids` that are still there, each in its channel, newest first.
    pub async fn messages(&self, ids: &[(MessageId, ChannelId)]) -> anyhow::Result<Vec<TextMessage>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        // CROSS JOIN keeps SQLite from starting with every message there is.
        let sql = concat!(
            "SELECT ",
            message_columns!(),
            " FROM json_each(?) CROSS JOIN ",
            reply_join!(),
            " WHERE m.id = json_extract(value, '$[0]') AND m.channel_id = json_extract(value, '$[1]')
              ORDER BY m.id DESC"
        );
        let rows: Vec<MessageRow> =
            sqlx::query_as(sql).bind(crate::reads::json_pairs(ids)).fetch_all(&self.pool).await?;
        let channels: HashMap<MessageId, ChannelId> = ids.iter().copied().collect();
        let mut messages: Vec<TextMessage> =
            rows.into_iter().map(|row| message_from_row(channels[&row.0], row)).collect();
        self.add_attachments(&mut messages).await?;
        Ok(messages)
    }

    /// Who wrote message `id`, if it exists and is in `channel`.
    pub async fn message_author(&self, channel: ChannelId, id: MessageId) -> anyhow::Result<Option<String>> {
        let row: Option<(String,)> = sqlx::query_as("SELECT author_uid FROM messages WHERE id = ? AND channel_id = ?")
            .bind(id)
            .bind(channel)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(|(uid,)| uid))
    }

    /// Deletes message `id` if it's in `channel`.
    pub async fn delete_message(&self, channel: ChannelId, id: MessageId) -> anyhow::Result<bool> {
        let done = sqlx::query("DELETE FROM messages WHERE id = ? AND channel_id = ?")
            .bind(id)
            .bind(channel)
            .execute(&self.pool)
            .await?;
        Ok(done.rows_affected() > 0)
    }

    /// Puts every message with a `:` in it through `rewrite`, in one transaction, and returns how
    /// many changed. For one-off conversions of what's stored.
    pub async fn rewrite_bodies(&self, rewrite: impl Fn(&str) -> String) -> anyhow::Result<u64> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let rows: Vec<(i64, String)> =
            sqlx::query_as("SELECT id, body FROM messages WHERE instr(body, ':') > 0").fetch_all(&mut *tx).await?;
        let mut changed = 0;
        for (id, body) in rows {
            let new = rewrite(&body);
            if new != body {
                sqlx::query("UPDATE messages SET body = ? WHERE id = ?").bind(new).bind(id).execute(&mut *tx).await?;
                changed += 1;
            }
        }
        tx.commit().await?;
        Ok(changed)
    }

    /// Pins message `id` in `channel` for `by` (UID and nickname), or unpins it (`None`). Pinning
    /// keeps an existing pin as it was, and stops at [`MAX_PINS`] in the channel. The message as
    /// it is afterwards if that changed it; `None` if it didn't, or there's no such message.
    pub async fn set_pinned(
        &self,
        channel: ChannelId,
        id: MessageId,
        by: Option<(&str, &str)>,
    ) -> anyhow::Result<Option<TextMessage>> {
        // One statement each, so two pins at once can't both take the last place.
        let done = match by {
            Some((uid, nickname)) => {
                sqlx::query(
                    "UPDATE messages SET pinned_at = ?, pinned_by_uid = ?, pinned_by_nickname = ?
                     WHERE id = ? AND channel_id = ? AND pinned_at IS NULL
                       AND (SELECT COUNT(*) FROM messages WHERE channel_id = ? AND pinned_at IS NOT NULL) < ?",
                )
                .bind(now())
                .bind(uid)
                .bind(nickname)
                .bind(id)
                .bind(channel)
                .bind(channel)
                .bind(MAX_PINS as i64)
                .execute(&self.pool)
                .await?
            }
            None => {
                sqlx::query(
                    "UPDATE messages SET pinned_at = NULL, pinned_by_uid = NULL, pinned_by_nickname = NULL
                     WHERE id = ? AND channel_id = ? AND pinned_at IS NOT NULL",
                )
                .bind(id)
                .bind(channel)
                .execute(&self.pool)
                .await?
            }
        };
        if done.rows_affected() == 0 {
            return Ok(None);
        }
        self.message(channel, id).await
    }

    /// How many messages are pinned in `channel`.
    pub async fn pin_count(&self, channel: ChannelId) -> anyhow::Result<usize> {
        let (n,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM messages WHERE channel_id = ? AND pinned_at IS NOT NULL")
                .bind(channel)
                .fetch_one(&self.pool)
                .await?;
        Ok(n as usize)
    }

    /// The messages pinned in `channel`, most recently pinned first.
    pub async fn pins(&self, channel: ChannelId) -> anyhow::Result<Vec<TextMessage>> {
        let sql = concat!(
            "SELECT ",
            message_columns!(),
            " FROM ",
            reply_join!(),
            " WHERE m.channel_id = ? AND m.pinned_at IS NOT NULL ORDER BY m.pinned_at DESC, m.id DESC LIMIT ?"
        );
        let rows: Vec<MessageRow> =
            sqlx::query_as(sql).bind(channel).bind(MAX_PINS as i64).fetch_all(&self.pool).await?;
        let mut messages: Vec<TextMessage> = rows.into_iter().map(|row| message_from_row(channel, row)).collect();
        self.add_attachments(&mut messages).await?;
        Ok(messages)
    }

    /// Records `uid`'s reaction to message `id` in `channel` under `key` (see [`crate::reactions`]),
    /// with `name` for one of the server's own. An emoji the message doesn't have yet is only
    /// added if `may_start`, and it doesn't have [`reaction::MAX_KINDS`] others.
    pub async fn add_reaction(
        &self,
        channel: ChannelId,
        id: MessageId,
        uid: &str,
        key: &str,
        name: Option<&str>,
        may_start: bool,
    ) -> anyhow::Result<Reacting> {
        // One statement, so two people adding new emoji at once can't both slip under the limit,
        // and nobody joins a reaction whose last person has just taken theirs back.
        let added = sqlx::query(
            "INSERT INTO reactions (message_id, uid, emoji, name)
             SELECT ?1, ?2, ?3, ?4
             WHERE EXISTS (SELECT 1 FROM messages WHERE id = ?1 AND channel_id = ?5)
               AND (EXISTS (SELECT 1 FROM reactions WHERE message_id = ?1 AND emoji = ?3)
                    OR (?7 AND (SELECT COUNT(DISTINCT emoji) FROM reactions WHERE message_id = ?1) < ?6))
             ON CONFLICT DO NOTHING",
        )
        .bind(id)
        .bind(uid)
        .bind(key)
        .bind(name)
        .bind(channel)
        .bind(reaction::MAX_KINDS as i64)
        .bind(may_start)
        .execute(&self.pool)
        .await?;
        if added.rows_affected() > 0 {
            return Ok(Reacting::Added);
        }
        if self.message_author(channel, id).await?.is_none() {
            return Ok(Reacting::NoMessage);
        }
        let already: Option<(i64,)> =
            sqlx::query_as("SELECT 1 FROM reactions WHERE message_id = ? AND emoji = ? AND uid = ?")
                .bind(id)
                .bind(key)
                .bind(uid)
                .fetch_optional(&self.pool)
                .await?;
        Ok(match already {
            Some(_) => Reacting::Already,
            None if may_start => Reacting::Full,
            None => Reacting::NotThere,
        })
    }

    /// Takes back `uid`'s reaction under `key` to message `id` in `channel`. The name it was stored
    /// with (`Some(None)` for a standard emoji), or `None` if there was no such reaction.
    pub async fn remove_reaction(
        &self,
        channel: ChannelId,
        id: MessageId,
        uid: &str,
        key: &str,
    ) -> anyhow::Result<Option<Option<String>>> {
        let row: Option<(Option<String>,)> = sqlx::query_as(
            "DELETE FROM reactions
             WHERE message_id = ?1 AND uid = ?2 AND emoji = ?3
               AND EXISTS (SELECT 1 FROM messages WHERE id = ?1 AND channel_id = ?4)
             RETURNING name",
        )
        .bind(id)
        .bind(uid)
        .bind(key)
        .bind(channel)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|(name,)| name))
    }

    /// Fills in the reactions of `messages` (in `channel`, oldest first) as `viewer` sees them:
    /// each emoji in the order it was first used, naming the first [`reaction::MAX_LISTED`] who
    /// used it, and `viewer` if they did. `list` is the server's emoji, for their names now.
    pub async fn add_reactions(
        &self,
        channel: ChannelId,
        messages: &mut [TextMessage],
        viewer: &str,
        list: &[CustomEmoji],
    ) -> anyhow::Result<()> {
        let (Some(first), Some(last)) = (messages.first().map(|m| m.id), messages.last().map(|m| m.id)) else {
            return Ok(());
        };
        // message, key, name it was first used under, uid, how many used it
        let rows: Vec<(i64, String, Option<String>, String, i64)> = sqlx::query_as(
            "SELECT message_id, emoji, name, uid, total FROM (
                 SELECT r.message_id, r.emoji, r.uid,
                        FIRST_VALUE(r.name) OVER w AS name,
                        ROW_NUMBER() OVER w AS n,
                        COUNT(*) OVER (PARTITION BY r.message_id, r.emoji) AS total,
                        MIN(r.id) OVER (PARTITION BY r.message_id, r.emoji) AS first
                 FROM reactions r JOIN messages m ON m.id = r.message_id
                 WHERE m.channel_id = ?1 AND r.message_id BETWEEN ?2 AND ?3
                 WINDOW w AS (PARTITION BY r.message_id, r.emoji ORDER BY r.id)
             )
             WHERE n <= ?4 OR uid = ?5
             ORDER BY message_id, first, n",
        )
        .bind(channel)
        .bind(first)
        .bind(last)
        .bind(reaction::MAX_LISTED as i64)
        .bind(viewer)
        .fetch_all(&self.pool)
        .await?;
        let mut rows = rows.into_iter().peekable();
        for m in messages.iter_mut() {
            m.reactions.clear();
            let mut current: Option<String> = None;
            while let Some((message, key, name, uid, total)) = rows.next_if(|r| r.0 <= m.id) {
                if message != m.id {
                    continue;
                }
                if current.as_ref() != Some(&key) {
                    let emoji = crate::reactions::emoji(&key, name.as_deref(), list);
                    let count = total.clamp(1, u32::MAX as i64) as u32;
                    m.reactions.push(Reaction { emoji, count, uids: Vec::new() });
                    current = Some(key);
                }
                m.reactions.last_mut().expect("pushed above").uids.push(uid);
            }
        }
        Ok(())
    }

    /// The most recent messages in a channel, oldest first.
    pub async fn history(&self, channel: ChannelId) -> anyhow::Result<Vec<TextMessage>> {
        self.history_page(channel, MessageId::MAX).await
    }

    /// Up to [`HISTORY_LIMIT`] messages just before `before` in a channel, oldest first.
    pub async fn history_page(&self, channel: ChannelId, before: MessageId) -> anyhow::Result<Vec<TextMessage>> {
        let sql = concat!(
            "SELECT ",
            message_columns!(),
            " FROM ",
            reply_join!(),
            " WHERE m.channel_id = ? AND m.id < ? ORDER BY m.id DESC LIMIT ?"
        );
        let mut rows: Vec<MessageRow> =
            sqlx::query_as(sql).bind(channel).bind(before).bind(HISTORY_LIMIT).fetch_all(&self.pool).await?;
        rows.reverse();
        let mut messages: Vec<TextMessage> = rows.into_iter().map(|row| message_from_row(channel, row)).collect();
        self.add_attachments(&mut messages).await?;
        Ok(messages)
    }

    /// Message `id` in a channel (if it's there) and up to [`AROUND`] on each side of it, oldest
    /// first, and whether that reaches the channel's oldest message and its newest.
    pub async fn history_around(
        &self,
        channel: ChannelId,
        id: MessageId,
    ) -> anyhow::Result<(Vec<TextMessage>, bool, bool)> {
        const { assert!(AROUND + 1 < HISTORY_LIMIT) };
        let mut messages = self.history_page(channel, id.saturating_add(1)).await?;
        let extra = messages.len().saturating_sub(AROUND as usize + 1);
        messages.drain(..extra);
        let sql = concat!(
            "SELECT ",
            message_columns!(),
            " FROM ",
            reply_join!(),
            " WHERE m.channel_id = ? AND m.id > ? ORDER BY m.id LIMIT ?"
        );
        // One more than wanted, to tell whether there is one.
        let mut after: Vec<MessageRow> =
            sqlx::query_as(sql).bind(channel).bind(id).bind(AROUND + 1).fetch_all(&self.pool).await?;
        let end = after.len() as i64 <= AROUND;
        after.truncate(AROUND as usize);
        let mut after: Vec<TextMessage> = after.into_iter().map(|row| message_from_row(channel, row)).collect();
        self.add_attachments(&mut after).await?;
        messages.extend(after);
        Ok((messages, extra == 0, end))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_db::TempDb;

    async fn open() -> (Db, TempDb) {
        TempDb::open().await
    }

    /// Channel names per category, in sidebar order.
    async fn layout(db: &Db) -> Vec<(Option<String>, Vec<String>)> {
        let channels = db.channels().await.unwrap();
        let mut out = vec![(None, Vec::new())];
        out.extend(db.categories().await.unwrap().into_iter().map(|c| (Some(c.name), Vec::new())));
        let ids: Vec<Option<CategoryId>> =
            std::iter::once(None).chain(db.categories().await.unwrap().iter().map(|c| Some(c.id))).collect();
        let mut sorted = channels;
        sorted.sort_by_key(|c| (c.position, c.id));
        for c in sorted {
            let at = ids.iter().position(|id| *id == c.category).unwrap();
            out[at].1.push(c.name);
        }
        out
    }

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[tokio::test]
    async fn only_what_was_read_doesnt_wait_for_the_disk() {
        let guard = TempDb::empty();
        let db = Db::open(guard.path()).await.unwrap();
        let (full, normal) = (2, 1);
        for (pool, expected) in [(&db.pool, full), (&db.reads, normal)] {
            let (synchronous,): (i64,) = sqlx::query_as("PRAGMA synchronous").fetch_one(pool).await.unwrap();
            assert_eq!(synchronous, expected);
        }
    }

    #[tokio::test]
    async fn new_servers_get_text_and_voice_categories() {
        let (db, _guard) = open().await;
        assert_eq!(
            layout(&db).await,
            vec![
                (None, vec![]),
                (Some("Text channels".into()), names(&["general"])),
                (Some("Voice channels".into()), names(&["Lounge", "Gaming", "AFK"])),
            ]
        );
    }

    #[tokio::test]
    async fn channels_move_within_and_between_categories() {
        let (db, _guard) = open().await;
        let cats = db.categories().await.unwrap();
        let (text, voice) = (cats[0].id, cats[1].id);
        let info = db.create_category("Info").await.unwrap();
        db.move_category(info, 0).await.unwrap();
        let rules = db.create_channel("rules", ChannelKind::Text, Some(info)).await.unwrap();
        let channels = db.channels().await.unwrap();
        let id = |name: &str| channels.iter().find(|c| c.name == name).unwrap().id;

        // Reorder inside a category, then move a voice channel into the text category.
        db.move_channel(id("AFK"), Some(voice), 0).await.unwrap();
        db.move_channel(id("Gaming"), Some(text), 99).await.unwrap();
        // And one above every category.
        db.move_channel(rules, None, 0).await.unwrap();
        assert_eq!(
            layout(&db).await,
            vec![
                (None, names(&["rules"])),
                (Some("Info".into()), vec![]),
                (Some("Text channels".into()), names(&["general", "Gaming"])),
                (Some("Voice channels".into()), names(&["AFK", "Lounge"])),
            ]
        );

        // Deleting a category keeps its channels, after the uncategorized ones.
        assert!(db.delete_category(voice).await.unwrap());
        assert_eq!(
            layout(&db).await,
            vec![
                (None, names(&["rules", "AFK", "Lounge"])),
                (Some("Info".into()), vec![]),
                (Some("Text channels".into()), names(&["general", "Gaming"])),
            ]
        );
        assert!(!db.move_channel(12345, None, 0).await.unwrap());
        assert!(!db.move_category(voice, 0).await.unwrap());
    }

    async fn add_user(db: &Db, uid: &str) {
        assert_eq!(db.upsert_user(uid, &[0; 32], uid, 8).await.unwrap().ban, None);
    }

    /// (name, position) lowest first, `@everyone` included.
    async fn ranks(db: &Db) -> Vec<(String, i32)> {
        db.roles().await.unwrap().into_iter().map(|r| (r.name, r.position)).collect()
    }

    fn ranked(list: &[(&str, i32)]) -> Vec<(String, i32)> {
        list.iter().map(|(n, p)| (n.to_string(), *p)).collect()
    }

    #[tokio::test]
    async fn new_servers_get_everyone_and_admin_roles() {
        let (db, _guard) = open().await;
        let roles = db.roles().await.unwrap();
        assert_eq!(roles.len(), 2);
        assert!(roles[0].is_everyone() && roles[0].position == 0);
        assert_eq!(roles[0].name, fireside_proto::EVERYONE_NAME);
        assert_eq!(roles[0].permissions, Permissions::DEFAULT_EVERYONE);
        assert_eq!((roles[1].name.as_str(), roles[1].position, roles[1].hoist), ("Admin", 1, true));
        assert_eq!(roles[1].permissions, Permissions::ADMINISTRATOR);
        assert!(roles[1].color.is_some());
        assert!(db.needs_admin_key().await.unwrap());
    }

    #[tokio::test]
    async fn old_admin_group_becomes_admin_role() {
        let guard = TempDb::empty();
        {
            let options = SqliteConnectOptions::new().filename(guard.path()).create_if_missing(true).foreign_keys(true);
            let pool = SqlitePool::connect_with(options).await.unwrap();
            crate::migrations::all().run_to(3, &pool).await.unwrap();
            for uid in ["alice", "bob"] {
                sqlx::query(
                    "INSERT INTO users (uid, public_key, nickname, first_seen, last_seen) VALUES (?, x'00', ?, 0, 0)",
                )
                .bind(uid)
                .bind(uid)
                .execute(&pool)
                .await
                .unwrap();
            }
            sqlx::query("INSERT INTO user_groups (uid, grp) VALUES ('alice', 'admin'), ('bob', 'friends')")
                .execute(&pool)
                .await
                .unwrap();
            pool.close().await;
        }
        let db = Db::open_unflushed(guard.path()).await.unwrap();
        assert_eq!(db.member_roles("alice").await.unwrap(), vec![1]);
        assert!(db.member_roles("bob").await.unwrap().is_empty());
        assert!(!db.needs_admin_key().await.unwrap());
    }

    #[tokio::test]
    async fn roles_keep_contiguous_positions() {
        let (db, _guard) = open().await;
        // Each new role goes in at 1, pushing the rest up.
        let a = db.create_role("A", None, Permissions::NONE, false, false).await.unwrap();
        let b = db.create_role("B", Some(0x123456), Permissions::KICK_MEMBERS, true, false).await.unwrap();
        let c = db.create_role("C", None, Permissions::NONE, false, false).await.unwrap();
        assert_eq!(ranks(&db).await, ranked(&[("@everyone", 0), ("C", 1), ("B", 2), ("A", 3), ("Admin", 4)]));

        // Moves clamp to 1..=n.
        assert!(db.move_role(c, 99).await.unwrap());
        assert_eq!(ranks(&db).await, ranked(&[("@everyone", 0), ("B", 1), ("A", 2), ("Admin", 3), ("C", 4)]));
        assert!(db.move_role(c, -5).await.unwrap());
        assert!(db.move_role(a, 3).await.unwrap());
        assert_eq!(ranks(&db).await, ranked(&[("@everyone", 0), ("C", 1), ("B", 2), ("A", 3), ("Admin", 4)]));
        assert!(!db.move_role(EVERYONE_ROLE, 3).await.unwrap());
        assert!(!db.move_role(9999, 1).await.unwrap());

        // Deleting closes the gap; @everyone can't go.
        assert!(db.delete_role(b).await.unwrap());
        assert_eq!(ranks(&db).await, ranked(&[("@everyone", 0), ("C", 1), ("A", 2), ("Admin", 3)]));
        assert!(!db.delete_role(EVERYONE_ROLE).await.unwrap());
        assert!(!db.delete_role(b).await.unwrap());

        // Updates keep the position.
        let mut changed = db.roles().await.unwrap().into_iter().find(|r| r.id == a).unwrap();
        changed.name = "A2".into();
        changed.color = Some(0xABCDEF);
        changed.permissions = Permissions::BAN_MEMBERS;
        (changed.hoist, changed.mentionable) = (true, true);
        assert!(db.update_role(&changed).await.unwrap());
        let a2 = db.roles().await.unwrap().into_iter().find(|r| r.id == a).unwrap();
        assert_eq!(
            (a2.name.as_str(), a2.color, a2.permissions, a2.position, a2.hoist, a2.mentionable),
            ("A2", Some(0xABCDEF), Permissions::BAN_MEMBERS, 2, true, true)
        );
    }

    #[tokio::test]
    async fn deleting_a_role_takes_it_from_members() {
        let (db, _guard) = open().await;
        add_user(&db, "alice").await;
        let mods = db.create_role("Mods", None, Permissions::KICK_MEMBERS, false, false).await.unwrap();
        assert!(db.set_member_role("alice", mods, true).await.unwrap());
        assert!(!db.set_member_role("alice", mods, true).await.unwrap());
        assert!(db.set_member_role("alice", 1, true).await.unwrap());
        assert!(!db.set_member_role("alice", EVERYONE_ROLE, true).await.unwrap());
        assert_eq!(db.member_roles("alice").await.unwrap(), vec![1, mods]);
        db.delete_role(mods).await.unwrap();
        assert_eq!(db.member_roles("alice").await.unwrap(), vec![1]);
        assert!(db.set_member_role("alice", 1, false).await.unwrap());
        assert!(db.member_roles("alice").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn admin_count_sees_what_a_change_would_leave() {
        let (db, _guard) = open().await;
        add_user(&db, "alice").await;
        add_user(&db, "bob").await;
        let owners = db.create_role("Owners", None, Permissions::ADMINISTRATOR, false, false).await.unwrap();
        db.set_member_role("alice", 1, true).await.unwrap();
        db.set_member_role("alice", owners, true).await.unwrap();
        let db = &db;
        let count = |without| async move { db.admin_count(without).await.unwrap() };
        let role = |role| Without { role: Some(role), ..Default::default() };
        assert_eq!(count(Without::default()).await, 1);
        assert_eq!(count(role(1)).await, 1);
        assert_eq!(count(Without { role: Some(owners), grant: Some(("alice", 1)), member: None }).await, 0);
        assert_eq!(count(Without { member: Some("alice"), ..Default::default() }).await, 0);
        db.set_member_role("bob", 1, true).await.unwrap();
        assert_eq!(count(Without { grant: Some(("alice", 1)), ..Default::default() }).await, 2);
        assert_eq!(count(Without { member: Some("alice"), ..Default::default() }).await, 1);
        assert_eq!(count(role(1)).await, 1);
        // Banned identities don't count.
        db.ban("alice", "x").await.unwrap();
        assert_eq!(count(role(1)).await, 0);
        // An administrator @everyone makes everyone unbanned an administrator.
        let everyone = db.roles().await.unwrap().remove(0);
        db.update_role(&Role { permissions: Permissions::ADMINISTRATOR, ..everyone }).await.unwrap();
        assert_eq!(count(Without { role: Some(1), grant: Some(("bob", 1)), member: None }).await, 1);
        assert_eq!(count(Without { member: Some("bob"), ..Default::default() }).await, 0);
        assert_eq!(count(role(EVERYONE_ROLE)).await, 1);
    }

    #[tokio::test]
    async fn lowest_admin_level_is_the_weakest_other_administrator() {
        let (db, _guard) = open().await;
        for (uid, level) in [("alice", 30), ("bob", 12), ("carol", 20), ("dave", 9)] {
            db.upsert_user(uid, &[0; 32], uid, level).await.unwrap();
        }
        let lowest = |except: &'static str| {
            let db = &db;
            async move { db.lowest_admin_level(except).await.unwrap() }
        };
        // Nobody holds it yet.
        assert_eq!(lowest("alice").await, None);
        for uid in ["alice", "bob", "carol"] {
            db.set_member_role(uid, 1, true).await.unwrap();
        }
        // Only administrators count (dave isn't one), and not the one asking.
        assert_eq!(lowest("alice").await, Some(("bob".into(), 12)));
        assert_eq!(lowest("bob").await, Some(("carol".into(), 20)));
        // A banned one can't come back anyway.
        db.ban("bob", "x").await.unwrap();
        assert_eq!(lowest("alice").await, Some(("carol".into(), 20)));
        // With an administrator @everyone, that's everyone who isn't banned.
        let everyone = db.roles().await.unwrap().remove(0);
        db.update_role(&Role { permissions: Permissions::ADMINISTRATOR, ..everyone }).await.unwrap();
        assert_eq!(lowest("alice").await, Some(("dave".into(), 9)));
    }

    #[tokio::test]
    async fn privilege_keys_grant_roles() {
        let (db, _guard) = open().await;
        for uid in ["alice", "bob", "carol"] {
            add_user(&db, uid).await;
        }
        let admin_key = db.create_privilege_key(ADMIN_GROUP).await.unwrap();
        assert!(!db.needs_admin_key().await.unwrap());
        let redeemed = db.redeem_privilege_key(&admin_key, "alice").await.unwrap().unwrap();
        assert_eq!((redeemed.group.as_str(), redeemed.role.map(|r| r.id)), (ADMIN_GROUP, Some(1)));
        assert_eq!(db.member_roles("alice").await.unwrap(), vec![1]);
        assert!(db.redeem_privilege_key(&admin_key, "bob").await.unwrap().is_none());
        assert!(!db.needs_admin_key().await.unwrap());

        // A higher administrator role wins for "admin"; other groups match role names.
        let owners = db.create_role("Owners", None, Permissions::ADMINISTRATOR, false, false).await.unwrap();
        db.move_role(owners, 99).await.unwrap();
        let vip = db.create_role("VIP", None, Permissions::NONE, false, false).await.unwrap();
        assert_eq!(db.role_for_group("admin").await.unwrap().map(|r| r.id), Some(owners));
        let key = db.create_privilege_key("vip").await.unwrap();
        assert_eq!(db.redeem_privilege_key(&key, "bob").await.unwrap().unwrap().role.map(|r| r.id), Some(vip));
        assert_eq!(db.member_roles("bob").await.unwrap(), vec![vip]);

        // Unknown groups use up the key and grant nothing.
        let key = db.create_privilege_key("nobody").await.unwrap();
        assert_eq!(db.redeem_privilege_key(&key, "carol").await.unwrap().unwrap().role, None);
        assert!(db.member_roles("carol").await.unwrap().is_empty());
        assert!(db.redeem_privilege_key(&key, "carol").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn changes_that_read_first_wait_for_another_write() {
        let (db, _guard) = open().await;
        for uid in ["alice", "old"] {
            add_user(&db, uid).await;
        }
        let general = db.channels().await.unwrap().iter().find(|c| c.name == "general").unwrap().id;
        let categories = db.categories().await.unwrap();
        let mods = db.create_role("Mods", None, Permissions::NONE, false, false).await.unwrap();
        let key = db.create_privilege_key("mods").await.unwrap();
        let hidden = Overwrite { role: EVERYONE_ROLE, allow: Permissions::NONE, deny: Permissions::VIEW_CHANNELS };
        let old = ["old".to_owned()];
        let account = crate::sign_in::oidc::Account {
            sub: "1".into(),
            name: "Alice".into(),
            admin: false,
            groups: Vec::new(),
            id_token: String::new(),
        };

        let writing = db.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
        let (_, set, channel, deleted, category, role, redeemed, pruned, signed_in) = tokio::join!(
            async {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                writing.commit().await.unwrap();
            },
            db.set_overwrite(general, hidden),
            db.move_channel(general, None, 0),
            db.delete_category(categories[1].id),
            db.move_category(categories[0].id, 0),
            db.move_role(mods, 1),
            db.redeem_privilege_key(&key, "alice"),
            db.prune_members(&old, now() + 1),
            db.sign_in("alice", "https://id.example", &account, &[], now() + 100),
        );
        for changed in [set, channel, deleted, category, role] {
            assert!(changed.unwrap());
        }
        assert_eq!(redeemed.unwrap().unwrap().role.map(|r| r.id), Some(mods));
        assert_eq!(pruned.unwrap(), old);
        signed_in.unwrap();
    }

    async fn set_last_seen(db: &Db, uid: &str, at: i64) {
        sqlx::query("UPDATE users SET last_seen = ? WHERE uid = ?").bind(at).bind(uid).execute(&db.pool).await.unwrap();
    }

    #[tokio::test]
    async fn members_are_listed_most_recent_first_without_the_banned() {
        let (db, _guard) = open().await;
        for (uid, at) in [("alice", 100), ("bob", 300), ("carol", 200), ("dave", 400)] {
            add_user(&db, uid).await;
            set_last_seen(&db, uid, at).await;
        }
        let mods = db.create_role("Mods", None, Permissions::KICK_MEMBERS, false, false).await.unwrap();
        db.set_member_role("carol", mods, true).await.unwrap();
        db.set_member_role("carol", 1, true).await.unwrap();
        db.ban("dave", "spam").await.unwrap();
        let avatar = [7u8; 32];
        db.set_avatar("bob", "Bobby", Some(&avatar)).await.unwrap();

        let members = db.members(10).await.unwrap();
        let uids: Vec<&str> = members.iter().map(|m| m.uid.as_str()).collect();
        assert_eq!(uids, ["bob", "carol", "alice"]);
        assert_eq!(
            (members[0].nickname.as_str(), members[0].avatar, members[0].last_seen),
            ("Bobby", Some(avatar), 300)
        );
        assert_eq!(members[1].roles, vec![1, mods]);
        assert!(members.iter().all(|m| !m.banned));
        assert_eq!(db.members(2).await.unwrap().len(), 2);

        // A single lookup still finds the banned, flagged.
        assert!(db.member("dave").await.unwrap().unwrap().banned);
        assert!(db.member("nobody").await.unwrap().is_none());
        db.touch_user("alice").await.unwrap();
        assert_eq!(db.members(1).await.unwrap()[0].uid, "alice");
    }

    #[tokio::test]
    async fn join_method_is_recorded_on_the_first_connection_only() {
        let (db, _guard) = open().await;
        let first = db.upsert_user("alice", &[0; 32], "alice", 8).await.unwrap();
        assert!(first.is_new);
        assert_eq!(db.member("alice").await.unwrap().unwrap().joined_via, JoinMethod::Invite);

        // Bob joins with a key; only its prefix is kept.
        let token = db.create_privilege_key(ADMIN_GROUP).await.unwrap();
        assert!(db.upsert_user("bob", &[0; 32], "bob", 8).await.unwrap().is_new);
        let redeemed = db.redeem_privilege_key(&token, "bob").await.unwrap().unwrap();
        db.record_join_key("bob", &format!(" {token} "), &redeemed.group).await.unwrap();
        let key: String = token.chars().take(JOIN_KEY_PREFIX).collect();
        let via_key = JoinMethod::PrivilegeKey { key, group: ADMIN_GROUP.into() };
        assert_eq!(db.member("bob").await.unwrap().unwrap().joined_via, via_key);

        // Reconnecting isn't new and leaves both alone.
        assert!(!db.upsert_user("alice", &[0; 32], "alice", 8).await.unwrap().is_new);
        assert!(!db.upsert_user("bob", &[0; 32], "bob", 8).await.unwrap().is_new);
        assert_eq!(db.member("alice").await.unwrap().unwrap().joined_via, JoinMethod::Invite);
        assert_eq!(db.member("bob").await.unwrap().unwrap().joined_via, via_key);
        assert_eq!(db.members(10).await.unwrap().iter().find(|m| m.uid == "bob").unwrap().joined_via, via_key);
    }

    #[tokio::test]
    async fn security_level_follows_the_latest_connection() {
        let (db, _guard) = open().await;
        db.upsert_user("alice", &[0; 32], "alice", 8).await.unwrap();
        assert_eq!(db.member("alice").await.unwrap().unwrap().security_level, 8);
        db.upsert_user("alice", &[0; 32], "alice", 24).await.unwrap();
        assert_eq!(db.member("alice").await.unwrap().unwrap().security_level, 24);
        assert_eq!(db.members(1).await.unwrap()[0].security_level, 24);
    }

    #[tokio::test]
    async fn members_from_before_0006_joined_unknown() {
        let guard = TempDb::empty();
        {
            let options = SqliteConnectOptions::new().filename(guard.path()).create_if_missing(true).foreign_keys(true);
            let pool = SqlitePool::connect_with(options).await.unwrap();
            crate::migrations::all().run_to(5, &pool).await.unwrap();
            sqlx::query(
                "INSERT INTO users (uid, public_key, nickname, first_seen, last_seen) VALUES ('old', x'00', 'old', 0, 0)",
            )
            .execute(&pool)
            .await
            .unwrap();
            pool.close().await;
        }
        let db = Db::open_unflushed(guard.path()).await.unwrap();
        let old = db.member("old").await.unwrap().unwrap();
        assert_eq!((old.joined_via, old.security_level), (JoinMethod::Unknown, 0));
        // Their next connection doesn't make them a newcomer either.
        assert!(!db.upsert_user("old", &[0; 32], "old", 9).await.unwrap().is_new);
        assert_eq!(db.member("old").await.unwrap().unwrap().joined_via, JoinMethod::Unknown);
    }

    #[tokio::test]
    async fn prune_picks_only_stale_outranked_members() {
        let (db, _guard) = open().await;
        let mods = db.create_role("Mods", None, Permissions::PRUNE_MEMBERS, false, false).await.unwrap();
        let helpers = db.create_role("Helpers", None, Permissions::NONE, false, false).await.unwrap();
        let elders = db.create_role("Elders", None, Permissions::NONE, false, false).await.unwrap();
        // Now Elders 1, Helpers 2, Mods 3, Admin 4; this makes it Helpers 1, Mods 2, Admin 3, Elders 4.
        db.move_role(elders, 4).await.unwrap();
        let roles = db.roles().await.unwrap();
        for (uid, at) in [
            ("me", 0),
            ("stale", 100),
            ("fresh", 5_000),
            ("helper", 100),
            ("elder", 100),
            ("admin", 100),
            ("banned", 100),
            ("online", 100),
        ] {
            add_user(&db, uid).await;
            set_last_seen(&db, uid, at).await;
        }
        db.set_member_role("me", mods, true).await.unwrap();
        db.set_member_role("helper", helpers, true).await.unwrap();
        db.set_member_role("elder", elders, true).await.unwrap();
        db.set_member_role("admin", 1, true).await.unwrap();
        db.ban("banned", "x").await.unwrap();
        let me = Hierarchy::of(&roles, &db.member_roles("me").await.unwrap());
        let exclude = ["me".to_string(), "online".to_string()];

        let pick = |include_roles| {
            let (db, roles, exclude) = (&db, &roles, &exclude);
            async move { db.prune_candidates(1_000, include_roles, &me, roles, exclude).await.unwrap() }
        };
        assert_eq!(pick(false).await, ["stale"]);
        // With roles: the helper (below me) goes; the elder (above me) and the admin stay.
        assert_eq!(pick(true).await, ["helper", "stale"]);
        // A newer cutoff reaches fresh too.
        let all = db.prune_candidates(10_000, false, &me, &roles, &exclude).await.unwrap();
        assert_eq!(all, ["fresh", "stale"]);
        // Someone with only @everyone outranks nobody.
        let nobody = Hierarchy::of(&roles, &[]);
        assert!(db.prune_candidates(10_000, true, &nobody, &roles, &exclude).await.unwrap().is_empty());
        // Even the top of the server never prunes administrators.
        let top = Hierarchy::of(&roles, &[elders, 1]);
        assert!(!db.prune_candidates(1_000, true, &top, &roles, &[]).await.unwrap().contains(&"admin".to_string()));
    }

    #[tokio::test]
    async fn pruning_removes_members_but_keeps_keys_and_messages() {
        let (db, _guard) = open().await;
        let helpers = db.create_role("Helpers", None, Permissions::NONE, false, false).await.unwrap();
        for uid in ["stale", "back", "banned"] {
            add_user(&db, uid).await;
        }
        let key = db.create_privilege_key("helpers").await.unwrap();
        db.redeem_privilege_key(&key, "stale").await.unwrap().unwrap();
        assert_eq!(db.member_roles("stale").await.unwrap(), vec![helpers]);
        let general = db.channels().await.unwrap().into_iter().find(|c| c.name == "general").unwrap().id;
        db.insert_message(general, "stale", "Stale", "bye", Pings::default(), None).await.unwrap();
        for uid in ["stale", "back", "banned"] {
            set_last_seen(&db, uid, 100).await;
        }
        db.ban("banned", "x").await.unwrap();
        // "back" reconnects between choosing and pruning, so it stays.
        db.upsert_user("back", &[0; 32], "back", 8).await.unwrap();

        let uids: Vec<String> = ["stale", "back", "banned"].map(String::from).into();
        let cutoff = now() - 60;
        assert_eq!(db.prune_members(&uids, cutoff).await.unwrap(), ["stale"]);
        assert!(db.member("stale").await.unwrap().is_none());
        assert!(db.member("back").await.unwrap().is_some() && db.member("banned").await.unwrap().is_some());
        // Their roles went with them; the key stays used; their message stays.
        let (grants,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM member_roles WHERE uid = 'stale'").fetch_one(&db.pool).await.unwrap();
        assert_eq!(grants, 0);
        assert!(db.redeem_privilege_key(&key, "back").await.unwrap().is_none());
        assert_eq!(db.history(general).await.unwrap().len(), 1);
        // They can come back as a newcomer.
        assert!(db.upsert_user("stale", &[0; 32], "stale", 8).await.unwrap().is_new);
        assert!(db.member_roles("stale").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn pruning_takes_their_direct_messages_and_leaves_no_index() {
        let (db, _guard) = open().await;
        let schema = "SELECT group_concat(name || ' ' || COALESCE(sql, ''), x'0a') FROM sqlite_schema";
        let before: String = sqlx::query_scalar(schema).fetch_one(&db.pool).await.unwrap();
        for uid in ["stale", "gone", "ash", "misty"] {
            add_user(&db, uid).await;
        }
        for (from, to) in [("stale", "ash"), ("ash", "stale"), ("gone", "stale"), ("gone", "misty"), ("ash", "misty")] {
            sqlx::query(
                "INSERT INTO direct_messages (recipient_uid, sender_uid, format, nonce, ciphertext, stored_at)
                 VALUES (?, ?, 1, x'00', x'00', 1)",
            )
            .bind(to)
            .bind(from)
            .execute(&db.pool)
            .await
            .unwrap();
        }
        for uid in ["stale", "gone"] {
            set_last_seen(&db, uid, 100).await;
        }
        let uids = ["stale", "gone"].map(String::from);
        assert_eq!(db.prune_members(&uids, now() - 60).await.unwrap(), uids);
        // And again, with nobody to remove.
        assert!(db.prune_members(&uids, now() - 60).await.unwrap().is_empty());
        let left: Vec<(String, String)> =
            sqlx::query_as("SELECT sender_uid, recipient_uid FROM direct_messages").fetch_all(&db.pool).await.unwrap();
        assert_eq!(left, [("ash".to_owned(), "misty".to_owned())]);
        assert_eq!(sqlx::query_scalar::<_, String>(schema).fetch_one(&db.pool).await.unwrap(), before);
    }

    #[tokio::test]
    async fn first_seen_survives_reconnects() {
        let (db, _guard) = open().await;
        let first = db.upsert_user("alice", &[0; 32], "alice", 8).await.unwrap().first_seen;
        sqlx::query("UPDATE users SET first_seen = first_seen - 1000 WHERE uid = 'alice'")
            .execute(&db.pool)
            .await
            .unwrap();
        let again = db.upsert_user("alice", &[0; 32], "Alice", 8).await.unwrap();
        assert_eq!((again.ban, again.first_seen, again.is_new), (None, first - 1000, false));
        let member = db.member("alice").await.unwrap().unwrap();
        assert_eq!((member.first_seen, member.nickname.as_str()), (first - 1000, "Alice"));
        assert!(member.last_seen >= first);
    }

    #[tokio::test]
    async fn offline_members_can_change_roles() {
        let (db, _guard) = open().await;
        add_user(&db, "alice").await;
        add_user(&db, "bob").await;
        db.set_member_role("alice", 1, true).await.unwrap();
        let mods = db.create_role("Mods", None, Permissions::KICK_MEMBERS, false, false).await.unwrap();
        // Bob has never been online since; his roles still change, and he gets them on connect.
        assert!(db.set_member_role("bob", mods, true).await.unwrap());
        assert_eq!(db.member("bob").await.unwrap().unwrap().roles, vec![mods]);
        assert_eq!(db.member_roles("bob").await.unwrap(), vec![mods]);
        // The lockout check counts offline administrators too.
        let without_alice = Without { grant: Some(("alice", 1)), ..Default::default() };
        assert_eq!(db.admin_count(without_alice).await.unwrap(), 0);
        db.set_member_role("bob", 1, true).await.unwrap();
        assert_eq!(db.admin_count(without_alice).await.unwrap(), 1);
        assert!(db.set_member_role("bob", mods, false).await.unwrap());
        assert_eq!(db.member("bob").await.unwrap().unwrap().roles, vec![1]);
    }

    #[tokio::test]
    async fn messages_are_deleted_only_from_their_channel() {
        let (db, _guard) = open().await;
        let channels = db.channels().await.unwrap();
        let general = channels.iter().find(|c| c.name == "general").unwrap().id;
        let other = db.create_channel("other", ChannelKind::Text, None).await.unwrap();
        let msg = db.insert_message(general, "alice", "Alice", "hi", Pings::default(), None).await.unwrap();
        assert_eq!(db.message_author(general, msg.id).await.unwrap().as_deref(), Some("alice"));
        assert_eq!(db.message_author(other, msg.id).await.unwrap(), None);
        assert!(!db.delete_message(other, msg.id).await.unwrap());
        assert!(db.delete_message(general, msg.id).await.unwrap());
        assert!(!db.delete_message(general, msg.id).await.unwrap());
        assert!(db.history(general).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn replies_preview_their_original_until_it_goes() {
        let (db, _guard) = open().await;
        let general = db.channels().await.unwrap().iter().find(|c| c.name == "general").unwrap().id;
        let other = db.create_channel("other", ChannelKind::Text, None).await.unwrap();
        let gif = "https://static.example/a.gif";
        let first = db.insert_message(general, "alice", "Alice", "anyone\nup?", Pings::default(), None).await.unwrap();
        let pic = db.insert_message(general, "bob", "Bob", gif, Pings::default(), None).await.unwrap();
        // Only messages in the same channel can be answered.
        assert_eq!(db.original(other, first.id).await.unwrap(), None);
        let original = db.original(general, first.id).await.unwrap().unwrap();
        assert_eq!((original.author_nickname.as_str(), original.snippet.as_str()), ("Alice", "anyone up?"));
        let reply = Reply { to: first.id, original: Some(original) };
        let sent = db.insert_message(general, "bob", "Bob", "me", Pings::default(), Some(reply.clone())).await.unwrap();
        assert_eq!(sent.reply, Some(reply.clone()));
        let to_pic = Reply { to: pic.id, original: db.original(general, pic.id).await.unwrap() };
        db.insert_message(general, "carol", "Carol", "nice", Pings::default(), Some(to_pic)).await.unwrap();

        let history = db.history(general).await.unwrap();
        assert_eq!(history[2].reply, Some(reply));
        let original = history[3].reply.as_ref().unwrap().original.as_ref().unwrap();
        assert_eq!((original.snippet.as_str(), original.images), ("", 1));
        assert_eq!(history[0].reply, None);

        // Deleting the original leaves the reference without a preview.
        db.delete_message(general, first.id).await.unwrap();
        let history = db.history(general).await.unwrap();
        assert_eq!(history[1].reply, Some(Reply { to: first.id, original: None }));
    }

    #[tokio::test]
    async fn history_pages_backwards() {
        let (db, _guard) = open().await;
        let general = db.channels().await.unwrap().iter().find(|c| c.name == "general").unwrap().id;
        let mut ids = Vec::new();
        for i in 0..HISTORY_LIMIT + 5 {
            ids.push(db.insert_message(general, "a", "a", &format!("m{i}"), Pings::default(), None).await.unwrap().id);
        }
        let latest = db.history(general).await.unwrap();
        assert_eq!(latest.len() as i64, HISTORY_LIMIT);
        assert_eq!(latest.last().unwrap().id, *ids.last().unwrap());
        let older = db.history_page(general, latest[0].id).await.unwrap();
        assert_eq!(older.iter().map(|m| m.id).collect::<Vec<_>>(), ids[..5]);
        assert!(db.history_page(general, ids[0]).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn pings_and_mass_mentions_are_stored() {
        let (db, _guard) = open().await;
        let general = db.channels().await.unwrap().into_iter().find(|c| c.name == "general").unwrap().id;
        let pings = vec!["bob-uid".to_owned(), "carol-uid".to_owned()];
        let sent = db
            .insert_message(
                general,
                "alice",
                "Alice",
                "@here @Bob @Carol @Admin",
                Pings { people: pings.clone(), mass: Some(MassMention::Here), roles: vec![1], here: vec![] },
                None,
            )
            .await
            .unwrap();
        db.insert_message(general, "alice", "Alice", "plain", Pings::default(), None).await.unwrap();
        let history = db.history(general).await.unwrap();
        assert_eq!(history[0], sent);
        assert_eq!(history[0].pings, pings);
        assert_eq!(history[0].mass, Some(MassMention::Here));
        assert_eq!(history[0].role_pings, [1]);
        assert!(history[1].pings.is_empty() && history[1].mass.is_none() && history[1].role_pings.is_empty());
    }

    #[tokio::test]
    async fn pins_are_kept_per_channel_up_to_the_limit() {
        let (db, _guard) = open().await;
        let channels = db.channels().await.unwrap();
        let general = channels.iter().find(|c| c.name == "general").unwrap().id;
        let other = channels.iter().find(|c| c.name != "general").unwrap().id;
        let first = db.insert_message(general, "alice", "Alice", "rules", Pings::default(), None).await.unwrap();
        let second = db.insert_message(general, "bob", "Bob", "links", Pings::default(), None).await.unwrap();
        assert_eq!(first.pinned, None);

        // Not from another channel; pinning twice keeps the first pin.
        assert!(db.set_pinned(other, first.id, Some(("mod", "Mod"))).await.unwrap().is_none());
        let pinned = db.set_pinned(general, first.id, Some(("mod", "Mod"))).await.unwrap().unwrap();
        let pin = pinned.pinned.clone().unwrap();
        assert_eq!((pin.by_uid.as_str(), pin.by_nickname.as_str()), ("mod", "Mod"));
        assert!(db.set_pinned(general, first.id, Some(("other", "Other"))).await.unwrap().is_none());
        db.set_pinned(general, second.id, Some(("mod", "Mod"))).await.unwrap().unwrap();
        // History says so, and the list has the newest pin first (ids break a same-second tie).
        assert_eq!(db.history(general).await.unwrap()[0].pinned, Some(pin));
        let ids: Vec<MessageId> = db.pins(general).await.unwrap().iter().map(|m| m.id).collect();
        assert_eq!(ids, [second.id, first.id]);
        assert!(db.pins(other).await.unwrap().is_empty());

        // Unpinning, and deleting a pinned message, take it off the list.
        assert_eq!(db.set_pinned(general, first.id, None).await.unwrap().unwrap().pinned, None);
        assert!(db.set_pinned(general, first.id, None).await.unwrap().is_none());
        db.delete_message(general, second.id).await.unwrap();
        assert_eq!(db.pin_count(general).await.unwrap(), 0);

        // A full channel takes no more.
        for i in 0..MAX_PINS {
            let m =
                db.insert_message(general, "alice", "Alice", &format!("{i}"), Pings::default(), None).await.unwrap();
            db.set_pinned(general, m.id, Some(("mod", "Mod"))).await.unwrap().unwrap();
        }
        assert!(db.set_pinned(general, first.id, Some(("mod", "Mod"))).await.unwrap().is_none());
        assert_eq!(db.pin_count(general).await.unwrap(), MAX_PINS);
        assert_eq!(db.pins(general).await.unwrap().len(), MAX_PINS);
    }

    /// Roles that could delete messages before pins existed can pin them too.
    #[tokio::test]
    async fn moderators_get_pin_messages() {
        let guard = TempDb::empty();
        let options = SqliteConnectOptions::new().filename(guard.path()).create_if_missing(true);
        let pool = SqlitePoolOptions::new().max_connections(1).connect_with(options).await.unwrap();
        let mut before = crate::migrations::all();
        before.migrations = before.migrations.iter().filter(|m| m.version < 19).cloned().collect::<Vec<_>>().into();
        before.run(&pool).await.unwrap();
        for (name, perms) in [("Mods", Permissions::DELETE_MESSAGES), ("Topics", Permissions::SET_TOPICS)] {
            sqlx::query(
                "INSERT INTO roles (name, permissions, position) VALUES (?, ?, (SELECT MAX(position) + 1 FROM roles))",
            )
            .bind(name)
            .bind(perms.0 as i64)
            .execute(&pool)
            .await
            .unwrap();
        }
        pool.close().await;

        let db = Db::open_unflushed(guard.path()).await.unwrap();
        let roles = db.roles().await.unwrap();
        let perms = |name: &str| roles.iter().find(|r| r.name == name).unwrap().permissions;
        assert_eq!(perms("Mods"), Permissions::DELETE_MESSAGES | Permissions::PIN_MESSAGES);
        assert_eq!(perms("Topics"), Permissions::SET_TOPICS);
    }

    /// Webhooks landed after later migrations had: a server that already has those gets them too.
    #[tokio::test]
    async fn webhooks_come_to_a_server_with_later_migrations() {
        let guard = TempDb::empty();
        let options = SqliteConnectOptions::new().filename(guard.path()).create_if_missing(true);
        let pool = SqlitePoolOptions::new().max_connections(1).connect_with(options).await.unwrap();
        let mut before = crate::migrations::all();
        before.migrations = before.migrations.iter().filter(|m| m.version != 29).cloned().collect::<Vec<_>>().into();
        before.run(&pool).await.unwrap();
        let versions = "SELECT version FROM _sqlx_migrations WHERE version >= 28 ORDER BY version";
        let had: Vec<(i64,)> = sqlx::query_as(versions).fetch_all(&pool).await.unwrap();
        assert_eq!(had[..2], [(28,), (31,)]);
        sqlx::query("INSERT INTO server_owner (id, uid) VALUES (1, 'alice')").execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO channels (id, name, kind) VALUES (1, 'a', 'text')").execute(&pool).await.unwrap();
        pool.close().await;

        // Twice: it's only applied once.
        for id in 1..=2 {
            let db = Db::open_unflushed(guard.path()).await.unwrap();
            let has: Vec<(i64,)> = sqlx::query_as(versions).fetch_all(&db.pool).await.unwrap();
            assert_eq!(has[..3], [(28,), (29,), (31,)]);
            assert_eq!(db.owner().await.unwrap().as_deref(), Some("alice"));
            let add = "INSERT INTO webhooks (channel_id, name, secret_hash, owner_uid) VALUES (1, 'a', x'00', 'alice')";
            assert_eq!(sqlx::query(add).execute(&db.pool).await.unwrap().last_insert_rowid(), id);
            db.pool.close().await;
        }
    }

    /// Splitting Manage soundboard from Manage emoji gives it to the roles that had both, once.
    #[tokio::test]
    async fn manage_soundboard_is_split_off_once() {
        use Permissions as P;
        let guard = TempDb::empty();
        let options = SqliteConnectOptions::new().filename(guard.path()).create_if_missing(true);
        let pool = SqlitePoolOptions::new().max_connections(1).connect_with(options).await.unwrap();
        let mut before = crate::migrations::all();
        before.migrations = before.migrations.iter().filter(|m| m.version < 28).cloned().collect::<Vec<_>>().into();
        before.run(&pool).await.unwrap();
        let rest = P::ALL.difference(P::ADMINISTRATOR | P::MANAGE_EMOJI | P::MANAGE_SOUNDBOARD);
        for (name, perms) in [
            ("Emoji", P::MANAGE_EMOJI),
            ("Too", P::MANAGE_EMOJI | P::KICK_MEMBERS),
            ("Group", P::SERVER_MANAGEMENT),
            ("Group and emoji", P::SERVER_MANAGEMENT | P::MANAGE_EMOJI),
            ("Rest", rest),
            ("None", P::NONE),
        ] {
            sqlx::query(
                "INSERT INTO roles (name, permissions, position) VALUES (?, ?, (SELECT MAX(position) + 1 FROM roles))",
            )
            .bind(name)
            .bind(perms.0 as i64)
            .execute(&pool)
            .await
            .unwrap();
        }
        pool.close().await;

        let stored = |roles: &[Role]| roles.iter().map(|r| (r.name.clone(), r.permissions)).collect::<Vec<_>>();
        let db = Db::open_unflushed(guard.path()).await.unwrap();
        let roles = db.roles().await.unwrap();
        let want = |emoji, too| {
            [
                (fireside_proto::EVERYONE_NAME, P::DEFAULT_EVERYONE),
                ("Admin", P::ADMINISTRATOR),
                ("Emoji", emoji),
                ("Too", too),
                ("Group", P::SERVER_MANAGEMENT),
                ("Group and emoji", P::SERVER_MANAGEMENT | P::MANAGE_EMOJI | P::MANAGE_SOUNDBOARD),
                ("Rest", rest),
                ("None", P::NONE),
            ]
            .map(|(name, perms)| (name.to_owned(), perms))
        };
        let both = P::MANAGE_EMOJI | P::MANAGE_SOUNDBOARD;
        assert_eq!(stored(&roles), want(both, both | P::KICK_MEMBERS));

        // Either one taken away stays away the next time the server starts.
        for (name, perms) in [("Emoji", P::MANAGE_EMOJI), ("Too", P::MANAGE_SOUNDBOARD)] {
            let role = roles.iter().find(|r| r.name == name).unwrap().clone();
            db.update_role(&Role { permissions: perms, ..role }).await.unwrap();
        }
        db.pool.close().await;
        let db = Db::open_unflushed(guard.path()).await.unwrap();
        assert_eq!(stored(&db.roles().await.unwrap()), want(P::MANAGE_EMOJI, P::MANAGE_SOUNDBOARD));
    }

    #[tokio::test]
    async fn only_the_author_edits_a_message_and_history_shows_it() {
        let (db, _guard) = open().await;
        let channels = db.channels().await.unwrap();
        let general = channels.iter().find(|c| c.name == "general").unwrap().id;
        let other = channels.iter().find(|c| c.name != "general").unwrap().id;
        let sent = db.insert_message(general, "alice", "Alice", "helo @Bob", Pings::default(), None).await.unwrap();
        assert_eq!(sent.edited_at, None);
        let pings = Pings { people: vec!["bob-uid".into()], mass: None, roles: vec![], here: vec![] };
        assert!(db.edit_message(general, sent.id, "bob", "mine now", Pings::default()).await.unwrap().is_none());
        assert!(db.edit_message(other, sent.id, "alice", "elsewhere", Pings::default()).await.unwrap().is_none());
        let edited = db.edit_message(general, sent.id, "alice", "hello @Bob", pings).await.unwrap().unwrap();
        assert_eq!((edited.id, edited.body.as_str(), edited.sent_at), (sent.id, "hello @Bob", sent.sent_at));
        assert_eq!(edited.pings, ["bob-uid"]);
        assert!(edited.edited_at.is_some());
        assert_eq!(db.history(general).await.unwrap(), [edited]);

        // A reply stays a reply, its preview read fresh.
        let original = db.original(general, sent.id).await.unwrap();
        let reply = Reply { to: sent.id, original };
        let answer =
            db.insert_message(general, "bob", "Bob", "hi", Pings::default(), Some(reply.clone())).await.unwrap();
        let answer = db.edit_message(general, answer.id, "bob", "hi again", Pings::default()).await.unwrap().unwrap();
        assert_eq!(answer.reply, Some(reply));
    }

    #[tokio::test]
    async fn reactions_are_stored_listed_and_limited() {
        let (db, _guard) = open().await;
        let channels = db.channels().await.unwrap();
        let general = channels.iter().find(|c| c.name == "general").unwrap().id;
        let other = channels.iter().find(|c| c.name != "general").unwrap().id;
        let m = db.insert_message(general, "alice", "Alice", "hi", Pings::default(), None).await.unwrap();
        let list = [CustomEmoji { id: 7, name: "bird".into(), image: [0; 32] }];

        assert_eq!(db.add_reaction(general, m.id, "bob", "👍", None, true).await.unwrap(), Reacting::Added);
        assert_eq!(db.add_reaction(general, m.id, "bob", "👍", None, true).await.unwrap(), Reacting::Already);
        assert_eq!(db.add_reaction(other, m.id, "bob", "🔥", None, true).await.unwrap(), Reacting::NoMessage);
        assert_eq!(db.add_reaction(general, m.id, "carol", "7", Some("parrot"), true).await.unwrap(), Reacting::Added);
        for i in 0..reaction::MAX_LISTED + 2 {
            db.add_reaction(general, m.id, &format!("u{i:02}"), "👍", None, true).await.unwrap();
        }
        db.add_reaction(general, m.id, "viewer", "👍", None, true).await.unwrap();

        let mut history = db.history(general).await.unwrap();
        db.add_reactions(general, &mut history, "viewer", &list).await.unwrap();
        let r = &history[0].reactions;
        assert_eq!(r.len(), 2);
        // In the order each emoji was first used; the server's own under its name now.
        assert_eq!((r[0].emoji.as_str(), r[1].emoji.as_str()), ("👍", "<:bird:7>"));
        assert_eq!(r[0].count as usize, reaction::MAX_LISTED + 4);
        let mut named = vec!["bob".to_owned()];
        named.extend((0..reaction::MAX_LISTED - 1).map(|i| format!("u{i:02}")));
        named.push("viewer".into());
        assert_eq!(r[0].uids, named, "the earliest, then whoever's asking");
        assert_eq!((r[1].count, r[1].uids.as_slice()), (1, ["carol".to_owned()].as_slice()));
        // Deleted, the server's own keeps the name it was used under.
        db.add_reactions(general, &mut history, "viewer", &[]).await.unwrap();
        assert_eq!(history[0].reactions[1].emoji, "<:parrot:7>");

        assert_eq!(db.remove_reaction(general, m.id, "carol", "7").await.unwrap(), Some(Some("parrot".into())));
        assert_eq!(db.remove_reaction(general, m.id, "carol", "7").await.unwrap(), None);
        assert_eq!(db.remove_reaction(other, m.id, "bob", "👍").await.unwrap(), None, "wrong channel");
        assert_eq!(db.remove_reaction(general, m.id, "bob", "👍").await.unwrap(), Some(None));

        // At most MAX_KINDS different emoji, but anyone can join one that's there.
        for i in 1..reaction::MAX_KINDS {
            db.add_reaction(general, m.id, "bob", &format!("k{i}"), None, true).await.unwrap();
        }
        assert_eq!(db.add_reaction(general, m.id, "bob", "🔥", None, true).await.unwrap(), Reacting::Full);
        assert_eq!(db.add_reaction(general, m.id, "bob", "👍", None, true).await.unwrap(), Reacting::Added);

        // Someone who may only join gets one that's there, on this message, and no other.
        assert_eq!(db.add_reaction(general, m.id, "dave", "👍", None, false).await.unwrap(), Reacting::Added);
        assert_eq!(db.add_reaction(general, m.id, "dave", "👍", None, false).await.unwrap(), Reacting::Already);
        assert_eq!(db.add_reaction(general, m.id, "dave", "🔥", None, false).await.unwrap(), Reacting::NotThere);
        let next = db.insert_message(general, "alice", "Alice", "next", Pings::default(), None).await.unwrap().id;
        assert_eq!(db.add_reaction(general, next, "dave", "👍", None, false).await.unwrap(), Reacting::NotThere);
        assert_eq!(db.add_reaction(general, 9999, "dave", "👍", None, false).await.unwrap(), Reacting::NoMessage);

        // They go with the message.
        assert!(db.delete_message(general, m.id).await.unwrap());
        let left: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM reactions").fetch_one(&db.pool).await.unwrap();
        assert_eq!(left.0, 0);
    }

    /// The last person takes their reaction back as someone who may only join goes for it: they
    /// either got there first and keep it, or find it gone, and nothing is left of it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn joining_the_last_reaction_as_it_goes() {
        let (db, _guard) = open().await;
        let general = db.channels().await.unwrap().iter().find(|c| c.name == "general").unwrap().id;
        let m = db.insert_message(general, "alice", "Alice", "hi", Pings::default(), None).await.unwrap().id;
        for round in 0..60 {
            db.add_reaction(general, m, "alice", "👍", None, true).await.unwrap();
            let (leaving, joining) = (db.clone(), db.clone());
            let leave = tokio::spawn(async move { leaving.remove_reaction(general, m, "alice", "👍").await.unwrap() });
            let join =
                tokio::spawn(async move { joining.add_reaction(general, m, "bob", "👍", None, false).await.unwrap() });
            assert_eq!(leave.await.unwrap(), Some(None));
            let joined = join.await.unwrap();
            let left: Vec<(String,)> = sqlx::query_as("SELECT uid FROM reactions").fetch_all(&db.pool).await.unwrap();
            let left: Vec<&str> = left.iter().map(|(uid,)| uid.as_str()).collect();
            match joined {
                Reacting::Added => assert_eq!(left, ["bob"], "round {round}"),
                Reacting::NotThere => assert!(left.is_empty(), "round {round}: {left:?}"),
                other => panic!("round {round}: {other:?}"),
            }
            db.remove_reaction(general, m, "bob", "👍").await.unwrap();
        }
    }

    #[tokio::test]
    async fn topics_are_stored() {
        let (db, _guard) = open().await;
        let general = db.channels().await.unwrap().into_iter().find(|c| c.name == "general").unwrap();
        db.update_channel(general.id, "general", general.voice, "Say hi", 0).await.unwrap();
        assert_eq!(db.channel(general.id).await.unwrap().unwrap().topic, "Say hi");
    }

    #[tokio::test]
    async fn slow_mode_is_stored_and_clamped() {
        let (db, _guard) = open().await;
        let channels = db.channels().await.unwrap();
        let general = channels.iter().find(|c| c.name == "general").unwrap();
        assert_eq!(general.slow_mode_secs, 0);
        db.update_channel(general.id, "general", general.voice, "", 30).await.unwrap();
        assert_eq!(db.channel(general.id).await.unwrap().unwrap().slow_mode_secs, 30);
        db.update_channel(general.id, "general", general.voice, "", u32::MAX).await.unwrap();
        let max = fireside_proto::MAX_SLOW_MODE_SECS;
        assert_eq!(db.channel(general.id).await.unwrap().unwrap().slow_mode_secs, max);
    }

    #[tokio::test]
    async fn channel_overrides_are_stored_cleaned_and_go_with_their_channel_or_role() {
        let (db, _guard) = open().await;
        let general = db.channels().await.unwrap().into_iter().find(|c| c.name == "general").unwrap().id;
        let role = db.create_role("Mods", None, Permissions::NONE, false, false).await.unwrap();
        let ow = |role, allow, deny| Overwrite { role, allow, deny };
        let hidden = ow(EVERYONE_ROLE, Permissions::NONE, Permissions::VIEW_CHANNELS);
        // Unknown channels and roles are refused.
        assert!(!db.set_overwrite(9999, hidden).await.unwrap());
        assert!(!db.set_overwrite(general, ow(9999, Permissions::NONE, Permissions::SPEAK)).await.unwrap());
        assert!(db.set_overwrite(general, hidden).await.unwrap());
        // Bits that can't be overridden are dropped.
        let mods = ow(role, Permissions::VIEW_CHANNELS | Permissions::KICK_MEMBERS, Permissions::NONE);
        assert!(db.set_overwrite(general, mods).await.unwrap());
        let stored = db.channel(general).await.unwrap().unwrap().overwrites;
        assert_eq!(stored, [hidden, ow(role, Permissions::VIEW_CHANNELS, Permissions::NONE)]);
        assert_eq!(db.channels().await.unwrap().iter().find(|c| c.id == general).unwrap().overwrites, stored);
        // Changing one replaces it; an empty one removes it.
        assert!(
            db.set_overwrite(general, ow(EVERYONE_ROLE, Permissions::NONE, Permissions::SEND_MESSAGES)).await.unwrap()
        );
        assert!(db.set_overwrite(general, ow(role, Permissions::NONE, Permissions::NONE)).await.unwrap());
        let stored = db.channel(general).await.unwrap().unwrap().overwrites;
        assert_eq!(stored, [ow(EVERYONE_ROLE, Permissions::NONE, Permissions::SEND_MESSAGES)]);
        // Deleting the role takes its overrides with it.
        assert!(db.set_overwrite(general, mods).await.unwrap());
        db.delete_role(role).await.unwrap();
        assert_eq!(db.channel(general).await.unwrap().unwrap().overwrites.len(), 1);
    }

    #[tokio::test]
    async fn last_message_is_per_author_and_channel() {
        let (db, _guard) = open().await;
        let general = db.channels().await.unwrap().into_iter().find(|c| c.name == "general").unwrap().id;
        assert_eq!(db.last_message_at(general, "alice").await.unwrap(), None);
        let sent = db.insert_message(general, "alice", "alice", "hi", Pings::default(), None).await.unwrap();
        db.insert_message(general, "bob", "bob", "hey", Pings::default(), None).await.unwrap();
        assert_eq!(db.last_message_at(general, "alice").await.unwrap(), Some(sent.sent_at));
        assert_eq!(db.last_message_at(general + 1, "alice").await.unwrap(), None);
    }

    /// Messages stored before migration 0008 get millisecond times that keep their order, even
    /// several in one second.
    #[tokio::test]
    async fn older_messages_get_ordered_millisecond_times() {
        let guard = TempDb::empty();
        let options = SqliteConnectOptions::new().filename(guard.path()).create_if_missing(true);
        let pool = SqlitePoolOptions::new().max_connections(1).connect_with(options).await.unwrap();
        let mut before = crate::migrations::all();
        before.migrations = before.migrations.iter().filter(|m| m.version < 8).cloned().collect::<Vec<_>>().into();
        before.run(&pool).await.unwrap();
        sqlx::query(
            "INSERT INTO channels (id, name, kind) VALUES (1, 'a', 'text'), (2, 'b', 'text'), (3, 'c', 'text')",
        )
        .execute(&pool)
        .await
        .unwrap();
        // One transaction: over 1000 of them, each waiting for the disk, take minutes on a slow one.
        let mut tx = pool.begin().await.unwrap();
        for (channel, sent_at) in [(1, 100), (1, 100), (2, 100), (1, 100), (1, 101)] {
            sqlx::query("INSERT INTO messages (channel_id, author_uid, author_nickname, body, sent_at) VALUES (?, 'x', 'x', '', ?)")
                .bind(channel)
                .bind(sent_at)
                .execute(&mut *tx)
                .await
                .unwrap();
        }
        // A second with more than 1000 messages runs into the next one.
        for sent_at in std::iter::repeat_n(200, 1001).chain([201]) {
            sqlx::query("INSERT INTO messages (channel_id, author_uid, author_nickname, body, sent_at) VALUES (3, 'x', 'x', '', ?)")
                .bind(sent_at)
                .execute(&mut *tx)
                .await
                .unwrap();
        }
        tx.commit().await.unwrap();
        pool.close().await;

        let db = Db::open_unflushed(guard.path()).await.unwrap();
        let rows: Vec<(i64, i64)> =
            sqlx::query_as("SELECT channel_id, sent_ms FROM messages ORDER BY id").fetch_all(&db.pool).await.unwrap();
        assert_eq!(rows[..5], [(1, 100_000), (1, 100_001), (2, 100_000), (1, 100_002), (1, 101_000)]);
        let busy: Vec<i64> = rows[5..].iter().map(|&(_, ms)| ms).collect();
        assert_eq!(busy.len(), 1002);
        assert!(busy.windows(2).all(|w| w[0] < w[1]), "unique and increasing");
        assert_eq!((busy[999], busy[1000], busy[1001]), (200_999, 201_000, 201_001));
        // New messages come after, whatever the clock says.
        let next = db.insert_message(1, "x", "x", "", crate::db::Pings::default(), None).await.unwrap();
        assert!(next.sent_at >= 101);
    }

    #[tokio::test]
    async fn server_mutes_are_stored_until_lifted() {
        let (db, _guard) = open().await;
        let stored = |uid: &str, mute, deaf| (uid.to_owned(), mute, deaf);
        assert!(db.server_voices().await.unwrap().is_empty());
        db.upsert_user("ash", &[0u8; 32], "ash", 8).await.unwrap();
        db.set_server_voice("ash", true, false).await.unwrap();
        db.set_server_voice("misty", false, true).await.unwrap();
        assert_eq!(db.server_voices().await.unwrap(), [stored("ash", true, false), stored("misty", false, true)]);
        // Setting it again replaces it: one row each.
        db.set_server_voice("ash", true, true).await.unwrap();
        assert_eq!(db.server_voices().await.unwrap(), [stored("ash", true, true), stored("misty", false, true)]);

        // Pruning the member doesn't lift it, so staying away isn't a way out of one.
        assert_eq!(db.prune_members(&["ash".to_owned()], now() + 1).await.unwrap(), ["ash"]);
        assert_eq!(db.server_voices().await.unwrap(), [stored("ash", true, true), stored("misty", false, true)]);

        // Lifting both leaves no row; lifting what was never set is nothing.
        db.set_server_voice("ash", false, false).await.unwrap();
        db.set_server_voice("brock", false, false).await.unwrap();
        assert_eq!(db.server_voices().await.unwrap(), [stored("misty", false, true)]);
    }

    #[tokio::test]
    async fn profiles_round_trip() {
        use fireside_proto::ProfileLink;
        let (db, _guard) = open().await;
        assert_eq!(db.known_user("uid1").await.unwrap(), None);
        db.upsert_user("uid1", &[0u8; 32], "ash", 8).await.unwrap();
        let known = db.known_user("uid1").await.unwrap().unwrap();
        assert_eq!((known.nickname.as_str(), known.profile.clone()), ("ash", UserProfile::default()));
        assert!(known.last_seen > 0);

        let link = |label: &str, url: &str| ProfileLink { label: label.into(), url: url.into() };
        let profile = UserProfile {
            bio: "hello\nthere".into(),
            banner: Some([0xE0, 0x7A, 0x3B]),
            links: vec![link("site", "https://a.example"), link("", "https://b.example/x")],
        };
        db.set_profile("uid1", &profile).await.unwrap();
        db.set_security_level("uid1", 17).await.unwrap();
        db.set_avatar("uid1", "ash", Some(&[7u8; 32])).await.unwrap();
        let known = db.known_user("uid1").await.unwrap().unwrap();
        assert_eq!(known.profile, profile);
        assert_eq!(known.security_level, 17);
        assert_eq!(known.avatar, Some([7u8; 32]));

        let fewer = UserProfile { links: vec![link("only", "https://c.example")], ..Default::default() };
        db.set_profile("uid1", &fewer).await.unwrap();
        assert_eq!(db.known_user("uid1").await.unwrap().unwrap().profile, fewer);
    }
}
