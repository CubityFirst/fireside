//! Database queries for the IRC gateway.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use fireside_proto::KnownUser;
use sha2::{Digest, Sha256};

use crate::db::{Db, now};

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

    pub async fn touch_user(&self, uid: &str) -> anyhow::Result<()> {
        sqlx::query("UPDATE users SET last_seen = ? WHERE uid = ?").bind(now()).bind(uid).execute(&self.pool).await?;
        Ok(())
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

    /// Banned identities, as `(uid, nickname, reason)`.
    pub async fn banned(&self) -> anyhow::Result<Vec<(String, String, String)>> {
        Ok(sqlx::query_as("SELECT uid, nickname, ban_reason FROM users WHERE ban_reason IS NOT NULL ORDER BY nickname")
            .fetch_all(&self.pool)
            .await?)
    }

    /// Lifts a ban. False if the identity wasn't banned.
    pub async fn unban(&self, uid: &str) -> anyhow::Result<bool> {
        let done = sqlx::query("UPDATE users SET ban_reason = NULL WHERE uid = ? AND ban_reason IS NOT NULL")
            .bind(uid)
            .execute(&self.pool)
            .await?;
        Ok(done.rows_affected() > 0)
    }
}
