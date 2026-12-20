//! SQLite storage. One file per server, so self-hosters have no database to run.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use fireside_proto::{
    Category, CategoryId, Channel, ChannelId, ChannelKind, ImageHash, KnownUser, TextMessage, UserProfile, VoiceCodec,
    VoiceSettings,
};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions};

/// How many recent messages `FetchHistory` returns.
pub const HISTORY_LIMIT: i64 = 50;
/// The group that privilege keys created on first run grant.
pub const ADMIN_GROUP: &str = fireside_proto::ADMIN_GROUP;

type ChannelRow = (i64, String, String, i64, String, i64, String, Option<i64>, i64);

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
        slow_mode_secs: if kind == ChannelKind::Text {
            fireside_proto::slow_mode::clamp(slow_mode.clamp(0, u32::MAX as i64) as u32)
        } else {
            0
        },
    }
}

#[derive(Clone)]
pub struct Db {
    pub(crate) pool: SqlitePool,
}

pub fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// Unix time in milliseconds.
pub fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

impl Db {
    pub async fn open(path: &Path) -> anyhow::Result<Self> {
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .foreign_keys(true);
        let pool = SqlitePoolOptions::new().max_connections(4).connect_with(options).await?;
        sqlx::migrate!("./migrations").run(&pool).await?;
        let db = Self { pool };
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
        let rows: Vec<ChannelRow> = sqlx::query_as(
            "SELECT id, name, kind, position, codec, bitrate, topic, category_id, slow_mode_secs FROM channels
                 ORDER BY category_id, position, id",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(channel_from_row).collect())
    }

    pub async fn channel(&self, id: ChannelId) -> anyhow::Result<Option<Channel>> {
        let row: Option<ChannelRow> = sqlx::query_as(
            "SELECT id, name, kind, position, codec, bitrate, topic, category_id, slow_mode_secs FROM channels WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(channel_from_row))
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
        // Slow mode only means something for text channels.
        let done = sqlx::query(
            "UPDATE channels SET name = ?, codec = ?, bitrate = ?, topic = ?,
                 slow_mode_secs = CASE kind WHEN 'text' THEN ? ELSE 0 END
             WHERE id = ?",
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

    /// When `uid` last posted in `channel` (Unix seconds), if ever.
    pub async fn last_message_at(&self, channel: ChannelId, uid: &str) -> anyhow::Result<Option<i64>> {
        let row: Option<(i64,)> = sqlx::query_as(
            "SELECT sent_at FROM messages WHERE channel_id = ? AND author_uid = ? ORDER BY id DESC LIMIT 1",
        )
        .bind(channel)
        .bind(uid)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|(at,)| at))
    }

    /// Moves a channel to `index` among the channels of `category` (clamped to the end), and
    /// renumbers the positions there. The caller checks the category exists.
    pub async fn move_channel(
        &self,
        id: ChannelId,
        category: Option<CategoryId>,
        index: usize,
    ) -> anyhow::Result<bool> {
        let mut tx = self.pool.begin().await?;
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
        let mut tx = self.pool.begin().await?;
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
        let mut tx = self.pool.begin().await?;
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
            groups: self.groups(uid).await?,
            security_level: security_level.clamp(0, 255) as u8,
            profile: UserProfile { bio, banner, links },
            last_seen,
        }))
    }

    pub async fn ban(&self, uid: &str, reason: &str) -> anyhow::Result<()> {
        sqlx::query("UPDATE users SET ban_reason = ? WHERE uid = ?").bind(reason).bind(uid).execute(&self.pool).await?;
        Ok(())
    }

    /// Why the identity is banned, or `None` if it isn't.
    pub async fn ban_reason(&self, uid: &str) -> anyhow::Result<Option<String>> {
        let row: Option<(Option<String>,)> =
            sqlx::query_as("SELECT ban_reason FROM users WHERE uid = ?").bind(uid).fetch_optional(&self.pool).await?;
        Ok(row.and_then(|(ban,)| ban))
    }

    /// Records a connection and returns the ban reason, if the identity is banned.
    pub async fn upsert_user(&self, uid: &str, public_key: &[u8], nickname: &str) -> anyhow::Result<Option<String>> {
        let t = now();
        sqlx::query(
            "INSERT INTO users (uid, public_key, nickname, first_seen, last_seen) VALUES (?, ?, ?, ?, ?)
             ON CONFLICT(uid) DO UPDATE SET nickname = excluded.nickname, last_seen = excluded.last_seen",
        )
        .bind(uid)
        .bind(public_key)
        .bind(nickname)
        .bind(t)
        .bind(t)
        .execute(&self.pool)
        .await?;
        let (ban,): (Option<String>,) =
            sqlx::query_as("SELECT ban_reason FROM users WHERE uid = ?").bind(uid).fetch_one(&self.pool).await?;
        Ok(ban)
    }

    pub async fn groups(&self, uid: &str) -> anyhow::Result<Vec<String>> {
        let rows: Vec<(String,)> = sqlx::query_as("SELECT grp FROM user_groups WHERE uid = ? ORDER BY grp")
            .bind(uid)
            .fetch_all(&self.pool)
            .await?;
        Ok(rows.into_iter().map(|(g,)| g).collect())
    }

    /// Redeems a one-time privilege key for `uid`. Returns the granted group, or `None` if the
    /// key doesn't exist or was already used.
    pub async fn redeem_privilege_key(&self, token: &str, uid: &str) -> anyhow::Result<Option<String>> {
        let mut tx = self.pool.begin().await?;
        let row: Option<(String,)> =
            sqlx::query_as("SELECT grp FROM privilege_keys WHERE token = ? AND used_by IS NULL")
                .bind(token.trim())
                .fetch_optional(&mut *tx)
                .await?;
        let Some((grp,)) = row else { return Ok(None) };
        sqlx::query("UPDATE privilege_keys SET used_by = ?, used_at = ? WHERE token = ?")
            .bind(uid)
            .bind(now())
            .bind(token.trim())
            .execute(&mut *tx)
            .await?;
        sqlx::query("INSERT OR IGNORE INTO user_groups (uid, grp) VALUES (?, ?)")
            .bind(uid)
            .bind(&grp)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(Some(grp))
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

    /// True when nobody holds the admin group and no unused admin key exists, i.e. the server
    /// has never been claimed.
    pub async fn needs_admin_key(&self) -> anyhow::Result<bool> {
        let (admins,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM user_groups WHERE grp = ?")
            .bind(ADMIN_GROUP)
            .fetch_one(&self.pool)
            .await?;
        let (keys,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM privilege_keys WHERE grp = ? AND used_by IS NULL")
            .bind(ADMIN_GROUP)
            .fetch_one(&self.pool)
            .await?;
        Ok(admins == 0 && keys == 0)
    }

    pub async fn insert_message(
        &self,
        channel: ChannelId,
        uid: &str,
        nickname: &str,
        body: &str,
    ) -> anyhow::Result<TextMessage> {
        // `sent_ms` is unique and increasing per channel (see migration 0008); `sent_at` is its
        // second.
        let (id, sent_at): (i64, i64) = sqlx::query_as(
            "INSERT INTO messages (channel_id, author_uid, author_nickname, body, sent_at, sent_ms)
             SELECT ?1, ?2, ?3, ?4, t / 1000, t FROM (
                 SELECT MAX(?5, COALESCE((SELECT MAX(sent_ms) FROM messages WHERE channel_id = ?1), 0) + 1) AS t
             )
             RETURNING id, sent_at",
        )
        .bind(channel)
        .bind(uid)
        .bind(nickname)
        .bind(body)
        .bind(now_ms())
        .fetch_one(&self.pool)
        .await?;
        Ok(TextMessage {
            id,
            channel,
            author_uid: uid.to_owned(),
            author_nickname: nickname.to_owned(),
            body: body.to_owned(),
            sent_at,
        })
    }

    /// The most recent messages in a channel, oldest first.
    pub async fn history(&self, channel: ChannelId) -> anyhow::Result<Vec<TextMessage>> {
        let mut rows: Vec<(i64, String, String, String, i64)> = sqlx::query_as(
            "SELECT id, author_uid, author_nickname, body, sent_at FROM messages
             WHERE channel_id = ? ORDER BY id DESC LIMIT ?",
        )
        .bind(channel)
        .bind(HISTORY_LIMIT)
        .fetch_all(&self.pool)
        .await?;
        rows.reverse();
        Ok(rows
            .into_iter()
            .map(|(id, author_uid, author_nickname, body, sent_at)| TextMessage {
                id,
                channel,
                author_uid,
                author_nickname,
                body,
                sent_at,
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh database in its own temp file, removed when the guard drops.
    struct TempDb(std::path::PathBuf);

    impl Drop for TempDb {
        fn drop(&mut self) {
            for ext in ["", "-wal", "-shm"] {
                let _ = std::fs::remove_file(format!("{}{ext}", self.0.display()));
            }
        }
    }

    async fn open() -> (Db, TempDb) {
        let mut raw = [0u8; 8];
        getrandom::fill(&mut raw).unwrap();
        let path = std::env::temp_dir().join(format!("fireside-test-{}.db", u64::from_le_bytes(raw)));
        (Db::open(&path).await.unwrap(), TempDb(path))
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

    #[tokio::test]
    async fn topics_are_stored() {
        let (db, _guard) = open().await;
        let general = db.channels().await.unwrap().into_iter().find(|c| c.name == "general").unwrap();
        db.update_channel(general.id, "general", general.voice, "Say hi", 0).await.unwrap();
        assert_eq!(db.channel(general.id).await.unwrap().unwrap().topic, "Say hi");
    }

    #[tokio::test]
    async fn slow_mode_is_stored_clamped_and_text_only() {
        let (db, _guard) = open().await;
        let channels = db.channels().await.unwrap();
        let general = channels.iter().find(|c| c.name == "general").unwrap();
        let lounge = channels.iter().find(|c| c.name == "Lounge").unwrap();
        assert_eq!(general.slow_mode_secs, 0);
        db.update_channel(general.id, "general", general.voice, "", 30).await.unwrap();
        assert_eq!(db.channel(general.id).await.unwrap().unwrap().slow_mode_secs, 30);
        db.update_channel(general.id, "general", general.voice, "", u32::MAX).await.unwrap();
        let max = fireside_proto::MAX_SLOW_MODE_SECS;
        assert_eq!(db.channel(general.id).await.unwrap().unwrap().slow_mode_secs, max);
        db.update_channel(lounge.id, "Lounge", lounge.voice, "", 30).await.unwrap();
        assert_eq!(db.channel(lounge.id).await.unwrap().unwrap().slow_mode_secs, 0);
    }

    #[tokio::test]
    async fn last_message_is_per_author_and_channel() {
        let (db, _guard) = open().await;
        let general = db.channels().await.unwrap().into_iter().find(|c| c.name == "general").unwrap().id;
        assert_eq!(db.last_message_at(general, "alice").await.unwrap(), None);
        let sent = db.insert_message(general, "alice", "alice", "hi").await.unwrap();
        db.insert_message(general, "bob", "bob", "hey").await.unwrap();
        assert_eq!(db.last_message_at(general, "alice").await.unwrap(), Some(sent.sent_at));
        assert_eq!(db.last_message_at(general + 1, "alice").await.unwrap(), None);
    }

    /// Messages stored before migration 0008 get millisecond times that keep their order, even
    /// several in one second.
    #[tokio::test]
    async fn older_messages_get_ordered_millisecond_times() {
        let mut raw = [0u8; 8];
        getrandom::fill(&mut raw).unwrap();
        let guard = TempDb(std::env::temp_dir().join(format!("fireside-test-{}.db", u64::from_le_bytes(raw))));
        let options = SqliteConnectOptions::new().filename(&guard.0).create_if_missing(true);
        let pool = SqlitePoolOptions::new().max_connections(1).connect_with(options).await.unwrap();
        let mut before = sqlx::migrate!("./migrations");
        before.migrations = before.migrations.iter().filter(|m| m.version < 8).cloned().collect::<Vec<_>>().into();
        before.run(&pool).await.unwrap();
        sqlx::query(
            "INSERT INTO channels (id, name, kind) VALUES (1, 'a', 'text'), (2, 'b', 'text'), (3, 'c', 'text')",
        )
        .execute(&pool)
        .await
        .unwrap();
        for (channel, sent_at) in [(1, 100), (1, 100), (2, 100), (1, 100), (1, 101)] {
            sqlx::query("INSERT INTO messages (channel_id, author_uid, author_nickname, body, sent_at) VALUES (?, 'x', 'x', '', ?)")
                .bind(channel)
                .bind(sent_at)
                .execute(&pool)
                .await
                .unwrap();
        }
        // A second with more than 1000 messages runs into the next one.
        for sent_at in std::iter::repeat_n(200, 1001).chain([201]) {
            sqlx::query("INSERT INTO messages (channel_id, author_uid, author_nickname, body, sent_at) VALUES (3, 'x', 'x', '', ?)")
                .bind(sent_at)
                .execute(&pool)
                .await
                .unwrap();
        }
        pool.close().await;

        let db = Db::open(&guard.0).await.unwrap();
        let rows: Vec<(i64, i64)> =
            sqlx::query_as("SELECT channel_id, sent_ms FROM messages ORDER BY id").fetch_all(&db.pool).await.unwrap();
        assert_eq!(rows[..5], [(1, 100_000), (1, 100_001), (2, 100_000), (1, 100_002), (1, 101_000)]);
        let busy: Vec<i64> = rows[5..].iter().map(|&(_, ms)| ms).collect();
        assert_eq!(busy.len(), 1002);
        assert!(busy.windows(2).all(|w| w[0] < w[1]), "unique and increasing");
        assert_eq!((busy[999], busy[1000], busy[1001]), (200_999, 201_000, 201_001));
        // New messages come after, whatever the clock says.
        let next = db.insert_message(1, "x", "x", "").await.unwrap();
        assert!(next.sent_at >= 101);
    }

    #[tokio::test]
    async fn profiles_round_trip() {
        use fireside_proto::ProfileLink;
        let (db, _guard) = open().await;
        assert_eq!(db.known_user("uid1").await.unwrap(), None);
        db.upsert_user("uid1", &[0u8; 32], "ash").await.unwrap();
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
