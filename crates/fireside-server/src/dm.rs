//! Store and forward for end-to-end encrypted direct messages.
//!
//! The server never sees inside a message. It keeps each one for its recipient until they
//! acknowledge it (or it expires), delivers it live if they're online, and otherwise hands it
//! over on their next connect.
//!
//! What keeps one member from using this against another:
//!
//! - **Sending is rate-limited per identity** ([`Limiters`]), not per connection, so a second
//!   device or a reconnect doesn't buy a fresh burst.
//! - **An inbox has a size, and each sender a share of it.** Newcomers (see
//!   [`Settings::newcomer_secs`]) get a small share each and a small slice of the inbox between
//!   them, so identities made for the purpose can't fill it and shut everyone else out.
//! - **A ban empties the banned identity's outbox**: what they left for people is deleted, as
//!   their scheduled messages are, and nothing more is taken from them.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use fireside_identity::Uid;
use fireside_proto::attachment::MAX_PER_MESSAGE;
use fireside_proto::dm::{DM_BATCH, MAX_DM_ACKS, MAX_SEALED_DM};
use fireside_proto::{AttachmentId, Dm, DmRejectReason, SealedDm, ServerMsg};
use sqlx::SqliteExecutor;

use crate::Ctx;
use crate::db::{Db, now};
use crate::outbox::Sender;

/// Messages an identity can send in a burst.
const BURST: f64 = 20.0;
/// Sustained sending rate, messages per second.
const REFILL_PER_SEC: f64 = 1.0;
/// Rate limit buckets kept before the ones that have refilled are dropped.
const SWEEP_AT: usize = 256;
/// How often expired messages are swept.
const PURGE_EVERY: Duration = Duration::from_secs(60 * 60);

/// The server's DM options, copied out of the config.
#[derive(Debug, Clone, Copy)]
pub struct Settings {
    pub enabled: bool,
    pub max_queued: u32,
    pub max_per_sender: u32,
    /// How long after first connecting here someone still counts as a newcomer, in seconds.
    /// Zero: nobody does.
    pub newcomer_secs: i64,
    /// A newcomer's share of one inbox, in place of `max_per_sender`.
    pub max_per_newcomer: u32,
    /// How much of one inbox all newcomers can hold between them.
    pub max_from_newcomers: u32,
}

impl Settings {
    pub fn of(ctx: &Ctx) -> Self {
        let config = ctx.config();
        Self {
            enabled: config.direct_messages,
            max_queued: config.dm_max_queued,
            max_per_sender: config.dm_max_per_sender,
            newcomer_secs: i64::from(config.dm_newcomer_days) * 86_400,
            max_per_newcomer: config.dm_max_per_newcomer,
            max_from_newcomers: config.dm_max_from_newcomers,
        }
    }
}

/// One identity's token bucket for sending DMs.
struct Bucket {
    tokens: f64,
    last: Instant,
}

impl Bucket {
    /// Tokens it holds at `now`.
    fn level(&self, now: Instant) -> f64 {
        let elapsed = now.saturating_duration_since(self.last).as_secs_f64();
        (self.tokens + elapsed * REFILL_PER_SEC).min(BURST)
    }

