//! Store and forward for end-to-end encrypted direct messages.
//!
//! The server never sees inside a message. It keeps each one for its recipient until they
//! acknowledge it (or it expires), delivers it live if they're online, and otherwise hands it
//! over on their next connect.

use std::sync::Arc;
use std::time::{Duration, Instant};

use fireside_identity::Uid;
use fireside_proto::dm::{DM_BATCH, MAX_SEALED_DM};
use fireside_proto::{Dm, DmRejectReason, SealedDm, ServerMsg};
use tokio::sync::mpsc::UnboundedSender;

use crate::Ctx;
use crate::db::{Db, now};

/// Messages a session can send in a burst.
const BURST: f64 = 20.0;
/// Sustained sending rate, messages per second.
const REFILL_PER_SEC: f64 = 1.0;
/// How often expired messages are swept.
const PURGE_EVERY: Duration = Duration::from_secs(60 * 60);

/// The server's DM options, copied out of the config.
#[derive(Debug, Clone, Copy)]
pub struct Settings {
    pub enabled: bool,
    pub max_queued: u32,
    pub max_per_sender: u32,
}

impl Settings {
    pub fn of(ctx: &Ctx) -> Self {
        let config = ctx.config();
        Self {
            enabled: config.direct_messages,
            max_queued: config.dm_max_queued,
            max_per_sender: config.dm_max_per_sender,
        }
    }
}

/// Per-session token bucket for sending DMs.
pub struct Limiter {
    tokens: f64,
    last: Instant,
}

impl Default for Limiter {
    fn default() -> Self {
        Self { tokens: BURST, last: Instant::now() }
    }
}

