//! Sealed copies of people's identities, kept for the accounts they sign in with (see
//! [`fireside_proto::sign_in`]). Nothing here can open one: that takes the recovery code, which
//! never leaves its owner's devices.

use fireside_identity::backup::Backup;
use fireside_proto::sign_in::{Code, Found};

use super::LINK_EXPIRED;
use super::oidc::Account;
use crate::Ctx;
use crate::db::Db;

/// Identities one account can have backups of.
pub(super) const MAX_BACKUPS: i64 = 16;

/// What a code that was handed in is good for.
#[derive(Debug)]
pub enum HandedIn {
    /// Signing in as this. The code is used up.
    Account(Account),
    /// The account has these other identities here. The code stays good, for one of them or for
    /// whoever handed it in.
    Found(Vec<Found>),
}

impl Ctx {
    /// What `uid` gets for `code`, or `None` if it isn't good (any more).
    pub async fn redeem(&self, uid: &str, code: &Code) -> anyhow::Result<Option<HandedIn>> {
        let Some(sign_in) = &self.sign_in else { return Ok(None) };
        let Some((asked, account)) = sign_in.answered(&code.code) else { return Ok(None) };
        let issuer = sign_in.provider.issuer();
        let backups = self.db.backups_of(issuer, &account.sub).await?;
        // Whoever asked for the link, or an identity the account brought back with it: that one was
        // signed in with this very account before.
        let theirs = backups.iter().any(|b| b.uid == uid);
        if asked != uid && !theirs {
            return Ok(None);
        }
        if !code.as_new && !theirs && !self.db.had_account(uid, issuer, &account.sub).await? {
            let mut found = Vec::new();
            for b in backups.into_iter().filter(|b| Backup::from_bytes(&b.backup).is_ok_and(|b| !b.is_removal())) {
                let known = self.db.known_user(&b.uid).await?;
                let (nickname, avatar, profile) = known.map(|u| (u.nickname, u.avatar, u.profile)).unwrap_or_default();
                found.push(Found { backup: b.backup, nickname, counter: b.counter, avatar, profile });
            }
            if !found.is_empty() {
                sign_in.extend(&code.code);
                return Ok(Some(HandedIn::Found(found)));
            }
        }
        Ok(sign_in.take(&code.code).map(HandedIn::Account))
    }

    /// `ClientMsg::StoreBackup` from a session of `uid`. Returns why it wasn't taken.
    pub async fn store_backup(&self, uid: &str, backup: &[u8]) -> anyhow::Result<Option<String>> {
        let Some(sign_in) = &self.sign_in else { return Ok(Some(super::NOT_OFFERED.to_owned())) };
        let Some(backup) = Backup::from_bytes(backup).ok().filter(|b| b.uid().to_string() == uid) else {
            return Ok(Some("That isn't a backup of your identity.".to_owned()));
        };
        // Signing in and out holds it too, so that this goes to the account they have now.
        let _guard = self.role_lock.lock().await;
        let issuer = sign_in.provider.issuer();
        let Some(account) = self.db.signed_in(uid, issuer).await? else {
            return Ok(Some(LINK_EXPIRED.to_owned()));
        };
        if !self.db.store_backup(uid, issuer, &account.sub, &backup).await? {
            return Ok(Some(format!(
                "Your account already has backups of {MAX_BACKUPS} identities here, so this one wasn't added."
            )));
        }
        // Also if there was a newer one: that's what they should have.
        self.tell_sign_in(uid).await?;
        Ok(None)
    }
}

/// A sealed copy, as it's stored.
struct Kept {
    uid: String,
    backup: Vec<u8>,
    counter: u64,
}

impl Db {
    /// What's kept for an account.
    async fn backups_of(&self, issuer: &str, sub: &str) -> anyhow::Result<Vec<Kept>> {
        let rows: Vec<(String, Vec<u8>, i64)> = sqlx::query_as(
            "SELECT uid, backup, counter FROM identity_backups WHERE issuer = ? AND sub = ? ORDER BY made_at DESC",
        )
        .bind(issuer)
        .bind(sub)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(|(uid, backup, c)| Kept { uid, backup, counter: c.cast_unsigned() }).collect())
    }

    /// The sealed copy of `uid`.
    pub async fn backup(&self, uid: &str) -> anyhow::Result<Option<Vec<u8>>> {
        let row: Option<(Vec<u8>,)> = sqlx::query_as("SELECT backup FROM identity_backups WHERE uid = ?")
            .bind(uid)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(|(backup,)| backup))
    }

    /// Keeps `backup` for this account, unless there's a newer one. Returns `false` if the account
    /// has too many already.
    async fn store_backup(&self, uid: &str, issuer: &str, sub: &str, backup: &Backup) -> anyhow::Result<bool> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        // One that's there already can always be replaced.
        let (others, here): (i64, i64) = sqlx::query_as(
            "SELECT (SELECT COUNT(*) FROM identity_backups WHERE issuer = ? AND sub = ?),
                    (SELECT COUNT(*) FROM identity_backups WHERE uid = ?)",
        )
        .bind(issuer)
        .bind(sub)
        .bind(uid)
        .fetch_one(&mut *tx)
        .await?;
        if here == 0 && others >= MAX_BACKUPS {
            return Ok(false);
        }
        // In the order of `Backup::is_newer_than`. The account needs no change: signing in moves it.
        sqlx::query(
            "INSERT INTO identity_backups (uid, issuer, sub, backup, made_at) VALUES (?, ?, ?, ?, ?)
             ON CONFLICT (uid) DO UPDATE SET backup = excluded.backup, made_at = excluded.made_at
             WHERE (excluded.made_at, excluded.backup) > (identity_backups.made_at, identity_backups.backup)",
        )
        .bind(uid)
        .bind(issuer)
        .bind(sub)
        .bind(backup.as_bytes())
        .bind(backup.made_at())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Remembers the proof-of-work counter `uid` connected with, if there's a sealed copy of them:
    /// that has the one from when it was made.
    pub async fn note_counter(&self, uid: &str, counter: u64) -> anyhow::Result<()> {
        sqlx::query("UPDATE identity_backups SET counter = ?1 WHERE uid = ?2 AND counter != ?1")
            .bind(counter.cast_signed())
            .bind(uid)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Whether `uid` has ever signed in with this account here (and no other since).
    async fn had_account(&self, uid: &str, issuer: &str, sub: &str) -> anyhow::Result<bool> {
        let row: Option<(i64,)> = sqlx::query_as("SELECT 1 FROM sign_ins WHERE uid = ? AND issuer = ? AND sub = ?")
            .bind(uid)
            .bind(issuer)
            .bind(sub)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.is_some())
    }
}
