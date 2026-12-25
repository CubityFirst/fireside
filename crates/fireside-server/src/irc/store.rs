//! Database queries for the IRC gateway.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use fireside_proto::{ChannelId, KnownUser, TextMessage};
use sha2::{Digest, Sha256};

use crate::db::{Db, now, reply_from, reply_join};

/// What an IRC login needs to know about an identity.
pub struct Profile {
    pub known: KnownUser,
    pub ban_reason: Option<String>,
}

pub struct IrcPassword {
    pub id: i64,
    pub uid: String,
    pub nickname: String,
    pub label: String,
    pub created_at: i64,
    pub last_used: Option<i64>,
}

fn hash(token: &str) -> Vec<u8> {
    Sha256::digest(token.trim().as_bytes()).to_vec()
}

impl Db {
    /// Makes a new IRC password for `uid` and returns its id and the password. Only a hash is
    /// stored, so this is the one chance to see it.
    pub async fn create_irc_password(&self, uid: &str, label: &str) -> anyhow::Result<(i64, String)> {
        let mut raw = [0u8; 18];
        getrandom::fill(&mut raw).map_err(|e| anyhow::anyhow!("random: {e}"))?;
        let token = URL_SAFE_NO_PAD.encode(raw);
        let id = sqlx::query("INSERT INTO irc_passwords (uid, label, hash, created_at) VALUES (?, ?, ?, ?)")
            .bind(uid)
            .bind(label)
            .bind(hash(&token))
            .bind(now())
            .execute(&self.pool)
            .await?
            .last_insert_rowid();
        Ok((id, token))
    }

    /// The identity an IRC password belongs to, if it's a current one. Marks it used.
    pub async fn irc_login(&self, token: &str) -> anyhow::Result<Option<String>> {
        let hash = hash(token);
        let row: Option<(String,)> = sqlx::query_as("SELECT uid FROM irc_passwords WHERE hash = ?")
            .bind(&hash)
            .fetch_optional(&self.pool)
            .await?;
        if row.is_some() {
            sqlx::query("UPDATE irc_passwords SET last_used = ? WHERE hash = ?")
                .bind(now())
                .bind(&hash)
                .execute(&self.pool)
                .await?;
        }
        Ok(row.map(|(uid,)| uid))
    }

