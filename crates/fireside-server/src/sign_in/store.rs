//! Who's signed in, and the roles that gives them.

use fireside_proto::RoleId;
use sqlx::SqliteConnection;

use super::backups::MAX_BACKUPS;
use super::oidc::Account;
use crate::db::{Db, now};

/// Someone who's signed in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedIn {
    pub uid: String,
    pub sub: String,
    pub name: String,
    pub admin: bool,
    pub groups: Vec<String>,
}

type Row = (String, String, String, bool, String);

fn from_row((uid, sub, name, admin, groups): Row) -> SignedIn {
    SignedIn { uid, sub, name, admin, groups: serde_json::from_str(&groups).unwrap_or_default() }
}

/// What came of [`Db::sign_in`].
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    SignedIn {
        /// Their roles changed.
        roles: bool,
    },
    /// The account is that of an identity banned for this reason, and this isn't one of its own.
    Banned(String),
    /// The same, but timed out, for this many more seconds.
    TimedOut(u32),
}

impl Db {
    /// Signs `uid` in as `account` until `expires_at`, with exactly `roles` for it. `uid` must
    /// have connected before. Call with `role_lock` held, like everything here that changes roles.
    pub async fn sign_in(
        &self,
        uid: &str,
        issuer: &str,
        account: &Account,
        roles: &[RoleId],
        expires_at: i64,
    ) -> anyhow::Result<Outcome> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        // Only a new identity is kept out by a ban on another of the account's. One that had the
        // account before isn't a way around the ban, and the ban list has its own entry for it:
        // banning somebody's spare identity mustn't shut out the one an administrator uses.
        let banned: Option<(String,)> = sqlx::query_as(
            "SELECT u.ban_reason FROM sign_ins s JOIN users u ON u.uid = s.uid
             WHERE s.issuer = ?1 AND s.sub = ?2 AND u.ban_reason IS NOT NULL
               AND NOT EXISTS (SELECT 1 FROM sign_ins WHERE uid = ?3 AND issuer = ?1 AND sub = ?2) LIMIT 1",
        )
        .bind(issuer)
        .bind(&account.sub)
        .bind(uid)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some((reason,)) = banned {
            return Ok(Outcome::Banned(reason));
        }
        // Nor is a new identity a way out of a timeout.
        let (until,): (Option<i64>,) = sqlx::query_as(
            "SELECT MAX(t.until) FROM sign_ins s JOIN timeouts t ON t.uid = s.uid
             WHERE s.issuer = ?1 AND s.sub = ?2
               AND NOT EXISTS (SELECT 1 FROM sign_ins WHERE uid = ?3 AND issuer = ?1 AND sub = ?2)",
        )
        .bind(issuer)
        .bind(&account.sub)
        .bind(uid)
        .fetch_one(&mut *tx)
        .await?;
        if let Some(left) = until.map(|until| until - now()).filter(|left| *left > 0) {
            return Ok(Outcome::TimedOut(left.try_into().unwrap_or(u32::MAX)));
        }
        sqlx::query(
            "INSERT OR REPLACE INTO sign_ins
                 (uid, issuer, sub, name, admin, groups, id_token, signed_in_at, expires_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(uid)
        .bind(issuer)
        .bind(&account.sub)
        .bind(&account.name)
        .bind(account.admin)
        .bind(serde_json::to_string(&account.groups)?)
        .bind(&account.id_token)
        .bind(now())
        .bind(expires_at)
        .execute(&mut *tx)
        .await?;
        // Its sealed copy goes with it, or it'd be left to an account they no longer use. If there's
        // no room it's dropped, and the app, which has it too, hears why when it sends it again.
        sqlx::query(
            "DELETE FROM identity_backups WHERE uid = ?3 AND NOT (issuer = ?1 AND sub = ?2)
               AND (SELECT COUNT(*) FROM identity_backups WHERE issuer = ?1 AND sub = ?2) >= ?4",
        )
        .bind(issuer)
        .bind(&account.sub)
        .bind(uid)
        .bind(MAX_BACKUPS)
        .execute(&mut *tx)
        .await?;
        sqlx::query("UPDATE identity_backups SET issuer = ?, sub = ? WHERE uid = ?")
            .bind(issuer)
            .bind(&account.sub)
            .bind(uid)
            .execute(&mut *tx)
            .await?;
        let mut changed = keep_only(&mut tx, uid, roles).await?;
        for role in roles {
            let given = sqlx::query("INSERT OR IGNORE INTO member_roles (uid, role_id) VALUES (?, ?)")
                .bind(uid)
                .bind(role)
                .execute(&mut *tx)
                .await?;
            // One they hold already stays theirs.
            if given.rows_affected() > 0 {
                changed = true;
                sqlx::query("INSERT OR IGNORE INTO sign_in_roles (uid, role_id) VALUES (?, ?)")
                    .bind(uid)
                    .bind(role)
                    .execute(&mut *tx)
                    .await?;
            }
        }
        tx.commit().await?;
        Ok(Outcome::SignedIn { roles: changed })
    }

    /// Whoever `uid` is signed in as at `issuer`, if they are.
    pub async fn signed_in(&self, uid: &str, issuer: &str) -> anyhow::Result<Option<SignedIn>> {
        let row: Option<Row> = sqlx::query_as(
            "SELECT uid, sub, name, admin, groups FROM sign_ins WHERE uid = ? AND issuer = ? AND expires_at > ?",
        )
        .bind(uid)
        .bind(issuer)
        .bind(now())
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(from_row))
    }