impl Limiter {
    fn take(&mut self, now: Instant) -> bool {
        let elapsed = now.saturating_duration_since(self.last).as_secs_f64();
        self.last = now;
        self.tokens = (self.tokens + elapsed * REFILL_PER_SEC).min(BURST);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

type DmRow = (i64, String, Vec<u8>, i64, Vec<u8>, Vec<u8>, i64);

fn dm_from_row((id, from_uid, from_public_key, format, nonce, ciphertext, stored_at): DmRow) -> Option<Dm> {
    Some(Dm {
        id,
        from_uid,
        from_public_key: from_public_key.try_into().ok()?,
        sealed: SealedDm { format: u8::try_from(format).ok()?, nonce: nonce.try_into().ok()?, ciphertext },
        stored_at,
    })
}

impl Db {
    /// True if `uid` has connected here before and isn't banned.
    pub async fn dm_recipient_known(&self, uid: &str) -> anyhow::Result<bool> {
        let row: Option<(i64,)> = sqlx::query_as("SELECT 1 FROM users WHERE uid = ? AND ban_reason IS NULL")
            .bind(uid)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.is_some())
    }

    /// The ed25519 key `uid` connected with, for their [`fireside_proto::UserInfo`].
    pub async fn user_public_key(&self, uid: &str) -> anyhow::Result<Option<[u8; 32]>> {
        let row: Option<(Vec<u8>,)> =
            sqlx::query_as("SELECT public_key FROM users WHERE uid = ?").bind(uid).fetch_optional(&self.pool).await?;
        Ok(row.and_then(|(key,)| key.try_into().ok()))
    }

    pub async fn dm_queued(&self, recipient: &str) -> anyhow::Result<i64> {
        let (n,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM direct_messages WHERE recipient_uid = ?")
            .bind(recipient)
            .fetch_one(&self.pool)
            .await?;
        Ok(n)
    }

    /// How many undelivered DMs `sender` has left for `recipient`.
    pub async fn dm_queued_from(&self, recipient: &str, sender: &str) -> anyhow::Result<i64> {
        let (n,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM direct_messages WHERE recipient_uid = ? AND sender_uid = ?")
                .bind(recipient)
                .bind(sender)
                .fetch_one(&self.pool)
                .await?;
        Ok(n)
    }

    /// Stores a DM and returns its id.
    pub async fn store_dm(
        &self,
        sender: &str,
        recipient: &str,
        sealed: &SealedDm,
        stored_at: i64,
    ) -> anyhow::Result<i64> {
        let id = sqlx::query(
            "INSERT INTO direct_messages (recipient_uid, sender_uid, format, nonce, ciphertext, stored_at)
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(recipient)
        .bind(sender)
        .bind(sealed.format as i64)
        .bind(&sealed.nonce[..])
        .bind(&sealed.ciphertext)
        .bind(stored_at)
        .execute(&self.pool)
        .await?
        .last_insert_rowid();
        Ok(id)
    }

    /// Everything waiting for `recipient`, oldest first, with each sender's key.
    pub async fn pending_dms(&self, recipient: &str) -> anyhow::Result<Vec<Dm>> {
        let rows: Vec<DmRow> = sqlx::query_as(
            "SELECT d.id, d.sender_uid, u.public_key, d.format, d.nonce, d.ciphertext, d.stored_at
             FROM direct_messages d JOIN users u ON u.uid = d.sender_uid
             WHERE d.recipient_uid = ? ORDER BY d.id",
        )
        .bind(recipient)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().filter_map(dm_from_row).collect())
    }

    /// Deletes DMs `recipient` has collected. Ids belonging to anyone else are ignored.
    pub async fn ack_dms(&self, recipient: &str, ids: &[i64]) -> anyhow::Result<u64> {
        let mut deleted = 0;
        let mut tx = self.pool.begin().await?;
        for id in ids {
            deleted += sqlx::query("DELETE FROM direct_messages WHERE recipient_uid = ? AND id = ?")
                .bind(recipient)
                .bind(id)
                .execute(&mut *tx)
                .await?
                .rows_affected();
        }
        tx.commit().await?;
        Ok(deleted)
    }

    /// Deletes DMs stored before `cutoff` (Unix seconds).
    pub async fn purge_dms(&self, cutoff: i64) -> anyhow::Result<u64> {
        let done =
            sqlx::query("DELETE FROM direct_messages WHERE stored_at < ?").bind(cutoff).execute(&self.pool).await?;
        Ok(done.rows_affected())
    }
}

/// Checks and stores a DM from `sender`. Returns the stored message for live delivery, or why
/// it was refused.
pub async fn accept(
    db: &Db,
    settings: Settings,
    limiter: &mut Limiter,
    sender: (&str, [u8; 32]),
    to: &str,
    sealed: SealedDm,
) -> anyhow::Result<Result<Dm, DmRejectReason>> {
    let (sender_uid, sender_key) = sender;
    if !settings.enabled {
        return Ok(Err(DmRejectReason::Disabled));
    }
    if !limiter.take(Instant::now()) {
        return Ok(Err(DmRejectReason::RateLimited));
    }
    let size_ok = sealed.ciphertext.len() > fireside_identity::dm::TAG_LEN && sealed.ciphertext.len() <= MAX_SEALED_DM;
    if !size_ok || to == sender_uid || Uid::parse(to).is_none() {
        return Ok(Err(DmRejectReason::Invalid));
    }
    if !db.dm_recipient_known(to).await? {
        return Ok(Err(DmRejectReason::UnknownRecipient));
    }
    if db.dm_queued_from(to, sender_uid).await? >= settings.max_per_sender as i64 {
        return Ok(Err(DmRejectReason::TooManyFromYou));
    }
    if db.dm_queued(to).await? >= settings.max_queued as i64 {
        return Ok(Err(DmRejectReason::InboxFull));
    }
    let stored_at = now();
    let id = db.store_dm(sender_uid, to, &sealed, stored_at).await?;
    Ok(Ok(Dm { id, from_uid: sender_uid.to_owned(), from_public_key: sender_key, sealed, stored_at }))
}

/// Handles [`fireside_proto::ClientMsg::SendDm`]: stores it, answers the sender, and pushes it
/// to the recipient if they're online.
pub async fn send(
    ctx: &Ctx,
    limiter: &mut Limiter,
    sender: (&str, [u8; 32]),
    reply: &UnboundedSender<ServerMsg>,
    to: String,
    sealed: SealedDm,
) -> anyhow::Result<()> {
    let nonce = sealed.nonce;
    match accept(&ctx.db, Settings::of(ctx), limiter, sender, &to, sealed).await? {
        Ok(dm) => {
            for tx in ctx.hub.senders_for_uid(&to) {
                let _ = tx.send(ServerMsg::DirectMessages(vec![dm.clone()]));
            }
            let _ = reply.send(ServerMsg::DmStored { to, nonce });
        }
        Err(reason) => {
            tracing::debug!(from = sender.0, %to, "DM refused: {reason}");
            let _ = reply.send(ServerMsg::DmRejected { to, nonce, reason });
        }
    }
    Ok(())
}

/// Sends everything queued for `uid`, right after the welcome.
pub async fn deliver_pending(ctx: &Ctx, uid: &str, tx: &UnboundedSender<ServerMsg>) -> anyhow::Result<()> {
    let pending = ctx.db.pending_dms(uid).await?;
    for batch in pending.chunks(DM_BATCH) {
        let _ = tx.send(ServerMsg::DirectMessages(batch.to_vec()));
    }
    Ok(())
}

/// Deletes expired DMs now and every hour after.
pub async fn purge_loop(ctx: Arc<Ctx>) {
    let mut tick = tokio::time::interval(PURGE_EVERY);
    loop {
        tick.tick().await;
        let days = ctx.config().dm_retention_days as i64;
        match ctx.db.purge_dms(now() - days * 86_400).await {
            Ok(0) => {}
            Ok(n) => tracing::info!("deleted {n} expired direct messages"),
            Err(e) => tracing::warn!("purging direct messages: {e:#}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDb {
        db: Db,
        path: std::path::PathBuf,
    }

    impl Drop for TempDb {
        fn drop(&mut self) {
            for suffix in ["", "-wal", "-shm"] {
                let _ = std::fs::remove_file(format!("{}{suffix}", self.path.display()));
            }
        }
    }

    async fn temp_db() -> TempDb {
        let mut tag = [0u8; 8];
        getrandom::fill(&mut tag).unwrap();
        let path = std::env::temp_dir().join(format!("fireside-dm-test-{}.db", hex::encode(tag)));
        TempDb { db: Db::open(&path).await.unwrap(), path }
    }

    /// A registered user with a made-up key, as the handshake would leave them.
    async fn user(db: &Db, name: &str) -> (String, [u8; 32]) {
        let id = fireside_identity::Identity::generate(name).unwrap();
        let uid = id.uid().to_string();
        assert_eq!(db.upsert_user(&uid, &id.public_key(), name, 8).await.unwrap().ban, None);
        (uid, id.public_key())
    }

    fn sealed(byte: u8) -> SealedDm {
        SealedDm { format: 1, nonce: [byte; 24], ciphertext: vec![byte; 64] }
    }

    const ON: Settings = Settings { enabled: true, max_queued: 500, max_per_sender: 100 };

    #[tokio::test]
    async fn stores_delivers_and_deletes_on_ack() {
        let t = temp_db().await;
        let alice = user(&t.db, "alice").await;
        let bob = user(&t.db, "bob").await;
        let mut limiter = Limiter::default();

        let dm = accept(&t.db, ON, &mut limiter, (&alice.0, alice.1), &bob.0, sealed(1)).await.unwrap().unwrap();
        assert_eq!(dm.from_uid, alice.0);
        assert_eq!(dm.from_public_key, alice.1);
        accept(&t.db, ON, &mut limiter, (&alice.0, alice.1), &bob.0, sealed(2)).await.unwrap().unwrap();

        // What's delivered on connect matches what was pushed live, oldest first.
        let pending = t.db.pending_dms(&bob.0).await.unwrap();
        assert_eq!(pending.len(), 2);
        assert_eq!(pending[0], dm);
        assert_eq!(pending[1].sealed, sealed(2));
        assert!(t.db.pending_dms(&alice.0).await.unwrap().is_empty());

        // Only the recipient's acknowledgement deletes.
        assert_eq!(t.db.ack_dms(&alice.0, &[pending[0].id]).await.unwrap(), 0);
        assert_eq!(t.db.ack_dms(&bob.0, &[pending[0].id]).await.unwrap(), 1);
        assert_eq!(t.db.pending_dms(&bob.0).await.unwrap(), vec![pending[1].clone()]);
        // Acknowledging twice (the same DM through a second connection) is harmless.
        assert_eq!(t.db.ack_dms(&bob.0, &[pending[0].id, pending[1].id]).await.unwrap(), 1);
        assert_eq!(t.db.dm_queued(&bob.0).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn expired_messages_are_purged() {
        let t = temp_db().await;
        let alice = user(&t.db, "alice").await;
        let bob = user(&t.db, "bob").await;
        let day = 86_400;
        let t0 = now();
        t.db.store_dm(&alice.0, &bob.0, &sealed(1), t0 - 31 * day).await.unwrap();
        t.db.store_dm(&alice.0, &bob.0, &sealed(2), t0 - 29 * day).await.unwrap();
        assert_eq!(t.db.purge_dms(t0 - 30 * day).await.unwrap(), 1);
        let left = t.db.pending_dms(&bob.0).await.unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].sealed, sealed(2));
    }

    #[tokio::test]
    async fn refuses_what_it_should() {
        let t = temp_db().await;
        let alice = user(&t.db, "alice").await;
        let bob = user(&t.db, "bob").await;
        let a = (alice.0.as_str(), alice.1);
        let mut limiter = Limiter::default();
        let off = Settings { enabled: false, ..ON };
        let reject = |r: anyhow::Result<Result<Dm, DmRejectReason>>| r.unwrap().unwrap_err();

        assert_eq!(reject(accept(&t.db, off, &mut limiter, a, &bob.0, sealed(1)).await), DmRejectReason::Disabled);
        assert_eq!(reject(accept(&t.db, ON, &mut limiter, a, &alice.0, sealed(1)).await), DmRejectReason::Invalid);
        let huge = SealedDm { ciphertext: vec![0; MAX_SEALED_DM + 1], ..sealed(1) };
        assert_eq!(reject(accept(&t.db, ON, &mut limiter, a, &bob.0, huge).await), DmRejectReason::Invalid);
        let stranger = fireside_identity::Identity::generate("stranger").unwrap().uid().to_string();
        assert_eq!(
            reject(accept(&t.db, ON, &mut limiter, a, &stranger, sealed(1)).await),
            DmRejectReason::UnknownRecipient
        );
        t.db.ban(&bob.0, "spam").await.unwrap();
        assert_eq!(
            reject(accept(&t.db, ON, &mut limiter, a, &bob.0, sealed(1)).await),
            DmRejectReason::UnknownRecipient
        );
        assert!(t.db.pending_dms(&bob.0).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn caps_the_queue_per_recipient() {
        let t = temp_db().await;
        let alice = user(&t.db, "alice").await;
        let bob = user(&t.db, "bob").await;
        let carol = user(&t.db, "carol").await;
        let small = Settings { max_queued: 3, ..ON };
        let mut limiter = Limiter::default();
        for i in 0..3 {
            accept(&t.db, small, &mut limiter, (&alice.0, alice.1), &bob.0, sealed(i)).await.unwrap().unwrap();
        }
        let full = accept(&t.db, small, &mut limiter, (&alice.0, alice.1), &bob.0, sealed(9)).await.unwrap();
        assert_eq!(full, Err(DmRejectReason::InboxFull));
        // Someone else's inbox is unaffected, and collecting makes room.
        accept(&t.db, small, &mut limiter, (&alice.0, alice.1), &carol.0, sealed(1)).await.unwrap().unwrap();
        let ids: Vec<i64> = t.db.pending_dms(&bob.0).await.unwrap().iter().map(|d| d.id).collect();
        t.db.ack_dms(&bob.0, &ids).await.unwrap();
        accept(&t.db, small, &mut limiter, (&alice.0, alice.1), &bob.0, sealed(9)).await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn caps_the_queue_per_sender() {
        let t = temp_db().await;
        let alice = user(&t.db, "alice").await;
        let bob = user(&t.db, "bob").await;
        let carol = user(&t.db, "carol").await;
        let capped = Settings { max_queued: 5, max_per_sender: 2, ..ON };
        let mut limiter = Limiter::default();
        let mut send = async |from: &(String, [u8; 32]), to: &str, byte| {
            accept(&t.db, capped, &mut limiter, (&from.0, from.1), to, sealed(byte)).await.unwrap()
        };
        send(&alice, &bob.0, 1).await.unwrap();
        send(&alice, &bob.0, 2).await.unwrap();
        assert_eq!(send(&alice, &bob.0, 3).await, Err(DmRejectReason::TooManyFromYou));
        // Alice's share is used up, but there's still room for Carol, and Alice can still reach Carol.
        send(&carol, &bob.0, 1).await.unwrap();
        send(&alice, &carol.0, 1).await.unwrap();
        // Bob collecting Alice's messages frees her share.
        let ids: Vec<i64> =
            t.db.pending_dms(&bob.0).await.unwrap().iter().filter(|d| d.from_uid == alice.0).map(|d| d.id).collect();
        t.db.ack_dms(&bob.0, &ids).await.unwrap();
        send(&alice, &bob.0, 3).await.unwrap();
    }

    #[test]
    fn rate_limit_allows_a_burst_then_refills() {
        let mut limiter = Limiter::default();
        let t0 = limiter.last;
        for _ in 0..BURST as usize {
            assert!(limiter.take(t0));
        }
        assert!(!limiter.take(t0));
        assert!(limiter.take(t0 + Duration::from_secs_f64(1.0 / REFILL_PER_SEC)));
        assert!(!limiter.take(t0 + Duration::from_secs_f64(1.0 / REFILL_PER_SEC)));
    }
}