    /// Every IRC password, or just one identity's.
    pub async fn irc_passwords(&self, uid: Option<&str>) -> anyhow::Result<Vec<IrcPassword>> {
        let rows: Vec<(i64, String, String, String, i64, Option<i64>)> = sqlx::query_as(
            "SELECT p.id, p.uid, u.nickname, p.label, p.created_at, p.last_used
             FROM irc_passwords p JOIN users u ON u.uid = p.uid
             WHERE ?1 IS NULL OR p.uid = ?1 ORDER BY p.id",
        )
        .bind(uid)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(id, uid, nickname, label, created_at, last_used)| IrcPassword {
                id,
                uid,
                nickname,
                label,
                created_at,
                last_used,
            })
            .collect())
    }

    pub async fn revoke_irc_password(&self, id: i64) -> anyhow::Result<bool> {
        let done = sqlx::query("DELETE FROM irc_passwords WHERE id = ?").bind(id).execute(&self.pool).await?;
        Ok(done.rows_affected() > 0)
    }

    /// The identity as this server last saw it from the Fireside app (whose security level IRC
    /// logins are held to, as they can't prove one), and its ban, if any.
    pub async fn irc_profile(&self, uid: &str) -> anyhow::Result<Option<Profile>> {
        let Some(known) = self.known_user(uid).await? else { return Ok(None) };
        let (ban_reason,): (Option<String>,) =
            sqlx::query_as("SELECT ban_reason FROM users WHERE uid = ?").bind(uid).fetch_one(&self.pool).await?;
        Ok(Some(Profile { known, ban_reason }))
    }

    /// Identities that have connected before, matched by exact UID or by nickname (ignoring
    /// case), as `(uid, nickname)`.
    pub async fn find_users(&self, query: &str) -> anyhow::Result<Vec<(String, String)>> {
        let query = query.trim();
        let exact: Vec<(String, String)> =
            sqlx::query_as("SELECT uid, nickname FROM users WHERE uid = ?").bind(query).fetch_all(&self.pool).await?;
        if !exact.is_empty() {
            return Ok(exact);
        }
        Ok(sqlx::query_as("SELECT uid, nickname FROM users WHERE nickname = ? COLLATE NOCASE ORDER BY last_seen DESC")
            .bind(query)
            .fetch_all(&self.pool)
            .await?)
    }

    /// When a channel message was sent, in milliseconds (see migration 0008), if it's in that
    /// channel.
    pub async fn message_ms(&self, channel: ChannelId, id: i64) -> anyhow::Result<Option<i64>> {
        let row: Option<(i64,)> = sqlx::query_as("SELECT sent_ms FROM messages WHERE id = ? AND channel_id = ?")
            .bind(id)
            .bind(channel)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(|(ms,)| ms))
    }

    /// Up to `limit` messages of `channel` strictly between two [`Pos`]itions, oldest first:
    /// the newest such messages if `newest`, else the oldest.
    pub async fn history_between(
        &self,
        channel: ChannelId,
        after: Pos,
        before: Pos,
        limit: usize,
        newest: bool,
    ) -> anyhow::Result<Vec<Stored>> {
        macro_rules! between {
            ($order:literal) => {
                concat!(
                    "SELECT m.id, m.author_uid, m.author_nickname, m.body, m.sent_at, m.sent_ms,
                            m.reply_to, o.author_uid, o.author_nickname, o.body
                     FROM ",
                    reply_join!(),
                    " WHERE m.channel_id = ? AND (m.sent_ms, m.id) > (?, ?) AND (m.sent_ms, m.id) < (?, ?)
                     ORDER BY m.sent_ms ",
                    $order,
                    ", m.id ",
                    $order,
                    " LIMIT ?"
                )
            };
        }
        let sql = if newest { between!("DESC") } else { between!("ASC") };
        type Row = (i64, String, String, String, i64, i64, Option<i64>, Option<String>, Option<String>, Option<String>);
        let mut rows: Vec<Row> = sqlx::query_as(sql)
            .bind(channel)
            .bind(after.0)
            .bind(after.1)
            .bind(before.0)
            .bind(before.1)
            .bind(limit as i64)
            .fetch_all(&self.pool)
            .await?;
        if newest {
            rows.reverse();
        }
        let mut messages: Vec<Stored> = rows
            .into_iter()
            .map(|(id, author_uid, author_nickname, body, sent_at, ms, to, o_uid, o_nick, o_body)| Stored {
                // IRC shows the text; who it pinged only matters to the app.
                message: TextMessage {
                    id,
                    channel,
                    author_uid,
                    author_nickname,
                    body,
                    sent_at,
                    pings: Vec::new(),
                    mass: None,
                    role_pings: Vec::new(),
                    reply: reply_from((to, o_uid, o_nick, o_body)),
                    edited_at: None,
                    pinned: None,
                    reactions: Vec::new(),
                    attachments: Vec::new(),
                },
                ms,
            })
            .collect();
        self.add_attachments(messages.iter_mut().map(|s| &mut s.message)).await?;
        Ok(messages)
    }

    /// Every channel with messages, and when its latest was sent (ms).
    pub async fn latest_per_channel(&self) -> anyhow::Result<Vec<(ChannelId, i64)>> {
        // Looks up each channel's, rather than going through every message there is.
        Ok(sqlx::query_as(
            "SELECT id, ms FROM (SELECT id, (SELECT MAX(sent_ms) FROM messages WHERE channel_id = c.id) AS ms
                                 FROM channels c) WHERE ms IS NOT NULL",
        )
        .fetch_all(&self.pool)
        .await?)
    }

    /// How far `uid` has read `target` (ms), if it has said.
    pub async fn read_marker(&self, uid: &str, target: &str) -> anyhow::Result<Option<i64>> {
        let row: Option<(i64,)> = sqlx::query_as("SELECT read_ms FROM read_markers WHERE uid = ? AND target = ?")
            .bind(uid)
            .bind(target)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(|(ms,)| ms))
    }

    /// Moves `uid`'s read marker for `target` forward to `ms`, and with a channel's how far the app
    /// has it as read. Markers never move back. Returns the marker now stored, and whether this
    /// moved it.
    pub async fn set_read_marker(&self, uid: &str, target: &str, ms: i64) -> anyhow::Result<(i64, bool)> {
        let mut tx = self.reads.begin().await?;
        let done = sqlx::query(
            "INSERT INTO read_markers (uid, target, read_ms) VALUES (?, ?, ?)
             ON CONFLICT(uid, target) DO UPDATE SET read_ms = excluded.read_ms WHERE excluded.read_ms > read_ms",
        )
        .bind(uid)
        .bind(target)
        .bind(ms)
        .execute(&mut *tx)
        .await?;
        if let Some(channel) = target.strip_prefix("c:").and_then(|id| id.parse().ok()) {
            crate::reads::read_until(&mut tx, uid, channel, ms).await?;
        }
        let (stored,): (i64,) = sqlx::query_as("SELECT read_ms FROM read_markers WHERE uid = ? AND target = ?")
            .bind(uid)
            .bind(target)
            .fetch_one(&mut *tx)
            .await?;
        tx.commit().await?;
        self.reads_flush.soon();
        Ok((stored, done.rows_affected() > 0))
    }
}