    fn take(&mut self, now: Instant) -> bool {
        self.tokens = self.level(now);
        self.last = now;
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

/// The DM rate limit: one bucket per identity. Every session of an identity draws on the same
/// one, and it stays when they disconnect, so neither a second device nor a reconnect gets a
/// fresh burst.
#[derive(Default)]
pub struct Limiters {
    buckets: Mutex<Buckets>,
}

#[derive(Default)]
struct Buckets {
    by_uid: HashMap<String, Bucket>,
    /// How many buckets there are before the next sweep.
    sweep_at: usize,
}

impl Limiters {
    fn take(&self, uid: &str, now: Instant) -> bool {
        let mut buckets = self.buckets.lock().unwrap();
        // A bucket that has refilled says the same as no bucket, so those go. Sweeping only
        // once the map has doubled keeps this cheap however many identities send.
        if buckets.by_uid.len() >= buckets.sweep_at.max(SWEEP_AT) {
            buckets.by_uid.retain(|_, b| b.level(now) < BURST);
            buckets.sweep_at = buckets.by_uid.len() * 2;
        }
        if let Some(bucket) = buckets.by_uid.get_mut(uid) {
            return bucket.take(now);
        }
        buckets.by_uid.insert(uid.to_owned(), Bucket { tokens: BURST - 1.0, last: now });
        true
    }
}

/// What's waiting for one recipient.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Inbox {
    pub total: i64,
    /// From the sender asked about.
    pub from_sender: i64,
    /// From everyone who is still a newcomer.
    pub from_newcomers: i64,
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

/// When `uid` first connected here (Unix seconds), if they have and aren't banned.
async fn member_since(db: impl SqliteExecutor<'_>, uid: &str) -> anyhow::Result<Option<i64>> {
    let row: Option<(i64,)> = sqlx::query_as("SELECT first_seen FROM users WHERE uid = ? AND ban_reason IS NULL")
        .bind(uid)
        .fetch_optional(db)
        .await?;
    Ok(row.map(|(first_seen,)| first_seen))
}

/// The undelivered DMs waiting for `recipient`: how many, how many of them `sender` left, and
/// how many came from people who first connected after `newcomers_since`.
async fn inbox(
    db: impl SqliteExecutor<'_>,
    recipient: &str,
    sender: &str,
    newcomers_since: i64,
) -> anyhow::Result<Inbox> {
    let (total, from_sender, from_newcomers): (i64, i64, i64) = sqlx::query_as(
        "SELECT COUNT(*), COALESCE(SUM(d.sender_uid = ?), 0), COALESCE(SUM(u.first_seen > ?), 0)
         FROM direct_messages d JOIN users u ON u.uid = d.sender_uid
         WHERE d.recipient_uid = ?",
    )
    .bind(sender)
    .bind(newcomers_since)
    .bind(recipient)
    .fetch_one(db)
    .await?;
    Ok(Inbox { total, from_sender, from_newcomers })
}

/// Stores a DM and returns its id.
async fn store(
    db: impl SqliteExecutor<'_>,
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
    .execute(db)
    .await?
    .last_insert_rowid();
    Ok(id)
}

impl Db {
    /// The ed25519 key `uid` connected with, for their [`fireside_proto::UserInfo`].
    pub async fn user_public_key(&self, uid: &str) -> anyhow::Result<Option<[u8; 32]>> {
        let row: Option<(Vec<u8>,)> =
            sqlx::query_as("SELECT public_key FROM users WHERE uid = ?").bind(uid).fetch_optional(&self.pool).await?;
        Ok(row.and_then(|(key,)| key.try_into().ok()))
    }

    /// Stores a DM and returns its id.
    pub async fn store_dm(
        &self,
        sender: &str,
        recipient: &str,
        sealed: &SealedDm,
        stored_at: i64,
    ) -> anyhow::Result<i64> {
        store(&self.pool, sender, recipient, sealed, stored_at).await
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

    /// Deletes DMs `recipient` has collected. Ids belonging to anyone else are ignored, and so
    /// is everything after the first [`MAX_DM_ACKS`]: the list comes straight from a client, and
    /// what it leaves out is simply delivered again.
    pub async fn ack_dms(&self, recipient: &str, ids: &[i64]) -> anyhow::Result<u64> {
        let ids = &ids[..ids.len().min(MAX_DM_ACKS)];
        if ids.is_empty() {
            return Ok(0);
        }
        let mut query = sqlx::QueryBuilder::new("DELETE FROM direct_messages WHERE recipient_uid = ");
        query.push_bind(recipient).push(" AND id IN (");
        let mut list = query.separated(", ");
        for id in ids {
            list.push_bind(*id);
        }
        list.push_unseparated(")");
        Ok(query.build().execute(&self.pool).await?.rows_affected())
    }

    /// Deletes every undelivered DM `sender` left for anyone, when they're banned.
    pub async fn drop_dms_from(&self, sender: &str) -> anyhow::Result<u64> {
        let done =
            sqlx::query("DELETE FROM direct_messages WHERE sender_uid = ?").bind(sender).execute(&self.pool).await?;
        Ok(done.rows_affected())
    }

    /// Deletes DMs stored before `cutoff` (Unix seconds), and any whose sender is banned: a ban
    /// drops them itself now, so those are from bans made by an older server.
    pub async fn purge_dms(&self, cutoff: i64) -> anyhow::Result<u64> {
        let done = sqlx::query(
            "DELETE FROM direct_messages WHERE stored_at < ?
             OR sender_uid IN (SELECT uid FROM users WHERE ban_reason IS NOT NULL)",
        )
        .bind(cutoff)
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected())
    }
}

/// Checks and stores a DM from `sender`. Returns the stored message for live delivery, or why
/// it was refused.
pub async fn accept(
    db: &Db,
    settings: Settings,
    limiters: &Limiters,
    sender: (&str, [u8; 32]),
    to: &str,
    sealed: SealedDm,
    files: &[AttachmentId],
) -> anyhow::Result<Result<Dm, DmRejectReason>> {
    let (sender_uid, sender_key) = sender;
    if !settings.enabled {
        return Ok(Err(DmRejectReason::Disabled));
    }
    if !limiters.take(sender_uid, Instant::now()) {
        return Ok(Err(DmRejectReason::RateLimited));
    }
    let size_ok = sealed.ciphertext.len() > fireside_identity::dm::TAG_LEN && sealed.ciphertext.len() <= MAX_SEALED_DM;
    if !size_ok || files.len() > MAX_PER_MESSAGE || to == sender_uid || Uid::parse(to).is_none() {
        return Ok(Err(DmRejectReason::Invalid));
    }
    let stored_at = now();
    // One write transaction from the checks to the insert, so sends arriving together can't all
    // take the last place in an inbox, and a ban can't land in between.
    let mut tx = db.pool.begin_with("BEGIN IMMEDIATE").await?;
    let id = match queue(&mut tx, settings, sender_uid, to, &sealed, stored_at).await? {
        Ok(id) => id,
        Err(reason) => return Ok(Err(reason)),
    };
    if !crate::attachments::claim_for_dm(&mut tx, files, sender_uid, to).await? {
        return Ok(Err(DmRejectReason::FilesMissing));
    }
    tx.commit().await?;
    Ok(Ok(Dm { id, from_uid: sender_uid.to_owned(), from_public_key: sender_key, sealed, stored_at }))
}

/// Stores a DM if both people and the recipient's inbox allow it. Runs inside [`accept`]'s
/// transaction.
async fn queue(
    tx: &mut sqlx::SqliteConnection,
    settings: Settings,
    sender: &str,
    to: &str,
    sealed: &SealedDm,
    stored_at: i64,
) -> anyhow::Result<Result<i64, DmRejectReason>> {
    // A ban is recorded a moment before its sessions close. Nothing is taken from them meanwhile.
    let Some(sender_since) = member_since(&mut *tx, sender).await? else {
        return Ok(Err(DmRejectReason::Invalid));
    };
    if member_since(&mut *tx, to).await?.is_none() {
        return Ok(Err(DmRejectReason::UnknownRecipient));
    }
    let newcomers_since = stored_at - settings.newcomer_secs;
    let newcomer = sender_since > newcomers_since;
    let inbox = inbox(&mut *tx, to, sender, newcomers_since).await?;
    let share = if newcomer { settings.max_per_newcomer.min(settings.max_per_sender) } else { settings.max_per_sender };
    if inbox.from_sender >= i64::from(share) {
        return Ok(Err(DmRejectReason::TooManyFromYou));
    }
    // Newcomers fill only their slice of the inbox, so the rest stays open to everyone else.
    let newcomers_full = newcomer && inbox.from_newcomers >= i64::from(settings.max_from_newcomers);
    if newcomers_full || inbox.total >= i64::from(settings.max_queued) {
        return Ok(Err(DmRejectReason::InboxFull));
    }
    Ok(Ok(store(tx, sender, to, sealed, stored_at).await?))
}

/// Handles [`fireside_proto::ClientMsg::SendDm`]: stores it, answers the sender, and pushes it
/// to the recipient if they're online.
pub async fn send(
    ctx: &Ctx,
    sender: (&str, [u8; 32]),
    reply: &Sender,
    to: String,
    sealed: SealedDm,
    files: &[AttachmentId],
) -> anyhow::Result<()> {
    let nonce = sealed.nonce;
    match accept(&ctx.db, Settings::of(ctx), &ctx.dm_limiters, sender, &to, sealed, files).await? {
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
pub async fn deliver_pending(ctx: &Ctx, uid: &str, tx: &Sender) -> anyhow::Result<()> {
    let pending = ctx.db.pending_dms(uid).await?;
    for batch in pending.chunks(DM_BATCH) {
        let _ = tx.send_owed(ServerMsg::DirectMessages(batch.to_vec()));
    }
    Ok(())
}

/// Deletes expired DMs (and any a banned sender still has here) now and every hour after.
pub async fn purge_loop(ctx: Arc<Ctx>) {
    let mut tick = tokio::time::interval(PURGE_EVERY);
    loop {
        tick.tick().await;
        let days = ctx.config().dm_retention_days as i64;
        match ctx.db.purge_dms(now() - days * 86_400).await {
            Ok(0) => {}
            Ok(n) => tracing::info!("deleted {n} direct messages that expired or whose sender is banned"),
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

    /// [`super::accept`] for a message without files.
    async fn accept(
        db: &Db,
        settings: Settings,
        limiters: &Limiters,
        sender: (&str, [u8; 32]),
        to: &str,
        sealed: SealedDm,
    ) -> anyhow::Result<Result<Dm, DmRejectReason>> {
        super::accept(db, settings, limiters, sender, to, sealed, &[]).await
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

    /// No newcomers, so every sender gets the full share unless a test says otherwise.
    const ON: Settings = Settings {
        enabled: true,
        max_queued: 500,
        max_per_sender: 100,
        newcomer_secs: 0,
        max_per_newcomer: 10,
        max_from_newcomers: 100,
    };
    const DAY: i64 = 86_400;

    /// Makes `uid` someone who first connected `days` ago.
    async fn joined_days_ago(db: &Db, uid: &str, days: i64) {
        sqlx::query("UPDATE users SET first_seen = ? WHERE uid = ?")
            .bind(now() - days * DAY)
            .bind(uid)
            .execute(&db.pool)
            .await
            .unwrap();
    }

    async fn queued(db: &Db, recipient: &str) -> i64 {
        inbox(&db.pool, recipient, "", 0).await.unwrap().total
    }

    #[tokio::test]
    async fn stores_delivers_and_deletes_on_ack() {
        let t = temp_db().await;
        let alice = user(&t.db, "alice").await;
        let bob = user(&t.db, "bob").await;
        let limiter = Limiters::default();

        let dm = accept(&t.db, ON, &limiter, (&alice.0, alice.1), &bob.0, sealed(1)).await.unwrap().unwrap();
        assert_eq!(dm.from_uid, alice.0);
        assert_eq!(dm.from_public_key, alice.1);
        accept(&t.db, ON, &limiter, (&alice.0, alice.1), &bob.0, sealed(2)).await.unwrap().unwrap();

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
        assert_eq!(queued(&t.db, &bob.0).await, 0);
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
        let limiter = Limiters::default();
        let off = Settings { enabled: false, ..ON };
        let reject = |r: anyhow::Result<Result<Dm, DmRejectReason>>| r.unwrap().unwrap_err();

        assert_eq!(reject(accept(&t.db, off, &limiter, a, &bob.0, sealed(1)).await), DmRejectReason::Disabled);
        assert_eq!(reject(accept(&t.db, ON, &limiter, a, &alice.0, sealed(1)).await), DmRejectReason::Invalid);
        let huge = SealedDm { ciphertext: vec![0; MAX_SEALED_DM + 1], ..sealed(1) };
        assert_eq!(reject(accept(&t.db, ON, &limiter, a, &bob.0, huge).await), DmRejectReason::Invalid);
        let stranger = fireside_identity::Identity::generate("stranger").unwrap().uid().to_string();
        assert_eq!(
            reject(accept(&t.db, ON, &limiter, a, &stranger, sealed(1)).await),
            DmRejectReason::UnknownRecipient
        );
        t.db.ban(&bob.0, "spam").await.unwrap();
        assert_eq!(reject(accept(&t.db, ON, &limiter, a, &bob.0, sealed(1)).await), DmRejectReason::UnknownRecipient);
        assert!(t.db.pending_dms(&bob.0).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn caps_the_queue_per_recipient() {
        let t = temp_db().await;
        let alice = user(&t.db, "alice").await;
        let bob = user(&t.db, "bob").await;
        let carol = user(&t.db, "carol").await;
        let small = Settings { max_queued: 3, ..ON };
        let limiter = Limiters::default();
        for i in 0..3 {
            accept(&t.db, small, &limiter, (&alice.0, alice.1), &bob.0, sealed(i)).await.unwrap().unwrap();
        }
        let full = accept(&t.db, small, &limiter, (&alice.0, alice.1), &bob.0, sealed(9)).await.unwrap();
        assert_eq!(full, Err(DmRejectReason::InboxFull));
        // Someone else's inbox is unaffected, and collecting makes room.
        accept(&t.db, small, &limiter, (&alice.0, alice.1), &carol.0, sealed(1)).await.unwrap().unwrap();
        let ids: Vec<i64> = t.db.pending_dms(&bob.0).await.unwrap().iter().map(|d| d.id).collect();
        t.db.ack_dms(&bob.0, &ids).await.unwrap();
        accept(&t.db, small, &limiter, (&alice.0, alice.1), &bob.0, sealed(9)).await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn caps_the_queue_per_sender() {
        let t = temp_db().await;
        let alice = user(&t.db, "alice").await;
        let bob = user(&t.db, "bob").await;
        let carol = user(&t.db, "carol").await;
        let capped = Settings { max_queued: 5, max_per_sender: 2, ..ON };
        let limiter = Limiters::default();
        let send = async |from: &(String, [u8; 32]), to: &str, byte| {
            accept(&t.db, capped, &limiter, (&from.0, from.1), to, sealed(byte)).await.unwrap()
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
        let limiter = Limiters::default();
        let t0 = Instant::now();
        let one = Duration::from_secs_f64(1.0 / REFILL_PER_SEC);
        for _ in 0..BURST as usize {
            assert!(limiter.take("alice", t0));
        }
        assert!(!limiter.take("alice", t0));
        assert!(limiter.take("alice", t0 + one));
        assert!(!limiter.take("alice", t0 + one));
        // Each identity has its own.
        assert!(limiter.take("bob", t0));
    }

    #[test]
    fn rate_limit_forgets_identities_that_have_refilled() {
        let limiter = Limiters::default();
        let t0 = Instant::now();
        for i in 0..SWEEP_AT {
            assert!(limiter.take(&format!("uid{i}"), t0));
        }
        // Someone who is still out of tokens when the sweep comes is remembered.
        let later = t0 + Duration::from_secs(60);
        for _ in 0..BURST as usize {
            assert!(limiter.take("busy", later));
        }
        assert!(!limiter.take("busy", later));
        assert!(limiter.take("one more", later));
        assert_eq!(limiter.buckets.lock().unwrap().by_uid.len(), 2);
        assert!(!limiter.take("busy", later));
    }

    /// The limit follows the identity: its sessions share one, and a new connection doesn't
    /// start over.
    #[tokio::test]
    async fn rate_limit_is_shared_by_an_identitys_sessions_and_survives_reconnecting() {
        use crate::conn::tests::{Device, server};
        use fireside_proto::ClientMsg;

        let s = server().await;
        let uid = |name: &str| fireside_identity::Identity::generate(name).unwrap().uid().to_string();
        let (mallory, carol) = (uid("mallory"), uid("carol"));
        // Enough recipients that no inbox share runs out before the rate limit does.
        let mut victims = Vec::new();
        for i in 0..8 {
            victims.push(uid(&format!("victim{i}")));
            s.ctx.db.upsert_user(&victims[i], &[0; 32], "victim", 8).await.unwrap();
        }
        // `(stored, refusals)` among what a device was sent.
        let answers = |msgs: Vec<ServerMsg>| -> (usize, Vec<DmRejectReason>) {
            let stored = msgs.iter().filter(|m| matches!(m, ServerMsg::DmStored { .. })).count();
            let refused = msgs.into_iter().filter_map(|m| match m {
                ServerMsg::DmRejected { reason, .. } => Some(reason),
                _ => None,
            });
            (stored, refused.collect())
        };
        let dm = |n: usize| ClientMsg::SendDm {
            to: victims[n % victims.len()].clone(),
            sealed: sealed(n as u8),
            attachments: vec![],
        };
        let burst = BURST as usize;

        // A burst from each of two devices at once, then another from a new connection.
        let started = Instant::now();
        let mut phone = Device::connect(&s.ctx, &mallory, false).await;
        let mut laptop = Device::connect(&s.ctx, &mallory, false).await;
        for n in 0..burst {
            phone.send(dm(2 * n)).await;
            laptop.send(dm(2 * n + 1)).await;
        }
        let (phone, laptop) = (answers(phone.received()), answers(laptop.received()));
        let mut again = Device::connect(&s.ctx, &mallory, false).await;
        for n in 0..burst {
            again.send(dm(2 * burst + n)).await;
        }
        let again = answers(again.received());

        // Between them they got one burst, and what refilled while this ran: not three.
        let allowed = BURST + 1.0 + started.elapsed().as_secs_f64() * REFILL_PER_SEC;
        let stored = phone.0 + laptop.0 + again.0;
        assert!(stored >= burst && stored as f64 <= allowed, "{stored} stored, {allowed:.1} allowed");
        // Every device was told to slow down, the new connection included.
        for (stored, refused) in [phone, laptop, again] {
            assert_eq!(stored + refused.len(), burst);
            assert!(!refused.is_empty() && refused.iter().all(|r| *r == DmRejectReason::RateLimited), "{refused:?}");
        }
        // Someone else is unaffected.
        let mut other = Device::connect(&s.ctx, &carol, false).await;
        other.send(dm(0)).await;
        assert_eq!(answers(other.received()), (1, vec![]));
    }

    /// Sends that arrive together are checked one at a time, so they can't all take the last
    /// place, whether it's a sender's own or the inbox's.
    #[tokio::test]
    async fn sends_arriving_together_cannot_exceed_a_limit() {
        let t = temp_db().await;
        let bob = user(&t.db, "bob").await;
        let carol = user(&t.db, "carol").await;
        let mut senders = Vec::new();
        for i in 0..12 {
            senders.push(user(&t.db, &format!("sender{i}")).await);
        }
        let guarded = Settings { newcomer_secs: 7 * DAY, max_per_newcomer: 2, max_from_newcomers: 4, ..ON };
        let limiter = Limiters::default();
        let stored = async |sends: Vec<(&(String, [u8; 32]), &str)>| {
            let sends =
                sends.into_iter().map(|(from, to)| accept(&t.db, guarded, &limiter, (&from.0, from.1), to, sealed(1)));
            let answers = futures_util::future::join_all(sends).await;
            answers.into_iter().filter(|answer| answer.as_ref().unwrap().is_ok()).count()
        };

        // Twelve newcomers at once, for the four places newcomers have between them.
        assert_eq!(stored(senders.iter().map(|from| (from, bob.0.as_str())).collect()).await, 4);
        assert_eq!(queued(&t.db, &bob.0).await, 4);
        // One of them twelve times at once, for the two places they have.
        assert_eq!(stored(vec![(&senders[0], carol.0.as_str()); 12]).await, 2);
        assert_eq!(queued(&t.db, &carol.0).await, 2);
    }

    /// The newcomer limits as an owner sets them in `config.toml`, through a real connection.
    #[tokio::test]
    async fn newcomer_limits_come_from_the_config() {
        use crate::conn::tests::{Device, server};
        use fireside_proto::ClientMsg;

        let s = server().await;
        let config: crate::config::Config = toml::from_str(
            "dm_max_queued = 10\ndm_max_per_sender = 3
             dm_newcomer_days = 7\ndm_max_per_newcomer = 2\ndm_max_from_newcomers = 4",
        )
        .unwrap();
        s.ctx.update_config(|c| *c = config).unwrap();
        let uid = |name: &str| fireside_identity::Identity::generate(name).unwrap().uid().to_string();
        let (alice, bob) = (uid("alice"), uid("bob"));
        for member in [&alice, &bob] {
            s.ctx.db.upsert_user(member, &[0; 32], "member", 8).await.unwrap();
            joined_days_ago(&s.ctx.db, member, 30).await;
        }
        let stored = |msgs: Vec<ServerMsg>| msgs.iter().filter(|m| matches!(m, ServerMsg::DmStored { .. })).count();

        let mut taken = 0;
        for i in 0..5 {
            let mut throwaway = Device::connect(&s.ctx, &uid(&format!("throwaway{i}")), false).await;
            for n in 0..3 {
                throwaway
                    .send(ClientMsg::SendDm { to: bob.clone(), sealed: sealed(i * 3 + n), attachments: vec![] })
                    .await;
            }
            taken += stored(throwaway.received());
        }
        assert_eq!(taken, 4);
        let mut device = Device::connect(&s.ctx, &alice, false).await;
        for n in 0..4 {
            device.send(ClientMsg::SendDm { to: bob.clone(), sealed: sealed(100 + n), attachments: vec![] }).await;
        }
        assert_eq!(stored(device.received()), 3);
    }

    #[tokio::test]
    async fn an_acknowledgement_is_capped() {
        use crate::conn::tests::{Device, server};
        use fireside_proto::ClientMsg;

        let s = server().await;
        let db = &s.ctx.db;
        let uid = |name: &str| fireside_identity::Identity::generate(name).unwrap().uid().to_string();
        let (alice, bob) = (uid("alice"), uid("bob"));
        db.upsert_user(&alice, &[0; 32], "alice", 8).await.unwrap();
        let mut device = Device::connect(&s.ctx, &bob, false).await;
        let extra = 5;
        for i in 0..DM_BATCH + MAX_DM_ACKS + extra {
            db.store_dm(&alice, &bob, &sealed(i as u8), now()).await.unwrap();
        }
        let ids: Vec<i64> = db.pending_dms(&bob).await.unwrap().iter().map(|d| d.id).collect();
        assert_eq!(ids.len(), DM_BATCH + MAX_DM_ACKS + extra);

        // What a client sends today, one delivered batch, goes through whole.
        const { assert!(DM_BATCH <= MAX_DM_ACKS) };
        assert_eq!(db.ack_dms(&bob, &ids[..DM_BATCH]).await.unwrap(), DM_BATCH as u64);
        let ids = &ids[DM_BATCH..];

        // A list as long as a frame allows costs one bounded statement, and deletes nothing.
        device.send(ClientMsg::AckDms { ids: vec![i64::MAX; 500_000] }).await;
        assert_eq!(queued(db, &bob).await, ids.len() as i64);
        // Past the cap, the rest of a real list is left for the next acknowledgement.
        device.send(ClientMsg::AckDms { ids: ids.to_vec() }).await;
        let left: Vec<i64> = db.pending_dms(&bob).await.unwrap().iter().map(|d| d.id).collect();
        assert_eq!(left.len(), extra);
        assert_eq!(left, ids[MAX_DM_ACKS..]);
        device.send(ClientMsg::AckDms { ids: left }).await;
        assert_eq!(queued(db, &bob).await, 0);
        assert_eq!(db.ack_dms(&bob, &[]).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn a_ban_drops_what_the_banned_sender_left() {
        let t = temp_db().await;
        let alice = user(&t.db, "alice").await;
        let bob = user(&t.db, "bob").await;
        let mallory = user(&t.db, "mallory").await;
        let small = Settings { max_queued: 4, max_per_sender: 3, ..ON };
        let limiter = Limiters::default();
        let send = async |from: &(String, [u8; 32]), byte| {
            accept(&t.db, small, &limiter, (&from.0, from.1), &bob.0, sealed(byte)).await.unwrap()
        };
        // Mallory's messages leave room for one of Alice's.
        for i in 0..3 {
            send(&mallory, i).await.unwrap();
        }
        send(&alice, 10).await.unwrap();
        assert_eq!(send(&alice, 11).await, Err(DmRejectReason::InboxFull));

        t.db.ban(&mallory.0, "spam").await.unwrap();
        // They don't count against Bob's inbox any more, and aren't delivered.
        assert_eq!(queued(&t.db, &bob.0).await, 1);
        let pending = t.db.pending_dms(&bob.0).await.unwrap();
        assert_eq!(pending.iter().map(|d| d.from_uid.as_str()).collect::<Vec<_>>(), vec![alice.0.as_str()]);
        send(&alice, 11).await.unwrap();
        // Nothing more is taken from a banned sender, in the moment before their sessions close.
        assert_eq!(send(&mallory, 4).await, Err(DmRejectReason::Invalid));
        assert_eq!(queued(&t.db, &bob.0).await, 2);
        // Lifting the ban brings nothing back.
        assert!(t.db.unban(&mallory.0).await.unwrap());
        assert_eq!(t.db.pending_dms(&bob.0).await.unwrap().len(), 2);

        // A ban from before bans dropped messages: the sweep takes what it left, and only that.
        send(&mallory, 5).await.unwrap();
        sqlx::query("UPDATE users SET ban_reason = 'old' WHERE uid = ?")
            .bind(&mallory.0)
            .execute(&t.db.pool)
            .await
            .unwrap();
        assert_eq!(queued(&t.db, &bob.0).await, 3);
        assert_eq!(t.db.purge_dms(0).await.unwrap(), 1);
        let pending = t.db.pending_dms(&bob.0).await.unwrap();
        assert!(pending.len() == 2 && pending.iter().all(|d| d.from_uid == alice.0));
    }

    #[tokio::test]
    async fn throwaway_identities_cannot_fill_an_inbox() {
        let t = temp_db().await;
        let bob = user(&t.db, "bob").await;
        let alice = user(&t.db, "alice").await;
        joined_days_ago(&t.db, &alice.0, 30).await;
        let mut throwaways = Vec::new();
        for i in 0..5 {
            throwaways.push(user(&t.db, &format!("throwaway{i}")).await);
        }
        let limiter = Limiters::default();
        let send = async |settings: Settings, from: &(String, [u8; 32]), byte| {
            accept(&t.db, settings, &limiter, (&from.0, from.1), &bob.0, sealed(byte)).await.unwrap()
        };
        let flood = async |settings: Settings| {
            let mut stored = 0;
            for (i, from) in throwaways.iter().enumerate() {
                for n in 0..3 {
                    stored += send(settings, from, (i * 3 + n) as u8).await.is_ok() as i64;
                }
            }
            stored
        };
        let empty = async || {
            let ids: Vec<i64> = t.db.pending_dms(&bob.0).await.unwrap().iter().map(|d| d.id).collect();
            t.db.ack_dms(&bob.0, &ids).await.unwrap();
        };

        // Treating everyone alike, five new identities fill the inbox and Alice is shut out.
        let alike = Settings { max_queued: 10, max_per_sender: 3, ..ON };
        assert_eq!(flood(alike).await, 10);
        assert_eq!(send(alike, &alice, 100).await, Err(DmRejectReason::InboxFull));
        empty().await;

        // As newcomers, they get two each and four between them, however many there are.
        let guarded = Settings { newcomer_secs: 7 * DAY, max_per_newcomer: 2, max_from_newcomers: 4, ..alike };
        assert_eq!(send(guarded, &throwaways[0], 200).await.map(|_| ()), Ok(()));
        assert_eq!(send(guarded, &throwaways[0], 201).await.map(|_| ()), Ok(()));
        assert_eq!(send(guarded, &throwaways[0], 202).await, Err(DmRejectReason::TooManyFromYou));
        assert_eq!(flood(guarded).await, 2);
        assert_eq!(send(guarded, &throwaways[4], 203).await, Err(DmRejectReason::InboxFull));
        assert_eq!(
            inbox(&t.db.pool, &bob.0, &alice.0, now() - 7 * DAY).await.unwrap(),
            Inbox { total: 4, from_sender: 0, from_newcomers: 4 }
        );
        // Alice, who has been here a month, still has her whole share.
        for i in 0..3 {
            send(guarded, &alice, 100 + i).await.unwrap();
        }
        assert_eq!(send(guarded, &alice, 110).await, Err(DmRejectReason::TooManyFromYou));

        // A newcomer who stays stops being one, and what they left stops counting as a newcomer's.
        joined_days_ago(&t.db, &throwaways[0].0, 8).await;
        send(guarded, &throwaways[0], 204).await.unwrap();
        send(guarded, &throwaways[4], 205).await.unwrap();
        // The inbox itself is still only so big.
        assert_eq!(queued(&t.db, &bob.0).await, 9);
        joined_days_ago(&t.db, &throwaways[1].0, 8).await;
        send(guarded, &throwaways[1], 206).await.unwrap();
        assert_eq!(send(guarded, &throwaways[2], 207).await, Err(DmRejectReason::InboxFull));
    }
}
