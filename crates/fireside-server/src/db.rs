//! SQLite storage. One file per server, so self-hosters have no database to run.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use fireside_proto::{Channel, ChannelId, ChannelKind, TextMessage};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions};

/// How many recent messages `FetchHistory` returns.
pub const HISTORY_LIMIT: i64 = 50;
/// The group that privilege keys created on first run grant.
pub const ADMIN_GROUP: &str = "admin";

#[derive(Clone)]
pub struct Db {
    pool: SqlitePool,
}

pub fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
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
        let defaults = [("general", "text"), ("Lounge", "voice"), ("Gaming", "voice"), ("AFK", "voice")];
        for (position, (name, kind)) in defaults.iter().enumerate() {
            sqlx::query("INSERT INTO channels (name, kind, position) VALUES (?, ?, ?)")
                .bind(name)
                .bind(kind)
                .bind(position as i64)
                .execute(&self.pool)
                .await?;
        }
        Ok(())
    }

    pub async fn channels(&self) -> anyhow::Result<Vec<Channel>> {
        let rows: Vec<(i64, String, String, i64)> =
            sqlx::query_as("SELECT id, name, kind, position FROM channels ORDER BY position, id")
                .fetch_all(&self.pool)
                .await?;
        Ok(rows
            .into_iter()
            .map(|(id, name, kind, position)| Channel {
                id,
                name,
                kind: if kind == "voice" { ChannelKind::Voice } else { ChannelKind::Text },
                position: position as i32,
            })
            .collect())
    }

    pub async fn channel_kind(&self, id: ChannelId) -> anyhow::Result<Option<ChannelKind>> {
        let row: Option<(String,)> =
            sqlx::query_as("SELECT kind FROM channels WHERE id = ?").bind(id).fetch_optional(&self.pool).await?;
        Ok(row.map(|(k,)| if k == "voice" { ChannelKind::Voice } else { ChannelKind::Text }))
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
        let sent_at = now();
        let id = sqlx::query(
            "INSERT INTO messages (channel_id, author_uid, author_nickname, body, sent_at) VALUES (?, ?, ?, ?, ?)",
        )
        .bind(channel)
        .bind(uid)
        .bind(nickname)
        .bind(body)
        .bind(sent_at)
        .execute(&self.pool)
        .await?
        .last_insert_rowid();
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