/// A place in a channel's history: `(sent_ms, id)`. Messages are ordered by it.
pub type Pos = (i64, i64);

/// A channel message with its send time in milliseconds.
#[derive(Debug, Clone, PartialEq)]
pub struct Stored {
    pub message: TextMessage,
    pub ms: i64,
}

#[cfg(test)]
mod tests {
    use fireside_proto::{ChannelId, ChannelKind};

    use crate::test_db::TempDb;

    #[tokio::test]
    async fn message_times_are_unique_and_increasing_per_channel() {
        let (db, _guard) = TempDb::open().await;
        let general = db.channels().await.unwrap()[0].id;
        let other = db.create_channel("other", ChannelKind::Text, None).await.unwrap();
        let mut last = 0;
        for i in 0..20 {
            let m = db
                .insert_message(general, "a", "a", &format!("m{i}"), crate::db::Pings::default(), None)
                .await
                .unwrap();
            let ms = db.message_ms(general, m.id).await.unwrap().unwrap();
            assert!(ms > last, "{ms} after {last}");
            assert_eq!(m.sent_at, ms / 1000);
            last = ms;
        }
        let m = db.insert_message(other, "a", "a", "x", crate::db::Pings::default(), None).await.unwrap();
        // Not in that channel.
        assert_eq!(db.message_ms(general, m.id).await.unwrap(), None);
        let all = db.history_between(general, (i64::MIN, i64::MIN), (i64::MAX, i64::MAX), 100, false).await.unwrap();
        assert_eq!(all.len(), 20);
        let newest = db.history_between(general, (i64::MIN, i64::MIN), (i64::MAX, i64::MAX), 3, true).await.unwrap();
        let bodies: Vec<&str> = newest.iter().map(|s| s.message.body.as_str()).collect();
        assert_eq!(bodies, ["m17", "m18", "m19"]);
    }

    #[tokio::test]
    async fn the_latest_of_each_channel_with_messages() {
        let (db, _guard) = TempDb::open().await;
        let general = db.channels().await.unwrap()[0].id;
        assert_eq!(db.latest_per_channel().await.unwrap(), []);
        let mut ids = vec![general];
        for name in ["one", "two", "empty", "emptied", "gone"] {
            ids.push(db.create_channel(name, ChannelKind::Text, None).await.unwrap());
        }
        let mut last = 0;
        for i in 0..30 {
            let channel = ids[[0, 1, 0, 2, 4, 5][i % 6]];
            let pings = crate::db::Pings::default();
            last = db.insert_message(channel, "a", "a", "x", pings, None).await.unwrap().id;
        }
        sqlx::query("DELETE FROM messages WHERE id = ? OR channel_id = ?")
            .bind(last - 2)
            .bind(ids[4])
            .execute(&db.pool)
            .await
            .unwrap();
        db.delete_channel(ids[5]).await.unwrap();
        // As going through every message has it.
        let all = "SELECT channel_id, MAX(sent_ms) FROM messages GROUP BY channel_id";
        let expected: Vec<(ChannelId, i64)> = sqlx::query_as(all).fetch_all(&db.pool).await.unwrap();
        let mut latest = db.latest_per_channel().await.unwrap();
        latest.sort();
        assert_eq!(latest, expected);
        assert_eq!(latest.iter().map(|(id, _)| *id).collect::<Vec<_>>(), ids[..3]);
    }

    #[tokio::test]
    async fn read_markers_only_move_forward() {
        let (db, _guard) = TempDb::open().await;
        db.upsert_user("ash", &[0; 32], "ash", 8).await.unwrap();
        assert_eq!(db.read_marker("ash", "c:1").await.unwrap(), None);
        assert_eq!(db.set_read_marker("ash", "c:1", 1000).await.unwrap(), (1000, true));
        assert_eq!(db.set_read_marker("ash", "c:1", 500).await.unwrap(), (1000, false));
        assert_eq!(db.set_read_marker("ash", "c:1", 1000).await.unwrap(), (1000, false));
        assert_eq!(db.set_read_marker("ash", "c:1", 2000).await.unwrap(), (2000, true));
        assert_eq!(db.read_marker("ash", "c:1").await.unwrap(), Some(2000));
        assert_eq!(db.read_marker("ash", "c:2").await.unwrap(), None);
    }
}