    /// Everyone signed in at `issuer`.
    pub async fn all_signed_in(&self, issuer: &str) -> anyhow::Result<Vec<SignedIn>> {
        let rows: Vec<Row> =
            sqlx::query_as("SELECT uid, sub, name, admin, groups FROM sign_ins WHERE issuer = ? AND expires_at > ?")
                .bind(issuer)
                .bind(now())
                .fetch_all(&self.pool)
                .await?;
        Ok(rows.into_iter().map(from_row).collect())
    }

    /// Who has a sign-in to end: it ran out, or isn't at `issuer` (everyone, with `None`).
    pub async fn lapsed_sign_ins(&self, issuer: Option<&str>) -> anyhow::Result<Vec<String>> {
        let rows: Vec<(String,)> = sqlx::query_as(
            "SELECT uid FROM sign_ins WHERE expires_at IS NOT NULL AND (expires_at <= ? OR issuer IS NOT ?)",
        )
        .bind(now())
        .bind(issuer)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(|(uid,)| uid).collect())
    }

    /// Ends `uid`'s sign-in and takes back the roles it gave. Returns the ID token they signed in
    /// with and whether they lost a role, if they were signed in.
    pub async fn end_sign_in(&self, uid: &str) -> anyhow::Result<Option<(String, bool)>> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let row: Option<(String,)> =
            sqlx::query_as("SELECT id_token FROM sign_ins WHERE uid = ? AND expires_at IS NOT NULL")
                .bind(uid)
                .fetch_optional(&mut *tx)
                .await?;
        let Some((id_token,)) = row else { return Ok(None) };
        sqlx::query("UPDATE sign_ins SET expires_at = NULL, id_token = '', groups = '[]', admin = 0 WHERE uid = ?")
            .bind(uid)
            .execute(&mut *tx)
            .await?;
        let changed = keep_only(&mut tx, uid, &[]).await?;
        tx.commit().await?;
        Ok(Some((id_token, changed)))
    }

    /// Takes back any role `uid` has for being signed in that isn't in `roles`.
    pub async fn limit_sign_in_roles(&self, uid: &str, roles: &[RoleId]) -> anyhow::Result<()> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        keep_only(&mut tx, uid, roles).await?;
        tx.commit().await?;
        Ok(())
    }
}

/// Notes that `uid` was given `role` some other way, or had it taken: signing in and out leaves it be.
pub async fn forget_role(tx: &mut SqliteConnection, uid: &str, role: RoleId) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM sign_in_roles WHERE uid = ? AND role_id = ?").bind(uid).bind(role).execute(tx).await?;
    Ok(())
}

async fn keep_only(tx: &mut SqliteConnection, uid: &str, roles: &[RoleId]) -> anyhow::Result<bool> {
    let held: Vec<(RoleId,)> =
        sqlx::query_as("SELECT role_id FROM sign_in_roles WHERE uid = ?").bind(uid).fetch_all(&mut *tx).await?;
    let mut changed = false;
    for (role,) in held.into_iter().filter(|(r,)| !roles.contains(r)) {
        forget_role(&mut *tx, uid, role).await?;
        sqlx::query("DELETE FROM member_roles WHERE uid = ? AND role_id = ?")
            .bind(uid)
            .bind(role)
            .execute(&mut *tx)
            .await?;
        changed = true;
    }
    Ok(changed)
}
